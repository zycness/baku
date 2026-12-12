//! RS-14 supervisor, crash recovery and shared cache tests.
//!
//! All daemons here are a tiny in-process fake: the test binary re-executes
//! itself with BA_FAKE_DAEMON=1 and serves the real ba_protocol framing, so the
//! supervisor is exercised end-to-end without linking Blender or touching a GPU.
//!

use ba_protocol::platform::OwnerOnly;
use ba_protocol::transport;
use ba_supervisor::ba_protocol::error::ErrorBody;
use ba_supervisor::ba_protocol::{
    CommandError, ErrorCode, Request, Response, read_frame, write_frame,
};
use ba_supervisor::boot::{self, Stage};
use ba_supervisor::serde_json::{self, Value, json};
use ba_supervisor::{
    DaemonLauncher, LifeLock, Liveness, SessionManager, SessionRecord, SessionState, Signalled,
    SupervisorError, life_lock_path, resolve_runtime_root, signal, validate_session_id, wait_gone,
};
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Fake daemon (the child half of the test binary)
// ---------------------------------------------------------------------------

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

#[test]
fn fake_daemon_entry() {
    if std::env::var_os("BA_FAKE_DAEMON").is_none() {
        return;
    }
    // Die with the test process. The SessionCleanup guard stops these daemons
    // on panic, but cannot run when the harness is killed (SIGKILL, OOM), and
    // they are reparented once the test process is gone. A parent-death signal
    // is not usable here: the supervisor may spawn the daemon from a short-lived
    // helper thread, and PR_SET_PDEATHSIG tracks that thread, not the process.
    #[cfg(unix)]
    let parent = unsafe { libc::getppid() };
    #[cfg(unix)]
    if parent == 1 {
        std::process::exit(0);
    }
    let args: Vec<String> = std::env::args().collect();
    boot::enter(Stage::Setup);
    let socket = arg_value(&args, "--socket").expect("fake daemon needs --socket");
    let session_id = arg_value(&args, "--session").unwrap_or_else(|| "fake".to_string());
    let token = arg_value(&args, "--token");
    let idle = arg_value(&args, "--idle-timeout");
    #[cfg(unix)]
    if std::env::var_os("BA_FAKE_STUBBORN").is_some() {
        // A daemon stuck in a long command: SIGTERM does nothing, only SIGKILL ends it.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }

    if let Some(path) = std::env::var_os("BA_FAKE_ARGV_FILE") {
        let payload = json!({
            "args": args,
            "session_id": session_id,
            "idle_timeout": idle,
            "cache_dir": std::env::var("BAKU_CACHE_DIR").ok(),
            "runtime_dir": std::env::var("BAKU_RUNTIME_DIR").ok(),
            "idle_env": std::env::var("BAKU_IDLE_SHUTDOWN_SECS").ok(),
            "token_env": std::env::var("BAKU_TOKEN").ok(),
            "session_env": std::env::var("BAKU_SESSION").ok(),
            "pool_gpu": std::env::var("BAKU_GPU").ok(),
            "max_vram_mb": std::env::var("BAKU_MAX_VRAM_MB").ok(),
        });
        let _ = fs::write(path, serde_json::to_vec_pretty(&payload).unwrap());
    }

    // Like ba-daemon: the session's life lock first, held for the daemon's life. The planted
    // variant takes a bare flock, without LifeLock's close-in-forked-children.
    boot::enter(Stage::Lock);
    let runtime_root = resolve_runtime_root(None);
    let lock_path = life_lock_path(&runtime_root, &session_id);
    #[cfg(windows)]
    let bare: Option<fs::File> = None;
    #[cfg(unix)]
    let bare = std::env::var_os("BA_FAKE_BARE_FLOCK").is_some().then(|| {
        use std::os::fd::AsRawFd;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .expect("bare lock file");
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        fs::write(
            &lock_path,
            json!({"pid": std::process::id(), "started_at": 0.0}).to_string(),
        )
        .unwrap();
        file
    });
    let life = bare
        .is_none()
        .then(|| LifeLock::acquire(&lock_path).expect("fake daemon life lock"));
    // BA_FAKE_BOOT slows, ends or blocks the boot in its 'blender' stage.
    boot::enter(Stage::Blender);
    match std::env::var("BA_FAKE_BOOT").as_deref() {
        Ok("exit") => {
            eprintln!("fake blender init failed");
            std::process::exit(3);
        }
        Ok("stall") => {
            eprintln!("fake blender init blocked");
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        Ok(spin) if spin.starts_with("spin:") => {
            // Busy for that long, as a Blender init on a loaded machine is.
            let busy = Duration::from_secs(spin["spin:".len()..].parse().unwrap());
            let started = Instant::now();
            let mut work = 0u64;
            while started.elapsed() < busy {
                work = std::hint::black_box(work.wrapping_mul(31).wrapping_add(7));
            }
        }
        _ => {}
    }
    boot::enter(Stage::Socket);
    let _ = fs::remove_file(&socket);
    let listener = transport::bind(Path::new(&socket)).expect("bind fake daemon socket");
    #[cfg(unix)]
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(0o600));
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    println!("READY {socket}");

    let objects = Arc::new(AtomicI64::new(0));
    let shutdown = Arc::new(AtomicBool::new(false));
    while !shutdown.load(Ordering::SeqCst) {
        #[cfg(unix)]
        if unsafe { libc::getppid() } != parent {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                let objects = Arc::clone(&objects);
                let shutdown = Arc::clone(&shutdown);
                let session_id = session_id.clone();
                let token = token.clone();
                std::thread::spawn(move || {
                    fake_handle(stream, &session_id, token.as_deref(), &objects, &shutdown);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
    drop(listener);
    // A clean exit, like ba-daemon's: socket, record, the session's snapshot dirs (the daemon
    // holds the lock, so every one is its own or a gone predecessor's), then the lock.
    let _ = fs::remove_file(&socket);
    let _ = fs::remove_file(
        runtime_root
            .join("sessions")
            .join(format!("{session_id}.json")),
    );
    let prefix = format!("{session_id}-");
    for entry in fs::read_dir(ba_protocol::platform::scratch_dir_in(&runtime_root))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name
            .strip_prefix(&prefix)
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    if let Some(life) = life {
        life.release();
    }
    drop(bare);
}

fn fake_handle(
    mut stream: transport::Stream,
    session_id: &str,
    token: Option<&str>,
    objects: &AtomicI64,
    shutdown: &AtomicBool,
) {
    let mut reader = match stream.try_clone() {
        Ok(reader) => reader,
        Err(_) => return,
    };
    loop {
        let request: Request = match read_frame(&mut reader) {
            Ok(Some(request)) => request,
            _ => return,
        };
        if let Some(expected) = token
            && request.token.as_deref() != Some(expected)
        {
            let body = CommandError::new(ErrorCode::AuthError, "invalid token")
                .with_hint("Use the token from the session registry (mode 0600).")
                .to_body();
            let _ = write_frame(&mut stream, &Response::err(request.id.clone(), body, 0.0));
            continue;
        }
        let mut shut = false;
        let response = match request.cmd.as_str() {
            "session.ping" => Response::ok(
                request.id.clone(),
                json!({
                    "pong": true,
                    "session_id": session_id,
                    "blender_version": "5.3.0-test",
                    "uptime_s": 0.012,
                    "pid": std::process::id(),
                    // A current daemon; a stubborn one never takes session.shutdown.
                    "stopping": false,
                    "protocol": ba_supervisor::ba_protocol::PROTOCOL_VERSION,
                }),
                0.0,
            ),
            "session.info" => Response::ok(
                request.id.clone(),
                json!({
                    "session_id": session_id,
                    "pid": std::process::id(),
                    "objects_count": objects.load(Ordering::SeqCst),
                    "command_count": 0,
                }),
                0.0,
            ),
            "session.open" => {
                let path = request
                    .params
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if path.is_empty() || !Path::new(path).is_file() {
                    Response::err(
                        request.id.clone(),
                        ErrorBody {
                            code: ErrorCode::NotFound,
                            message: format!("blend file not found: {path}"),
                            fix_hint: Some("Check the snapshot path and retry.".to_string()),
                            details: None,
                        },
                        0.0,
                    )
                } else {
                    objects.store(1, Ordering::SeqCst);
                    Response::ok(
                        request.id.clone(),
                        json!({"path": path, "object_count": 1}),
                        0.0,
                    )
                }
            }
            "snapshot.save" => Response::ok(
                request.id.clone(),
                json!({"path": request.params.get("path").cloned().unwrap_or(Value::Null), "bytes": 64}),
                0.0,
            ),
            "session.shutdown" => {
                shut = std::env::var_os("BA_FAKE_STUBBORN").is_none();
                Response::ok(
                    request.id.clone(),
                    json!({"bye": true, "session_id": session_id}),
                    0.0,
                )
            }
            // A child forked without exec (it shares the daemon's open files), then the
            // daemon dies; the child sleeps on and reports its pid first.
            #[cfg(unix)]
            "test.fork_then_die" => {
                let child = unsafe { libc::fork() };
                if child == 0 {
                    unsafe {
                        libc::sleep(5);
                        libc::_exit(0);
                    }
                }
                let _ = write_frame(
                    &mut stream,
                    &Response::ok(request.id.clone(), json!({"child": child}), 0.0),
                );
                unsafe { libc::_exit(0) };
            }
            "test.crash_once" => {
                let marker = std::env::var_os("BA_FAKE_CRASH_MARKER");
                if let Some(marker) = marker
                    && !Path::new(&marker).exists()
                {
                    let _ = fs::write(&marker, b"crashed");
                    std::process::exit(0);
                }
                Response::ok(request.id.clone(), json!({"crashed": false}), 0.0)
            }
            "test.echo" => {
                let mut object = match request.params {
                    Value::Object(map) => map,
                    other => {
                        let mut map = serde_json::Map::new();
                        map.insert("params".to_string(), other);
                        map
                    }
                };
                object.insert(
                    "worker_session".to_string(),
                    Value::String(session_id.to_string()),
                );
                object.insert("worker_pid".to_string(), json!(std::process::id()));
                Response::ok(request.id.clone(), Value::Object(object), 0.0)
            }
            "render.frame" | "render.sequence" => Response::ok(
                request.id.clone(),
                json!({"ok": true, "worker_session": session_id, "preset": "eevee_fast"}),
                0.0,
            ),
            other => {
                let body = CommandError::new(
                    ErrorCode::UnknownCommand,
                    format!("unknown command {other}"),
                )
                .with_hint("Call ba commands to list supported commands.")
                .to_body();
                Response::err(request.id.clone(), body, 0.0)
            }
        };
        if write_frame(&mut stream, &response).is_err() {
            return;
        }
        if shut {
            shutdown.store(true, Ordering::SeqCst);
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = transport::test_root().join(format!(
            "ba-rs14-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct SessionCleanup {
    manager: SessionManager,
}

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        for status in self.manager.list_sessions() {
            let _ = self.manager.stop(&status.session_id);
            if let Ok(lock) = self.manager.life_lock_path(&status.session_id)
                && let Ok(Signalled::Sent(_)) = signal(&lock, ba_supervisor::liveness::KILL)
            {
                wait_gone(&lock, Instant::now() + Duration::from_secs(5));
            }
        }
    }
}

fn fake_launcher(argv_file: Option<&Path>) -> DaemonLauncher {
    let exe = std::env::current_exe().expect("current test executable");
    let args: Vec<OsString> = vec![
        "--exact".into(),
        "fake_daemon_entry".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
        // Everything after -- is ignored by libtest; supervisor appends its daemon args.
        "--".into(),
    ];
    let mut launcher = DaemonLauncher {
        program: Some(exe),
        args,
        env: Vec::new(),
    };
    launcher.env.push(("BA_FAKE_DAEMON".into(), "1".into()));
    if let Some(path) = argv_file {
        launcher
            .env
            .push(("BA_FAKE_ARGV_FILE".into(), path.as_os_str().to_os_string()));
    }
    launcher
}

fn test_manager(root: &Path) -> SessionManager {
    let config = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("shared-cache")),
        idle_shutdown_secs: 321,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.to_path_buf()), config);
    manager.set_daemon_launcher(fake_launcher(None));
    manager
}

/// The pid holding the session's life lock: its running daemon.
fn holder(manager: &SessionManager, session_id: &str) -> Option<u32> {
    manager.liveness(session_id).unwrap().pid()
}

/// Wait until no daemon of the session runs (its life lock is released).
fn wait_dead(manager: &SessionManager, session_id: &str) {
    let lock = manager.life_lock_path(session_id).unwrap();
    assert!(
        wait_gone(&lock, Instant::now() + Duration::from_secs(10)),
        "the daemon of {session_id} did not exit"
    );
}

/// SIGKILL the session's daemon and wait until the kernel released its lock; returns its pid.
fn sigkill(manager: &SessionManager, session_id: &str) -> u32 {
    let pid = holder(manager, session_id).expect("a running daemon");
    let lock = manager.life_lock_path(session_id).unwrap();
    assert!(matches!(
        signal(&lock, ba_supervisor::liveness::KILL),
        Ok(Signalled::Sent(_))
    ));
    wait_dead(manager, session_id);
    pid
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn write_stale_record(manager: &SessionManager, record: &SessionRecord) {
    manager.ensure_dirs().expect("runtime dirs");
    let path = manager
        .record_path(&record.session_id)
        .expect("record path");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .owner_only()
        .open(path)
        .expect("write stale record");
    use std::io::Write as _;
    file.write_all(&serde_json::to_vec(record).unwrap())
        .unwrap();
}

// ---------------------------------------------------------------------------
// Session registry / lifecycle
// ---------------------------------------------------------------------------

#[test]
fn session_lifecycle_and_registry() {
    let tmp = TempDir::new("lifecycle");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let client = manager.ensure_running("alpha").expect("ensure alpha");
    let pong = client.call_simple("session.ping").expect("ping");
    assert_eq!(pong["pong"], true);
    assert_eq!(pong["session_id"], "alpha");

    let record_path = manager.record_path("alpha").unwrap();
    assert!(record_path.is_file());
    #[cfg(unix)]
    assert_eq!(mode(&record_path), 0o600, "state JSON must be 0600");
    let record: SessionRecord =
        serde_json::from_slice(&fs::read(&record_path).unwrap()).expect("record json");
    assert_eq!(record.session_id, "alpha");
    assert!(!record.token.is_empty());
    let pid = holder(&manager, "alpha").expect("alpha holds its lock");
    assert!(record.started_at > 0.0);
    assert!(record.socket_path.exists());
    assert!(record.log_file.exists());
    assert!(record.last_snapshot_path.is_none());

    // A separate manager (a second CLI invocation) must reuse the warm daemon.
    let manager2 = test_manager(tmp.path());
    let second = manager2.ensure_running("alpha").expect("reuse alpha");
    let info = second.call_simple("session.info").expect("info");
    assert_eq!(info["pid"].as_u64(), Some(u64::from(pid)));
    assert_eq!(info["session_id"], "alpha");

    let status = manager2.status("alpha").expect("status");
    assert!(status.running && status.healthy);
    assert_eq!(status.status, SessionState::Running);
    assert_eq!(status.pid, Some(pid));
    assert!(status.socket_exists);
    #[cfg(unix)]
    assert!(
        fs::metadata(&status.socket_path)
            .unwrap()
            .file_type()
            .is_socket()
    );
    #[cfg(windows)]
    assert!(transport::probe(&status.socket_path));
    #[cfg(unix)]
    assert_eq!(mode(&status.socket_path), 0o600);

    assert!(manager2.stop("alpha").expect("stop"));
    assert_eq!(
        holder(&manager2, "alpha"),
        None,
        "stop returns once the daemon is gone"
    );
    assert!(!manager2.life_lock_path("alpha").unwrap().exists());
    assert!(!record_path.exists());
    assert!(!record.socket_path.exists());
    let stopped = manager2.status("alpha").expect("status after stop");
    assert!(!stopped.running);
    assert_eq!(stopped.status, SessionState::NotFound);
    assert_eq!(stopped.pid, None);
    assert!(!manager2.stop("alpha").expect("second stop is a no-op"));
}

#[test]
fn stale_state_is_cleaned_and_reused_pid_is_never_killed() {
    let tmp = TempDir::new("stale");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.ensure_dirs().unwrap();

    // 1) A record with no lock held (a crash, or a reboot) + a stale socket placeholder.
    let stale_socket = manager.socket_path("stale").unwrap();
    fs::create_dir_all(stale_socket.parent().unwrap()).unwrap();
    fs::write(&stale_socket, b"stale socket placeholder").unwrap();
    write_stale_record(&manager, &stale_record(&manager, "stale"));
    assert_eq!(manager.liveness("stale").unwrap(), Liveness::Gone);

    let client = manager.ensure_running("stale").expect("recover stale");
    assert_eq!(client.ping().unwrap()["session_id"], "stale");
    assert!(holder(&manager, "stale").is_some());
    let fresh = manager.read_record("stale").expect("fresh record");
    #[cfg(unix)]
    assert!(
        fs::metadata(&fresh.socket_path)
            .unwrap()
            .file_type()
            .is_socket()
    );
    #[cfg(windows)]
    assert!(transport::probe(&fresh.socket_path));
    assert!(manager.stop("stale").unwrap());

    // 2) A lock file naming a live foreign process (ourselves) that holds no lock: gone, and
    // never signalled.
    let me = std::process::id();
    write_stale_record(&manager, &stale_record(&manager, "reused"));
    fs::write(
        manager.life_lock_path("reused").unwrap(),
        json!({"pid": me, "started_at": 1.0}).to_string(),
    )
    .unwrap();
    let client = manager
        .ensure_running("reused")
        .expect("replace the stale record");
    assert_eq!(client.ping().unwrap()["pong"], true);
    assert_ne!(holder(&manager, "reused"), Some(me));
    assert!(manager.stop("reused").unwrap());
}

/// A record left by a daemon that is gone (nobody holds the session's lock).
fn stale_record(manager: &SessionManager, session_id: &str) -> SessionRecord {
    SessionRecord {
        session_id: session_id.to_string(),
        socket_path: manager.socket_path(session_id).unwrap(),
        token: format!("{session_id}-token"),
        started_at: 1.0,
        log_file: manager.log_path(session_id).unwrap(),
        last_snapshot_path: None,
        protocol: ba_supervisor::ba_protocol::PROTOCOL_VERSION,
    }
}

#[test]
fn listing_reports_a_dead_session_once_and_prunes_its_record() {
    let tmp = TempDir::new("listprune");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.start("live").expect("start live");
    let live_record = manager.read_record("live").expect("live record");
    manager.ensure_dirs().unwrap();

    // A crashed daemon: its record and the socket it left behind, its lock released.
    let dead_socket = manager.socket_path("dead").unwrap();
    fs::write(&dead_socket, b"crashed socket placeholder").unwrap();
    write_stale_record(&manager, &stale_record(&manager, "dead"));

    // The listing that finds it reports it once, then removes the record and socket.
    let first = manager.list_sessions();
    let dead = first
        .iter()
        .find(|status| status.session_id == "dead")
        .expect("the dead session is reported by the listing that prunes it");
    assert!(dead.stale);
    assert!(!manager.record_path("dead").unwrap().exists());
    assert!(!dead_socket.exists());
    // Never a live session's record or socket.
    assert!(manager.record_path("live").unwrap().is_file());
    assert!(live_record.socket_path.exists());
    assert!(
        first
            .iter()
            .any(|status| status.session_id == "live" && status.running)
    );

    let second = manager.list_sessions();
    assert!(
        second.iter().all(|status| status.session_id != "dead"),
        "a pruned dead session is not listed again: {second:?}"
    );

    assert!(manager.stop("live").unwrap());
}

#[test]
fn a_pruned_record_keeps_crash_recovery_working() {
    let tmp = TempDir::new("prunedrecovery");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let session_id = format!("teartest-pruned-recovery{}", std::process::id());
    manager.start(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let snapshot = plant_shm_snapshot(&manager, &session_id, old_pid);
    sigkill(&manager, &session_id);

    // A listing prunes the crashed daemon's record and socket, and keeps its snapshots.
    let listed = manager.list_sessions();
    assert!(
        listed
            .iter()
            .any(|status| status.session_id == session_id && status.stale)
    );
    assert!(manager.read_record(&session_id).is_none());
    assert!(!manager.socket_path(&session_id).unwrap().exists());
    assert!(snapshot.is_file(), "a listing must keep the snapshots");

    // The next start still adopts the snapshot the pruned record used to point at.
    let (client, recovery) = manager
        .ensure_running_ex(&session_id)
        .expect("recover from the pruned record");
    let recovery = recovery.expect("recovery reported");
    assert_eq!(
        recovery["restored_snapshot"].as_str(),
        Some(snapshot.to_string_lossy().as_ref())
    );
    assert!(recovery["restore_error"].is_null(), "{recovery}");
    let info = client.call("session.info", json!({})).expect("info");
    assert_eq!(info["objects_count"], 1, "{info}");
    assert!(manager.stop(&session_id).unwrap());
}

#[test]
fn orphan_socket_without_registry_is_replaced() {
    let tmp = TempDir::new("orphan");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.ensure_dirs().unwrap();
    let socket = manager.socket_path("orphan").unwrap();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    fs::write(&socket, b"orphan").unwrap();

    let client = manager.ensure_running("orphan").expect("start over orphan");
    assert_eq!(client.ping().unwrap()["session_id"], "orphan");
    #[cfg(unix)]
    assert!(fs::metadata(&socket).unwrap().file_type().is_socket());
    #[cfg(windows)]
    assert!(transport::probe(&socket));
    assert!(manager.stop("orphan").unwrap());
}

#[test]
fn restart_replaces_the_daemon() {
    let tmp = TempDir::new("restart");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let first = manager.start("restartable").expect("start");
    let old_pid = first.pid.expect("pid");
    assert_eq!(holder(&manager, "restartable"), Some(old_pid));

    let second = manager.restart("restartable").expect("restart");
    assert!(second.running);
    assert_ne!(second.pid, Some(old_pid));
    assert_eq!(holder(&manager, "restartable"), second.pid);
    assert!(manager.stop("restartable").unwrap());
}

// ---------------------------------------------------------------------------
// Crash recovery
// ---------------------------------------------------------------------------

#[test]
fn call_autostarts_and_returns_plain_results() {
    let tmp = TempDir::new("autostart");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let pong = manager
        .call("ondemand", "session.ping", json!({}))
        .expect("autostart ping");
    assert_eq!(pong["pong"], true);
    assert_eq!(pong["session_id"], "ondemand");
    assert!(pong.get("_recovered").is_none());
    assert!(manager.status("ondemand").unwrap().running);

    let info = manager
        .call_with_recovery("ondemand", "session.info", json!({}))
        .expect("info");
    assert_eq!(info["session_id"], "ondemand");
    assert!(info.get("_recovered").is_none());
    assert!(manager.stop("ondemand").unwrap());
}

#[test]
fn sigkill_crash_recovery_respawns_and_reports_metadata() {
    let tmp = TempDir::new("crash");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    manager.start("crash").expect("start");
    let old_pid = sigkill(&manager, "crash");

    let result = manager
        .call("crash", "session.ping", json!({}))
        .expect("recover ping");
    assert_eq!(result["pong"], true);
    assert_eq!(result["_recovered"], true);
    assert!(result["_recovery"]["original_error"].as_str().is_some());
    let new_status = manager.status("crash").unwrap();
    assert!(new_status.running);
    assert_ne!(new_status.pid, Some(old_pid));
    assert_eq!(
        result["_recovery"]["new_pid"].as_u64(),
        new_status.pid.map(u64::from)
    );
    assert!(manager.stop("crash").unwrap());
}

#[test]
fn mid_command_crash_recovers_and_retries_once() {
    let tmp = TempDir::new("midcrash");
    let marker = tmp.path().join("crashed.marker");
    let mut manager = test_manager(tmp.path());
    manager.daemon.env.push((
        "BA_FAKE_CRASH_MARKER".into(),
        marker.as_os_str().to_os_string(),
    ));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    manager.start("midcrash").expect("start");
    let old_pid = manager.status("midcrash").unwrap().pid.unwrap();
    let result = manager
        .call("midcrash", "test.crash_once", json!({}))
        .expect("recover from mid-command crash");
    assert_eq!(result["_recovered"], true);
    assert_eq!(result["_recovery"]["cause"], "crash");
    assert_eq!(
        result["_recovery"]["new_pid"].as_u64(),
        manager.status("midcrash").unwrap().pid.map(u64::from)
    );
    assert_ne!(manager.status("midcrash").unwrap().pid, Some(old_pid));
    assert_eq!(result["crashed"], false, "retry runs on the fresh daemon");
    assert!(marker.is_file());
    assert!(manager.stop("midcrash").unwrap());
}

#[test]
fn crash_recovery_restores_last_snapshot() {
    let tmp = TempDir::new("restore");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let marker = tmp.path().join("marker.blend");
    fs::write(&marker, b"BLENDER-fake").unwrap();

    manager.start("restore").expect("start");
    let client = manager.ensure_running("restore").expect("client");
    let opened = client
        .call("session.open", json!({"path": marker.to_string_lossy()}))
        .expect("open marker");
    assert_eq!(opened["object_count"], 1);
    manager
        .remember_snapshot("restore", &marker)
        .expect("remember snapshot");
    let record = manager.read_record("restore").expect("record");
    assert_eq!(record.last_snapshot_path.as_deref(), Some(marker.as_path()));

    sigkill(&manager, "restore");

    let result = manager
        .call("restore", "session.info", json!({}))
        .expect("recovered info");
    assert_eq!(result["_recovered"], true);
    let expected = std::path::absolute(&marker).unwrap();
    assert_eq!(
        result["_recovery"]["restored_snapshot"].as_str(),
        Some(expected.to_string_lossy().as_ref())
    );
    assert!(result["_recovery"]["restore_error"].is_null());
    assert_eq!(result["objects_count"], 1);
    assert!(manager.stop("restore").unwrap());
}

#[test]
fn crash_recovery_preserves_shm_snapshot() {
    let tmp = TempDir::new("shmrestore");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let marker = tmp.path().join("marker.blend");
    fs::write(&marker, b"BLENDER-fake").unwrap();

    let session_id = format!("shmtest{}", std::process::id());
    manager.start(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let scratch_dir = manager.scratch().join(format!("{session_id}-{old_pid}"));
    fs::create_dir_all(&scratch_dir).expect("create scratch dir");
    let shm_snapshot = scratch_dir.join("snap-0001.blend");
    fs::copy(&marker, &shm_snapshot).expect("copy snapshot into shm");
    manager
        .remember_snapshot(&session_id, &shm_snapshot)
        .expect("remember");

    sigkill(&manager, &session_id);

    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("recover from shm snapshot");
    assert_eq!(result["_recovered"], true);
    assert_eq!(result["objects_count"], 1);
    assert!(
        shm_snapshot.is_file(),
        "crash cleanup must not delete tracked shm snapshots"
    );
    assert!(manager.stop(&session_id).unwrap());
    let _ = fs::remove_dir_all(&scratch_dir);
}

/// Plant a snapshot in the daemon's snapshot dir, as its snapshot.save would.
fn plant_shm_snapshot(manager: &SessionManager, session_id: &str, pid: u32) -> PathBuf {
    let dir = manager.scratch().join(format!("{session_id}-{pid}"));
    fs::create_dir_all(&dir).expect("create scratch dir");
    let snapshot = dir.join("snap-0001.blend");
    fs::write(&snapshot, b"BLENDER-fake").expect("write shm snapshot");
    snapshot
}

#[test]
fn stop_removes_crashed_snapshot_dirs_and_forgets_tracked_snapshot() {
    let tmp = TempDir::new("shmstop");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let session_id = format!("teartest-fix-lifecycle-stop{}", std::process::id());
    manager.start(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let snapshot = plant_shm_snapshot(&manager, &session_id, old_pid);
    manager
        .remember_snapshot(&session_id, &snapshot)
        .expect("remember");
    sigkill(&manager, &session_id);
    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("recover");
    assert_eq!(result["_recovered"], true);
    assert!(snapshot.is_file(), "recovery keeps the restored snapshot");

    assert!(manager.stop(&session_id).unwrap());
    assert!(
        !snapshot.parent().unwrap().exists(),
        "stop must remove the crashed daemon's snapshot dir"
    );
    assert!(manager.last_snapshot_path(&session_id).is_none());

    // A session started after the stop must not resurrect pre-stop state.
    manager.start(&session_id).expect("restart");
    sigkill(&manager, &session_id);
    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("recover again");
    assert_eq!(result["_recovered"], true);
    assert!(result["_recovery"]["restored_snapshot"].is_null());
    assert_eq!(result["objects_count"], 0);
    assert!(manager.stop(&session_id).unwrap());
}

#[test]
fn crash_recovery_restores_untracked_shm_snapshot() {
    // snapshot.save sent straight over the socket (ba CLI, MCP) is not tracked by
    // this manager; recovery still finds it in the crashed daemon's scratch dir.
    let tmp = TempDir::new("shmadopt");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let session_id = format!("teartest-fix-lifecycle-adopt{}", std::process::id());
    let client = manager.ensure_running(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let snapshot = plant_shm_snapshot(&manager, &session_id, old_pid);
    client.call("snapshot.save", json!({})).expect("save");
    assert!(manager.last_snapshot_path(&session_id).is_none());
    sigkill(&manager, &session_id);

    let (_client, recovery) = manager
        .ensure_running_ex(&session_id)
        .expect("ensure_running recovers");
    let recovery = recovery.expect("recovery reported");
    assert_eq!(
        recovery["restored_snapshot"].as_str(),
        Some(snapshot.to_string_lossy().as_ref())
    );
    let info = manager
        .call(&session_id, "session.info", json!({}))
        .expect("info");
    assert_eq!(info["objects_count"], 1);
    assert!(manager.stop(&session_id).unwrap());
    assert!(!snapshot.parent().unwrap().exists());
}

#[test]
fn crash_recovery_prefers_the_snapshot_another_process_tracked() {
    // Two supervisors of one session (say an embedder and the ba CLI): the record
    // written by the second wins over the first one's in-memory tracking.
    let tmp = TempDir::new("shmshared");
    let first = test_manager(tmp.path());
    let second = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: first.clone(),
    };
    let session_id = format!("teartest-fix-lifecycle-shared{}", std::process::id());
    first.start(&session_id).expect("start");
    let older = tmp.path().join("older.blend");
    let newer = tmp.path().join("newer.blend");
    fs::write(&older, b"BLENDER-fake").unwrap();
    fs::write(&newer, b"BLENDER-fake").unwrap();
    first.remember_snapshot(&session_id, &older).expect("first");
    second
        .remember_snapshot(&session_id, &newer)
        .expect("second");
    sigkill(&first, &session_id);

    let result = first
        .call(&session_id, "session.info", json!({}))
        .expect("recover");
    let expected = std::path::absolute(&newer).unwrap();
    assert_eq!(result["_recovery"]["restored_snapshot"], json!(expected));
    assert!(first.stop(&session_id).unwrap());
}

#[test]
fn clean_shutdown_discards_crashed_snapshot_dirs() {
    let tmp = TempDir::new("shmshutdown");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let session_id = format!("teartest-fix-lifecycle-shut{}", std::process::id());
    manager.start(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let snapshot = plant_shm_snapshot(&manager, &session_id, old_pid);
    sigkill(&manager, &session_id);
    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("recover");
    assert_eq!(result["_recovery"]["restored_snapshot"], json!(snapshot));

    // session.shutdown over the socket ends the session: the next start is fresh.
    let client = manager.ensure_running(&session_id).expect("client");
    client
        .call("session.shutdown", json!({}))
        .expect("shutdown");
    wait_dead(&manager, &session_id);
    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("fresh start");
    assert!(result["_recovery"]["restored_snapshot"].is_null());
    assert_eq!(result["objects_count"], 0);
    assert!(!snapshot.parent().unwrap().exists());
    assert!(manager.stop(&session_id).unwrap());
}

#[test]
fn remote_error_is_not_retried_as_a_crash() {
    let tmp = TempDir::new("remote");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.start("remote").expect("start");
    let pid = manager.status("remote").unwrap().pid.unwrap();
    let error = manager
        .call("remote", "not.a.command", json!({}))
        .expect_err("unknown command must fail");
    assert!(matches!(error, SupervisorError::Remote(_)));
    assert_eq!(
        manager.status("remote").unwrap().pid,
        Some(pid),
        "daemon must stay up"
    );
    assert!(manager.stop("remote").unwrap());
}

// ---------------------------------------------------------------------------
// Names, runtime roots and sockets
// ---------------------------------------------------------------------------

#[test]
fn session_id_validation() {
    for bad in ["", "../escape", "bad/id", "with space", &"x".repeat(65)] {
        assert!(
            validate_session_id(bad).is_err(),
            "{bad:?} should be rejected"
        );
    }
    for good in ["default", "a", "A0._-z", &"x".repeat(64)] {
        assert!(
            validate_session_id(good).is_ok(),
            "{good:?} should be accepted"
        );
    }
    let tmp = TempDir::new("ids");
    let manager = test_manager(tmp.path());
    assert!(manager.ensure_running("../escape").is_err());
    assert!(manager.status("bad/id").is_err());
}

#[test]
fn runtime_root_is_the_override_as_given_else_one_home_folder() {
    let explicit = transport::test_root().join("example");
    assert_eq!(resolve_runtime_root(Some(&explicit)), explicit);
    // Change the environment of a child only: sibling tests are spawning their own daemons.
    const CASE: &str = "BA_TEST_RUNTIME_CASE";
    let home = ba_protocol::platform::home_dir().expect("home");
    let override_dir = home.join("example-rt");
    match std::env::var(CASE).as_deref() {
        Ok("override") => assert_eq!(resolve_runtime_root(None), override_dir),
        Ok("home") => assert_eq!(resolve_runtime_root(None), home.join(".baku")),
        _ => {
            for case in ["override", "home"] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .env(CASE, case)
                    .env("XDG_RUNTIME_DIR", "/tmp/elsewhere")
                    .env_remove("BAKU_RUNTIME_DIR");
                if case == "override" {
                    child.env("BAKU_RUNTIME_DIR", &override_dir);
                }
                let out = child.output().unwrap();
                assert!(out.status.success(), "{out:?}");
            }
        }
    }
}

#[test]
fn long_socket_paths_use_a_short_name_in_the_runtime_folder() {
    let tmp = TempDir::new("longpath");
    // <root>/sockets/<id>.sock is over the limit, <root>/s/<hash>.sock is not.
    let root = tmp.path().join("r");
    let session = "x".repeat(64);
    let manager = test_manager(&root);
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let status = manager.start(&session).expect("start long path session");
    assert!(status.running);
    let socket_len = status.socket_path.as_os_str().as_encoded_bytes().len();
    assert!(
        socket_len <= ba_supervisor::MAX_SOCKET_PATH_BYTES,
        "socket path too long: {socket_len} bytes"
    );
    assert_eq!(status.socket_path.parent(), Some(root.join("s").as_path()));
    #[cfg(unix)]
    assert!(
        fs::metadata(&status.socket_path)
            .unwrap()
            .file_type()
            .is_socket()
    );
    #[cfg(windows)]
    assert!(transport::probe(&status.socket_path));
    assert_eq!(
        manager.call(&session, "session.ping", json!({})).unwrap()["pong"],
        true
    );
    assert!(manager.stop(&session).unwrap());
    assert!(!status.socket_path.exists());

    // A runtime folder too long for even the short name is refused, naming the override.
    let too_long = test_manager(&tmp.path().join("y".repeat(90)));
    let error = too_long.start("a").expect_err("too long");
    assert!(error.to_string().contains("BAKU_RUNTIME_DIR"), "{error}");
}

#[test]
fn list_sessions_and_unknown_status() {
    let tmp = TempDir::new("list");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    assert!(manager.list_sessions().is_empty());
    let unknown = manager.status("ghost").expect("unknown status");
    assert!(!unknown.running);
    assert_eq!(unknown.status, SessionState::NotFound);
    assert_eq!(unknown.pid, None);

    manager.start("alpha").expect("alpha");
    manager.start("beta").expect("beta");
    let sessions = manager.list_sessions();
    assert_eq!(
        sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    assert!(sessions.iter().all(|s| s.running));
    assert!(manager.stop("alpha").unwrap());
    assert!(manager.stop("beta").unwrap());
}

#[test]
fn concurrent_ensure_is_serialized_by_flock() {
    let tmp = TempDir::new("flock");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let pids = std::thread::scope(|scope| {
        let first = {
            let manager = &manager;
            scope.spawn(move || {
                let client = manager.ensure_running("shared").expect("thread a");
                client.ping().unwrap()["pid"].as_u64().unwrap()
            })
        };
        let second = {
            let manager = &manager;
            scope.spawn(move || {
                let client = manager.ensure_running("shared").expect("thread b");
                client.ping().unwrap()["pid"].as_u64().unwrap()
            })
        };
        vec![first.join().unwrap(), second.join().unwrap()]
    });
    assert_eq!(pids[0], pids[1], "both callers must share one daemon");
    assert_eq!(manager.list_sessions().len(), 1);
    assert!(manager.stop("shared").unwrap());
}

// ---------------------------------------------------------------------------
// Daemon configuration + shared shader cache
// ---------------------------------------------------------------------------

#[test]
fn daemon_receives_idle_timeout_and_cache_env() {
    let tmp = TempDir::new("argv");
    let argv_file = tmp.path().join("argv.json");
    let mut manager = test_manager(tmp.path());
    manager.set_daemon_launcher(fake_launcher(Some(&argv_file)));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    manager.start("configured").expect("start configured");
    let payload: Value = serde_json::from_slice(&fs::read(&argv_file).expect("argv file")).unwrap();
    let args: Vec<&str> = payload["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let value_after = |flag: &str| {
        args.iter()
            .position(|arg| *arg == flag)
            .and_then(|index| args.get(index + 1))
            .copied()
    };
    assert_eq!(value_after("--session"), Some("configured"));
    assert!(
        value_after("--token").is_none(),
        "token must pass via env, not argv"
    );
    assert_eq!(value_after("--idle-shutdown"), Some("321"));
    assert_eq!(
        payload["cache_dir"].as_str(),
        Some(manager.shader_cache().root.to_string_lossy().as_ref())
    );
    assert_eq!(
        payload["runtime_dir"].as_str(),
        Some(manager.runtime_root.to_string_lossy().as_ref())
    );
    assert_eq!(payload["idle_env"].as_str(), Some("321"));
    assert!(payload["token_env"].as_str().is_some());
    assert_eq!(payload["session_env"].as_str(), Some("configured"));
    assert!(manager.stop("configured").unwrap());
}

#[test]
fn shared_cache_stats_and_clear() {
    let tmp = TempDir::new("cache");
    let manager = test_manager(tmp.path());
    let cache = manager.shader_cache();
    cache.ensure().unwrap();
    let spirv = cache.root.join("blender/vk-spirv-cache");
    let cycles = cache.root.join("optix");
    fs::create_dir_all(&spirv).unwrap();
    fs::create_dir_all(&cycles).unwrap();
    fs::write(spirv.join("a.spv"), vec![0u8; 100]).unwrap();
    fs::write(spirv.join("b.spv"), vec![0u8; 50]).unwrap();
    fs::write(cycles.join("optix.ptx"), vec![0u8; 25]).unwrap();

    let stats = cache.stats().unwrap();
    assert_eq!(stats.files, 3);
    assert_eq!(stats.bytes, 175);
    let spirv_bucket = stats
        .buckets
        .iter()
        .find(|b| b.name == "blender/vk-spirv-cache")
        .unwrap();
    assert!(spirv_bucket.exists);
    assert_eq!(spirv_bucket.files, 2);
    assert_eq!(spirv_bucket.bytes, 150);

    cache.clear().unwrap();
    assert!(cache.root.is_dir());
    let cleared = cache.stats().unwrap();
    assert_eq!(cleared.files, 0);
    assert_eq!(cleared.bytes, 0);
}

#[test]
fn missing_daemon_reports_actionable_error() {
    let tmp = TempDir::new("nodmn");
    let mut manager = test_manager(tmp.path());
    manager.set_daemon_launcher(DaemonLauncher::new("/nonexistent/ba-daemon"));
    let error = manager
        .start("nodmn")
        .expect_err("missing daemon must fail");
    match &error {
        SupervisorError::DaemonNotFound { searched } => {
            assert!(searched.iter().any(|path| path.contains("ba-daemon")));
        }
        other => panic!("unexpected error: {other}"),
    }
    assert!(error.hint().contains("BAKU_DAEMON_BIN"));
    assert!(!manager.record_path("nodmn").unwrap().exists());
}

#[test]
#[ignore = "starts one short-lived no-GPU ba-daemon; run manually after cargo build -p ba-daemon"]
fn real_daemon_cold_vs_warm_boot() {
    let tmp = TempDir::new("realdaemon");
    let config = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(tmp.path().join("shared-cache")),
        idle_shutdown_secs: 30,
        ..Default::default()
    };
    let manager = SessionManager::new(Some(tmp.path().to_path_buf()), config);
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let cold_started = Instant::now();
    let status = manager.start("real").expect("start real ba-daemon");
    let cold_ms = cold_started.elapsed().as_secs_f64() * 1000.0;
    assert!(status.running && status.healthy);
    let pid = status.pid.expect("pid");

    let warm_started = Instant::now();
    let client = manager.ensure_running("real").expect("reuse real daemon");
    let warm_ms = warm_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(client.ping().unwrap()["pong"], true);

    println!(
        "RS14_REAL_DAEMON_COLD_BOOT_MS={cold_ms:.2} WARM_ENSURE_MS={warm_ms:.2} PID={pid} GPU_INIT=false"
    );
    assert!(manager.stop("real").unwrap());
}

#[cfg(unix)]
#[test]
fn stop_with_kill_never_signals_a_process_that_holds_no_lock() {
    let dir = TempDir::new("pid-reuse");
    let manager = SessionManager::new(
        Some(dir.path().to_path_buf()),
        ba_supervisor::ba_protocol::BaConfig::default(),
    );

    // A crashed daemon's record and lock file, its PID since reused by an unrelated process.
    let mut foreign = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn sleep");
    write_stale_record(&manager, &stale_record(&manager, "reused"));
    fs::write(
        manager.life_lock_path("reused").unwrap(),
        json!({"pid": foreign.id(), "started_at": 1.0}).to_string(),
    )
    .unwrap();

    let out = manager.stop_with("reused", true).unwrap();
    assert!(
        !out.was_running,
        "a record whose lock nobody holds is gone: {out:?}"
    );
    assert!(
        foreign.try_wait().unwrap().is_none(),
        "an unrelated process was signalled on PID reuse"
    );
    assert!(
        manager.read_record("reused").is_none(),
        "the stale record is removed"
    );
    let _ = foreign.kill();
    let _ = foreign.wait();
}

#[test]
fn stop_waits_out_a_busy_daemon_and_signals_only_its_lock_holder() {
    let tmp = TempDir::new("busystop");
    let mut manager = test_manager(tmp.path());
    // A daemon that ignores session.shutdown (busy in a long command) and SIGTERM.
    manager
        .daemon
        .env
        .push(("BA_FAKE_STUBBORN".into(), "1".into()));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.start("busy").expect("start");
    let pid = holder(&manager, "busy").expect("running");

    let waited = manager.stop_with("busy", false).unwrap();
    assert!(waited.was_running && !waited.stopped, "{waited:?}");
    assert_eq!(waited.pid, Some(pid));
    assert_eq!(
        holder(&manager, "busy"),
        Some(pid),
        "without kill it keeps running"
    );
    assert!(
        manager.read_record("busy").is_some(),
        "a stopping daemon keeps its record"
    );

    let killed = manager.stop_with("busy", true).unwrap();
    assert!(killed.stopped, "{killed:?}");
    assert_eq!(manager.liveness("busy").unwrap(), Liveness::Gone);
    assert!(manager.read_record("busy").is_none());
}

/// A child the daemon forked without exec shares its open files, flocks included: the daemon's
/// life lock must still be released when the daemon dies (LifeLock closes it in forked children).
/// The planted bare flock shows what it guards against: the child keeps the session "alive".
#[cfg(unix)]
#[test]
fn a_child_forked_without_exec_never_keeps_a_dead_daemons_lock() {
    for (bare, held_after) in [(false, false), (true, true)] {
        let tmp = TempDir::new("forkhold");
        let mut manager = test_manager(tmp.path());
        if bare {
            manager
                .daemon
                .env
                .push(("BA_FAKE_BARE_FLOCK".into(), "1".into()));
        }
        let _guard = SessionCleanup {
            manager: manager.clone(),
        };
        let client = manager.ensure_running("forked").expect("start");
        let daemon = holder(&manager, "forked").expect("running") as libc::pid_t;
        let reply = client.call("test.fork_then_die", json!({}));
        let child = reply.ok().and_then(|reply| reply["child"].as_i64());
        // The daemon is this test's child (the supervisor reaps it): wait until it is gone.
        let deadline = Instant::now() + Duration::from_secs(3);
        while unsafe { libc::kill(daemon, 0) } == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let held = manager.liveness("forked").unwrap().is_alive();
        if let Some(child) = child {
            assert_eq!(
                unsafe { libc::kill(child as libc::pid_t, 0) },
                0,
                "the forked child must still run while the lock is checked"
            );
            unsafe { libc::kill(child as libc::pid_t, libc::SIGKILL) };
        }
        assert_eq!(held, held_after, "bare flock: {bare}");
        let lock = manager.life_lock_path("forked").unwrap();
        assert!(wait_gone(&lock, Instant::now() + Duration::from_secs(5)));
    }
}

/// A live session's snapshots are never deleted by anything another session or a supervisor
/// does: a crash and recovery of another session, listings, stops.
#[test]
fn a_live_sessions_snapshots_survive_other_sessions_lifecycles() {
    let tmp = TempDir::new("livesnaps");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let live = format!("teartest-live-a{}", std::process::id());
    let other = format!("teartest-live-b{}", std::process::id());
    manager.start(&live).expect("start live");
    manager.start(&other).expect("start other");
    let live_pid = holder(&manager, &live).unwrap();
    let snapshot = plant_shm_snapshot(&manager, &live, live_pid);

    let other_pid = holder(&manager, &other).unwrap();
    plant_shm_snapshot(&manager, &other, other_pid);
    sigkill(&manager, &other);
    manager.list_sessions();
    manager
        .call(&other, "session.info", json!({}))
        .expect("recover other");
    manager.stop(&other).unwrap();
    manager.list_sessions();
    // Starting the live session again finds it running and leaves it alone.
    manager.start(&live).expect("start live again");

    assert_eq!(holder(&manager, &live), Some(live_pid));
    assert!(snapshot.is_file(), "a live session's snapshot was deleted");
    assert!(manager.stop(&live).unwrap());
}

// ---------------------------------------------------------------------------
// Boot: no deadline while the daemon makes progress (#18)
// ---------------------------------------------------------------------------

fn boot_manager(root: &Path, hook: &str) -> SessionManager {
    let mut manager = test_manager(root);
    manager
        .daemon
        .env
        .push(("BA_FAKE_BOOT".into(), hook.into()));
    manager
}

/// The session's log as a previous daemon left it.
fn previous_daemon_log(manager: &SessionManager, session_id: &str) {
    let log = manager.log_path(session_id).unwrap();
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(&log, "previous daemon: shutting down\n").unwrap();
}

#[test]
fn a_slow_healthy_boot_is_waited_for_past_twenty_seconds() {
    let tmp = TempDir::new("bootslow");
    let manager = boot_manager(tmp.path(), "spin:21");
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let status = manager
        .start("slow")
        .expect("a slow boot that works becomes ready");
    assert!(status.running && status.healthy);
    let client = manager.ensure_running("slow").unwrap();
    assert_eq!(client.ping().unwrap()["pong"], true);
    assert!(manager.stop("slow").unwrap());
}

#[test]
fn a_daemon_that_dies_during_boot_fails_at_once_with_its_stage_and_own_log() {
    let tmp = TempDir::new("bootdies");
    let mut manager = boot_manager(tmp.path(), "exit");
    // Only its exit can end this wait.
    manager.set_boot_stall(Duration::from_secs(24 * 3600));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    previous_daemon_log(&manager, "dies");
    let error = manager.start("dies").unwrap_err();
    let SupervisorError::DaemonExited {
        pid,
        stage,
        ref log_tail,
        ..
    } = error
    else {
        panic!("expected DaemonExited, got {error:?}");
    };
    assert_eq!(stage, Stage::Blender);
    assert!(log_tail.contains("fake blender init failed"), "{log_tail}");
    assert!(!log_tail.contains("previous daemon"), "{log_tail}");
    let details = error.details().unwrap();
    assert_eq!(details["pid"], pid);
    assert_eq!(details["stage"], "blender");
    assert!(!manager.liveness("dies").unwrap().is_alive());
}

#[test]
fn a_stalled_boot_is_stopped_after_the_stall_interval_naming_its_stage() {
    let tmp = TempDir::new("bootstall");
    let mut manager = boot_manager(tmp.path(), "stall");
    manager.set_boot_stall(Duration::from_secs(1));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    previous_daemon_log(&manager, "stalls");
    let error = manager.start("stalls").unwrap_err();
    let SupervisorError::BootStalled {
        stage,
        stalled,
        ref log_tail,
        ..
    } = error
    else {
        panic!("expected BootStalled, got {error:?}");
    };
    assert_eq!(stage, Stage::Blender);
    assert_eq!(stalled, Duration::from_secs(1));
    assert!(log_tail.contains("fake blender init blocked"), "{log_tail}");
    assert!(!log_tail.contains("previous daemon"), "{log_tail}");
    assert_eq!(error.details().unwrap()["stage"], "blender");
    // The stalled daemon was stopped: the session is free for the next start.
    assert!(wait_gone(
        &manager.life_lock_path("stalls").unwrap(),
        Instant::now() + Duration::from_secs(5)
    ));
    assert!(manager.read_record("stalls").is_none());
}
