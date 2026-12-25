// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
// Owner: Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>

//! `har watch`: a filesystem event is routed, checked and delivered for real.
//!
//! Each finished file (closed after writing, or renamed into the directory)
//! yields exactly one JSON line on stdout: `delivered`, `dead_lettered`,
//! `refused` or `no_route`. Files already present at start are not replayed.

use anyhow::{bail, Context, Result};
use har_config::RouterConfig;
use har_core::{
    AutomationEvent, AutomationTarget, CapabilityVerifier, DeliveryGuarantee, EventSource,
};
use har_dispatch::unix_socket::UnixSocketTransport;
use har_dispatch::{Dispatcher, JsonlFileSink, RetryPolicy, TransportAdapter};
use har_router::Router;
use notify::event::{AccessKind, AccessMode, EventKind, ModifyKind, RenameMode};
use notify::{RecursiveMode, Watcher};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use tracing::{error, warn};

/// Permits only the targets named in `live.allowed_targets`.
struct TargetAllowlist(Vec<String>);

impl CapabilityVerifier for TargetAllowlist {
    fn verify(&self, _event: &AutomationEvent, target: &AutomationTarget) -> bool {
        self.0.contains(&target.id)
    }

    fn name(&self) -> &str {
        "target-allowlist"
    }
}

/// Paths of files that are complete after this notification.
fn finished_files(event: notify::Event) -> Vec<PathBuf> {
    match event.kind {
        EventKind::Access(AccessKind::Close(AccessMode::Write))
        | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => event
            .paths
            .into_iter()
            .filter(|path| path.is_file())
            .collect(),
        _ => Vec::new(),
    }
}

/// Watch until interrupted. Deliveries are made one at a time, in order.
pub async fn watch(config: &RouterConfig) -> Result<()> {
    let live = config
        .live
        .as_ref()
        .context("config has no \"live\" section, so nothing may be dispatched")?;
    if live.max_attempts == 0 {
        bail!("live.max_attempts must be at least 1");
    }
    let dir = live
        .watch_dir
        .canonicalize()
        .with_context(|| format!("watch_dir {}", live.watch_dir.display()))?;
    let dead_letter_dir = match live.dead_letter_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => std::path::Path::new("."),
    };
    if dead_letter_dir
        .canonicalize()
        .with_context(|| format!("dead-letter directory {}", dead_letter_dir.display()))?
        .starts_with(&dir)
    {
        bail!("dead_letter_path must be outside watch_dir, or HAR would watch its own output");
    }

    let mut dispatcher = Dispatcher::new()
        .with_retry_policy(RetryPolicy {
            max_attempts: live.max_attempts,
            base_delay_ms: live.base_delay_ms,
            exponential_backoff: true,
            jitter: true,
        })
        .with_dead_letter_sink(Arc::new(JsonlFileSink::new(&live.dead_letter_path)));
    for target in config.targets.iter().filter(|t| t.enabled) {
        if target.protocol != "unix_socket" {
            warn!(
                "Target '{}' uses '{}', which has no live transport; its events will be dead-lettered",
                target.id, target.protocol
            );
            continue;
        }
        if target.delivery_guarantee != "at_least_once" {
            bail!(
                "target '{}' declares {}, but the unix_socket transport retries and is at_least_once",
                target.id,
                target.delivery_guarantee
            );
        }
        let transport = UnixSocketTransport::new(
            &target.id,
            &target.endpoint,
            Duration::from_millis(live.timeout_ms),
        );
        dispatcher.register_adapter(Arc::new(
            TransportAdapter::new(&target.id, Arc::new(transport))
                .with_guarantee(DeliveryGuarantee::AtLeastOnce),
        ));
    }

    // The unrestricted router never dispatches. It only tells "refused by
    // policy" apart from "nothing matches" once the real router has said no.
    let unrestricted = crate::build_router(config)?;
    let router = crate::build_router(config)?
        .with_verifier(Box::new(TargetAllowlist(live.allowed_targets.clone())));

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut watcher = notify::recommended_watcher(move |event| {
        // Send fails only when the receiver is gone, i.e. during shutdown.
        let _ = tx.send(event);
    })?;
    watcher.watch(&dir, RecursiveMode::NonRecursive)?;
    // Registered before "watching" is announced, and kept for the whole loop: a
    // signal that arrives during a delivery must not be lost.
    let mut interrupt = signal(SignalKind::interrupt())?;
    println!("{}", json!({"outcome": "watching", "path": dir}));

    loop {
        let notification = tokio::select! {
            _ = interrupt.recv() => return Ok(()),
            received = rx.recv() => received.context("filesystem watcher stopped")??,
        };
        if notification.need_rescan() {
            error!("The kernel dropped filesystem events; some files were not routed");
            println!("{}", json!({"outcome": "events_lost", "path": dir}));
        }
        for path in finished_files(notification) {
            let path = path.to_string_lossy().into_owned();
            let mut event = AutomationEvent::new(
                EventSource::Filesystem { path: path.clone() },
                &live.category,
            )
            .with_payload(json!({ "path": path }));
            for tag in &live.tags {
                event = event.with_tag(tag);
            }
            println!(
                "{}",
                handle(&router, &unrestricted, &dispatcher, &event).await
            );
        }
    }
}

/// Route and dispatch one event, returning its single outcome record.
async fn handle(
    router: &Router,
    unrestricted: &Router,
    dispatcher: &Dispatcher,
    event: &AutomationEvent,
) -> serde_json::Value {
    let (outcome, target, detail) = match router.route(event) {
        Ok(decision) => match dispatcher.dispatch(&decision, event).await {
            Ok(_) => ("delivered", Some(decision.target_id), decision.reason),
            Err(e) => ("dead_lettered", Some(decision.target_id), e.to_string()),
        },
        Err(e) => match unrestricted.route(event) {
            Ok(wanted) => ("refused", Some(wanted.target_id), e.to_string()),
            Err(_) => ("no_route", None, e.to_string()),
        },
    };
    json!({
        "outcome": outcome,
        "event_id": event.id,
        "path": event.payload["path"],
        "target": target,
        "detail": detail,
    })
}
