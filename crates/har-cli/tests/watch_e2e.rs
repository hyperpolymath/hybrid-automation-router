// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
// Owner: Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>

//! Runs the real `har` binary: write a file, then check what a target process
//! boundary (a Unix socket) received and what `har watch` reported.
#![cfg(target_os = "linux")]

use har_abi::{MessageState, RoutedEnvelope, RoutedReceipt};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(20);

struct Har {
    child: Child,
    lines: Receiver<Value>,
    dir: TempDir,
}

impl Drop for Har {
    fn drop(&mut self) {
        // SIGINT is how `har watch` is stopped. Exiting normally also lets
        // coverage instrumentation write its profile; SIGKILL is the fallback.
        if self.interrupt().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Har {
    /// Start `har watch` with one target, `worker`, and wait until it watches.
    fn start(dir: TempDir, category: &str, allowed: &[&str]) -> Self {
        std::fs::create_dir(dir.path().join("in")).unwrap();
        let config = json!({
            "name": "e2e",
            "targets": [{
                "id": "worker", "name": "Worker", "protocol": "unix_socket",
                "endpoint": dir.path().join("worker.sock"),
                "capabilities": ["filesystem"]
            }],
            "live": {
                "watch_dir": dir.path().join("in"), "category": category,
                "allowed_targets": allowed,
                "dead_letter_path": dir.path().join("dead.jsonl"),
                "max_attempts": 3, "base_delay_ms": 10, "timeout_ms": 2000
            }
        });
        let config_path = dir.path().join("har.json");
        std::fs::write(&config_path, config.to_string()).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_har"))
            .args(["watch", "--config"])
            .arg(&config_path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).expect("stdout is JSON lines"));
            }
        });
        let har = Self { child, lines, dir };
        assert_eq!(har.next()["outcome"], "watching");
        har
    }

    /// Send SIGINT and wait for the exit status, if it exits in time.
    fn interrupt(&mut self) -> Option<ExitStatus> {
        if let Ok(Some(status)) = self.child.try_wait() {
            return Some(status);
        }
        Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .status()
            .ok()?;
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    fn next(&self) -> Value {
        self.lines.recv_timeout(WAIT).expect("an outcome line")
    }

    fn drop_file(&self, name: &str) {
        std::fs::write(self.dir.path().join("in").join(name), b"hello").unwrap();
    }

    fn dead_letters(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("dead.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// A target that answers each connection with the next outcome (repeating the
/// last) and hands every envelope it received to the test.
fn target(dir: &Path, outcomes: &'static [MessageState]) -> Receiver<RoutedEnvelope> {
    let listener = UnixListener::bind(dir.join("worker.sock")).unwrap();
    let (tx, received) = channel();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            let envelope = RoutedEnvelope::decode(&bytes).unwrap();
            let outcome = outcomes[n.min(outcomes.len() - 1)];
            let receipt = RoutedReceipt::new(&envelope.event_id, "worker", outcome, "test", "now");
            stream.write_all(&receipt.encode().unwrap()).unwrap();
            let _ = tx.send(envelope);
        }
    });
    received
}

#[test]
fn file_event_reaches_the_target() {
    let dir = TempDir::new().unwrap();
    let received = target(dir.path(), &[MessageState::Acknowledged]);
    let har = Har::start(dir, "filesystem", &["worker"]);
    har.drop_file("report.txt");
    let envelope = received.recv_timeout(WAIT).unwrap();
    let payload: Value = serde_json::from_slice(&envelope.payload).unwrap();
    assert!(payload["path"].as_str().unwrap().ends_with("in/report.txt"));
    let line = har.next();
    assert_eq!(line["outcome"], "delivered", "{line}");
    assert_eq!(line["target"], "worker");
    assert_eq!(line["event_id"], envelope.event_id.as_str());
    assert!(har.dead_letters().is_empty());
}

#[test]
fn failed_attempt_is_retried_with_the_same_event_id() {
    let dir = TempDir::new().unwrap();
    let received = target(
        dir.path(),
        &[MessageState::Rejected, MessageState::Acknowledged],
    );
    let har = Har::start(dir, "filesystem", &["worker"]);
    har.drop_file("a");
    assert_eq!(har.next()["outcome"], "delivered");
    let first = received.recv_timeout(WAIT).unwrap();
    let second = received.recv_timeout(WAIT).unwrap();
    assert_eq!(first.event_id, second.event_id);
    assert!(received.try_recv().is_err());
}

#[test]
fn failing_target_is_dead_lettered_after_every_attempt() {
    let dir = TempDir::new().unwrap();
    let received = target(dir.path(), &[MessageState::Rejected]);
    let har = Har::start(dir, "filesystem", &["worker"]);
    har.drop_file("a");
    let line = har.next();
    assert_eq!(line["outcome"], "dead_lettered", "{line}");
    for _ in 0..3 {
        received.recv_timeout(WAIT).unwrap();
    }
    let dead = har.dead_letters();
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0]["event_id"], line["event_id"]);
    assert_eq!(dead[0]["attempts"], 3);
}

#[test]
fn absent_target_is_dead_lettered() {
    let har = Har::start(TempDir::new().unwrap(), "filesystem", &["worker"]);
    har.drop_file("a");
    assert_eq!(har.next()["outcome"], "dead_lettered");
    assert_eq!(har.dead_letters()[0]["attempts"], 3);
}

#[test]
fn unmatched_event_is_reported_and_not_sent() {
    let dir = TempDir::new().unwrap();
    let received = target(dir.path(), &[MessageState::Acknowledged]);
    let har = Har::start(dir, "email", &["worker"]);
    har.drop_file("a");
    assert_eq!(har.next()["outcome"], "no_route");
    assert!(received.try_recv().is_err());
}

#[test]
fn target_outside_the_allowlist_is_refused_and_not_sent() {
    let dir = TempDir::new().unwrap();
    let received = target(dir.path(), &[MessageState::Acknowledged]);
    let har = Har::start(dir, "filesystem", &[]);
    har.drop_file("a");
    let line = har.next();
    assert_eq!(line["outcome"], "refused", "{line}");
    assert_eq!(line["target"], "worker");
    assert!(received.try_recv().is_err());
}

#[test]
fn interrupt_stops_the_watcher_cleanly() {
    let mut har = Har::start(TempDir::new().unwrap(), "email", &["worker"]);
    let status = har.interrupt().expect("har exits after SIGINT");
    assert!(status.success(), "{status}");
}
