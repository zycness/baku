//! M-POOL-1: a pooled stdio server retries session creation without leaking workers.
//!
//! One modern (2026-07-28) "ba mcp" process in its own runtime root and a small reference
//! model of sessions and operation receipts. Every reset attempt says what the model expects:
//! a named reset reuses one worker, an anonymous reset without a key is a new pending document,
//! a repeated key replays its stored session, and the same key with different arguments is
//! refused before anything starts. A keyed reset left in flight on one MCP process while a
//! second process replays its key must answer the first one's session, not start a second
//! worker. After every step the live workers must be exactly the names the model knows, and a
//! replay or clash must not change one PID.
//!
//! The leak is what the trial is about: repeated reset delivery after a lost reply (including
//! across a new MCP process) must not start a second Blender for the same logical call, and
//! Finish must leave no running session, life lock, socket or record behind.

use crate::harness::daemon::{TrialDir, bin_tool, trial_dir};
use crate::harness::{AppTest, Choice, Ctx};
use ba_supervisor::{Liveness, life_lock_path, probe, socket_path_for};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use tear_host::{Failure, GenDesc, TestInfo, g};

const VERSION: &str = "2026-07-28";
/// How long one reply may take: a silent server fails the step instead of stalling the trial.
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

fn fail(name: impl Into<String>, msg: impl Into<String>) -> Failure {
    Failure::assert(name, msg)
}

fn meta(operation: Option<&str>) -> Value {
    let mut meta = json!({
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "ba-tear", "version": "0"},
    });
    if let Some(operation) = operation {
        meta["baku.dev/operationId"] = json!(operation);
    }
    meta
}

/// One tools/call reply: structuredContent, or the error object.
struct Call {
    value: Value,
    error: bool,
}

impl Call {
    fn session(&self) -> Result<String, Failure> {
        self.value["session"]
            .as_str()
            .filter(|session| !session.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                fail(
                    "M-POOL-1@reply",
                    format!("session_reset named no session: {}", self.value),
                )
            })
    }
}

/// A "ba mcp" child in modern mode. Requests carry the stateless metadata every time; responses
/// are matched by id so a notification cannot be mistaken for one. A reader thread feeds them,
/// so every wait has a deadline.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<io::Result<String>>,
    next: u64,
}

impl Mcp {
    fn start(ba: &Path, dir: &Path, root: &Path) -> Result<Self, Failure> {
        let home = dir.join("home");
        let mut command = Command::new(ba);
        command
            .args(["mcp", "--session", "pooled"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("BAKU_RUNTIME_DIR", root)
            .env("BAKU_CONFIG", dir.join("config.json"))
            .env("BAKU_GPU", "0")
            .env("BAKU_MCP_AUTOSTART", "1")
            .env_remove("BAKU_SESSION")
            .env_remove("BAKU_SOCKET")
            .env_remove("BAKU_TOKEN")
            .env_remove("BAKU_TASKS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Windows resolves config, state and the home folder from these; HOME wins for Baku, but
        // Blender and the CLI read the Windows variables directly.
        #[cfg(windows)]
        command
            .env("USERPROFILE", &home)
            .env("BAKU_STATE_DIR", home.join(".local/share"))
            .env("APPDATA", home.join(".config"))
            .env("LOCALAPPDATA", home.join(".local/share"));
        let mut child = command.spawn().map_err(|e| {
            fail(
                "M-POOL-1@mcp-start",
                format!("spawn {} mcp: {e}", ba.display()),
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| fail("M-POOL-1@mcp-start", "ba mcp child has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| fail("M-POOL-1@mcp-start", "ba mcp child has no stdout"))?;
        let (sender, lines) = mpsc::channel();
        // Detached: it ends at EOF, and a worker that outlives the child may hold the pipe.
        let _reader = std::thread::spawn(move || {
            let mut out = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match out.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if sender.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        });
        let mut mcp = Self {
            child,
            stdin: Some(stdin),
            lines,
            next: 0,
        };
        // tools/list selects modern mode and needs no session.
        let reply = mcp.request("tools/list", json!({"_meta": meta(None)}))?;
        if reply.get("error").is_some() {
            return Err(fail(
                "M-POOL-1@mcp-start",
                format!("tools/list failed in modern mode: {reply}"),
            ));
        }
        let has_reset = reply["result"]["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|tool| tool["name"] == json!("session_reset"));
        if !has_reset {
            return Err(fail(
                "M-POOL-1@mcp-start",
                "the modern catalog has no session_reset",
            ));
        }
        Ok(mcp)
    }

    /// Writes one request and returns its id, leaving the reply unread.
    fn send(&mut self, method: &str, params: Value) -> Result<u64, Failure> {
        self.next += 1;
        let id = self.next;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| fail("M-POOL-1@mcp", "ba mcp stdin is closed"))?;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        }))
        .map_err(|e| fail("M-POOL-1@mcp", e.to_string()))?;
        writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .map_err(|e| fail("M-POOL-1@mcp", format!("write to ba mcp: {e}")))?;
        Ok(id)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        let id = self.send(method, params)?;
        self.wait(id)
    }

    /// The reply to id, skipping notifications; none within the deadline is a failure.
    fn wait(&mut self, id: u64) -> Result<Value, Failure> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let line = match self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Ok(line)) => line,
                Ok(Err(error)) => {
                    return Err(fail("M-POOL-1@mcp", format!("read from ba mcp: {error}")));
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(fail(
                        "M-POOL-1@mcp",
                        format!(
                            "ba mcp did not answer {id} within {}s",
                            REPLY_TIMEOUT.as_secs()
                        ),
                    ));
                }
                // Disconnected: the child closed its stdout.
                Err(_) => {
                    return Err(fail("M-POOL-1@mcp", "ba mcp closed stdout before replying"));
                }
            };
            let reply: Value = serde_json::from_str(line.trim()).map_err(|e| {
                fail(
                    "M-POOL-1@mcp",
                    format!("ba mcp wrote a non-JSON line {line:?}: {e}"),
                )
            })?;
            if reply.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(reply);
            }
            if reply.get("method").is_none() {
                return Err(fail(
                    "M-POOL-1@mcp",
                    format!("unexpected frame while waiting for {id}: {reply}"),
                ));
            }
        }
    }

    fn call(
        &mut self,
        tool: &str,
        arguments: Value,
        operation: Option<&str>,
    ) -> Result<Call, Failure> {
        let id = self.start_call(tool, arguments, operation)?;
        let reply = self.wait(id)?;
        if reply.get("error").is_some() {
            return Ok(Call {
                value: reply,
                error: true,
            });
        }
        let result = reply["result"].clone();
        Ok(Call {
            value: result["structuredContent"].clone(),
            error: result["isError"] == json!(true),
        })
    }

    /// Sends one tool call and returns its id, leaving the reply unread.
    fn start_call(
        &mut self,
        tool: &str,
        arguments: Value,
        operation: Option<&str>,
    ) -> Result<u64, Failure> {
        let params = json!({
            "name": tool,
            "arguments": arguments,
            "_meta": meta(operation),
        });
        self.send("tools/call", params)
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().ok().flatten().is_none() {
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
struct Attempt {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    width: Option<i64>,
}

impl Attempt {
    fn arguments(&self) -> Value {
        let mut args = json!({});
        if let Some(name) = &self.name {
            args["session"] = json!(name);
        }
        if let Some(key) = &self.key {
            args["request_key"] = json!(key);
        }
        if let Some(width) = self.width {
            args["width"] = json!(width);
        }
        args
    }

    fn fingerprint(&self) -> Value {
        json!({"name": self.name, "width": self.width})
    }
}

#[derive(Clone)]
struct Receipt {
    fingerprint: Value,
    session: String,
}

struct App {
    _trial: TrialDir,
    ba: PathBuf,
    dir: PathBuf,
    root: PathBuf,
    mcp: Option<Mcp>,
    sessions: BTreeMap<String, ()>,
    receipts: BTreeMap<String, Receipt>,
    last: Option<Attempt>,
}

impl App {
    /// Live daemons from their life locks, without probing a socket: a record whose lock is
    /// held is exactly a running worker (the record itself is written after the lock).
    fn live(&self) -> BTreeMap<String, u32> {
        let Ok(entries) = std::fs::read_dir(self.root.join("sessions")) else {
            return BTreeMap::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    return None;
                }
                let name = path.file_stem()?.to_str()?.to_string();
                match probe(&life_lock_path(&self.root, &name)) {
                    Liveness::Alive(Some(holder)) => Some((name, holder.pid)),
                    _ => None,
                }
            })
            .collect()
    }

    fn call(&mut self, tool: &str, args: Value, operation: Option<&str>) -> Result<Call, Failure> {
        let mcp = self
            .mcp
            .as_mut()
            .ok_or_else(|| fail("M-POOL-1@mcp", "the pooled server is not running"))?;
        mcp.call(tool, args, operation)
    }

    fn reset(&mut self, attempt: &Attempt) -> Result<Value, Failure> {
        self.last = Some(attempt.clone());
        let before = self.live();
        let fingerprint = attempt.fingerprint();
        if let Some(key) = &attempt.key
            && let Some(receipt) = self.receipts.get(key).cloned()
        {
            let call = self.call("session_reset", attempt.arguments(), Some(key))?;
            if receipt.fingerprint != fingerprint {
                if !call.error {
                    return Err(fail(
                        "M-POOL-1@key-clash",
                        format!(
                            "key {key} with different arguments reset again: {}",
                            call.value
                        ),
                    ));
                }
                if call.value["code"] != json!("INVALID_STATE") {
                    return Err(fail(
                        "M-POOL-1@key-clash",
                        format!("key {key} clash gave the wrong error: {}", call.value),
                    ));
                }
                if self.live() != before {
                    return Err(fail(
                        "M-POOL-1@key-clash",
                        format!("key {key} clash changed the live workers"),
                    ));
                }
                return Ok(json!({"code": "INVALID_STATE"}));
            }
            if call.error {
                return Err(fail(
                    "M-POOL-1@key-replay",
                    format!("key {key} replay failed: {}", call.value),
                ));
            }
            let session = call.session()?;
            if session != receipt.session {
                return Err(fail(
                    "M-POOL-1@key-replay",
                    format!(
                        "key {key} replayed session {session}, not {}",
                        receipt.session
                    ),
                ));
            }
            if self.live() != before {
                return Err(fail(
                    "M-POOL-1@key-replay",
                    format!("key {key} replay changed the live workers"),
                ));
            }
            return Ok(json!({"session": session, "replayed": true}));
        }
        let call = self.call("session_reset", attempt.arguments(), attempt.key.as_deref())?;
        if call.error {
            return Err(fail(
                "M-POOL-1@reset",
                format!("reset {} failed: {}", attempt.arguments(), call.value),
            ));
        }
        let session = call.session()?;
        if let Some(name) = &attempt.name
            && name != &session
        {
            return Err(fail(
                "M-POOL-1@reset",
                format!("named reset {name} answered session {session}"),
            ));
        }
        if attempt.name.is_none() && self.sessions.contains_key(&session) {
            return Err(fail(
                "M-POOL-1@generated",
                format!("a bare reset reused the existing session {session}"),
            ));
        }
        if let Some(key) = &attempt.key {
            self.receipts.insert(
                key.clone(),
                Receipt {
                    fingerprint,
                    session: session.clone(),
                },
            );
        }
        self.sessions.insert(session.clone(), ());
        let after = self.live();
        if attempt.name.is_none() && after.contains_key(&session) {
            return Err(fail(
                "M-POOL-1@pending",
                format!("an unnamed reset started a worker for {session}"),
            ));
        }
        if let (Some(name), Some(pid)) = (&attempt.name, before.get(&session))
            && after.get(name) != Some(pid)
        {
            return Err(fail(
                "M-POOL-1@worker",
                format!(
                    "named reset {name} replaced worker pid {pid} with {:?}",
                    after.get(name)
                ),
            ));
        }
        for name in after.keys() {
            if !self.sessions.contains_key(name) {
                return Err(fail(
                    "M-POOL-1@worker-leak",
                    format!("session {name} runs but no reset returned it"),
                ));
            }
        }
        Ok(json!({"session": session}))
    }

    /// Replaces the MCP process, keeping the workers.
    fn restart(&mut self) -> Result<(), Failure> {
        self.mcp = None;
        self.mcp = Some(Mcp::start(&self.ba, &self.dir, &self.root)?);
        Ok(())
    }

    fn reconnect(&mut self) -> Result<(), Failure> {
        let before = self.live();
        self.restart()?;
        let after = self.live();
        if after != before {
            return Err(fail(
                "M-POOL-1@eof",
                format!("a new MCP process changed the live workers: {before:?} -> {after:?}"),
            ));
        }
        Ok(())
    }

    /// Reconnects with a keyed reset in flight: its reply is never read, and the replay in the
    /// new process must answer that reset's session, not start a second worker.
    fn reset_in_flight(&mut self, attempt: &Attempt) -> Result<Value, Failure> {
        let key = attempt
            .key
            .clone()
            .ok_or_else(|| fail("M-POOL-1@inflight", "an in-flight reset has no request key"))?;
        let before = self.live();
        let mut old = self
            .mcp
            .take()
            .ok_or_else(|| fail("M-POOL-1@mcp", "the pooled server is not running"))?;
        old.start_call("session_reset", attempt.arguments(), Some(key.as_str()))?;
        self.mcp = Some(Mcp::start(&self.ba, &self.dir, &self.root)?);
        let reply = self.reset(attempt);
        drop(old);
        let reply = reply?;
        if let Some(name) = &attempt.name
            && let Some(pid) = before.get(name)
            && self.live().get(name) != Some(pid)
        {
            return Err(fail(
                "M-POOL-1@inflight-worker",
                format!(
                    "in-flight reset {name} replaced worker pid {pid} with {:?}",
                    self.live().get(name)
                ),
            ));
        }
        Ok(reply)
    }

    fn assert_no_leak(&self) -> Result<(), Failure> {
        let live = self.live();
        for name in live.keys() {
            if !self.sessions.contains_key(name) {
                return Err(fail(
                    "M-POOL-1@worker-leak",
                    format!("session {name} runs but no reset returned it"),
                ));
            }
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Failure> {
        let mut names: Vec<String> = self.sessions.keys().cloned().collect();
        for name in self.live().keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        if let Some(mcp) = self.mcp.as_mut() {
            for name in &names {
                let _ = mcp.call("session_shutdown", json!({"session": name}), None)?;
            }
        }
        self.mcp = None;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if self.live().is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(fail(
                    "M-POOL-1@leak",
                    format!("workers still run after shutdown: {:?}", self.live()),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for name in &names {
            if matches!(probe(&life_lock_path(&self.root, name)), Liveness::Alive(_)) {
                return Err(fail(
                    "M-POOL-1@leak",
                    format!("session {name} still holds its life lock"),
                ));
            }
            if self
                .root
                .join("sessions")
                .join(format!("{name}.json"))
                .exists()
            {
                return Err(fail(
                    "M-POOL-1@leak",
                    format!("session {name} left its record behind"),
                ));
            }
            if socket_path_for(&self.root, name).exists() {
                return Err(fail(
                    "M-POOL-1@leak",
                    format!("session {name} left its socket behind"),
                ));
            }
        }
        Ok(())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.mcp = None;
        let mut stop = Command::new(&self.ba);
        stop.args(["daemon", "stop", "--all", "--kill"])
            .env("HOME", self.dir.join("home"))
            .env("BAKU_RUNTIME_DIR", &self.root)
            .env("BAKU_CONFIG", self.dir.join("config.json"))
            .env("BAKU_GPU", "0")
            .env_remove("BAKU_SESSION")
            .env_remove("BAKU_SOCKET")
            .env_remove("BAKU_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        stop.env("USERPROFILE", self.dir.join("home"))
            .env("BAKU_STATE_DIR", self.dir.join("home/.local/share"))
            .env("APPDATA", self.dir.join("home/.config"))
            .env("LOCALAPPDATA", self.dir.join("home/.local/share"));
        let _ = stop.status();
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "op")]
enum Op {
    Reset {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        width: Option<i64>,
    },
    /// A keyed reset whose reply is never read, replayed by a second MCP process.
    ResetInFlight {
        #[serde(default)]
        name: Option<String>,
        key: String,
        #[serde(default)]
        width: Option<i64>,
    },
    Retry,
    Reconnect,
}

fn reset_gen() -> GenDesc {
    g::object([
        ("op", g::constant("Reset")),
        (
            "name",
            g::one_of([g::constant(Value::Null), g::element(["pool-a", "pool-b"])]),
        ),
        (
            "key",
            g::one_of([g::constant(Value::Null), g::element(["k1", "k2", "k3"])]),
        ),
        (
            "width",
            g::one_of([g::constant(Value::Null), g::int(320, 640)]),
        ),
    ])
}

fn inflight_gen() -> GenDesc {
    g::object([
        ("op", g::constant("ResetInFlight")),
        (
            "name",
            g::one_of([g::constant(Value::Null), g::element(["pool-a", "pool-b"])]),
        ),
        ("key", g::element(["k1", "k2", "k3"])),
        (
            "width",
            g::one_of([g::constant(Value::Null), g::int(320, 640)]),
        ),
    ])
}

struct Pooled;

impl AppTest for Pooled {
    type App = App;
    type Action = Op;
    type Reply = Value;
    type State = Value;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "pooled".into(),
            description: Some(
                "M-POOL-1: pooled stdio reset retries replay a key without a second worker".into(),
            ),
            max_steps: Some(9),
            ..Default::default()
        }
    }

    fn open(&self, ctx: &mut Ctx<Value>) -> Result<App, Failure> {
        let trial = trial_dir(&ctx.host, "pooled-reset")?;
        let dir = trial.path().to_path_buf();
        for sub in ["home/.config", "home/.cache", "home/.local/share"] {
            std::fs::create_dir_all(dir.join(sub))
                .map_err(|e| fail("M-POOL-1@setup", e.to_string()))?;
        }
        std::fs::write(
            dir.join("config.json"),
            "{\"gpu\":false,\"idle_shutdown_secs\":0}\n",
        )
        .map_err(|e| fail("M-POOL-1@setup", e.to_string()))?;
        let root = dir.join("rt");
        let ba = bin_tool("ba")?;
        let mcp = Mcp::start(&ba, &dir, &root)?;
        Ok(App {
            _trial: trial,
            ba,
            dir,
            root,
            mcp: Some(mcp),
            sessions: BTreeMap::new(),
            receipts: BTreeMap::new(),
            last: None,
        })
    }

    fn choices(&self, _app: &App, _ctx: &Ctx<Value>) -> Vec<Choice<Op>> {
        vec![
            Choice::generated("reset", reset_gen()).weight(5),
            Choice::exact(Op::Retry).weight(3),
            Choice::generated("inflight", inflight_gen()).weight(3),
            Choice::exact(Op::Reconnect).weight(1),
        ]
    }

    fn act(&self, app: &mut App, action: Op, _ctx: &mut Ctx<Value>) -> Result<Value, Failure> {
        match action {
            Op::Reset { name, key, width } => app.reset(&Attempt { name, key, width }),
            Op::ResetInFlight { name, key, width } => app.reset_in_flight(&Attempt {
                name,
                key: Some(key),
                width,
            }),
            Op::Retry => match app.last.clone() {
                Some(attempt) => app.reset(&attempt),
                None => Ok(json!("no attempt to retry")),
            },
            Op::Reconnect => {
                app.reconnect()?;
                Ok(json!("reconnected"))
            }
        }
    }

    fn check(&self, app: &App, _ctx: &Ctx<Value>) -> Result<(), Failure> {
        app.assert_no_leak()
    }

    fn observe(&self, app: &App) -> Value {
        json!({"sessions": app.sessions.keys().collect::<Vec<_>>()})
    }

    fn finish(&self, app: &mut App, _ctx: &mut Ctx<Value>) -> Result<(), Failure> {
        app.stop()
    }
}

pub fn tests() -> Vec<Box<dyn tear_host::ErasedTest>> {
    vec![crate::harness::test(Pooled)]
}
