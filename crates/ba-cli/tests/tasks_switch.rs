//! The task system against the real `ba` binary and `ba mcp` over stdio, in both states of its
//! switch (config `tasks`, env BAKU_TASKS): on, the four words and tools work, a blocking wait
//! wakes on another process's write (and, over MCP with a progressToken, reports progress), and a
//! daemon's job end wakes the role that named it; off, none of it exists and nothing is written.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};

/// A runtime dir and config of its own; Drop stops every daemon in it and removes it.
struct Runtime {
    dir: PathBuf,
    tasks: Option<bool>,
}

impl Runtime {
    /// `tasks`: the config file's `tasks`, or no key (the default).
    fn new(tag: &str, tasks: Option<bool>) -> Self {
        let dir = ba_protocol::transport::test_root()
            .join(format!("baku-tasks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = match tasks {
            Some(on) => json!({"tasks": on}),
            None => json!({}),
        };
        std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
        Self { dir, tasks }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        command
            .args(args)
            .env("BAKU_RUNTIME_DIR", &self.dir)
            .env("BAKU_GPU", "0")
            .env("BAKU_CONFIG", self.dir.join("config.json"))
            .env_remove("BAKU_TASKS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn tasks_dir(&self) -> PathBuf {
        self.dir.join("tasks")
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ba"))
            .args(["daemon", "stop", "--all", "--kill"])
            .env("BAKU_RUNTIME_DIR", &self.dir)
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = self.tasks;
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

fn error(output: &Output) -> Value {
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = if output.stderr.is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    serde_json::from_slice::<Value>(text).unwrap()["error"].clone()
}

/// `ba mcp` over stdio: one JSON-RPC line per message.
struct Mcp {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Mcp {
    fn start(runtime: &Runtime) -> Self {
        let mut child = runtime
            .command(&["mcp", "--session", "tasks"])
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Self { child, out };
        mcp.send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "tasks-test", "version": "1"}}}),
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

    fn tools(&mut self) -> Vec<Value> {
        self.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        self.until(1).0["result"]["tools"]
            .as_array()
            .unwrap()
            .clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

const TOOLS: [&str; 4] = ["task", "put", "wait", "status"];

#[test]
fn switched_off_nothing_exists_and_nothing_is_written() {
    let on = Runtime::new("listed", None);
    let on_tools = Mcp::start(&on).tools();
    for (tag, how) in [("file", "config"), ("env", "env")] {
        let off = Runtime::new(tag, Some(how == "env"));
        let run = |args: &[&str]| {
            let mut command = off.command(args);
            if how == "env" {
                command.env("BAKU_TASKS", "0");
            }
            command.output().unwrap()
        };
        for args in [
            &["task", "add", "x", "--as", "director"][..],
            &["put", "x", ".", "--as", "a"],
            &["wait", "--as", "a", "--timeout_ms", "0"],
            &["status"],
        ] {
            let error = error(&run(args));
            assert_eq!(
                error["code"], "UNKNOWN_COMMAND",
                "{how}: ba {args:?}: {error}"
            );
        }
        let mut command = off.command(&["mcp", "--session", "tasks"]);
        if how == "env" {
            command.env("BAKU_TASKS", "0");
        }
        let mut child = command.spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Mcp { child, out };
        mcp.send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "tasks-test", "version": "1"}}}),
        );
        mcp.until(0);
        let off_tools = mcp.tools();
        // Off, the list is the one without the task system, byte for byte.
        let without: Vec<Value> = on_tools
            .iter()
            .filter(|t| !TOOLS.contains(&t["name"].as_str().unwrap()))
            .cloned()
            .collect();
        assert_eq!(
            serde_json::to_string(&off_tools).unwrap(),
            serde_json::to_string(&without).unwrap(),
            "{how}"
        );
        mcp.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "status", "arguments": {}}}));
        let (response, _) = mcp.until(2);
        assert!(response["error"].is_object(), "{how}: {response}");
        // A daemon's job end is not recorded either.
        let job = ok(&run(&[
            "script.run",
            "--code",
            "return 1",
            "--background",
            "true",
        ]));
        let job_id = job["job_id"].as_str().unwrap().to_string();
        ok(&run(&["job.wait", "--job_id", &job_id]));
        assert!(
            !off.tasks_dir().exists(),
            "{how}: the task store was written"
        );
    }
    let names: Vec<&str> = on_tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for tool in TOOLS {
        assert!(names.contains(&tool), "on by default: {tool} in {names:?}");
    }
}

#[test]
fn switched_on_the_cli_records_wakes_and_reports() {
    let runtime = Runtime::new("cli", None);
    let origin = runtime.dir.join("origin.txt");
    std::fs::write(
        &origin,
        "blender opening instead of the ink title cards,\n  with the music",
    )
    .unwrap();
    let card = ok(&runtime.run(&[
        "task",
        "add",
        "title cards",
        "--as",
        "director",
        "--to",
        "ink",
        "--origin-file",
        origin.to_str().unwrap(),
    ]));
    assert_eq!(card["id"], "t1", "{card}");
    // The origin is kept byte for byte.
    assert_eq!(
        card["origins"][0]["origin"],
        "blender opening instead of the ink title cards,\n  with the music"
    );
    let woke = ok(&runtime.run(&["wait", "--as", "ink", "--timeout_ms", "0"]));
    assert_eq!(woke["events"][0]["kind"], "add", "{woke}");
    assert_eq!(woke["tasks"][0]["id"], "t1", "{woke}");
    // Blocking: a second process's note on ink's task ends ink's wait.
    let waiter = runtime
        .command(&["wait", "--as", "ink", "--timeout_ms", "120000"])
        .spawn()
        .unwrap();
    ok(&runtime.run(&["task", "note", "t1", "warmer light", "--as", "director"]));
    let woke = ok(&waiter.wait_with_output().unwrap());
    assert_eq!(woke["events"][0]["kind"], "note", "{woke}");
    assert_eq!(woke["events"][0]["text"], "warmer light", "{woke}");
    let frames = runtime.dir.join("frames");
    std::fs::create_dir_all(&frames).unwrap();
    let path = frames.to_str().unwrap();
    ok(&runtime.run(&["put", "lantern", path, "--as", "clay"]));
    ok(&runtime.run(&[
        "put", "s2", path, "--as", "blender", "--from", "lantern", "--task", "t1",
    ]));
    ok(&runtime.run(&["put", "lantern", path, "--as", "clay"]));
    let status = ok(&runtime.run(&["status"]));
    let text = status.to_string();
    assert!(text.contains("t1 [open] ink: title cards"), "{status}");
    assert!(text.contains("s2 v1 STALE"), "{status}");
    assert!(status["gpu"]["slots"].is_array(), "{status}");
    let error = error(&runtime.run(&["task", "add", "x"]));
    assert_eq!(
        error["code"], "VALIDATION_ERROR",
        "a write without --as: {error}"
    );
}

#[test]
fn switched_on_a_daemon_job_end_wakes_the_role_that_named_it() {
    let runtime = Runtime::new("job", None);
    let job = ok(&runtime.run(&[
        "--session",
        "shots",
        "script.run",
        "--code",
        "return 1",
        "--background",
        "true",
    ]));
    let job_id = job["job_id"].as_str().unwrap();
    let named = format!("shots:{job_id}");
    // A bound only so a regression fails instead of hanging the suite; the job ends at once.
    let woke = ok(&runtime.run(&[
        "wait",
        "--as",
        "blender",
        "--job",
        &named,
        "--timeout_ms",
        "120000",
    ]));
    assert_eq!(woke["events"][0]["kind"], "job", "{woke}");
    assert_eq!(woke["events"][0]["job_id"], job_id, "{woke}");
    assert_eq!(woke["events"][0]["state"], "succeeded", "{woke}");
    let other = ok(&runtime.run(&["wait", "--as", "edit", "--timeout_ms", "0"]));
    assert_eq!(
        other["timed_out"], true,
        "a role that named no job: {other}"
    );
}

#[test]
fn switched_on_mcp_tools_record_and_a_wait_reports_progress() {
    let runtime = Runtime::new("mcp", None);
    let mut mcp = Mcp::start(&runtime);
    let call = |mcp: &mut Mcp, id: u64, tool: &str, arguments: Value, meta: Value| {
        mcp.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments, "_meta": meta}}));
        let (response, notes) = mcp.until(id);
        assert_eq!(response["result"]["isError"], false, "{response}");
        (response["result"]["structuredContent"].clone(), notes)
    };
    let (card, _) = call(
        &mut mcp,
        2,
        "task",
        json!({"op": "add", "as": "director", "title": "mix"}),
        json!({}),
    );
    assert_eq!(card["id"], "t1", "{card}");
    // A blocking wait, ended by another process assigning the task.
    mcp.send(
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
        "name": "wait", "arguments": {"as": "sound", "timeout_ms": 120000}, "_meta": {"progressToken": "w"}}}),
    );
    let mut line = String::new();
    mcp.out.read_line(&mut line).unwrap();
    let first: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        first["method"], "notifications/progress",
        "it waits, and says so: {first}"
    );
    assert_eq!(first["params"]["progressToken"], "w");
    ok(&runtime.run(&["task", "set", "t1", "--to", "sound", "--as", "director"]));
    let (response, _) = mcp.until(3);
    let woke = &response["result"]["structuredContent"];
    assert_eq!(woke["events"][0]["kind"], "set", "{response}");
    assert_eq!(woke["tasks"][0]["to"], "sound", "{response}");
    let (status, _) = call(&mut mcp, 4, "status", json!({}), json!({}));
    assert!(
        status.to_string().contains("t1 [open] sound: mix"),
        "{status}"
    );
}
