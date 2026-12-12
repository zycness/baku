//! `ba-tear --hold-gpu-slot`, how tear/run.sh --gpu runs tear: the run waits for one of the
//! machine's GPU slots before its command starts (so no step clock runs while it queues), holds
//! it while the command runs, and gives the command the run's own slot prefix.
//!
//! The command under test is a `sh` script using `flock`, so the property runs on Unix only.

#![cfg(unix)]

use ba_supervisor::gpu_slot;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_gpu_run_waits_for_a_machine_slot_and_holds_it_while_its_command_runs() {
    let tmp = Tmp(std::env::temp_dir().join(format!("ba-tear-hold-{}", std::process::id())));
    std::fs::create_dir_all(&tmp.0).unwrap();
    let prefix = tmp.0.join("slot");
    let config = tmp.0.join("config.json");
    std::fs::write(
        &config,
        serde_json::json!({"gpu_slots": 1, "gpu_slot_prefix": prefix}).to_string(),
    )
    .unwrap();
    let held = gpu_slot::try_acquire(&prefix, 1)
        .unwrap()
        .expect("slot free");
    // The command reports whether the machine's slot is free while it runs, and its own prefix.
    let mut run = Command::new(env!("CARGO_BIN_EXE_ba-tear"))
        .args(["--hold-gpu-slot", "sh", "-c"])
        .arg(r#"flock -n "$0-1.lock" true && echo free || echo held; echo "$BA_TEAR_GPU_SLOT_PREFIX"; exit 3"#)
        .arg(&prefix)
        .env("BAKU_CONFIG", &config)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // It queues behind the holder: a live ticket in the queue, the command not started.
    let queue = gpu_slot::queue_dir(&prefix);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_dir(&queue).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".ticket"))
    }) {
        assert!(Instant::now() < deadline, "the run never queued");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        run.try_wait().unwrap().is_none(),
        "ran before it got a slot"
    );
    drop(held);
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3), "the command's exit code");
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "held", "the run holds the machine's slot: {text}");
    let own = PathBuf::from(lines[1]);
    assert!(
        !own.starts_with(&tmp.0),
        "the run's prefix is its own: {text}"
    );
    assert!(
        !own.parent().unwrap().exists(),
        "the run's slot directory goes with it: {text}"
    );
    assert!(
        gpu_slot::try_acquire(&prefix, 1).unwrap().is_some(),
        "the machine's slot is released"
    );
}
