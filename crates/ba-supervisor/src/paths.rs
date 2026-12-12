//! Runtime directory resolution, session-id validation and short socket paths.

use crate::error::{Result, SupervisorError};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Maximum session identifier length, matching the Python M1 contract.
pub const SESSION_ID_MAX_LEN: usize = 64;

/// Keep the existing Unix cutoff: changing it changes the names of live session sockets.
pub const MAX_SOCKET_PATH_BYTES: usize = if cfg!(windows) {
    ba_protocol::transport::MAX_ENDPOINT_PATH_BYTES
} else {
    100
};

/// Resolve the runtime root: an explicit argument used exactly as given, else
/// `ba_protocol::platform::runtime_dir` (BAKU_RUNTIME_DIR, else `~/.baku`).
/// Session liveness needs a local filesystem: [`runtime_fs_network`] reports one that is not.
pub fn resolve_runtime_root(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return absolutize(path.to_path_buf());
    }
    ba_protocol::platform::runtime_dir()
}

fn absolutize(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// The network filesystem `dir` is on (`nfs`, `smbfs`, ...), or None for a local one. Session
/// liveness is a lock on a file in the runtime root; on a network filesystem that lock is emulated
/// by the server's lock manager, so ba reports it (daemon log, session.info, daemon status).
#[cfg(unix)]
pub fn runtime_fs_network(dir: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: statfs(2) into a zeroed struct we own.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut fs) } != 0 {
        return None;
    }
    network_fs_name(&fs)
}

/// Windows has no network filesystem whose lock semantics ba needs to report: `LockFileEx` on a
/// redirected folder either works or fails, and the caller reads that error.
#[cfg(not(unix))]
pub fn runtime_fs_network(_dir: &Path) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn network_fs_name(fs: &libc::statfs) -> Option<String> {
    // Magic numbers from linux/magic.h and the filesystems' sources. f_type's width differs
    // between Linux targets (i64 here, i32 on some 32-bit ones).
    #[allow(clippy::unnecessary_cast)]
    let name = match fs.f_type as i64 {
        0x6969 => "nfs",
        0x517b => "smb",
        0xff53_4d42 => "cifs",
        0xfe53_4d42 => "smb2",
        0x0102_1997 => "9p",
        0x00c3_6400 => "ceph",
        0x5346_414f => "afs",
        0x0bd0_0bd0 => "lustre",
        0x4750_4653 => "gpfs",
        0x6573_5546 => "fuse",
        _ => return None,
    };
    Some(name.to_string())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn network_fs_name(fs: &libc::statfs) -> Option<String> {
    // SAFETY: f_fstypename is a NUL-terminated C string inside the struct.
    let name = unsafe { std::ffi::CStr::from_ptr(fs.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    matches!(
        name.as_str(),
        "nfs" | "smbfs" | "afpfs" | "webdav" | "cifs" | "macfuse" | "osxfuse"
    )
    .then_some(name)
}

/// Effective user id, used for per-user runtime and socket directories. Windows has no numeric
/// uid that callers compare; 0 is what the per-user folders stand for there.
#[cfg(unix)]
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid(2) takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
pub fn effective_uid() -> u32 {
    0
}

/// Validate a session identifier before it becomes a filename.
pub fn validate_session_id(session_id: &str) -> Result<()> {
    let valid_len = !session_id.is_empty() && session_id.len() <= SESSION_ID_MAX_LEN;
    let mut chars = session_id.chars();
    let valid_first = chars
        .next()
        .map(|c| c.is_ascii_alphanumeric())
        .unwrap_or(false);
    let valid_rest = session_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid_len && valid_first && valid_rest {
        Ok(())
    } else {
        Err(SupervisorError::InvalidSessionId {
            session_id: session_id.to_string(),
        })
    }
}

/// Default GPU slot lock prefix (`~/.baku/gpu-slot`, files `gpu-slot-<n>.lock`): one
/// fixed per-user location in the home runtime folder, whatever BAKU_RUNTIME_DIR says,
/// because the GPU belongs to the machine: every daemon of the user, and every script that takes
/// a slot by path, shares these. Nothing age-cleans it (unlike /tmp). Set config.gpu_slot_prefix
/// to share slots with other users.
pub fn default_gpu_slot_prefix() -> PathBuf {
    let base = ba_protocol::platform::home_dir().unwrap_or_else(|| {
        // Without a home, a relative "~/.baku" is no use; the temp dir is writable on every OS.
        #[cfg(windows)]
        {
            std::env::temp_dir()
        }
        #[cfg(not(windows))]
        {
            PathBuf::from("/")
        }
    });
    base.join(".baku").join("gpu-slot")
}

/// The GPU slot lock prefix `config` gives: config.gpu_slot_prefix (`~` expanded), else
/// [`default_gpu_slot_prefix`].
pub fn gpu_slot_prefix(config: &ba_protocol::BaConfig) -> PathBuf {
    match &config.gpu_slot_prefix {
        Some(path) => ba_protocol::platform::expand_home(&path.to_string_lossy()),
        None => default_gpu_slot_prefix(),
    }
}

/// The session's socket: `<root>/sockets/<id>.sock`, or `<root>/s/<hash>.sock` when
/// that exceeds the socket path limit. Reject a root too long even for the hash before spawn.
pub fn socket_path_for(root: &Path, session_id: &str) -> PathBuf {
    let candidate = root.join("sockets").join(format!("{session_id}.sock"));
    if path_bytes_len(&candidate) <= MAX_SOCKET_PATH_BYTES {
        return candidate;
    }
    let mut key = Vec::new();
    key.extend_from_slice(root.as_os_str().as_encoded_bytes());
    key.push(0);
    key.extend_from_slice(session_id.as_bytes());
    root.join("s").join(format!("{:016x}.sock", fnv1a64(&key)))
}

/// Refuse a socket path the platform's transport cannot bind, with the length, the limit and the
/// runtime folder to shorten. `SessionManager::socket_path` calls this before every start.
pub fn check_socket_path(path: &Path, runtime_root: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        // Winsock copies the path into sun_path as UTF-8; a lossy string is not what it binds.
        if path.to_str().is_none() {
            return Err(SupervisorError::InvalidArgument(format!(
                "the socket path {} is not valid UTF-8, which Windows AF_UNIX requires; set BAKU_RUNTIME_DIR to a UTF-8 folder",
                path.display()
            )));
        }
    }
    let bytes = path_bytes_len(path);
    if bytes > MAX_SOCKET_PATH_BYTES {
        return Err(SupervisorError::InvalidArgument(format!(
            "the socket path {} is {bytes} bytes, over the {MAX_SOCKET_PATH_BYTES}-byte local socket path limit: the runtime folder {} is too long; set BAKU_RUNTIME_DIR to a shorter folder",
            path.display(),
            runtime_root.display()
        )));
    }
    Ok(())
}

fn path_bytes_len(path: &Path) -> usize {
    path.as_os_str().as_encoded_bytes().len()
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Create a directory owned by the current user: mode 0700 on Unix; on Windows the folder inherits
/// the ACL of its parent (the per-user runtime folder), where the default grants the user, SYSTEM
/// and Administrators only.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists but is not a directory", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != effective_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} belongs to another user", path.display()),
            ));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// A path as text to show and store: on Windows, without the `\\?\` prefix
/// `canonicalize` adds, which is not a path users type or other tools accept.
pub(crate) fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    #[cfg(windows)]
    {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    text
}

/// Read the final limit bytes a log file got after offset `from`, lossily decoded for error
/// messages.
pub(crate) fn tail_file(path: &Path, from: u64, limit: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let from = usize::try_from(from).unwrap_or(usize::MAX).min(bytes.len());
    let start = bytes.len().saturating_sub(limit).max(from);
    String::from_utf8_lossy(&bytes[start..]).trim().to_string()
}

/// Build an OsString argument vector for tests and embedding callers.
pub fn os_args<I, S>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    args.into_iter().map(Into::into).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_folders_are_not_reported_as_network_filesystems() {
        for dir in [std::env::temp_dir(), std::env::current_dir().unwrap()] {
            assert_eq!(runtime_fs_network(&dir), None, "{}", dir.display());
        }
        #[cfg(target_os = "linux")]
        assert_eq!(runtime_fs_network(Path::new("/dev/shm")), None);
    }

    #[test]
    fn a_long_session_name_gets_a_hashed_socket_that_fits() {
        // A root whose hashed socket fits but whose plain socket (with 64 bytes of session id)
        // does not: 30 bytes below the limit leaves room for the hashed name's 24.
        let base = std::env::temp_dir();
        let base_len = path_bytes_len(&base);
        let target = MAX_SOCKET_PATH_BYTES - 30;
        if base_len + 1 >= target {
            return; // this temp dir is already too long to exercise the fallback
        }
        let root = base.join("x".repeat(target - base_len - 1));
        let session_id = "a".repeat(SESSION_ID_MAX_LEN);
        let plain = root.join("sockets").join(format!("{session_id}.sock"));
        assert!(path_bytes_len(&plain) > MAX_SOCKET_PATH_BYTES);
        let path = socket_path_for(&root, &session_id);
        assert_eq!(path.parent(), Some(root.join("s").as_path()));
        assert!(
            path_bytes_len(&path) <= MAX_SOCKET_PATH_BYTES,
            "{} is {} bytes",
            path.display(),
            path_bytes_len(&path)
        );
        assert_eq!(path, socket_path_for(&root, &session_id));
        assert_ne!(path, socket_path_for(&root, "other"));
        assert!(check_socket_path(&path, &root).is_ok());
    }

    #[test]
    fn a_runtime_root_too_long_for_any_socket_is_refused_with_its_limit() {
        let root = std::env::temp_dir().join("x".repeat(90));
        let path = socket_path_for(&root, "default");
        assert_eq!(path.parent(), Some(root.join("s").as_path()));
        let error = check_socket_path(&path, &root).unwrap_err().to_string();
        assert!(
            error.contains(&MAX_SOCKET_PATH_BYTES.to_string()),
            "{error}"
        );
        assert!(error.contains("BAKU_RUNTIME_DIR"), "{error}");
    }

    #[test]
    fn the_default_socket_path_fits() {
        let root = std::env::temp_dir().join("ba");
        let path = socket_path_for(&root, "default");
        assert!(check_socket_path(&path, &root).is_ok());
        assert_eq!(path, root.join("sockets").join("default.sock"));
    }

    /// The Windows default runtime folder (`%USERPROFILE%\.baku`) and the longest account name
    /// Windows allows (20 characters) still leave a session socket inside the 107-byte limit.
    #[cfg(windows)]
    #[test]
    fn the_windows_default_runtime_folder_holds_a_session_socket() {
        let root = PathBuf::from(format!(r"C:\Users\{}\.baku", "a".repeat(20)));
        for session_id in ["default", "a", "shots-2026-12-12"] {
            let path = socket_path_for(&root, session_id);
            assert_eq!(
                path,
                root.join("sockets").join(format!("{session_id}.sock"))
            );
            assert!(
                check_socket_path(&path, &root).is_ok(),
                "{} is {} bytes",
                path.display(),
                path_bytes_len(&path)
            );
        }
        assert_eq!(MAX_SOCKET_PATH_BYTES, 107);
    }
}
