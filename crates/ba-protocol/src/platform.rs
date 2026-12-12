//! Platform-specific locations and probes, kept in one place so the rest of the code base stays
//! portable.
//!
//! Every function has a Linux behaviour (the primary platform), a macOS / other-Unix behaviour and
//! a Windows behaviour. Environment overrides always win so containers, tests and unusual setups
//! never need code changes.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Environment variable naming the runtime folder, used exactly as given.
pub const ENV_RUNTIME_DIR: &str = "BAKU_RUNTIME_DIR";

/// Environment variable overriding the directory for persistent local state (the python.* call
/// log); tests point it at a temp dir.
pub const ENV_STATE_DIR: &str = "BAKU_STATE_DIR";

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|v| !v.is_empty())
}

/// A path from environment variable `name`, if set and non-empty.
///
/// A Unix shell on Windows (Git Bash, MSYS) exports POSIX paths such as `/c/Users/me` in
/// `HOME` and `XDG_*`; those are not Windows paths (no drive prefix), so a Windows process
/// ignores them instead of resolving them against the current drive and landing in
/// `C:\c\Users\me`.
fn env_path(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from(non_empty(std::env::var_os(name))?);
    if cfg!(windows) && !path.is_absolute() {
        return None;
    }
    Some(path)
}

/// The runtime folder: every session's record, life lock, socket and log, and the scratch folder.
///
/// BAKU_RUNTIME_DIR, used exactly as given, else `~/.baku` on every OS: one folder
/// per user, so every process of the user (a login shell, a scheduled task, a service) finds the
/// same sessions, and nothing age-cleans it under a live daemon (as /tmp, $TMPDIR and /run/user at
/// logout do). Session liveness is a kernel lock on a file there, so it must be on a local
/// filesystem.
pub fn runtime_dir() -> PathBuf {
    if let Some(dir) = non_empty(std::env::var_os(ENV_RUNTIME_DIR)) {
        let dir = PathBuf::from(dir);
        return std::path::absolute(&dir).unwrap_or(dir);
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".baku")
}

/// The scratch folder of a runtime folder: each session's `<session>-<pid>` dir (snapshots,
/// auto-named renders) and mesh buffers. On the runtime folder's disk on every OS: a 950 MB scene
/// saves and restores there no slower than in /dev/shm (measured on Linux, ext4 on NVMe), and
/// nothing removes it under a live session.
pub fn scratch_dir_in(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("scratch")
}

/// [`scratch_dir_in`] of this process's [`runtime_dir`].
pub fn scratch_dir() -> PathBuf {
    scratch_dir_in(&runtime_dir())
}

/// The per-user configuration directory for Baku (without the file name).
///
/// Linux and other Unix: `$XDG_CONFIG_HOME/baku`, then `~/.config/baku` (also on
/// macOS, as for most command-line tools). Windows: `%APPDATA%\baku`. Falls back to the
/// temp dir when no home is known.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = env_path("XDG_CONFIG_HOME") {
        return dir.join("baku");
    }
    if cfg!(windows)
        && let Some(dir) = non_empty(std::env::var_os("APPDATA"))
    {
        return PathBuf::from(dir).join("baku");
    }
    if let Some(home) = home_dir() {
        return home.join(".config").join("baku");
    }
    std::env::temp_dir().join("baku")
}

/// The per-user directory for persistent local state that survives reboots (unlike the runtime
/// dir), always ending in `baku`.
///
/// `BAKU_STATE_DIR` wins (used as is). Linux and other Unix: `$XDG_STATE_HOME/baku`,
/// then `~/.local/state/baku` (also on macOS, as for `config_dir`). Windows:
/// `%LOCALAPPDATA%\baku`. Falls back to the temp dir when no home is known.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = non_empty(std::env::var_os(ENV_STATE_DIR)) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = env_path("XDG_STATE_HOME") {
        return dir.join("baku");
    }
    if cfg!(windows)
        && let Some(dir) = non_empty(std::env::var_os("LOCALAPPDATA"))
    {
        return PathBuf::from(dir).join("baku");
    }
    if let Some(home) = home_dir() {
        return home.join(".local").join("state").join("baku");
    }
    std::env::temp_dir().join("baku")
}

/// The user's home directory: `HOME` (a Windows path on Windows), `USERPROFILE` on Windows,
/// then `HOMEDRIVE` + `HOMEPATH`, else the user database's (a process started without `HOME`,
/// such as some services).
///
/// A `HOME` that is not a Windows path is ignored in favour of the profile: Git Bash and MSYS
/// set `HOME=/c/Users/me`, and every process of the user (a login shell, a service, the desktop
/// app) must find the same `~/.baku`.
pub fn home_dir() -> Option<PathBuf> {
    if let Some(home) = env_path("HOME") {
        return Some(home);
    }
    if cfg!(windows) {
        if let Some(home) = non_empty(std::env::var_os("USERPROFILE")) {
            return Some(PathBuf::from(home));
        }
        if let (Some(drive), Some(path)) = (
            non_empty(std::env::var_os("HOMEDRIVE")),
            non_empty(std::env::var_os("HOMEPATH")),
        ) {
            let mut home = drive;
            home.push(path);
            return Some(PathBuf::from(home));
        }
    }
    std::env::home_dir()
}

/// Expand a leading `~` or `~/` against [`home_dir`]. Other paths are returned unchanged.
pub fn expand_home(raw: &str) -> PathBuf {
    let rest = if raw == "~" {
        Some("")
    } else {
        raw.strip_prefix("~/")
            .or_else(|| cfg!(windows).then(|| raw.strip_prefix("~\\")).flatten())
    };
    match (rest, home_dir()) {
        (Some(""), Some(home)) => home,
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(raw),
    }
}

/// Replace `to` with `from`, as [`std::fs::rename`] does: the destination either keeps its old
/// contents or has the new ones, never a mix.
///
/// Windows refuses to replace a file another process opened without `FILE_SHARE_DELETE` (a virus
/// scanner, a backup, an editor) with a sharing violation or access denied, where Unix simply
/// unlinks it. Those transient errors are retried a few times over ~150 ms; any other error, and
/// the whole call on Unix, is handled once.
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    for ms in [10, 20, 40, 80] {
        match std::fs::rename(from, to) {
            // Access denied, sharing violation or lock violation.
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            result => return result,
        }
    }
    std::fs::rename(from, to)
}

/// Owner-only file creation: mode 0600 on Unix, the default ACL (the user's profile) elsewhere.
pub trait OwnerOnly {
    fn owner_only(&mut self) -> &mut Self;
}

impl OwnerOnly for std::fs::OpenOptions {
    fn owner_only(&mut self) -> &mut Self {
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(self, 0o600);
        self
    }
}

/// GPU vendors whose drivers Baku tunes through environment variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Nvidia,
}

/// Whether the NVIDIA proprietary driver is installed on this machine. Cheap (one stat) and
/// side-effect free: it never starts `nvidia-smi` or loads a GPU library.
///
/// Linux: `/proc/driver/nvidia/version`. Windows: `nvapi64.dll` in System32. macOS: never.
pub fn nvidia_driver_present() -> bool {
    if cfg!(target_os = "linux") {
        return Path::new("/proc/driver/nvidia/version").exists();
    }
    if cfg!(windows) {
        let root = non_empty(std::env::var_os("SystemRoot"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        return root.join("System32").join("nvapi64.dll").exists();
    }
    false
}

/// Why a supervisor started a daemon with or without the GPU (the daemon reports it as gpu.reason).
pub const ENV_GPU_REASON: &str = "BAKU_GPU_REASON";

/// Environment override for [`usable_gpu_device`]: `none` (no usable device) or `present`.
pub const ENV_GPU_DEVICE_PROBE: &str = "BAKU_GPU_DEVICE_PROBE";

/// A usable GPU device on this machine, described for gpu.reason, or None. Decides config
/// `gpu = "auto"`. Cheap (a directory listing and an open) and side-effect free: it never loads a
/// GPU library, so it cannot take VRAM.
///
/// Linux: a GPU device node this process can open, a DRM render node (`/dev/dri/renderD*`) or the
/// NVIDIA device (`/dev/nvidia0`): a container sees the host's `/proc/driver/nvidia` without
/// them, and has no GPU. Windows: the Vulkan loader that GPU drivers install (`vulkan-1.dll` in
/// System32) or the NVIDIA driver. macOS: always (Metal).
pub fn usable_gpu_device() -> Option<String> {
    match std::env::var(ENV_GPU_DEVICE_PROBE)
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("none") => return None,
        Some("present") => return Some(format!("{ENV_GPU_DEVICE_PROBE}=present")),
        _ => {}
    }
    if cfg!(target_os = "macos") {
        return Some("Metal".to_string());
    }
    if cfg!(target_os = "linux") {
        return linux_gpu_device(Path::new("/"));
    }
    if cfg!(windows) {
        let root = non_empty(std::env::var_os("SystemRoot"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        if root.join("System32").join("vulkan-1.dll").exists() {
            return Some("Vulkan loader (vulkan-1.dll)".to_string());
        }
    }
    nvidia_driver_present().then(|| "NVIDIA driver".to_string())
}

/// [`usable_gpu_device`] on Linux, below `root`: the first render node in `dev/dri`, else
/// `dev/nvidia0`, that opens for reading and writing (as a GPU driver opens it).
fn linux_gpu_device(root: &Path) -> Option<String> {
    let opens = |path: &Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .is_ok()
    };
    let mut nodes: Vec<String> = std::fs::read_dir(root.join("dev/dri"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("renderD"))
        .collect();
    nodes.sort();
    if let Some(node) = nodes
        .iter()
        .find(|node| opens(&root.join("dev/dri").join(node)))
    {
        return Some(format!("GPU render node /dev/dri/{node}"));
    }
    opens(&root.join("dev/nvidia0")).then(|| "NVIDIA device /dev/nvidia0".to_string())
}

/// Whether driver tuning for `vendor` applies on this machine.
pub fn gpu_vendor_present(vendor: GpuVendor) -> bool {
    match vendor {
        GpuVendor::Nvidia => nvidia_driver_present(),
    }
}

/// Environment variables that only one GPU vendor's driver reads. Baku sets them only
/// when that vendor's driver is present, so other machines' environments stay untouched.
pub fn vendor_of_env(name: &str) -> Option<GpuVendor> {
    name.starts_with("__GL_").then_some(GpuVendor::Nvidia)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A container on an NVIDIA host sees the host's /proc/driver/nvidia but no device node:
    /// that is no GPU. A node that opens is one.
    #[test]
    #[cfg(target_os = "linux")]
    fn auto_needs_a_device_node_that_opens() {
        let root = std::env::temp_dir().join(format!("ba-gpu-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("proc/driver/nvidia")).unwrap();
        std::fs::write(
            root.join("proc/driver/nvidia/version"),
            "NVRM version: 620.73.04",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("dev/dri")).unwrap();
        assert_eq!(linux_gpu_device(&root), None);

        let nvidia = root.join("dev/nvidia0");
        std::fs::write(&nvidia, "").unwrap();
        assert_eq!(
            linux_gpu_device(&root).as_deref(),
            Some("NVIDIA device /dev/nvidia0")
        );
        // A node this process may not open (root opens anything, so only when it is refused).
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&nvidia, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::File::open(&nvidia).is_err() {
                assert_eq!(linux_gpu_device(&root), None);
            }
        }

        std::fs::write(root.join("dev/dri/renderD128"), "").unwrap();
        assert_eq!(
            linux_gpu_device(&root).as_deref(),
            Some("GPU render node /dev/dri/renderD128")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nvidia_env_vars_are_vendor_tagged() {
        assert_eq!(
            vendor_of_env("__GL_SHADER_DISK_CACHE_SIZE"),
            Some(GpuVendor::Nvidia)
        );
        assert_eq!(vendor_of_env("XDG_CACHE_HOME"), None);
    }

    #[test]
    fn expand_home_leaves_plain_paths() {
        assert_eq!(expand_home("/a/b"), PathBuf::from("/a/b"));
        assert_eq!(expand_home("rel/x"), PathBuf::from("rel/x"));
        if let Some(home) = home_dir() {
            assert_eq!(expand_home("~"), home);
            assert_eq!(expand_home("~/x"), home.join("x"));
        }
    }

    #[test]
    fn replace_file_replaces_the_destination() {
        let dir = std::env::temp_dir().join(format!("ba-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let from = dir.join("from.tmp");
        let to = dir.join("to.json");
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"old").unwrap();

        replace_file(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());

        let err = replace_file(&from, &to).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
