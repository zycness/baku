//! A VRAM reading starts no process: with a fake `nvidia-smi` first on PATH that leaves a mark
//! when run, card and per-process readings (as admission and the GPU out-of-memory report take
//! them) leave none. One test per binary: it sets PATH for the whole process.
//!
//! Unix only: the fake probe is a `#!/bin/sh` script made executable with a file mode.
#![cfg(unix)]

use std::path::PathBuf;

#[test]
fn vram_readings_start_no_process() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("ba-vram-no-spawn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mark = dir.join("ran");
    let fake = dir.join("nvidia-smi");
    std::fs::write(&fake, format!("#!/bin/sh\ntouch '{}'\n", mark.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![dir.clone()];
    paths.extend(std::env::split_paths(&path));
    // SAFETY: the only test in this binary, before any thread reads the environment.
    unsafe { std::env::set_var("PATH", std::env::join_paths(paths).unwrap()) };

    let card = ba_supervisor::vram::query_gpu_memory();
    let free = ba_supervisor::gpu_slot::system_free_mib();
    let processes = ba_supervisor::vram::process_vram_mib();
    assert!(!mark.exists(), "a VRAM reading ran nvidia-smi");
    // Readings agree with the backend: all known with NVML, all unknown without it.
    let known = ba_supervisor::vram::backend() == ba_supervisor::GpuMemoryBackend::Nvml;
    assert_eq!(
        (card.is_some(), free.is_some(), processes.is_some()),
        (known, known, known)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
