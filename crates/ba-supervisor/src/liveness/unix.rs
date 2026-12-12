//! Unix liveness: `flock(2)` on the session's lock file and on every owned scratch directory.

use super::{Holder, Liveness, Signalled, parse_holder};
use crate::paths::ensure_private_dir;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The lock a daemon holds for its life. Dropping it releases the lock.
#[derive(Debug)]
pub struct LifeLock {
    file: File,
    path: PathBuf,
}

impl LifeLock {
    /// Take the session's lock, waiting while another process holds it (a probe for an instant, a
    /// predecessor until it has fully exited), then write this process's [`Holder`] into it.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        loop {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)?;
            flock(&file, libc::LOCK_EX)?;
            if !locked_at(&file, path) {
                continue;
            }
            let started_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64());
            let record = serde_json::json!({
                "pid": std::process::id(),
                "started_at": started_at,
            });
            let mut handle = &file;
            handle.set_len(0)?;
            handle.write_all(record.to_string().as_bytes())?;
            close_in_forked_children(file.as_raw_fd());
            return Ok(Self {
                file,
                path: path.to_path_buf(),
            });
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// True while the file at the path is the one this lock is on (nobody removed or replaced it).
    pub fn still_at_path(&self) -> bool {
        locked_at(&self.file, &self.path)
    }

    /// Clean exit: remove the lock file while still holding it, then release the lock.
    pub fn release(self) {
        if self.still_at_path() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Drop for LifeLock {
    fn drop(&mut self) {
        forget_in_forked_children(self.file.as_raw_fd());
    }
}

/// Whether a daemon holds the lock on the file at `path`, and who. An unreadable lock file counts
/// as held: nothing is deleted, started or signalled on a guess.
pub fn probe(path: &Path) -> Liveness {
    loop {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Liveness::Gone,
            Err(_) => return Liveness::Alive(None),
        };
        let held = match try_flock(&file, libc::LOCK_SH | libc::LOCK_NB) {
            Ok(true) => {
                let _ = flock(&file, libc::LOCK_UN);
                false
            }
            Ok(false) => true,
            Err(_) => return Liveness::Alive(None),
        };
        let holder = if held { read_holder(&file) } else { None };
        // The answer is about the file at the path only if it still is the one we opened.
        match std::fs::metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Liveness::Gone,
            Ok(_) if !locked_at(&file, path) => continue,
            _ => {}
        }
        return if held {
            Liveness::Alive(holder)
        } else {
            Liveness::Gone
        };
    }
}

/// Send `sig` to the process holding the lock at `path`, and only to it. Linux opens a pidfd and
/// checks the same holder still holds the lock before signalling through it, so a reused PID is
/// never hit. macOS has no pidfd: it signals right after the check (the PID would have to be freed
/// and handed out again within that instant).
pub fn signal(path: &Path, sig: i32) -> io::Result<Signalled> {
    let holder = match probe(path) {
        Liveness::Gone => return Ok(Signalled::Gone),
        Liveness::Alive(None) => return Ok(Signalled::Unknown),
        Liveness::Alive(Some(holder)) => holder,
    };
    send(path, holder, sig)
}

#[cfg(target_os = "linux")]
fn send(path: &Path, holder: Holder, sig: i32) -> io::Result<Signalled> {
    // SAFETY: plain syscalls on integers; the pidfd is closed below.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, holder.pid as libc::pid_t, 0) };
    if pidfd < 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(Signalled::Unknown),
            _ => Err(error),
        };
    }
    let pidfd = pidfd as RawFd;
    let result = if probe(path) == Liveness::Alive(Some(holder)) {
        // SAFETY: pidfd is ours and open.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd,
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc == 0 {
            Ok(Signalled::Sent(holder))
        } else {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(Signalled::Unknown),
                _ => Err(error),
            }
        }
    } else {
        Ok(Signalled::Unknown)
    };
    // SAFETY: closing the pidfd opened above.
    unsafe { libc::close(pidfd) };
    result
}

#[cfg(not(target_os = "linux"))]
fn send(_path: &Path, holder: Holder, sig: i32) -> io::Result<Signalled> {
    // SAFETY: kill(2) on the pid the lock holder wrote, checked held just before.
    if unsafe { libc::kill(holder.pid as libc::pid_t, sig) } == 0 {
        Ok(Signalled::Sent(holder))
    } else {
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(Signalled::Unknown),
            _ => Err(error),
        }
    }
}

/// True when `file` is the file at `path` now (same device and inode).
pub fn locked_at(file: &File, path: &Path) -> bool {
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(held), Ok(at_path)) => held.dev() == at_path.dev() && held.ino() == at_path.ino(),
        _ => false,
    }
}

/// A scratch dir owned by this process for as long as the value lives: an exclusive flock on the
/// directory itself, so ownership is the kernel's, whatever kind of process the owner is (daemon,
/// in-process test, embedder) and whatever its name or PID. Dropping it removes the dir (still
/// holding the lock), then releases the lock. Another process removes the dir only through
/// [`remove_unowned_dir`], which never touches a dir whose owner lives.
#[derive(Debug)]
pub struct OwnedDir {
    file: File,
    path: PathBuf,
}

impl OwnedDir {
    /// Create the dir (or take over one a gone owner left) and lock it, waiting while a sweeper
    /// removes it.
    pub fn create(path: &Path) -> io::Result<Self> {
        loop {
            std::fs::create_dir_all(path)?;
            let file = match File::open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            flock(&file, libc::LOCK_EX)?;
            // A sweeper may have removed the dir between create and lock: make it again.
            if !locked_at(&file, path) {
                continue;
            }
            close_in_forked_children(file.as_raw_fd());
            return Ok(Self {
                file,
                path: path.to_path_buf(),
            });
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for OwnedDir {
    fn drop(&mut self) {
        if locked_at(&self.file, &self.path) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
        forget_in_forked_children(self.file.as_raw_fd());
    }
}

/// Whether a live process owns the dir at `path` ([`OwnedDir`]). An unreadable dir counts as
/// owned: nothing is deleted or adopted on a guess.
pub fn dir_owned(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return path.exists();
    };
    match try_flock(&file, libc::LOCK_SH | libc::LOCK_NB) {
        Ok(true) => {
            let _ = flock(&file, libc::LOCK_UN);
            false
        }
        _ => true,
    }
}

/// Remove the dir at `path` unless a live process owns it ([`OwnedDir`]), holding its lock
/// meanwhile so no owner takes it over half removed. True when it was removed.
pub fn remove_unowned_dir(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    if !matches!(try_flock(&file, libc::LOCK_EX | libc::LOCK_NB), Ok(true))
        || !locked_at(&file, path)
    {
        return false;
    }
    std::fs::remove_dir_all(path).is_ok()
}

fn read_holder(file: &File) -> Option<Holder> {
    let mut text = String::new();
    let mut handle = file;
    handle.read_to_string(&mut text).ok()?;
    parse_holder(text.trim())
}

fn flock(file: &File, op: i32) -> io::Result<()> {
    loop {
        // SAFETY: flock(2) on a descriptor we own.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

/// flock with LOCK_NB: Ok(false) when someone else holds a conflicting lock.
fn try_flock(file: &File, op: i32) -> io::Result<bool> {
    match flock(file, op) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(false),
        Err(error) => Err(error),
    }
}

// -- descriptors a forked child must not keep ------------------------------------------------
//
// A child forked without exec shares the parent's open file descriptions, and with them its
// flocks, for as long as it lives (O_CLOEXEC only acts at exec). The descriptors registered here
// are closed in every forked child by a pthread_atfork handler: close drops only the child's
// reference, so the parent keeps its lock. A fixed table of atomics, so the handler (which runs
// in the child of a possibly multi-threaded parent) takes no lock and allocates nothing.

const NO_FD: i32 = -1;
static FORK_CLOSE: [AtomicI32; 16] = [const { AtomicI32::new(NO_FD) }; 16];
static ATFORK: Once = Once::new();

extern "C" fn close_registered_in_child() {
    for slot in &FORK_CLOSE {
        let fd = slot.load(Ordering::SeqCst);
        if fd != NO_FD {
            // SAFETY: async-signal-safe close of a descriptor inherited from the parent.
            unsafe { libc::close(fd) };
        }
    }
}

/// Close `fd` in every child this process forks from now on (until [`forget_in_forked_children`]).
pub fn close_in_forked_children(fd: RawFd) {
    ATFORK.call_once(|| {
        // SAFETY: registers a handler that only reads atomics and calls close(2).
        unsafe { libc::pthread_atfork(None, None, Some(close_registered_in_child)) };
    });
    for slot in &FORK_CLOSE {
        if slot
            .compare_exchange(NO_FD, fd, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
}

/// Stop closing `fd` in forked children; call before closing it.
pub fn forget_in_forked_children(fd: RawFd) {
    for slot in &FORK_CLOSE {
        let _ = slot.compare_exchange(fd, NO_FD, Ordering::SeqCst, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ba-liveness-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_held_lock_is_alive_with_its_holder_and_gone_once_released() {
        let dir = temp("held");
        let path = dir.join("s.lock");
        assert_eq!(probe(&path), Liveness::Gone);
        let lock = LifeLock::acquire(&path).unwrap();
        // A second open in the same process conflicts like any other process's would.
        assert_eq!(probe(&path).pid(), Some(std::process::id()));
        lock.release();
        // Released once no other reference remains (a process another test thread is
        // spawning shares it until its exec).
        assert!(crate::liveness::wait_gone(
            &path,
            Instant::now() + Duration::from_secs(5)
        ));
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lock_whose_file_was_replaced_does_not_count_for_the_path() {
        let dir = temp("inode");
        let path = dir.join("s.lock");
        let lock = LifeLock::acquire(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        // The path names no file: gone, although the unlinked inode is still locked.
        assert_eq!(probe(&path), Liveness::Gone);
        assert!(!lock.still_at_path());
        std::fs::write(&path, b"").unwrap();
        assert_eq!(probe(&path), Liveness::Gone);
        // A new holder takes the new inode; the old lock never makes it look held twice.
        let second = LifeLock::acquire(&path).unwrap();
        assert!(second.still_at_path());
        assert!(probe(&path).is_alive());
        drop(lock);
        assert!(probe(&path).is_alive());
        second.release();
        assert!(crate::liveness::wait_gone(
            &path,
            Instant::now() + Duration::from_secs(5)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn signal_never_reaches_a_process_that_holds_no_lock() {
        let dir = temp("signal");
        let path = dir.join("s.lock");
        let mut sleeper = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // A lock file naming a live process, held by nobody (a crashed daemon's, its pid reused).
        std::fs::write(
            &path,
            serde_json::json!({"pid": sleeper.id(), "started_at": 0.0}).to_string(),
        )
        .unwrap();
        assert_eq!(signal(&path, libc::SIGKILL).unwrap(), Signalled::Gone);
        assert!(
            sleeper.try_wait().unwrap().is_none(),
            "the sleeper was signalled"
        );
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        let _ = std::fs::remove_dir_all(dir);
    }
}
