//! Pooled session lifecycle against real GPU-free daemons and real `ba mcp`.
//!
//! One runtime/config/HOME per test under a short temp root, BAKU_GPU=0, no render: named creation and
//! replacement, generated resets that stay lazy until first use, CLI and modern MCP editing
//! the same worker both ways, operation keys replayed after a reconnect and edits, two
//! processes retrying one key at once, a pre-send failure retried once its cause is fixed,
//! schema calls without a session, gone handles, legacy adoption across EOF, and
//! fixed-socket/strict-no-start routing. Every modern request carries protocol metadata.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Runtime {
    dir: PathBuf,
}

impl Runtime {
    fn new(tag: &str) -> Self {
        let dir = ba_protocol::transport::test_root().join(format!(
            "ba-pooled-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in [
            "home/.cache",
            "home/AppData/Roaming",
            "home/AppData/Local",
            "tmp",
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let runtime = Self { dir };
        runtime.config(json!({}));
        runtime
    }

    /// Replace the BAKU_CONFIG file; the next autostart reads it.
    fn config(&self, config: Value) {
        std::fs::write(self.dir.join("config.json"), config.to_string()).unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        for key in [
            "BAKU_SESSION",
            "BAKU_SOCKET",
            "BAKU_TOKEN",
            "BAKU_TASKS",
            "BAKU_MCP_AUTOSTART",
            "BAKU_CONFIG",
            "BAKU_CACHE_DIR",
            "BAKU_RUNTIME_DIR",
            "BAKU_GPU",
            "HOME",
        ] {
            command.env_remove(key);
        }
        command
            .env("HOME", self.dir.join("home"))
            .env("USERPROFILE", self.dir.join("home"))
            .env("APPDATA", self.dir.join("home/AppData/Roaming"))
            .env("LOCALAPPDATA", self.dir.join("home/AppData/Local"))
            .env("XDG_CACHE_HOME", self.dir.join("home/.cache"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("TEMP", self.dir.join("tmp"))
            .env("TMP", self.dir.join("tmp"))
            .env("BAKU_RUNTIME_DIR", &self.dir)
            .env("BAKU_CONFIG", self.dir.join("config.json"))
            .env("BAKU_GPU", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn ba(&self, session: &str, args: &[&str]) -> Output {
        let mut command = self.command();
        command.args(["--session", session]).args(args);
        command.stdin(Stdio::null());
        command.output().unwrap()
    }

    fn ba_json(&self, session: &str, args: &[&str]) -> Value {
        ok(&self.ba(session, args))
    }

    fn ba_stdin(&self, session: &str, args: &[&str], input: &str) -> Value {
        let mut child = self.command();
        child.args(["--session", session]).args(args);
        let mut child = child.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        ok(&child.wait_with_output().unwrap())
    }

    fn list(&self) -> Value {
        self.ba_json("unused", &["daemon", "list"])
    }

    /// Session names with a running daemon, from the physical view.
    fn running(&self) -> Vec<String> {
        self.list()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|session| session["running"] == true)
            .map(|session| session["session_id"].as_str().unwrap().to_string())
            .collect()
    }

    fn pid(&self, session: &str) -> Option<u64> {
        self.list()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["session_id"] == session && entry["running"] == true)
            .and_then(|entry| entry["pid"].as_u64())
    }

    fn record(&self, session: &str) -> Option<Value> {
        let raw =
            std::fs::read_to_string(self.dir.join("sessions").join(format!("{session}.json")))
                .ok()?;
        serde_json::from_str(&raw).ok()
    }

    /// No record at all: every cleanly closed or never-started name is gone.
    fn assert_clean(&self) {
        let list = self.list();
        assert_eq!(list["count"], 0, "sessions leaked: {list}");
        assert!(self.running().is_empty(), "workers leaked: {list}");
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.ba("unused", &["daemon", "stop", "--all", "--kill"]);
        let _ = std::fs::remove_dir_all(&self.dir);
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

/// Wait until the physical view no longer lists `pid`: portable, unlike `kill(pid, 0)`.
fn wait_pid_gone(pid: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if ba_test_support::process_gone(pid as u32) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("daemon pid {pid} is still alive");
}

fn modern_meta(operation: Option<&str>) -> Value {
    let mut meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "pooled-lifecycle", "version": "1"}
    });
    if let Some(operation) = operation {
        meta["baku.dev/operationId"] = json!(operation);
    }
    meta
}

#[derive(Debug)]
struct Reply {
    value: Value,
    error: bool,
}

impl Reply {
    fn ok(&self) -> &Value {
        assert!(!self.error, "tool failed: {}", self.value);
        &self.value
    }

    fn error(&self) -> &Value {
        assert!(self.error, "expected a tool error: {}", self.value);
        &self.value
    }
}

fn assert_code(reply: &Reply, code: &str) {
    let error = reply.error();
    assert_eq!(error["code"], code, "{error}");
}

fn assert_code_in(reply: &Reply, codes: &[&str]) {
    let error = reply.error();
    let code = error["code"].as_str().unwrap_or_default();
    assert!(codes.contains(&code), "expected {codes:?}, got {error}");
}

/// `ba mcp` over stdio. Modern requests carry metadata every time; legacy uses initialize.
struct Mcp {
    child: Child,
    out: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn spawn(runtime: &Runtime, session: &str, extra: &[(&str, &str)]) -> Self {
        let mut command = runtime.command();
        command.args(["mcp", "--session", session]);
        for &(key, value) in extra {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn ba mcp");
        let out = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            out,
            next: 1,
        }
    }

    fn modern(runtime: &Runtime, session: &str, extra: &[(&str, &str)]) -> Self {
        let mut mcp = Self::spawn(runtime, session, extra);
        let discover = mcp.request("server/discover", json!({}), None);
        assert!(
            discover["result"]["supportedVersions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|version| version == "2026-07-28"),
            "{discover}"
        );
        mcp
    }

    fn legacy(runtime: &Runtime, session: &str) -> Self {
        let mut mcp = Self::spawn(runtime, session, &[]);
        mcp.send(
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"pooled-lifecycle","version":"1"}}}),
        );
        assert_eq!(mcp.until(0)["result"]["protocolVersion"], "2025-06-18");
        mcp.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        mcp
    }

    fn send(&mut self, message: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn until(&mut self, id: u64) -> Value {
        loop {
            let mut line = String::new();
            assert!(self.out.read_line(&mut line).unwrap() > 0, "ba mcp closed");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == json!(id) {
                return message;
            }
        }
    }

    /// A request with the full modern `_meta`, plus `baku.dev/operationId` when keyed.
    fn request(&mut self, method: &str, params: Value, operation: Option<&str>) -> Value {
        let id = self.next;
        self.next += 1;
        let mut params = params;
        params
            .as_object_mut()
            .unwrap()
            .insert("_meta".into(), modern_meta(operation));
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        self.until(id)
    }

    /// Send one modern tool call and return its id, so two processes can have the same
    /// keyed request in flight before either reads a reply.
    fn start_call(&mut self, tool: &str, arguments: Value, operation: Option<&str>) -> u64 {
        let id = self.next;
        self.next += 1;
        self.send(
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
            "name":tool,"arguments":arguments,"_meta":modern_meta(operation)}}),
        );
        id
    }

    fn reply(&mut self, id: u64) -> Reply {
        let response = self.until(id);
        assert!(response["result"].is_object(), "protocol error: {response}");
        Reply {
            error: response["result"]["isError"] == true,
            value: response["result"]["structuredContent"].clone(),
        }
    }

    fn call(&mut self, tool: &str, arguments: Value, operation: Option<&str>) -> Reply {
        let id = self.start_call(tool, arguments, operation);
        self.reply(id)
    }

    fn legacy_call(&mut self, tool: &str, arguments: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
            "name":tool,"arguments":arguments}}),
        );
        let response = self.until(id);
        assert_eq!(response["result"]["isError"], false, "{response}");
        response["result"]["structuredContent"].clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
fn named_reset_and_open_create_while_generated_resets_stay_lazy() {
    let runtime = Runtime::new("named");
    let mut mcp = Mcp::modern(&runtime, "mcp", &[]);

    // A generated reset is a descriptor until the first worker call.
    let lazy = mcp.call("session_reset", json!({}), None);
    let generated = lazy.ok()["session"]
        .as_str()
        .expect("generated session")
        .to_string();
    if lazy.value.get("state").is_some() {
        assert_eq!(lazy.value["state"], "pending", "{lazy:?}");
    }
    assert!(
        runtime.running().is_empty(),
        "a bare reset started a worker: {:?}",
        runtime.running()
    );

    let first = mcp.call(
        "script_run",
        json!({"session": generated, "code": "return C.scene.render.resolution_x"}),
        None,
    );
    assert_eq!(first.ok()["result"], 1920);
    let generated_pid = runtime.pid(&generated).expect("materialized worker");
    let edited = mcp.call(
        "script_run",
        json!({"session": generated, "code": "C.scene.render.resolution_x = 42; return 42"}),
        None,
    );
    assert_eq!(edited.ok()["result"], 42);
    mcp.call("session_shutdown", json!({"session": generated}), None)
        .ok();
    wait_pid_gone(generated_pid);

    // A named reset creates that name; a second reset replaces its scene.
    let named = mcp.call(
        "session_reset",
        json!({"session": "pool-named", "width": 320}),
        None,
    );
    assert_eq!(named.ok()["session"], "pool-named");
    assert_eq!(named.value["resolution"][0], 320);
    let edited = mcp.call(
        "script_run",
        json!({"session": "pool-named", "code": "C.scene.render.resolution_x = 777; return 777"}),
        None,
    );
    assert_eq!(edited.ok()["result"], 777);
    let replaced = mcp.call(
        "session_reset",
        json!({"session": "pool-named", "width": 480}),
        None,
    );
    assert_eq!(replaced.ok()["resolution"][0], 480);
    let after = mcp.call(
        "script_run",
        json!({"session": "pool-named", "code": "return C.scene.render.resolution_x"}),
        None,
    );
    assert_eq!(after.ok()["result"], 480);

    // Save, close, then open the same name again: open creates it where it is absent.
    let file = runtime.dir.join("named.blend");
    let file = file.to_string_lossy().into_owned();
    mcp.call(
        "script_run",
        json!({"session": "pool-named", "code": "C.scene.render.resolution_x = 555; return 555"}),
        None,
    )
    .ok();
    let saved = mcp.call(
        "session_save",
        json!({"session": "pool-named", "path": file}),
        None,
    );
    assert_eq!(saved.ok()["path"], file.as_str());
    let pid = runtime.pid("pool-named").unwrap();
    mcp.call("session_shutdown", json!({"session": "pool-named"}), None)
        .ok();
    wait_pid_gone(pid);
    let opened = mcp.call(
        "session_open",
        json!({"session": "pool-named", "path": file}),
        None,
    );
    assert_eq!(opened.ok()["session"], "pool-named");
    let restored = mcp.call(
        "script_run",
        json!({"session": "pool-named", "code": "return C.scene.render.resolution_x"}),
        None,
    );
    assert_eq!(restored.ok()["result"], 555);
    let pid = runtime.pid("pool-named").unwrap();
    mcp.call("session_shutdown", json!({"session": "pool-named"}), None)
        .ok();
    wait_pid_gone(pid);
    runtime.assert_clean();
}

#[test]
fn cli_and_modern_mcp_edit_one_named_worker_in_both_directions() {
    let runtime = Runtime::new("both");
    let reset = runtime.ba_json("shared", &["session.reset", "--width", "321"]);
    assert_eq!(reset["resolution"][0], 321);
    let pid = runtime.pid("shared").expect("CLI started the worker");

    let mut mcp = Mcp::modern(&runtime, "mcp", &[]);
    let read = mcp.call(
        "script_run",
        json!({"session": "shared", "code": "return C.scene.render.resolution_x"}),
        None,
    );
    assert_eq!(read.ok()["result"], 321);

    mcp.call(
        "script_run",
        json!({"session": "shared", "code": "C.scene.render.resolution_x = 654; return 654"}),
        None,
    )
    .ok();
    let cli = runtime.ba_stdin(
        "shared",
        &["script", "-"],
        "return C.scene.render.resolution_x;",
    );
    assert_eq!(cli["result"], 654);
    assert_eq!(
        runtime.pid("shared"),
        Some(pid),
        "MCP replaced the CLI worker"
    );

    let cli = runtime.ba_stdin(
        "shared",
        &["script", "-"],
        "C.scene.render.resolution_x = 987; return 987;",
    );
    assert_eq!(cli["result"], 987);
    let read = mcp.call(
        "script_run",
        json!({"session": "shared", "code": "return C.scene.render.resolution_x"}),
        None,
    );
    assert_eq!(read.ok()["result"], 987);
    assert_eq!(
        runtime.pid("shared"),
        Some(pid),
        "CLI replaced the MCP worker"
    );

    mcp.call("session_shutdown", json!({"session": "shared"}), None)
        .ok();
    wait_pid_gone(pid);
    runtime.assert_clean();
}

#[test]
fn an_operation_key_replays_after_reconnect_without_rerunning_reset() {
    let runtime = Runtime::new("keys");
    let mut mcp = Mcp::modern(&runtime, "mcp", &[]);
    let first = mcp.call("session_reset", json!({}), Some("reset-1"));
    let generated = first.ok()["session"]
        .as_str()
        .expect("generated session")
        .to_string();
    assert!(
        runtime.running().is_empty(),
        "a keyed bare reset started a worker: {:?}",
        runtime.running()
    );
    mcp.call(
        "script_run",
        json!({"session": generated, "code": "C.scene.render.resolution_x = 987; return 987"}),
        None,
    )
    .ok();
    let pid = runtime.pid(&generated).expect("materialized worker");
    drop(mcp);

    // Same key, same arguments, after the document was edited and the client reconnected:
    // receipt replay, not another reset.
    let mut mcp = Mcp::modern(&runtime, "mcp", &[]);
    let retry = mcp.call("session_reset", json!({}), Some("reset-1"));
    assert_eq!(retry.ok()["session"], generated);
    let kept = mcp.call(
        "script_run",
        json!({"session": generated, "code": "return C.scene.render.resolution_x"}),
        None,
    );
    assert_eq!(kept.ok()["result"], 987, "the retry reset the edited scene");

    // Same key with different arguments is refused, not rerun.
    let clash = mcp.call("session_reset", json!({"width": 640}), Some("reset-1"));
    assert_code(&clash, "INVALID_STATE");
    let message = clash.value["message"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    assert!(
        message.contains("key") || message.contains("operation"),
        "{clash:?}"
    );

    // Clients without metadata control may send the same key as request_key instead.
    let by_field = mcp.call("session_reset", json!({"request_key": "field-1"}), None);
    let field_session = by_field.ok()["session"]
        .as_str()
        .expect("request_key session")
        .to_string();
    assert_ne!(field_session, generated);
    let replay = mcp.call("session_reset", json!({"request_key": "field-1"}), None);
    assert_eq!(replay.ok()["session"], field_session);

    // Metadata and request_key disagree: refuse before starting anything.
    let disagree = mcp.call(
        "session_reset",
        json!({"session": "key-clash", "request_key": "right"}),
        Some("left"),
    );
    assert_code_in(&disagree, &["VALIDATION_ERROR", "INVALID_STATE"]);
    assert!(
        runtime.record("key-clash").is_none(),
        "a rejected key mismatch started key-clash"
    );

    // The field-keyed reset is lazy too: its first worker call materializes it.
    mcp.call(
        "script_run",
        json!({"session": field_session, "code": "return 1"}),
        None,
    )
    .ok();
    let field_pid = runtime.pid(&field_session).unwrap();
    mcp.call("session_shutdown", json!({"session": field_session}), None)
        .ok();
    mcp.call("session_shutdown", json!({"session": generated}), None)
        .ok();
    wait_pid_gone(pid);
    wait_pid_gone(field_pid);
    runtime.assert_clean();
}

#[test]
fn a_closed_name_is_gone_without_starting_or_rebooting_anything() {
    let runtime = Runtime::new("gone");
    let mut mcp = Mcp::modern(&runtime, "mcp", &[]);
    let reset = mcp.call(
        "session_reset",
        json!({"session": "gone", "width": 320}),
        None,
    );
    assert_eq!(reset.ok()["session"], "gone");
    let pid = runtime.pid("gone").unwrap();
    let closed = mcp.call("session_shutdown", json!({"session": "gone"}), None);
    assert_eq!(closed.ok()["bye"], true);
    wait_pid_gone(pid);

    let ping = mcp.call("session_ping", json!({"session": "gone"}), None);
    assert_code(&ping, "NOT_FOUND");
    assert_eq!(ping.error()["retryable"], false, "{ping:?}");
    let script = mcp.call(
        "script_run",
        json!({"session": "gone", "code": "return 1"}),
        None,
    );
    assert_code(&script, "NOT_FOUND");
    // A close receipt may be replayed, but a second shutdown must never start the name.
    let again = mcp.call("session_shutdown", json!({"session": "gone"}), None);
    if again.error {
        assert_code(&again, "NOT_FOUND");
    } else {
        assert_eq!(again.value["bye"], true);
    }
    assert!(runtime.running().is_empty(), "a gone name started a worker");
    let list = mcp.call("session_list", json!({}), None);
    assert_eq!(list.ok()["sessions"], json!([]));
    runtime.assert_clean();
}

#[test]
fn legacy_eof_keeps_a_session_another_caller_adopted() {
    let runtime = Runtime::new("adopt");
    let mut mcp = Mcp::legacy(&runtime, "adopt");
    let ping = mcp.legacy_call("session_ping", json!({}));
    assert_eq!(ping["pong"], true);
    let pid = runtime.pid("adopt").expect("legacy MCP started the worker");

    // The CLI attaches to the same worker through the shared registry.
    let adopter = runtime.ba_json("adopt", &["session.ping"]);
    assert_eq!(adopter["pong"], true);
    assert_eq!(runtime.pid("adopt"), Some(pid));
    drop(mcp);

    // EOF of the client that started it must not shut down an adopted session.
    let after = runtime.ba_json("adopt", &["--no-start", "session.ping"]);
    assert_eq!(after["pong"], true, "legacy EOF closed the adopted session");
    assert_eq!(runtime.pid("adopt"), Some(pid), "the session was restarted");

    let closed = runtime.ba_json("adopt", &["session.shutdown"]);
    assert_eq!(closed["bye"], true);
    wait_pid_gone(pid);
    runtime.assert_clean();
}

#[test]
fn fixed_socket_serves_one_name_and_strict_no_start_spawns_nothing() {
    let runtime = Runtime::new("fixed");
    let reset = runtime.ba_json("fixed", &["session.reset"]);
    assert_eq!(reset["resolution"][0], 1920);
    let record = runtime.record("fixed").expect("running session record");
    let socket = record["socket_path"].as_str().unwrap().to_string();
    let token = record["token"].as_str().unwrap().to_string();
    let fixed = [
        ("BAKU_SOCKET", socket.as_str()),
        ("BAKU_TOKEN", token.as_str()),
    ];
    let mut mcp = Mcp::modern(&runtime, "fixed", &fixed);

    let list = mcp.call("session_list", json!({}), None);
    assert_eq!(list.ok()["sessions"], json!(["fixed"]));
    let read = mcp.call(
        "script_run",
        json!({"session": "fixed", "code": "return C.scene.render.resolution_x"}),
        None,
    );
    assert_eq!(read.ok()["result"], 1920);

    // A fixed socket serves exactly its own name; other names are refused, not started.
    let other = mcp.call(
        "session_reset",
        json!({"session": "other", "width": 320}),
        None,
    );
    assert_code(&other, "INVALID_STATE");
    assert!(runtime.record("other").is_none());
    // No implicit target for an ordinary modern command.
    let missing = mcp.call("script_run", json!({"code": "return 1"}), None);
    assert_code(&missing, "VALIDATION_ERROR");
    assert_eq!(runtime.running(), vec!["fixed".to_string()]);
    drop(mcp);
    // The fixed worker was not started by MCP, so its EOF leaves it alone.
    let after = runtime.ba_json("fixed", &["--no-start", "session.ping"]);
    assert_eq!(after["pong"], true);
    let pid = runtime.pid("fixed").unwrap();
    runtime.ba_json("fixed", &["session.shutdown"]);
    wait_pid_gone(pid);
    runtime.assert_clean();

    // Strict no-start: no modern call may spawn a worker.
    let mut mcp = Mcp::modern(&runtime, "nostart", &[("BAKU_MCP_AUTOSTART", "0")]);
    for (tool, arguments) in [
        ("session_reset", json!({"session": "nostart"})),
        (
            "session_open",
            json!({"session": "nostart", "path": runtime.dir.join("absent-pooled.blend")}),
        ),
        ("session_ping", json!({"session": "nostart"})),
    ] {
        let reply = mcp.call(tool, arguments, None);
        assert_code(
            &reply,
            if tool == "session_ping" {
                "NOT_FOUND"
            } else {
                "INVALID_STATE"
            },
        );
    }
    let fresh = mcp.call("session_reset", json!({}), None);
    assert_code(&fresh, "INVALID_STATE");
    let list = mcp.call("session_list", json!({}), None);
    assert_eq!(list.ok()["sessions"], json!([]));
    assert!(runtime.record("nostart").is_none());
    assert!(runtime.running().is_empty());
    drop(mcp);

    let denied = runtime.ba("nostart", &["--no-start", "session.ping"]);
    assert!(!denied.status.success());
    assert!(runtime.record("nostart").is_none());
    runtime.assert_clean();
}

#[test]
fn two_processes_retrying_one_key_join_on_one_reset() {
    let runtime = Runtime::new("race");
    let mut first = Mcp::modern(&runtime, "race-a", &[]);
    let mut second = Mcp::modern(&runtime, "race-b", &[]);
    let arguments = json!({"session": "raced", "width": 320});
    let a = first.start_call("session_reset", arguments.clone(), Some("race-1"));
    let b = second.start_call("session_reset", arguments, Some("race-1"));
    let (a, b) = (first.reply(a), second.reply(b));

    for reply in [&a, &b] {
        assert_eq!(reply.ok()["session"], "raced");
        assert_eq!(reply.value["resolution"][0], 320);
    }
    // One live claim: a single worker, and the retry replayed instead of resetting again.
    let pid = runtime.pid("raced").expect("one live worker");
    assert_eq!(runtime.running(), vec!["raced".to_string()]);
    let listed = first.call("session_list", json!({}), None);
    assert_eq!(listed.ok()["sessions"], json!(["raced"]));
    let seen = first.call("session_info", json!({"session": "raced"}), None);
    assert_eq!(seen.ok()["pid"].as_u64(), Some(pid));
    assert_eq!(
        seen.value["command_count"], 1,
        "the retry reset the scene again"
    );
    let attached = second.call("session_info", json!({"session": "raced"}), None);
    assert_eq!(
        attached.ok()["pid"].as_u64(),
        Some(pid),
        "the retry attached to another worker"
    );

    second
        .call("session_shutdown", json!({"session": "raced"}), None)
        .ok();
    wait_pid_gone(pid);
    runtime.assert_clean();
}

#[test]
fn a_keyed_reset_retries_after_its_pre_send_failure_is_fixed() {
    let runtime = Runtime::new("retry");
    let blocked = runtime.dir.join("blocked");
    std::fs::write(&blocked, b"").unwrap();
    // A cache directory under a regular file fails daemon boot: nothing is sent and no
    // scene exists, yet the failure was recorded under the key.
    runtime.config(json!({"cache_dir": blocked.join("cache")}));
    let mut mcp = Mcp::modern(&runtime, "mcp", &[]);
    let arguments = json!({"session": "retried", "width": 320});
    let failed = mcp.call("session_reset", arguments.clone(), Some("boot-1"));
    assert_code(&failed, "DAEMON_ERROR");
    assert!(
        failed.value["message"]
            .as_str()
            .unwrap_or_default()
            .contains("shader cache"),
        "{failed:?}"
    );
    assert!(
        runtime.record("retried").is_none(),
        "the boot failure registered a session"
    );

    // The same key, root and arguments run now that the config is fixed.
    runtime.config(json!({}));
    let retried = mcp.call("session_reset", arguments, Some("boot-1"));
    assert_eq!(retried.ok()["resolution"][0], 320);
    let pid = runtime
        .pid("retried")
        .expect("the retry started the worker");
    assert_eq!(runtime.running(), vec!["retried".to_string()]);
    mcp.call("session_shutdown", json!({"session": "retried"}), None)
        .ok();
    wait_pid_gone(pid);
    runtime.assert_clean();
}

#[test]
fn schema_without_a_session_uses_a_live_worker_and_never_starts_one() {
    let runtime = Runtime::new("schema");
    let mut mcp = Mcp::modern(&runtime, "mcp", &[]);
    // No live worker to answer from: fail without starting one.
    let absent = mcp.call("schema_search", json!({"query": "Principled"}), None);
    assert!(
        absent.error,
        "a sessionless schema call answered with no live worker: {absent:?}"
    );
    assert!(
        runtime.running().is_empty(),
        "a sessionless schema call started a worker: {:?}",
        runtime.running()
    );

    let reset = runtime.ba_json("schema-live", &["session.reset", "--width", "320"]);
    assert_eq!(reset["resolution"][0], 320);
    let pid = runtime.pid("schema-live").unwrap();

    // The index is the same for every scene, so any live worker answers.
    let found = mcp.call("schema_search", json!({"query": "Principled"}), None);
    assert!(
        !found.ok()["items"].as_array().unwrap().is_empty(),
        "{found:?}"
    );
    let described = mcp.call("schema_describe", json!({"id": "Mesh"}), None);
    assert_eq!(described.ok()["kind"], "struct");
    assert_eq!(
        runtime.pid("schema-live"),
        Some(pid),
        "a schema call started another worker"
    );
    assert_eq!(runtime.running(), vec!["schema-live".to_string()]);

    runtime.ba_json("schema-live", &["session.shutdown"]);
    wait_pid_gone(pid);
    runtime.assert_clean();
}

#[test]
fn broken_config_never_starts_a_default_worker_or_poisons_the_key() {
    let runtime = Runtime::new("bad-config");
    let mut mcp = Mcp::modern(&runtime, "mcp", &[]);
    let args = json!({"session":"retry-config"});
    std::fs::write(runtime.dir.join("config.json"), "{").unwrap();
    let failure = mcp.call("session_reset", args.clone(), Some("config-retry"));
    assert_code(&failure, "DAEMON_ERROR");
    assert!(runtime.record("retry-config").is_none());
    runtime.config(json!({}));
    mcp.call("session_reset", args.clone(), Some("config-retry"))
        .ok();
    mcp.call("session_shutdown", args, None).ok();
    runtime.assert_clean();
}
