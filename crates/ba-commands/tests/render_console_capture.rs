//! The console capture test lives in its own test binary on purpose: capturing redirects
//! the process-wide fds 1 and 2 to a scratch file, and in the lib's unit-test binary other tests
//! (and libtest's own progress lines) keep writing to fd 1, interleaving with and
//! overwriting the captured C stdio output. With no other test in this binary nothing
//! else touches those fds, and the test asserts the real capture behaviour.
//!
//! Keep this file to that single test.

use ba_commands::handlers::render_console::run_captured;
use serde_json::json;

/// Whether fd 1 is on the file the `before` duplicate refers to; `before` is closed here.
#[cfg(unix)]
fn same_file(before: libc::c_int) -> bool {
    // SAFETY: fstat on this process's own descriptors, and the duplicate is closed after.
    unsafe {
        let mut now: libc::stat = std::mem::zeroed();
        let mut then: libc::stat = std::mem::zeroed();
        libc::fstat(1, &mut now);
        libc::fstat(before, &mut then);
        libc::close(before);
        now.st_dev == then.st_dev && now.st_ino == then.st_ino
    }
}

/// Whether fd 1 is on the file the `before` duplicate refers to; `before` is closed here.
#[cfg(windows)]
fn same_file(before: libc::c_int) -> bool {
    use windows_sys::Win32::Foundation::CompareObjectHandles;
    // A CRT duplicate names the same Windows kernel object, including for pipes.
    let restored = unsafe {
        CompareObjectHandles(
            libc::get_osfhandle(1) as _,
            libc::get_osfhandle(before) as _,
        ) != 0
    };
    // SAFETY: the duplicate is this process's own descriptor.
    unsafe { libc::close(before) };
    restored
}

/// Write `line` to fd 2 as CLOG does: a raw CRT write, unbuffered.
#[cfg(unix)]
fn clog_stderr(line: &[u8]) {
    // SAFETY: a live slice's pointer and length to this process's own descriptor.
    unsafe {
        libc::write(2, line.as_ptr().cast(), line.len());
    }
}

/// Write `line` to fd 2 as CLOG does: a raw CRT write, unbuffered.
#[cfg(windows)]
fn clog_stderr(line: &[u8]) {
    // SAFETY: as on Unix; the CRT's `_write` takes a 32-bit count.
    unsafe {
        libc::write(2, line.as_ptr().cast(), line.len() as libc::c_uint);
    }
}

#[test]
fn capture_reads_c_stdio_and_restores_the_console() {
    // Inject the failure the way EEVEE does (buffered C printf) plus a CLOG-style
    // stderr line, and check both reach the report while the fds come back.
    let before = unsafe { libc::dup(1) };
    assert!(before >= 0);
    let result = run_captured(|| {
        unsafe {
            libc::printf(
                c"Error: Could not allocate shadow atlas. Most likely out of GPU memory.\n"
                    .as_ptr(),
            );
        }
        let line = b"Error: Shadow buffer full, may result in missing shadows\n";
        clog_stderr(line);
        Ok(json!({"path": "/tmp/x.png", "warnings": []}))
    });
    let err = result.unwrap_err();
    let details = err.details.unwrap();
    assert_eq!(details["gpu_messages"].as_array().unwrap().len(), 1);
    assert_eq!(details["degraded_messages"].as_array().unwrap().len(), 1);
    // fd 1 points at the original target again.
    assert!(same_file(before));
    // The capture file is gone from the scratch dir.
    let prefix = format!("render-console-{}-", std::process::id());
    let left: Vec<_> = std::fs::read_dir(ba_protocol::scratch_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .collect();
    assert!(left.is_empty(), "capture files left behind: {left:?}");
}
