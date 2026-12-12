//! Small owner-only files published by the supervisor and its workers.
use ba_protocol::platform::{OwnerOnly, replace_file};
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
pub const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

pub fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(unix)]
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    let file = File::open(dir)?;
    match file.sync_all() {
        // Some local filesystems do not implement fsync for directories.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP)) => Ok(()),
        result => result,
    }
}

/// Windows has no portable directory fsync; NTFS journals the rename itself.
#[cfg(not(unix))]
pub fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The caller establishes the parent directory and holds any serialization
/// lock. Never truncate a file in place, or change a user's directory mode.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    publish(path, bytes)?;
    sync_dir(parent(path))
}

/// Rename is the visibility boundary. Callers that cannot roll back after
/// publication must handle the containing directory sync separately.
pub(crate) fn publish(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = parent(path);
    let (tmp, mut file) = loop {
        let tmp = dir.join(format!(
            ".ba-write-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .owner_only()
            .open(&tmp)
        {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let publish = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| replace_file(&tmp, path));
    if let Err(error) = publish {
        if let Err(cleanup) = fs::remove_file(&tmp) {
            return Err(io::Error::new(
                error.kind(),
                format!("{error}; removing {}: {cleanup}", tmp.display()),
            ));
        }
        return Err(error);
    }
    Ok(())
}

pub fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => sync_dir(parent(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
