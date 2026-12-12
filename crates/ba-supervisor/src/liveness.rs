//! Session liveness from kernel-held ownership, the one way ba decides whether a daemon runs.
//!
//! A daemon holds an exclusive lock on its session's lock file (`<runtime>/sessions/<id>.lock`)
//! for its whole life. **Alive** means a lock is held on the file currently at that path; **gone**
//! means none is. The kernel releases the lock when the holder exits, however it exits (a crash or
//! a kill included). No PID is guessed at: the PID the holder writes into the file is read only
//! while the lock is held, and is signalled only through [`signal`].
//!
//! - Unix: `flock(2)` on the whole file. flock rather than fcntl: fcntl locks belong to the
//!   process (closing any descriptor of the file drops them, and a process cannot probe its own
//!   lock), flock locks to the open file description, with the same semantics on Linux and macOS.
//! - Windows: an exclusive `LockFileEx` byte-range lock on one byte 1 GiB into the file, which the
//!   system releases when the holder's handle closes (a crash or `TerminateProcess` included).
//!   The lock sits past the holder record, not on it: Windows byte-range locks are mandatory, so
//!   locking the record would hide the PID and process creation time from the probes that read
//!   them. [`signal`] opens that PID, checks it is the process the record names (creation time, so
//!   a reused PID is never hit), and terminates it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{
    LifeLock, OwnedDir, close_in_forked_children, dir_owned, forget_in_forked_children, locked_at,
    probe, remove_unowned_dir, signal,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{LifeLock, OwnedDir, dir_owned, locked_at, probe, remove_unowned_dir, signal};
#[cfg(windows)]
pub(crate) use windows::{cpu_time, lock_range, unlock_range};

/// How often [`wait_gone`] looks again.
const POLL: Duration = Duration::from_millis(10);

/// The signal [`signal`] sends first: SIGTERM on Unix, `TerminateProcess` on Windows.
#[cfg(unix)]
pub const TERM: i32 = libc::SIGTERM;
/// The signal that always ends the holder: SIGKILL on Unix, `TerminateProcess` on Windows.
#[cfg(unix)]
pub const KILL: i32 = libc::SIGKILL;
/// Windows has no signals: the first and the forced ending are both `TerminateProcess` (graceful
/// shutdown is `session.shutdown` on the socket, which the caller asks for before signalling).
#[cfg(windows)]
pub const TERM: i32 = 15;
#[cfg(windows)]
pub const KILL: i32 = 9;

/// The lock file of a session's daemon.
pub fn life_lock_path(runtime_root: &Path, session_id: &str) -> PathBuf {
    runtime_root
        .join("sessions")
        .join(format!("{session_id}.lock"))
}

/// What the holder wrote into its lock file after locking it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Holder {
    pub pid: u32,
    pub started_at: f64,
    /// Windows: the process's creation time (FILETIME ticks), so a reused PID is never signalled.
    /// Unix: `None`, because a pidfd identifies the process without a guess.
    pub process_created_at: Option<u64>,
}

/// A session's daemon as its lock file says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Liveness {
    /// Nobody holds a lock on the file at the path (or there is no file).
    Gone,
    /// Someone holds it; `None` while the holder has not written its record yet.
    Alive(Option<Holder>),
}

impl Liveness {
    pub fn is_alive(&self) -> bool {
        matches!(self, Self::Alive(_))
    }

    pub fn pid(&self) -> Option<u32> {
        match self {
            Self::Alive(Some(holder)) => Some(holder.pid),
            _ => None,
        }
    }
}

/// What [`signal`] did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Signalled {
    /// Nobody holds the lock: nothing was signalled.
    Gone,
    /// The holder has not written its pid yet, or changed while we looked: nothing was signalled.
    Unknown,
    /// The holder got the signal.
    Sent(Holder),
}

/// Wait until the lock at `path` is released, up to `deadline`. True when it was.
pub fn wait_gone(path: &Path, deadline: Instant) -> bool {
    loop {
        if !probe(path).is_alive() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// The holder record in a lock file, from its JSON text.
pub(crate) fn parse_holder(text: &str) -> Option<Holder> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    Some(Holder {
        pid: u32::try_from(value.get("pid")?.as_u64()?).ok()?,
        started_at: value.get("started_at")?.as_f64()?,
        process_created_at: value.get("process_created_at").and_then(|v| v.as_u64()),
    })
}
