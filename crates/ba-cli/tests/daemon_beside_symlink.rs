//! `ba` started through a symlink in another folder (a `~/.local/bin/ba` link into an install)
//! starts the `ba-daemon` beside the binary itself, not beside the link. On macOS
//! `current_exe()` is the path `ba` was started by; Linux already resolves it.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn ba_through_a_symlink_starts_the_daemon_beside_the_binary() {
    let root =
        ba_protocol::transport::test_root().join(format!("ba-symlinked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (install, links) = (root.join("install/bin"), root.join("links"));
    std::fs::create_dir_all(&install).unwrap();
    std::fs::create_dir_all(&links).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_ba"), install.join("ba")).unwrap();
    // A daemon that only says it was started, beside the binary; none beside the link or on PATH.
    let daemon = install.join("ba-daemon");
    std::fs::write(
        &daemon,
        "#!/bin/sh\necho started > \"$(dirname \"$0\")/started\"\nexit 3\n",
    )
    .unwrap();
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(install.join("ba"), links.join("ba")).unwrap();

    let output = Command::new(links.join("ba"))
        .args(["--session", "symlinked", "daemon", "start"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &root)
        .env("BAKU_RUNTIME_DIR", root.join("runtime"))
        .output()
        .expect("run ba through the symlink");
    let started = install.join("started").exists();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        started,
        "the daemon beside the binary was not started: {text}"
    );
}
