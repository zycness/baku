//! A daemon's boot, as whoever spawned it watches it ([`wait_ready`]: the supervisor, tear's harness).
//!
//! ba-daemon reports each stage of its boot with [`enter`]: one line on stderr, which its spawner
//! sends to the session's log. The spawner reads the lines its daemon wrote (the log from where
//! it stood at the spawn) and waits while the daemon runs and makes progress: it enters a stage, or
//! it uses CPU time. A boot slowed by a loaded machine is waited for however long it takes; one
//! that exits fails at once, and one that does neither for its stage's stall budget is stopped, as
//! a running daemon that sends nothing for that long is taken for stopped. A healthy boot is CPU
//! work: the boots measured for #18 (up to 8 at once, GPU and GPU-free, load up to 210 on 32 CPUs)
//! never went 1.5 s without using CPU, so this stops only a boot that is blocked (a hung GPU driver,
//! a wedged disk), never a slow one. The one boot that legitimately blocks without using CPU is
//! [`Stage::Residency`], which waits up to [`PARK_WAIT`] for a permit to free: its budget is that
//! wait plus the stall interval ([`Stage::stall_budget`]). Either error names the stage and quotes
//! that daemon's own log.
//!
//! [`SILENCE_LIMIT`]: ba_protocol::SILENCE_LIMIT
//! [`PARK_WAIT`]: crate::residency::PARK_WAIT

use crate::error::SupervisorError;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

/// What a boot line starts with: `[ba-daemon] boot: <stage>`.
const LINE_PREFIX: &str = "[ba-daemon] boot: ";

/// The stages of a daemon's boot, in order. Ready (it answers session.ping) follows the last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// Process start and loading its libraries (libbaku.so), before it reports anything.
    Exec,
    /// Its own setup: config, GPU decision, scratch folder.
    Setup,
    /// Taking the session's life lock (waiting while a predecessor still holds it).
    Lock,
    /// Waiting for a GPU residency permit, while every slot is held by a worker that must park
    /// or exit first (bounded by [`PARK_WAIT`](crate::residency::PARK_WAIT)).
    Residency,
    /// Blender's initialisation, with its GPU backend when the daemon has one.
    Blender,
    /// Config and Cycles' compute device.
    Devices,
    /// Binding its socket.
    Socket,
}

impl Stage {
    pub const ALL: [Stage; 7] = [
        Self::Exec,
        Self::Setup,
        Self::Lock,
        Self::Residency,
        Self::Blender,
        Self::Devices,
        Self::Socket,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exec => "exec",
            Self::Setup => "setup",
            Self::Lock => "lock",
            Self::Residency => "residency",
            Self::Blender => "blender",
            Self::Devices => "devices",
            Self::Socket => "socket",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::Exec => "process start and library load",
            Self::Setup => "daemon setup",
            Self::Lock => "taking the session's lock",
            Self::Residency => "waiting for a GPU residency permit",
            Self::Blender => "Blender initialisation",
            Self::Devices => "config and Cycles device",
            Self::Socket => "binding the socket",
        }
    }

    /// How long a boot may make no progress in this stage before it is stopped. The residency
    /// wait is not a stall: a permit is allowed to take
    /// [`PARK_WAIT`](crate::residency::PARK_WAIT) to free, so that stage's budget is the wait plus
    /// the ordinary stall interval.
    pub fn stall_budget(self, stall: Duration) -> Duration {
        match self {
            Self::Residency => crate::residency::PARK_WAIT + stall,
            _ => stall,
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|stage| stage.as_str() == name)
    }
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "'{}' ({})", self.as_str(), self.describe())
    }
}

/// Report that this daemon enters `stage` of its boot.
pub fn enter(stage: Stage) {
    eprintln!("{LINE_PREFIX}{}", stage.as_str());
}

/// How much of a failed boot's log an error quotes.
const LOG_TAIL_BYTES: usize = 4000;

/// Wait for a daemon the caller spawned (stdout and stderr to `log`, which held `log_start` bytes
/// at the spawn) until `ready` says it answers. No deadline: it is waited for while it runs and makes
/// progress (enters a stage or uses CPU time). It fails at once when the daemon exits
/// ([`SupervisorError::DaemonExited`]) and, after its stage's budget
/// ([`Stage::stall_budget`]: `stall`, or `stall` plus [`PARK_WAIT`](crate::residency::PARK_WAIT)
/// while waiting for a permit) without progress, stops it ([`SupervisorError::BootStalled`]); both
/// name the stage and quote only its own log. The ordinary stall interval is [`SILENCE_LIMIT`]
/// (tests pass shorter ones).
pub fn wait_ready(
    child: &mut Child,
    log: &Path,
    log_start: u64,
    stall: Duration,
    ready: impl FnMut() -> bool,
) -> Result<(), SupervisorError> {
    let wait = crate::process::Wait::begin()
        .map_err(|e| SupervisorError::io("wait for daemon startup", e))?;
    wait_cancellable(&wait, child, log, log_start, stall, terminate, ready)
}

/// Stop only our own unreaped child. Give a cooperative launcher a
/// bounded chance to exit, without making EOF wait on a stuck driver.
/// The caller still reaps and retires the waiter's filesystem state.
#[cfg(unix)]
pub(crate) fn terminate(child: &mut Child) -> bool {
    // SAFETY: the child handle is exclusive and its pid cannot be
    // recycled before we reap it.
    if unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) } == 0 {
        let until = Instant::now() + Duration::from_millis(250);
        while Instant::now() < until {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    child.kill().is_ok()
}

/// Windows has no catchable shutdown signal for a windowless daemon.
#[cfg(windows)]
pub(crate) fn terminate(child: &mut Child) -> bool {
    child.kill().is_ok()
}

pub(crate) fn wait_cancellable(
    wait: &crate::process::Wait,
    child: &mut Child,
    log: &Path,
    log_start: u64,
    stall: Duration,
    mut cancel: impl FnMut(&mut Child) -> bool,
    mut ready: impl FnMut() -> bool,
) -> Result<(), SupervisorError> {
    let pid = child.id();
    let mut boot_log = BootLog::new(log, log_start);
    let mut cpu = cpu_time(pid);
    let mut progressed = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            boot_log.advance();
            return Err(SupervisorError::DaemonExited {
                pid,
                stage: boot_log.stage,
                status: status.to_string(),
                log_file: log.to_path_buf(),
                log_tail: boot_log.tail(LOG_TAIL_BYTES),
            });
        }
        if ready() {
            return Ok(());
        }
        if let Err(e) = wait.check()
            && cancel(child)
        {
            let _ = child.wait();
            return Err(SupervisorError::io("cancel daemon startup", e));
        }
        let used = cpu_time(pid);
        if boot_log.advance() || used != cpu {
            cpu = used;
            progressed = Instant::now();
        } else if progressed.elapsed() >= boot_log.stage.stall_budget(stall) {
            terminate(child);
            let _ = child.wait();
            return Err(SupervisorError::BootStalled {
                pid,
                stage: boot_log.stage,
                stalled: boot_log.stage.stall_budget(stall),
                log_file: log.to_path_buf(),
                log_tail: boot_log.tail(LOG_TAIL_BYTES),
            });
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The boot lines one daemon wrote to its log, read from where the log stood when it was spawned.
#[derive(Debug)]
struct BootLog {
    path: PathBuf,
    start: u64,
    read_to: u64,
    partial: Vec<u8>,
    stage: Stage,
}

impl BootLog {
    fn new(path: &Path, start: u64) -> Self {
        Self {
            path: path.to_path_buf(),
            start,
            read_to: start,
            partial: Vec::new(),
            stage: Stage::Exec,
        }
    }

    /// Read what the daemon wrote since the last call; true when it entered a stage.
    fn advance(&mut self) -> bool {
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return false;
        };
        if file.seek(SeekFrom::Start(self.read_to)).is_err() {
            return false;
        }
        let mut bytes = Vec::new();
        let Ok(read) = file.read_to_end(&mut bytes) else {
            return false;
        };
        self.read_to += read as u64;
        self.partial.extend_from_slice(&bytes);
        let mut entered = false;
        while let Some(end) = self.partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            if let Some(stage) = String::from_utf8_lossy(&line)
                .trim_end()
                .strip_prefix(LINE_PREFIX)
                .and_then(Stage::parse)
            {
                self.stage = stage;
                entered = true;
            }
        }
        entered
    }

    /// The end of what this daemon wrote, at most `limit` bytes.
    fn tail(&self, limit: usize) -> String {
        crate::paths::tail_file(&self.path, self.start, limit)
    }
}

/// CPU time a process has used (all its threads), when the platform reports it.
fn cpu_time(pid: u32) -> Option<Duration> {
    #[cfg(target_os = "linux")]
    {
        // /proc/<pid>/stat: utime and stime are fields 14 and 15, after the parenthesised name.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        let ticks = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
        let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        (per_second > 0).then(|| Duration::from_secs_f64(ticks as f64 / per_second as f64))
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        (read == size).then(|| Duration::from_nanos(info.pti_total_user + info.pti_total_system))
    }
    #[cfg(windows)]
    {
        crate::liveness::cpu_time(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[cfg(unix)]
    #[test]
    fn cancellation_terminates_before_forcing_a_kill() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert!(terminate(&mut child));
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn boot_lines_are_read_from_the_spawn_offset_and_across_partial_writes() {
        let dir = std::env::temp_dir().join(format!("ba-bootlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.log");
        std::fs::write(&path, format!("{LINE_PREFIX}socket\nprevious daemon\n")).unwrap();
        let start = std::fs::metadata(&path).unwrap().len();
        let mut log = BootLog::new(&path, start);
        assert!(!log.advance());
        assert_eq!(log.stage, Stage::Exec);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        write!(file, "{LINE_PREFIX}setup\n{LINE_PREFIX}blen").unwrap();
        assert!(log.advance());
        assert_eq!(log.stage, Stage::Setup);
        write!(file, "der\nBlender says hi\n").unwrap();
        assert!(log.advance());
        assert_eq!(log.stage, Stage::Blender);
        assert!(!log.advance());
        let tail = log.tail(4000);
        assert!(tail.contains("Blender says hi"));
        assert!(!tail.contains("previous daemon"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn log_at(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ba-boot-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("daemon.log");
        (dir, log)
    }

    /// A child that writes `script`'s output to `log`, as a daemon writes its stages.
    fn spawning_into(log: &Path, script: &str) -> Child {
        let out = std::fs::File::create(log).unwrap();
        std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdout(out)
            .spawn()
            .unwrap()
    }

    #[test]
    fn the_residency_stage_is_parsed_and_budgets_the_park_wait_on_top_of_the_stall_interval() {
        let stall = Duration::from_secs(30);
        assert_eq!(Stage::parse("residency"), Some(Stage::Residency));
        assert_eq!(Stage::Residency.as_str(), "residency");
        let order = Stage::ALL;
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(&order[2..=3], &[Stage::Lock, Stage::Residency]);
        assert_eq!(
            Stage::Residency.stall_budget(stall),
            crate::residency::PARK_WAIT + stall
        );
        for stage in order.into_iter().filter(|stage| *stage != Stage::Residency) {
            assert_eq!(stage.stall_budget(stall), stall, "{stage}");
        }
    }

    #[test]
    fn a_boot_waiting_for_a_permit_is_waited_for_past_the_stall_interval() {
        let (dir, path) = log_at("residency");
        let mut child = spawning_into(
            &path,
            &format!(
                "printf '{LINE_PREFIX}residency\\n'; sleep 1; printf '{LINE_PREFIX}socket\\n'; sleep 5"
            ),
        );
        let ready = || std::fs::read_to_string(&path).is_ok_and(|log| log.contains("boot: socket"));
        // A permit wait uses no CPU: only the residency stage's budget keeps this boot alive.
        wait_ready(&mut child, &path, 0, Duration::from_millis(250), ready)
            .expect("a boot waiting for a permit is not stalled");
        let _ = child.kill();
        let _ = child.wait();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_boot_that_silences_outside_the_residency_stage_is_stopped_at_the_stall_interval() {
        let (dir, path) = log_at("setup");
        let mut child = spawning_into(&path, &format!("printf '{LINE_PREFIX}setup\\n'; sleep 5"));
        let error = wait_ready(&mut child, &path, 0, Duration::from_millis(250), || false)
            .expect_err("setup makes no progress");
        let SupervisorError::BootStalled { stage, stalled, .. } = error else {
            panic!("expected BootStalled, got {error:?}");
        };
        assert_eq!(stage, Stage::Setup);
        assert_eq!(stalled, Duration::from_millis(250));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cpu_time_grows_while_this_process_works() {
        let Some(before) = cpu_time(std::process::id()) else {
            return;
        };
        let mut spin = 0u64;
        while cpu_time(std::process::id()).unwrap() == before {
            spin = spin.wrapping_add(1);
        }
        assert!(cpu_time(std::process::id()).unwrap() > before);
    }
}
