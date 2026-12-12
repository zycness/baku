//! job.wait without timeout_ms waits until the job ends, on every client path, against a live
//! GPU-free daemon: the CLI and `ba mcp` over stdio (where a tools/call with a progressToken
//! hears `notifications/progress` while it waits).
//!
//! The jobs run for many of the daemon's wait slices ([`KEEPALIVE_INTERVAL`]): a wait that
//! returned at any per-call default instead of at the job's end would see the job still
//! running. (Before, the default was 600 s; checked once by hand against an 11-minute job.)

use ba_protocol::KEEPALIVE_INTERVAL;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};

/// A runtime dir of its own; Drop stops every daemon in it and removes it.
struct Runtime(PathBuf);

impl Runtime {
    fn new(tag: &str) -> Self {
        let dir = ba_protocol::transport::test_root()
            .join(format!("ba-jobwait-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn command(&self, session: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        command
            .args(["--session", session])
            .args(args)
            .env("BAKU_RUNTIME_DIR", &self.0)
            .env("BAKU_GPU", "0")
            .env("BAKU_CONFIG", self.0.join("config.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn spawn(&self, session: &str, args: &[&str], input: &str) -> Child {
        let mut child = self.command(session, args).spawn().expect("spawn ba");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child
    }

    fn run(&self, session: &str, args: &[&str], input: &str) -> Output {
        self.spawn(session, args, input).wait_with_output().unwrap()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ba"))
            .args(["daemon", "stop", "--all", "--kill"])
            .env("BAKU_RUNTIME_DIR", &self.0)
            .output();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ok(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// A background job that runs for twenty of the daemon's wait slices, then returns 'done'.
fn long_job() -> String {
    let ms = KEEPALIVE_INTERVAL.as_millis() * 20;
    format!("const t = Date.now() + {ms};\nwhile (Date.now() < t) {{}}\nreturn 'done';\n")
}

fn assert_running(view: &Value) {
    assert!(
        matches!(view["state"].as_str(), Some("queued" | "running")),
        "the job ended before the wait began: {view}"
    );
}

fn assert_ended(view: &Value) {
    assert_eq!(view["state"], "succeeded", "{view}");
    assert_eq!(view["timed_out"], false, "{view}");
    assert_eq!(view["result"]["result"], "done", "{view}");
}

#[test]
fn the_cli_job_wait_without_timeout_returns_the_ended_job() {
    let runtime = Runtime::new("cli");
    let session = "jobwait-cli";
    let job = ok(&runtime.run(session, &["script", "--background", "-"], &long_job()));
    let job_id = job["job_id"].as_str().unwrap();
    assert_running(&ok(&runtime.run(
        session,
        &["job.status", "--job_id", job_id],
        "",
    )));
    let done = ok(&runtime.run(session, &["job.wait", "--job_id", job_id], ""));
    assert_ended(&done);
}

/// `ba mcp` over stdio: one JSON-RPC line per message.
struct Mcp {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Mcp {
    fn spawn(runtime: &Runtime, session: &str) -> Self {
        let mut child = runtime
            .command(session, &["mcp"])
            .spawn()
            .expect("spawn ba mcp");
        let out = BufReader::new(child.stdout.take().unwrap());
        Self { child, out }
    }

    fn start(runtime: &Runtime, session: &str) -> Self {
        let mut mcp = Self::spawn(runtime, session);
        mcp.send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "job-wait-test", "version": "1"}}}),
        );
        mcp.until(0);
        mcp.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, message: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    /// The response with `id`, and the notifications before it.
    fn until(&mut self, id: u64) -> (Value, Vec<Value>) {
        let mut notes = Vec::new();
        loop {
            let mut line = String::new();
            assert!(self.out.read_line(&mut line).unwrap() > 0, "ba mcp closed");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == json!(id) {
                return (message, notes);
            }
            notes.push(message);
        }
    }

    /// tools/call `tool`, with `meta` as its `_meta`; the structured result and notifications.
    fn call(&mut self, id: u64, tool: &str, arguments: Value, meta: Value) -> (Value, Vec<Value>) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments, "_meta": meta}}));
        let (response, notes) = self.until(id);
        let result = &response["result"];
        assert_eq!(result["isError"], false, "{response}");
        (result["structuredContent"].clone(), notes)
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
fn the_mcp_job_wait_without_timeout_returns_the_ended_job_and_reports_progress() {
    let runtime = Runtime::new("mcp");
    let mut mcp = Mcp::start(&runtime, "jobwait-mcp");
    let (job, _) = mcp.call(
        1,
        "script_run",
        json!({"code": long_job(), "background": true}),
        json!({}),
    );
    let job_id = job["job_id"].as_str().unwrap().to_string();
    let (status, _) = mcp.call(2, "job_status", json!({"job_id": job_id}), json!({}));
    assert_running(&status);
    let (done, notes) = mcp.call(
        3,
        "job_wait",
        json!({"job_id": job_id}),
        json!({"progressToken": "wait-1"}),
    );
    assert_ended(&done);
    let progress: Vec<&Value> = notes
        .iter()
        .filter(|note| note["method"] == "notifications/progress")
        .map(|note| &note["params"])
        .collect();
    assert!(!progress.is_empty(), "no progress while waiting: {notes:?}");
    assert!(
        progress.iter().all(|p| p["progressToken"] == "wait-1"),
        "{progress:?}"
    );
    let counts: Vec<u64> = progress
        .iter()
        .map(|p| p["progress"].as_u64().unwrap())
        .collect();
    assert!(
        counts.windows(2).all(|w| w[0] < w[1]),
        "progress must increase: {counts:?}"
    );
}

#[test]
fn pooled_sessions_survive_reconnect_and_route_jobs_by_handle() {
    let runtime = Runtime::new("pooled");
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion":"2026-07-28",
        "io.modelcontextprotocol/clientInfo":{"name":"test","version":"1"},
        "io.modelcontextprotocol/clientCapabilities":{}
    });
    let mut mcp = Mcp::spawn(&runtime, "ignored");
    mcp.send(json!({"jsonrpc":"2.0","id":0,"method":"tools/list","params":{"_meta":meta}}));
    let (catalog, _) = mcp.until(0);
    let tools = catalog["result"]["tools"].as_array().unwrap();
    let tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    assert!(
        tool("script_run")["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("session"))
    );
    assert!(tool("session_reset")["inputSchema"]["properties"]["session"].is_object());
    assert!(tool("session_list")["inputSchema"]["properties"]["session"].is_null());
    let (a, _) = mcp.call(1, "session_reset", json!({"width":320}), meta.clone());
    let (b, _) = mcp.call(2, "session_reset", json!({"width":640}), meta.clone());
    let a = a["session"].as_str().unwrap();
    let b = b["session"].as_str().unwrap();
    assert_ne!(a, b);
    let (job, _) = mcp.call(
        3,
        "script_run",
        json!({"session":a,"code":"return C.scene.render.resolution_x","background":true}),
        meta.clone(),
    );
    drop(mcp);
    let mut mcp = Mcp::spawn(&runtime, "different");
    let (list, _) = mcp.call(4, "session_list", json!({}), meta.clone());
    let ids = list["sessions"].as_array().unwrap();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&json!(a)) && ids.contains(&json!(b)));
    let (done, _) = mcp.call(
        5,
        "job_wait",
        json!({"session":a,"job_id":job["job_id"]}),
        meta.clone(),
    );
    assert_eq!(done["result"]["result"], 320, "{done}");
    mcp.call(6, "session_shutdown", json!({"session":a}), meta.clone());
    for args in [json!({}), json!({"session":a})] {
        mcp.send(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"session_ping","arguments":args,"_meta":meta}}));
        assert_eq!(mcp.until(7).0["result"]["isError"], true);
    }
    let (scene, _) = mcp.call(
        8,
        "script_run",
        json!({"session":b,"code":"return C.scene.render.resolution_x"}),
        meta.clone(),
    );
    assert_eq!(scene["result"], 640);
    mcp.call(9, "session_shutdown", json!({"session":b}), meta.clone());
    let (list, _) = mcp.call(10, "session_list", json!({}), meta);
    assert_eq!(list["sessions"], json!([]));
}
