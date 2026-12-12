//! Persistent named sessions: private registry, session locks, auto-start, crash recovery,
//! idle-timeout configuration and shared shader cache wiring (RS-14).
//!
//! The high-level flow is:
//!
//!   ensure_running(id) -> reuse healthy daemon, else start a detached one
//!   call(id, cmd)      -> ensure + run; on a broken socket respawn, restore the
//!                         last tracked snapshot and retry exactly once
//!   stop(id)           -> graceful session.shutdown, then TERM/KILL (SIGTERM/SIGKILL on Unix,
//!                         TerminateProcess on Windows) to the lock holder
//!
//! State lives in <runtime>/sessions/<id>.json (mode 0600 on Unix, the user's ACL on Windows), the
//! daemon's life lock in <runtime>/sessions/<id>.lock (see `liveness`: a daemon runs exactly while
//! that lock is held), sockets in <runtime>/sockets/<id>.sock (or the shorter hashed
//! <runtime>/s/<hash>.sock for a long session name), logs in <runtime>/logs/<id>.log and the
//! supervisors' serialization locks in <runtime>/locks.

use crate::boot;
use crate::cache::ShaderCache;
use crate::error::{Result, SupervisorError};
use crate::liveness::{self, Liveness, Signalled, dir_owned, remove_unowned_dir};
use crate::paths::{
    check_socket_path, ensure_private_dir, resolve_runtime_root, runtime_fs_network,
    socket_path_for, validate_session_id,
};
use crate::process::FileLock;
use ba_protocol::platform::{OwnerOnly, scratch_dir_in};
use ba_protocol::transport::{self, Stream};
use ba_protocol::{
    BaConfig, CommandError, ErrorCode, GpuDecision, GpuMode, Request, Response, SILENCE_LIMIT,
    write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Session used by the CLI when no --session flag is given.
pub const DEFAULT_SESSION: &str = "default";
/// The daemon's executable name beside `ba` and on PATH (Windows adds `.exe`).
const DAEMON_PROGRAM: &str = if cfg!(windows) {
    "ba-daemon.exe"
} else {
    "ba-daemon"
};
/// How long stop() waits for a session to exit before it terminates what is left.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How often [`SessionManager::await_exit`] checks the lock, and pings the daemon.
const EXIT_POLL: Duration = Duration::from_millis(50);
const EXIT_PING_INTERVAL: Duration = Duration::from_millis(500);

static UNIQUE: AtomicU64 = AtomicU64::new(1);

/// On-disk registry entry written by the supervisor that started the daemon: how to reach it.
/// Whether it runs is never read from here but from its lock ([`liveness`]); the pid is in the
/// lock file, meaningful only while the lock is held.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRecord {
    pub session_id: String,
    pub socket_path: PathBuf,
    pub token: String,
    pub started_at: f64,
    pub log_file: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_snapshot_path: Option<PathBuf>,
    /// The daemon's wire protocol (`ba_protocol::PROTOCOL_VERSION`) as its session.ping
    /// reported it at start; 0 when unknown (a record written by an older supervisor).
    #[serde(default)]
    pub protocol: u32,
}

/// How [`SessionManager::await_exit`] waits for a daemon's exit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExitRule {
    /// For as long as the daemon answers session.ping and says it is stopping (it winds down what
    /// it ran, however long that takes); given up once it answers without stopping, or has said
    /// nothing for the silence limit in force ([`ba_protocol::silence_limit`]).
    WhileStopping,
    /// Up to this long, whatever the daemon says.
    Within(Duration),
}

/// How waiting for a daemon's exit ended.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExitWait {
    /// Its lock is released: the process is gone.
    pub exited: bool,
    /// Why the wait ended without the exit.
    pub reason: Option<String>,
    /// What it last said it was working on (session.ping's `running`).
    pub running: Option<Value>,
}

/// What SessionManager::stop_with did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StopOutcome {
    /// A daemon for the session held its lock (running or still exiting) when the stop began.
    pub was_running: bool,
    /// The daemon has exited: its lock is released.
    pub stopped: bool,
    /// The daemon's pid, when one was running.
    pub pid: Option<u32>,
    pub elapsed: Duration,
    /// Why a daemon still running when the stop returned has not exited, and what it was doing.
    pub reason: Option<String>,
    pub running: Option<Value>,
}

/// Lifecycle state reported by SessionManager::status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    NotFound,
    Running,
    Unresponsive,
    Stale,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Running => "running",
            Self::Unresponsive => "unresponsive",
            Self::Stale => "stale",
        }
    }
}

/// Rich status for one named session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatus {
    pub session_id: String,
    pub pid: Option<u32>,
    pub socket_path: PathBuf,
    pub token: Option<String>,
    pub started_at: Option<f64>,
    pub log_file: PathBuf,
    pub running: bool,
    pub healthy: bool,
    /// A record whose daemon holds no lock: it is gone.
    pub stale: bool,
    pub socket_exists: bool,
    pub status: SessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blender_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objects_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Seconds since the session last finished a command or job (0 while one runs), from
    /// its `session.ping` (the probe itself does not reset it): a long uptime with a small
    /// `idle_seconds` is in use, with a large one it is only waiting to time out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_seconds: Option<f64>,
    /// The session's live GPU state as `session.info`/`session.ping` report it
    /// (`{enabled, backend, reason}`), so a GPU-free session is not read off an
    /// older line of its append-only log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<Value>,
    /// The network filesystem the runtime folder is on, when it is one (session liveness is a
    /// file lock there, which a network filesystem only emulates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_fs: Option<String>,
    /// What the daemon runs right now, from its `session.ping` `running` (a job's
    /// {command, job_id, stage}, or a request's {command, ms}): for `ba status`; not listed.
    #[serde(skip)]
    pub work: Option<Value>,
}

/// How to launch ba-daemon. Defaults are resolved from BAKU_DAEMON_BIN, the
/// sibling of the current executable and PATH. Embedders/tests may replace it.
#[derive(Debug, Clone, Default)]
pub struct DaemonLauncher {
    pub program: Option<PathBuf>,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

impl DaemonLauncher {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: Some(program.into()),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

/// A thin client for one warm session. Each call opens a fresh socket
/// connection (the daemon listener is cheap; the CLI round-trip is ~0.3 ms).
#[derive(Debug, Clone)]
/// A client of one session's daemon. A daemon working on a request sends keepalives, so a call
/// waits as long as the command runs and fails only after [`SILENCE_LIMIT`] without a frame.
pub struct SessionClient {
    socket_path: PathBuf,
    token: String,
}

impl SessionClient {
    pub fn new(socket_path: impl Into<PathBuf>, token: impl Into<String>) -> Self {
        Self {
            socket_path: socket_path.into(),
            token: token.into(),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Run one command and return its result object.
    pub fn call(&self, cmd: &str, params: Value) -> Result<Value> {
        exchange_value(&self.socket_path, &self.token, cmd, params, SILENCE_LIMIT)
    }

    pub fn call_simple(&self, cmd: &str) -> Result<Value> {
        self.call(cmd, json!({}))
    }

    pub fn ping(&self) -> Result<Value> {
        self.call_simple("session.ping")
    }

    /// Open a persistent stream for several requests over one connection. The
    /// caller is responsible for writing length-prefixed frames with the
    /// session token in each request.
    pub fn open_stream(&self) -> Result<Stream> {
        let stream = transport::connect(&self.socket_path).map_err(|e| {
            SupervisorError::io(format!("connect {}", self.socket_path.display()), e)
        })?;
        stream
            .set_read_timeout(Some(SILENCE_LIMIT))
            .and_then(|()| stream.set_write_timeout(Some(SILENCE_LIMIT)))
            .map_err(|e| SupervisorError::io("configure session socket timeouts", e))?;
        Ok(stream)
    }
}

/// The outcome of an ensure_running call, including whether a daemon was spawned.
pub struct EnsureOutcome {
    pub client: SessionClient,
    pub recovery: Option<Value>,
    /// This call spawned the daemon; false when it only attached to a healthy one.
    pub started: bool,
}

/// Persistent named sessions with on-demand auto-start and crash recovery.
#[derive(Debug, Clone)]
pub struct SessionManager {
    pub runtime_root: PathBuf,
    pub config: BaConfig,
    pub sessions_dir: PathBuf,
    pub sockets_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub locks_dir: PathBuf,
    /// How long a booting daemon may make no progress in a stage before it is stopped
    /// ([`SILENCE_LIMIT`]; [`boot::Stage::stall_budget`] adds the park wait in the residency stage).
    pub boot_stall: Duration,
    pub daemon: DaemonLauncher,
    /// Some: the caller chose GPU or GPU-free ([`Self::set_init_gpu`]); None: decided when a
    /// daemon starts ([`Self::gpu_decision`]).
    pub init_gpu: Option<bool>,
    pub init_error: Option<String>,
    shader_cache: ShaderCache,
    snapshots: Arc<Mutex<HashMap<String, PathBuf>>>,
}

impl SessionManager {
    /// Best-effort constructor matching the skeleton contract. Directory
    /// creation errors are recorded in init_error and surfaced by the first
    /// operation instead of panicking.
    pub fn new(runtime_dir: Option<PathBuf>, config: BaConfig) -> Self {
        let mut manager = Self::assemble(runtime_dir, config);
        if let Err(e) = manager.ensure_dirs() {
            manager.init_error = Some(e.to_string());
        }
        manager
    }

    /// Fallible constructor for embedders that want to fail fast.
    pub fn try_new(runtime_dir: Option<PathBuf>, config: BaConfig) -> Result<Self> {
        let manager = Self::assemble(runtime_dir, config);
        manager.ensure_dirs()?;
        Ok(manager)
    }

    pub fn with_default() -> Self {
        Self::new(None, BaConfig::default())
    }

    fn assemble(runtime_dir: Option<PathBuf>, config: BaConfig) -> Self {
        let runtime_root = resolve_runtime_root(runtime_dir.as_deref());
        let shader_cache = ShaderCache::resolve(&config, &runtime_root);
        Self {
            sessions_dir: runtime_root.join("sessions"),
            sockets_dir: runtime_root.join("sockets"),
            logs_dir: runtime_root.join("logs"),
            locks_dir: runtime_root.join("locks"),
            runtime_root,
            config,
            boot_stall: SILENCE_LIMIT,
            daemon: DaemonLauncher::default(),
            init_gpu: None,
            init_error: None,
            shader_cache,
            snapshots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.runtime_root,
            &self.sessions_dir,
            &self.sockets_dir,
            &self.logs_dir,
            &self.locks_dir,
        ] {
            ensure_private_dir(dir).map_err(|e| {
                SupervisorError::io(format!("create runtime directory {}", dir.display()), e)
            })?;
        }
        self.shader_cache.ensure()
    }

    // -- configuration ----------------------------------------------------

    pub fn set_daemon_launcher(&mut self, launcher: DaemonLauncher) {
        self.daemon = launcher;
    }

    pub fn set_daemon_program(&mut self, program: impl Into<PathBuf>) {
        self.daemon.program = Some(program.into());
    }

    pub fn set_boot_stall(&mut self, stall: Duration) {
        self.boot_stall = stall;
    }

    pub fn set_init_gpu(&mut self, init_gpu: bool) {
        self.init_gpu = Some(init_gpu);
    }

    /// Whether the daemons this manager starts get the GPU, and why: the caller's choice
    /// ([`Self::set_init_gpu`]), else this manager's config (environment overrides included),
    /// where gpu = auto defers to the user config file and then to a usable GPU device. Reads
    /// the file and probes only when called (daemon start), never on the request path.
    pub fn gpu_decision(&self) -> GpuDecision {
        match self.init_gpu {
            Some(true) => GpuDecision {
                enabled: true,
                reason: "requested by the caller (--gpu)".to_string(),
            },
            Some(false) => GpuDecision {
                enabled: false,
                reason: "requested GPU-free by the caller (--no-gpu)".to_string(),
            },
            None => {
                let mut config = self.config.clone();
                if config.gpu_env.is_none()
                    && config.gpu == GpuMode::Auto
                    && let Ok(file) = BaConfig::load_file(BaConfig::config_path())
                {
                    config.gpu = file.gpu;
                }
                config.gpu_decision(ba_protocol::platform::usable_gpu_device)
            }
        }
    }

    pub fn set_idle_shutdown_secs(&mut self, secs: u64) {
        self.config.idle_shutdown_secs = secs;
    }

    pub fn set_cache_dir(&mut self, cache_dir: Option<PathBuf>) {
        self.config.cache_dir = cache_dir;
        self.shader_cache = ShaderCache::resolve(&self.config, &self.runtime_root);
    }

    pub fn shader_cache(&self) -> &ShaderCache {
        &self.shader_cache
    }

    pub fn idle_shutdown_secs(&self) -> u64 {
        self.config.idle_shutdown_secs
    }

    // -- paths ------------------------------------------------------------

    pub fn socket_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        let path = socket_path_for(&self.runtime_root, session_id);
        check_socket_path(&path, &self.runtime_root)?;
        Ok(path)
    }

    /// The scratch folder of this runtime root, where the daemons keep their snapshot dirs.
    pub fn scratch(&self) -> PathBuf {
        scratch_dir_in(&self.runtime_root)
    }

    /// The session's life lock: held by its daemon for as long as it runs.
    pub fn life_lock_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(liveness::life_lock_path(&self.runtime_root, session_id))
    }

    /// Whether the session's daemon runs (its lock is held), and its pid.
    pub fn liveness(&self, session_id: &str) -> Result<Liveness> {
        Ok(liveness::probe(&self.life_lock_path(session_id)?))
    }

    pub fn record_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(self.sessions_dir.join(format!("{session_id}.json")))
    }

    pub fn log_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(self.logs_dir.join(format!("{session_id}.log")))
    }

    pub fn lock_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(self.locks_dir.join(format!("{session_id}.lock")))
    }

    fn lock(&self, session_id: &str) -> Result<FileLock> {
        let path = self.lock_path(session_id)?;
        FileLock::acquire(&path)
            .map_err(|e| SupervisorError::io(format!("acquire session lock {}", path.display()), e))
    }

    // -- registry ---------------------------------------------------------

    pub fn read_record(&self, session_id: &str) -> Option<SessionRecord> {
        let path = self.record_path(session_id).ok()?;
        let raw = std::fs::read_to_string(&path).ok()?;
        let record: SessionRecord = serde_json::from_str(&raw).ok()?;
        if record.session_id != session_id {
            return None;
        }
        Some(record)
    }

    fn write_record(&self, record: &SessionRecord) -> Result<()> {
        let path = self.record_path(&record.session_id)?;
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent).map_err(|e| {
                SupervisorError::io(format!("create sessions directory {}", parent.display()), e)
            })?;
        }
        let payload = serde_json::to_vec(record)
            .map_err(|e| SupervisorError::Internal(format!("serialize session record: {e}")))?;
        let tmp = self.sessions_dir.join(format!(
            ".{}.{}.{}.tmp",
            record.session_id,
            std::process::id(),
            UNIQUE.fetch_add(1, Ordering::Relaxed)
        ));
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .owner_only()
                .open(&tmp)
                .map_err(|e| SupervisorError::io(format!("write {}", tmp.display()), e))?;
            file.write_all(&payload)
                .and_then(|()| file.sync_all())
                .map_err(|e| SupervisorError::io(format!("write {}", tmp.display()), e))?;
        }
        ba_protocol::platform::replace_file(&tmp, &path).map_err(|e| {
            SupervisorError::io(format!("rename {} -> {}", tmp.display(), path.display()), e)
        })?;
        #[cfg(unix)]
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }

    fn remove_record(&self, session_id: &str) {
        if let Ok(path) = self.record_path(session_id) {
            let _ = std::fs::remove_file(path);
        }
        if let Ok(path) = self.adoption_path(session_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    pub fn remember_snapshot(&self, session_id: &str, path: impl AsRef<Path>) -> Result<()> {
        validate_session_id(session_id)?;
        // The record is rewritten whole: without the session lock, a concurrent restart's new
        // record (token, socket) could be overwritten with this stale copy.
        let _lock = self.lock(session_id)?;
        let resolved =
            std::path::absolute(path.as_ref()).unwrap_or_else(|_| path.as_ref().to_path_buf());
        if let Ok(mut snapshots) = self.snapshots.lock() {
            snapshots.insert(session_id.to_string(), resolved.clone());
        }
        if let Some(mut record) = self.read_record(session_id) {
            record.last_snapshot_path = Some(resolved);
            self.write_record(&record)?;
        }
        Ok(())
    }

    pub fn last_snapshot_path(&self, session_id: &str) -> Option<PathBuf> {
        if let Ok(snapshots) = self.snapshots.lock()
            && let Some(path) = snapshots.get(session_id)
        {
            return Some(path.clone());
        }
        self.read_record(session_id)?.last_snapshot_path
    }

    fn track_snapshot(&self, session_id: &str, cmd: &str, params: &Value, result: &Value) {
        let mut candidate: Option<String> = None;
        if cmd == "snapshot.save" {
            candidate = result
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if candidate.is_none() {
            candidate = result
                .get("snapshot_path")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if candidate.is_none() {
            candidate = params
                .get("snapshot_path")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if let Some(path) = candidate {
            let _ = self.remember_snapshot(session_id, path);
        }
    }

    // -- health / cleanup -------------------------------------------------

    fn probe(
        &self,
        record: &SessionRecord,
        timeout: Duration,
        expect_session: Option<&str>,
    ) -> Option<Value> {
        if !record.socket_path.exists() {
            return None;
        }
        let info = exchange_value(
            &record.socket_path,
            &record.token,
            "session.ping",
            json!({}),
            timeout,
        )
        .ok()?;
        if info.get("pong").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        if let Some(expected) = expect_session
            && info.get("session_id").and_then(Value::as_str) != Some(expected)
        {
            return None;
        }
        Some(info)
    }

    fn socket_dir_allowed(&self, path: &Path) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        let Ok(parent) = std::path::absolute(parent) else {
            return false;
        };
        let allowed = [
            std::path::absolute(&self.sockets_dir),
            std::path::absolute(self.runtime_root.join("s")),
        ];
        allowed
            .into_iter()
            .flatten()
            .any(|candidate| candidate == parent)
    }

    /// Remove a gone daemon's socket, record and the session's snapshot dirs whose owner is gone.
    /// Only called while the session's lock is released. With preserve_snapshots, the dirs holding
    /// a tracked snapshot stay for recovery to restore.
    fn cleanup_files(&self, record: &SessionRecord, preserve_snapshots: bool) {
        if record.socket_path.exists() && self.socket_dir_allowed(&record.socket_path) {
            discard_socket(&record.socket_path);
        }
        self.remove_record(&record.session_id);
        let mut keep: Vec<PathBuf> = Vec::new();
        if preserve_snapshots {
            keep = self
                .snapshots
                .lock()
                .map(|map| map.values().cloned().collect())
                .unwrap_or_default();
            keep.extend(record.last_snapshot_path.clone());
        }
        let keep: Vec<PathBuf> = keep
            .iter()
            .filter_map(|snapshot| {
                std::path::absolute(snapshot)
                    .ok()?
                    .parent()
                    .map(Path::to_path_buf)
            })
            .collect();
        for dir in session_scratch_dirs(&self.scratch(), &record.session_id) {
            if std::path::absolute(&dir).is_ok_and(|dir| !keep.contains(&dir)) {
                remove_unowned_dir(&dir);
            }
        }
    }

    /// Before a crashed daemon's files are cleaned up, track the newest snapshot it
    /// saved in its scratch dir (unless the tracked one is newer), so recovery restores it
    /// whichever front door (socket, ba, MCP) saved it. Only called while the session's lock is
    /// released. Returns whether a snapshot was adopted.
    fn adopt_crash_snapshot(&self, session_id: &str) -> bool {
        let Some((newest, saved_at)) = newest_crash_snapshot(&self.scratch(), session_id) else {
            return false;
        };
        let tracked_at = self
            .last_snapshot_path(session_id)
            .and_then(|path| std::fs::metadata(path).ok()?.modified().ok());
        if tracked_at.is_none_or(|tracked| saved_at > tracked)
            && let Ok(mut snapshots) = self.snapshots.lock()
        {
            snapshots.insert(session_id.to_string(), newest);
            return true;
        }
        false
    }

    /// Remove every snapshot dir of the session whose owner is gone; only while its lock is
    /// released.
    fn remove_scratch_dirs(&self, session_id: &str) {
        for dir in session_scratch_dirs(&self.scratch(), session_id) {
            remove_unowned_dir(&dir);
        }
    }

    /// An error for a session whose daemon holds its lock but cannot be reached: it is never
    /// replaced (a second daemon would wait for the lock) nor signalled on that account.
    fn unreachable(&self, session_id: &str, liveness: Liveness, why: &str) -> SupervisorError {
        SupervisorError::Unreachable {
            session_id: session_id.to_string(),
            pid: liveness.pid(),
            reason: why.to_string(),
        }
    }

    // -- spawn ------------------------------------------------------------

    fn resolve_daemon_program(&self) -> Result<PathBuf> {
        let mut searched = Vec::new();
        let mut explicit = |program: &Path| {
            searched.push(program.display().to_string());
            if is_executable(program) {
                return Some(program.to_path_buf());
            }
            // Match CreateProcess when an explicit path omits the .exe suffix.
            #[cfg(windows)]
            if program.extension().is_none() {
                let candidate = program.with_extension("exe");
                searched.push(candidate.display().to_string());
                if is_executable(&candidate) {
                    return Some(candidate);
                }
            }
            None
        };
        if let Some(program) = &self.daemon.program {
            return explicit(program).ok_or(SupervisorError::DaemonNotFound { searched });
        }
        let env_daemon = std::env::var_os("BAKU_DAEMON_BIN").or_else(|| {
            let legacy = std::env::var_os("BA_DAEMON_BIN")?;
            eprintln!(
                "[ba-supervisor] warning: BA_DAEMON_BIN is deprecated; use BAKU_DAEMON_BIN instead"
            );
            Some(legacy)
        });
        if let Some(program) = env_daemon
            .as_deref()
            .and_then(|path| explicit(Path::new(path)))
        {
            return Ok(program);
        }
        if let Ok(exe) = std::env::current_exe() {
            // Beside the binary itself: on macOS current_exe() is the path ba was started by, so a
            // ~/.local/bin/ba symlink into an install would look in ~/.local/bin.
            let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
            let mut dirs = Vec::new();
            if let Some(dir) = exe.parent() {
                dirs.push(dir.to_path_buf());
                if let Some(parent) = dir.parent() {
                    dirs.push(parent.to_path_buf());
                }
            }
            for dir in dirs {
                let candidate = dir.join(DAEMON_PROGRAM);
                searched.push(candidate.display().to_string());
                if is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let candidate = dir.join(DAEMON_PROGRAM);
                searched.push(candidate.display().to_string());
                if is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        Err(SupervisorError::DaemonNotFound { searched })
    }

    /// Spawn contract with RS-15's ba-daemon:
    ///
    ///   ba-daemon --socket PATH --session ID --token TOKEN
    ///             [--idle-timeout SECS] [--init-gpu]
    ///
    /// env: BAKU_TOKEN, BAKU_CACHE_DIR (the shared shader cache), BAKU_RUNTIME_DIR, BAKU_GPU (+ BAKU_GPU_REASON), BAKU_IDLE_SHUTDOWN_SECS,
    /// BAKU_SESSION.
    ///
    /// The daemon must bind PATH privately (mode 0600 on Unix, a user-only ACL on Windows), answer
    /// session.ping with pong/session_id, implement session.info/session.shutdown, and use the
    /// idle timeout to release VRAM. It must NOT initialise the GPU unless
    /// --init-gpu is passed (the GPU is reserved for training by default).
    fn spawn_daemon(
        &self,
        session_id: &str,
        token: &str,
        socket_path: &Path,
        log_file: &Path,
    ) -> Result<()> {
        let parked_gpu = crate::parking::worker_gpu(&self.runtime_root, session_id)
            .map_err(SupervisorError::Internal)?;
        let program = self.resolve_daemon_program()?;
        self.shader_cache.ensure()?;
        if let Some(parent) = socket_path.parent() {
            ensure_private_dir(parent).map_err(|e| {
                SupervisorError::io(format!("create socket directory {}", parent.display()), e)
            })?;
        }
        if let Some(parent) = log_file.parent() {
            ensure_private_dir(parent).map_err(|e| {
                SupervisorError::io(format!("create log directory {}", parent.display()), e)
            })?;
        }
        if socket_path.exists() {
            discard_socket(socket_path);
        }

        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .owner_only()
            .open(log_file)
            .map_err(|e| {
                SupervisorError::io(format!("open daemon log {}", log_file.display()), e)
            })?;
        let stderr = log
            .try_clone()
            .map_err(|e| SupervisorError::io("clone daemon log handle", e))?;
        // The session's log is appended to by each of its daemons: this one's starts here.
        let log_start = log
            .metadata()
            .map_err(|e| SupervisorError::io(format!("read daemon log {}", log_file.display()), e))?
            .len();

        let mut command = Command::new(&program);
        command.args(&self.daemon.args);
        command
            .arg("--socket")
            .arg(socket_path)
            .arg("--session")
            .arg(session_id);
        if self.config.idle_shutdown_secs > 0 {
            command
                .arg("--idle-shutdown")
                .arg(self.config.idle_shutdown_secs.to_string());
        }
        let gpu = if parked_gpu == Some(false) {
            GpuDecision {
                enabled: false,
                reason: "restoring a GPU-free document".into(),
            }
        } else {
            self.gpu_decision()
        };
        if parked_gpu.is_some() {
            command.env("BAKU_REQUIRE_CHECKPOINT", "1");
        }
        if gpu.enabled {
            command.arg("--gpu");
        }
        command
            .env("BAKU_TOKEN", token)
            .env("BAKU_GPU", if gpu.enabled { "1" } else { "0" })
            .env(ba_protocol::platform::ENV_GPU_REASON, &gpu.reason)
            .env("BAKU_CACHE_DIR", &self.shader_cache.root)
            .env("BAKU_RUNTIME_DIR", &self.runtime_root)
            .env(
                "BAKU_IDLE_SHUTDOWN_SECS",
                self.config.idle_shutdown_secs.to_string(),
            )
            .env("BAKU_SESSION", session_id);
        for (key, value) in &self.daemon.env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr));
        detach(&mut command).map_err(|e| SupervisorError::io("detach daemon from caller", e))?;

        // Setup may itself need a lock. Reserve a boot wait only at spawn.
        let wait = crate::process::Wait::begin()
            .map_err(|e| SupervisorError::io("wait for daemon startup", e))?;
        let mut child = command
            .spawn()
            .map_err(|e| SupervisorError::io(format!("spawn {}", program.display()), e))?;
        if let Err(error) = boot::wait_cancellable(
            &wait,
            &mut child,
            log_file,
            log_start,
            self.boot_stall,
            |child| {
                if parked_gpu.is_some() {
                    crate::parking::cancel_wake(&self.runtime_root, session_id, child)
                } else {
                    boot::terminate(child)
                }
            },
            || {
                socket_path.exists()
                    && exchange_value(
                        socket_path,
                        token,
                        "session.ping",
                        json!({}),
                        Duration::from_secs(1),
                    )
                    .is_ok()
            },
        ) {
            // A signal (even SIGTERM with its default disposition) skips
            // Rust destructors. The child has been reaped at this point.
            crate::residency::reap_waiter(&crate::gpu_slot_prefix(&self.config), child.id());
            return Err(error);
        }
        // Reap the daemon when it exits, so a long-lived supervisor (ba mcp) keeps no zombie. Its
        // liveness is its lock, not this handle.
        std::thread::spawn(move || child.wait());
        Ok(())
    }

    // -- lifecycle --------------------------------------------------------

    pub fn start(&self, session_id: &str) -> Result<SessionStatus> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        self.start_unlocked(session_id, false)
    }

    pub fn start_force(&self, session_id: &str) -> Result<SessionStatus> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        self.start_unlocked(session_id, true)
    }

    fn start_unlocked(&self, session_id: &str, force_restart: bool) -> Result<SessionStatus> {
        self.start_unlocked_report(session_id, force_restart)
            .map(|(status, _)| status)
    }

    /// [`Self::start_unlocked`], also saying whether this call spawned a daemon: false when it
    /// found a healthy one already running and the caller only attaches to it.
    fn start_unlocked_report(
        &self,
        session_id: &str,
        force_restart: bool,
    ) -> Result<(SessionStatus, bool)> {
        self.ensure_dirs()?;
        if force_restart {
            self.stop_unlocked(session_id)?;
        } else {
            let liveness = self.liveness(session_id)?;
            let record = self.read_record(session_id);
            if liveness.is_alive() {
                if let Some(record) = &record
                    && self
                        .probe(record, Duration::from_secs(2), Some(session_id))
                        .is_some()
                {
                    let status = self.status_with_timeout(session_id, Duration::from_secs(2))?;
                    return Ok((status, false));
                }
                return Err(self.unreachable(
                    session_id,
                    liveness,
                    "its daemon holds the session but does not answer on its socket",
                ));
            }
            if let Some(record) = record {
                self.cleanup_files(&record, true);
            }
        }

        let token = random_token()?;
        let socket_path = self.socket_path(session_id)?;
        let log_file = self.log_path(session_id)?;
        self.spawn_daemon(session_id, &token, &socket_path, &log_file)?;
        let mut record = SessionRecord {
            session_id: session_id.to_string(),
            socket_path,
            token,
            started_at: now_unix(),
            log_file,
            last_snapshot_path: self
                .snapshots
                .lock()
                .ok()
                .and_then(|map| map.get(session_id).cloned()),
            protocol: 0,
        };
        record.protocol = self
            .probe(&record, Duration::from_secs(2), Some(session_id))
            .map_or(0, |pong| pong_protocol(&pong));
        if let Err(e) = self.write_record(&record) {
            self.end_daemon(session_id, None, ExitRule::Within(Duration::ZERO), true)?;
            self.cleanup_files(&record, false);
            return Err(e);
        }
        // A marker names one token; an older generation's must not shadow this one.
        if let Ok(path) = self.adoption_path(session_id) {
            let _ = std::fs::remove_file(path);
        }
        let status = self.status_with_timeout(session_id, Duration::from_secs(2))?;
        Ok((status, true))
    }

    /// The wire protocol of the session's running daemon: its record's, else what its
    /// session.ping says (0 for a daemon from before protocol versions). None when nothing
    /// answers.
    pub fn protocol_of(&self, session_id: &str) -> Option<u32> {
        let record = self.read_record(session_id)?;
        if record.protocol != 0 {
            return Some(record.protocol);
        }
        self.probe(&record, Duration::from_secs(2), Some(session_id))
            .map(|pong| pong_protocol(&pong))
    }

    pub fn ensure_running(&self, session_id: &str) -> Result<SessionClient> {
        self.ensure_running_ex(session_id).map(|(client, _)| client)
    }

    /// Like ensure_running, but also reports whether a dead/stale daemon was
    /// replaced. The recovery object is attached by call() when relevant.
    pub fn ensure_running_ex(&self, session_id: &str) -> Result<(SessionClient, Option<Value>)> {
        let outcome = self.ensure_running_outcome(session_id)?;
        Ok((outcome.client, outcome.recovery))
    }

    /// [`Self::ensure_running`], also reporting whether this call spawned the daemon (a
    /// caller that only attached must not treat the session as its own).
    pub fn ensure_running_outcome(&self, session_id: &str) -> Result<EnsureOutcome> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        self.ensure_running_unlocked(session_id)
    }

    /// Whether the session's scene is parked: a committed checkpoint, no live daemon. An
    /// unreadable parked state is an error, never a guess: recovery picks its path on this.
    fn is_parked(&self, session_id: &str) -> Result<bool> {
        crate::parking::is_parked(&self.runtime_root, session_id).map_err(|error| {
            SupervisorError::Internal(format!(
                "parked state of session {session_id:?} is unreadable: {error}"
            ))
        })
    }

    fn ensure_running_unlocked(&self, session_id: &str) -> Result<EnsureOutcome> {
        let started_at = Instant::now();
        let mut replaced = false;
        // Whether it was parked before this call: its daemon rehydrates the checkpoint itself,
        // rather than the crash snapshot path. Read before the spawn, which consumes it.
        let mut parked = false;
        let mut original_error = None;
        let liveness = self.liveness(session_id)?;
        let old_pid = liveness.pid();

        if let Some(record) = self.read_record(session_id) {
            // The record is shared by every process supervising the session (ba, MCP,
            // embedders), so its tracked snapshot wins over this process's memory.
            if let Ok(mut snapshots) = self.snapshots.lock() {
                match &record.last_snapshot_path {
                    Some(snapshot) => snapshots.insert(session_id.to_string(), snapshot.clone()),
                    None => snapshots.remove(session_id),
                };
            }
            let mut stopped_as_asked = false;
            let clean_exit = if liveness.is_alive() {
                let pong = self.probe(&record, Duration::from_secs(2), Some(session_id));
                // A daemon shutting down refuses new work: wait for it to exit and start afresh.
                let stopping = pong.as_ref().is_some_and(|pong| pong["stopping"] == true);
                if pong.is_some() && !stopping {
                    // A caller other than the one that spawned it is attaching: record that
                    // once, so the starter does not close the session on its own EOF. A marker
                    // that cannot be written is reported: the session could vanish at that
                    // starter's exit, which a caller must not be handed silently.
                    self.adopt(&record.session_id, &record.token)?;
                    let client = SessionClient::new(record.socket_path, record.token);
                    return Ok(EnsureOutcome {
                        client,
                        recovery: None,
                        started: false,
                    });
                }
                // Without its socket file the daemon is unreachable until it re-binds it, but
                // not broken: it is never replaced or signalled for that.
                if !stopping && !record.socket_path.exists() {
                    return Err(self.unreachable(
                        session_id,
                        liveness,
                        "its socket file is missing (the daemon re-binds it)",
                    ));
                }
                // It holds the session but is stopping or does not answer (hung, or still exiting).
                // A stopping daemon is waited for while it winds down; a hung one briefly.
                let rule = if stopping {
                    ExitRule::WhileStopping
                } else {
                    ExitRule::Within(STOP_GRACE)
                };
                if !self
                    .end_daemon(session_id, Some(&record), rule, true)?
                    .exited
                {
                    return Err(self.unreachable(
                        session_id,
                        liveness,
                        "its daemon does not answer and did not exit when signalled",
                    ));
                }
                // A clean exit removes the daemon's record, socket and snapshots.
                stopped_as_asked = stopping && self.read_record(session_id).is_none();
                original_error = Some(if stopping {
                    "previous daemon was shutting down and was ended".to_string()
                } else {
                    "previous daemon was alive but unresponsive".to_string()
                });
                false
            } else {
                original_error =
                    Some("previous daemon was not running (stale registry/socket)".to_string());
                // A daemon that exited cleanly (session.shutdown, idle timeout) removes its
                // socket and snapshots; a crashed one leaves both behind.
                !record.socket_path.exists()
            };
            // A park that committed before its daemon was killed is not a crash either: the next
            // daemon rehydrates that checkpoint, so its snapshot is not adopted over it.
            if !stopped_as_asked {
                parked = self.is_parked(session_id)?;
            }
            if stopped_as_asked {
                // It shut down as asked: nothing to recover, as if it had exited before this call.
                original_error = None;
            } else if clean_exit {
                self.cleanup_files(&record, false);
                replaced = true;
            } else {
                if !parked {
                    self.adopt_crash_snapshot(session_id);
                }
                self.cleanup_files(&record, true);
                replaced = true;
            }
        } else {
            if liveness.is_alive() {
                return Err(self.unreachable(
                    session_id,
                    liveness,
                    "a daemon holds the session but no supervisor registered it",
                ));
            }
            // Nobody holds the session, so nothing owns a socket file left at its path.
            let socket_path = self.socket_path(session_id)?;
            if socket_path.exists() {
                discard_socket(&socket_path);
            }
            // A listing prunes a crashed daemon's record; its snapshots are still in
            // the scratch folder under <session>-<pid>, so adopt them and recover as if the record
            // were still there. A parked session is not a crash: its checkpoint is its state.
            parked = self.is_parked(session_id)?;
            if !parked && self.adopt_crash_snapshot(session_id) {
                replaced = true;
                original_error = Some(
                    "previous daemon's record was pruned; its snapshot was adopted".to_string(),
                );
            }
        }

        let (status, spawned) = self.start_unlocked_report(session_id, false)?;
        let record =
            self.read_record(session_id)
                .ok_or_else(|| SupervisorError::NotRegistered {
                    session_id: session_id.to_string(),
                })?;
        let client = SessionClient::new(record.socket_path.clone(), record.token.clone());
        // A replaced daemon that was parked rehydrated its checkpoint in the spawn above (a resume
        // deletes the parked payload, leaving no manifest to test), so only a crash falls back to
        // the tracked snapshot; the same holds for a park interrupted after its commit.
        let recovery = if replaced && !parked {
            let (restored, restore_error) = self.restore_snapshot(&client, session_id);
            Some(json!({
                "session_id": session_id,
                "old_pid": old_pid,
                "new_pid": status.pid,
                "cause": "stale_state",
                "recovery_ms": round_ms(started_at.elapsed().as_secs_f64() * 1000.0),
                "original_error": original_error,
                "restored_snapshot": restored,
                "restore_error": restore_error,
            }))
        } else {
            None
        };
        Ok(EnsureOutcome {
            client,
            recovery,
            started: spawned,
        })
    }

    /// [`Self::status`] with its own probe timeout, for callers that want a quick answer or
    /// none (a GPU-wait error naming the sessions that hold the slots).
    pub fn status_within(
        &self,
        session_id: &str,
        probe_timeout: Duration,
    ) -> Result<SessionStatus> {
        self.status_with_timeout(session_id, probe_timeout)
    }

    pub fn status(&self, session_id: &str) -> Result<SessionStatus> {
        validate_session_id(session_id)?;
        self.status_with_timeout(session_id, Duration::from_secs(2))
    }

    /// Status shape for a session with no registry entry (used by pool.status
    /// and by the CLI when a name has never been started).
    pub fn not_found_status(&self, session_id: &str) -> SessionStatus {
        SessionStatus {
            session_id: session_id.to_string(),
            pid: None,
            socket_path: self
                .socket_path(session_id)
                .unwrap_or_else(|_| self.sockets_dir.join(format!("{session_id}.sock"))),
            token: None,
            started_at: None,
            log_file: self
                .log_path(session_id)
                .unwrap_or_else(|_| self.logs_dir.join(format!("{session_id}.log"))),
            running: false,
            healthy: false,
            stale: false,
            socket_exists: false,
            status: SessionState::NotFound,
            blender_version: None,
            uptime_s: None,
            objects_count: None,
            idle_timeout_secs: Some(self.config.idle_shutdown_secs),
            idle_seconds: None,
            gpu: None,
            runtime_fs: runtime_fs_network(&self.runtime_root),
            work: None,
        }
    }

    fn status_with_timeout(
        &self,
        session_id: &str,
        probe_timeout: Duration,
    ) -> Result<SessionStatus> {
        let liveness = self.liveness(session_id)?;
        let alive = liveness.is_alive();
        let Some(record) = self.read_record(session_id) else {
            let mut status = self.not_found_status(session_id);
            if alive {
                // A daemon holds the session without a record (one started by hand).
                status.pid = liveness.pid();
                status.status = SessionState::Unresponsive;
            }
            return Ok(status);
        };

        let socket_exists = record.socket_path.exists();
        let mut status = SessionStatus {
            session_id: session_id.to_string(),
            pid: liveness.pid(),
            socket_path: record.socket_path.clone(),
            token: Some(record.token.clone()),
            started_at: Some(record.started_at),
            log_file: record.log_file.clone(),
            running: false,
            healthy: false,
            stale: !alive,
            socket_exists,
            status: if alive {
                SessionState::Unresponsive
            } else {
                SessionState::Stale
            },
            blender_version: None,
            uptime_s: None,
            objects_count: None,
            idle_timeout_secs: Some(self.config.idle_shutdown_secs),
            idle_seconds: None,
            gpu: None,
            runtime_fs: runtime_fs_network(&self.runtime_root),
            work: None,
        };
        if alive && let Some(info) = self.probe(&record, probe_timeout, Some(session_id)) {
            status.running = true;
            status.healthy = true;
            status.stale = false;
            status.status = SessionState::Running;
            status.blender_version = info
                .get("blender_version")
                .and_then(Value::as_str)
                .map(str::to_string);
            status.uptime_s = info.get("uptime_s").and_then(Value::as_f64);
            status.objects_count = info.get("objects_count").and_then(Value::as_i64);
            status.idle_seconds = info.get("idle_seconds").and_then(Value::as_f64);
            status.gpu = info.get("gpu").cloned();
            status.work = info.get("running").filter(|r| !r.is_null()).cloned();
        }
        Ok(status)
    }

    pub fn stop(&self, session_id: &str) -> Result<bool> {
        self.stop_with(session_id, true)
            .map(|outcome| outcome.was_running)
    }

    /// Stop a session and wait until its daemon has exited (its lock is released), by
    /// [`ExitRule::WhileStopping`]: the daemon cancels what it runs and is waited for while it
    /// winds that down. With `kill`, a daemon that still holds the lock when the wait gives up gets
    /// SIGTERM, then SIGKILL on Unix (TerminateProcess on Windows). A daemon that is still exiting
    /// keeps its record, so the next stop finds and waits for it again.
    pub fn stop_with(&self, session_id: &str, kill: bool) -> Result<StopOutcome> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        self.stop_unlocked_with(session_id, kill)
    }

    fn stop_unlocked(&self, session_id: &str) -> Result<bool> {
        self.stop_unlocked_with(session_id, true)
            .map(|outcome| outcome.was_running)
    }

    fn stop_unlocked_with(&self, session_id: &str, kill: bool) -> Result<StopOutcome> {
        let started = Instant::now();
        if let Ok(mut snapshots) = self.snapshots.lock() {
            snapshots.remove(session_id);
        }
        let liveness = self.liveness(session_id)?;
        let record = self.read_record(session_id);
        let wait = self.end_daemon(session_id, record.as_ref(), ExitRule::WhileStopping, kill)?;
        let exited = wait.exited;
        if exited {
            match &record {
                Some(record) => self.cleanup_files(record, false),
                None => self.remove_scratch_dirs(session_id),
            }
        }
        Ok(StopOutcome {
            was_running: liveness.is_alive(),
            stopped: liveness.is_alive() && exited,
            pid: liveness.pid(),
            elapsed: started.elapsed(),
            reason: wait.reason,
            running: wait.running,
        })
    }

    /// Where a session generation's adoption marker lives (owner-only `<id>.adopted` beside
    /// its record). It holds the token of the generation another caller adopted; a marker left
    /// by an older generation never matches a newer token, so no new record field (which older
    /// binaries refuse) is needed.
    fn adoption_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(self.sessions_dir.join(format!("{session_id}.adopted")))
    }

    /// Whether `token`'s generation was marked adopted. An unreadable marker is an error, not
    /// "not adopted": closing on it would end a session another caller is using.
    fn is_adopted(&self, session_id: &str, token: &str) -> Result<bool> {
        let path = self.adoption_path(session_id)?;
        match std::fs::read_to_string(&path) {
            Ok(owner) => Ok(owner.trim() == token),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(SupervisorError::io(
                format!("read {}", path.display()),
                error,
            )),
        }
    }

    /// Mark `token`'s generation adopted (caller holds the session lock, or no other process may
    /// write it). A marker that cannot be written is returned: the starter's EOF may close the
    /// session instead.
    fn adopt(&self, session_id: &str, token: &str) -> Result<bool> {
        if token.is_empty() || self.is_adopted(session_id, token)? {
            return Ok(!token.is_empty());
        }
        let path = self.adoption_path(session_id)?;
        crate::durable::write_atomic(&path, token.as_bytes())
            .map_err(|e| SupervisorError::io(format!("write {}", path.display()), e))?;
        Ok(true)
    }

    /// Before sending work, record adoption of the generation we connected
    /// to. A stale registration is a failed attach, not a successful adoption.
    pub fn mark_adopted(&self, session_id: &str, token: &str) -> Result<()> {
        validate_session_id(session_id)?;
        // Once adopted, this generation can never be closed by its starter's
        // EOF. Job-control traffic need not queue behind a slow supervisor.
        if !token.is_empty() && self.is_adopted(session_id, token)? {
            return Ok(());
        }
        let _lock = self.lock(session_id)?;
        if !token.is_empty()
            && self
                .read_record(session_id)
                .is_some_and(|r| r.token == token)
            && self.liveness(session_id)?.is_alive()
        {
            self.adopt(session_id, token)?;
            return Ok(());
        }
        Err(SupervisorError::NotRegistered {
            session_id: session_id.into(),
        })
    }

    /// Close the daemon a client spawned at EOF, but only if it is still that same live
    /// generation and no other caller attached meanwhile. Conditional and bounded: it never
    /// signals, never starts anything, and never waits long. Returns whether shutdown was sent.
    pub fn close_if_own(&self, session_id: &str, token: &str) -> Result<bool> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        let Some(record) = self.read_record(session_id) else {
            return Ok(false);
        };
        if record.token != token || self.is_adopted(session_id, token)? {
            return Ok(false);
        }
        if !self.liveness(session_id).is_ok_and(|l| l.is_alive()) {
            return Ok(false);
        }
        let asked = self
            .probe(&record, Duration::from_millis(500), Some(session_id))
            .is_some()
            && exchange_value(
                &record.socket_path,
                &record.token,
                "session.shutdown",
                json!({}),
                Duration::from_secs(1),
            )
            .is_ok();
        if asked {
            // The daemon removes its own record and socket on a clean exit; do not hold EOF
            // for a long wind-down.
            let _ = self.await_exit(session_id, ExitRule::Within(Duration::from_secs(1)));
        }
        Ok(asked)
    }

    /// Ask the session's daemon to exit and wait until its lock is released, by `rule`; with
    /// `kill`, signal the lock holder (SIGTERM, then SIGKILL on Unix; TerminateProcess on Windows)
    /// if it still holds it. Never signals anything but the process holding the lock.
    fn end_daemon(
        &self,
        session_id: &str,
        record: Option<&SessionRecord>,
        rule: ExitRule,
        kill: bool,
    ) -> Result<ExitWait> {
        let lock = self.life_lock_path(session_id)?;
        if !liveness::probe(&lock).is_alive() {
            return Ok(ExitWait {
                exited: true,
                ..ExitWait::default()
            });
        }
        let asked = record.is_some_and(|record| {
            self.probe(record, Duration::from_secs(1), Some(session_id))
                .is_some()
                && exchange_value(
                    &record.socket_path,
                    &record.token,
                    "session.shutdown",
                    json!({}),
                    Duration::from_secs(3),
                )
                .is_ok()
        });
        // A daemon that could not be asked (hung, or already exiting) is waited for only when
        // the caller will not signal it.
        let mut wait = ExitWait::default();
        if asked || !kill {
            wait = self.await_exit(session_id, rule)?;
            if wait.exited || !kill {
                return Ok(wait);
            }
        }
        for (sig, grace) in [
            (liveness::TERM, Duration::from_secs(3)),
            (liveness::KILL, Duration::from_secs(2)),
        ] {
            if let Ok(Signalled::Gone) = liveness::signal(&lock, sig) {
                wait.exited = true;
                return Ok(wait);
            }
            if liveness::wait_gone(&lock, Instant::now() + grace) {
                wait.exited = true;
                return Ok(wait);
            }
        }
        Ok(wait)
    }

    /// Wait for the session's daemon to exit (its lock to be released), by `rule`.
    pub fn await_exit(&self, session_id: &str, rule: ExitRule) -> Result<ExitWait> {
        let lock = self.life_lock_path(session_id)?;
        let silence = ba_protocol::silence_limit();
        let started = Instant::now();
        let mut answered = Instant::now();
        let mut pinged: Option<Instant> = None;
        let mut wait = ExitWait::default();
        loop {
            if !liveness::probe(&lock).is_alive() {
                wait.exited = true;
                return Ok(wait);
            }
            match rule {
                ExitRule::Within(limit) => {
                    if started.elapsed() >= limit {
                        wait.reason = Some(format!(
                            "it was still running {} ms after it was asked to stop",
                            limit.as_millis()
                        ));
                        return Ok(wait);
                    }
                }
                ExitRule::WhileStopping => {
                    if pinged.is_none_or(|at| at.elapsed() >= EXIT_PING_INTERVAL) {
                        pinged = Some(Instant::now());
                        let pong = self.read_record(session_id).and_then(|record| {
                            self.probe(&record, Duration::from_secs(2), Some(session_id))
                        });
                        if let Some(pong) = pong {
                            wait.running = pong.get("running").filter(|r| !r.is_null()).cloned();
                            match pong.get("stopping").and_then(Value::as_bool) {
                                Some(true) => answered = Instant::now(),
                                Some(false) => {
                                    wait.reason = Some(
                                        "it answers but is not shutting down (it did not take session.shutdown)"
                                            .to_string(),
                                    );
                                    return Ok(wait);
                                }
                                // A daemon from before protocol 3 does not say: its answers are
                                // no sign of winding down, so it gets the silence limit only.
                                None => {}
                            }
                        }
                    }
                    if answered.elapsed() >= silence {
                        let what = wait
                            .running
                            .as_ref()
                            .and_then(|r| r.get("command"))
                            .and_then(Value::as_str)
                            .map_or(String::new(), |command| format!(" while ending {command}"));
                        wait.reason = Some(format!(
                            "it stopped answering for {} s{what}",
                            silence.as_secs()
                        ));
                        return Ok(wait);
                    }
                }
            }
            std::thread::sleep(EXIT_POLL);
        }
    }

    /// After a session.shutdown reply: wait for the daemon's exit by [`ExitRule::WhileStopping`]
    /// and record `exited`; when it has not exited, `not_exited` says why, with its pid, what it
    /// was running and what to do. A lock this process holds itself (an in-process daemon) is not
    /// waited for.
    pub fn await_shutdown_exit(&self, result: &mut Value, session_id: &str) {
        let Ok(lock) = self.life_lock_path(session_id) else {
            return;
        };
        if liveness::probe(&lock).pid() == Some(std::process::id()) {
            return;
        }
        let Ok(wait) = self.await_exit(session_id, ExitRule::WhileStopping) else {
            return;
        };
        let Some(map) = result.as_object_mut() else {
            return;
        };
        map.insert("exited".into(), wait.exited.into());
        if !wait.exited {
            map.insert(
                "not_exited".into(),
                not_exited(session_id, liveness::probe(&lock).pid(), &wait),
            );
        }
    }

    pub fn restart(&self, session_id: &str) -> Result<SessionStatus> {
        self.stop(session_id)?;
        self.start(session_id)
    }

    /// Read session records from disk without probing or pinging any socket.
    pub fn list_records(&self) -> Vec<SessionRecord> {
        let Ok(entries) = std::fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if validate_session_id(stem).is_err() {
                continue;
            }
            if let Some(rec) = self.read_record(stem) {
                records.push(rec);
            }
        }
        records.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        records
    }

    pub fn list_sessions(&self) -> Vec<SessionStatus> {
        let Ok(entries) = std::fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut sessions = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if validate_session_id(stem).is_err() {
                continue;
            }
            if let Ok(status) = self.status_with_timeout(stem, Duration::from_millis(500)) {
                if status.stale {
                    // A dead daemon's record is reported once and then pruned, so a
                    // machine that crashed sessions does not hand them to every later
                    // listing. Its snapshots stay for the next start to adopt.
                    self.prune_stale_record(stem);
                }
                sessions.push(status);
            }
        }
        sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        sessions
    }

    /// Remove a dead session's record and socket, unless a daemon was started for the same
    /// session meanwhile: the lock makes a concurrent start wait, and the session is probed
    /// again under it. A live daemon's record is never touched.
    fn prune_stale_record(&self, session_id: &str) {
        let Ok(_lock) = self.lock(session_id) else {
            return;
        };
        let Some(record) = self.read_record(session_id) else {
            return;
        };
        if !matches!(self.liveness(session_id), Ok(Liveness::Gone)) {
            return;
        }
        if record.socket_path.exists() && self.socket_dir_allowed(&record.socket_path) {
            discard_socket(&record.socket_path);
        }
        self.remove_record(session_id);
    }

    // -- calls / recovery -------------------------------------------------

    /// Run one command, auto-starting the session and recovering once from a
    /// crashed daemon. On recovery the last tracked snapshot is restored first.
    pub fn call(&self, session_id: &str, cmd: &str, params: Value) -> Result<Value> {
        self.call_with_mode(session_id, cmd, params, true)
    }

    pub fn call_simple(&self, session_id: &str, cmd: &str) -> Result<Value> {
        self.call(session_id, cmd, json!({}))
    }

    pub fn call_with_recovery(&self, session_id: &str, cmd: &str, params: Value) -> Result<Value> {
        self.call_with_mode(session_id, cmd, params, true)
    }

    fn call_with_mode(
        &self,
        session_id: &str,
        cmd: &str,
        params: Value,
        recover: bool,
    ) -> Result<Value> {
        validate_session_id(session_id)?;
        let (mut client, mut recovery) = self.ensure_running_ex(session_id)?;
        let mut outcome = client.call(cmd, params.clone());
        if matches!(&outcome,Err(SupervisorError::Remote(error)) if error.code==ErrorCode::InvalidState && crate::parking::refused(error.details.as_ref()))
        {
            crate::parking::after_park(&self.runtime_root, session_id)
                .map_err(SupervisorError::Internal)?;
            (client, recovery) = self.ensure_running_ex(session_id)?;
            outcome = client.call(cmd, params.clone());
        }
        // A daemon shutting down refused it unrun: send it to the fresh one ensure starts.
        else if matches!(&outcome, Err(SupervisorError::Remote(error)) if error.code == ErrorCode::SessionStopping)
        {
            (client, recovery) = self.ensure_running_ex(session_id)?;
            outcome = client.call(cmd, params.clone());
        }
        match outcome {
            Ok(result) => {
                self.track_snapshot(session_id, cmd, &params, &result);
                Ok(attach_recovery(result, recovery))
            }
            Err(e) if recover && e.is_connection_error() => {
                self.recover_call(session_id, cmd, &params, e)
            }
            Err(e) => Err(e),
        }
    }

    fn restore_snapshot(
        &self,
        client: &SessionClient,
        session_id: &str,
    ) -> (Option<String>, Option<String>) {
        let snapshot = self
            .last_snapshot_path(session_id)
            .filter(|path| path.is_file());
        let Some(snapshot) = snapshot else {
            return (None, None);
        };
        let path = snapshot.to_string_lossy().to_string();
        match client.call("session.open", json!({ "path": path })) {
            Ok(_) => (Some(path), None),
            Err(e) => (None, Some(e.to_string())),
        }
    }

    fn recover_call(
        &self,
        session_id: &str,
        cmd: &str,
        params: &Value,
        original_error: SupervisorError,
    ) -> Result<Value> {
        let started_at = Instant::now();
        let original = original_error.to_string();
        if let Some(record) = self.read_record(session_id) {
            let _lock = self.lock(session_id)?;
            if !self
                .end_daemon(
                    session_id,
                    Some(&record),
                    ExitRule::Within(Duration::ZERO),
                    true,
                )?
                .exited
            {
                return Err(self.unreachable(
                    session_id,
                    self.liveness(session_id)?,
                    "its daemon dropped the connection and did not exit when signalled",
                ));
            }
            self.adopt_crash_snapshot(session_id);
            self.cleanup_files(&record, true);
        }

        let status = self.start(session_id)?;
        let client = self.ensure_running(session_id)?;
        let (restored, restore_error) = self.restore_snapshot(&client, session_id);
        let result = match client.call(cmd, params.clone()) {
            Ok(result) => result,
            Err(e) if e.is_connection_error() => {
                return Err(SupervisorError::RecoveryFailed {
                    command: cmd.to_string(),
                    original,
                });
            }
            Err(e) => return Err(e),
        };
        self.track_snapshot(session_id, cmd, params, &result);
        let recovery = json!({
            "session_id": session_id,
            "old_pid": null,
            "new_pid": status.pid,
            "cause": "crash",
            "recovery_ms": round_ms(started_at.elapsed().as_secs_f64() * 1000.0),
            "original_error": original,
            "restored_snapshot": restored,
            "restore_error": restore_error,
        });
        Ok(attach_recovery(result, Some(recovery)))
    }

    /// One-shot request helper kept from the skeleton (used by ba CLI).
    pub fn send_request(
        socket_path: &Path,
        req: &Request,
        timeout: Duration,
    ) -> std::result::Result<Response, String> {
        exchange(socket_path, req, timeout).map_err(|e| e.to_string())
    }
}

/// Remove a daemon's registry entry when it exits cleanly (session.shutdown, idle timeout), so no
/// stale record is left for the next `ba daemon status` / `list`. Called by the daemon while it
/// still holds the session's lock, so the record is its own: no other daemon of the session can
/// exist until it releases the lock.
pub fn remove_own_record(runtime_root: &Path, session_id: &str) {
    if validate_session_id(session_id).is_err() {
        return;
    }
    for name in [
        format!("{session_id}.json"),
        format!("{session_id}.adopted"),
    ] {
        let _ = std::fs::remove_file(runtime_root.join("sessions").join(name));
    }
}

/// The protocol a session.ping answer reports; 0 for a daemon from before protocol versions.
fn pong_protocol(pong: &Value) -> u32 {
    pong.get("protocol")
        .and_then(Value::as_u64)
        .map_or(0, |protocol| protocol as u32)
}

/// The report of a daemon that has not exited: why, its pid, what it was running, and the one
/// thing that ends it now (nothing else will: the supervisor does not signal on its own).
pub fn not_exited(session_id: &str, pid: Option<u32>, wait: &ExitWait) -> Value {
    json!({
        "pid": pid,
        "alive": pid.is_some(),
        "reason": wait.reason,
        "running": wait.running,
        "action": format!(
            "ba daemon stop --session {session_id} --kill (ends what it runs)"
        ),
    })
}

fn attach_recovery(result: Value, recovery: Option<Value>) -> Value {
    let Some(recovery) = recovery else {
        return result;
    };
    let mut map = match result {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("result".to_string(), other);
            map
        }
    };
    map.insert("_recovered".to_string(), Value::Bool(true));
    map.insert("_recovery".to_string(), recovery);
    Value::Object(map)
}

fn exchange(socket_path: &Path, req: &Request, timeout: Duration) -> std::io::Result<Response> {
    let mut stream = transport::connect(socket_path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write_frame(&mut stream, req)?;
    match Response::read(&mut stream, &mut |_| {})? {
        Some(response) => Ok(response),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "daemon closed socket before responding",
        )),
    }
}

fn exchange_value(
    socket_path: &Path,
    token: &str,
    cmd: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let request = Request {
        id: Some("supervisor".to_string()),
        cmd: cmd.to_string(),
        params,
        token: Some(token.to_string()),
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    let response = exchange(socket_path, &request, timeout)
        .map_err(|e| SupervisorError::io(format!("call {cmd} on {}", socket_path.display()), e))?;
    if response.ok {
        return Ok(response.result.unwrap_or_else(|| Value::Object(Map::new())));
    }
    Err(SupervisorError::Remote(response.error.unwrap_or_else(
        || {
            CommandError::new(
                ErrorCode::InternalError,
                "daemon returned an error without a body",
            )
            .with_hint("Check the ba-daemon log for the underlying Blender error.")
            .to_body()
        },
    )))
}

/// Every `<session>-<pid>` snapshot dir of this session whose owner is gone
/// ([`crate::liveness::OwnedDir`]): a live owner's (a daemon waiting for the session's lock, an
/// in-process session of the same name) is never adopted or removed.
fn session_scratch_dirs(scratch: &Path, session_id: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(scratch) else {
        return Vec::new();
    };
    let prefix = format!("{session_id}-");
    entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.strip_prefix(&prefix)
                    .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
            })
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && !dir_owned(path))
        .collect()
}

/// The newest snapshot a gone daemon of this session left in the scratch folder, with its mtime.
fn newest_crash_snapshot(scratch: &Path, session_id: &str) -> Option<(PathBuf, SystemTime)> {
    session_scratch_dirs(scratch, session_id)
        .into_iter()
        .filter_map(|dir| newest_blend(&dir))
        .max_by_key(|(_, modified)| *modified)
}

/// The most recently written .blend in dir and its mtime.
fn newest_blend(dir: &Path) -> Option<(PathBuf, SystemTime)> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "blend"))
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|meta| meta.is_file())?;
            Some((entry.path(), meta.modified().ok()?))
        })
        .max_by_key(|(_, modified)| *modified)
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Remove a socket or endpoint file, whichever the transport uses. Missing files are fine.
fn discard_socket(path: &Path) {
    let _ = transport::remove_endpoint(path);
}

/// Start the daemon detached from the supervisor: in its own session on Unix, in no console and
/// its own process group on Windows, so it outlives the CLI and a Ctrl+C on the terminal.
#[cfg(unix)]
fn detach(command: &mut Command) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    // SAFETY: setsid(2) is async-signal-safe and the only action in the child before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(windows)]
fn detach(command: &mut Command) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};

    // CreateProcess inherits all inheritable handles, even with explicit stdio. A
    // captured CLI's original pipes would otherwise stay open in the daemon and
    // its caller would wait for EOF until idle shutdown. The daemon uses its log.
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // SAFETY: borrowed process handles; only the inheritance bit changes.
        unsafe {
            if GetFileType(handle) == FILE_TYPE_PIPE
                && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    Ok(())
}

fn random_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| SupervisorError::Internal(format!("cannot generate session token: {e}")))?;
    Ok(hex(&bytes))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round_ms(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}
