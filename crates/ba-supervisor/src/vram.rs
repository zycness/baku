//! VRAM readings: free VRAM for GPU admission (config.gpu_min_free_mib) and the checks for GPU
//! worker pools.
//!
//! Before a session spawns more GPU workers it compares the card's free VRAM with a
//! per-worker estimate and starts only as many as fit, so a shared card never runs out
//! of memory because of the pool.
//!
//! Readings go through a [`GpuMemoryBackend`]. The only backend today is NVML, NVIDIA's
//! management library (`libnvidia-ml.so.1` on Unix, `nvml.dll` in System32 on Windows, installed
//! with the driver), loaded once per process with dlopen / LoadLibrary: no build-time dependency,
//! no helper process per reading. Where it cannot be loaded or initialised (AMD, a machine whose
//! only GPU is an integrated Intel UHD, Apple, no driver) the backend is `None`: readings are
//! unknown and callers say so instead of guessing, and every check that needs a reading is
//! skipped rather than estimated (GPU admission admits on the slot queue alone and reports
//! [`crate::gpu_slot::VramCheck::Unknown`]). A new backend needs card memory (total/used/free)
//! and, for the per-worker estimate, per-process usage.

use std::collections::HashMap;
use std::ffi::{c_int, c_uint, c_ulonglong, c_void};
use std::sync::OnceLock;

/// Environment variable that turns VRAM readings off: `none` (tests of the unknown path).
pub const ENV_GPU_MEMORY_PROBE: &str = "BAKU_GPU_MEMORY_PROBE";

/// Where GPU memory readings come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuMemoryBackend {
    /// NVML (NVIDIA driver present and its library loads): card memory and per-process usage.
    Nvml,
    /// No supported probe on this machine: every reading is unknown.
    None,
}

impl GpuMemoryBackend {
    pub fn name(self) -> &'static str {
        match self {
            Self::Nvml => "nvml",
            Self::None => "none",
        }
    }
}

/// The backend for this machine, chosen once per process.
pub fn backend() -> GpuMemoryBackend {
    if nvml().is_some() {
        GpuMemoryBackend::Nvml
    } else {
        GpuMemoryBackend::None
    }
}

type Device = *mut c_void;
type Ret = c_int;

/// `nvmlMemory_t`.
#[repr(C)]
#[derive(Default)]
struct Memory {
    total: c_ulonglong,
    free: c_ulonglong,
    used: c_ulonglong,
}

/// `nvmlProcessInfo_t` (the v2/v3 layout of the `_v3` process queries).
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ProcessInfo {
    pid: c_uint,
    used_gpu_memory: c_ulonglong,
    gpu_instance_id: c_uint,
    compute_instance_id: c_uint,
}

const NVML_SUCCESS: Ret = 0;
const NVML_ERROR_INSUFFICIENT_SIZE: Ret = 7;
/// `NVML_VALUE_NOT_AVAILABLE`: a process whose usage the driver does not report.
const NOT_AVAILABLE: c_ulonglong = c_ulonglong::MAX;
const MIB: c_ulonglong = 1024 * 1024;

type ProcessQuery = unsafe extern "C" fn(Device, *mut c_uint, *mut ProcessInfo) -> Ret;

/// The NVML entry points ba uses, resolved once.
struct Nvml {
    device_count: unsafe extern "C" fn(*mut c_uint) -> Ret,
    device_by_index: unsafe extern "C" fn(c_uint, *mut Device) -> Ret,
    memory_info: unsafe extern "C" fn(Device, *mut Memory) -> Ret,
    graphics_processes: Option<ProcessQuery>,
    compute_processes: Option<ProcessQuery>,
}

// SAFETY: NVML is thread-safe; the struct holds only function pointers into the loaded library,
// which is never unloaded.
unsafe impl Send for Nvml {}
unsafe impl Sync for Nvml {}

fn load_nvml() -> Option<Nvml> {
    #[cfg(windows)]
    unsafe fn symbol<T: Copy>(lib: *mut c_void, name: &[u8]) -> Option<T> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
        let ptr = unsafe { GetProcAddress(lib, name.as_ptr()) }?;
        // SAFETY: T is the function pointer type of the named symbol.
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
    #[cfg(unix)]
    unsafe fn symbol<T: Copy>(lib: *mut c_void, name: &[u8]) -> Option<T> {
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr() as *const std::ffi::c_char) };
        // SAFETY: T is the function pointer type of the named symbol.
        (!ptr.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
    }
    // The driver's library; never unloaded (a reading may run on any thread at any time).
    #[cfg(windows)]
    let lib = {
        use windows_sys::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        let handle = unsafe {
            LoadLibraryExW(
                windows_sys::w!("nvml.dll"),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if handle.is_null() {
            return None;
        }
        handle
    };
    #[cfg(unix)]
    let lib = [&b"libnvidia-ml.so.1\0"[..], &b"libnvidia-ml.so\0"[..]]
        .into_iter()
        .map(|name| unsafe {
            libc::dlopen(
                name.as_ptr() as *const std::ffi::c_char,
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        })
        .find(|lib| !lib.is_null())?;
    unsafe {
        let init: unsafe extern "C" fn() -> Ret = symbol(lib, b"nvmlInit_v2\0")?;
        if init() != NVML_SUCCESS {
            return None;
        }
        Some(Nvml {
            device_count: symbol(lib, b"nvmlDeviceGetCount_v2\0")?,
            device_by_index: symbol(lib, b"nvmlDeviceGetHandleByIndex_v2\0")?,
            memory_info: symbol(lib, b"nvmlDeviceGetMemoryInfo\0")?,
            graphics_processes: symbol(lib, b"nvmlDeviceGetGraphicsRunningProcesses_v3\0"),
            compute_processes: symbol(lib, b"nvmlDeviceGetComputeRunningProcesses_v3\0"),
        })
    }
}

/// NVML, loaded and initialised on first use; None when unavailable or turned off with
/// BAKU_GPU_MEMORY_PROBE=none. Nothing is loaded on a machine without an NVIDIA driver.
fn nvml() -> Option<&'static Nvml> {
    static NVML: OnceLock<Option<Nvml>> = OnceLock::new();
    NVML.get_or_init(|| {
        let wanted = std::env::var(ENV_GPU_MEMORY_PROBE).ok();
        match wanted.as_deref().map(str::trim) {
            Some("none") => None,
            _ if ba_protocol::platform::nvidia_driver_present() => load_nvml(),
            _ => None,
        }
    })
    .as_ref()
}

fn device(nvml: &Nvml, index: c_uint) -> Option<Device> {
    let mut handle: Device = std::ptr::null_mut();
    (unsafe { (nvml.device_by_index)(index, &mut handle) } == NVML_SUCCESS).then_some(handle)
}

/// VRAM kept free on top of the workers' estimate (other processes, render spikes).
pub const VRAM_HEADROOM_MIB: u64 = 1024;

/// Smallest per-worker estimate: a Blender process with a GPU context and a scene.
pub const MIN_WORKER_VRAM_MIB: u64 = 512;

/// Whole-card memory of the first GPU, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuMemory {
    pub total_mib: u64,
    pub used_mib: u64,
    pub free_mib: u64,
}

/// Memory of the first GPU, or None when the [`backend`] cannot measure it.
pub fn query_gpu_memory() -> Option<GpuMemory> {
    let nvml = nvml()?;
    let handle = device(nvml, 0)?;
    let mut memory = Memory::default();
    if unsafe { (nvml.memory_info)(handle, &mut memory) } != NVML_SUCCESS {
        return None;
    }
    Some(GpuMemory {
        total_mib: memory.total / MIB,
        used_mib: memory.used / MIB,
        free_mib: memory.free / MIB,
    })
}

/// One NVML process list (graphics or compute) of `handle`, growing the buffer as NVML asks.
fn processes(query: ProcessQuery, handle: Device) -> Option<Vec<ProcessInfo>> {
    let mut infos = vec![ProcessInfo::default(); 64];
    loop {
        let mut count = infos.len() as c_uint;
        match unsafe { query(handle, &mut count, infos.as_mut_ptr()) } {
            NVML_SUCCESS => {
                infos.truncate(count as usize);
                return Some(infos);
            }
            NVML_ERROR_INSUFFICIENT_SIZE => {
                infos.resize(count as usize + 16, ProcessInfo::default())
            }
            _ => return None,
        }
    }
}

/// VRAM in MiB per process (graphics and compute) on every GPU, or None when the [`backend`]
/// cannot measure it. A process on several GPUs, or listed as both graphics and compute, is
/// counted once per GPU at its larger reading.
pub fn process_vram_mib() -> Option<HashMap<u32, u64>> {
    let nvml = nvml()?;
    let mut count: c_uint = 0;
    if unsafe { (nvml.device_count)(&mut count) } != NVML_SUCCESS {
        return None;
    }
    let mut out = HashMap::new();
    for index in 0..count {
        let Some(handle) = device(nvml, index) else {
            continue;
        };
        let mut on_device: HashMap<u32, u64> = HashMap::new();
        for query in [nvml.graphics_processes, nvml.compute_processes]
            .into_iter()
            .flatten()
        {
            for info in processes(query, handle).unwrap_or_default() {
                if info.used_gpu_memory == NOT_AVAILABLE {
                    continue;
                }
                let mib = info.used_gpu_memory / MIB;
                let entry = on_device.entry(info.pid).or_insert(0);
                *entry = (*entry).max(mib);
            }
        }
        for (pid, mib) in on_device {
            *out.entry(pid).or_insert(0) += mib;
        }
    }
    Some(out)
}

/// How many of `wanted` new workers fit into `free_mib` when each needs
/// `per_worker_mib` and `headroom_mib` stays free.
pub fn workers_that_fit(
    wanted: usize,
    free_mib: u64,
    per_worker_mib: u64,
    headroom_mib: u64,
) -> usize {
    let per_worker = per_worker_mib.max(1);
    let fit = free_mib.saturating_sub(headroom_mib) / per_worker;
    wanted.min(usize::try_from(fit).unwrap_or(usize::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_headroom() {
        // 15 GB free, 3 GB per worker, 1 GB headroom: 4 fit.
        assert_eq!(workers_that_fit(8, 15_000, 3_000, 1024), 4);
        assert_eq!(workers_that_fit(2, 15_000, 3_000, 1024), 2);
        assert_eq!(workers_that_fit(3, 900, 512, 1024), 0);
        assert_eq!(workers_that_fit(3, 5_000, 0, 0), 3);
    }

    /// The process struct matches NVML's nvmlProcessInfo_t (v2/v3): 4-byte pid, 8-byte usage,
    /// two 4-byte ids, 24 bytes in all.
    #[test]
    fn process_info_has_nvmls_layout() {
        assert_eq!(std::mem::size_of::<ProcessInfo>(), 24);
        assert_eq!(std::mem::offset_of!(ProcessInfo, used_gpu_memory), 8);
        assert_eq!(std::mem::size_of::<Memory>(), 24);
    }

    /// Switched off, nothing is read and every reading is unknown.
    #[test]
    fn readings_follow_the_backend() {
        match backend() {
            GpuMemoryBackend::None => {
                assert_eq!(query_gpu_memory(), None);
                assert_eq!(process_vram_mib(), None);
            }
            GpuMemoryBackend::Nvml => {
                let memory = query_gpu_memory().expect("NVML reads card memory");
                assert!(
                    memory.total_mib > 0 && memory.free_mib <= memory.total_mib,
                    "{memory:?}"
                );
            }
        }
    }
}
