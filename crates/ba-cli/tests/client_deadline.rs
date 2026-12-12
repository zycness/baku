//! How long ba and MCP wait, against a live GPU-free daemon: a daemon working on a request sends
//! keepalives, so a command longer than the client's silence limit still returns; a script's one
//! limit is its timeout_ms (default the session's default_timeout_ms); a client that disconnects
//! cancels its command; session.shutdown of a busy daemon cancels what it runs, so the next
//! command on the session name runs on a fresh daemon; and a request on another wire protocol
//! is refused unrun.

#[path = "fixtures/silence.rs"]
mod silence;

use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A runtime dir of its own; Drop stops every daemon in it and removes it.
struct Runtime(PathBuf);

impl Runtime {
    fn new(tag: &str) -> Self {
        let dir = ba_protocol::transport::test_root()
            .join(format!("ba-deadline-{tag}-{}", std::process::id()));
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
        silence::shorten(&mut command);
        command
    }

    /// Start `ba` with `input` on its stdin.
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
        finish(self.spawn(session, args, input))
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

/// The output of `child`, which must end within two minutes: none of these commands takes longer
/// than the silence limit and seconds unless the behaviour under test is broken (a busy loop that
/// is never cancelled).
fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(120);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "ba still waiting after two minutes: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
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

/// Wait until the session's daemon is working on something (session.ping: idle_seconds 0).
fn wait_busy(runtime: &Runtime, session: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let ping = ok(&runtime.run(session, &["session.ping"], ""));
        if ping["idle_seconds"] == json!(0) || ping["idle_seconds"] == json!(0.0) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the script never started: {ping}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A program that runs until it is cancelled (its own budget is far beyond the test's).
const FOREVER: &str = "while (true) {}\n";

/// A program that runs two seconds past the client's silence limit, then returns 'done'.
fn past_the_silence_limit() -> String {
    let ms = silence::LIMIT.as_millis() + 2000;
    format!("const t = Date.now() + {ms};\nwhile (Date.now() < t) {{}}\nreturn 'done';\n")
}

#[test]
fn a_script_longer_than_the_silence_limit_completes() {
    let runtime = Runtime::new("long");
    let session = "deadline-long";
    let out = ok(&runtime.run(session, &["script", "-"], &past_the_silence_limit()));
    assert_eq!(out["result"], "done", "{out}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}

#[test]
fn a_job_wait_longer_than_the_silence_limit_returns_the_job() {
    let runtime = Runtime::new("wait");
    let session = "deadline-wait";
    let job = ok(&runtime.run(
        session,
        &["script", "--background", "-"],
        &past_the_silence_limit(),
    ));
    let job_id = job["job_id"].as_str().unwrap();
    let done = ok(&runtime.run(
        session,
        &["job.wait", "--job_id", job_id, "--timeout_ms", "120000"],
        "",
    ));
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["timed_out"], false, "{done}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}

#[test]
fn a_client_that_disconnects_cancels_its_script() {
    let runtime = Runtime::new("gone");
    let session = "deadline-gone";
    ok(&runtime.run(session, &["session.ping"], ""));
    let mut client = runtime.spawn(
        session,
        &["script", "--timeout_ms", "3600000", "-"],
        &format!("C.scene['marked'] = 1;\n{FOREVER}"),
    );
    wait_busy(&runtime, session);
    client.kill().unwrap();
    client.wait().unwrap();

    // The daemon stopped the program and rolled it back: the next command runs at once.
    let out = ok(&runtime.run(session, &["script", "-"], "C.scene.get('marked') ?? 'none'"));
    assert_eq!(out["result"], "none", "{out}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}

#[test]
fn shutting_down_a_busy_daemon_never_drops_the_next_command() {
    let runtime = Runtime::new("shutdown");
    let session = "deadline-shutdown";
    ok(&runtime.run(session, &["session.ping"], ""));
    let old = runtime.spawn(
        session,
        &["script", "--timeout_ms", "3600000", "-"],
        FOREVER,
    );
    wait_busy(&runtime, session);

    let bye = ok(&runtime.run(session, &["session.shutdown"], ""));
    // The next command on the session name runs, on a new daemon.
    let next = ok(&runtime.run(session, &["script", "-"], "1 + 1"));
    assert_eq!(next["result"], 2, "{next}");
    let info = ok(&runtime.run(session, &["session.info"], ""));
    assert_ne!(info["pid"], bye["pid"], "{info} {bye}");

    // The old client got an answer: its script was cancelled, not dropped.
    let old = error(&finish(old));
    assert_eq!(old["code"], "JOB_CANCELLED", "{old}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}

/// One raw request to the session's daemon, `protocol` as given (None: left out, as ba 0.4.0
/// sent it), and its reply.
fn raw(runtime: &Runtime, session: &str, cmd: &str, params: Value, protocol: Option<u32>) -> Value {
    use std::io::Read;
    let record: Value = serde_json::from_slice(
        &std::fs::read(runtime.0.join("sessions").join(format!("{session}.json"))).unwrap(),
    )
    .unwrap();
    let mut request = json!({"id": "raw", "cmd": cmd, "params": params, "token": record["token"]});
    if let Some(protocol) = protocol {
        request["protocol"] = json!(protocol);
    }
    let body = request.to_string();
    let mut stream = ba_protocol::transport::connect(std::path::Path::new(
        record["socket_path"].as_str().unwrap(),
    ))
    .unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    loop {
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).unwrap();
        let mut frame = vec![0u8; u32::from_be_bytes(len) as usize];
        stream.read_exact(&mut frame).unwrap();
        let frame: Value = serde_json::from_slice(&frame).unwrap();
        if frame.get("keepalive").is_none() {
            return frame;
        }
    }
}

#[test]
fn a_request_on_another_protocol_is_refused_unrun() {
    let runtime = Runtime::new("protocol");
    let session = "deadline-protocol";
    ok(&runtime.run(session, &["session.ping"], ""));
    let write = json!({"code": "C.scene['marked'] = 1; 'ran'"});
    let current = ba_protocol::PROTOCOL_VERSION;
    for protocol in [None, Some(current - 1), Some(current + 1)] {
        let reply = raw(&runtime, session, "script.run", write.clone(), protocol);
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "INVALID_STATE", "{reply}");
        let details = &reply["error"]["details"];
        assert_eq!(
            details["client_protocol"],
            json!(protocol.unwrap_or(0)),
            "{reply}"
        );
        assert_eq!(details["daemon_protocol"], current, "{reply}");
    }
    // Liveness answers every version, so an older supervisor never takes the daemon for hung.
    let ping = raw(&runtime, session, "session.ping", json!({}), None);
    assert_eq!(ping["result"]["pong"], true, "{ping}");
    // None of the refused writes ran; the current version runs.
    let out = ok(&runtime.run(session, &["script", "-"], "C.scene.get('marked') ?? 'none'"));
    assert_eq!(out["result"], "none", "{out}");
    let reply = raw(&runtime, session, "script.run", write, Some(current));
    assert_eq!(reply["result"]["result"], "ran", "{reply}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}

#[test]
fn a_session_set_default_timeout_is_the_script_budget() {
    let runtime = Runtime::new("budget");
    let session = "deadline-budget";
    ok(&runtime.run(session, &["config.set", "--default_timeout_ms", "1000"], ""));
    let stopped = error(&runtime.run(session, &["script", "-"], FOREVER));
    assert_eq!(stopped["code"], "TIMEOUT", "{stopped}");
    assert_eq!(
        stopped["details"]["timeout_from"], "config.default_timeout_ms",
        "{stopped}"
    );
    assert_eq!(stopped["details"]["timeout_ms"], 1000, "{stopped}");
    // A run's own timeout_ms wins over the session's setting, and is named instead.
    let stopped = error(&runtime.run(session, &["script", "--timeout_ms", "1500", "-"], FOREVER));
    assert_eq!(
        stopped["details"]["timeout_from"], "timeout_ms",
        "{stopped}"
    );
    assert_eq!(stopped["details"]["timeout_ms"], 1500, "{stopped}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}

#[test]
fn mcp_waits_for_a_script_longer_than_the_silence_limit() {
    use std::io::{BufRead, BufReader};
    let runtime = Runtime::new("mcp");
    let session = "deadline-mcp";
    let mut command = runtime.command(session, &["mcp"]);
    command.env("BAKU_SESSION", session).stderr(Stdio::null());
    let mut mcp = command.spawn().expect("spawn ba mcp");
    let mut input = mcp.stdin.take().unwrap();
    let mut output = BufReader::new(mcp.stdout.take().unwrap());
    let mut call = |id: u64, method: &str, params: Value| -> Value {
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(input, "{message}").unwrap();
        loop {
            let mut line = String::new();
            assert!(output.read_line(&mut line).unwrap() > 0, "ba mcp ended");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    };
    call(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}),
    );
    let reply = call(
        2,
        "tools/call",
        json!({"name": "script_run", "arguments": {"code": past_the_silence_limit()}}),
    );
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        reply["result"]["structuredContent"]["result"], "done",
        "{reply}"
    );
    drop(input);
    finish(mcp);
    // Legacy EOF closed its private worker. Shutdown must not boot a replacement.
    let gone = error(&runtime.run(session, &["session.shutdown"], ""));
    assert_eq!(gone["code"], "NOT_FOUND", "{gone}");
}

/// A GPU-free scene whose Cycles CPU render runs until it is cancelled: a million samples a
/// frame, no adaptive sampling.
fn endless_render_scene(runtime: &Runtime, session: &str) {
    let setup = "const cam = D.cameras.new('c'); const ob = D.objects.new('c', cam);\n\
        C.scene.collection.objects.link(ob); C.scene.camera = ob;\n\
        ob.location = [0, -6, 1]; ob.rotation_euler = [1.4, 0, 0];\n\
        const s = C.scene; s.render.engine = 'CYCLES'; s.cycles.samples = 1000000;\n\
        s.cycles.use_adaptive_sampling = false; s.render.resolution_x = 64; s.render.resolution_y = 36;\n\
        'ok'";
    ok(&runtime.run(session, &["script", "-"], setup));
}

/// Kill a client mid-render, then shut the session down: the render is cancelled and the daemon
/// exits, which session.shutdown or daemon stop reports as such.
fn kill_mid_render_then_stop(tag: &str, args: &[&str], input: &str, stop: &[&str]) {
    let runtime = Runtime::new(tag);
    let session = &format!("deadline-{tag}");
    endless_render_scene(&runtime, session);
    let out = runtime.0.join("frames");
    let out = out.to_str().unwrap();
    let args: Vec<String> = args.iter().map(|arg| arg.replace("OUT", out)).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut client = runtime.spawn(session, &args, &input.replace("OUT", out));
    wait_busy(&runtime, session);
    client.kill().unwrap();
    client.wait().unwrap();
    let stopped = ok(&runtime.run(session, stop, ""));
    let exited = stopped.get("exited").or(stopped.get("stopped"));
    assert_eq!(exited, Some(&json!(true)), "{stopped}");
}

#[test]
fn a_script_render_whose_client_left_is_cancelled_and_shutdown_exits() {
    kill_mid_render_then_stop(
        "kill-script",
        &["script", "--timeout_ms", "3600000", "-"],
        "for (let f = 1; f <= 50; f++) { await ba.render.frame({path: 'OUT/' + f + '.png'}); }",
        &["session.shutdown"],
    );
}

#[test]
fn a_render_frame_whose_client_left_is_cancelled_and_shutdown_exits() {
    kill_mid_render_then_stop(
        "kill-frame",
        &["render.frame", "--path", "OUT/f.png"],
        "",
        &["session.shutdown"],
    );
}

#[test]
fn a_render_sequence_whose_client_left_is_cancelled_and_daemon_stop_exits() {
    kill_mid_render_then_stop(
        "kill-seq",
        &["render.sequence", "--out_dir", "OUT"],
        "",
        &["daemon", "stop"],
    );
}

#[test]
fn job_cancel_ends_a_cpu_cycles_render() {
    let runtime = Runtime::new("job-cancel");
    let session = "deadline-job-cancel";
    endless_render_scene(&runtime, session);
    let path = runtime.0.join("f.png");
    let job = ok(&runtime.run(
        session,
        &[
            "render.frame",
            "--path",
            path.to_str().unwrap(),
            "--background",
        ],
        "",
    ));
    let job_id = job["job_id"].as_str().unwrap();
    wait_busy(&runtime, session);
    ok(&runtime.run(session, &["job.cancel", "--job_id", job_id], ""));
    let done = ok(&runtime.run(
        session,
        &["job.wait", "--job_id", job_id, "--timeout_ms", "60000"],
        "",
    ));
    assert_eq!(done["state"], "cancelled", "{done}");
    assert!(!path.exists(), "a cancelled render writes no frame");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}
