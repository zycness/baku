//! The supervisors' per-session serialization lock.

use ba_protocol::platform::OwnerOnly;
use std::io;
use std::path::Path;

/// An exclusive, advisory lock on a lock file. Dropping releases the lock.
///
/// The lock is the standard library's, which is `flock(2)` (LOCK_EX) on Unix and `LockFileEx` on
/// Windows, released by the system when the process exits however it exits. It is held for the
/// duration of one start/stop/call setup, so a second supervisor of the same session waits instead
/// of racing it.
#[derive(Debug)]
pub struct FileLock {
    file: std::fs::File,
}

impl FileLock {
    /// Acquire an exclusive lock, blocking until any competing supervisor
    /// process (another CLI invocation) finishes starting/stopping the session.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .owner_only();
        let file = options.open(path)?;
        loop {
            match file.lock() {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
