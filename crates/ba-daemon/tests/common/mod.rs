//! Helpers shared by ba-daemon's integration tests: a short per-test folder and process checks,
//! so the tests run unchanged on Unix and Windows.
//!
//! The daemon's transport is a Unix-domain socket on both, whose path is limited to 107 bytes on
//! Linux and Windows and 103 on macOS. The system temp folder is therefore not used on Unix
//! (macOS's `$TMPDIR` alone is 53 bytes) and names stay short everywhere.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Names the folders of the tests in this process; short, because a socket path is limited.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A fresh, empty folder for one test: `/tmp/ba-<tag>-<pid>-<n>` on Unix,
/// `%TEMP%\ba-<tag>-<pid>-<n>` on Windows.
pub fn root(tag: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let base = ba_protocol::transport::test_root();
    let dir = base.join(format!("ba-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the test's folder");
    dir
}

pub fn process_gone(pid: u32) -> bool {
    ba_test_support::process_gone(pid)
}

/// Wait up to `timeout` for `done`, sleeping between checks. Returns false on timeout.
pub fn wait_for(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}
