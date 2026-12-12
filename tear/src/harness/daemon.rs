//! [`Daemon`]: one real `ba-daemon` per trial, isolated in the trial's data dir.
//!
//! Layout under the trial's folder [`trial_dir`], `/tmp/ba-tear-<uid>/<fnv64>`: `rt/` (the runtime
//! folder: sessions with their records and life locks, sockets, logs, locks), `config.json`
//! (BAKU_CONFIG), `xdg/{config,data,state,run,cache}` and `logs/<session>.log` (direct
//! spawns). The folder is short by construction, so the supervisor's socket path
//! (`rt/s/<fnv64>.sock` for long session names) fits the Unix limit whatever TMPDIR, and with it
//! tear's data dir, is.
//!
//! Each trial folder has a lock beside it (`<fnv64>.lock`, [`Trials`]) held by its host for as
//! long as the trial uses it; the kernel lets it go when the host dies. Only the lock's holder
//! makes or removes the folder, and it stops every daemon whose life lock is in the folder before
//! removing it: at Drop, and when a trial reuses the folder. A host tear kills (a host timeout
//! kills its process group) runs no Drop, and supervised daemons run in sessions of their own, so
//! each host process has a watchdog outside its group ([`start_trial_watchdog`]) that sweeps once
//! the host is gone: every folder whose lock is free. That is how a daemon of either kind dies
//! with its host, on every OS. A host's first trial sweeps too.
//!
//! Two ways to start ([`Launch`]): `Direct` spawns ba-daemon with explicit flags (`--no-idle` or
//! `--idle-shutdown N`, `--gpu` only when asked and BA_TEAR_GPU=1); `Supervisor` starts it
//! through `ba_supervisor::SessionManager` (runtime dir = the trial's, daemon program =
//! $BA_TEAR_BIN_DIR/ba-daemon) for lifecycle and recovery tests; the supervisor setsid()s its
//! daemons, so every PID it reports is recorded and killed on Drop.
//!
//! A non-GPU daemon gets the trial's own cache dir; a GPU daemon keeps the normal persistent
//! shader cache (a cold EEVEE compile is ~45 s).
//!
//! [`Daemon::finish`] stops the daemon the documented way (`session.shutdown` direct,
//! `SessionManager::stop` supervised) and checks **M-ALL-3**: its life lock is released (no
//! daemon of the session runs) and its file gone, its socket, session record and
//! `rt/scratch/<session>-<pid>` dirs (snapshots) and `mesh-*-<pid>.bin` buffers are
//! gone, and the supervisors' lock file isn't held. A leak is a failure, never a cleanup. Drop
//! only cleans (SIGKILL to the life lock's holder through `ba_supervisor::signal`; files removed).

use super::client::Client;
use ba_protocol::{BaConfig, GpuMode, SILENCE_LIMIT};
use ba_supervisor::{
    DaemonLauncher, SessionManager, ShaderCache, Signalled, life_lock_path, probe,
    resolve_runtime_root, signal, socket_path_for, validate_session_id, wait_gone,
};
use serde_json::json;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tear_host::{Failure, HostCtx};

pub const SESSION_PREFIX: &str = "teartest-";

/// The signal that ends a daemon without cleanup in crash tests. Windows has no signals:
/// `ba_supervisor::signal` terminates the lock holder there instead.
pub const SIGKILL: i32 = ba_supervisor::liveness::KILL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Launch {
    Direct,
    Supervisor,
}

#[derive(Clone, Debug)]
pub struct DaemonOpts {
    /// Session id suffix: the session is `teartest-<name>`; also the trial subdir.
    pub name: String,
    pub launch: Launch,
    /// Initialise Blender's GPU (refused unless BA_TEAR_GPU=1).
    pub gpu: bool,
    /// None: idle shutdown disabled (`--no-idle`); Some(n): `--idle-shutdown n`.
    pub idle_shutdown_secs: Option<u64>,
    /// Direct spawns only: require this request token (`--token`). Supervised daemons always
    /// get the supervisor's random token, which [`Daemon::client`] sends.
    pub token: Option<String>,
}

impl DaemonOpts {
    pub fn direct(name: &str) -> Self {
        Self {
            name: name.into(),
            launch: Launch::Direct,
            gpu: false,
            idle_shutdown_secs: None,
            token: None,
        }
    }

    pub fn supervised(name: &str) -> Self {
        Self {
            launch: Launch::Supervisor,
            ..Self::direct(name)
        }
    }

    #[must_use]
    pub fn gpu(mut self, on: bool) -> Self {
        self.gpu = on;
        self
    }

    #[must_use]
    pub fn idle_shutdown(mut self, secs: u64) -> Self {
        self.idle_shutdown_secs = Some(secs);
        self
    }

    #[must_use]
    pub fn token(mut self, token: &str) -> Self {
        self.token = Some(token.into());
        self
    }
}

/// $BA_TEAR_BIN_DIR (tear/run.sh sets it to the release folder with ba and ba-daemon).
pub fn bin_dir() -> Result<PathBuf, Failure> {
    std::env::var_os("BA_TEAR_BIN_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| {
            Failure::assert(
                "harness",
                "BA_TEAR_BIN_DIR is unset: run through tear/run.sh",
            )
        })
}

/// One of the run's binaries (`ba`, `ba-daemon`, `ba-tear`) with the platform's executable
/// suffix.
pub fn bin_tool(name: &str) -> Result<PathBuf, Failure> {
    Ok(bin_dir()?.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
}

/// Whether process `pid` exists. On Unix a signal 0 checks it; on Windows a process whose handle
/// can be opened and has not signalled is still running.
pub fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill(2) with signal 0 only checks for the process.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(windows)]
    {
        win::alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Whether the endpoint is there now: its socket file exists (Unix and Windows AF_UNIX both create
/// one), or something accepts connections at the path.
pub fn endpoint_present(endpoint: &Path) -> bool {
    #[cfg(unix)]
    {
        endpoint.exists()
    }
    #[cfg(not(unix))]
    {
        endpoint.exists() || ba_protocol::transport::probe(endpoint)
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    type Handle = *mut c_void;

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    pub fn alive(pid: u32) -> bool {
        // SAFETY: a plain Win32 lookup of a process handle; it is closed below.
        unsafe {
            let handle = OpenProcess(SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return false;
            }
            let state = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            state == WAIT_TIMEOUT
        }
    }
}

/// True when the run may start GPU daemons (tear/run.sh --gpu).
pub fn gpu_allowed() -> bool {
    std::env::var("BA_TEAR_GPU").as_deref() == Ok("1")
}

/// How many slots the run's own GPU slot prefix has: the run holds one of the machine's.
pub const RUN_GPU_SLOTS: usize = 1;

/// The run's own GPU slot prefix (BA_TEAR_GPU_SLOT_PREFIX, set by [`hold_gpu_slot`]): the trials'
/// GPU daemons and stock Blender take their slots there, through ba's admission, so they queue
/// only behind each other.
pub fn run_gpu_slot_prefix() -> Result<PathBuf, Failure> {
    std::env::var_os("BA_TEAR_GPU_SLOT_PREFIX")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            fail("BA_TEAR_GPU_SLOT_PREFIX is unset: GPU trials run through tear/run.sh --gpu, which holds the run's GPU slot")
        })
}

/// `ba-tear --hold-gpu-slot <command> [args...]`, how tear/run.sh --gpu runs tear: the GPU run is
/// one GPU job on the machine. It queues for one of ba's GPU slots (the user's config: cap,
/// prefix, VRAM headroom) with every session's renders, with no deadline, before any step's
/// clock starts: tear times every host call, so a step must never wait for renders outside the
/// run. Then it runs the command holding that slot, with BA_TEAR_GPU_SLOT_PREFIX naming the
/// run's own prefix ([`run_gpu_slot_prefix`]). Returns the command's exit code.
pub fn hold_gpu_slot(command: &[String]) -> i32 {
    use ba_supervisor::gpu_slot::{self, SlotRequest};
    let Some((program, args)) = command.split_first() else {
        eprintln!("usage: ba-tear --hold-gpu-slot <command> [args...]");
        return 2;
    };
    let config = match BaConfig::load() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("ba-tear: {e}");
            return 2;
        }
    };
    let run_dir = std::env::temp_dir().join(format!("ba-tear-gpu-{}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&run_dir) {
        eprintln!("ba-tear: {}: {e}", run_dir.display());
        return 1;
    }
    let prefix = ba_supervisor::gpu_slot_prefix(&config);
    let started = Instant::now();
    let admission = if config.gpu_slots == 0 {
        None
    } else {
        let request = SlotRequest {
            holder: Some("tear-gpu-run".into()),
            ..SlotRequest::new(config.gpu_slots, config.gpu_min_free_mib, &prefix)
        };
        let queued = |w: gpu_slot::Waiting| {
            eprintln!(
                "ba-tear: queued for a GPU {} at {} of {} ({}-<n>.lock)",
                w.reason.as_str(),
                w.position,
                w.queued,
                prefix.display()
            )
        };
        match gpu_slot::acquire(&request, &mut gpu_slot::system_free_mib, || false, queued) {
            Ok(admission) => Some(admission),
            Err(e) => {
                eprintln!("ba-tear: {e}");
                let _ = std::fs::remove_dir_all(&run_dir);
                return 1;
            }
        }
    };
    eprintln!(
        "ba-tear: the run holds GPU slot {} after {:.1} s",
        admission.as_ref().map_or("none (gpu_slots 0)".into(), |a| a
            .slot
            .path
            .display()
            .to_string()),
        started.elapsed().as_secs_f64()
    );
    let status = Command::new(program)
        .args(args)
        .env("BA_TEAR_GPU_SLOT_PREFIX", run_dir.join("gpu-slot"))
        .status();
    drop(admission);
    let _ = std::fs::remove_dir_all(&run_dir);
    match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("ba-tear: {program}: {e}");
            127
        }
    }
}

/// `ba-tear --wait-cycles-kernels`, tear/run.sh's step before GPU trials. A GPU session compiles
/// Cycles' kernels in the background from its start (`gpu.cycles_kernels`: minutes on a cold
/// Metal cache, nothing to compile on other devices). One GPU daemon, started as the trials start
/// theirs and so on their shader cache, is polled until that compile ends, outside tear's per-act
/// budget; then it is stopped, checked gone (M-ALL-3) and its folder removed. It fails when a
/// ping fails or has no `gpu`, when the daemon dies (its life lock released or held by another
/// PID) and when the compile fails. A long compile is the caller's timeout to bound; progress
/// goes to stderr every 10 s.
pub fn wait_for_cycles_kernels() -> Result<String, Failure> {
    // The run this folder belongs to: it exists while the wait runs, so no host's sweep takes the
    // folder, and goes after it.
    let owner = std::env::temp_dir().join(format!("ba-tear-kernels-{}", std::process::id()));
    std::fs::create_dir_all(&owner).map_err(|e| fail(format!("{}: {e}", owner.display())))?;
    let ctx = HostCtx {
        data_dir: owner.display().to_string(),
        ..Default::default()
    };
    let waited = (|| {
        let mut d = Daemon::start(&ctx, DaemonOpts::direct("cycles-kernels").gpu(true))?;
        let start = Instant::now();
        let state = wait_kernels(&mut d)?;
        d.finish()?;
        Ok(format!("{state} after {} s", start.elapsed().as_secs()))
    })();
    let _ = std::fs::remove_dir_all(&owner);
    waited
}

/// Pings `d` until its Cycles kernel compile ends; fails at once when the daemon has died (its
/// life lock released or held by another PID: the next ping would reach no daemon, or another).
fn wait_kernels(d: &mut Daemon) -> Result<&'static str, Failure> {
    let (pid, start) = (d.pid(), Instant::now());
    let mut reported = Duration::ZERO;
    loop {
        if d.holder() != Some(pid) {
            return Err(fail(format!(
                "the daemon (pid {pid}) died while Cycles' kernels compiled (lock holder now {:?})",
                d.holder()
            )));
        }
        let pong = d
            .client()?
            .call("session.ping", json!({}))?
            .expect_ok("kernels")?;
        if let Some(state) = kernels_state(&pong)? {
            return Ok(state);
        }
        if start.elapsed() >= reported + Duration::from_secs(10) {
            reported = start.elapsed();
            eprintln!(
                "ba-tear: Cycles kernels compiling ({} s)",
                reported.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// One `session.ping` reply's verdict on the kernel compile: None while it runs.
fn kernels_state(pong: &serde_json::Value) -> Result<Option<&'static str>, Failure> {
    let gpu = &pong["gpu"];
    if !gpu.is_object() {
        return Err(fail(format!("session.ping has no gpu: {pong}")));
    }
    match gpu
        .get("cycles_kernels")
        .and_then(serde_json::Value::as_str)
    {
        None => Ok(Some("none to compile")),
        Some("ready") => Ok(Some("ready")),
        Some("compiling") => Ok(None),
        Some(other) => Err(fail(format!("Cycles' kernels {other}: {gpu}"))),
    }
}
/// Where trial folders live: short and fixed (test scaffolding, never ba runtime state).
fn trials_base() -> PathBuf {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        PathBuf::from(format!("/tmp/ba-tear-{}", unsafe { libc::geteuid() }))
    }
    #[cfg(not(unix))]
    {
        // The system temp dir is already per-user on Windows.
        std::env::temp_dir().join("ba-tear")
    }
}

/// The write end of the watchdog's pipe: open exactly as long as this process lives.
static WATCHDOG: OnceLock<std::io::PipeWriter> = OnceLock::new();

/// Starts this host process's watchdog: `ba-tear --trial-watchdog` in a process group of its own
/// (tear's kill of the host's group misses it), reading a pipe only this process holds open (both
/// ends close-on-exec, so no daemon inherits it). When the host is gone, even SIGKILLed, the pipe
/// reaches EOF and the kernel has released the host's trial locks: the watchdog sweeps.
pub fn start_trial_watchdog() {
    let Ok((reader, writer)) = std::io::pipe() else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(exe);
    command
        .arg("--trial-watchdog")
        .stdin(reader)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    {
        // Its own process group, so a console Ctrl+C to the host's group misses it.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    let spawned = command.spawn();
    if spawned.is_ok() {
        let _ = WATCHDOG.set(writer);
    }
}

/// The watchdog (`ba-tear --trial-watchdog`): waits until its host is gone, then sweeps.
pub fn run_trial_watchdog() {
    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    Trials::new(trials_base()).sweep();
}

/// The tear run a trial belongs to: its data dir. Part of the folder's key, so runs never share
/// a folder.
fn trial_owner(ctx: &HostCtx) -> PathBuf {
    if ctx.data_dir.is_empty() {
        std::env::temp_dir().join(format!("ba-tear-{}", std::process::id()))
    } else {
        PathBuf::from(&ctx.data_dir)
    }
}

/// The trial's own folder for `name`, empty and held: `/tmp/ba-tear-<uid>/<fnv64 of run, name,
/// seed>`. A host process's first call also sweeps what dead hosts left ([`Trials::sweep`]).
pub fn trial_dir(ctx: &HostCtx, name: &str) -> Result<TrialDir, Failure> {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    let trials = Trials::new(trials_base());
    SWEPT.call_once(|| trials.sweep());
    let key = format!("{}\0{name}\0{:x}", trial_owner(ctx).display(), ctx.seed);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    trials
        .take(&format!("{hash:016x}"))
        .map_err(|e| Failure::assert("harness", e))
}

/// The folder trial folders live in. Each trial folder `<base>/<key>` has a lock file beside it,
/// `<base>/<key>.lock`, with the rule the daemons' life locks follow: whoever holds its flock
/// owns the folder, and the kernel releases it when the holder dies. A host holds it for as long
/// as the trial uses the folder ([`TrialDir`]). Only the holder makes or removes the folder, so
/// a folder never appears or goes under anyone else, and nothing touches a folder whose creator
/// is alive.
pub struct Trials {
    base: PathBuf,
}

impl Trials {
    pub fn new(base: PathBuf) -> Self {
        Self { base }
    }

    /// Takes the folder `key`, empty: its lock (waiting while a sweep or a dying host still has
    /// it), then, holding it, stops and removes what a previous holder left, then makes it.
    pub fn take(&self, key: &str) -> Result<TrialDir, String> {
        let dir = self.base.join(key);
        let lock_path = self.base.join(format!("{key}.lock"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let lock = loop {
            std::fs::create_dir_all(&self.base)
                .map_err(|e| format!("trial base {}: {e}", self.base.display()))?;
            match lock_free(&lock_path) {
                Ok(Some(lock)) => break lock,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Ok(None) => return Err(format!("{} is held by a live host", lock_path.display())),
                Err(e) => return Err(format!("trial lock {}: {e}", lock_path.display())),
            }
        };
        if !stop_then_remove(&dir, true) {
            return Err(format!("{} still has a running daemon", dir.display()));
        }
        std::fs::create_dir(&dir).map_err(|e| format!("trial dir {}: {e}", dir.display()))?;
        Ok(TrialDir {
            dir,
            lock_path,
            lock: Some(lock),
        })
    }

    /// Stops and removes every trial folder whose lock is free: its host is gone (or let it go).
    /// Folders whose lock is held are left alone.
    pub fn sweep(&self) {
        let mut keys: Vec<String> = std::fs::read_dir(&self.base)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                Some(
                    name.strip_suffix(".lock")
                        .map_or(name.clone(), str::to_string),
                )
            })
            .collect();
        keys.sort();
        keys.dedup();
        for key in keys {
            let lock_path = self.base.join(format!("{key}.lock"));
            if let Ok(Some(lock)) = lock_free(&lock_path) {
                release(&self.base.join(&key), &lock_path, lock);
            }
        }
    }
}

/// The lock at `path`, created if missing, when it is free: `Ok(None)` while someone holds it.
/// A lock taken on a file a releaser unlinked meanwhile doesn't count: try again.
fn lock_free(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    loop {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        if ba_supervisor::liveness::locked_at(&file, path) {
            return Ok(Some(file));
        }
    }
}

/// With `lock` held: stops the folder's daemons, removes it, and only then unlinks the lock and
/// lets it go. A folder whose daemon can't be stopped stays, lock file too, for a later sweep.
fn release(dir: &Path, lock_path: &Path, lock: std::fs::File) -> bool {
    let removed = stop_then_remove(dir, true);
    if removed {
        let _ = std::fs::remove_file(lock_path);
    }
    drop(lock);
    removed
}

/// A trial folder this host holds ([`Trials::take`]). Dropping it stops the folder's daemons,
/// removes it and lets its lock go; if the host dies first, the kernel lets the lock go and a
/// sweep does the rest.
pub struct TrialDir {
    dir: PathBuf,
    lock_path: PathBuf,
    lock: Option<std::fs::File>,
}

impl TrialDir {
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// Lets the lock go and leaves the folder as it is, as a host that dies does.
    #[cfg(test)]
    fn abandon(mut self) {
        self.lock = None;
    }
}

impl Drop for TrialDir {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            release(&self.dir, &self.lock_path, lock);
        }
    }
}

/// Stops every daemon whose life lock is in the trial folder `dir` (SIGKILL to the lock holder,
/// then waits for the kernel to release the lock), and only then removes the folder, so no daemon
/// outlives its trial or runs on without its runtime folder. Leaves a folder whose lock is still
/// held in place and returns false. Only the holder of the folder's trial lock calls it.
/// SIGKILLs the holder of life lock `lock` and waits until it has exited or let the lock go,
/// however long its exit takes (a loaded machine can take seconds to tear a Blender process
/// down; SIGKILL can't be refused, so the wait ends). Returns the pid it killed.
#[cfg(target_os = "linux")]
fn kill_and_wait(lock: &Path) -> Option<u32> {
    let Ok(Signalled::Sent(holder)) = signal(lock, SIGKILL) else {
        return None;
    };
    // SAFETY: pidfd_open on an integer; the fd is closed below.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, holder.pid as libc::pid_t, 0) };
    // Already gone (ESRCH): nothing to wait for. A lock still held then belongs to another
    // process, which the caller reports.
    while pidfd >= 0 && probe(lock).is_alive() {
        let mut poll = libc::pollfd {
            fd: pidfd as i32,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd we own. Readable once the process has exited.
        if unsafe { libc::poll(&mut poll, 1, 100) } > 0 {
            break;
        }
    }
    if pidfd >= 0 {
        // SAFETY: ours, closed once.
        unsafe { libc::close(pidfd as i32) };
    }
    Some(holder.pid)
}

/// [`kill_and_wait`] on Windows: terminate the lock's holder (the supervisor's signal is a
/// verified `TerminateProcess` there) and wait for the kernel to release the lock, however long a
/// Blender process takes to go.
#[cfg(not(target_os = "linux"))]
fn kill_and_wait(lock: &Path) -> Option<u32> {
    let Ok(Signalled::Sent(holder)) = signal(lock, SIGKILL) else {
        return None;
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while probe(lock).is_alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    Some(holder.pid)
}

/// Remove a trial folder, giving a just-terminated daemon on Windows a moment to close its
/// socket, lock and files (Windows refuses to delete files still open without FILE_SHARE_DELETE).
fn remove_trial_dir(dir: &Path) {
    #[cfg(windows)]
    {
        for _ in 0..50 {
            match std::fs::remove_dir_all(dir) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
    #[cfg(not(windows))]
    let _ = std::fs::remove_dir_all(dir);
}

fn stop_then_remove(dir: &Path, stop_first: bool) -> bool {
    if !stop_first {
        remove_trial_dir(dir);
    }
    let sessions = dir.join("rt").join("sessions");
    for entry in std::fs::read_dir(&sessions).into_iter().flatten().flatten() {
        let lock = entry.path();
        if lock.extension().and_then(|e| e.to_str()) != Some("lock") {
            continue;
        }
        kill_and_wait(&lock);
        if probe(&lock).is_alive() {
            eprintln!(
                "ba-tear: {} is still held; leaving {}",
                lock.display(),
                dir.display()
            );
            return false;
        }
    }
    remove_trial_dir(dir);
    true
}

pub struct Daemon {
    session: String,
    launch: Launch,
    /// The trial folder, held for as long as the daemon is ours; dropped after Drop's own cleanup.
    trial: TrialDir,
    runtime_root: PathBuf,
    /// The session's life lock: held by its daemon for as long as it runs.
    lock: PathBuf,
    socket: PathBuf,
    token: Option<String>,
    log: PathBuf,
    pid: u32,
    pids: Vec<u32>,
    child: Option<Child>,
    manager: Option<SessionManager>,
    finished: bool,
}

fn fail(msg: impl Into<String>) -> Failure {
    Failure::assert("daemon-start", msg)
}

fn tail(path: &Path) -> String {
    let s = std::fs::read_to_string(path).unwrap_or_default();
    let n = s.len().saturating_sub(2000);
    s[s.char_indices()
        .map(|(i, _)| i)
        .find(|&i| i >= n)
        .unwrap_or(0)..]
        .to_string()
}

impl Daemon {
    /// Starts a daemon for this trial and waits until it answers session.ping.
    pub fn start(ctx: &HostCtx, opts: DaemonOpts) -> Result<Daemon, Failure> {
        let session = format!("{SESSION_PREFIX}{}", opts.name);
        validate_session_id(&session).map_err(|e| fail(e.to_string()))?;
        if opts.gpu && !gpu_allowed() {
            return Err(fail(
                "a GPU daemon was asked for without BA_TEAR_GPU=1 (tear/run.sh --gpu)",
            ));
        }
        let bin = bin_tool("ba-daemon")?;
        let trial = trial_dir(ctx, &opts.name)?;
        let dir = trial.path().to_path_buf();
        let runtime_root = resolve_runtime_root(Some(&dir.join("rt")));
        let socket = socket_path_for(&runtime_root, &session);
        let config = dir.join("config.json");
        let xdg = dir.join("xdg");
        for sub in ["config", "data", "state", "run", "cache"] {
            std::fs::create_dir_all(xdg.join(sub)).map_err(|e| fail(e.to_string()))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(xdg.join("run"), std::fs::Permissions::from_mode(0o700));
        }
        let cache = if opts.gpu {
            ShaderCache::resolve(&BaConfig::default(), &ba_protocol::platform::runtime_dir()).root
        } else {
            xdg.join("cache")
        };
        let mut env: Vec<(&str, PathBuf)> = vec![
            ("BAKU_CONFIG", config.clone()),
            ("XDG_CONFIG_HOME", xdg.join("config")),
            ("XDG_DATA_HOME", xdg.join("data")),
            ("XDG_STATE_HOME", xdg.join("state")),
            ("XDG_RUNTIME_DIR", xdg.join("run")),
        ];
        // Windows resolves its config and state folders from these, not the XDG ones.
        #[cfg(windows)]
        {
            env.push(("BAKU_STATE_DIR", xdg.join("state")));
            env.push(("APPDATA", xdg.join("config")));
            env.push(("LOCALAPPDATA", xdg.join("state")));
        }
        if opts.gpu {
            // The run's own slots: a render queues only behind the run's other renders.
            env.push(("BAKU_GPU_SLOT_PREFIX", run_gpu_slot_prefix()?));
            env.push(("BAKU_GPU_SLOTS", RUN_GPU_SLOTS.to_string().into()));
        }
        let mut d = Daemon {
            session: session.clone(),
            launch: opts.launch,
            trial,
            runtime_root: runtime_root.clone(),
            lock: life_lock_path(&runtime_root, &session),
            socket: socket.clone(),
            token: None,
            log: dir.join("logs").join(format!("{session}.log")),
            pid: 0,
            pids: Vec::new(),
            child: None,
            manager: None,
            finished: false,
        };
        match opts.launch {
            Launch::Direct => {
                std::fs::create_dir_all(dir.join("logs")).map_err(|e| fail(e.to_string()))?;
                let log = std::fs::File::create(&d.log).map_err(|e| fail(e.to_string()))?;
                let log2 = log.try_clone().map_err(|e| fail(e.to_string()))?;
                let mut cmd = Command::new(&bin);
                cmd.arg("--socket")
                    .arg(&socket)
                    .arg("--session")
                    .arg(&session)
                    .arg("--config")
                    .arg(&config);
                match opts.idle_shutdown_secs {
                    None => cmd.arg("--no-idle"),
                    Some(s) => cmd.arg("--idle-shutdown").arg(s.to_string()),
                };
                cmd.arg(if opts.gpu { "--gpu" } else { "--no-gpu" });
                if let Some(t) = &opts.token {
                    cmd.arg("--token").arg(t);
                }
                for (k, v) in &env {
                    cmd.env(k, v);
                }
                cmd.env("BAKU_GPU", if opts.gpu { "1" } else { "0" })
                    .env("BAKU_RUNTIME_DIR", &runtime_root)
                    .env("BAKU_CACHE_DIR", &cache);
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::from(log))
                    .stderr(Stdio::from(log2));
                let child = cmd
                    .spawn()
                    .map_err(|e| fail(format!("spawn {}: {e}", bin.display())))?;
                d.child = Some(child);
                d.token = opts.token.clone();
                d.wait_ready()?;
                d.refresh();
            }
            Launch::Supervisor => {
                let mut cfg = BaConfig {
                    gpu: if opts.gpu { GpuMode::On } else { GpuMode::Off },
                    idle_shutdown_secs: opts.idle_shutdown_secs.unwrap_or(0),
                    ..BaConfig::default()
                };
                if !opts.gpu {
                    cfg.cache_dir = Some(cache.clone());
                }
                let mut m = SessionManager::try_new(Some(dir.join("rt")), cfg)
                    .map_err(|e| fail(e.to_string()))?;
                let mut launcher = DaemonLauncher::new(&bin);
                for (k, v) in &env {
                    launcher = launcher.env(*k, v);
                }
                m.set_daemon_launcher(launcher);
                m.set_init_gpu(opts.gpu);
                d.log = m.log_path(&session).map_err(|e| fail(e.to_string()))?;
                let st = m.start(&session);
                d.manager = Some(m);
                st.map_err(|e| fail(format!("supervisor start: {e}")))?;
                d.refresh();
                if d.pid == 0 {
                    return Err(fail("the supervisor reported no daemon PID"));
                }
            }
        }
        Ok(d)
    }

    /// Waits for the directly spawned daemon as the supervisor does ([`ba_supervisor::boot::wait_ready`]):
    /// while it runs and makes progress, failing when it exits or stalls for [`SILENCE_LIMIT`].
    fn wait_ready(&mut self) -> Result<(), Failure> {
        let (socket, token) = (self.socket.clone(), self.token.clone());
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| fail("no daemon was spawned"))?;
        // The log was created empty for this daemon.
        ba_supervisor::boot::wait_ready(child, &self.log, 0, SILENCE_LIMIT, || {
            endpoint_present(&socket)
                && Client::connect(&socket, token.clone())
                    .and_then(|mut c| c.call("session.ping", json!({})))
                    .is_ok_and(|r| r.is_ok())
        })
        .map_err(|e| fail(format!("ba-daemon boot: {e}")))
    }

    /// Re-reads who holds the session's life lock and the supervisor's record (after a restart
    /// the PID, and with it the token, change).
    pub fn refresh(&mut self) {
        if let Some(pid) = probe(&self.lock).pid() {
            if !self.pids.contains(&pid) {
                self.pids.push(pid);
            }
            self.pid = pid;
        }
        let Some(m) = &self.manager else { return };
        if let Some(rec) = m.read_record(&self.session) {
            self.socket = rec.socket_path;
            self.token = Some(rec.token);
        }
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn launch(&self) -> Launch {
        self.launch
    }

    /// The current daemon PID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Every PID this daemon has had (supervisor restarts add one).
    pub fn pids(&self) -> &[u32] {
        &self.pids
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// The trial's folder for this daemon (scratch files such as .blend saves go here).
    pub fn dir(&self) -> &Path {
        self.trial.path()
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    /// The session's life lock file.
    pub fn life_lock(&self) -> &Path {
        &self.lock
    }

    /// The PID holding the session's life lock: the running daemon, None when none runs.
    pub fn holder(&self) -> Option<u32> {
        probe(&self.lock).pid()
    }

    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// The runtime folder's scratch dir: the daemons' snapshot dirs and mesh buffers.
    pub fn scratch(&self) -> PathBuf {
        ba_protocol::platform::scratch_dir_in(&self.runtime_root)
    }

    /// The daemon's snapshot dir: `<scratch>/<session>-<pid>`.
    pub fn scratch_dir(&self) -> PathBuf {
        self.scratch()
            .join(format!("{}-{}", self.session, self.pid))
    }

    /// The supervisor, for supervised daemons.
    pub fn manager(&self) -> Option<&SessionManager> {
        self.manager.as_ref()
    }

    /// A daemon of the session runs: its life lock is held.
    pub fn alive(&self) -> bool {
        probe(&self.lock).is_alive()
    }

    /// A new connection (with the token when there is one).
    pub fn client(&self) -> Result<Client, Failure> {
        Client::connect(&self.socket, self.token.clone())
    }

    /// M-ALL-1: a fresh connection gets a pong from this session.
    pub fn ping(&mut self) -> Result<(), Failure> {
        self.refresh();
        let mut c = self.client()?;
        let r = c.call("session.ping", json!({}))?;
        let v = r.expect_ok("M-ALL-1")?;
        if v.get("pong").and_then(serde_json::Value::as_bool) != Some(true)
            || v.get("session_id").and_then(serde_json::Value::as_str)
                != Some(self.session.as_str())
        {
            return Err(Failure::assert(
                "M-ALL-1@pong",
                format!("session.ping answered {v}"),
            ));
        }
        Ok(())
    }

    /// Sends `sig` to the process holding the session's life lock. For crash tests. Windows has
    /// no signals: `ba_supervisor::signal` terminates the holder instead.
    pub fn signal(&self, sig: i32) -> bool {
        matches!(signal(&self.lock, sig), Ok(Signalled::Sent(_)))
    }

    /// Stops the daemon the documented way (unless it's already gone) and checks M-ALL-3.
    pub fn finish(&mut self) -> Result<(), Failure> {
        self.finished = true;
        self.refresh();
        let stopped = if let Some(m) = &self.manager {
            m.stop(&self.session)
                .map(|_| ())
                .map_err(|e| Failure::assert("M-ALL-3@stop", format!("SessionManager::stop: {e}")))
        } else if self.alive() {
            self.client().and_then(|mut c| {
                c.call("session.shutdown", json!({}))?
                    .expect_ok("M-ALL-3@stop")
                    .map(|_| ())
            })
        } else {
            Ok(())
        };
        // Reaped whether or not the stop went through (a daemon dying as it is asked to stop).
        wait_gone(&self.lock, Instant::now() + Duration::from_secs(20));
        self.reap(Duration::from_secs(10));
        stopped?;
        self.check_leaks()
    }

    /// Waits for a direct daemon (this process's child) to exit, up to `grace`, then SIGKILLs and
    /// waits: a child nobody waits for stays a zombie until tear exits. Its life lock is released
    /// a moment before the process ends, so a lock that is free says nothing about the reaping.
    fn reap(&mut self, grace: Duration) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = Instant::now() + grace;
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }

    /// M-ALL-3 now: what of this daemon survives (empty when nothing).
    pub fn leaks(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let ba_supervisor::Liveness::Alive(holder) = probe(&self.lock) {
            out.push((
                "process",
                format!(
                    "{} is still held ({holder:?}): a daemon of the session runs",
                    self.lock.display()
                ),
            ));
        } else if self.lock.exists() {
            out.push((
                "lock-file",
                format!("{} survives a clean exit", self.lock.display()),
            ));
        }
        if endpoint_present(&self.socket) {
            out.push(("socket", format!("{} still exists", self.socket.display())));
        }
        if let Some(m) = &self.manager {
            if let Ok(p) = m.record_path(&self.session)
                && p.exists()
            {
                out.push(("record", format!("{} still exists", p.display())));
            }
            if let Ok(p) = m.lock_path(&self.session)
                && lock_held(&p)
            {
                out.push(("lock", format!("{} is still locked", p.display())));
            }
        }
        let base = self.scratch();
        for &pid in &self.pids {
            let dir = base.join(format!("{}-{pid}", self.session));
            if dir.exists() {
                out.push(("shm", format!("{} still exists", dir.display())));
            }
            let suffix = format!("-{pid}.bin");
            for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("mesh-") && name.ends_with(&suffix) {
                    out.push(("shm", format!("{} still exists", e.path().display())));
                }
            }
        }
        out
    }

    /// [`Daemon::leaks`] as a failure `M-ALL-3@<what>`.
    pub fn check_leaks(&self) -> Result<(), Failure> {
        let leaks = self.leaks();
        match leaks.first() {
            None => Ok(()),
            Some((what, _)) => Err(Failure::assert(
                format!("M-ALL-3@{what}"),
                leaks
                    .iter()
                    .map(|(w, m)| format!("{w}: {m}"))
                    .collect::<Vec<_>>()
                    .join("; "),
            )),
        }
    }
}

fn lock_held(path: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    else {
        return false;
    };
    file.try_lock().is_err()
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.refresh();
        let mut cleaned = Vec::new();
        if let Some(pid) = kill_and_wait(&self.lock) {
            cleaned.push(format!("killed pid {pid}"));
        }
        self.reap(Duration::ZERO);
        if endpoint_present(&self.socket) {
            let _ = ba_protocol::transport::remove_endpoint(&self.socket);
            cleaned.push("socket".into());
        }
        let base = self.scratch();
        if !self.alive() {
            for &pid in &self.pids {
                let dir = base.join(format!("{}-{pid}", self.session));
                if dir.exists() {
                    let _ = std::fs::remove_dir_all(&dir);
                    cleaned.push(dir.display().to_string());
                }
            }
        }
        if !self.finished && !cleaned.is_empty() {
            eprintln!(
                "ba-tear: cleaned up after {} at trial end: {}",
                self.session,
                cleaned.join(", ")
            );
        }
        // The trial folder goes when `trial` drops, right after this.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(seed: u64) -> HostCtx {
        let dir = std::env::temp_dir().join(format!("ba-tear-harness-test-{}", std::process::id()));
        HostCtx {
            seed,
            data_dir: dir.display().to_string(),
            ..Default::default()
        }
    }

    /// A context of its own: a run of its own, apart from the other tests running at the same time.
    impl Daemon {
        /// What a host tear kills leaves: no Drop runs, and the kernel lets its trial lock go.
        fn host_died(mut self) {
            let trial = std::mem::replace(
                &mut self.trial,
                TrialDir {
                    dir: PathBuf::new(),
                    lock_path: PathBuf::new(),
                    lock: None,
                },
            );
            trial.abandon();
            std::mem::forget(self);
        }
    }

    fn ctx_in(tag: &str, seed: u64) -> HostCtx {
        let dir =
            std::env::temp_dir().join(format!("ba-tear-harness-{tag}-{}", std::process::id()));
        HostCtx {
            seed,
            data_dir: dir.display().to_string(),
            ..Default::default()
        }
    }

    /// The kernel wait's verdict on one ping: wait while compiling, done when ready or when there
    /// is nothing to compile, and a failure for a failed compile or a reply without `gpu`.
    #[test]
    fn a_ping_gives_the_kernel_waits_verdict() {
        let ping = |gpu: serde_json::Value| json!({"pong": true, "gpu": gpu});
        let metal = |state: &str| ping(json!({"cycles_device": "METAL", "cycles_kernels": state}));
        assert_eq!(kernels_state(&metal("compiling")).unwrap(), None);
        assert_eq!(kernels_state(&metal("ready")).unwrap(), Some("ready"));
        assert_eq!(
            kernels_state(&ping(json!({"cycles_device": "OPTIX"}))).unwrap(),
            Some("none to compile")
        );
        assert!(kernels_state(&metal("failed")).is_err());
        assert!(kernels_state(&json!({"pong": true})).is_err());
        assert!(kernels_state(&ping(json!(null))).is_err());
    }

    /// A daemon that died while the kernels compiled fails the wait at once: no ping reaches it,
    /// and none starts another.
    #[test]
    fn a_dead_daemon_fails_the_kernel_wait() {
        if !have_bins() {
            return;
        }
        let ctx = ctx_in("kernels-dead", 7);
        let mut d = Daemon::start(&ctx, DaemonOpts::direct("harness-kernels-dead")).unwrap();
        assert!(d.signal(SIGKILL));
        wait_gone(d.life_lock(), Instant::now() + Duration::from_secs(10));
        let started = Instant::now();
        let error = wait_kernels(&mut d).unwrap_err();
        assert!(error.message.contains("died"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!d.alive(), "the wait started a daemon");
    }
    fn have_bins() -> bool {
        if std::env::var_os("BA_TEAR_BIN_DIR").is_none() {
            let release = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release");
            if !release
                .join(format!("ba-daemon{}", std::env::consts::EXE_SUFFIX))
                .exists()
            {
                eprintln!(
                    "skipping: no ba-daemon (build it with cargo build --release -p ba-daemon)"
                );
                return false;
            }
            // SAFETY: set before any daemon starts; the value is the same for every test.
            unsafe { std::env::set_var("BA_TEAR_BIN_DIR", release) };
        }
        true
    }

    #[test]
    fn direct_and_supervised_finish_clean() {
        if !have_bins() {
            return;
        }
        for opts in [
            DaemonOpts::direct("harness-direct"),
            DaemonOpts::supervised("harness-sup"),
        ] {
            let mut d = Daemon::start(&ctx(1), opts).unwrap();
            d.ping().unwrap();
            assert!(d.scratch_dir().exists());
            d.finish().unwrap();
        }
    }

    #[test]
    fn a_killed_daemon_leaks_and_finish_says_so() {
        if !have_bins() {
            return;
        }
        let mut d = Daemon::start(&ctx(2), DaemonOpts::direct("harness-kill")).unwrap();
        assert!(d.signal(SIGKILL));
        assert!(wait_gone(
            d.life_lock(),
            Instant::now() + Duration::from_secs(5)
        ));
        let e = d.finish().unwrap_err();
        assert!(e.name.as_deref().unwrap().starts_with("M-ALL-3@"), "{e:?}");
        let c = Client::connect(Path::new("/nonexistent.sock"), None)
            .err()
            .unwrap();
        assert_eq!(c.name.as_deref(), Some("M-ALL-1@connect"));
    }

    /// Whether `pid` is a zombie child of this process: exited and never waited for. Linux only:
    /// the state lives in /proc, and Windows keeps no zombie children.
    fn zombie_child(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            // pid (comm) state ppid ...: comm may hold spaces, so read after its closing paren.
            let rest = &stat[stat.rfind(')').map_or(0, |i| i + 2)..];
            let mut fields = rest.split_whitespace();
            let state = fields.next();
            let ppid = fields.next().and_then(|p| p.parse::<u32>().ok());
            state == Some("Z") && ppid == Some(std::process::id())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            false
        }
    }

    /// Every way a trial's direct daemon ends (finished cleanly, SIGKILLed then finished, dropped
    /// without finishing, as a failing trial does) leaves no zombie: tear reaps each child as it
    /// is done with it, not when it exits. Zombies are a Unix concept.
    #[cfg(unix)]
    #[test]
    fn ended_daemons_leave_no_zombie_children() {
        if !have_bins() {
            return;
        }
        let mut pids = Vec::new();
        for trial in 0..3 {
            let name = format!("harness-reap-{trial}");
            let mut clean = Daemon::start(&ctx_in("reap", 8), DaemonOpts::direct(&name)).unwrap();
            pids.push(clean.pid());
            clean.finish().unwrap();
            let mut killed =
                Daemon::start(&ctx_in("reap", 8), DaemonOpts::direct(&format!("{name}-k")))
                    .unwrap();
            pids.push(killed.pid());
            assert!(killed.signal(SIGKILL));
            let _ = killed.finish();
            let dropped =
                Daemon::start(&ctx_in("reap", 8), DaemonOpts::direct(&format!("{name}-d")))
                    .unwrap();
            pids.push(dropped.pid());
            drop(dropped);
            let zombies: Vec<u32> = pids.iter().copied().filter(|&p| zombie_child(p)).collect();
            assert!(
                zombies.is_empty(),
                "trial {trial}: zombie daemons {zombies:?} of {pids:?}"
            );
        }
    }

    /// A daemon is stopped before its trial folder goes: SIGKILLed while its runtime folder is
    /// still there, then the folder is gone. The planted order (the folder first) leaves it to
    /// find its lock file gone and exit on its own (code 3), which this tells apart.
    #[cfg(unix)]
    #[test]
    fn a_trial_dir_goes_only_after_its_daemons_are_stopped() {
        use std::os::unix::process::ExitStatusExt;
        if !have_bins() {
            return;
        }
        for stop_first in [true, false] {
            let mut d =
                Daemon::start(&ctx_in("order", 4), DaemonOpts::direct("harness-order")).unwrap();
            let mut child = d.child.take().expect("a direct daemon's child");
            let dir = d.dir().to_path_buf();
            d.host_died();
            stop_then_remove(&dir, stop_first);
            let status = child.wait().unwrap();
            assert_eq!(
                status.signal() == Some(libc::SIGKILL),
                stop_first,
                "stop first: {stop_first}, the daemon ended with {status:?}"
            );
            if stop_first {
                let left: Vec<_> = std::fs::read_dir(&dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.path())
                    .collect();
                assert!(!dir.exists(), "{} is still there: {left:?}", dir.display());
            } else {
                // The planted order removes the folder while the daemon still writes in it: what
                // is left depends on timing, so only its stop (above) is the property.
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    /// A supervised daemon outlives a host tear killed (it runs in a session of its own): a
    /// sweep stops it and removes its folder, and leaves a live host's folder and daemon alone.
    #[test]
    fn a_sweep_stops_a_dead_hosts_daemons_and_spares_live_ones() {
        if !have_bins() {
            return;
        }
        let ctx = ctx_in("orphan", 5);
        let d = Daemon::start(&ctx, DaemonOpts::supervised("harness-orphan")).unwrap();
        let other = Daemon::start(&ctx, DaemonOpts::supervised("harness-other")).unwrap();
        let (dir, lock) = (d.dir().to_path_buf(), d.life_lock().to_path_buf());
        d.host_died();
        assert!(probe(&lock).is_alive());
        Trials::new(trials_base()).sweep();
        assert!(!probe(&lock).is_alive(), "the orphan still runs");
        assert!(!dir.exists());
        assert!(other.alive(), "a live host's daemon was stopped");
        assert!(other.dir().exists(), "a live host's folder was removed");
        drop(other);
    }

    /// Trial folders are short whatever the data dir: a long session's socket fits.
    #[test]
    fn a_long_data_dir_still_gives_sockets_that_fit() {
        let long = std::env::temp_dir().join("x".repeat(60));
        let ctx = HostCtx {
            seed: u64::MAX,
            data_dir: long.display().to_string(),
            ..Default::default()
        };
        let trial = trial_dir(&ctx, &"n".repeat(40)).unwrap();
        let socket = socket_path_for(
            &trial.path().join("rt"),
            &format!("{SESSION_PREFIX}{}", "n".repeat(40)),
        );
        assert!(
            socket.as_os_str().len() <= ba_supervisor::MAX_SOCKET_PATH_BYTES,
            "{} is too long",
            socket.display()
        );
        let dir = trial.path().to_path_buf();
        drop(trial);
        assert!(!dir.exists());
    }

    /// The real watchdog process: when its host is gone (its pipe's write end closed, as at a
    /// SIGKILL), it stops the dead host's daemons and removes their trial folders.
    #[test]
    fn the_watchdog_stops_a_dead_hosts_daemons() {
        if !have_bins() {
            return;
        }
        let Some(tear) = bin_tool("ba-tear").ok().filter(|bin| bin.exists()) else {
            eprintln!("skipping: no ba-tear binary (tear/run.sh builds it)");
            return;
        };
        let ctx = ctx_in("watchdog", 6);
        let d = Daemon::start(&ctx, DaemonOpts::supervised("harness-watchdog")).unwrap();
        let (dir, lock) = (d.dir().to_path_buf(), d.life_lock().to_path_buf());
        d.host_died();
        let (reader, writer) = std::io::pipe().unwrap();
        let mut watchdog = Command::new(tear)
            .arg("--trial-watchdog")
            .stdin(reader)
            .spawn()
            .unwrap();
        assert!(probe(&lock).is_alive());
        drop(writer);
        assert!(watchdog.wait().unwrap().success());
        assert!(
            !probe(&lock).is_alive(),
            "the dead host's daemon still runs"
        );
        assert!(!dir.exists());
    }

    /// Many hosts at once on one trial base, as parallel tear runs and a killed host's restart
    /// are: each takes folders, some under the same key one after another (a host killed mid-trial
    /// and the next one replaying its seed), uses them and lets them go or dies holding them,
    /// while others sweep all the time. Every take succeeds and a held folder stays whole until
    /// its holder lets it go.
    #[test]
    fn parallel_hosts_take_use_and_sweep_trial_folders() {
        let base = std::env::temp_dir().join(format!("ba-tear-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let errors = Mutex::new(Vec::<String>::new());
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let trials = Trials::new(base.clone());
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        trials.sweep();
                    }
                });
            }
            let hosts: Vec<_> = (0..8)
                .map(|host| {
                    let (base, errors) = (&base, &errors);
                    scope.spawn(move || {
                        let trials = Trials::new(base.clone());
                        for round in 0..300 {
                            // Hosts in pairs share keys: one dies holding a folder, the other
                            // takes the same key next.
                            let key = format!("k{}-{}", host / 2, round % 7);
                            let trial = match trials.take(&key) {
                                Ok(trial) => trial,
                                Err(e) => {
                                    errors.lock().unwrap().push(format!("take {key}: {e}"));
                                    continue;
                                }
                            };
                            let used = (|| -> std::io::Result<()> {
                                std::fs::create_dir_all(trial.path().join("rt/sessions"))?;
                                for file in 0..5 {
                                    std::fs::write(trial.path().join(format!("f{file}")), "x")?;
                                }
                                for file in 0..5 {
                                    std::fs::read(trial.path().join(format!("f{file}")))?;
                                }
                                Ok(())
                            })();
                            if let Err(e) = used {
                                let shown = trial.path().display().to_string();
                                errors.lock().unwrap().push(format!("using {shown}: {e}"));
                            }
                            if round % 3 == host % 3 {
                                trial.abandon();
                            }
                        }
                    })
                })
                .collect();
            for host in hosts {
                host.join().unwrap();
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        Trials::new(base.clone()).sweep();
        let left = std::fs::read_dir(&base).map_or(0, |entries| entries.count());
        let _ = std::fs::remove_dir_all(&base);
        let errors = errors.into_inner().unwrap();
        assert!(
            errors.is_empty(),
            "{} failures, first: {:?}",
            errors.len(),
            &errors[..errors.len().min(3)]
        );
        assert_eq!(left, 0, "a sweep with no live host left entries behind");
    }
}
