// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
// Owner: Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>

//! Unix-domain-socket transport: one shared-ABI exchange per connection.
//!
//! HAR writes one `RoutedEnvelope` (JSON) and closes its write half; the target
//! replies with one `RoutedReceipt` (JSON) and closes. Only a receipt for the
//! same event and target with outcome `Acknowledged` counts as delivered.
//! A lost receipt is retried, so this is an at-least-once transport: targets
//! must deduplicate on `event_id`.

use crate::{DeliveryReceipt, TargetTransport};
use async_trait::async_trait;
use chrono::Utc;
use har_core::abi::{MessageState, RoutedReceipt};
use har_core::{AutomationEvent, DeliveryGuarantee, Error, Result};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Largest receipt accepted from a target.
const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

/// Delivers envelopes to a target listening on a local Unix socket.
pub struct UnixSocketTransport {
    target_id: String,
    path: PathBuf,
    timeout: Duration,
}

impl UnixSocketTransport {
    /// Create a transport; `timeout` bounds one whole attempt.
    pub fn new(target_id: impl Into<String>, path: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            target_id: target_id.into(),
            path: path.into(),
            timeout,
        }
    }

    fn unavailable(&self, reason: impl Into<String>) -> Error {
        Error::TargetUnavailable {
            target: self.target_id.clone(),
            reason: reason.into(),
        }
    }

    async fn exchange(&self, envelope: &[u8]) -> std::io::Result<Vec<u8>> {
        let mut stream = UnixStream::connect(&self.path).await?;
        stream.write_all(envelope).await?;
        stream.shutdown().await?;
        let mut reply = Vec::new();
        stream
            .take(MAX_RECEIPT_BYTES)
            .read_to_end(&mut reply)
            .await?;
        Ok(reply)
    }
}

#[async_trait]
impl TargetTransport for UnixSocketTransport {
    async fn deliver(&self, event: &AutomationEvent) -> Result<DeliveryReceipt> {
        let start = Instant::now();
        let envelope = event
            .to_envelope(DeliveryGuarantee::AtLeastOnce)?
            .encode()
            .map_err(|e| self.unavailable(format!("envelope: {e}")))?;
        let reply = tokio::time::timeout(self.timeout, self.exchange(&envelope))
            .await
            .map_err(|_| self.unavailable(format!("no receipt within {:?}", self.timeout)))?
            .map_err(|e| self.unavailable(format!("{}: {e}", self.path.display())))?;
        let receipt = RoutedReceipt::decode(&reply)
            .map_err(|e| self.unavailable(format!("invalid receipt: {e}")))?;
        if receipt.event_id != event.id || receipt.target_id != self.target_id {
            return Err(self.unavailable("receipt is for another event or target"));
        }
        if receipt.outcome() != Some(MessageState::Acknowledged) {
            return Err(self.unavailable(format!(
                "target did not acknowledge (outcome {}): {}",
                receipt.outcome, receipt.detail
            )));
        }
        Ok(DeliveryReceipt {
            event_id: event.id.clone(),
            target_id: self.target_id.clone(),
            delivered_at: Utc::now(),
            latency_us: start.elapsed().as_micros() as u64,
            acknowledged: true,
        })
    }

    /// Whether the socket path exists. This does not show that anything answers.
    fn is_connected(&self) -> bool {
        self.path.exists()
    }

    fn name(&self) -> &str {
        &self.target_id
    }
}
