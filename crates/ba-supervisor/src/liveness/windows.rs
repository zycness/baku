//! Windows liveness: an exclusive `LockFileEx` lock on one byte 1 GiB into the session's lock
//! file, released by the system when the holder exits.
//!
//! The lock sits far past the holder's record, not on the record's first byte: Windows byte-range
//! locks are mandatory, so locking the record would make it unreadable to the probes that need the
//! PID. The record stays at offset 0 in the same JSON form Unix writes, so a lock file reads the
//! same on both platforms.
//!
//! Windows byte-range locks apply to files. A scratch directory's owner and the sweeper
//! contend on `<dir>/.ba-owner.lock` instead of locking the directory itself.

use super::{Holder, Liveness, Signalled, parse_holder};
use crate::paths::ensure_private_dir;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, FILETIME, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle, LOCKFILE_EXCLUSIVE_LOCK,
    LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, TerminateProcess,
};

/// Where the lock sits: 1 GiB in, past every holder record (one JSON line, under a kilobyte).
const LOCK_OFFSET: u32 = 0x4000_0000;
/// The locked range: one byte at [`LOCK_OFFSET`].
const LOCK_LENGTH: u32 = 1;
/// The sentinel file an [`OwnedDir`] keeps locked inside its directory.
const OWNER_FILE: &str = ".ba-owner.lock";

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
                .open(path)?;
            if !lock_range(&file, true, true)? {
                continue;
            }
            if !locked_at(&file, path) {
                continue;
            }
            let started_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64());
            // SAFETY: the current-process pseudo-handle is always valid and not closed.
            let (created_at, _, _) = process_times(unsafe { GetCurrentProcess() })
                .ok_or_else(io::Error::last_os_error)?;
            let record = serde_json::json!({
                "pid": std::process::id(),
                "started_at": started_at,
                "process_created_at": created_at,
            });
            let mut handle = &file;
            handle.set_len(0)?;
            handle.seek(SeekFrom::Start(0))?;
            handle.write_all(record.to_string().as_bytes())?;
            handle.flush()?;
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

/// Whether a daemon holds the lock on the file at `path`, and who. An unreadable lock file counts
/// as held: nothing is deleted, started or signalled on a guess.
pub fn probe(path: &Path) -> Liveness {
    loop {
        let file = match OpenOptions::new().read(true).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Liveness::Gone,
            Err(_) => return Liveness::Alive(None),
        };
        let held = match lock_range(&file, false, false) {
            Ok(true) => {
                unlock_range(&file);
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

/// Send `sig` to the process holding the lock at `path`, and only to it. Windows has no signals:
/// the holder is ended with `TerminateProcess`. The process creation time in the holder record
/// (and the lock still being held) is checked first, so a reused PID is never hit.
pub fn signal(path: &Path, _sig: i32) -> io::Result<Signalled> {
    let holder = match probe(path) {
        Liveness::Gone => return Ok(Signalled::Gone),
        Liveness::Alive(None) => return Ok(Signalled::Unknown),
        Liveness::Alive(Some(holder)) => holder,
    };
    let Some(process) = Process::open(
        holder.pid,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
    )?
    else {
        return Ok(Signalled::Unknown);
    };
    if holder.process_created_at.is_none() || process.created_at() != holder.process_created_at {
        return Ok(Signalled::Unknown);
    }
    if probe(path) != Liveness::Alive(Some(holder)) {
        return Ok(Signalled::Unknown);
    }
    match process.terminate() {
        Ok(()) => Ok(Signalled::Sent(holder)),
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
            Ok(Signalled::Unknown)
        }
        Err(error) => Err(error),
    }
}

/// True when `file` is the file at `path` now (same volume and file index).
pub fn locked_at(file: &File, path: &Path) -> bool {
    let Ok(at_path) = File::open(path) else {
        return false;
    };
    match (file_id(file), file_id(&at_path)) {
        (Some(held), Some(at_path)) => held == at_path,
        _ => false,
    }
}

/// A scratch dir owned by this process for as long as the value lives: an exclusive lock on
/// `<dir>/.ba-owner.lock`, so ownership is the kernel's and ends when the process exits, however
/// it exits. Dropping it removes the dir (still holding the lock), then releases the lock.
/// Another process removes the dir only through [`remove_unowned_dir`], which never touches a dir
/// whose owner lives.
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
            let sentinel = owner_file(path);
            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&sentinel)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !lock_range(&file, true, true)? {
                continue;
            }
            // A sweeper may have removed the dir between create and lock: make it again.
            if !locked_at(&file, &sentinel) {
                continue;
            }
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
        if locked_at(&self.file, &owner_file(&self.path)) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Whether a live process owns the dir at `path` ([`OwnedDir`]). An unreadable owner file counts
/// as owned: nothing is deleted or adopted on a guess.
pub fn dir_owned(path: &Path) -> bool {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(owner_file(path))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    match lock_range(&file, true, false) {
        Ok(true) => {
            unlock_range(&file);
            false
        }
        _ => true,
    }
}

/// Remove the dir at `path` unless a live process owns it ([`OwnedDir`]), holding its lock
/// meanwhile so no owner takes it over half removed. True when it was removed.
pub fn remove_unowned_dir(path: &Path) -> bool {
    let sentinel = owner_file(path);
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&sentinel)
    {
        Ok(file) => {
            if !matches!(lock_range(&file, true, false), Ok(true)) || !locked_at(&file, &sentinel) {
                return false;
            }
            std::fs::remove_dir_all(path).is_ok()
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => std::fs::remove_dir(path).is_ok(),
        Err(_) => false,
    }
}

fn owner_file(path: &Path) -> PathBuf {
    path.join(OWNER_FILE)
}

fn read_holder(file: &File) -> Option<Holder> {
    let mut text = String::new();
    let mut handle = file;
    handle.seek(SeekFrom::Start(0)).ok()?;
    handle.read_to_string(&mut text).ok()?;
    parse_holder(text.trim())
}

/// The lock range as `OVERLAPPED` names it, for a synchronous call.
fn range() -> OVERLAPPED {
    let mut range = OVERLAPPED::default();
    // SAFETY: OVERLAPPED_0_0 is the Offset/OffsetHigh view of the zeroed union; writing it is a
    // valid initialisation of a Copy union.
    range.Anonymous.Anonymous.Offset = LOCK_OFFSET;
    range
}

/// Take (or try to take) the one-byte lock of `file`. `Ok(false)` means another handle holds it
/// and `wait` was false.
pub(crate) fn lock_range(file: &File, exclusive: bool, wait: bool) -> io::Result<bool> {
    let mut flags = 0;
    if exclusive {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    if !wait {
        flags |= LOCKFILE_FAIL_IMMEDIATELY;
    }
    let mut overlapped = range();
    // SAFETY: the handle is open for the duration of the call, and the lock range and OVERLAPPED
    // are valid for the call.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            flags,
            0,
            LOCK_LENGTH,
            0,
            &mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if !wait && code == ERROR_LOCK_VIOLATION as i32 => Ok(false),
        _ => Err(error),
    }
}

pub(crate) fn unlock_range(file: &File) {
    let mut overlapped = range();
    // SAFETY: the handle and range are the ones lock_range used.
    unsafe {
        UnlockFileEx(
            file.as_raw_handle() as HANDLE,
            0,
            LOCK_LENGTH,
            0,
            &mut overlapped,
        );
    }
}

fn file_id(file: &File) -> Option<(u32, u64)> {
    // SAFETY: a plain old data struct, zeroed before the call fills it.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open and info is a valid out pointer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
        return None;
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some((info.dwVolumeSerialNumber, index))
}

/// A process handle, closed on drop.
struct Process(HANDLE);

impl Process {
    fn open(pid: u32, access: u32) -> io::Result<Option<Self>> {
        // SAFETY: OpenProcess takes plain values and returns a handle or null.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(code) if code == ERROR_INVALID_PARAMETER as i32 => Ok(None),
                _ => Err(error),
            };
        }
        Ok(Some(Self(handle)))
    }

    fn created_at(&self) -> Option<u64> {
        process_times(self.0).map(|(created, _, _)| created)
    }

    fn terminate(&self) -> io::Result<()> {
        // SAFETY: the handle is open and carries PROCESS_TERMINATE.
        if unsafe { TerminateProcess(self.0, 1) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

pub(crate) fn cpu_time(pid: u32) -> Option<std::time::Duration> {
    let process = Process::open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()??;
    let (_, kernel, user) = process_times(process.0)?;
    Some(std::time::Duration::from_nanos(
        kernel.saturating_add(user).saturating_mul(100),
    ))
}

/// Creation, kernel and user time of `handle`, in 100 ns units.
fn process_times(handle: HANDLE) -> Option<(u64, u64, u64)> {
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;
    // SAFETY: the handle is open and the four FILETIMEs are valid out pointers.
    if unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return None;
    }
    Some((filetime(creation), filetime(kernel), filetime(user)))
}

fn filetime(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ba-win-liveness-{tag}-{}-{}",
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
        let holder = match probe(&path) {
            Liveness::Alive(Some(holder)) => holder,
            other => panic!("expected a held lock, got {other:?}"),
        };
        assert_eq!(holder.pid, std::process::id());
        assert!(holder.process_created_at.is_some());
        lock.release();
        assert!(crate::liveness::wait_gone(
            &path,
            Instant::now() + Duration::from_secs(5)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lock_whose_file_was_replaced_does_not_count_for_the_path() {
        let dir = temp("replaced");
        let path = dir.join("s.lock");
        let lock = LifeLock::acquire(&path).unwrap();
        let moved = dir.join("moved.lock");
        std::fs::rename(&path, &moved).unwrap();
        // The path names no file: gone, although the moved file is still locked.
        assert_eq!(probe(&path), Liveness::Gone);
        assert!(!lock.still_at_path());
        // A new holder takes the new file; the old lock never makes it look held twice.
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
        let _ = std::fs::remove_file(moved);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_owned_dir_belongs_to_its_live_owner_only() {
        let dir = temp("owned");
        let owned = OwnedDir::create(&dir).unwrap();
        assert_eq!(owned.path(), dir.as_path());
        assert!(dir_owned(&dir));
        assert!(!remove_unowned_dir(&dir));
        drop(owned);
        assert!(!dir.exists());
    }

    #[test]
    fn signal_never_reaches_a_process_that_holds_no_lock() {
        let dir = temp("signal");
        let path = dir.join("s.lock");
        let mut sleeper = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // A lock file naming a live process, held by nobody (a crashed daemon's, its pid reused).
        std::fs::write(
            &path,
            serde_json::json!({"pid": sleeper.id(), "started_at": 0.0}).to_string(),
        )
        .unwrap();
        assert_eq!(
            signal(&path, crate::liveness::KILL).unwrap(),
            Signalled::Gone
        );
        assert!(
            sleeper.try_wait().unwrap().is_none(),
            "the sleeper was signalled"
        );
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        let _ = std::fs::remove_dir_all(dir);
    }
}
