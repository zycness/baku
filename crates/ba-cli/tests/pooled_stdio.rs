//! One `ba mcp` stdio process with several requests in flight at once, against live GPU-free
//! daemons: a blocking task `wait` is woken by `task` from the same process; a `job_wait` on A
//! leaves the process free to edit B, ping, and cancel only that wait while its job lives on;
//! and stdin EOF exits while a wait is parked, without taking the daemon down with it.
//!
//! Every read has a deadline and every wait is ended by the test, so a transport that handles
//! messages serially fails here instead of hanging the suite. Sessions are created without
//! names so this test does not also depend on named create/replace.
//!
//! Nothing here asserts on a quiet window: a later reply orders what came before it. A queued
//! save must finish before the shutdown behind it, an id reused right after its reply must
//! answer as the new request, and a legacy process whose stdout breaks must exit with an error
//! before running a call written after the reply it could not write.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// Generous for a Blender boot and a daemon's work; a broken implementation fails here instead
/// of hanging the suite.
const TIMEOUT: Duration = Duration::from_secs(120);
/// A frame that should arrive at once (a parked wait's first progress, a control reply).
const PROMPT: Duration = Duration::from_secs(20);
/// After stdin EOF the process should stop at once, not wait for the parked job.
const EOF_EXIT: Duration = Duration::from_secs(10);

/// A runtime, HOME and config of its own; Drop stops every daemon in it and removes it.
struct Runtime {
    dir: PathBuf,
}

impl Runtime {
    fn new(tag: &str) -> Self {
        let dir = ba_protocol::transport::test_root()
            .join(format!("ba-pooled-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in [
            "home/.config",
            "home/.cache",
            "home/.local/share",
            "home/AppData/Roaming",
            "home/AppData/Local",
            "tmp",
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("config.json"), "{}").unwrap();
        Self { dir }
    }

    /// A `ba mcp` command, cut off from the caller's HOME, runtime, config and GPU.
    fn command(&self, autostart: bool) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        let wrapper = self.dir.join("worker");
        if wrapper.is_file() {
            command
                .env("BAKU_DAEMON_BIN", wrapper)
                .env_remove("BAKU_GPU_SLOT_PREFIX");
        }
        command
            .args(["mcp", "--session", "pooled"])
            .env("HOME", self.dir.join("home"))
            .env("USERPROFILE", self.dir.join("home"))
            .env("APPDATA", self.dir.join("home/AppData/Roaming"))
            .env("LOCALAPPDATA", self.dir.join("home/AppData/Local"))
            .env("XDG_CONFIG_HOME", self.dir.join("home/.config"))
            .env("XDG_CACHE_HOME", self.dir.join("home/.cache"))
            .env("XDG_DATA_HOME", self.dir.join("home/.local/share"))
            .env("TEMP", self.dir.join("tmp"))
            .env("TMP", self.dir.join("tmp"))
            .env("BAKU_RUNTIME_DIR", self.dir.join("runtime"))
            .env("BAKU_CONFIG", self.dir.join("config.json"))
            .env("BAKU_GPU", "0")
            .env("BAKU_MCP_AUTOSTART", if autostart { "1" } else { "0" })
            .env_remove("BAKU_TASKS")
            .env_remove("BAKU_SOCKET")
            .env_remove("BAKU_TOKEN")
            .env_remove("BAKU_SESSION")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ba"))
            .args(["daemon", "stop", "--all", "--kill"])
            .env("BAKU_RUNTIME_DIR", self.dir.join("runtime"))
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The modern (2026-07-28) metadata every direct request carries.
fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "pooled-stdio-test", "version": "1"},
    })
}

/// [`meta`] plus the progress token that makes a call report that it still works.
fn progress_meta(token: &str) -> Value {
    let mut meta = meta();
    meta["progressToken"] = json!(token);
    meta
}

/// `ba mcp` over stdio, with a reader thread so every wait can have a deadline.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: Receiver<Value>,
    /// Frames read while waiting for another id: progress, and any late response (a cancelled
    /// one included). Responses a test asked for are returned to it, not stored here.
    seen: Vec<Value>,
    /// The reader stops (dropping stdout, and with it the child's pipe) once it has read the
    /// response to this id, so the child's next write fails as a client that went away does.
    close_after: Arc<AtomicU64>,
}

impl Mcp {
    /// Spawn `ba mcp` with a reader thread; the era is selected by the caller.
    fn spawn(runtime: &Runtime, autostart: bool) -> Self {
        let mut child = runtime.command(autostart).spawn().expect("spawn ba mcp");
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        let (tx, frames) = channel();
        let close_after = Arc::new(AtomicU64::new(u64::MAX));
        let stop_at = close_after.clone();
        std::thread::spawn(move || {
            let mut out = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match out.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                if line.trim().is_empty() {
                    continue;
                }
                let frame: Value =
                    serde_json::from_str(&line).expect("ba mcp wrote a line that is not JSON");
                let close = frame.get("method").is_none()
                    && frame["id"].as_u64() == Some(stop_at.load(Ordering::SeqCst));
                if tx.send(frame).is_err() {
                    return;
                }
                if close {
                    return;
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            frames,
            seen: Vec::new(),
            close_after,
        }
    }

    /// Start `ba mcp` and select modern mode with `tools/list`, which needs no session.
    fn start(runtime: &Runtime, autostart: bool) -> Self {
        let mut mcp = Self::spawn(runtime, autostart);
        mcp.send(json!({
            "jsonrpc": "2.0", "id": 0, "method": "tools/list", "params": {"_meta": meta()}
        }));
        let (catalog, _) = mcp.recv_until(0, TIMEOUT);
        assert!(
            catalog["result"]["tools"].is_array(),
            "tools/list failed in modern mode: {catalog}"
        );
        mcp
    }

    /// Start `ba mcp` as a legacy client, which initializes once and then calls tools in order.
    fn start_legacy(runtime: &Runtime, autostart: bool) -> Self {
        let mut mcp = Self::spawn(runtime, autostart);
        mcp.send(json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "pooled-stdio-legacy", "version": "1"},
            }
        }));
        let (hello, _) = mcp.recv_until(0, TIMEOUT);
        assert_eq!(hello["result"]["protocolVersion"], "2025-06-18", "{hello}");
        mcp.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    /// Close this process's stdout pipe after the response to `id` has been read.
    fn close_stdout_after(&self, id: u64) {
        self.close_after.store(id, Ordering::SeqCst);
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("ba mcp stdin is closed");
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn send_call(&mut self, id: u64, tool: &str, arguments: Value, meta: Value) {
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments, "_meta": meta}
        }));
    }

    /// A tools/call with no concurrency around it; panics on a tool error.
    fn call(&mut self, id: u64, tool: &str, arguments: Value, meta: Value) -> (Value, Vec<Value>) {
        self.send_call(id, tool, arguments, meta);
        let (response, notes) = self.recv_until(id, TIMEOUT);
        assert_eq!(
            response["result"]["isError"], false,
            "tools/call {tool} failed: {response}"
        );
        (response["result"]["structuredContent"].clone(), notes)
    }

    /// A legacy tools/call (no metadata, ordered on the connection), unanswered.
    fn send_call_legacy(&mut self, id: u64, tool: &str, arguments: Value) {
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        }));
    }

    /// A legacy tools/call, awaited; panics on a tool error.
    fn legacy_call(&mut self, id: u64, tool: &str, arguments: Value) -> Value {
        self.send_call_legacy(id, tool, arguments);
        let (response, _) = self.recv_until(id, TIMEOUT);
        assert_eq!(
            response["result"]["isError"], false,
            "legacy tools/call {tool} failed: {response}"
        );
        response["result"]["structuredContent"].clone()
    }

    /// The response to `id`, with the frames that arrived before it.
    fn recv_until(&mut self, id: u64, timeout: Duration) -> (Value, Vec<Value>) {
        let until = Instant::now() + timeout;
        let mut notes = Vec::new();
        loop {
            let left = until.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "no response to request {id} within {timeout:?}; saw {notes:?}"
            );
            let frame = match self.frames.recv_timeout(left) {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("no response to request {id} within {timeout:?}; saw {notes:?}")
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("ba mcp closed before answering request {id}")
                }
            };
            if frame.get("method").is_none() && frame["id"] == json!(id) {
                return (frame, notes);
            }
            self.seen.push(frame.clone());
            notes.push(frame);
        }
    }

    /// The responses to all of `ids`, in arrival order, with the frames that arrived around
    /// them. Used where two requests are live at once and either may answer first.
    fn recv_all(&mut self, ids: &[u64], timeout: Duration) -> (Vec<Value>, Vec<Value>) {
        let until = Instant::now() + timeout;
        let mut responses = Vec::new();
        let mut notes = Vec::new();
        while responses.len() < ids.len() {
            let left = until.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "only {} of {ids:?} answered within {timeout:?}; saw {responses:?}",
                responses.len()
            );
            let frame = match self.frames.recv_timeout(left) {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Timeout) => panic!(
                    "only {} of {ids:?} answered within {timeout:?}; saw {responses:?}",
                    responses.len()
                ),
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("ba mcp closed before answering all of {ids:?}")
                }
            };
            if frame.get("method").is_none()
                && frame["id"].as_u64().is_some_and(|id| ids.contains(&id))
            {
                responses.push(frame);
            } else {
                self.seen.push(frame.clone());
                notes.push(frame);
            }
        }
        (responses, notes)
    }

    /// The first `notifications/progress` with `token`; everything before it is kept.
    fn expect_progress(&mut self, token: &str, timeout: Duration) -> Value {
        let until = Instant::now() + timeout;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "no progress notification for {token:?} within {timeout:?}"
            );
            let frame = match self.frames.recv_timeout(left) {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("no progress notification for {token:?} within {timeout:?}")
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("ba mcp closed before progress on {token:?}")
                }
            };
            if is_progress(&frame, token) {
                return frame;
            }
            self.seen.push(frame);
        }
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    fn wait_for_exit(&mut self, deadline: Duration) -> ExitStatus {
        let until = Instant::now() + deadline;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < until,
                "ba mcp did not exit within {deadline:?} after stdin EOF"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        self.close_stdin();
        let until = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().unwrap().is_none() {
            if Instant::now() > until {
                let _ = self.child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.wait();
    }
}

fn is_progress(frame: &Value, token: &str) -> bool {
    frame["method"] == "notifications/progress"
        && frame["params"]["progressToken"].as_str() == Some(token)
}

fn progress_seqs(frames: &[Value], token: &str) -> Vec<u64> {
    frames
        .iter()
        .filter(|frame| is_progress(frame, token))
        .filter_map(|frame| frame["params"]["progress"].as_u64())
        .collect()
}

fn progress_count(frames: &[Value], token: &str) -> usize {
    frames
        .iter()
        .filter(|frame| is_progress(frame, token))
        .count()
}

fn response(responses: &[Value], id: u64) -> &Value {
    responses
        .iter()
        .find(|frame| frame["id"] == json!(id))
        .unwrap_or_else(|| panic!("no response {id} in {responses:?}"))
}

/// A cancelled request may get no frame at all, but any frame it does get must not report
/// work: no late success result, however the transport words the cancellation.
fn assert_no_work_for(mcp: &Mcp, id: u64, why: &str) {
    for frame in &mcp.seen {
        if frame["id"] == json!(id) {
            assert!(
                frame["error"].is_object() || frame["result"]["isError"] == json!(true),
                "{why}: request {id} still answered: {frame}"
            );
        }
    }
}

fn assert_running(view: &Value) {
    assert!(
        matches!(view["state"].as_str(), Some("queued" | "running")),
        "the job ended before the test's next step: {view}"
    );
}

/// A background script that holds the session until `path` exists (or a minute passes), so the
/// test, not a timer, decides when the job ends.
fn hold_until_file(path: &Path) -> String {
    let path = serde_json::to_string(path.to_str().unwrap()).unwrap();
    format!(
        "const stop = Date.now() + 60000;\n\
         while (Date.now() < stop && !fs.exists({path})) {{}}\n\
         return fs.exists({path}) ? 'done' : 'timeout';\n"
    )
}

#[test]
fn a_task_wakes_a_parked_wait_on_one_stdio_pid() {
    let runtime = Runtime::new("wait");
    let mut mcp = Mcp::start(&runtime, true);
    let (card, _) = mcp.call(
        1,
        "task",
        json!({"op": "add", "as": "director", "title": "mix"}),
        meta(),
    );
    assert_eq!(card["id"], "t1", "{card}");

    // Parked. Its progress arrives at once, while the same process is still reading input.
    mcp.send_call(
        2,
        "wait",
        json!({"as": "ink", "timeout_ms": 20000}),
        progress_meta("ink-wait"),
    );
    let first = mcp.expect_progress("ink-wait", PROMPT);
    assert!(first["params"]["progress"].as_u64().unwrap() >= 1);

    // A `task` written to the same stdin wakes it; either response may come first.
    mcp.send_call(
        3,
        "task",
        json!({"op": "set", "as":"director", "id": "t1", "to": "ink"}),
        meta(),
    );
    let (responses, notes) = mcp.recv_all(&[3, 2], TIMEOUT);
    let set = response(&responses, 3);
    assert_eq!(set["result"]["isError"], false, "{set}");
    assert_eq!(set["result"]["structuredContent"]["to"], "ink", "{set}");
    let woke = response(&responses, 2);
    assert_eq!(woke["result"]["isError"], false, "{woke}");
    let woke = &woke["result"]["structuredContent"];
    assert_eq!(woke["timed_out"], false, "{woke}");
    assert_eq!(woke["events"][0]["kind"], "set", "{woke}");
    assert_eq!(woke["tasks"][0]["to"], "ink", "{woke}");

    let mut seqs = vec![first["params"]["progress"].as_u64().unwrap()];
    seqs.extend(progress_seqs(&notes, "ink-wait"));
    assert!(
        seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "wait progress must increase: {seqs:?}"
    );
    // A later control reply orders every frame before it: the wait's terminal frame is the
    // last progress on its token, with no quiet window to wait out.
    let (_, after) = mcp.call(4, "session_list", json!({}), meta());
    assert!(
        progress_seqs(&after, "ink-wait").is_empty(),
        "progress after the wait's terminal frame: {after:?}"
    );
}

#[test]
fn a_job_wait_leaves_one_pid_free_for_a_peer_edit_ping_and_cancel() {
    let runtime = Runtime::new("job");
    let root = std::fs::canonicalize(&runtime.dir).unwrap();
    let sentinel = root.join("end-job");
    let mut mcp = Mcp::start(&runtime, true);
    let (a, _) = mcp.call(1, "session_reset", json!({"width": 320}), meta());
    let a = a["session"]
        .as_str()
        .expect("session_reset names a session");
    let (b, _) = mcp.call(2, "session_reset", json!({"width": 640}), meta());
    let b = b["session"]
        .as_str()
        .expect("session_reset names a session");

    let (job, _) = mcp.call(
        3,
        "script_run",
        json!({"session": a, "background": true, "root": root.to_str().unwrap(),
               "code": hold_until_file(&sentinel)}),
        meta(),
    );
    let job_id = job["job_id"].as_str().unwrap();
    let (view, _) = mcp.call(
        4,
        "job_status",
        json!({"session": a, "job_id": job_id}),
        meta(),
    );
    assert_running(&view);

    // A's wait is parked and has reported progress; A's job is still running.
    mcp.send_call(
        5,
        "job_wait",
        json!({"session": a, "job_id": job_id}),
        progress_meta("job-wait"),
    );
    let first = mcp.expect_progress("job-wait", PROMPT);

    // B's edit answers before A's wait does, on the same stdout and daemon pair.
    let (edit, _) = mcp.call(
        6,
        "script_run",
        json!({"session": b, "code":
            "C.scene.frame_set(7); return C.scene.render.resolution_x;"}),
        meta(),
    );
    assert_eq!(edit["result"], 640, "{edit}");
    assert_no_work_for(&mcp, 5, "the wait returned while B edited");

    // Ping is control work: it answers while the job and the wait both occupy A.
    let (pong, _) = mcp.call(7, "session_ping", json!({"session": a}), meta());
    assert!(!pong.is_null(), "session_ping answered nothing");

    // Cancel only the wait. Its job is accepted work and must survive.
    mcp.send(json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 5, "reason": "the test cancels only the wait", "_meta": meta()}
    }));
    let (alive, _) = mcp.call(
        8,
        "job_status",
        json!({"session": a, "job_id": job_id}),
        meta(),
    );
    assert_running(&alive);
    mcp.call(9, "session_ping", json!({"session": a}), meta());
    assert_no_work_for(&mcp, 5, "the wait still answered after cancellation");

    // A replacement must fail at admission rather than wait for a chance
    // to discard the scene after the job finishes.
    mcp.send_call(10, "session_reset", json!({"session":a}), meta());
    let (busy, _) = mcp.recv_all(&[10], PROMPT);
    let details = &response(&busy, 10)["result"]["structuredContent"]["details"];
    assert_eq!(details["reason"], "SESSION_BUSY", "{busy:?}");
    assert_eq!(details["job_id"], job_id);

    // Now cancel the job itself, while another wait for its result is parked.
    let args = json!({"session":a,"job_id":job_id});
    mcp.send_call(11, "job_wait", args.clone(), progress_meta("again"));
    mcp.expect_progress("again", PROMPT);
    mcp.send_call(12, "job_cancel", args, meta());
    let (both, _) = mcp.recv_all(&[11, 12], PROMPT);
    assert_eq!(response(&both, 12)["result"]["isError"], false, "{both:?}");
    let ended = &response(&both, 11)["result"]["structuredContent"];
    assert_eq!(ended["state"], "cancelled", "{ended}");
    assert!(first["params"]["progress"].as_u64().unwrap() >= 1);

    // A later control reply orders every frame before it: no progress for the cancelled
    // wait's token follows its terminal frame.
    let (_, late) = mcp.call(13, "session_list", json!({}), meta());
    assert_eq!(
        progress_count(&late, "job-wait"),
        0,
        "progress continued after the wait was cancelled: {late:?}"
    );
    assert_no_work_for(&mcp, 5, "the cancelled wait reported the job's end");
}

#[test]
fn stdin_eof_exits_with_a_wait_parked_and_leaves_the_daemon_up() {
    let runtime = Runtime::new("eof");
    let root = std::fs::canonicalize(&runtime.dir).unwrap();
    let sentinel = root.join("never-written");
    let mut mcp = Mcp::start(&runtime, true);
    let (session, _) = mcp.call(1, "session_reset", json!({"width": 320}), meta());
    let session = session["session"].as_str().unwrap();
    let (job, _) = mcp.call(
        2,
        "script_run",
        json!({"session": session, "background": true, "root": root.to_str().unwrap(),
               "code": hold_until_file(&sentinel)}),
        meta(),
    );
    let job_id = job["job_id"].as_str().unwrap();
    mcp.send_call(
        3,
        "job_wait",
        json!({"session": session, "job_id": job_id}),
        progress_meta("eof-wait"),
    );
    mcp.expect_progress("eof-wait", PROMPT);

    // No job can end here: the 60 s hold has 58 s left. Only EOF can end the process.
    mcp.close_stdin();
    let status = mcp.wait_for_exit(EOF_EXIT);
    assert!(status.success(), "ba mcp exited on EOF with {status:?}");

    // The job it was waiting for is still the daemon's, and the daemon still serves.
    let mut probe = Mcp::start(&runtime, false);
    let (view, _) = probe.call(
        1,
        "job_status",
        json!({"session": session, "job_id": job_id}),
        meta(),
    );
    assert_running(&view);
}

#[test]
fn a_queued_save_finishes_before_the_shutdown_behind_it() {
    let runtime = Runtime::new("fifo");
    let root = std::fs::canonicalize(&runtime.dir).unwrap();
    let sentinel = root.join("end-fifo");
    let file = root.join("fifo.blend");
    let mut mcp = Mcp::start(&runtime, true);
    let (a, _) = mcp.call(1, "session_reset", json!({"width": 320}), meta());
    let a = a["session"]
        .as_str()
        .expect("session_reset names a session");
    let (job, _) = mcp.call(
        2,
        "script_run",
        json!({"session": a, "background": true, "root": root.to_str().unwrap(),
               "code": hold_until_file(&sentinel)}),
        meta(),
    );
    let (view, _) = mcp.call(
        9,
        "job_status",
        json!({"session": a, "job_id": job["job_id"].as_str().unwrap()}),
        meta(),
    );
    assert_running(&view);

    // Both join the session's FIFO behind the running job, in this order.
    mcp.send_call(
        3,
        "session_save",
        json!({"session": a, "path": file.to_str().unwrap()}),
        meta(),
    );
    mcp.send_call(4, "session_shutdown", json!({"session": a}), meta());
    // Local state answers while both are in flight, so neither may be answered yet.
    let (_, pending) = mcp.call(5, "session_list", json!({}), meta());
    assert!(
        !pending
            .iter()
            .any(|frame| frame["id"] == json!(3) || frame["id"] == json!(4)),
        "the shutdown overtook the save it follows: {pending:?}"
    );
    std::fs::write(&sentinel, "").unwrap();

    // The save is answered first; the shutdown behind it may not overtake it.
    let (saved, earlier) = mcp.recv_until(3, TIMEOUT);
    assert!(
        !earlier.iter().any(|frame| frame["id"] == json!(4)),
        "the shutdown was answered before the save: {earlier:?}"
    );
    assert_eq!(saved["result"]["isError"], false, "{saved}");
    assert_eq!(
        saved["result"]["structuredContent"]["path"],
        file.to_str().unwrap()
    );
    assert!(file.exists(), "the save reported a file that is not there");

    // Its id is free at once: reuse it while the shutdown is still in flight.
    mcp.send_call(3, "session_list", json!({}), meta());
    let (both, _) = mcp.recv_all(&[3, 4], TIMEOUT);
    let reused = &response(&both, 3)["result"]["structuredContent"];
    assert!(
        reused["sessions"].is_array() && reused.get("path").is_none(),
        "the reused id was answered with the retired request: {reused}"
    );
    let closed = response(&both, 4);
    assert_eq!(closed["result"]["isError"], false, "{closed}");
}

#[test]
fn a_legacy_process_exits_with_an_error_when_stdout_breaks() {
    let runtime = Runtime::new("legacy-stdout");
    let root = std::fs::canonicalize(&runtime.dir).unwrap();
    let mut mcp = Mcp::start_legacy(&runtime, true);
    // Read the reset's reply, then hang up: every later write meets a closed pipe.
    mcp.close_stdout_after(1);
    let reset = mcp.legacy_call(1, "session_reset", json!({"width":320}));
    assert_eq!(reset["resolution"][0], 320);
    let write = |name: &str| json!({"root":root.to_str().unwrap(),"code":format!("fs.write('{name}', 'x'); return '{name}';")});
    mcp.send_call_legacy(2, "script_run", write("two.txt"));
    mcp.send_call_legacy(3, "script_run", write("three.txt"));

    // The reply to 2 cannot be written: the process must stop with an error, not exit 0.
    let status = mcp.wait_for_exit(TIMEOUT);
    assert_eq!(
        status.code(),
        Some(1),
        "a broken stdout must end ba mcp with an error: {status}"
    );
    assert!(
        root.join("two.txt").exists(),
        "the call whose reply failed did not run"
    );
    // Nothing written after that reply ever ran.
    assert!(
        !root.join("three.txt").exists(),
        "ba mcp ran a call after its stdout broke"
    );
}

/// Eight waiting boots must leave scene work responsive before anyone cancels.
/// Cancellation and EOF have to reap the children, not just drop the replies.
/// Unix-only: its worker wrapper is a shell script, for forcing extra daemon arguments.
#[test]
#[cfg(unix)]
fn capacity_waits_leave_live_work_runnable_and_cancel_on_disconnect() {
    use ba_supervisor::{Permit, SessionManager, ba_protocol::BaConfig};
    use std::os::unix::fs::PermissionsExt;
    let runtime = Runtime::new("capacity");
    let prefix = runtime.dir.join("slots/slot");
    let manager = SessionManager::new(Some(runtime.dir.join("runtime")), BaConfig::default());
    let mut client = Mcp::start(&runtime, true);
    client.call(1, "session_reset", json!({"session":"live"}), meta());
    client.close_stdin();
    assert!(client.wait_for_exit(EOF_EXIT).success());

    std::fs::write(
        runtime.dir.join("config.json"),
        json!({"gpu":false,"gpu_slot_prefix":prefix,"max_gpu_sessions":1}).to_string(),
    )
    .unwrap();
    let daemon = std::env::var_os("BAKU_DAEMON_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_ba")).with_file_name("ba-daemon"));
    let wrapper = runtime.dir.join("worker");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec '{}' --no-gpu --residency \"$@\"\n",
            daemon.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let held = Permit::acquire_with_prefix(1, &prefix).unwrap();
    let mut client = Mcp::start(&runtime, true);
    let create =
        |id: u64| json!({"session":format!("boot-{id}"),"request_key":format!("retry-{id}")});
    let alive = |id| manager.liveness(&format!("boot-{id}")).unwrap().is_alive();
    for id in 2..=9 {
        client.send_call(id, "session_reset", create(id), meta());
    }
    let until = |what: &str, ready: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < PROMPT, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    until("boots did not reach residency", &|| {
        (2..=9).all(|id| {
            alive(id)
                && std::fs::read_to_string(manager.log_path(&format!("boot-{id}")).unwrap())
                    .unwrap()
                    .contains("boot: residency")
        })
    });
    client.send_call(
        10,
        "script_run",
        json!({"session":"live","code":"return 21 * 2;"}),
        meta(),
    );
    let (reply, _) = client.recv_until(10, PROMPT);
    assert_eq!(
        reply["result"]["structuredContent"]["result"], 42,
        "{reply}"
    );
    client.send_call(11, "session_reset", create(11), meta());
    let (busy, _) = client.recv_until(11, PROMPT);
    assert_eq!(
        busy["result"]["structuredContent"]["code"], "SERVER_BUSY",
        "{busy}"
    );
    client
        .send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}));
    until("cancelled boot was not reaped", &|| !alive(2));
    held.idle(true);
    until("no park request before EOF", &|| held.requested());
    client.close_stdin();
    assert!(client.wait_for_exit(EOF_EXIT).success());
    let dir = ba_supervisor::residency::residency_dir(&prefix);
    assert!(
        !dir.join("slot-1.request").exists(),
        "EOF stranded a park request"
    );
    assert!(!held.requested());
    assert!((2..=9).all(|id| !alive(id)), "a waiting boot survived EOF");
    drop(held);
    let mut retry = Mcp::start(&runtime, true);
    let (created, _) = retry.call(1, "session_reset", create(2), meta());
    assert_eq!(created["session"], "boot-2");
}
