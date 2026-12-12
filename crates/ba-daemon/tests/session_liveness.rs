//! Session liveness end to end on real supervised daemons, GPU-free: a daemon runs exactly while
//! it holds its session's life lock (`<runtime>/sessions/<id>.lock`).
//!
//! - A socket file removed under a live daemon is bound again by that daemon: it owns the path.
//! - A lock file (or the whole runtime folder) removed under a live daemon ends it, without it
//!   deleting anything, and the next start runs exactly one daemon.
//! - `stop` waits for a busy daemon (a long script.run) and never signals it without `kill`.
//! - After a stop no process keeps the lock file open (no child inherited it).

use ba_supervisor::{Liveness, SessionManager};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod common;

const PREFIX: &str = "teartest-liveness";

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        Self(common::root(&format!("liveness-{tag}")))
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stops every session of the test's runtime dir, even on panic.
struct Cleanup(SessionManager);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for record in self.0.list_records() {
            let _ = self.0.stop(&record.session_id);
        }
    }
}

fn manager(root: &Path) -> SessionManager {
    let config_file = root.join("config.json");
    std::fs::write(
        &config_file,
        json!({"gpu": false, "idle_shutdown_secs": 120}).to_string(),
    )
    .unwrap();
    let base = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("cache")),
        idle_shutdown_secs: 120,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    manager.set_daemon_launcher(
        ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BAKU_CONFIG", config_file.as_os_str()),
    );
    manager.set_init_gpu(false);
    manager
}

fn daemon_pid(manager: &SessionManager, session: &str) -> u32 {
    manager
        .liveness(session)
        .unwrap()
        .pid()
        .expect("a running daemon")
}

/// The daemon is this test's child (the supervisor that spawned it reaps it): true once it is
/// gone.
fn process_gone(pid: u32) -> bool {
    common::process_gone(pid)
}

fn wait_for(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !done() {
        assert!(Instant::now() < deadline, "{what} within {timeout:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn info_pid(manager: &SessionManager, session: &str) -> serde_json::Value {
    manager
        .call(session, "session.info", json!({}))
        .expect("session.info")["pid"]
        .clone()
}

/// Unix only: Windows keeps a live listener's socket file locked, so removing the path of a
/// bound socket fails there instead of unlinking it (the daemon rebinds when it can).
#[cfg(unix)]
#[test]
fn a_removed_socket_file_is_bound_again_by_its_daemon() {
    let tmp = Tmp::new("socket");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-socket");
    manager.ensure_running(&session).expect("daemon");
    let pid = daemon_pid(&manager, &session);
    let socket = manager.read_record(&session).unwrap().socket_path;

    std::fs::remove_file(&socket).unwrap();
    wait_for(
        "the daemon binds its socket again",
        Duration::from_secs(10),
        || socket.exists(),
    );
    // The same daemon answers; nothing replaced it.
    assert_eq!(info_pid(&manager, &session), json!(pid));
    assert_eq!(daemon_pid(&manager, &session), pid);
    assert!(manager.stop(&session).unwrap());
}

#[test]
fn a_removed_lock_file_ends_its_daemon_without_it_deleting_anything() {
    let tmp = Tmp::new("lock");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-lock");
    let client = manager.ensure_running(&session).expect("daemon");
    let pid = daemon_pid(&manager, &session);
    let saved = client.call("snapshot.save", json!({})).expect("snapshot");
    let snapshot = PathBuf::from(saved["path"].as_str().expect("snapshot path"));
    let record = manager.record_path(&session).unwrap();

    std::fs::remove_file(manager.life_lock_path(&session).unwrap()).unwrap();
    // Unix: every probe says gone at once, the path names no held lock. Windows removes the
    // file when the daemon's last handle closes, so the path can still read as held until it
    // exits; either way the daemon must end without touching the session's files.
    #[cfg(unix)]
    assert_eq!(manager.liveness(&session).unwrap(), Liveness::Gone);
    wait_for("the daemon exits", Duration::from_secs(10), || {
        process_gone(pid)
    });
    assert_eq!(manager.liveness(&session).unwrap(), Liveness::Gone);
    assert!(snapshot.is_file(), "the daemon deleted its snapshot");
    assert!(record.is_file(), "the daemon deleted its record");

    // The next call recovers: one new daemon, the snapshot restored.
    let info = manager
        .call(&session, "session.info", json!({}))
        .expect("recover");
    assert_eq!(info["_recovered"], true, "{info}");
    assert_ne!(info["pid"], json!(pid));
    assert_eq!(info["pid"], json!(daemon_pid(&manager, &session)));
    assert!(manager.stop(&session).unwrap());
}

/// Unix only: Windows cannot remove a folder whose lock file a live daemon holds open.
#[cfg(unix)]
#[test]
fn a_removed_runtime_folder_ends_its_daemon_and_the_next_start_runs_one() {
    let tmp = Tmp::new("root");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-root");
    manager.ensure_running(&session).expect("daemon");
    let pid = daemon_pid(&manager, &session);

    // What logind does to /run/user/<uid> at the last logout, or a cleaner to /tmp.
    std::fs::remove_dir_all(&manager.runtime_root).unwrap();
    wait_for("the daemon exits", Duration::from_secs(10), || {
        process_gone(pid)
    });

    manager.ensure_running(&session).expect("a new daemon");
    let sessions = manager.list_sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert!(sessions[0].running);
    assert_ne!(sessions[0].pid, Some(pid));
    assert!(manager.stop(&session).unwrap());
}

#[test]
fn stop_waits_for_a_busy_daemon_without_signalling_it() {
    let tmp = Tmp::new("busy");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-busy");
    let client = manager.ensure_running(&session).expect("daemon");
    let pid = daemon_pid(&manager, &session);
    let busy = std::thread::spawn(move || {
        client.call(
            "script.run",
            json!({"code": "const t0 = Date.now();\nwhile (Date.now() - t0 < 3000) {}\nreturn 1;", "timeout_ms": 120_000}),
        )
    });
    std::thread::sleep(Duration::from_millis(500));

    let outcome = manager.stop_with(&session, false).expect("stop");
    assert!(outcome.was_running && outcome.stopped, "{outcome:?}");
    assert_eq!(outcome.pid, Some(pid));
    assert_eq!(manager.liveness(&session).unwrap(), Liveness::Gone);
    // The running command finished (or was cancelled) before the daemon exited.
    let _ = busy.join().expect("script thread");
}

/// Every process with a descriptor open on `path` (it may be unlinked already). Unix only:
/// Windows has no /proc and no lsof.
#[cfg(unix)]
fn processes_with_open(path: &Path) -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let wanted = path.to_string_lossy().into_owned();
        let mut out = Vec::new();
        for proc_dir in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(fds) = std::fs::read_dir(proc_dir.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                if let Ok(target) = std::fs::read_link(fd.path())
                    && target.to_string_lossy().starts_with(&wanted)
                {
                    out.push(format!("{} -> {}", fd.path().display(), target.display()));
                }
            }
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = std::process::Command::new("lsof")
            .args(["-t", "--"])
            .arg(path)
            .output()
            .expect("lsof");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }
}

#[cfg(unix)]
#[test]
fn after_a_stop_no_process_keeps_the_session_lock_open() {
    let tmp = Tmp::new("fds");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-fds");
    let client = manager.ensure_running(&session).expect("daemon");
    let lock = manager.life_lock_path(&session).unwrap();
    client
        .call("script.run", json!({"code": "D.objects.length"}))
        .expect("script.run");
    client
        .call("snapshot.save", json!({}))
        .expect("snapshot.save");
    let blend = tmp.0.join("saved.blend");
    client
        .call("session.save", json!({"path": blend, "copy": true}))
        .expect("session.save");
    assert_eq!(processes_with_open(&lock).len(), 1, "only the daemon");

    assert!(manager.stop(&session).unwrap());
    assert_eq!(processes_with_open(&lock), Vec::<String>::new());
}

/// The `blender_*` session temp dirs Blender made in `dir`.
fn blender_temp_dirs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("blender_"))
        })
        .collect()
}

#[test]
fn blenders_temp_dir_is_in_the_sessions_scratch_and_a_killed_ones_goes_with_the_next_start() {
    let tmp = Tmp::new("tempdir");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-tempdir");
    manager.ensure_running(&session).expect("daemon");
    let pid = daemon_pid(&manager, &session);
    let own = manager.scratch().join(format!("{session}-{pid}"));
    // Blender makes exactly one session temp dir at init: here, not in the system temp dir.
    let blender_tmp = blender_temp_dirs(&own);
    assert_eq!(blender_tmp.len(), 1, "{}: {blender_tmp:?}", own.display());

    let lock = manager.life_lock_path(&session).unwrap();
    ba_supervisor::signal(&lock, ba_supervisor::liveness::KILL).expect("kill the daemon");
    wait_for("the daemon exits", Duration::from_secs(10), || {
        process_gone(pid)
    });
    // Killed without teardown, Blender removed nothing; it is the session's to clean up.
    assert!(blender_tmp[0].is_dir());

    manager.ensure_running(&session).expect("the next start");
    assert!(
        !own.exists(),
        "the next start removes the killed daemon's scratch dir, Blender's temp dir included"
    );
    assert!(manager.stop(&session).unwrap());
}
