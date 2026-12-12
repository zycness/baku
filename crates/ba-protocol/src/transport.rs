//! Local client <-> daemon transport. The endpoint is a filesystem socket on Unix and
//! Windows (Winsock AF_UNIX, Windows 10 1803+). Keep it in a private local runtime folder:
//! Windows inherits the folder's ACL. No TCP port or address file is involved.

use std::io;
use std::path::Path;

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
#[cfg(windows)]
pub use uds_windows::{UnixListener as Listener, UnixStream as Stream};

pub const KIND: &str = "unix";

/// Capacity of sockaddr_un.sun_path minus the terminating NUL.
pub const MAX_ENDPOINT_PATH_BYTES: usize =
    if cfg!(any(windows, target_os = "linux", target_os = "android")) {
        107
    } else {
        103
    };

pub fn connect(endpoint: &Path) -> io::Result<Stream> {
    #[cfg(windows)]
    check_endpoint(endpoint)?;
    Stream::connect(endpoint)
}

pub fn bind(endpoint: &Path) -> io::Result<Listener> {
    #[cfg(windows)]
    {
        check_endpoint(endpoint)?;
        if endpoint.exists() {
            return Err(io::ErrorKind::AddrInUse.into());
        }
    }
    Listener::bind(endpoint)
}

#[cfg(windows)]
fn check_endpoint(endpoint: &Path) -> io::Result<()> {
    if endpoint
        .to_str()
        .is_none_or(|s| s.is_empty() || s.len() > MAX_ENDPOINT_PATH_BYTES)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "AF_UNIX requires a UTF-8 socket path of 1..={MAX_ENDPOINT_PATH_BYTES} bytes; use a shorter BAKU_RUNTIME_DIR: {}",
                endpoint.display()
            ),
        ));
    }
    Ok(())
}

/// A connected pair of in-process streams (tests, benchmarks).
pub fn pair() -> io::Result<(Stream, Stream)> {
    Stream::pair()
}

/// True when something accepts connections at `endpoint` right now.
pub fn probe(endpoint: &Path) -> bool {
    connect(endpoint).is_ok()
}

/// Remove a stale endpoint. Missing files are fine.
pub fn remove_endpoint(endpoint: &Path) -> io::Result<()> {
    match std::fs::remove_file(endpoint) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Short temporary root for test sockets. macOS's $TMPDIR alone can use half of sun_path.
#[doc(hidden)]
pub fn test_root() -> std::path::PathBuf {
    if cfg!(unix) {
        "/tmp".into()
    } else {
        std::env::temp_dir()
    }
}
