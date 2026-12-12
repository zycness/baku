//! Console capture for render commands.
//!
//! Blender reports GPU allocation failures and EEVEE render errors only on the console: the
//! Vulkan backend logs failed buffer allocations with CLOG on stderr, and EEVEE prints its info
//! text ("Error: Could not allocate shadow atlas. Most likely out of GPU memory.", "Error: Shadow
//! buffer full ...") with printf on stdout, keeping only a generic message in the render result
//! that the shim never reads. Such a render still returns success with a wrong image (missing
//! lights, shadows or geometry). Render handlers therefore run with fds 1 and 2 redirected to an
//! unlinked scratch file (Unix and Windows: Blender writes through the C runtime on both);
//! afterwards the text is copied to the daemon log unchanged and the known
//! lines become result warnings, or a BLENDER_ERROR when GPU memory ran out. A render that failed
//! because the GPU ran out of memory (Cycles: "Out of memory in CUDA queue enqueue ...") gets the
//! same out-of-memory hint and details instead of the generic BLENDER_ERROR hint.

use ba_protocol::platform::OwnerOnly;
use ba_protocol::{CommandError, ErrorCode};
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};

/// Lines that mean an allocation failed, so the frame is certainly incomplete.
const OUT_OF_MEMORY_MARKERS: &[&str] = &[
    "out of GPU memory",
    "out of memory issue",
    "VK_ERROR_OUT_OF_DEVICE_MEMORY",
    "VK_ERROR_OUT_OF_HOST_MEMORY",
    "VK_ERROR_DEVICE_LOST",
    "Unable to allocate",
    "Could not allocate",
    "could not be allocated",
    "allocation failed",
    "texture could not be created",
    "Not enough memory",
    "Out of memory",
];

/// EEVEE errors that degrade the frame without an allocation failure.
const DEGRADED_MARKERS: &[&str] = &[
    "Shadow buffer full",
    "Too many shadow updates",
    "Reached max shadow updates",
    "Too many lights",
    "Too many AOVs",
    "Too many irradiance grids",
    "Malformed irradiance grid data",
];

/// At most this many distinct console lines are reported per call.
const MAX_MESSAGES: usize = 20;

const OUT_OF_MEMORY_HINT: &str = "The GPU ran out of memory during the render, so lights, shadows or geometry may be missing. Wait for other GPU jobs to finish or lower resolution, samples, shadow resolution or volume quality, then render again. Do not use this image.";

const FAILED_OUT_OF_MEMORY_HINT: &str = "The GPU ran out of memory (details.free_vram_mib; other processes count). Wait for other GPU jobs to finish, lower resolution or samples, or render Cycles on the CPU (<engine> device CPU or config.cycles_device CPU).";

/// A failed render's message names a memory failure (Cycles also says "Error: out of memory"
/// or "System is out of GPU memory").
fn is_out_of_memory(text: &str) -> bool {
    OUT_OF_MEMORY_MARKERS.iter().any(|m| text.contains(m))
        || text.to_ascii_lowercase().contains("out of memory")
}

/// A render that failed because the GPU ran out of memory: the specific hint, the console
/// lines and the card's current memory replace the generic BLENDER_ERROR hint.
fn failed_out_of_memory(error: CommandError, report: &ConsoleReport) -> CommandError {
    let mut details = match error.details.clone() {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    if error.code != ErrorCode::BlenderError
        || details.contains_key("gpu_out_of_memory")
        || !(is_out_of_memory(&error.message) || !report.out_of_memory.is_empty())
    {
        return error;
    }
    let memory = ba_supervisor::vram::query_gpu_memory();
    details.insert("gpu_out_of_memory".into(), json!(true));
    details.insert("gpu_messages".into(), json!(report.out_of_memory));
    details.insert("free_vram_mib".into(), json!(memory.map(|m| m.free_mib)));
    details.insert("total_vram_mib".into(), json!(memory.map(|m| m.total_mib)));
    CommandError {
        fix_hint: Some(FAILED_OUT_OF_MEMORY_HINT.into()),
        details: Some(Value::Object(details)),
        ..error
    }
}

/// GPU / EEVEE problems found in the console output of one render command.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ConsoleReport {
    pub out_of_memory: Vec<String>,
    pub degraded: Vec<String>,
}

impl ConsoleReport {
    fn is_empty(&self) -> bool {
        self.out_of_memory.is_empty() && self.degraded.is_empty()
    }
}

/// Pick the GPU allocation and EEVEE error lines out of captured console text.
pub(crate) fn scan(text: &str) -> ConsoleReport {
    let mut report = ConsoleReport::default();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let bucket = if OUT_OF_MEMORY_MARKERS.iter().any(|m| line.contains(m)) {
            &mut report.out_of_memory
        } else if DEGRADED_MARKERS.iter().any(|m| line.contains(m)) {
            &mut report.degraded
        } else {
            continue;
        };
        if bucket.len() < MAX_MESSAGES && !bucket.iter().any(|seen| seen == line) {
            bucket.push(line.to_string());
        }
    }
    report
}

/// Merge a console report into a render result: degraded lines become warnings, allocation
/// failures turn a success into a BLENDER_ERROR that still carries the result in details.
pub(crate) fn apply(
    result: Result<Value, CommandError>,
    report: ConsoleReport,
) -> Result<Value, CommandError> {
    let result = result.map_err(|error| failed_out_of_memory(error, &report));
    if report.is_empty() {
        return result;
    }
    let mut out = result?;
    let mut lines: Vec<String> = report
        .out_of_memory
        .iter()
        .chain(&report.degraded)
        .map(|line| format!("Blender reported during the render: {line}"))
        .collect();
    if let Some(Value::Array(existing)) = out.get_mut("warnings") {
        existing.extend(lines.drain(..).map(Value::String));
    } else if let Some(obj) = out.as_object_mut() {
        obj.insert("warnings".into(), json!(lines));
    }
    if report.out_of_memory.is_empty() {
        return Ok(out);
    }
    Err(CommandError::new(
        ErrorCode::BlenderError,
        format!(
            "GPU memory allocation failed during the render; the image is likely wrong: {}",
            report.out_of_memory[0]
        ),
    )
    .with_hint(OUT_OF_MEMORY_HINT)
    .with_details(json!({
        "gpu_out_of_memory": true,
        "gpu_messages": report.out_of_memory,
        "degraded_messages": report.degraded,
        "result": out,
    })))
}

/// Run a render handler with the console captured, then report what Blender printed.
///
/// Public so `tests/render_console_capture.rs`, its own test binary, can exercise the fd
/// redirection in isolation: it redirects the process-wide fds 1 and 2.
pub fn run_captured(
    f: impl FnOnce() -> Result<Value, CommandError>,
) -> Result<Value, CommandError> {
    let capture = Capture::start();
    let result = f();
    let text = capture.map(Capture::finish).unwrap_or_default();
    apply(result, scan(&text))
}

/// fds 1 and 2 pointed at a scratch file; restored on finish or drop.
///
/// Blender writes its console text through the C runtime, so the capture is at the CRT's fds 1
/// and 2: `dup`/`dup2` on Unix, `_dup`/`_dup2` on Windows (both reached through libc).
#[cfg(unix)]
struct Capture {
    file: File,
    saved: [libc::c_int; 2],
}

#[cfg(windows)]
struct Capture {
    /// The scratch file as a CRT descriptor, kept for reading the text back.
    fd: libc::c_int,
    saved: [libc::c_int; 2],
}

/// A read-write file in the scratch folder ([`ba_protocol::scratch_dir`]), unlinked as soon as it
/// is open, so nothing is left behind whatever happens to the daemon.
fn scratch_file() -> std::io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = ba_protocol::scratch_dir();
    std::fs::create_dir_all(&dir)?;
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("render-console-{}-{n}", std::process::id()));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .owner_only()
        .open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

#[cfg(unix)]
impl Capture {
    fn start() -> Option<Self> {
        flush_all();
        let mut capture = Self {
            file: scratch_file().ok()?,
            saved: [-1, -1],
        };
        for (slot, target) in [1, 2].into_iter().enumerate() {
            let saved = unsafe { libc::dup(target) };
            if saved < 0 {
                return None;
            }
            capture.saved[slot] = saved;
            if unsafe { libc::dup2(capture.file.as_raw_fd(), target) } < 0 {
                return None;
            }
        }
        Some(capture)
    }

    /// Restore the console, copy the captured text to it (the daemon log) and return it.
    fn finish(mut self) -> String {
        restore(&mut self.saved);
        let mut bytes = Vec::new();
        if self.file.seek(SeekFrom::Start(0)).is_ok() {
            let _ = self.file.read_to_end(&mut bytes);
        }
        copy_to_console(&bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(windows)]
impl Capture {
    fn start() -> Option<Self> {
        use std::os::windows::io::{FromRawHandle, IntoRawHandle};
        flush_all();
        let raw = scratch_file().ok()?.into_raw_handle();
        // The CRT owns the handle from here; it closes it with the descriptor.
        let fd =
            unsafe { libc::open_osfhandle(raw as libc::intptr_t, libc::O_RDWR | libc::O_BINARY) };
        if fd < 0 {
            // The CRT did not take it: closing the raw handle is still ours.
            unsafe { drop(std::os::windows::io::OwnedHandle::from_raw_handle(raw)) };
            return None;
        }
        let mut capture = Self {
            fd,
            saved: [-1, -1],
        };
        for (slot, target) in [1, 2].into_iter().enumerate() {
            let saved = unsafe { libc::dup(target) };
            if saved < 0 {
                return None;
            }
            capture.saved[slot] = saved;
            if unsafe { libc::dup2(capture.fd, target) } < 0 {
                return None;
            }
        }
        Some(capture)
    }

    /// Restore the console, copy the captured text to it (the daemon log) and return it.
    fn finish(mut self) -> String {
        restore(&mut self.saved);
        let mut bytes = Vec::new();
        if unsafe { libc::lseek64(self.fd, 0, libc::SEEK_SET) } >= 0 {
            let mut chunk = [0u8; 8192];
            loop {
                let read = unsafe {
                    libc::read(
                        self.fd,
                        chunk.as_mut_ptr().cast(),
                        chunk.len() as libc::c_uint,
                    )
                };
                if read <= 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..read as usize]);
            }
        }
        copy_to_console(&bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Put fds 1 and 2 back and close the descriptors saved for them.
fn restore(saved: &mut [libc::c_int; 2]) {
    flush_all();
    for (slot, target) in [1, 2].into_iter().enumerate() {
        let saved = std::mem::replace(&mut saved[slot], -1);
        if saved >= 0 {
            unsafe {
                libc::dup2(saved, target);
                libc::close(saved);
            }
        }
    }
}

/// The captured text goes to the console (the daemon's stderr) unchanged, as Blender wrote it.
fn copy_to_console(bytes: &[u8]) {
    let mut stderr = std::io::stderr();
    let _ = stderr.write_all(bytes);
    let _ = stderr.flush();
}

#[cfg(unix)]
impl Drop for Capture {
    fn drop(&mut self) {
        restore(&mut self.saved);
    }
}

#[cfg(windows)]
impl Drop for Capture {
    fn drop(&mut self) {
        restore(&mut self.saved);
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
            self.fd = -1;
        }
    }
}

/// Flush Rust's and C's stdio buffers so nothing crosses the redirection boundary.
fn flush_all() {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe {
        libc::fflush(std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EEVEE_SHADOW_OOM: &str = "Fra:263 Mem:812.00M | Rendering 24 / 24 samples\n\
        Error: Could not allocate shadow atlas. Most likely out of GPU memory.\n\
        Error: Shadow buffer full, may result in missing shadows and lower performance. (4096 / 4096)\n";

    #[test]
    fn scan_splits_allocation_failures_from_degraded_frames() {
        let report = scan(&format!(
            "{EEVEE_SHADOW_OOM}ERROR (gpu.vulkan): Unable to allocate uniform buffer [x]. Most likely an out of memory issue.\n\
             Error: Could not allocate shadow atlas. Most likely out of GPU memory.\n"
        ));
        assert_eq!(
            report.out_of_memory,
            vec![
                "Error: Could not allocate shadow atlas. Most likely out of GPU memory.",
                "ERROR (gpu.vulkan): Unable to allocate uniform buffer [x]. Most likely an out of memory issue.",
            ]
        );
        assert_eq!(report.degraded.len(), 1);
        assert!(report.degraded[0].starts_with("Error: Shadow buffer full"));
        assert!(scan("Fra:1 Saved: '/tmp/a.png'\nRendered 24 samples\n").is_empty());
    }

    #[test]
    fn out_of_memory_turns_success_into_error_with_result() {
        let ok = Ok(json!({"path": "/tmp/f.png", "warnings": []}));
        let err = apply(ok, scan(EEVEE_SHADOW_OOM)).unwrap_err();
        assert_eq!(err.code, ErrorCode::BlenderError);
        assert!(err.message.contains("shadow atlas"), "{}", err.message);
        let details = err.details.unwrap();
        assert_eq!(details["gpu_out_of_memory"], true);
        assert_eq!(details["result"]["path"], "/tmp/f.png");
        assert_eq!(details["result"]["warnings"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn failed_gpu_out_of_memory_gets_a_specific_hint() {
        let failed = Err(CommandError::new(
            ErrorCode::BlenderError,
            "Error: Out of memory in CUDA queue enqueue (integrator_shade_surface)\n",
        ));
        let err = apply(failed, ConsoleReport::default()).unwrap_err();
        assert_eq!(err.code, ErrorCode::BlenderError);
        let hint = err.fix_hint.unwrap();
        assert!(hint.contains("lower resolution or samples"), "{hint}");
        assert!(hint.contains("config.cycles_device CPU"), "{hint}");
        let details = err.details.unwrap();
        assert_eq!(details["gpu_out_of_memory"], true);
        assert!(details.get("free_vram_mib").is_some(), "{details}");
        let lower = apply(
            Err(CommandError::new(
                ErrorCode::BlenderError,
                "Error: out of memory",
            )),
            ConsoleReport::default(),
        )
        .unwrap_err();
        assert!(
            lower
                .fix_hint
                .unwrap()
                .contains("lower resolution or samples")
        );

        // Other failures and already-classified ones keep their hint.
        let other = apply(
            Err(CommandError::new(ErrorCode::BlenderError, "No camera")),
            ConsoleReport::default(),
        )
        .unwrap_err();
        assert!(other.fix_hint.is_none());
        let forwarded = CommandError::new(ErrorCode::BlenderError, "Out of memory")
            .with_hint("worker hint")
            .with_details(json!({"gpu_out_of_memory": true, "worker": 1}));
        let kept = apply(Err(forwarded), ConsoleReport::default()).unwrap_err();
        assert_eq!(kept.fix_hint.as_deref(), Some("worker hint"));
    }

    #[test]
    fn degraded_lines_become_warnings() {
        let ok = Ok(json!({"path": "/tmp/f.png"}));
        let out = apply(ok, scan("Error: Too many lights in the scene.\n")).unwrap();
        assert_eq!(
            out["warnings"],
            json!(["Blender reported during the render: Error: Too many lights in the scene."])
        );
        let clean = apply(Ok(json!({"a": 1})), scan("nothing\n")).unwrap();
        assert_eq!(clean, json!({"a": 1}));
    }
}
