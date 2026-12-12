//! Bounded GPU residency: at most K live GPU-capable workers, shared by every Baku daemon of
//! the user, whatever runtime root it uses.
//!
//! A permit is a stable, locked file `<prefix>-residency/slot-<n>.lock` for n in 1..=K. The
//! kernel owns the lock, so a crashed or killed daemon releases its permit without anyone
//! cleaning up, and the lock file itself is never unlinked while in use. This is a lifetime
//! lock, distinct from the render admission in [`crate::gpu_slot`]: it is taken before the
//! engine boots and held through shutdown, and its files never coincide with the render locks.
//!
//! Each holder publishes an owner-private `slot-<n>.state` signal (0600 in a 0700 directory)
//! with a unique epoch, its pid, an LRU idle stamp and whether it is idle-eligible or pinned
//! by a refused park. A daemon that finds every permit taken does not poll: it binds its own
//! `wake-*.sock` datagram socket in the same directory and blocks on it until the deadline
//! [`PARK_WAIT`]. Every holder wakes those sockets when its state changes and when it drops a
//! permit, so a park, a decline, a worker going idle and a worker exiting are all seen at
//! once. Only a holder killed without running `Drop` releases its flock silently; the coarse
//! [`RECHECK`] timeout re-examines the slots for that case.
//!
//! An idle-eligible holder is asked to self-park oldest first by a `slot-<n>.request` naming
//! its epoch: only that holder acts on it (see [`Permit::requested`]), and a stale request can
//! never hit a later holder because the epoch differs. A failed park is reported with
//! [`Permit::decline`], which pins the holder until it is eligible again. While any holder is
//! merely busy the caller waits for one to become idle; when every holder is pinned there is
//! nothing to wait for, so it fails at once with a capacity error.
//!
//! The whole domain is local-storage only: inaccessible directories, foreign ownership and
//! network filesystems fail closed. Legacy processes that do not participate cannot be capped;
//! this module never kills them, and an occupied slot without a state file is treated as
//! non-parkable rather than guessed at.

use ba_protocol::platform::OwnerOnly;
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ba_protocol::config::MAX_GPU_SESSIONS_CEILING;
use serde::{Deserialize, Serialize};

use crate::durable::{fnv, write_atomic};
#[cfg(unix)]
use crate::paths::effective_uid;
use crate::paths::{ensure_private_dir, runtime_fs_network};

/// How long a new worker waits for a slot to be freed before failing with `SESSION_CAPACITY`.
pub const PARK_WAIT: Duration = Duration::from_secs(120);

/// Longest single block while waiting: a holder killed without running its `Drop` releases its
/// flock silently, so the wait looks at the slots again this often. Every real transition
/// (park, decline, idle, drop) wakes the waiter immediately through its socket.
const RECHECK: Duration = Duration::from_secs(1);

const FORMAT: u32 = 1;
const ALLOC_FILE: &str = "alloc.lock";
const CAPACITY: &str = "SESSION_CAPACITY";
const WAKE_PREFIX: &str = "wake-";
const WAKE_SUFFIX: &str = ".sock";

/// One held residency permit. Dropping it releases the slot and removes its signal.
#[derive(Debug)]
pub struct Permit {
    file: File,
    /// 1-based slot number.
    pub index: usize,
    /// The locked permit file.
    pub path: PathBuf,
    dir: PathBuf,
    epoch: String,
    /// A refused park stops this holder being asked until it is idle-eligible again.
    pinned: AtomicBool,
}

impl Permit {
    /// Take one of at most `limit` machine-wide residency permits, before engine init.
    ///
    /// The caller passes the prefix it resolved from `config.gpu_slot_prefix`, so a configured
    /// prefix is honoured without relying on the environment and the residency directory is a
    /// sibling of the render slots, shared by every runtime root.
    pub fn acquire_with_prefix(limit: usize, prefix: &Path) -> Result<Self, String> {
        Self::acquire_until(limit, prefix, Instant::now() + PARK_WAIT)
    }

    /// Like [`Permit::acquire_with_prefix`] with an explicit deadline, so tests never sleep and
    /// a caller can bound the wait itself.
    pub fn acquire_until(limit: usize, prefix: &Path, deadline: Instant) -> Result<Self, String> {
        acquire_in(limit, &residency_dir(prefix), deadline)
    }

    /// Record that this worker is idle (`eligible`) or busy. The idle stamp is the LRU clock
    /// another daemon uses to choose who parks first. Ineligible holders are never asked.
    ///
    /// Becoming eligible clears an earlier [`Permit::decline`]; staying busy keeps it, so a
    /// holder that refused a park is not asked again for the same work.
    pub fn idle(&self, eligible: bool) {
        if eligible {
            self.pinned.store(false, Ordering::Relaxed);
        }
        match self.publish(eligible) {
            Ok(()) => wake_waiters(&self.dir),
            Err(e) => eprintln!(
                "[baku] warning: could not publish residency state for slot {}: {e}",
                self.index
            ),
        }
    }

    /// Break ties consistently across runtime roots. Cache release gets a
    /// full sampling interval before this fallback can retire a context.
    pub fn oldest_idle(&self, limit: usize) -> bool {
        (1..=limit)
            .filter_map(|slot| read_state(&state_path(&self.dir, slot)))
            .filter(|state| state.eligible)
            .min_by_key(|state| (state.idle_ms, state.slot))
            .is_some_and(|state| state.epoch == self.epoch)
    }

    /// Whether another daemon has asked this holder to park. Poll this between commands and on
    /// an idle timer; only a request naming this permit's epoch counts.
    pub fn requested(&self) -> bool {
        let Some(request) = request_record(&self.dir, self.index) else {
            return false;
        };
        if !request.live(&self.dir) {
            // A directly launched worker may have no supervisor to reap it.
            reap_waiter_in(&self.dir, request.requester_pid);
            return false;
        }
        request.target_epoch == self.epoch
    }

    /// Report that a requested park failed and this worker stays resident. Clears the request
    /// and pins the holder until it calls [`Permit::idle`] with `true` again.
    pub fn decline(&self) {
        self.pinned.store(true, Ordering::Relaxed);
        if self.publish(false).is_ok() {
            self.remove_request();
            wake_waiters(&self.dir);
        }
    }

    /// Publish the holder's epoch, pid, idle stamp, eligibility and pin.
    fn publish(&self, eligible: bool) -> io::Result<()> {
        let state = SlotState {
            format: FORMAT,
            slot: self.index,
            epoch: self.epoch.clone(),
            pid: std::process::id(),
            idle_ms: idle_ms(),
            eligible,
            pinned: self.pinned.load(Ordering::Relaxed),
        };
        write_state(&self.dir, &state)
    }

    fn remove_request(&self) {
        remove_request_for_target(&self.dir, self.index, &self.epoch);
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        // Remove the signal and unlock while holding the allocator lock, so a waiter never
        // sees this slot as held by a state file that is being torn down, and a new holder's
        // state can never be erased by this one.
        let released = with_alloc(&self.dir, || {
            let path = state_path(&self.dir, self.index);
            if read_state(&path).is_some_and(|state| state.epoch == self.epoch) {
                let _ = std::fs::remove_file(path);
            }
            self.remove_request();
            forget_fd(&self.file);
            unlock(&self.file);
            Ok(())
        });
        if released.is_err() {
            // The directory or allocator lock is gone; closing the file still releases the
            // kernel lock, but forked children have to let go of their copy first.
            forget_fd(&self.file);
            unlock(&self.file);
        }
        wake_waiters(&self.dir);
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SlotState {
    format: u32,
    slot: usize,
    epoch: String,
    pid: u32,
    idle_ms: u64,
    eligible: bool,
    /// A park was requested and refused; only a return to idle eligibility clears it.
    #[serde(default)]
    pinned: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct ParkRequest {
    format: u32,
    slot: usize,
    target_epoch: String,
    requester_epoch: String,
    requester_pid: u32,
    at_ms: u64,
}

struct Occupant {
    slot: usize,
    state: SlotState,
    requested: bool,
}

/// What one attempt under the allocator lock found.
enum Attempt {
    Permit(Permit),
    /// Wait for the next wake; `request` is the outstanding park request, if any.
    Wait {
        request: Option<(usize, String)>,
    },
}

/// The permit directory for a GPU slot prefix: a sibling of the render locks, never one of
/// them. Cross-root daemons with the same prefix share this one directory.
pub fn residency_dir(prefix: &Path) -> PathBuf {
    let mut name = prefix.as_os_str().to_owned();
    name.push("-residency");
    PathBuf::from(name)
}

fn acquire_in(limit: usize, dir: &Path, deadline: Instant) -> Result<Permit, String> {
    if limit == 0 || limit > MAX_GPU_SESSIONS_CEILING {
        return Err(format!(
            "{CAPACITY}: GPU residency limit {limit} is outside 1..={MAX_GPU_SESSIONS_CEILING}"
        ));
    }
    prepare_dir(dir)?;
    let epoch = next_epoch();
    let waiter = Waiter::register(dir, &epoch)
        .map_err(|e| format!("{CAPACITY}: cannot register residency waiter: {e}"))?;
    let mut own: Option<(usize, String)> = None;
    let result = wait_loop(limit, dir, &epoch, &waiter, deadline, &mut own);
    if let Some((slot, _)) = own {
        // Give up the request we wrote so no holder parks for a caller that has gone away.
        with_alloc(dir, || {
            remove_own_request(dir, slot, &epoch);
            Ok(())
        })?;
    }
    result
}

fn wait_loop(
    limit: usize,
    dir: &Path,
    epoch: &str,
    waiter: &Waiter,
    deadline: Instant,
    own: &mut Option<(usize, String)>,
) -> Result<Permit, String> {
    loop {
        match with_alloc(dir, || attempt(dir, limit, epoch))? {
            Attempt::Permit(permit) => return Ok(permit),
            Attempt::Wait { request } => {
                if request
                    .as_ref()
                    .is_some_and(|(_, writer)| writer.as_str() == epoch)
                {
                    *own = request;
                }
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!(
                "{CAPACITY}: all {limit} GPU residency slots are held and none was freed before the deadline"
            ));
        }
        let slice = left.min(RECHECK);
        waiter
            .wait(slice)
            .map_err(|e| format!("{CAPACITY}: waiting for a resident: {e}"))?;
    }
}

/// Claim a free permit, else report what this caller has to wait for.
fn attempt(dir: &Path, limit: usize, epoch: &str) -> Result<Attempt, String> {
    let mut occupants = Vec::new();
    for slot in 1..=limit {
        match try_lock_path(&slot_lock_path(dir, slot))? {
            Some(file) => {
                let _ = std::fs::remove_file(state_path(dir, slot));
                let _ = std::fs::remove_file(request_path(dir, slot));
                let state = SlotState {
                    format: FORMAT,
                    slot,
                    epoch: epoch.to_string(),
                    pid: std::process::id(),
                    idle_ms: idle_ms(),
                    eligible: false,
                    pinned: false,
                };
                if let Err(error) = write_state(dir, &state) {
                    unlock(&file);
                    return Err(format!(
                        "{CAPACITY}: cannot publish residency state in {}: {error}",
                        dir.display()
                    ));
                }
                close_fd(&file);
                return Ok(Attempt::Permit(Permit {
                    file,
                    index: slot,
                    path: slot_lock_path(dir, slot),
                    dir: dir.to_path_buf(),
                    epoch: epoch.to_string(),
                    pinned: AtomicBool::new(false),
                }));
            }
            None => {
                let Some(state) = read_state(&state_path(dir, slot)) else {
                    continue; // an unmanaged holder: counted, never guessed at
                };
                let requested = match read_request(dir, slot) {
                    Some(request) if request.target_epoch == state.epoch && state.eligible => true,
                    Some(_) => {
                        // The victim stopped being idle after it was asked.
                        let _ = std::fs::remove_file(request_path(dir, slot));
                        false
                    }
                    None => false,
                };
                occupants.push(Occupant {
                    slot,
                    state,
                    requested,
                });
            }
        }
    }

    if let Some(existing) = occupants.iter().find(|o| o.requested) {
        return Ok(Attempt::Wait {
            request: Some((existing.slot, existing.state.epoch.clone())),
        });
    }

    let victim = occupants
        .iter()
        .filter(|o| o.state.eligible)
        .min_by_key(|o| (o.state.idle_ms, o.slot));
    if let Some(victim) = victim {
        let request = ParkRequest {
            format: FORMAT,
            slot: victim.slot,
            target_epoch: victim.state.epoch.clone(),
            requester_epoch: epoch.to_string(),
            requester_pid: std::process::id(),
            at_ms: now_ms(),
        };
        write_request(dir, &request)?;
        wake_waiters(dir);
        return Ok(Attempt::Wait {
            request: Some((victim.slot, epoch.to_owned())),
        });
    }

    if occupants.iter().any(|o| !o.state.pinned) {
        // Busy holders may become idle and wake us; that is a bounded wait.
        return Ok(Attempt::Wait { request: None });
    }

    let reasons = occupants
        .iter()
        .map(|o| format!("slot {} pid {} pinned", o.slot, o.state.pid))
        .collect::<Vec<_>>()
        .join(", ");
    let held = if reasons.is_empty() {
        "workers without residency state".to_string()
    } else {
        reasons
    };
    Err(format!(
        "{CAPACITY}: all {limit} GPU residency slots are held by non-parkable workers ({held})"
    ))
}

#[cfg(unix)]
fn close_fd(file: &File) {
    crate::liveness::close_in_forked_children(file.as_raw_fd());
}

#[cfg(windows)]
fn close_fd(_file: &File) {}

#[cfg(unix)]
fn forget_fd(file: &File) {
    crate::liveness::forget_in_forked_children(file.as_raw_fd());
}

#[cfg(windows)]
fn forget_fd(_file: &File) {}

fn epoch_hash(epoch: &str) -> u64 {
    fnv(epoch.as_bytes())
}

fn user_owns(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == effective_uid()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// A residency directory this user owns; an unreadable or foreign one is never swept.
fn owned_dir(dir: &Path) -> bool {
    let meta = std::fs::symlink_metadata(dir);
    meta.is_ok_and(|meta| meta.is_dir() && user_owns(&meta))
}

fn waiter_path(dir: &Path, pid: u32, epoch: &str) -> PathBuf {
    signal_dir(dir).join(format!(
        "{WAKE_PREFIX}{pid}-{:x}{WAKE_SUFFIX}",
        epoch_hash(epoch)
    ))
}

fn wake_name_parts(name: &str) -> Option<(u32, u64)> {
    let rest = name.strip_prefix(WAKE_PREFIX)?.strip_suffix(WAKE_SUFFIX)?;
    let (pid, hash) = rest.split_once('-')?;
    Some((pid.parse().ok()?, u64::from_str_radix(hash, 16).ok()?))
}

#[cfg(windows)]
mod win {
    use std::io;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::path::Path;
    use windows_sys::Win32::System::Threading::{CreateEventW, EVENT_MODIFY_STATE, OpenEventW};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Session-local, so another user's runtime root with the same hash cannot collide.
    fn event_name(dir: &Path, pid: u32, hash: u64) -> String {
        format!(
            "Local\\baku-wake-{:016x}-{pid}-{hash:016x}",
            crate::durable::fnv(dir.as_os_str().as_encoded_bytes())
        )
    }

    pub(super) fn create_event(dir: &Path, pid: u32, hash: u64) -> io::Result<OwnedHandle> {
        let name = wide(&event_name(dir, pid, hash));
        // SAFETY: the name is NUL-terminated and outlives the call; a null security descriptor
        // gives the default per-user DACL.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
        }
    }

    pub(super) fn event_handle(dir: &Path, pid: u32, hash: u64) -> Option<OwnedHandle> {
        let name = wide(&event_name(dir, pid, hash));
        // SAFETY: the name is NUL-terminated and outlives the call.
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

impl ParkRequest {
    fn live(&self, dir: &Path) -> bool {
        if now_ms().saturating_sub(self.at_ms) > PARK_WAIT.as_millis() as u64 {
            return false;
        }
        waiter_alive(dir, self.requester_pid, &self.requester_epoch)
    }
}

/// The waiter's kernel object lives exactly as long as its acquisition: a bound socket on Unix,
/// a named event on Windows.
#[cfg(unix)]
fn waiter_alive(dir: &Path, pid: u32, epoch: &str) -> bool {
    UnixDatagram::unbound()
        .and_then(|socket| socket.connect(waiter_path(dir, pid, epoch)))
        .is_ok()
}

#[cfg(windows)]
fn waiter_alive(dir: &Path, pid: u32, epoch: &str) -> bool {
    win::event_handle(dir, pid, epoch_hash(epoch)).is_some()
}

/// Retire only the dead acquisition. Re-read under the allocator lock so
/// a new request for the same victim cannot be erased by an old waiter.
pub(crate) fn reap_waiter(prefix: &Path, pid: u32) {
    reap_waiter_in(&residency_dir(prefix), pid);
}

fn reap_waiter_in(dir: &Path, pid: u32) {
    if !owned_dir(dir) {
        return;
    }
    let result = with_alloc(dir, || {
        let mut removed = false;
        for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let Some(slot) = name
                .to_str()
                .and_then(|n| n.strip_prefix("slot-"))
                .and_then(|n| n.strip_suffix(".request"))
                .and_then(|n| n.parse().ok())
            else {
                continue;
            };
            if let Some(request) = request_record(dir, slot)
                && request.requester_pid == pid
                && !request.live(dir)
            {
                match std::fs::remove_file(request_path(dir, slot)) {
                    Ok(()) => removed = true,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        sweep_waiters(dir);
        if removed {
            wake_waiters(dir)
        }
        Ok(())
    });
    if let Err(e) = result {
        eprintln!("[baku] warning: retire residency waiter {pid}: {e}");
    }
}

/// A waiter's own kernel object. Holders signal it when their state changes or they release a
/// permit; a timeout bounds the wait. Unix binds a datagram socket, Windows a named event.
#[cfg(unix)]
struct Waiter {
    socket: UnixDatagram,
    path: PathBuf,
}

#[cfg(unix)]
impl Waiter {
    fn register(dir: &Path, epoch: &str) -> io::Result<Self> {
        let signals = signal_dir(dir);
        if signals != dir {
            ensure_private_dir(&signals)?;
        }
        let path = waiter_path(dir, std::process::id(), epoch);
        let socket = UnixDatagram::bind(&path)?;
        Ok(Self { socket, path })
    }

    fn wait(&self, left: Duration) -> io::Result<bool> {
        self.socket.set_read_timeout(Some(left))?;
        match self.socket.recv(&mut [0u8; 1]) {
            Ok(_) => Ok(true),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(windows)]
struct Waiter {
    event: std::os::windows::io::OwnedHandle,
    path: PathBuf,
}

#[cfg(windows)]
impl Waiter {
    fn register(dir: &Path, epoch: &str) -> io::Result<Self> {
        let path = waiter_path(dir, std::process::id(), epoch);
        let event = win::create_event(dir, std::process::id(), epoch_hash(epoch))?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        Ok(Self { event, path })
    }

    fn wait(&self, left: Duration) -> io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        let millis = u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(1);
        // SAFETY: the event handle is open for this waiter's life.
        match unsafe { WaitForSingleObject(self.event.as_raw_handle(), millis) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

// Only wake objects use this short path for deep or relocated home
// directories. Authority remains in the owner-private slot files.
#[cfg(unix)]
fn signal_dir(dir: &Path) -> PathBuf {
    if dir.as_os_str().len() + 40 <= crate::MAX_SOCKET_PATH_BYTES {
        return dir.to_owned();
    }
    PathBuf::from(format!(
        "/tmp/baku-wake-{}-{:016x}",
        effective_uid(),
        fnv(dir.as_os_str().as_encoded_bytes())
    ))
}

/// Named events have no 108-byte socket path limit; the markers stay beside the slot files.
#[cfg(windows)]
fn signal_dir(dir: &Path) -> PathBuf {
    dir.to_owned()
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Wake every waiting acquirer; each re-examines the slots under the allocator lock.
#[cfg(unix)]
fn wake_waiters(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(signal_dir(dir)) else {
        return;
    };
    let Ok(sender) = UnixDatagram::unbound() else {
        return;
    };
    // A waiter with a full socket already has a wake pending, so losing these is harmless and
    // a send must never block the holder.
    if sender.set_nonblocking(true).is_err() {
        return;
    }
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(WAKE_PREFIX) && name.ends_with(WAKE_SUFFIX) {
            let _ = sender.send_to(&[0], entry.path());
        }
    }
}

#[cfg(windows)]
fn wake_waiters(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(signal_dir(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let Some((pid, hash)) = wake_name_parts(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        if let Some(event) = win::event_handle(dir, pid, hash) {
            // SAFETY: the opened event handle is valid; SetEvent never blocks.
            unsafe {
                use std::os::windows::io::AsRawHandle;
                windows_sys::Win32::System::Threading::SetEvent(event.as_raw_handle());
            }
        }
    }
}

/// Remove wake objects left behind by waiters that died without cleaning up.
#[cfg(unix)]
fn sweep_waiters(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(signal_dir(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, _)) = wake_name_parts(&name.to_string_lossy()) else {
            continue;
        };
        if pid > 0
            && UnixDatagram::unbound()
                .and_then(|socket| socket.connect(entry.path()))
                .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(windows)]
fn sweep_waiters(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(signal_dir(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let Some((pid, hash)) = wake_name_parts(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        if win::event_handle(dir, pid, hash).is_none() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn with_alloc<T>(dir: &Path, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let file = open_lock(&dir.join(ALLOC_FILE))?;
    lock(&file)?;
    let result = f();
    unlock(&file);
    result
}

fn prepare_dir(dir: &Path) -> Result<(), String> {
    ensure_private_dir(dir).map_err(|error| {
        format!(
            "{CAPACITY}: cannot create GPU residency directory {}: {error}",
            dir.display()
        )
    })?;
    let meta = std::fs::symlink_metadata(dir);
    let meta = meta.map_err(|error| {
        format!(
            "{CAPACITY}: cannot inspect GPU residency directory {}: {error}",
            dir.display()
        )
    })?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "{CAPACITY}: GPU residency path {} is not a directory",
            dir.display()
        ));
    }
    if !user_owns(&meta) {
        return Err(format!(
            "{CAPACITY}: GPU residency directory {} belongs to another user",
            dir.display()
        ));
    }
    if let Some(fs) = runtime_fs_network(dir) {
        return Err(format!(
            "{CAPACITY}: GPU residency directory {} is on {fs}; flock needs local storage",
            dir.display()
        ));
    }
    sweep_waiters(dir);
    Ok(())
}

fn slot_lock_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("slot-{slot}.lock"))
}

fn state_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("slot-{slot}.state"))
}

fn request_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("slot-{slot}.request"))
}

fn write_state(dir: &Path, state: &SlotState) -> io::Result<()> {
    let bytes = serde_json::to_vec(state)
        .map_err(|error| io::Error::other(format!("could not encode residency state: {error}")))?;
    write_atomic(&state_path(dir, state.slot), &bytes)
}

fn read_state(path: &Path) -> Option<SlotState> {
    let bytes = std::fs::read(path).ok()?;
    let state: SlotState = serde_json::from_slice(&bytes).ok()?;
    (state.format == FORMAT).then_some(state)
}

fn write_request(dir: &Path, request: &ParkRequest) -> Result<(), String> {
    let bytes = serde_json::to_vec(request)
        .map_err(|error| format!("{CAPACITY}: could not encode park request: {error}"))?;
    write_atomic(&request_path(dir, request.slot), &bytes).map_err(|error| {
        format!(
            "{CAPACITY}: cannot write park request in {}: {error}",
            dir.display()
        )
    })
}

fn request_record(dir: &Path, slot: usize) -> Option<ParkRequest> {
    let bytes = std::fs::read(request_path(dir, slot)).ok()?;
    let request: ParkRequest = serde_json::from_slice(&bytes).ok()?;
    (request.format == FORMAT && request.slot == slot).then_some(request)
}

fn read_request(dir: &Path, slot: usize) -> Option<ParkRequest> {
    request_record(dir, slot).filter(|request| request.live(dir))
}

fn remove_own_request(dir: &Path, slot: usize, requester_epoch: &str) {
    if request_record(dir, slot).is_some_and(|request| request.requester_epoch == requester_epoch) {
        let _ = std::fs::remove_file(request_path(dir, slot));
    }
}

/// Remove a request naming this holder's epoch, whoever wrote it.
fn remove_request_for_target(dir: &Path, slot: usize, target_epoch: &str) {
    if request_record(dir, slot).is_some_and(|request| request.target_epoch == target_epoch) {
        let _ = std::fs::remove_file(request_path(dir, slot));
    }
}

fn open_lock(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .owner_only()
        .open(path)
        .map_err(|error| {
            format!(
                "{CAPACITY}: cannot open GPU residency lock {}: {error}",
                path.display()
            )
        })
}

/// Lock `path` if it is free, on the file at the path (a replaced file is retried).
fn try_lock_path(path: &Path) -> Result<Option<File>, String> {
    loop {
        let file = open_lock(path)?;
        match try_lock(&file) {
            Ok(true) => {
                if crate::liveness::locked_at(&file, path) {
                    return Ok(Some(file));
                }
                unlock(&file);
            }
            Ok(false) => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "{CAPACITY}: flock failed on {}: {error}",
                    path.display()
                ));
            }
        }
    }
}

#[cfg(unix)]
fn lock(file: &File) -> Result<(), String> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(format!(
                "{CAPACITY}: residency allocator lock failed: {error}"
            ));
        }
    }
}

#[cfg(windows)]
fn lock(file: &File) -> Result<(), String> {
    crate::liveness::lock_range(file, true, true)
        .map(|_| ())
        .map_err(|error| format!("{CAPACITY}: residency allocator lock failed: {error}"))
}

#[cfg(unix)]
fn try_lock(file: &File) -> io::Result<bool> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(code) if code == libc::EWOULDBLOCK => return Ok(false),
            _ => return Err(error),
        }
    }
}

#[cfg(windows)]
fn try_lock(file: &File) -> io::Result<bool> {
    crate::liveness::lock_range(file, true, false)
}

#[cfg(unix)]
fn unlock(file: &File) {
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

#[cfg(windows)]
fn unlock(file: &File) {
    crate::liveness::unlock_range(file);
}

/// Wall-clock milliseconds, shared across processes (epochs and park-request expiry).
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Strictly increasing within this process, for the LRU idle stamp only: two workers that go
/// idle in the same millisecond still have a total order, and their order does not depend on
/// the slot number.
fn idle_ms() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now_ms().max(last.saturating_add(1));
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(current) => last = current,
        }
    }
}

/// A per-acquisition epoch: pid, wall clock, process-local sequence and urandom stay distinct
/// across a slot's successive owners, so a stale request or signal names no live holder.
fn next_epoch() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut random = [0u8; 8];
    let _ = getrandom::fill(&mut random);
    format!(
        "{}-{:x}-{:x}-{:x}",
        std::process::id(),
        now_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        u64::from_ne_bytes(random)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ba-residency-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A far deadline: the tests prove the wait by the wake they get, never by its expiry.
    fn park() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    /// Read wake datagrams until `check` holds; every wake is a real state change, so no test
    /// sleeps and none depends on a timeout to pass.
    fn signaled(listener: &Waiter, mut check: impl FnMut() -> bool, what: &str) {
        for _ in 0..32 {
            if check() {
                return;
            }
            assert!(
                listener
                    .wait(Duration::from_secs(10))
                    .expect("receive state change"),
                "no wake while waiting for {what}"
            );
        }
        panic!("no wake while waiting for {what}");
    }

    fn request_count(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".request"))
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn limits_come_from_the_protocol_config() {
        let dir = temp("limit");
        assert!(acquire_in(0, &dir, Instant::now()).is_err());
        assert!(acquire_in(MAX_GPU_SESSIONS_CEILING + 1, &dir, Instant::now()).is_err());
    }

    #[test]
    fn three_residents_admit_and_release_by_number() {
        let dir = temp("admit");
        let a = acquire_in(3, &dir, park()).unwrap();
        let b = acquire_in(3, &dir, park()).unwrap();
        let c = acquire_in(3, &dir, park()).unwrap();
        assert_eq!((a.index, b.index, c.index), (1, 2, 3));
        let error = acquire_in(3, &dir, Instant::now()).unwrap_err();
        assert!(error.contains(CAPACITY), "{error}");
        drop(b);
        let again = acquire_in(3, &dir, park()).unwrap();
        assert_eq!(again.index, 2);
        drop((a, c, again));
        assert_eq!(request_count(&dir), 0);
    }

    /// Three idle residents, marked newest-last so the oldest (highest slot) is the LRU pick:
    /// the fourth worker must ask slot 3 first, the fifth slot 2.
    #[test]
    fn the_oldest_idle_holder_parks_first_marked_in_reverse_order() {
        let dir = temp("lru");
        let a = acquire_in(3, &dir, park()).unwrap();
        let b = acquire_in(3, &dir, park()).unwrap();
        let c = acquire_in(3, &dir, park()).unwrap();
        c.idle(true);
        b.idle(true);
        a.idle(true);
        assert!(c.oldest_idle(3) && !a.oldest_idle(3));

        let listener = Waiter::register(&dir, "lru-first").unwrap();
        let fourth = {
            let dir = dir.clone();
            std::thread::spawn(move || acquire_in(3, &dir, park()))
        };
        signaled(&listener, || c.requested(), "slot 3 to be asked to park");
        assert!(
            !a.requested() && !b.requested(),
            "only one request at a time"
        );
        assert_eq!(request_count(&dir), 1);
        drop(c);
        let d = fourth.join().unwrap().unwrap();
        assert_eq!(d.index, 3, "the freed oldest slot is reused");
        assert!(!d.requested(), "a fresh holder is not already asked");

        let listener = Waiter::register(&dir, "lru-second").unwrap();
        let fifth = {
            let dir = dir.clone();
            std::thread::spawn(move || acquire_in(3, &dir, park()))
        };
        signaled(&listener, || b.requested(), "the next oldest to be asked");
        assert!(!a.requested() && !d.requested());
        drop(b);
        let e = fifth.join().unwrap().unwrap();
        assert_eq!(e.index, 2);
        drop((a, d, e));
        assert_eq!(request_count(&dir), 0);
    }

    /// Every resident busy: the caller waits for one to go idle instead of failing at once,
    /// and the park request then arrives without polling.
    #[test]
    fn a_busy_holder_is_waited_for_instead_of_refused() {
        let dir = temp("busy");
        let a = acquire_in(1, &dir, park()).unwrap();
        let listener = Waiter::register(&dir, "busy").unwrap();
        let waiter = {
            let dir = dir.clone();
            std::thread::spawn(move || acquire_in(1, &dir, park()))
        };
        a.idle(true);
        signaled(&listener, || a.requested(), "the busy holder to be asked");
        drop(a);
        assert_eq!(waiter.join().unwrap().unwrap().index, 1);
    }

    /// Two requesters behind one idle-eligible holder share one outstanding request; a decline
    /// wakes both with a capacity error, pins the holder, and only idle eligibility clears it.
    #[test]
    fn two_requesters_share_one_request_and_a_decline_ends_both() {
        let dir = temp("dual");
        let a = acquire_in(1, &dir, park()).unwrap();
        a.idle(true);
        let listener = Waiter::register(&dir, "dual-first").unwrap();
        let first = {
            let dir = dir.clone();
            std::thread::spawn(move || acquire_in(1, &dir, park()))
        };
        signaled(&listener, || a.requested(), "the first request");
        let second = {
            let dir = dir.clone();
            std::thread::spawn(move || acquire_in(1, &dir, park()))
        };
        a.decline();
        assert!(!a.requested());
        assert_eq!(request_count(&dir), 0, "one eviction at a time");
        let first = first.join().unwrap();
        let second = second.join().unwrap();
        for error in [first.unwrap_err(), second.unwrap_err()] {
            assert!(
                error.contains(CAPACITY) && error.contains("pinned"),
                "{error}"
            );
        }

        // Staying busy keeps the pin, so a second attempt fails at once rather than waiting.
        a.idle(false);
        let error = acquire_in(1, &dir, Instant::now()).unwrap_err();
        assert!(error.contains("pinned"), "{error}");

        // Idle eligibility makes the holder parkable again.
        a.idle(true);
        let listener = Waiter::register(&dir, "dual-second").unwrap();
        let third = {
            let dir = dir.clone();
            std::thread::spawn(move || acquire_in(1, &dir, park()))
        };
        signaled(&listener, || a.requested(), "the holder to be asked again");
        drop(a);
        assert_eq!(third.join().unwrap().unwrap().index, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_waiter_cannot_park_a_holder_even_before_it_is_reaped() {
        const CHILD: &str = "BAKU_RESIDENCY_WAITER";
        if let Some(dir) = std::env::var_os(CHILD) {
            let _permit = acquire_in(1, Path::new(&dir), park()).unwrap();
            panic!("holder did not release the slot");
        }
        let dir = temp("dead-waiter");
        let holder = acquire_in(1, &dir, park()).unwrap();
        holder.idle(true);
        let listener = Waiter::register(&dir, "watch").unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, &dir)
            .args([
                "--exact",
                "residency::tests::a_dead_waiter_cannot_park_a_holder_even_before_it_is_reaped",
            ])
            .spawn()
            .unwrap();
        signaled(&listener, || holder.requested(), "wait for a real request");
        let req = request_record(&dir, 1).unwrap();
        assert_eq!(req.requester_pid, child.id());
        child.kill().unwrap();
        let path = waiter_path(&dir, child.id(), &req.requester_epoch);
        // Observe socket teardown independently of the predicate under
        // test, before wait() allows the kernel to recycle the pid.
        let deadline = park();
        while UnixDatagram::unbound().unwrap().connect(&path).is_ok() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let stale = holder.requested();
        child.wait().unwrap();
        assert!(!stale);
        assert_eq!(request_count(&dir), 0);
        assert!(!path.exists());
        assert!(listener.path.exists());
    }

    #[test]
    fn a_killed_worker_releases_its_permit() {
        const CHILD: &str = "BAKU_RESIDENCY_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let _permit = acquire_in(1, Path::new(&root), park()).unwrap();
            println!("permit-held");
            let mut input = String::new();
            std::io::stdin().read_line(&mut input).unwrap();
            return;
        }
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        let root = temp("killed-owner");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .env(CHILD, &root)
            .args([
                "--exact",
                "residency::tests::a_killed_worker_releases_its_permit",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = std::io::BufReader::new(child.stdout.take().unwrap());
        assert!(out.lines().any(|s| s.unwrap().contains("permit-held")));
        assert!(try_lock_path(&slot_lock_path(&root, 1)).unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
        let replacement = acquire_in(1, &root, park()).unwrap();
        assert_eq!(replacement.index, 1);
        drop(replacement);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The kernel drops a dead holder's flock; the next caller takes the stable lock file and
    /// clears the stale state, and a request whose requester is gone is not live.
    #[test]
    fn a_released_slot_clears_stale_state_and_dead_requests() {
        let dir = temp("stale");
        prepare_dir(&dir).unwrap();
        write_state(
            &dir,
            &SlotState {
                format: FORMAT,
                slot: 1,
                epoch: "stale-owner".to_string(),
                pid: std::process::id(),
                idle_ms: now_ms().saturating_sub(60_000),
                eligible: true,
                pinned: false,
            },
        )
        .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let dead_requester = child.id();
        child.wait().unwrap();
        write_request(
            &dir,
            &ParkRequest {
                format: FORMAT,
                slot: 1,
                target_epoch: "stale-owner".to_string(),
                requester_epoch: "stale-requester".to_string(),
                requester_pid: dead_requester,
                at_ms: now_ms(),
            },
        )
        .unwrap();
        assert!(
            read_request(&dir, 1).is_none(),
            "a dead requester is ignored"
        );

        let permit = acquire_in(1, &dir, Instant::now()).unwrap();
        let state = read_state(&state_path(&dir, 1)).unwrap();
        assert_ne!(state.epoch, "stale-owner");
        assert_eq!(state.epoch, permit.epoch);
        assert_eq!(request_count(&dir), 0, "stale park request was removed");
    }

    /// Residency is its own domain, never a render admission lock; the prefix override names it
    /// and is shared by every runtime root.
    #[test]
    fn prefix_names_a_separate_cross_root_domain() {
        let prefix = std::env::temp_dir().join("ba-residency-prefix-test");
        let dir = residency_dir(&prefix);
        let mut expected = prefix.as_os_str().to_owned();
        expected.push("-residency");
        assert_eq!(dir, PathBuf::from(expected));
        assert_ne!(
            dir.join("slot-1.lock"),
            crate::gpu_slot::lock_path(&prefix, 1)
        );

        let dynamic = temp("prefix");
        let permit = Permit::acquire_with_prefix(1, &dynamic).unwrap();
        assert_eq!(permit.path, residency_dir(&dynamic).join("slot-1.lock"));
        drop(permit);
        let _ = std::fs::remove_dir_all(residency_dir(&dynamic));
    }
}
