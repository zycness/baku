//! A process that opens the GPU is observed holding a GPU device, and only under its own pid:
//! macOS creates the system default Metal device, Linux opens an NVIDIA control node or a DRI
//! render node. Its own test binary, because this process keeps the GPU open.
//!
//! Run with: cargo test -p ba-test-support --test gpu_devices_seen -- --ignored

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[cfg(target_os = "macos")]
fn open_the_gpu() -> Box<dyn std::any::Any> {
    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        fn MTLCreateSystemDefaultDevice() -> *mut std::ffi::c_void;
    }
    // SAFETY: no arguments; the device stays retained for the rest of the process.
    let device = unsafe { MTLCreateSystemDefaultDevice() };
    assert!(!device.is_null(), "this Mac has no Metal device");
    Box::new(device as usize)
}

#[cfg(target_os = "linux")]
fn open_the_gpu() -> Box<dyn std::any::Any> {
    let mut nodes = vec![std::path::PathBuf::from("/dev/nvidiactl")];
    let mut render: Vec<_> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().contains("renderD"))
        .collect();
    render.sort();
    nodes.extend(render);
    let file = nodes
        .iter()
        .find_map(|node| std::fs::File::open(node).ok())
        .unwrap_or_else(|| panic!("no GPU device node could be opened: {nodes:?}"));
    Box::new(file)
}

#[test]
#[ignore = "needs the GPU"]
fn a_process_that_opens_the_gpu_is_seen_with_it() {
    let pid = std::process::id();
    let _gpu = open_the_gpu();
    let devices = ba_test_support::gpu_devices_open(pid).expect("observe this process's GPU");
    assert!(!devices.is_empty(), "the opened GPU was not observed");
    #[cfg(target_os = "macos")]
    for device in &devices {
        assert!(device.contains(&format!("(pid {pid},")), "{device}");
    }
    // Another process's observation doesn't include this one's device.
    let parent = std::os::unix::process::parent_id();
    let others = ba_test_support::gpu_devices_open(parent).unwrap_or_default();
    assert!(
        others.iter().all(|d| !devices.contains(d)),
        "pid {parent} was given this process's devices: {others:?}"
    );
}
