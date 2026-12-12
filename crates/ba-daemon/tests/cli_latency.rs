//! Regression tests for the `ba` CLI process against a real warm GPU-free
//! `ba-daemon`: fresh connections and full CLI calls, and background jobs
//! submitted through the CLI and `ba mcp`.

use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;

/// The CLI's file name next to the daemon's: `ba` on Unix, `ba.exe` on Windows.
fn cli_name() -> &'static str {
    if cfg!(windows) { "ba.exe" } else { "ba" }
}

fn find_ba_cli(daemon_bin: &std::path::Path) -> Option<PathBuf> {
    if let Some(dir) = daemon_bin.parent() {
        let sibling = dir.join(cli_name());
        if sibling.is_file() {
            return Some(sibling);
        }
        if let Some(parent) = dir.parent() {
            let up = parent.join(cli_name());
            if up.is_file() {
                return Some(up);
            }
        }
    }
    None
}

/// The root of one daemon test: short enough for an AF_UNIX socket path.
fn temp_root(tag: &str) -> PathBuf {
    common::root(&format!("cli-latency-{tag}"))
}

/// A real ba-daemon owned by one test. `Drop` stops it by PID and removes its
/// runtime dir, so a failed assertion or a panic cannot leave the daemon (and
/// its engine) running. `--idle-shutdown 60` is a backstop in case the test
/// process is killed before `Drop` can run.
struct DaemonGuard {
    child: Option<Child>,
    root: PathBuf,
    socket: PathBuf,
    token: String,
}

impl DaemonGuard {
    fn start(tag: &str) -> Self {
        let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
        let root = temp_root(tag);
        let rt_dir = root.join("baku");
        std::fs::create_dir_all(&rt_dir).expect("mkdir runtime dir");
        let socket = rt_dir.join("lat.sock");
        let token = "lat-test-token".to_string();

        let child = Command::new(&daemon_bin)
            .args([
                "--socket",
                socket.to_str().unwrap(),
                "--session",
                "lat-test",
                "--idle-shutdown",
                "60",
            ])
            .env("BAKU_TOKEN", &token)
            .env("BAKU_GPU", "0")
            .env("BAKU_RUNTIME_DIR", &rt_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ba-daemon");

        // Own the child before the READY assertion so a failed boot is killed too.
        let mut guard = Self {
            child: Some(child),
            root,
            socket,
            token,
        };
        {
            use std::io::{BufRead, BufReader};
            let stdout = guard.child().stdout.take().expect("stdout");
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read READY");
            assert!(
                line.starts_with("READY "),
                "expected READY line from ba-daemon, got: {line:?}"
            );
        }
        guard
    }

    fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("daemon child")
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("daemon child").id()
    }

    fn runtime_dir(&self) -> PathBuf {
        self.root.join("baku")
    }

    fn socket(&self) -> &Path {
        &self.socket
    }

    fn token(&self) -> &str {
        &self.token
    }

    /// Record the daemon as session "lat-test" so `ba --session lat-test` finds it.
    fn write_session_record(&self) {
        let rt_dir = self.runtime_dir();
        let sessions_dir = rt_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
        let rec = json!({
            "session_id": "lat-test",
            "socket_path": self.socket.to_string_lossy(),
            "token": self.token,
            "started_at": 0.0,
            "log_file": rt_dir.join("lat.log").to_string_lossy(),
        });
        std::fs::write(sessions_dir.join("lat-test.json"), rec.to_string()).expect("write rec");
    }

    /// Wait for a daemon that was shut down cleanly (session.shutdown).
    fn wait(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.wait();
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            // Reap with a bound instead of `wait()` so a daemon that ignores
            // the kill can never hang the test suite.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            let _ = std::fs::remove_dir_all(
                ba_protocol::platform::scratch_dir_in(&self.root.join("baku"))
                    .join(format!("lat-test-{pid}")),
            );
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn fresh_connections_and_cli_process_ping_are_answered() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let mut daemon = DaemonGuard::start("fresh");
    let rt_dir = daemon.runtime_dir();
    let sock_path = daemon.socket().to_path_buf();
    let token = daemon.token().to_string();

    // 1. Fresh Unix-socket connect + session.ping + close (no connection reuse).
    let req = Request {
        id: Some("lat".into()),
        cmd: "session.ping".into(),
        params: json!({}),
        token: Some(token.clone()),
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    // Warm up 2 connections.
    for _ in 0..2 {
        let mut s = ba_protocol::transport::connect(&sock_path).expect("warmup connect");
        write_frame(&mut s, &req).expect("warmup write");
        let resp: Response = read_frame(&mut s).expect("warmup read").expect("frame");
        assert!(resp.ok, "warmup ping failed: {resp:?}");
    }

    for _ in 0..20 {
        let mut s = ba_protocol::transport::connect(&sock_path).expect("connect");
        write_frame(&mut s, &req).expect("write");
        let resp: Response = read_frame(&mut s).expect("read").expect("frame");
        drop(s);
        assert!(resp.ok);
    }

    // 2. Full CLI process path (spawn `ba`, connect, session.ping, exit) if `ba` binary is built.
    if let Some(ba_bin) = find_ba_cli(&daemon_bin) {
        // Also create a session record so --session fast path is exercised too.
        daemon.write_session_record();

        for mode in ["session", "socket"] {
            for _ in 0..2 {
                let mut cmd = Command::new(&ba_bin);
                if mode == "session" {
                    cmd.args(["--session", "lat-test", "session.ping"]);
                } else {
                    cmd.args([
                        "--socket",
                        sock_path.to_str().unwrap(),
                        "--no-start",
                        "session.ping",
                    ]);
                }
                let out = cmd
                    .env("BAKU_RUNTIME_DIR", &rt_dir)
                    .output()
                    .expect("warmup ba");
                assert!(out.status.success(), "ba warmup failed ({mode}): {:?}", out);
            }

            for _ in 0..15 {
                let mut cmd = Command::new(&ba_bin);
                if mode == "session" {
                    cmd.args(["--session", "lat-test", "session.ping"]);
                } else {
                    cmd.args([
                        "--socket",
                        sock_path.to_str().unwrap(),
                        "--no-start",
                        "session.ping",
                    ]);
                }
                let out = cmd
                    .env("BAKU_RUNTIME_DIR", &rt_dir)
                    .output()
                    .expect("run ba");
                assert!(out.status.success(), "ba failed ({mode}): {:?}", out);
                let parsed: Value = serde_json::from_slice(&out.stdout).expect("json stdout");
                assert_eq!(parsed["pong"], true);
            }
        }
    }

    // Cleanly shut down the daemon; Drop kills it if this never ran.
    let shut = Request {
        id: Some("shut".into()),
        cmd: "session.shutdown".into(),
        params: json!({}),
        token: Some(token),
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    if let Ok(mut s) = ba_protocol::transport::connect(&sock_path) {
        let _ = write_frame(&mut s, &shut);
        let _ = read_frame::<_, Response>(&mut s);
    }
    daemon.wait();
}

#[test]
fn a_panicking_test_stops_its_daemon() {
    // Regression: the daemon (started with --idle-shutdown 0) used to outlive
    // the test process whenever an assertion failed before the clean shutdown.
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    let observed = Arc::new(AtomicU32::new(0));
    let slot = Arc::clone(&observed);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let daemon = DaemonGuard::start("panic");
        slot.store(daemon.pid(), Ordering::SeqCst);
        panic!("forced panic: the guard must still stop the daemon");
    }));
    assert!(result.is_err(), "the closure must panic");

    let pid = observed.load(Ordering::SeqCst);
    assert!(pid > 0, "the daemon pid was never recorded");
    assert!(
        common::wait_for(Duration::from_secs(5), || common::process_gone(pid)),
        "ba-daemon {pid} survived a panicking test"
    );
}

/// Run `ba --session lat-test <args>` against the guard's daemon.
fn ba_json(ba_bin: &Path, daemon: &DaemonGuard, args: &[&str]) -> (i32, Value) {
    let out = Command::new(ba_bin)
        .args(["--session", "lat-test", "--no-start"])
        .args(args)
        .env("BAKU_RUNTIME_DIR", daemon.runtime_dir())
        .stdin(Stdio::null())
        .output()
        .expect("run ba");
    let text = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    let value = serde_json::from_slice(text)
        .unwrap_or_else(|e| panic!("ba {args:?}: non-JSON output ({e}): {out:?}"));
    (out.status.code().unwrap_or(-1), value)
}

#[test]
fn cli_and_mcp_submit_background_jobs() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let Some(ba_bin) = find_ba_cli(&daemon_bin) else {
        eprintln!("skipping: the ba binary is not built next to ba-daemon");
        return;
    };
    let daemon = DaemonGuard::start("jobs");
    daemon.write_session_record();

    // --json form and typed flags both submit a job instead of failing local validation.
    let (code, queued) = ba_json(
        &ba_bin,
        &daemon,
        &[
            "scene.inspect",
            "--json",
            r#"{"background": true, "job_name": "cli-bg"}"#,
        ],
    );
    assert_eq!(code, 0, "{queued}");
    assert_eq!(queued["state"], "queued", "{queued}");
    let job_id = queued["job_id"].as_str().expect("job_id").to_string();
    let (code, flagged) = ba_json(
        &ba_bin,
        &daemon,
        &["scene.inspect", "--background", "--job_name", "cli-flag"],
    );
    assert_eq!(code, 0, "{flagged}");
    assert_eq!(flagged["state"], "queued", "{flagged}");

    let wait = json!({"job_id": job_id, "timeout_ms": 60000}).to_string();
    let (code, done) = ba_json(&ba_bin, &daemon, &["job.wait", "--json", &wait]);
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["timed_out"], false, "{done}");
    assert_eq!(done["name"], "cli-bg", "{done}");
    assert_eq!(done["params"], json!({}), "job keys are stripped: {done}");
    assert!(done["result"]["counts"].is_object(), "{done}");

    // Synchronous calls may carry background=false; wrong types fail locally.
    let (code, sync) = ba_json(
        &ba_bin,
        &daemon,
        &["scene.inspect", "--json", r#"{"background": false}"#],
    );
    assert_eq!(code, 0, "{sync}");
    assert!(sync["counts"].is_object(), "{sync}");
    let (code, bad) = ba_json(
        &ba_bin,
        &daemon,
        &["scene.inspect", "--json", r#"{"background": "yes"}"#],
    );
    assert_eq!(code, 2, "{bad}");
    assert_eq!(bad["error"]["code"], "VALIDATION_ERROR", "{bad}");

    // The daemon itself rejects a mistyped job key instead of running it synchronously.
    let req = Request {
        id: Some("bad".into()),
        cmd: "scene.inspect".into(),
        params: json!({"background": true, "job_name": 3}),
        token: Some(daemon.token().to_string()),
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    let mut s = ba_protocol::transport::connect(daemon.socket()).expect("connect");
    write_frame(&mut s, &req).expect("write");
    let resp: Response = read_frame(&mut s).expect("read").expect("frame");
    assert!(!resp.ok, "{resp:?}");
    let error = resp.error.expect("error body");
    assert_eq!(error.code, ba_protocol::error::ErrorCode::ValidationError);
    assert!(
        error.message.contains("params.job_name"),
        "{}",
        error.message
    );

    // MCP: tools/list advertises the job keys on long-running tools, and a background
    // tools/call queues a job on any tool (the daemon validates the full job options).
    let mut mcp = Command::new(&ba_bin)
        .args(["--session", "lat-test", "--no-start", "mcp"])
        .env("BAKU_RUNTIME_DIR", daemon.runtime_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ba mcp");
    {
        use std::io::Write;
        let mut stdin = mcp.stdin.take().expect("mcp stdin");
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "cli-jobs", "version": "0"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "scene_inspect", "arguments": {"background": true, "job_name": "mcp-bg"}}}),
        ] {
            writeln!(stdin, "{message}").expect("write mcp");
        }
    }
    let out = mcp.wait_with_output().expect("ba mcp output");
    let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let by_id = |id: i64| {
        responses
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("no MCP response {id}: {responses:?}"))
    };
    let tools = by_id(2)["result"]["tools"].as_array().expect("tools");
    let schema_of = |name: &str| {
        tools
            .iter()
            .find(|t| t["name"] == name)
            .map(|t| t["inputSchema"].clone())
            .unwrap_or_else(|| panic!("tool {name} missing"))
    };
    for key in ["background", "job_name"] {
        assert!(
            schema_of("render_sequence")["properties"][key].is_object(),
            "render_sequence inputSchema lacks {key}"
        );
    }
    assert!(schema_of("job_wait")["properties"]["background"].is_null());
    let call = by_id(3);
    assert_ne!(call["result"]["isError"], true, "{call}");
    let text = call["result"]["content"][0]["text"].as_str().expect("text");
    let queued: Value = serde_json::from_str(text).expect("tool result json");
    let wait = json!({"job_id": queued["job_id"], "timeout_ms": 60000}).to_string();
    let (code, done) = ba_json(&ba_bin, &daemon, &["job.wait", "--json", &wait]);
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["name"], "mcp-bg", "{done}");
}

/// One MCP tools/call through `ba mcp` against the guard's daemon; returns the tool result JSON.
fn mcp_call(ba_bin: &Path, daemon: &DaemonGuard, tool: &str, arguments: &Value) -> Value {
    let mut mcp = Command::new(ba_bin)
        .args(["--session", "lat-test", "--no-start", "mcp"])
        .env("BAKU_RUNTIME_DIR", daemon.runtime_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ba mcp");
    {
        use std::io::Write;
        let mut stdin = mcp.stdin.take().expect("mcp stdin");
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fix-hint", "version": "0"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}),
        ] {
            writeln!(stdin, "{message}").expect("write mcp");
        }
    }
    let out = mcp.wait_with_output().expect("ba mcp output");
    let call = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|r| r["id"] == 2)
        .expect("tools/call response");
    assert_ne!(call["result"]["isError"], true, "{call}");
    serde_json::from_str(call["result"]["content"][0]["text"].as_str().expect("text"))
        .expect("tool result json")
}

#[test]
fn invalid_driver_repair_runs_from_cli_and_mcp() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let Some(ba_bin) = find_ba_cli(&daemon_bin) else {
        eprintln!("skipping: the ba binary is not built next to ba-daemon");
        return;
    };
    let daemon = DaemonGuard::start("drvfix");
    daemon.write_session_record();
    // Crate.location[2] = lift, with the variable's target path misspelled, so scene.validate
    // reports it as invalid_driver.
    let build = json!({"code": "const mesh = D.meshes.new('CrateMesh');\n\
        mesh.from_pydata([[0, 0, 0], [1, 0, 0], [1, 1, 0]], [], [[0, 1, 2]]);\n\
        const o = D.objects.new('Crate', mesh);\n\
        C.scene.collection.objects.link(o);\n\
        o['lift'] = 0.5;\n\
        const d = o.driver_add('location', 2).driver;\n\
        d.type = 'SCRIPTED';\n\
        d.expression = 'lift';\n\
        const v = d.variables.new();\n\
        v.name = 'lift';\n\
        v.type = 'SINGLE_PROP';\n\
        v.targets[0].id = o;\n\
        v.targets[0].data_path = '[\"lfit\"]';\n\
        return true;"});
    let (code, built) = ba_json(
        &ba_bin,
        &daemon,
        &["script.run", "--json", &build.to_string()],
    );
    assert_eq!(code, 0, "{built}");
    assert_eq!(built["result"], true, "{built}");

    // The hint names the driver target's RNA path and the binding it is repaired from; the
    // old fix.cli line (rna.set) is gone with the command.
    let target = "objects[\"Crate\"].animation_data.drivers[0].driver.variables[0].targets[0]";
    let invalid_issue = || {
        let (_, report) = ba_json(&ba_bin, &daemon, &["scene.validate"]);
        report["issues"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["code"] == "invalid_driver")
            .unwrap_or_else(|| panic!("no invalid_driver: {report}"))
            .clone()
    };
    let driver_issues = || {
        let (_, report) = ba_json(&ba_bin, &daemon, &["scene.validate"]);
        report["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["code"] == "invalid_driver")
            .count()
    };
    let misspell = json!({"code": "D.objects.get('Crate').animation_data.drivers[0].driver.variables[0].targets[0].data_path = '[\"lfit\"]';\nreturn true;"});
    let repair = json!({"code": "D.objects.get('Crate').animation_data.drivers[0].driver.variables[0].targets[0].data_path = '[\"lift\"]';\nreturn true;"});

    // CLI: the hint names script.run and the RNA path; running the repair through the CLI
    // clears the issue.
    let issue = invalid_issue();
    let hint = issue["fix_hint"].as_str().expect("fix_hint");
    assert!(hint.contains("script.run"), "{hint}");
    assert!(hint.contains(target), "{hint}");
    assert!(issue.get("fix").is_none(), "{issue}");
    let (code, out) = ba_json(
        &ba_bin,
        &daemon,
        &["script.run", "--json", &repair.to_string()],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["result"], true, "{out}");
    assert_eq!(driver_issues(), 0);

    // MCP: invalidate again, then repair through the script_run tool the same way; the hint
    // has no CLI quoting and scene_validate reports no invalid driver.
    let (code, out) = ba_json(
        &ba_bin,
        &daemon,
        &["script.run", "--json", &misspell.to_string()],
    );
    assert_eq!(code, 0, "{out}");
    let report = mcp_call(&ba_bin, &daemon, "scene_validate", &json!({}));
    let reported = report["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["code"] == "invalid_driver")
        .unwrap_or_else(|| panic!("no invalid_driver: {report}"));
    let hint = reported["fix_hint"].as_str().expect("fix_hint");
    assert!(hint.contains("script.run"), "{hint}");
    assert!(!hint.contains("--json"), "{hint}");
    let set = mcp_call(&ba_bin, &daemon, "script_run", &repair);
    assert_eq!(set["result"], true, "{set}");
    assert_eq!(driver_issues(), 0);
    let report = mcp_call(&ba_bin, &daemon, "scene_validate", &json!({}));
    assert!(
        !report["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == "invalid_driver"),
        "{report}"
    );
}

/// The daemon has exited: it no longer holds its session's life lock.
fn exited(daemon: &DaemonGuard) -> bool {
    !ba_supervisor::probe(&ba_supervisor::life_lock_path(
        &daemon.runtime_dir(),
        "lat-test",
    ))
    .is_alive()
}

#[test]
fn session_shutdown_returns_after_the_daemon_exited() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let Some(ba_bin) = find_ba_cli(&daemon_bin) else {
        eprintln!("skipping: the ba binary is not built next to ba-daemon");
        return;
    };
    // CLI: no sleep needed before daemon list.
    let daemon = DaemonGuard::start("shutcli");
    daemon.write_session_record();
    let (code, bye) = ba_json(&ba_bin, &daemon, &["session.shutdown"]);
    assert_eq!(code, 0, "{bye}");
    assert_eq!(bye["bye"], true, "{bye}");
    assert_eq!(bye["pid"], daemon.pid(), "{bye}");
    assert_eq!(bye["exited"], true, "{bye}");
    assert!(
        exited(&daemon),
        "daemon still running after session.shutdown returned"
    );
    // The exiting daemon removed its own record: the session is not listed as running.
    let (code, list) = ba_json(&ba_bin, &daemon, &["daemon", "list"]);
    assert_eq!(code, 0, "{list}");
    assert!(
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["session_id"] != "lat-test" || row["running"] == false),
        "{list}"
    );

    // MCP: the session_shutdown tool waits the same way.
    let daemon = DaemonGuard::start("shutmcp");
    daemon.write_session_record();
    let bye = mcp_call(&ba_bin, &daemon, "session_shutdown", &json!({}));
    assert_eq!(bye["pid"], daemon.pid(), "{bye}");
    assert_eq!(bye["exited"], true, "{bye}");
    assert!(
        exited(&daemon),
        "daemon still running after the MCP call returned"
    );
}
