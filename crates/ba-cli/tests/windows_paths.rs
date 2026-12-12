//! Windows path handling in the CLI: drive letters, backslashes and spaces must survive argv
//! parsing, `@file` arguments and runtime-dir resolution without being treated as flags or
//! mangled by POSIX path code. These run on Windows only; the Unix path behaviour is covered
//! by the other CLI tests.
#![cfg(windows)]

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

fn ba(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ba"))
        .args(args)
        .env_remove("BAKU_SOCKET")
        .env_remove("BAKU_TOKEN")
        .output()
        .expect("run ba")
}

fn error(output: &Output) -> Value {
    assert!(
        !output.status.success(),
        "unexpected success: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = if output.stderr.is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    serde_json::from_slice(text).expect("JSON error")
}

#[test]
fn a_socket_path_with_spaces_and_a_drive_letter_is_kept_verbatim() {
    let socket = r"C:\Users\baku test\AppData\Local\baku\sessions\default.sock";
    let output = ba(&["--socket", socket, "--no-start", "session.ping"]);
    let error = error(&output);
    assert_eq!(error["error"]["code"], "CONNECTION_ERROR", "{error}");
    assert_eq!(
        error["error"]["details"]["socket"], socket,
        "the path was rewritten: {error}"
    );
}

#[test]
fn an_at_file_argument_uses_the_windows_path_as_given() {
    let missing = r"C:\baku no such dir\params.json";
    let argument = format!("@{missing}");
    let output = ba(&["render.frame", "--json", &argument]);
    let error = error(&output);
    assert_eq!(error["error"]["code"], "VALIDATION_ERROR", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(missing),
        "the @file path was not used as given: {message}"
    );
}

#[test]
fn a_runtime_dir_with_spaces_builds_an_absolute_socket_path() {
    let root = std::env::temp_dir().join(format!("baku windows paths {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root_text = root.to_str().unwrap();
    let output = ba(&[
        "--runtime-dir",
        root_text,
        "daemon",
        "status",
        "--session",
        "pathtest",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    let socket = status["socket_path"]
        .as_str()
        .unwrap_or_else(|| panic!("no socket_path: {status}"));
    let socket = Path::new(socket);
    assert!(socket.is_absolute(), "{socket:?} is not absolute: {status}");
    assert!(
        socket.starts_with(&root),
        "{socket:?} is not under the runtime dir: {status}"
    );
    assert_eq!(
        socket.extension().and_then(|ext| ext.to_str()),
        Some("sock"),
        "{socket:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
