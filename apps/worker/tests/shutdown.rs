//! P0-075: the spawned worker starts and exits 0 on SIGTERM.
//!
//! The drain semantics — no lost job — land in P0-081; this test
//! proves the process boots, registers its workers against the
//! native Redis, and shuts down cleanly on the signal
//! orchestrators send. Startup is proven by the `started
//! (queues: ...)` log line on the child's stdout.
//!
//! The child is spawned with `std::process` (the api shutdown
//! test's pattern) — the workspace tokio has no `process`
//! feature, so no `tokio::process` here. A reader thread feeds
//! stdout lines into a channel the async test polls.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;
use tokio::time::sleep;

/// Spawn a thread reading the child's stdout lines into a channel.
fn stdout_lines(child: &mut Child) -> Receiver<String> {
    let stdout = child.stdout.take().expect("worker stdout is piped");
    let (tx, rx) = channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });
    rx
}

/// Spawned-binary boot budget: the worker boots in ~4.5 s idle but
/// over 30 s under full-verify load on this 1.5-CPU VM (FLAKY-014/015
/// measurements on the api side); 10 s has <2x margin. 60 s still
/// fails a binary that never boots, but tolerates a loaded box.
const BOOT_BUDGET_SECS: u64 = 60;

/// Owns the spawned child: kill-on-drop (incl. panic unwind) so a
/// test that panics mid-wait never orphans the binary (FLAKY-016).
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

impl std::ops::Deref for ChildGuard {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

/// Read channel lines until one contains `needle` (panics after
/// BOOT_BUDGET_SECS).
async fn wait_for_log_line(rx: &Receiver<String>, needle: &str, child: &mut Child) {
    let deadline = std::time::Instant::now() + Duration::from_secs(BOOT_BUDGET_SECS);
    loop {
        match rx.try_recv() {
            Ok(line) => {
                if line.contains(needle) {
                    return;
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                panic!("worker stdout closed before: {needle}")
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if child.try_wait().expect("try_wait").is_some() {
                    panic!("worker exited before logging '{needle}'");
                }
                if std::time::Instant::now() > deadline {
                    panic!("worker did not log '{needle}' within {BOOT_BUDGET_SECS} s");
                }
                sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Wait for the child to exit (panics after 30 s, killing it first).
///
/// FLAKY-005: the 10 s deadline was too tight at the end of a loaded
/// full-verify run (CI #20: 727/728 passed, this test alone failed;
/// the worker exits in 0.2-0.37 s unloaded). 30 s still catches a
/// worker that never exits, but tolerates a loaded box.
async fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    panic!("worker did not exit within 30 s of SIGTERM");
                }
            }
            Err(err) => panic!("try_wait: {err}"),
        }
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn worker_starts_and_exits_zero_on_sigterm() {
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_detag-worker"))
            .env("PF_TEMPLATE_PACK_DIR", pack_dir())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("worker binary spawns"),
    );
    let rx = stdout_lines(&mut child);
    // P0-084: the worker verifies its models before starting the
    // queues (empty registry in Phase 0 — the attestation itself is
    // the assertion: a failed verification would exit 1, not start).
    wait_for_log_line(&rx, "models verified", &mut child).await;
    wait_for_log_line(&rx, "started (queues:", &mut child).await;
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "worker must still be running after startup"
    );
    // SIGTERM (what orchestrators send); SIGINT shares the code path.
    let pid = child.id();
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "SIGTERM to pid {pid} must succeed");
    let status = wait_for_exit(&mut child).await;
    assert!(
        status.success(),
        "worker must exit 0 on SIGTERM, got {status}"
    );
}

/// The repo's `templates/prod` pack, absolute: the worker loads
/// the pinned pack at boot (P2-095), and the default
/// `PF_TEMPLATE_PACK_DIR` ("./templates/prod") is relative to
/// the spawned binary's CWD — which is the package dir under
/// `cargo test`, not the repo root.
fn pack_dir() -> String {
    format!("{}/../../templates/prod", env!("CARGO_MANIFEST_DIR"))
}
