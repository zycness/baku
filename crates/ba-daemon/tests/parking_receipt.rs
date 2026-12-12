//! A keyed creator that never ran is not a receipt. A session_reset refused for capacity
//! (every residency slot held by a pinned worker) must not be replayed from the request_key
//! cache; the same key retried once a slot is free creates the scene.
//!
//! The worker is the real ba-daemon behind a wrapper that adds --residency (manage residency
//! without a GPU), so this needs no GPU: the first boot stops at the permit, the second one
//! runs CPU-only.

use ba_mcp::{SessionClientOptions, logical_call};
use ba_supervisor::SessionManager;
use ba_supervisor::residency::Permit;
use serde_json::json;
use std::path::{Path, PathBuf};

mod common;

const SESSION: &str = "cap-retry";
const KEY: &str = "capacity-then-retry";

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        Self(common::root(&format!("receipt-{tag}")))
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stops the test's session, even on panic.
struct Cleanup(SessionManager);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = self.0.stop(SESSION);
        for record in self.0.list_records() {
            let _ = self.0.stop(&record.session_id);
        }
    }
}

#[test]
fn a_capacity_refusal_is_not_replayed_from_the_request_key() {
    let tmp = Tmp::new("capacity");
    let root = tmp.0.join("rt");
    let prefix = tmp.0.join("slots").join("gpu-slot");
    let config = tmp.0.join("config.json");
    std::fs::write(
        &config,
        json!({
            "gpu": false,
            "gpu_slot_prefix": prefix.display().to_string(),
            "max_gpu_sessions": 1,
            "idle_shutdown_secs": 3600,
            "cache_dir": tmp.0.join("cache").display().to_string(),
        })
        .to_string(),
    )
    .unwrap();
    // The supervisor and the worker both read this one host policy and cache dir.
    unsafe {
        std::env::set_var("BAKU_CONFIG", &config);
        std::env::set_var("BAKU_GPU", "0");
        std::env::set_var("BAKU_GPU_SLOT_PREFIX", &prefix);
    }
    let manager = SessionManager::new(
        Some(root.clone()),
        ba_supervisor::ba_protocol::BaConfig::default(),
    );
    let _cleanup = Cleanup(manager.clone());

    // One slot, held by a worker that declined to park: a new worker fails at once.
    let pinned = Permit::acquire_with_prefix(1, &prefix).expect("hold the only slot");
    pinned.decline();
    let options = SessionClientOptions {
        session_id: SESSION.to_string(),
        runtime_dir: Some(root.clone()),
        daemon_bin: Some(residency_wrapper(&tmp.0, &config)),
        respect_env: false,
        ..SessionClientOptions::default()
    };
    let refused = logical_call(options.clone(), "session.reset", json!({}), Some(KEY))
        .expect_err("a pinned holder must refuse the new worker");
    assert_eq!(
        refused.code,
        "SESSION_CAPACITY",
        "{}\n{}",
        refused.message,
        log_tail(&manager)
    );

    let receipts = || {
        std::fs::read_dir(root.join("receipts"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .count()
    };
    assert_eq!(
        receipts(),
        0,
        "a definitive capacity refusal left a receipt"
    );
    drop(pinned);
    let created =
        logical_call(options, "session.reset", json!({}), Some(KEY)).unwrap_or_else(|e| {
            panic!(
                "the same request_key must retry and create the scene: {} ({})\n{}",
                e.message,
                e.code,
                log_tail(&manager)
            )
        });
    assert_eq!(created["session"], SESSION);
}

/// The real daemon, told to manage residency without a GPU. The flag is explicit, so a
/// release build runs the same code path as a debug one. `SessionClientOptions` names only the
/// program, so the flag goes in a launcher script: sh on Unix, a batch file on Windows (Rust
/// runs `.cmd` through cmd.exe).
#[cfg(unix)]
fn residency_wrapper(dir: &Path, config: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("ba-daemon-residency.sh");
    let daemon = env!("CARGO_BIN_EXE_ba-daemon");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nexport BAKU_CONFIG='{}'\nexport BAKU_GPU=0\nexec '{}' --residency \"$@\"\n",
            config.display(),
            daemon
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(windows)]
fn residency_wrapper(dir: &Path, config: &Path) -> PathBuf {
    let path = dir.join("ba-daemon-residency.cmd");
    let daemon = env!("CARGO_BIN_EXE_ba-daemon");
    std::fs::write(
        &path,
        format!(
            "@echo off\r\nset \"BAKU_CONFIG={}\"\r\nset \"BAKU_GPU=0\"\r\n\"{}\" --residency %*\r\n",
            config.display(),
            daemon
        ),
    )
    .unwrap();
    path
}

fn log_tail(manager: &SessionManager) -> String {
    let log = manager.log_path(SESSION).unwrap_or_default();
    std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}
