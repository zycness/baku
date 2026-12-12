//! Idle shutdown end to end, GPU-free except the last test: real supervised daemons
//! with a short `idle_shutdown_secs` must drop Blender (and its VRAM) on their own.
//!
//! Regression (the VRAM leak this file exists for): every socket connection used to
//! restart the idle window and an open connection used to block the shutdown, so the
//! liveness probe `ba daemon status` / `ba daemon list` sends (`session.ping`, to
//! every session in `list`'s case) kept every session on the machine alive as long as
//! anyone polled more often than `idle_shutdown_secs`, and a client that stayed
//! connected pinned its session forever. Monitoring is not work: only a command on the
//! actor or a job is.

use ba_supervisor::{SessionClient, SessionManager};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod common;

const PREFIX: &str = "teartest-idle-shutdown";
/// Short enough for a fast test, long enough that a slow host cannot mistake a
/// started daemon for an idle one.
const IDLE_SECS: u64 = 3;

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        Self(common::root(&format!("idle-shutdown-{tag}")))
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stops every session of the test's runtime dir, even on panic.
/// The pid holding the session's life lock: its running daemon.
fn daemon_pid(manager: &SessionManager, session: &str) -> u32 {
    manager
        .liveness(session)
        .unwrap()
        .pid()
        .expect("a running daemon")
}

/// True while `pid` holds the session's life lock.
#[allow(dead_code)]
fn runs(manager: &SessionManager, session: &str, pid: u32) -> bool {
    manager.liveness(session).unwrap().pid() == Some(pid)
}

/// Waits up to `timeout` until `pid` no longer holds the session's life lock.
#[allow(dead_code)]
fn wait_exit(manager: &SessionManager, session: &str, pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while runs(manager, session, pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

struct Cleanup(SessionManager);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for record in self.0.list_records() {
            let _ = self.0.stop(&record.session_id);
        }
    }
}

fn manager(root: &Path, idle_shutdown_secs: u64, gpu: bool) -> SessionManager {
    let config_file = root.join("config.json");
    std::fs::write(
        &config_file,
        json!({"idle_shutdown_secs": idle_shutdown_secs, "gpu": gpu}).to_string(),
    )
    .unwrap();
    let base = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("cache")),
        idle_shutdown_secs,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    manager.set_daemon_launcher(
        ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BAKU_CONFIG", config_file.as_os_str()),
    );
    manager.set_init_gpu(gpu);
    manager
}

fn call(client: &SessionClient, cmd: &str, params: Value) -> Value {
    client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"))
}

/// `ba daemon status` on one session: the supervisor's liveness probe.
fn status(manager: &SessionManager, session: &str) -> Value {
    serde_json::to_value(manager.status(session).expect("status")).expect("status json")
}

/// The daemon's log, read from the path its record named before it exited: a clean
/// shutdown removes that record, so looking it up afterwards finds nothing.
fn log_at(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Waits for `pid` while polling `ba daemon status`, as a monitoring agent does.
/// Returns how long it took, or `None` when the daemon was still running.
fn wait_gone_while_polling(
    manager: &SessionManager,
    session: &str,
    pid: u32,
    bound: Duration,
) -> Option<Duration> {
    let started = Instant::now();
    while started.elapsed() < bound {
        let _ = status(manager, session);
        if !runs(manager, session, pid) {
            return Some(started.elapsed());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

/// The regression: polling `ba daemon status` (its `session.ping` probe) must not
/// keep an unused session alive, however often it is polled.
#[test]
fn idle_shutdown_fires_while_a_monitor_polls() {
    let tmp = Tmp::new("poll");
    let manager = manager(&tmp.0, IDLE_SECS, false);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-poll");
    let client = manager.ensure_running(&session).expect("session daemon");
    let record = manager.read_record(&session).expect("record");
    let pid = daemon_pid(&manager, &session);
    let log_file = record.log_file.clone();
    // A command, so the idle window measured below starts here and not at boot.
    call(&client, "session.info", json!({}));
    drop(client);

    let bound = Duration::from_secs(10 * IDLE_SECS);
    let took = wait_gone_while_polling(&manager, &session, pid, bound).unwrap_or_else(|| {
        panic!(
            "daemon {pid} was still running {bound:?} after its last command with a {IDLE_SECS}s \
             idle limit, polled by ba daemon status meanwhile"
        )
    });
    assert!(
        took >= Duration::from_secs(IDLE_SECS),
        "the daemon went away after {took:?}, before its {IDLE_SECS}s idle limit"
    );
    let log = log_at(&log_file);
    assert!(
        log.contains("idle timeout"),
        "the daemon must log why it shut down: {log}"
    );
    // A clean exit drops the daemon's own registry entry (Bug #9): no stale record stays
    // behind for the next `ba daemon status` / `list` to find dead.
    assert!(
        manager.read_record(&session).is_none(),
        "an idle-shutdown daemon must remove its own session record"
    );
    let after = status(&manager, &session);
    assert_eq!(after["running"], json!(false), "{after}");
}

/// A client that stays connected without sending anything is not work either: it used
/// to pin its session (and its VRAM) for as long as it lived.
#[test]
fn an_open_connection_does_not_hold_an_idle_session() {
    let tmp = Tmp::new("conn");
    let manager = manager(&tmp.0, IDLE_SECS, false);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-conn");
    let client = manager.ensure_running(&session).expect("session daemon");
    let record = manager.read_record(&session).unwrap();
    let pid = daemon_pid(&manager, &session);
    call(&client, "session.info", json!({}));
    // A connection of its own, open and silent for longer than the idle limit, as a
    // long-lived client (the MCP server) holds one between calls.
    let held = ba_protocol::transport::connect(&record.socket_path).expect("connect");
    drop(client);

    assert!(
        wait_exit(&manager, &session, pid, Duration::from_secs(10 * IDLE_SECS)),
        "daemon {pid} outlived its {IDLE_SECS}s idle limit while a client held an idle connection"
    );
    drop(held);
}

/// Work restarts the idle window: a session used every second stays up well past the
/// limit, and shuts down only once the work stops.
#[test]
fn work_restarts_the_idle_window() {
    let tmp = Tmp::new("busy");
    let manager = manager(&tmp.0, IDLE_SECS, false);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-busy");
    let client = manager.ensure_running(&session).expect("session daemon");
    let pid = daemon_pid(&manager, &session);

    let busy_until = Instant::now() + Duration::from_secs(2 * IDLE_SECS + 1);
    let mut last_call = Instant::now();
    while Instant::now() < busy_until {
        assert!(
            runs(&manager, &session, pid),
            "the daemon shut down while commands kept coming ({IDLE_SECS}s idle limit)"
        );
        call(&client, "session.info", json!({}));
        last_call = Instant::now();
        std::thread::sleep(Duration::from_millis(500));
    }
    drop(client);
    assert!(
        wait_exit(&manager, &session, pid, Duration::from_secs(10 * IDLE_SECS)),
        "daemon {pid} never shut down after the work stopped"
    );
    assert!(
        last_call.elapsed() >= Duration::from_secs(IDLE_SECS),
        "the daemon was gone {:?} after the last command ({IDLE_SECS}s idle limit)",
        last_call.elapsed()
    );
    assert!(
        manager.read_record(&session).is_none(),
        "an idle-shutdown daemon must remove its own session record"
    );
}

/// `idle_shutdown_secs = 0` (`--idle-shutdown 0`) means never.
#[test]
fn idle_shutdown_zero_never_fires() {
    let tmp = Tmp::new("never");
    let manager = manager(&tmp.0, 0, false);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-never");
    let client = manager.ensure_running(&session).expect("session daemon");
    let pid = daemon_pid(&manager, &session);
    drop(client);

    assert!(
        !wait_exit(&manager, &session, pid, Duration::from_secs(3 * IDLE_SECS)),
        "daemon {pid} shut down although idle shutdown is disabled"
    );
    let st = status(&manager, &session);
    assert_eq!(st["running"], json!(true), "{st}");
    assert_eq!(st["idle_timeout_secs"], json!(0), "{st}");
}

/// `ba daemon status` / `ba daemon list` answer how long a session has really been
/// unused and what its GPU state is, in `session.info`'s shape.
#[test]
fn status_reports_idle_seconds_and_the_gpu_state() {
    let tmp = Tmp::new("fields");
    let manager = manager(&tmp.0, 600, false);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-fields");
    let client = manager.ensure_running(&session).expect("session daemon");

    let info = call(&client, "session.info", json!({}));
    let fresh = status(&manager, &session);
    assert_eq!(
        fresh["gpu"], info["gpu"],
        "daemon status gpu must be session.info's gpu, not a second shape: {fresh}"
    );
    assert_eq!(fresh["gpu"]["enabled"], json!(false), "{fresh}");
    assert_eq!(fresh["gpu"]["backend"], json!("NONE"), "{fresh}");
    assert!(
        fresh["gpu"]["reason"].is_string(),
        "a GPU-free session says why: {fresh}"
    );
    let first = fresh["idle_seconds"].as_f64().expect("idle_seconds");
    assert!(first < 5.0, "a freshly used session is not idle: {fresh}");

    // Monitoring does not count as use, so idleness grows while only status polls.
    std::thread::sleep(Duration::from_secs(2));
    let grown = status(&manager, &session)["idle_seconds"]
        .as_f64()
        .expect("idle_seconds");
    assert!(
        grown >= first + 1.5,
        "idle_seconds must grow while the session is only polled: {first} -> {grown}"
    );

    // A command is use: idleness drops back.
    call(&client, "session.info", json!({}));
    let after = status(&manager, &session)["idle_seconds"]
        .as_f64()
        .expect("idle_seconds");
    assert!(
        after < grown,
        "idle_seconds must drop after a command: {grown} -> {after}"
    );
    assert!(after < 2.0, "idle_seconds right after a command: {after}");
}

/// A session busy with a long command or job is not idle while the work runs: the audit
/// read "slot held 291 s, idle 311 s" as idle sessions holding the GPU, when those sessions
/// were rendering. `idle_seconds` is 0 until the work ends, and only then grows.
#[test]
fn idle_seconds_is_zero_while_a_command_or_job_runs() {
    let tmp = Tmp::new("running");
    let manager = manager(&tmp.0, 600, false);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-running");
    let client = manager.ensure_running(&session).expect("session daemon");
    call(&client, "session.info", json!({}));

    // A command that keeps the actor busy for seconds, as render.sequence does for minutes:
    // the program reports it started, then spins in its VM. Probed meanwhile, the session
    // is not idle.
    let marker = tmp.0.join("command-started");
    let root = tmp.0.clone();
    let busy = client.clone();
    let command = std::thread::spawn(move || {
        busy.call(
            "script.run",
            json!({
                "code": "fs.write('command-started', 'x'); const end = Date.now() + 2500; while (Date.now() < end) {}",
                "root": root,
            }),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "the long command never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    probe_idle_zero_while(&manager, &session, || command.is_finished(), "command");
    command
        .join()
        .expect("long command thread")
        .expect("long command");
    std::thread::sleep(Duration::from_millis(1200));
    let grown = status(&manager, &session)["idle_seconds"]
        .as_f64()
        .expect("idle_seconds");
    assert!(
        grown >= 1.0,
        "idle_seconds must grow once the command finished: {grown}"
    );

    // A background job is work too, until it finishes.
    let job = call(
        &client,
        "daemon.selftest",
        json!({"steps": 20, "step_ms": 100, "background": true}),
    );
    let job_id = job["job_id"].as_str().expect("job_id").to_string();
    wait_until_running(&client, &job_id);
    probe_idle_zero_while(
        &manager,
        &session,
        || {
            let state = call(&client, "job.status", json!({"job_id": job_id}))["state"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            matches!(state.as_str(), "succeeded" | "failed" | "cancelled")
        },
        "job",
    );
    std::thread::sleep(Duration::from_millis(1200));
    let grown = status(&manager, &session)["idle_seconds"]
        .as_f64()
        .expect("idle_seconds");
    assert!(
        grown >= 1.0,
        "idle_seconds must grow once the job finished: {grown}"
    );
}

/// Waits until the queued job is running: only then is the session busy with it.
fn wait_until_running(client: &SessionClient, job_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let view = call(client, "job.status", json!({ "job_id": job_id }));
        match view["state"].as_str() {
            // A step done: the job is executing, not merely marked running.
            Some("running") if view["frames_done"].as_u64().unwrap_or(0) > 0 => return,
            Some("succeeded") | Some("failed") | Some("cancelled") => {
                panic!("job {job_id} finished before it could be seen running: {view}")
            }
            _ => {}
        }
        assert!(Instant::now() < deadline, "job {job_id} never started");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Polls `ba daemon status` while `finished` is false and asserts the session reports idle 0
/// throughout, as a client asking during a long render sees it.
fn probe_idle_zero_while(
    manager: &SessionManager,
    session: &str,
    mut finished: impl FnMut() -> bool,
    what: &str,
) {
    let mut probes = 0;
    while !finished() {
        let st = status(manager, session);
        let idle = st["idle_seconds"]
            .as_f64()
            .unwrap_or_else(|| panic!("{what}: no idle_seconds in {st}"));
        if idle > 0.0 {
            // A probe can be answered in the moment the work ends; that is not a lie.
            if finished() {
                break;
            }
            panic!("a session running a {what} reported idle {idle}s: {st}");
        }
        probes += 1;
        std::thread::sleep(Duration::from_millis(150));
    }
    assert!(
        probes >= 2,
        "the {what} finished before it could be seen running ({probes} probes)"
    );
}

/// A long-lived client that keeps its connection open between calls (the MCP server)
/// must survive the idle shutdown of the daemon it was talking to: its next call goes
/// to a fresh one instead of failing.
#[test]
fn an_mcp_client_reconnects_after_the_idle_shutdown() {
    use ba_mcp::{RpcClient, SessionClient, SessionClientOptions};

    let tmp = Tmp::new("mcp");
    let manager = manager(&tmp.0, IDLE_SECS, false);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-mcp");
    // The session daemon has the test's short idle limit; the MCP client only joins it
    // (and starts one itself when it is gone, with its own launch config).
    let started = manager.ensure_running(&session).expect("session daemon");
    let first = daemon_pid(&manager, &session);
    drop(started);
    let mut client = SessionClient::new(SessionClientOptions {
        session_id: session.clone(),
        runtime_dir: Some(manager.runtime_root.clone()),
        daemon_bin: Some(PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"))),
        respect_env: false,
        ..SessionClientOptions::default()
    });
    let joined = client
        .call("session.info", json!({}))
        .expect("first call joins the running daemon");
    assert_eq!(
        joined["pid"].as_u64().expect("pid") as u32,
        first,
        "the MCP client must join the running session: {joined}"
    );

    assert!(
        wait_exit(
            &manager,
            &session,
            first,
            Duration::from_secs(10 * IDLE_SECS)
        ),
        "daemon {first} outlived its {IDLE_SECS}s idle limit while the MCP client stayed connected"
    );
    let info = client
        .call("session.info", json!({}))
        .expect("the next call reconnects instead of failing");
    let second = info["pid"].as_u64().expect("pid") as u32;
    assert_ne!(second, first, "the call must run on a fresh daemon: {info}");
    client.close();
}

/// An eligible idle GPU scene remains addressable as parked. Its worker,
/// socket and GPU context retire at the configured idle deadline.
///
///   cargo test -p ba-daemon --test idle_shutdown -- --ignored --test-threads=1
#[test]
#[ignore = "needs the GPU"]
fn gpu_idle_shutdown_releases_vram() {
    let tmp = Tmp::new("gpuvram");
    let manager = manager(&tmp.0, IDLE_SECS, true);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-gpu");
    let client = manager
        .ensure_running(&session)
        .expect("GPU session daemon");
    let record = manager.read_record(&session).expect("record");
    let pid = daemon_pid(&manager, &session);
    let log_file = record.log_file.clone();

    let ping = call(&client, "session.ping", json!({"init_gpu": true}));
    assert_eq!(ping["gpu"]["enabled"], json!(true), "{ping}");
    let held =
        ba_supervisor::vram::process_vram_mib().map(|used| used.get(&pid).copied().unwrap_or(0));
    if let Some(mib) = held {
        assert!(mib > 0, "expected a GPU context before idle expiry");
    }
    drop(client);
    let start = Instant::now();
    assert!(
        wait_exit(&manager, &session, pid, Duration::from_secs(10 * IDLE_SECS)),
        "GPU daemon {pid} outlived its {IDLE_SECS}s idle limit (holding {held:?} MiB)"
    );
    let log = log_at(&log_file);
    assert!(log.contains("parked on idle timeout"), "{log}");
    assert!(!record.socket_path.exists());
    assert!(
        manager.read_record(&session).is_none(),
        "the retired worker kept its physical record"
    );
    let listed = ba_supervisor::logical::list(&manager.runtime_root).unwrap();
    assert_eq!(listed["sessions"], json!([session]), "{listed}");
    assert_eq!(
        listed["entries"],
        json!([{"session":session,"state":"parked"}]),
        "{listed}"
    );
    assert!(
        !manager.liveness(&session).unwrap().is_alive(),
        "listing woke the scene"
    );
    eprintln!(
        "idle timeout: worker {pid} exited in {:?}, {listed}",
        start.elapsed()
    );
    if let Some(mib) = held {
        // Driver accounting may trail process exit.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = ba_supervisor::vram::process_vram_mib()
                .map(|used| used.get(&pid).copied().unwrap_or(0));
            if left == Some(0) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "exited worker {pid} VRAM: {left:?} MiB"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        eprintln!("idle worker {pid}: {mib} -> 0 MiB");
    }
}
