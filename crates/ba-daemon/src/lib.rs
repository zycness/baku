//! In-process Rust Blender daemon (RS-15).
//!
//! One `ba-daemon` process owns one in-process Blender 5.3 context (initialised on
//! the main thread), serves many local-socket clients, and executes commands through
//! a single main-thread actor. Long work runs as background jobs in a FIFO
//! queue with live per-frame progress and cancellation.
//!
//! # Integration contract
//!
//! * **Spawn** (RS-14 supervisor, RS-16 CLI):
//!   ```text
//!   ba-daemon --socket PATH --session NAME [--token T] [--gpu] [--idle-shutdown SECS]
//!             [--config PATH] [--max-jobs N]
//!   ```
//!   Prints `READY <socket>` once Blender is initialised, Cycles' compute device is resolved
//!   and the socket is bound (before serving). On Unix the socket directory is created 0700 and
//!   the socket is 0600; on Windows the socket inherits the per-user runtime folder's ACL and the
//!   session token is the authorization check.
//! * **Wire format** (ba-protocol): 4-byte big-endian length + JSON `Request` /
//!   `Response` / `ProgressEvent` frames over one local stream connection
//!   (`ba_protocol::transport`: AF_UNIX on Unix and Windows).
//! * **Auth**: when `--token` (or `BAKU_TOKEN`) is set, every request must carry
//!   the same `token`; otherwise it gets `AUTH_ERROR`.
//! * **Background jobs**: any command's params may add
//!   `{"background": true, "job_name": "..."}`.
//!   The daemon strips those keys, answers `{"job_id": ..., "state": "queued"}`
//!   immediately, and runs the command later on the actor.
//! * **Progress streaming** (RS-16 CLI, RS-17 MCP): `job.wait` with
//!   `"stream_progress": true` first writes retained + live `ProgressEvent` frames
//!   for that job, then the final `Response`. Events carry `job_id` and no `ok` field;
//!   read frames until one has `ok`.
//! * **job.list / job.status / job.cancel** are answered from the thread-safe queue,
//!   never through the actor, so they work while a render is in flight.
//! * **GPU when available**: `--gpu` (ba-daemon decides from BAKU_GPU, else config
//!   gpu, auto by default = when a usable GPU device exists). Without it Blender is
//!   initialised with `init_gpu = 0`: no Vulkan device, no OptiX context. With it the GPU
//!   module still initialises lazily, so an idle daemon holds no VRAM. session.info gpu (with
//!   its reason) reports the choice.
//!
//! `daemon.selftest` is an internal, spec-less diagnostic job (submit with
//! `"background": true`): it sleeps in steps, publishes progress and honours
//! cancellation, which lets queue/progress/cancel be tested without a GPU.
//! * **Idle shutdown**: with `idle_shutdown_secs > 0` (config, or
//!   `--idle-shutdown`), no client connections and no queued/running jobs, the
//!   actor returns, the engine is dropped (`ba_shutdown`) releasing VRAM, and the
//!   socket file disappears. `--idle-shutdown 0` disables it.
//! * **Unclaimed eager starts**: `BAKU_UNCLAIMED` (`1`, or a number of seconds;
//!   see [`unclaimed_lease_from_env`]) marks a daemon started on spec for a caller that
//!   has not used it yet. Its first authenticated *operation* claims it; liveness probes
//!   (`session.ping`, `job.*`, `config.get`) do not, and `session.ping` reports
//!   `unclaimed` and `lease_expires_in_s`. If none arrives within the lease (90 s by
//!   default) the daemon exits like an idle one. A claimed session, and any queued or running
//!   job, is never ended by the lease; a caller's EOF only closes its connection, never a
//!   session (closing a session it started is the client's decision, DESIGN §2 EOF row).
//! * **Scene-replacing commands**: a top-level `session.open`/`session.reset`, sent or
//!   `background: true`, is refused unrun with `INVALID_STATE` (`details.reason` =
//!   `SESSION_BUSY`) while a job is queued or running: it is never delayed behind that job
//!   and never wipes the scene the job built.
//!
//! All handlers run on the main thread; job control and progress are the only
//! cross-thread surface.

mod actor;
mod jobs;
mod server;

use ba_commands::handlers::config;
use ba_protocol::transport;
use ba_supervisor::boot::{self, Stage};
use blender_sys::BlenderEngine;
use server::{ActorMsg, Shared};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

pub use jobs::{
    CancelInfo, DaemonBackend, JobKind, JobOutcome, JobQueue, JobRecord, JobState, NewJob,
};

/// Daemon startup options (all CLI flags map onto this).
#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub socket_path: PathBuf,
    pub session_id: String,
    pub token: Option<String>,
    /// Initialise Blender's GPU backend (Vulkan/OptiX). Default: false (VRAM-free).
    pub gpu: bool,
    /// Overrides `config.idle_shutdown_secs`; `Some(Duration::ZERO)` disables idle shutdown.
    pub idle_shutdown: Option<Duration>,
    /// Config file to load/persist instead of the user default.
    pub config_path: Option<PathBuf>,
    /// Finished jobs kept for `job.list` / `job.status` before trimming.
    pub max_jobs_retained: usize,
    /// The runtime folder holding the session's life lock and record
    /// (`ba_supervisor::resolve_runtime_root`: BAKU_RUNTIME_DIR, else ~/.baku).
    pub runtime_root: PathBuf,
    /// Optional log level override applied before the config file is loaded.
    pub log_level: Option<String>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            socket_path: ba_supervisor::socket_path_for(
                &ba_supervisor::resolve_runtime_root(None),
                "default",
            ),
            session_id: "default".to_string(),
            token: None,
            gpu: false,
            idle_shutdown: None,
            config_path: None,
            max_jobs_retained: 256,
            log_level: None,
            runtime_root: ba_supervisor::resolve_runtime_root(None),
        }
    }
}

/// Bind the session's socket. The caller holds the session's life lock, which makes it the owner
/// of the path: whatever a gone daemon left there is removed. On Unix the socket and its folder
/// are made owner-only (0700 / 0600); on Windows the per-user runtime folder's ACL is the outer
/// layer and the session token is the authorization check.
fn bind_socket(path: &Path) -> Result<(transport::Listener, (u64, u64)), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("cannot remove {}: {}", path.display(), e));
        }
        _ => {}
    }
    let listener =
        transport::bind(path).map_err(|e| format!("cannot bind {}: {}", path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot chmod {}: {}", path.display(), e))?;
    }
    let identity = file_identity(path).ok_or_else(|| format!("{} vanished", path.display()))?;
    Ok((listener, identity))
}

/// Identity of the file at `path`: Unix device and inode, Windows socket creation
/// and write times (AF_UNIX endpoints cannot be opened as regular files). The daemon
/// re-binds its socket when the identity changes, which tells it the file it bound was removed or
/// replaced.
#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(windows)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.creation_time(), metadata.last_write_time()))
}

/// How often the daemon checks that its socket and life lock files are still its own.
const WATCH_TICK: Duration = Duration::from_millis(200);

/// The lease of a session started eagerly for a caller that has not used it yet, when
/// `BAKU_UNCLAIMED=1`.
const MAX_UNCLAIMED_SECS: u64 = 24 * 60 * 60;
pub const UNCLAIMED_LEASE: Duration = Duration::from_secs(90);

/// The eager-start lease from `BAKU_UNCLAIMED`: unset, empty, `0` or false means none (the
/// default); `1`/`true`/`yes`/`on` means [`UNCLAIMED_LEASE`]; a number is that many seconds.
///
/// A caller that starts a worker before anything is known to be needed sets it: the first
/// authenticated operation claims the session, liveness probes do not, and an unclaimed session
/// exits when the lease ends, so a lost reply leaves no worker (and no VRAM) behind.
pub fn unclaimed_lease_from_env() -> Option<Duration> {
    let raw = std::env::var("BAKU_UNCLAIMED").ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "no" | "off" => None,
        "1" | "true" | "yes" | "on" => Some(UNCLAIMED_LEASE),
        other => match other.parse::<u64>() {
            // At most a day: a typo must not warm a worker forever.
            Ok(secs) if secs > 0 => Some(Duration::from_secs(secs.min(MAX_UNCLAIMED_SECS))),
            _ => {
                eprintln!(
                    "ba-daemon: warning: ignoring BAKU_UNCLAIMED={}; use 1 or a number of seconds",
                    raw.trim()
                );
                None
            }
        },
    }
}

/// Watch the session's two files until `stop` disconnects. A socket file removed or replaced
/// under the daemon is bound again (holding the lock, the daemon owns the path; clients find it
/// only there). A life lock file removed or replaced means every other process now sees the
/// session as gone and may start a successor: the daemon exits at once, deleting nothing (none of
/// the session's paths are its own any more), like a crash.
fn watch_session_files(
    life: Arc<ba_supervisor::LifeLock>,
    socket_path: PathBuf,
    mut identity: (u64, u64),
    accept: Arc<std::sync::Mutex<Option<thread::JoinHandle<()>>>>,
    spawn_accept: impl Fn(transport::Listener) -> thread::JoinHandle<()>,
    stop: mpsc::Receiver<()>,
) {
    while let Err(mpsc::RecvTimeoutError::Timeout) = stop.recv_timeout(WATCH_TICK) {
        if !life.still_at_path() {
            eprintln!(
                "ba-daemon: the session lock file {} was removed or replaced; exiting without touching the session's files",
                life.path().display()
            );
            // SAFETY: _exit ends the process without running destructors or atexit handlers,
            // which would remove files that may now belong to a successor. The C runtime's
            // _exit has the same meaning on Windows (ExitProcess, no atexit).
            unsafe { libc::_exit(3) };
        }
        if file_identity(&socket_path) == Some(identity) {
            continue;
        }
        match bind_socket(&socket_path) {
            Ok((listener, bound)) => {
                identity = bound;
                eprintln!(
                    "ba-daemon: the socket file {} was removed or replaced; bound it again",
                    socket_path.display()
                );
                // The previous accept loop keeps waiting on its unlinked socket; it holds
                // nothing a client can reach and ends with the process.
                let handle = spawn_accept(listener);
                *accept.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            }
            Err(error) => eprintln!("ba-daemon: cannot bind the socket again: {error}"),
        }
    }
}

/// The environment a daemon sets before Blender loads the GPU driver so that it uses the shared
/// shader cache at `root`, bounded by `size` bytes (config.shader_cache_size).
///
/// Blender, Cycles and NVIDIA's driver keep their caches under XDG_CACHE_HOME. NVIDIA's driver
/// gets half of the bound (`nvidia_present`; other drivers ignore the variables); with 0 it keeps
/// no cache. Without a bound of its own the driver keeps 1 GiB, shared by every program of the
/// user: once other programs' shaders fill it, ours are evicted and each fresh daemon recompiles
/// them (one measured example: a 58-material contact sheet went from ~0.3 s to ~9 s per frame).
pub fn shader_cache_env(
    root: &Path,
    size: u64,
    nvidia_present: bool,
) -> Vec<(&'static str, std::ffi::OsString)> {
    let mut env = vec![("XDG_CACHE_HOME", root.as_os_str().to_owned())];
    if nvidia_present {
        if size == 0 {
            env.push(("__GL_SHADER_DISK_CACHE", "0".into()));
        } else {
            let budget = ba_supervisor::ShaderCache::driver_budget(size);
            env.push(("__GL_SHADER_DISK_CACHE_SIZE", budget.to_string().into()));
        }
    }
    env
}

/// Serve one session on `socket_path` with the classic four-argument API.
///
/// `init_gpu` maps to [`ServerOptions::gpu`]; every other option takes its
/// default (idle timeout from `BaConfig`, user config file).
pub fn serve_session(
    socket_path: &Path,
    session_id: &str,
    token: Option<&str>,
    init_gpu: bool,
) -> Result<(), String> {
    serve_session_with(ServerOptions {
        socket_path: socket_path.to_path_buf(),
        session_id: session_id.to_string(),
        token: token.map(str::to_string),
        gpu: init_gpu,
        ..ServerOptions::default()
    })
}

/// Initialise Blender on this thread (the actor thread) and serve until shutdown.
///
/// Returns `Ok(())` after the engine has been dropped and the socket removed;
/// any initialisation or bind failure is returned as a human-readable message.
pub fn serve_session_with(opts: ServerOptions) -> Result<(), String> {
    serve_with_residency(opts, false)
}

/// Explicitly share the host residency domain even for GPU-free workers.
pub fn serve_with_residency(mut opts: ServerOptions, manage_cpu: bool) -> Result<(), String> {
    let _ = ba_commands::BUILD.set((
        env!("BA_BUILD_VERSION"),
        env!("BA_BUILD_COMMIT"),
        env!("BA_BUILD_DATE"),
    ));
    if let Some(path) = &opts.config_path {
        config::set_config_path_override(Some(path.clone()));
    }
    let socket_path = opts.socket_path.clone();
    // The session's life lock comes first: holding it makes this daemon the session's only one,
    // and the owner of its socket path, record and snapshot dirs. It is released last.
    let lock_path = ba_supervisor::life_lock_path(&opts.runtime_root, &opts.session_id);
    boot::enter(Stage::Lock);
    if let Some(pid) = ba_supervisor::probe(&lock_path).pid() {
        eprintln!(
            "ba-daemon: session '{}' is held by pid {pid}; waiting for it to exit",
            opts.session_id
        );
    }
    let life = Arc::new(
        ba_supervisor::LifeLock::acquire(&lock_path)
            .map_err(|e| format!("cannot lock {}: {}", lock_path.display(), e))?,
    );
    let runtime_fs = ba_supervisor::runtime_fs_network(&opts.runtime_root);
    if let Some(fs) = &runtime_fs {
        eprintln!(
            "ba-daemon: warning: the runtime folder {} is on {fs}, a network filesystem; session liveness is a flock there, which needs a local filesystem (set BAKU_RUNTIME_DIR to a local folder)",
            opts.runtime_root.display()
        );
    }
    ba_commands::handlers::session::set_runtime_fs(runtime_fs);

    ba_commands::handlers::gpu::set_reason(if opts.gpu {
        "started with --gpu"
    } else {
        "started without --gpu"
    });
    // The session's scratch dir (the daemon binary's TMPDIR), owned before Blender starts.
    let scratch = ba_commands::state::session_dir(
        &ba_protocol::platform::scratch_dir_in(&opts.runtime_root),
        &opts.session_id,
    );
    let scratch = ba_supervisor::OwnedDir::create(&scratch)
        .map_err(|e| format!("cannot create {}: {}", scratch.display(), e))?;
    // Acquire in the process that owns the context, before the first Blender
    // call, including on direct daemon launches. The kernel releases a dead
    // owner's permit; no parent/child transfer window exists.
    let (policy, _) = config::load_config();
    policy.validate_host_policy()?;
    // Verify the launch decision again under the life lock, before
    // reserving a permit or touching the GPU, including on direct launch.
    let parked_gpu = ba_supervisor::parking::worker_gpu(&opts.runtime_root, &opts.session_id)?;
    if parked_gpu == Some(false) && opts.gpu {
        return Err(
            "SESSION_RESTORE_FAILED: a CPU document cannot be promoted to a GPU worker".into(),
        );
    }
    let permit = if opts.gpu || manage_cpu {
        boot::enter(Stage::Residency);
        Some(ba_supervisor::Permit::acquire_with_prefix(
            policy.max_gpu_sessions,
            &ba_supervisor::gpu_slot_prefix(&policy),
        )?)
    } else {
        None
    };
    let mut restore = ba_supervisor::parking::document(&opts.runtime_root, &opts.session_id)?;
    if restore.is_none() && std::env::var_os("BAKU_REQUIRE_CHECKPOINT").is_some() {
        return Err(
            "SESSION_RESTORE_FAILED: the requested checkpoint is no longer available".into(),
        );
    }
    if let Some((_, meta)) = &restore {
        if meta["build"]["commit"] != env!("BA_BUILD_COMMIT") {
            return Err(
                "SESSION_RESTORE_FAILED: checkpoint needs the original daemon build".into(),
            );
        }
        config::restore_session_overrides(
            serde_json::from_value(meta["overrides"].clone()).map_err(|e| e.to_string())?,
        )?;
    }
    // MAIN THREAD: single-init rule. Every later Blender call happens on this thread.
    boot::enter(Stage::Blender);
    let engine =
        BlenderEngine::init_default(opts.gpu).map_err(|e| format!("ba_init failed: {}", e))?;
    if opts.gpu && !engine.gpu_enabled() {
        // No GPU backend came up (no Vulkan driver, or no device it can use): GPU-free, as a
        // daemon started without the GPU. Blender's log above says what failed.
        let why = "no GPU backend could be initialised (see the daemon log): GPU-free, Cycles renders on the CPU";
        eprintln!("[ba-daemon] warning: {why}");
        ba_commands::handlers::gpu::remember_init_error(why);
        opts.gpu = false;
    }
    boot::enter(Stage::Devices);
    let started = actor::start(&engine, &opts);

    let queue = Arc::new(JobQueue::new(opts.max_jobs_retained));
    let mut state = ba_commands::SessionState::in_dir(&opts.session_id, scratch);
    // The lifetime flock is already exclusive. Leave the verified payload
    // intact on every failed load or process death up to the ready boundary.
    if let Some((dir, meta)) = &mut restore {
        let retained = |e: String| {
            format!(
                "SESSION_RESTORE_FAILED: {e}; checkpoint retained at {}/scene.blend",
                dir.display()
            )
        };
        for row in meta["job_history"]["jobs"]
            .as_array_mut()
            .ok_or_else(|| retained("missing job records".into()))?
        {
            ba_supervisor::parking::resolve_previews(row, dir, Some(&state.scratch_dir))
                .map_err(&retained)?;
        }
        ba_commands::checkpoint::restore(dir, meta, &engine, &mut state)
            .and_then(|()| queue.restore(&meta["job_history"]))
            .map_err(retained)?;
    }
    boot::enter(Stage::Socket);
    let (listener, identity) = bind_socket(&socket_path)?;
    if restore.is_some() {
        ba_supervisor::parking::resumed(&opts.runtime_root, &opts.session_id)?;
    }
    println!("READY {}", socket_path.display());
    let session_id = opts.session_id.clone();
    // The task system's wake rule "a job I named ended" (config `tasks`, read as it is then).
    let (tasks_root, tasks_session) = (opts.runtime_root.clone(), session_id.clone());
    queue.on_end(Box::new(move |job_id, state| {
        if config::live_config().is_none_or(|(_, config)| config.tasks)
            && let Err(error) = ba_supervisor::tasks::Store::new(&tasks_root).job_ended(
                &tasks_session,
                job_id,
                state,
            )
        {
            eprintln!(
                "ba-daemon: warning: job {job_id} ended unrecorded: {}",
                error.message
            );
        }
    }));
    let unclaimed_lease = unclaimed_lease_from_env();
    if let Some(lease) = unclaimed_lease {
        eprintln!(
            "[ba-daemon] unclaimed start: it exits after {} s unless its first operation claims it",
            lease.as_secs()
        );
    }
    let shared = Arc::new(Shared::new(
        session_id.clone(),
        queue.clone(),
        engine.version(),
        opts.gpu,
        parked_gpu,
        unclaimed_lease,
    ));
    ba_commands::handlers::jobs::install_backend(Arc::new(DaemonBackend::new(queue)));

    let (tx, rx) = mpsc::channel::<ActorMsg>();
    let accept_shared = Arc::clone(&shared);
    let accept_tx = tx.clone();
    let accept_opts = Arc::new(opts.clone());
    let spawn_accept = move |listener| {
        let (shared, tx, opts) = (
            Arc::clone(&accept_shared),
            accept_tx.clone(),
            Arc::clone(&accept_opts),
        );
        thread::spawn(move || server::accept_loop(listener, shared, tx, opts))
    };
    let accept = Arc::new(std::sync::Mutex::new(Some(spawn_accept(listener))));
    let (stop_watch, watch_stopped) = mpsc::channel::<()>();
    let watcher = {
        let (life, socket_path, accept) =
            (Arc::clone(&life), socket_path.clone(), Arc::clone(&accept));
        thread::spawn(move || {
            watch_session_files(
                life,
                socket_path,
                identity,
                accept,
                spawn_accept,
                watch_stopped,
            )
        })
    };

    let runtime_root = opts.runtime_root.clone();
    let result = actor::run(
        engine,
        opts,
        started,
        state,
        Arc::clone(&shared),
        rx,
        permit.as_ref(),
    );

    // Stop the watch first, so nothing binds the socket again once it is removed below.
    drop(stop_watch);
    let _ = watcher.join();
    shared.shutdown.store(true, Ordering::SeqCst);
    // Wake the blocking accept() loop immediately without polling.
    let _ = transport::connect(&socket_path);
    server::shutdown_streams(&shared);
    let accept_handle = accept.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(handle) = accept_handle {
        let _ = handle.join();
    }
    ba_commands::handlers::jobs::set_engine_ready(false);
    let _ = std::fs::remove_file(&socket_path);
    // Clean exit (session.shutdown, idle timeout): drop the session's record, then the lock.
    if !shared.parking() && result.is_ok() {
        ba_supervisor::parking::close(&runtime_root, &session_id)?;
    }
    ba_supervisor::session::remove_own_record(&runtime_root, &session_id);
    if let Ok(life) = Arc::try_unwrap(life) {
        life.release();
    }
    // Drop the park handoff only after the old socket, record and life
    // lock are gone. Requests refused unrun can now resolve the document.
    result.map(drop)
}

/// The line a daemon logs once at startup for the `BLENDER_AGENT_*` variables among `names`:
/// nothing reads them since blender-agent was renamed Baku, each is now `BAKU_*`. A report,
/// not compatibility: None when there are none.
pub fn renamed_env_notice(names: impl IntoIterator<Item = String>) -> Option<String> {
    const OLD: &str = "BLENDER_AGENT_";
    let mut old: Vec<String> = names.into_iter().filter(|n| n.starts_with(OLD)).collect();
    if old.is_empty() {
        return None;
    }
    old.sort();
    let new: Vec<String> = old.iter().map(|n| n.replacen(OLD, "BAKU_", 1)).collect();
    Some(format!(
        "[ba-daemon] warning: ignored {}: renamed to {}",
        old.join(", "),
        new.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_cache_env_points_every_cache_at_the_root_and_bounds_the_driver() {
        let root = Path::new("/runtime/shader-cache");
        let four_gib = ba_protocol::DEFAULT_SHADER_CACHE_SIZE;
        let env = |size, nvidia| -> Vec<(&str, String)> {
            shader_cache_env(root, size, nvidia)
                .into_iter()
                .map(|(name, value)| (name, value.to_string_lossy().into_owned()))
                .collect()
        };
        assert_eq!(
            env(four_gib, true),
            [
                ("XDG_CACHE_HOME", "/runtime/shader-cache".to_string()),
                ("__GL_SHADER_DISK_CACHE_SIZE", "2147483648".to_string()),
            ]
        );
        assert_eq!(
            env(0, true),
            [
                ("XDG_CACHE_HOME", "/runtime/shader-cache".to_string()),
                ("__GL_SHADER_DISK_CACHE", "0".to_string()),
            ]
        );
        // Without an NVIDIA driver its variables are never set.
        assert_eq!(
            env(four_gib, false),
            [("XDG_CACHE_HOME", "/runtime/shader-cache".to_string())]
        );
    }

    #[test]
    fn config_default_requests_four_gib_shader_cache() {
        assert_eq!(
            ba_protocol::BaConfig::default().shader_cache_size,
            4 * 1024 * 1024 * 1024
        );
    }
}
