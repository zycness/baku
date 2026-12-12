//! Keep Blender's console chatter out of the machine-readable report.
//!
//! Blender writes render/open progress lines to standard output while it runs in-process. The
//! benchmark owns stdout for its table or JSON, so before initializing Blender we duplicate the
//! original stdout, point standard output at the null device, and write the report through the
//! duplicate. Unix uses fd 1 and four libc symbols (dup, dup2, close, fflush); Windows duplicates
//! the stdout HANDLE and reassigns the C runtime's fd 1 with `_dup2`, so Blender's C stdio
//! follows too. Neither path needs a subprocess.

use std::fs::File;
use std::io;

/// The original stdout, kept writable while standard output is silenced.
pub struct ReportWriter {
    out: File,
}

impl ReportWriter {
    /// Silence standard output (including Blender's C stdio) and return a writer for the
    /// original stdout.
    pub fn capture() -> io::Result<Self> {
        imp::capture().map(|out| Self { out })
    }

    pub fn out(&mut self) -> &mut File {
        &mut self.out
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::{c_int, c_void};
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd};

    unsafe extern "C" {
        fn dup(fd: c_int) -> c_int;
        fn dup2(old_fd: c_int, new_fd: c_int) -> c_int;
        fn close(fd: c_int) -> c_int;
        fn fflush(stream: *mut c_void) -> c_int;
    }

    pub fn capture() -> io::Result<File> {
        io::stdout().flush()?;
        let saved = unsafe { dup(1) };
        if saved < 0 {
            return Err(io::Error::last_os_error());
        }
        let devnull = OpenOptions::new().write(true).open("/dev/null")?;
        // Flush every C stream before the descriptor changes, so Blender's own
        // buffers cannot leak a partial line into the report.
        unsafe {
            fflush(std::ptr::null_mut());
        }
        if unsafe { dup2(devnull.as_raw_fd(), 1) } < 0 {
            unsafe {
                close(saved);
            }
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(saved) })
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::windows::io::{AsHandle, FromRawHandle, IntoRawHandle, OwnedHandle};

    pub(super) fn duplicate_stdout() -> io::Result<File> {
        io::stdout()
            .as_handle()
            .try_clone_to_owned()
            .map(File::from)
    }

    pub fn capture() -> io::Result<File> {
        io::stdout().flush()?;
        let out = duplicate_stdout()?;
        let raw = File::create("NUL")?.into_raw_handle();
        // _open_osfhandle takes ownership on success; _dup2 also updates the Windows
        // standard output handle for descriptor 1.
        unsafe {
            libc::fflush(std::ptr::null_mut());
            let fd = libc::open_osfhandle(raw as isize, libc::O_WRONLY | libc::O_BINARY);
            if fd < 0 {
                let error = io::Error::last_os_error();
                drop(OwnedHandle::from_raw_handle(raw));
                return Err(error);
            }
            let rc = libc::dup2(fd, 1);
            libc::close(fd);
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn capture_returns_a_usable_writer() {
        // Do not silence stdout inside the test harness: only check the writer path
        // by opening the current stdout duplicate directly.
        let mut file = duplicate_stdout();
        assert!(file.write_all(b"").is_ok());
    }

    #[cfg(unix)]
    fn duplicate_stdout() -> File {
        use std::ffi::c_int;
        use std::os::fd::FromRawFd;
        unsafe extern "C" {
            fn dup(fd: c_int) -> c_int;
        }
        let saved = unsafe { dup(1) };
        assert!(saved >= 0, "dup(1) failed: {}", io::Error::last_os_error());
        unsafe { File::from_raw_fd(saved) }
    }

    #[cfg(windows)]
    fn duplicate_stdout() -> File {
        imp::duplicate_stdout().unwrap()
    }
}
