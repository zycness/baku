//! A process that never touched the GPU is observed holding no GPU device: an empty list, not an
//! error. Its own test binary, because the GPU test opens the GPU in its process.

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_process_without_a_gpu_has_no_devices_open() {
    let devices = ba_test_support::gpu_devices_open(std::process::id())
        .expect("observe this process's GPU devices");
    assert!(
        devices.is_empty(),
        "the test process opened GPU devices: {devices:?}"
    );
}

/// Windows cannot list a process's open device handles through the standard API: the observation
/// is an error there rather than a misleading empty answer.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[test]
fn observation_is_an_error_where_the_api_cannot_see_devices() {
    let error = ba_test_support::gpu_devices_open(std::process::id())
        .expect_err("unobservable platforms must not answer with a device list");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}
