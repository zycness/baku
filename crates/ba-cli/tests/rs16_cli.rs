//! RS-16 CLI tests: registry commands, typed flags, daemon lifecycle.
//!
//! GPU POLICY: every test gets an isolated runtime dir and never touches a real
//! Blender session or the GPU. Daemon lifecycle tests spawn a tiny rustc-built
//! stub that speaks the length-prefixed JSON protocol, so no
//! libbaku.so, no Vulkan/CUDA context and no render command is involved.
//! The CLI never passes --init-gpu, so even a real auto-started daemon would
//! initialise Blender without a GPU backend.
//!
//! The rustc-built lifecycle stub uses fork, flock and signals and runs on Unix only.

#[cfg(unix)]
#[path = "fixtures/silence.rs"]
mod silence;

use ba_protocol::{CommandError, ErrorCode, Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::io::Write;

use ba_protocol::transport;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = transport::test_root().join(format!(
            "ba-rs16-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn isolated_cli(runtime: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
    command.env_clear().env("BAKU_RUNTIME_DIR", runtime);
    #[cfg(unix)]
    command.env("PATH", "/usr/bin:/bin");
    // Winsock locates its AF_UNIX provider through SystemRoot.
    #[cfg(windows)]
    command.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
    command
}

fn ba(runtime: &Path, args: &[&str]) -> Output {
    isolated_cli(runtime)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run ba")
}

fn ba_with_stdin(runtime: &Path, args: &[&str], input: &str) -> Output {
    let mut child = isolated_cli(runtime)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ba");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait")
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON ({error}):\n{}\nstderr:\n{}",
            stdout_text(output),
            stderr_text(output)
        )
    })
}

fn stderr_json(output: &Output) -> Value {
    let text = stderr_text(output);
    serde_json::from_str(text.trim()).unwrap_or_else(|error| {
        panic!(
            "stderr is not JSON ({error}):\n{text}\nstdout:\n{}",
            stdout_text(output)
        )
    })
}

fn error_code(output: &Output) -> String {
    stderr_json(output)["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The pid holding the session's life lock: its running daemon.
#[cfg(unix)]
fn holder(runtime: &Path, session: &str) -> Option<u32> {
    ba_supervisor::probe(&ba_supervisor::life_lock_path(runtime, session)).pid()
}

/// Waits until `pid` no longer holds the session's life lock (that daemon is fully gone).
#[cfg(unix)]
fn wait_dead(runtime: &Path, session: &str, pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while holder(runtime, session) == Some(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

// ---------------------------------------------------------------------------
// In-process fake daemon
// ---------------------------------------------------------------------------

struct FakeDaemon {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<Value>>>,
    handle: Option<JoinHandle<()>>,
}

impl FakeDaemon {
    fn start(dir: &Path) -> Self {
        let socket = dir.join("fake.sock");
        let listener = transport::bind(&socket).expect("bind fake daemon");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));

        let thread_stop = Arc::clone(&stop);
        let thread_requests = Arc::clone(&requests);
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        handle_connection(stream, &thread_stop, &thread_requests);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            socket,
            stop,
            requests,
            handle: Some(handle),
        }
    }

    fn socket_arg(&self) -> String {
        self.socket.display().to_string()
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn handle_connection(
    mut stream: transport::Stream,
    stop: &AtomicBool,
    requests: &Mutex<Vec<Value>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    loop {
        match read_frame::<_, Request>(&mut stream) {
            Ok(Some(request)) => {
                requests.lock().expect("requests lock").push(json!({
                    "cmd": request.cmd,
                    "params": request.params,
                }));
                if !reply(&mut stream, &request) {
                    break;
                }
            }
            Ok(None) => break,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn reply(stream: &mut transport::Stream, request: &Request) -> bool {
    if request.cmd == "job.wait" && request.params["stream_progress"] == json!(true) {
        let event = json!({"job_id": request.params["job_id"], "frame": 1, "frames_done": 1,
                           "total_frames": 2, "progress": 0.5, "stage": "render"});
        if write_frame(stream, &event).is_err() {
            return false;
        }
    }
    let response = match request.cmd.as_str() {
        "session.open" => Response::err(
            request.id.clone(),
            CommandError::new(ErrorCode::NotFound, "file not found: /missing.blend").to_body(),
            0.01,
        ),
        "session.shutdown" => Response::ok(request.id.clone(), json!({ "bye": true }), 0.01),
        "scene.validate" => Response::ok(
            request.id.clone(),
            json!({"ok": false, "error_count": 1, "warning_count": 0, "info_count": 0, "issues": []}),
            0.01,
        ),
        _ => Response::ok(
            request.id.clone(),
            json!({
                "echo": request.params,
                "cmd": request.cmd,
                "pong": true,
                "session_id": "fake",
            }),
            0.01,
        ),
    };
    write_frame(stream, &response).is_ok()
}

// ---------------------------------------------------------------------------
// Registry and help
// ---------------------------------------------------------------------------

#[test]
fn version_names_the_build_commit_and_date() {
    let runtime = TempDir::new("version");
    let output = ba(runtime.path(), &["--version"]);
    assert!(output.status.success());
    // "ba 0.2.0 (b4fe868 2026-12-07)", "-dirty" after the hash for an uncommitted tree.
    let text = stdout_text(&output);
    let inner = text
        .trim()
        .strip_prefix(&format!("ba {} (", env!("BA_BUILD_VERSION")))
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unexpected version line: {text}"));
    let (commit, date) = inner.split_once(' ').expect("commit and date");
    let hash = commit.trim_end_matches("-dirty");
    assert!(
        hash.len() >= 7 && hash.chars().all(|c| c.is_ascii_hexdigit()),
        "{text}"
    );
    assert_eq!(date.len(), 10, "{text}");
    assert_eq!(&date[4..5], "-", "{text}");
}

#[test]
fn help_and_registry_commands() {
    let runtime = TempDir::new("help");

    let help = ba(runtime.path(), &["--help"]);
    assert_eq!(
        help.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&help)
    );

    // By default an index: each category with its command names.
    let index = stdout_json(&ba(runtime.path(), &["commands", "--json"]));
    let registry = ba_spec::SpecRegistry::load_all();
    assert_eq!(index["count"].as_u64(), Some(registry.all().len() as u64));
    assert!(
        index["categories"]["session"]
            .as_array()
            .unwrap()
            .contains(&json!("session.ping"))
    );
    assert!(index.get("commands").is_none());
    let index_text = stdout_text(&ba(runtime.path(), &["commands"]));
    assert!(
        index_text
            .lines()
            .any(|line| line.trim_start().starts_with("session: ") && line.contains("session.ping")),
        "{index_text}"
    );

    // --full: every spec.
    let commands = ba(runtime.path(), &["commands", "--full", "--json"]);
    assert_eq!(
        commands.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&commands)
    );
    let payload = stdout_json(&commands);
    assert_eq!(
        payload["count"].as_u64(),
        Some(payload["names"].as_array().unwrap().len() as u64)
    );
    assert!(
        payload["names"]
            .as_array()
            .unwrap()
            .contains(&json!("session.ping"))
    );
    let ping = payload["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "session.ping")
        .expect("session.ping present")
        .clone();
    assert!(ping["params_schema"].is_object());
    assert!(ping["result_schema"].is_object());
    assert!(!ping["examples"].as_array().unwrap().is_empty());

    let tsv = ba(
        runtime.path(),
        &["commands", "--full", "--category", "session"],
    );
    assert_eq!(tsv.status.code(), Some(0));
    let tsv_text = stdout_text(&tsv);
    assert!(!tsv_text.is_empty());
    for line in tsv_text.lines().filter(|line| !line.is_empty()) {
        assert_eq!(line.split('\t').nth(1), Some("session"), "line: {line}");
    }

    let pretty = ba(runtime.path(), &["--pretty", "commands", "--json"]);
    assert_eq!(pretty.status.code(), Some(0));
    assert!(stdout_text(&pretty).contains("\n  "));

    let filtered = ba(
        runtime.path(),
        &["commands", "--full", "--category", "session", "--json"],
    );
    let filtered_payload = stdout_json(&filtered);
    assert!(filtered_payload["count"].as_u64().unwrap() > 0);
    for item in filtered_payload["commands"].as_array().unwrap() {
        assert_eq!(item["category"], "session");
    }
}

/// script.run's bulk.* functions are described like commands from the specs their calls are
/// checked against, without being commands.
#[test]
fn describe_resolves_script_functions() {
    let runtime = TempDir::new("describe-bulk");
    for spec in ba_spec::specs::script_functions() {
        let described = ba(
            runtime.path(),
            &["describe", &spec.name, "--full", "--json"],
        );
        assert_eq!(
            described.status.code(),
            Some(0),
            "{}: {}",
            spec.name,
            stderr_text(&described)
        );
        let described = stdout_json(&described);
        assert_eq!(
            described["params_schema"], spec.params_schema,
            "{}",
            spec.name
        );
        assert!(described.get("mcp_name").is_none(), "{}", spec.name);
        let short = ba(runtime.path(), &["describe", &spec.name, "--json"]);
        assert_eq!(short.status.code(), Some(0));
        assert!(stdout_json(&short)["signature"].is_string());
    }
    // The full text shows the keys of an array's items, here each group's.
    let human = ba(
        runtime.path(),
        &["describe", "bulk.vertex_groups", "--full"],
    );
    assert_eq!(human.status.code(), Some(0));
    let text = stdout_text(&human);
    for row in ["groups[].name", "groups[].weights", "groups[].indices"] {
        assert!(text.contains(row), "{row}: {text}");
    }
    let commands = stdout_json(&ba(runtime.path(), &["commands", "--json"]));
    assert!(
        !commands.to_string().contains("bulk."),
        "bulk.* are not commands: {commands}"
    );
}
#[test]
fn describe_search_and_unknown_command() {
    let runtime = TempDir::new("describe");

    let described = ba(
        runtime.path(),
        &["describe", "session.ping", "--full", "--json"],
    );
    assert_eq!(
        described.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&described)
    );
    let spec = stdout_json(&described);
    assert_eq!(spec["name"], "session.ping");
    assert_eq!(spec["mcp_name"], "session_ping");
    assert!(spec["params_schema"]["properties"]["init_gpu"].is_object());
    assert!(!spec["examples"].as_array().unwrap().is_empty());

    let short = ba(runtime.path(), &["describe", "session.ping", "--json"]);
    assert_eq!(short.status.code(), Some(0));
    let short = stdout_json(&short);
    assert_eq!(short["name"], "session.ping");
    assert_eq!(short["mcp_name"], "session_ping");
    assert!(short["signature"].is_string());
    assert!(short.get("params_schema").is_none());

    let human = ba(runtime.path(), &["describe", "session.ping", "--full"]);
    assert_eq!(human.status.code(), Some(0));
    let text = stdout_text(&human);
    assert!(text.contains("session.ping"));
    assert!(text.contains("Parameters:"));
    assert!(text.contains("init_gpu"));
    assert!(text.contains("Examples:"));

    let help_cmd = ba(runtime.path(), &["help", "session.ping"]);
    assert_eq!(help_cmd.status.code(), Some(0));
    assert_eq!(
        help_cmd.stdout,
        ba(runtime.path(), &["describe", "session.ping"]).stdout
    );

    let missing = ba(runtime.path(), &["describe", "no.such.command"]);
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(error_code(&missing), "UNKNOWN_COMMAND");

    // config has one form, config.get/config.set; "ba config get" is not a command.
    let shorthand = ba(runtime.path(), &["--no-start", "config", "get"]);
    assert_eq!(shorthand.status.code(), Some(2));
    assert_eq!(error_code(&shorthand), "UNKNOWN_COMMAND");
    let suggestions = &stderr_json(&shorthand)["error"]["details"]["suggestions"];
    assert!(
        suggestions
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "config.get"),
        "{suggestions}"
    );

    let search = ba(runtime.path(), &["search", "ping", "--json"]);
    assert_eq!(search.status.code(), Some(0));
    let found = stdout_json(&search);
    assert!(found["count"].as_u64().unwrap() >= 1);
    assert!(
        found["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "session.ping")
    );

    let search_text = ba(runtime.path(), &["search", "session"]);
    assert_eq!(search_text.status.code(), Some(0));
    assert!(stdout_text(&search_text).contains("session.ping"));

    // Nothing matches: the nearest names and exit 3 (not found).
    let none = ba(runtime.path(), &["search", "zzqx", "--json"]);
    assert_eq!(none.status.code(), Some(3));
    let none = stdout_json(&none);
    assert_eq!(none["count"], 0);
    assert!(!none["nearest"].as_array().unwrap().is_empty());

    // Exit codes are documented with the error codes.
    let errors = stdout_json(&ba(runtime.path(), &["describe", "--errors", "--json"]));
    let exit_of = |code: &str| {
        errors["errors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["code"] == code)
            .unwrap()["exit"]
            .clone()
    };
    assert_eq!(exit_of("VALIDATION_ERROR"), 2);
    assert_eq!(exit_of("NOT_FOUND"), 3);
    assert_eq!(exit_of("INVALID_STATE"), 5);
    assert_eq!(exit_of("BLENDER_ERROR"), 1);
}

// ---------------------------------------------------------------------------
// Local validation never touches a daemon
// ---------------------------------------------------------------------------

#[test]
fn local_validation_never_starts_a_daemon() {
    let runtime = TempDir::new("validate");
    let env_bin = runtime.path().join("does-not-exist").display().to_string();

    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        command
            .args(args)
            .env_clear()
            .env("BAKU_RUNTIME_DIR", runtime.path())
            .env("BAKU_DAEMON_BIN", &env_bin)
            .stdin(Stdio::null());
        #[cfg(unix)]
        command.env("PATH", "/usr/bin:/bin");
        // Winsock locates its AF_UNIX provider through SystemRoot.
        #[cfg(windows)]
        command.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
        command.output().expect("run ba")
    };

    let bad_type = run(&["--session", "iso", "session.reset", "--samples", "nope"]);
    assert_eq!(bad_type.status.code(), Some(2));
    assert_eq!(error_code(&bad_type), "VALIDATION_ERROR");
    assert!(
        stderr_json(&bad_type)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("samples")
    );

    let bad_flag = run(&["--session", "iso", "session.reset", "--bogus", "1"]);
    assert_eq!(bad_flag.status.code(), Some(2));
    assert_eq!(error_code(&bad_flag), "VALIDATION_ERROR");

    let unknown = run(&["--session", "iso", "not.a.command"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(error_code(&unknown), "UNKNOWN_COMMAND");

    let bad_stdin = ba_with_stdin(
        runtime.path(),
        &["--session", "iso", "session.reset", "--json", "-"],
        "{not-json",
    );
    assert_eq!(bad_stdin.status.code(), Some(2));
    assert_eq!(error_code(&bad_stdin), "VALIDATION_ERROR");

    assert!(
        !runtime.path().join("sessions").exists(),
        "validation must not create session state"
    );
}

// ---------------------------------------------------------------------------
// Typed flags end to end against a fake daemon
// ---------------------------------------------------------------------------

#[test]
fn typed_flags_json_stdin_and_rpc_errors() {
    let runtime = TempDir::new("typed");
    let daemon = FakeDaemon::start(runtime.path());
    let socket = daemon.socket_arg();

    let ping = ba(runtime.path(), &["--socket", &socket, "session.ping"]);
    assert_eq!(
        ping.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&ping)
    );
    assert_eq!(stdout_json(&ping)["pong"], true);

    // job.wait stream_progress: the progress frames before the response are skipped.
    let wait = ba(
        runtime.path(),
        &[
            "--socket",
            &socket,
            "job.wait",
            "--job_id",
            "job-000001",
            "--stream_progress",
            "true",
        ],
    );
    assert_eq!(
        wait.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&wait)
    );
    assert_eq!(stdout_json(&wait)["cmd"], "job.wait");

    let reset = ba(
        runtime.path(),
        &[
            "--socket",
            &socket,
            "session.reset",
            "--width",
            "320",
            "--height",
            "180",
            "--samples",
            "4",
            "--clear_snapshots",
        ],
    );
    assert_eq!(
        reset.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&reset)
    );
    let echoed = &stdout_json(&reset)["echo"];
    assert_eq!(echoed["width"], 320);
    assert_eq!(echoed["height"], 180);
    assert_eq!(echoed["samples"], 4);
    assert_eq!(echoed["clear_snapshots"], true);

    let stdin_json = ba_with_stdin(
        runtime.path(),
        &[
            "--socket",
            &socket,
            "session.reset",
            "--json",
            "-",
            "--samples",
            "8",
        ],
        "{\"width\": 640, \"height\": 360}",
    );
    assert_eq!(
        stdin_json.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&stdin_json)
    );
    let echoed = &stdout_json(&stdin_json)["echo"];
    assert_eq!(echoed["width"], 640);
    assert_eq!(echoed["height"], 360);
    assert_eq!(echoed["samples"], 8);

    let pretty = ba(
        runtime.path(),
        &["--pretty", "--socket", &socket, "session.ping"],
    );
    assert_eq!(pretty.status.code(), Some(0));
    assert!(stdout_text(&pretty).contains("\n  "));

    let rpc_error = ba(
        runtime.path(),
        &[
            "--socket",
            &socket,
            "session.open",
            "--path",
            "/missing.blend",
        ],
    );
    // Exit codes follow the error code: 3 = not found.
    assert_eq!(rpc_error.status.code(), Some(3));
    assert_eq!(error_code(&rpc_error), "NOT_FOUND");
    // A check that ran and failed prints its result and exits 6.
    let failed_check = ba(runtime.path(), &["--socket", &socket, "scene.validate"]);
    assert_eq!(failed_check.status.code(), Some(6));
    assert_eq!(stdout_json(&failed_check)["error_count"], 1);

    let before = daemon.requests().len();
    let invalid = ba_with_stdin(
        runtime.path(),
        &["--socket", &socket, "session.reset", "--json", "-"],
        "{not-json",
    );
    assert_eq!(invalid.status.code(), Some(2));
    assert_eq!(
        daemon.requests().len(),
        before,
        "invalid params must not reach the daemon"
    );

    let absent_socket = runtime.path().join("absent.sock");
    let absent = ba(
        runtime.path(),
        &["--socket", absent_socket.to_str().unwrap(), "session.ping"],
    );
    assert_eq!(absent.status.code(), Some(1));
    assert_eq!(error_code(&absent), "CONNECTION_ERROR");

    let no_start = ba(
        runtime.path(),
        &["--no-start", "--session", "cold", "session.ping"],
    );
    assert_eq!(no_start.status.code(), Some(1));
    assert_eq!(error_code(&no_start), "CONNECTION_ERROR");
}

// ---------------------------------------------------------------------------
// Daemon lifecycle against a compiled stub daemon
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn daemon_lifecycle_with_stub_daemon() {
    let runtime = TempDir::new("lifecycle");
    let _daemons = StubDaemons::new(runtime.path())
        .session("life")
        .session("auto");
    let run = stub_runner(runtime.path());

    let start = run(&["--session", "life", "daemon", "start"]);
    assert_eq!(
        start.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&start)
    );
    let started = stdout_json(&start);
    assert_eq!(started["session_id"], "life");
    assert_eq!(started["running"], true);
    assert_eq!(started["healthy"], true);
    assert_eq!(started["status"], "running");
    let pid = started["pid"].as_u64().expect("pid") as u32;
    assert!(pid > 0);
    assert!(started.get("token").is_none());
    eprintln!(
        "lifecycle: stub daemon started pid={pid} status={}",
        started["status"]
    );

    let record_path = runtime.path().join("sessions").join("life.json");
    assert!(
        record_path.is_file(),
        "record missing at {}",
        record_path.display()
    );
    let mode = std::fs::metadata(&record_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let record: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    for field in [
        "session_id",
        "socket_path",
        "token",
        "started_at",
        "log_file",
    ] {
        assert!(record.get(field).is_some(), "record missing field {field}");
    }
    assert_eq!(record["session_id"], "life");
    assert_eq!(holder(runtime.path(), "life"), Some(pid));
    assert_eq!(record["socket_path"], started["socket_path"]);
    assert!(
        record.get("last_snapshot_path").is_none(),
        "no snapshot tracked yet: {record}"
    );
    eprintln!(
        "lifecycle: record {} has fields session_id/socket_path/token/started_at/log_file",
        record_path.display()
    );

    let ping = run(&["--session", "life", "session.ping"]);
    assert_eq!(
        ping.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&ping)
    );
    assert_eq!(stdout_json(&ping)["pong"], true);

    let socket = record["socket_path"].as_str().unwrap().to_string();
    let via_socket = run(&["--socket", &socket, "session.ping"]);
    assert_eq!(
        via_socket.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&via_socket)
    );
    assert_eq!(stdout_json(&via_socket)["pong"], true);

    let list = run(&["daemon", "list"]);
    assert_eq!(
        list.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&list)
    );
    let listed = stdout_json(&list);
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["sessions"][0]["session_id"], "life");
    assert_eq!(listed["sessions"][0]["running"], true);

    let status = run(&["--session", "life", "daemon", "status"]);
    assert_eq!(status.status.code(), Some(0));
    let status_value = stdout_json(&status);
    assert_eq!(status_value["running"], true);
    assert_eq!(status_value["pid"], pid);
    assert!(status_value.get("token").is_none());

    let restart = run(&["--session", "life", "daemon", "restart"]);
    assert_eq!(
        restart.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&restart)
    );
    let restarted = stdout_json(&restart);
    let new_pid = restarted["pid"].as_u64().expect("new pid") as u32;
    assert_ne!(new_pid, pid);
    assert_eq!(restarted["running"], true);
    assert!(
        wait_dead(runtime.path(), "life", pid, Duration::from_secs(5)),
        "old daemon still alive"
    );
    eprintln!("lifecycle: restart replaced pid {pid} -> {new_pid}");

    // auto-start a second session from a plain command
    let auto = run(&["--session", "auto", "session.ping"]);
    assert_eq!(
        auto.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&auto)
    );
    assert_eq!(stdout_json(&auto)["pong"], true);

    let stop = run(&["--session", "life", "daemon", "stop"]);
    assert_eq!(
        stop.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&stop)
    );
    assert_eq!(stdout_json(&stop)["stopped"], true);
    assert!(!record_path.exists(), "record must be removed");
    assert!(!Path::new(&socket).exists(), "socket must be removed");
    assert!(
        wait_dead(runtime.path(), "life", new_pid, Duration::from_secs(5)),
        "daemon still alive after stop"
    );
    eprintln!("lifecycle: stop removed record/socket and ended pid {new_pid}");

    let after = run(&["--session", "life", "daemon", "status"]);
    assert_eq!(after.status.code(), Some(0));
    let after_value = stdout_json(&after);
    assert_eq!(after_value["running"], false);
    assert_eq!(after_value["status"], "not_found");
    assert!(after_value["pid"].is_null());

    let stop_auto = run(&["--session", "auto", "daemon", "stop"]);
    assert_eq!(stop_auto.status.code(), Some(0));
    assert_eq!(stdout_json(&stop_auto)["stopped"], true);
}

#[cfg(unix)]
#[test]
fn global_flags_in_any_position_and_daemon_stop_all() {
    let runtime = TempDir::new("flagpos");
    let _daemons = StubDaemons::new(runtime.path())
        .session("v")
        .session("s1")
        .session("s2");
    let run = stub_runner(runtime.path());

    // Start using trailing --session (after subcommand).
    let start_v = run(&["daemon", "start", "--session", "v"]);
    assert_eq!(
        start_v.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&start_v)
    );
    assert_eq!(stdout_json(&start_v)["session_id"], "v");
    assert_eq!(stdout_json(&start_v)["running"], true);

    // Ping with trailing --session AND with leading --session.
    let ping_after = run(&["session.ping", "--session", "v", "--pretty"]);
    assert_eq!(
        ping_after.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&ping_after)
    );
    assert_eq!(stdout_json(&ping_after)["pong"], true);

    let ping_before = run(&["--session", "v", "session.ping"]);
    assert_eq!(
        ping_before.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&ping_before)
    );
    assert_eq!(stdout_json(&ping_before)["pong"], true);

    // Status with --session between daemon and subcommand.
    let st_mid = run(&["daemon", "--session", "v", "status"]);
    assert_eq!(
        st_mid.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&st_mid)
    );
    assert_eq!(stdout_json(&st_mid)["running"], true);

    // Calling `ba daemon stop` without a session name when only 'v' is running
    // must report the still-running sessions with a clear hint.
    let stop_default = run(&["daemon", "stop"]);
    assert_eq!(
        stop_default.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&stop_default)
    );
    let stop_def_val = stdout_json(&stop_default);
    assert_eq!(stop_def_val["stopped"], false);
    assert_eq!(stop_def_val["running_sessions"], json!(["v"]));
    assert!(
        stop_def_val["hint"]
            .as_str()
            .unwrap_or("")
            .contains("--all")
    );

    // Conflicting positional vs --session must fail cleanly with PARSE_ERROR.
    let conflict = run(&["daemon", "stop", "v", "--session", "other"]);
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(error_code(&conflict), "PARSE_ERROR");

    // Conflicting --all + --session must fail cleanly with PARSE_ERROR.
    let conflict_all = run(&["daemon", "stop", "--all", "--session", "v"]);
    assert_eq!(conflict_all.status.code(), Some(2));
    assert_eq!(error_code(&conflict_all), "PARSE_ERROR");

    // Stop 'v' using trailing --session (the exact ergonomics bug!).
    let stop_v = run(&["daemon", "stop", "--session", "v"]);
    assert_eq!(
        stop_v.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&stop_v)
    );
    assert_eq!(stdout_json(&stop_v)["session_id"], "v");
    assert_eq!(stdout_json(&stop_v)["stopped"], true);

    // Start two sessions and verify `ba daemon stop --all` stops both.
    assert_eq!(
        run(&["daemon", "start", "--session", "s1"]).status.code(),
        Some(0)
    );
    assert_eq!(
        run(&["--session", "s2", "daemon", "start"]).status.code(),
        Some(0)
    );

    let stop_all = run(&["daemon", "stop", "--all"]);
    assert_eq!(
        stop_all.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&stop_all)
    );
    let stop_all_val = stdout_json(&stop_all);
    assert_eq!(stop_all_val["all"], true);
    assert_eq!(stop_all_val["stopped_count"], 2);

    let list_after = run(&["daemon", "list"]);
    assert_eq!(stdout_json(&list_after)["count"], 0);
}

// ---------------------------------------------------------------------------
// Crash recovery through the CLI (stub daemon that can save snapshots and die)
// ---------------------------------------------------------------------------

#[cfg(unix)]
const RECOVERY_STUB_SOURCE: &str = r##"
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

extern "C" {
    #[cfg(target_os = "linux")]
    fn syscall(number: i64, ...) -> i64;
    #[cfg(target_os = "macos")]
    fn pthread_exit(value: *mut std::ffi::c_void) -> !;
    fn flock(fd: i32, operation: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

const LOCK_EX: i32 = 2;

/// When the stub last handled a request, in seconds since the epoch (any thread).
static LAST_ACTIVITY: AtomicU64 = AtomicU64::new(0);

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn touch() {
    LAST_ACTIVITY.store(now_secs(), Ordering::Relaxed);
}

/// The stub belongs to the test process `owner` (BA_TEST_OWNER_PID). Any one thread may be all that
/// is left of it (test.zombie ends the main one; test.drop keeps it in drop_requests), so this
/// thread ends the whole process once its test is gone, or once it was idle `idle_secs` (like the
/// real daemon; 0: never).
fn watchdog(owner: Option<i32>, idle_secs: u64, socket: PathBuf, sessions: PathBuf, session: String) {
    let pid = std::process::id();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(200));
        let orphaned = owner.is_some_and(|owner| unsafe { kill(owner, 0) } != 0);
        let idle = idle_secs > 0
            && now_secs().saturating_sub(LAST_ACTIVITY.load(Ordering::Relaxed)) >= idle_secs;
        if orphaned || idle {
            clean_exit(&socket, &sessions, &session, pid);
        }
    });
}

/// Like ba-daemon: hold the session's life lock (<runtime>/sessions/<id>.lock) for life.
fn life_lock(lock: &Path) -> std::fs::File {
    let _ = std::fs::create_dir_all(lock.parent().unwrap());
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(lock)
        .expect("lock file");
    unsafe { flock(file.as_raw_fd(), LOCK_EX) };
    let _ = file.set_len(0);
    let _ = write!(file, "{{\"pid\":{},\"started_at\":0}}", std::process::id());
    file
}

/// A clean exit, like ba-daemon's: socket, record and snapshots go, then the lock.
fn clean_exit(socket: &Path, sessions: &Path, session: &str, pid: u32) -> ! {
    let _ = std::fs::remove_file(socket);
    let _ = std::fs::remove_dir_all(sessions.with_file_name("scratch")
        .join(format!("{}-{}", session, pid)));
    let _ = std::fs::remove_file(sessions.join(format!("{}.json", session)));
    let _ = std::fs::remove_file(sessions.join(format!("{}.lock", session)));
    std::process::exit(0);
}

/// Ends only the calling thread, without unwinding its Rust frames. Linux: SYS_exit (glibc's
/// pthread_exit force-unwinds, which aborts in Rust frames). macOS: pthread_exit, which does
/// not unwind.
#[cfg(target_os = "linux")]
fn exit_this_thread() -> ! {
    #[cfg(target_arch = "x86_64")]
    const SYS_EXIT: i64 = 60;
    #[cfg(not(target_arch = "x86_64"))]
    const SYS_EXIT: i64 = 93;
    unsafe { syscall(SYS_EXIT, 0i64) };
    unreachable!()
}

#[cfg(target_os = "macos")]
fn exit_this_thread() -> ! {
    unsafe { pthread_exit(std::ptr::null_mut()) }
}

fn read_frame(stream: &mut UnixStream) -> Option<String> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).ok()?;
    let mut buffer = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut buffer).ok()?;
    String::from_utf8(buffer).ok()
}

fn field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{}\":\"", key);
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    Some(rest[..rest.find('"')?].to_string())
}

fn respond(stream: &mut UnixStream, id: &Option<String>, result: &str) {
    let id = id.as_deref().unwrap_or("");
    let body = format!("{{\"id\":\"{}\",\"ok\":true,\"ms\":0.1,\"result\":{}}}", id, result);
    let _ = stream.write_all(&(body.len() as u32).to_be_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn refuse(stream: &mut UnixStream, id: &Option<String>, code: &str) {
    let id = id.as_deref().unwrap_or("");
    let body = format!(
        "{{\"id\":\"{}\",\"ok\":false,\"ms\":0.1,\"error\":{{\"code\":\"{}\",\"message\":\"stub\"}}}}",
        id, code
    );
    let _ = stream.write_all(&(body.len() as u32).to_be_bytes());
    let _ = stream.write_all(body.as_bytes());
}

/// Accept connections, read one request each and close without replying.
fn drop_requests(listener: &UnixListener) {
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                touch();
                let _ = read_frame(&mut stream);
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
    let socket = PathBuf::from(arg("--socket").expect("--socket"));
    let session = arg("--session").expect("--session");
    // Like the real daemon: 0 disables idle shutdown, otherwise exit once the
    // session has been idle that long.
    let idle_secs = arg("--idle-shutdown")
        .and_then(|secs| secs.parse::<u64>().ok())
        .unwrap_or(0);
    let owner = std::env::var("BA_TEST_OWNER_PID").ok().and_then(|pid| pid.parse::<i32>().ok());
    let sessions = PathBuf::from(std::env::var_os("BAKU_RUNTIME_DIR").expect("runtime dir"))
        .join("sessions");
    let _life = life_lock(&sessions.join(format!("{}.lock", session)));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind stub daemon");
    listener
        .set_nonblocking(true)
        .expect("nonblocking stub listener");
    let pid = std::process::id();
    touch();
    watchdog(owner, idle_secs, socket.clone(), sessions.clone(), session.clone());
    let mut opened = String::from("null");
    let mut ignore_shutdown = false;
    let mut stopping = false;
    let mut old_protocol = false;
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(_) => continue,
        };
        touch();
        while let Some(frame) = read_frame(&mut stream) {
            let id = field(&frame, "id");
            match field(&frame, "cmd").unwrap_or_default().as_str() {
                // ba 0.4.0's ping: neither stopping nor protocol.
                "session.ping" if old_protocol => respond(&mut stream, &id, &format!(
                    "{{\"pong\":true,\"session_id\":\"{}\"}}", session)),
                "session.ping" => respond(&mut stream, &id, &format!(
                    "{{\"pong\":true,\"session_id\":\"{}\",\"stopping\":{},\"protocol\":PROTOCOL}}", session, stopping)),
                "test.old_protocol" => {
                    old_protocol = true;
                    respond(&mut stream, &id, "{}");
                }
                // An older daemon finishing what it ran: it exits a second after the bye.
                "session.shutdown" if old_protocol => {
                    respond(&mut stream, &id, "{\"bye\":true}");
                    let (socket, sessions, session) = (socket.clone(), sessions.clone(), session.clone());
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_secs(1));
                        clean_exit(&socket, &sessions, &session, pid);
                    });
                }
                // A daemon shutting down with a command still running: it refuses new work
                // unrun and exits a second later, once the command has stopped.
                "test.stopping" => {
                    stopping = true;
                    respond(&mut stream, &id, "{}");
                    let (socket, sessions, session) = (socket.clone(), sessions.clone(), session.clone());
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_secs(1));
                        clean_exit(&socket, &sessions, &session, pid);
                    });
                }
                "session.shutdown" if stopping => respond(&mut stream, &id, "{\"bye\":true}"),
                _ if stopping => refuse(&mut stream, &id, "SESSION_STOPPING"),
                "session.info" => respond(&mut stream, &id, &format!(
                    "{{\"session_id\":\"{}\",\"pid\":{},\"opened\":{}}}", session, pid, opened)),
                "session.open" => {
                    opened = format!("\"{}\"", field(&frame, "path").unwrap_or_default());
                    respond(&mut stream, &id, &format!("{{\"path\":{}}}", opened));
                }
                "snapshot.save" => {
                    let dir = sessions.with_file_name("scratch")
                        .join(format!("{}-{}", session, pid));
                    let _ = std::fs::create_dir_all(&dir);
                    let path = dir.join("snap-0001.blend");
                    let _ = std::fs::write(&path, b"BLENDER-stub");
                    respond(&mut stream, &id, &format!(
                        "{{\"name\":\"snap-0001\",\"path\":\"{}\"}}", path.display()));
                }
                // A daemon stuck in its shutdown: it says bye and keeps running.
                "test.ignore_shutdown" => {
                    ignore_shutdown = true;
                    respond(&mut stream, &id, "{}");
                }
                "session.shutdown" if ignore_shutdown => respond(&mut stream, &id, "{\"bye\":true}"),
                "session.shutdown" => {
                    respond(&mut stream, &id, "{\"bye\":true}");
                    clean_exit(&socket, &sessions, &session, pid);
                }
                // The main thread exits while another thread still holds the
                // listener, as right after a SIGKILL of ba-daemon.
                "test.zombie" => {
                    respond(&mut stream, &id, "{}");
                    let listener = listener.try_clone().expect("clone listener");
                    std::thread::spawn(move || drop_requests(&listener));
                    exit_this_thread();
                }
                // From now on every request is read and dropped without a reply.
                "test.drop" => {
                    respond(&mut stream, &id, "{}");
                    drop(stream);
                    drop_requests(&listener);
                    return;
                }
                _ => respond(&mut stream, &id, "{}"),
            }
        }
        touch();
    }
}
"##;

#[cfg(unix)]
fn compile_recovery_stub(dir: &Path) -> PathBuf {
    let source = dir.join("recovery_stub.rs");
    // The stub speaks this build's protocol, as a daemon of this build does.
    let protocol = ba_protocol::PROTOCOL_VERSION.to_string();
    std::fs::write(&source, RECOVERY_STUB_SOURCE.replace("PROTOCOL", &protocol))
        .expect("write stub source");
    let output = dir.join("ba-daemon");
    let rustc = PathBuf::from(env!("CARGO")).with_file_name("rustc");
    let rustc = if rustc.is_file() {
        rustc
    } else {
        PathBuf::from("rustc")
    };
    let result = Command::new(rustc)
        .args(["--edition", "2021", "-o"])
        .arg(&output)
        .arg(&source)
        .output()
        .expect("run rustc");
    assert!(
        result.status.success(),
        "stub daemon compile failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    output
}

/// Compile the recovery stub and return a ba runner that auto-starts it, owned by this test
/// process.
#[cfg(unix)]
fn stub_runner(runtime: &Path) -> impl Fn(&[&str]) -> Output + use<> {
    stub_runner_owned_by(runtime, std::process::id())
}

/// [`stub_runner`] with the stubs owned by process `owner`: they end once it is gone.
#[cfg(unix)]
fn stub_runner_owned_by(runtime: &Path, owner: u32) -> impl Fn(&[&str]) -> Output + use<> {
    let stub = compile_recovery_stub(runtime);
    let runtime = runtime.to_path_buf();
    move |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        command
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("BAKU_RUNTIME_DIR", &runtime)
            .env("BAKU_DAEMON_BIN", &stub)
            // Every daemon here is reparented when `ba` exits: it ends once its test process is
            // gone (killed before its guard could run), whatever thread of it is left.
            .env("BA_TEST_OWNER_PID", owner.to_string())
            .env("BAKU_IDLE_SHUTDOWN_SECS", "60")
            .stdin(Stdio::null());
        if args.starts_with(&["daemon", "stop"]) {
            silence::shorten(&mut command);
        }
        command.output().expect("run ba")
    }
}

#[cfg(unix)]
fn kill_pid(pid: u32) -> bool {
    Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Kills every stub daemon a test started when the test ends, on every path
/// (a failed assertion or a panic included). The compiled stub lives inside the
/// test's runtime dir, so any process executing from there belongs to the test,
/// a half-exited one (its leader gone, another thread alive) included. A daemon
/// that outlives the test process (killed before its guard ran) ends itself: it
/// watches its owner (BA_TEST_OWNER_PID).
#[cfg(unix)]
struct StubDaemons {
    runtime: PathBuf,
    sessions: Vec<String>,
}

#[cfg(unix)]
impl StubDaemons {
    fn new(runtime: &Path) -> Self {
        Self {
            runtime: runtime.to_path_buf(),
            sessions: Vec::new(),
        }
    }

    /// Session names the test uses, so their snapshot dirs are cleaned
    /// up too, even when the daemon that owned one was already dead.
    fn session(mut self, session: &str) -> Self {
        self.sessions.push(session.to_string());
        self
    }
}

#[cfg(unix)]
impl Drop for StubDaemons {
    fn drop(&mut self) {
        let mut killed = kill_runtime_daemons(&self.runtime);
        killed.extend(kill_runtime_processes(&self.runtime));
        remove_snapshot_dirs(&self.runtime, &killed, &self.sessions);
        let left = runtime_processes(&self.runtime);
        if std::thread::panicking() {
            if !left.is_empty() {
                eprintln!(
                    "stub processes left in {}: {left:?}",
                    self.runtime.display()
                );
            }
        } else {
            assert_eq!(
                left,
                Vec::<u32>::new(),
                "stub processes left in {}",
                self.runtime.display()
            );
        }
    }
}

/// Every process executing a file from the test's runtime dir (the compiled stub lives there).
#[cfg(unix)]
fn runtime_processes(runtime: &Path) -> Vec<u32> {
    let Ok(runtime) = std::fs::canonicalize(runtime) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            // A half-exited process's own exe link is gone with its leader; a live thread's is not.
            let tasks = std::fs::read_dir(format!("/proc/{pid}/task"))
                .into_iter()
                .flatten();
            std::iter::once(PathBuf::from(format!("/proc/{pid}/exe")))
                .chain(tasks.flatten().map(|task| task.path().join("exe")))
                .any(|link| std::fs::read_link(link).is_ok_and(|exe| exe.starts_with(&runtime)))
        })
        .collect()
}

/// SIGKILL every process executing from the runtime dir with kill(2), whatever state it is in
/// (a half-exited process included: nothing else ends it), and wait until each is gone (it is
/// reaped by whoever it was reparented to); returns their pids.
#[cfg(unix)]
fn kill_runtime_processes(runtime: &Path) -> Vec<u32> {
    let pids = runtime_processes(runtime);
    for pid in &pids {
        unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
    }
    for pid in &pids {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    pids
}

/// SIGKILL the holder of every session lock in the runtime dir (each a stub daemon the test
/// started) and wait until the kernel released the lock; returns their pids.
#[cfg(unix)]
fn kill_runtime_daemons(runtime: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(runtime.join("sessions")) else {
        return Vec::new();
    };
    let mut killed = Vec::new();
    for entry in entries.flatten() {
        let lock = entry.path();
        if lock.extension().and_then(|ext| ext.to_str()) != Some("lock") {
            continue;
        }
        if let Ok(ba_supervisor::Signalled::Sent(holder)) =
            ba_supervisor::signal(&lock, libc::SIGKILL)
        {
            ba_supervisor::wait_gone(&lock, Instant::now() + Duration::from_secs(5));
            killed.push(holder.pid);
        }
    }
    killed
}

#[cfg(unix)]
fn remove_snapshot_dirs(runtime: &Path, pids: &[u32], sessions: &[String]) {
    let Ok(entries) = std::fs::read_dir(runtime.join("scratch")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let killed_daemon = pids.iter().any(|pid| name.ends_with(&format!("-{pid}")));
        let own_session = sessions.iter().any(|session| {
            name.strip_prefix(session)
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
        });
        if killed_daemon || own_session {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(unix)]
fn session_record(runtime: &Path, session: &str) -> Value {
    let path = runtime.join("sessions").join(format!("{session}.json"));
    serde_json::from_slice(&std::fs::read(path).expect("record")).expect("record JSON")
}

#[cfg(unix)]
fn record_pid(runtime: &Path, session: &str) -> u32 {
    holder(runtime, session).expect("a running daemon")
}

/// Send one request straight to the session socket.
#[cfg(unix)]
fn raw_call(runtime: &Path, session: &str, cmd: &str) {
    let record = session_record(runtime, session);
    let mut stream =
        transport::Stream::connect(record["socket_path"].as_str().unwrap()).expect("connect");
    let request = Request {
        id: Some("test".to_string()),
        cmd: cmd.to_string(),
        params: json!({}),
        token: record["token"].as_str().map(str::to_string),
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    write_frame(&mut stream, &request).expect("write");
    let response: Option<Response> = read_frame(&mut stream).expect("read");
    assert!(response.expect("reply").ok);
}

#[cfg(unix)]
fn ok_json(output: &Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(output)
    );
    stdout_json(output)
}

#[cfg(unix)]
#[test]
fn cli_crash_recovery_restores_snapshot_saved_through_ba() {
    let runtime = TempDir::new("crashsnap");
    let run = stub_runner(runtime.path());
    let session = format!("teartest-fix-lifecycle-snap{}", std::process::id());
    let _daemons = StubDaemons::new(runtime.path()).session(&session);

    let saved = ok_json(&run(&["--session", &session, "snapshot.save"]));
    let path = saved["path"].as_str().expect("snapshot path").to_string();
    let old_pid = record_pid(runtime.path(), &session);
    kill_pid(old_pid);
    assert!(wait_dead(
        runtime.path(),
        &session,
        old_pid,
        Duration::from_secs(5)
    ));

    let info = ok_json(&run(&["--session", &session, "session.info"]));
    assert_eq!(info["_recovered"], true, "{info}");
    assert_eq!(info["_recovery"]["restored_snapshot"], json!(path));
    assert_eq!(
        info["opened"],
        json!(path),
        "the new daemon opened the snapshot"
    );
    assert_ne!(info["pid"], json!(old_pid));

    let stop = ok_json(&run(&["--session", &session, "daemon", "stop"]));
    assert_eq!(stop["stopped"], true);
    assert!(
        !Path::new(&path).exists(),
        "stop removes the crashed daemon's snapshots"
    );
}

#[cfg(unix)]
#[test]
fn cli_recovers_when_the_dying_daemon_drops_the_first_request() {
    let runtime = TempDir::new("dying");
    let run = stub_runner(runtime.path());
    let session = format!("teartest-fix-lifecycle-reset{}", std::process::id());
    let _daemons = StubDaemons::new(runtime.path()).session(&session);
    ok_json(&run(&["--session", &session, "daemon", "start"]));

    // Zombie leader whose listener is still open: the CLI must start a new daemon.
    let zombie = record_pid(runtime.path(), &session);
    raw_call(runtime.path(), &session, "test.zombie");
    assert_eq!(
        holder(runtime.path(), &session),
        Some(zombie),
        "a process whose leader exited still holds the lock while a thread runs"
    );
    let info = run(&["--session", &session, "session.info"]);
    kill_pid(zombie);
    let info = ok_json(&info);
    assert_eq!(info["_recovered"], true, "{info}");
    assert_ne!(info["pid"], json!(zombie));

    // A live daemon that drops a mutating request after reading it: not retried.
    let dropping = record_pid(runtime.path(), &session);
    raw_call(runtime.path(), &session, "test.drop");
    let save = run(&["--session", &session, "snapshot.save"]);
    assert_eq!(error_code(&save), "CONNECTION_ERROR");
    assert_eq!(stderr_json(&save)["error"]["details"]["retried"], false);
    assert_eq!(record_pid(runtime.path(), &session), dropping);

    // A read-only request is retried once on the recovered session.
    let info = ok_json(&run(&["--session", &session, "session.info"]));
    assert_eq!(info["_recovered"], true, "{info}");
    assert_ne!(info["pid"], json!(dropping));
    kill_pid(dropping);

    let stop = ok_json(&run(&["--session", &session, "daemon", "stop"]));
    assert_eq!(stop["stopped"], true);
}

#[cfg(unix)]
#[test]
fn a_command_refused_by_a_stopping_daemon_runs_on_a_fresh_one() {
    let runtime = TempDir::new("stopping");
    let run = stub_runner(runtime.path());
    let session = format!("teartest-stopping{}", std::process::id());
    let _daemons = StubDaemons::new(runtime.path()).session(&session);
    ok_json(&run(&["--session", &session, "daemon", "start"]));
    let stopping = record_pid(runtime.path(), &session);
    raw_call(runtime.path(), &session, "test.stopping");

    // snapshot.save mutates: it is sent again only because the refusal says it never ran.
    let saved = ok_json(&run(&["--session", &session, "snapshot.save"]));
    assert!(saved["path"].is_string(), "{saved}");
    let info = ok_json(&run(&["--session", &session, "session.info"]));
    assert_ne!(info["pid"], json!(stopping), "{info}");
    // A daemon that stopped as asked is not a crash: nothing was recovered.
    assert_eq!(info.get("_recovered"), None, "{info}");
    assert_eq!(saved.get("_recovered"), None, "{saved}");

    let stop = ok_json(&run(&["--session", &session, "daemon", "stop"]));
    assert_eq!(stop["stopped"], true);
}

#[cfg(unix)]
#[test]
fn a_silent_daemon_is_reported_and_a_mutating_command_not_retried() {
    let runtime = TempDir::new("silent");
    let socket = runtime.path().join("silent.sock");
    let listener = transport::bind(&socket).expect("bind");
    // A daemon that takes a request and then says nothing, not even a keepalive.
    let silent = std::thread::spawn(move || listener.incoming().take(1).collect::<Vec<_>>());
    let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
    command
        .args(["--socket", socket.to_str().unwrap(), "snapshot.save"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("BAKU_RUNTIME_DIR", runtime.path());
    silence::shorten(&mut command);
    let save = command.output().expect("run ba");
    assert_eq!(error_code(&save), "CONNECTION_ERROR");
    let error = &stderr_json(&save)["error"];
    assert_eq!(error["retryable"], false, "{error}");
    assert_eq!(
        error["details"]["silent_ms"],
        silence::LIMIT.as_millis() as u64,
        "{error}"
    );
    assert_eq!(error["details"]["command"], "snapshot.save", "{error}");
    drop(silent.join());
}

#[cfg(unix)]
#[test]
fn a_shutdown_waits_for_an_older_daemon_that_does_not_say_it_is_stopping() {
    let runtime = TempDir::new("oldexit");
    let run = stub_runner(runtime.path());
    let session = format!("teartest-oldexit{}", std::process::id());
    let _daemons = StubDaemons::new(runtime.path()).session(&session);
    ok_json(&run(&["--session", &session, "daemon", "start"]));
    raw_call(runtime.path(), &session, "test.old_protocol");
    let bye = ok_json(&run(&["--session", &session, "session.shutdown"]));
    assert_eq!(bye["exited"], true, "{bye}");
}

#[cfg(unix)]
#[test]
fn a_shutdown_that_did_not_exit_says_why_and_what_ends_it() {
    let runtime = TempDir::new("notexited");
    let run = stub_runner(runtime.path());
    let session = format!("teartest-notexited{}", std::process::id());
    let _daemons = StubDaemons::new(runtime.path()).session(&session);
    ok_json(&run(&["--session", &session, "daemon", "start"]));
    let stuck = record_pid(runtime.path(), &session);
    // It says bye to session.shutdown and keeps running, not stopping.
    raw_call(runtime.path(), &session, "test.ignore_shutdown");
    let bye = ok_json(&run(&["--session", &session, "session.shutdown"]));
    assert_eq!(bye["exited"], false, "{bye}");
    let report = &bye["not_exited"];
    assert_eq!(report["pid"], stuck, "{bye}");
    assert_eq!(report["alive"], true, "{bye}");
    assert!(
        report["reason"].as_str().is_some_and(|r| !r.is_empty()),
        "{bye}"
    );
    assert!(
        report["action"]
            .as_str()
            .is_some_and(|a| a.contains("--kill") && a.contains(&session)),
        "{bye}"
    );
    let killed = ok_json(&run(&["daemon", "stop", "--session", &session, "--kill"]));
    assert_eq!(killed["stopped"], true, "{killed}");
}

#[cfg(unix)]
#[test]
fn daemon_stop_reports_stopped_only_once_the_process_is_gone() {
    let runtime = TempDir::new("stopwait");
    let run = stub_runner(runtime.path());
    let session = format!("teartest-fix-r2-daemon-stop{}", std::process::id());
    let _daemons = StubDaemons::new(runtime.path()).session(&session);

    // A plain session: stopped once its process has exited, with how long that took.
    ok_json(&run(&["--session", &session, "daemon", "start"]));
    let pid = record_pid(runtime.path(), &session);
    let stop = ok_json(&run(&["daemon", "stop", "--session", &session]));
    assert_eq!(stop["stopped"], true, "{stop}");
    assert!(stop["elapsed_ms"].as_f64().unwrap() >= 0.0, "{stop}");
    assert!(stop.get("workers_stopped").is_none(), "{stop}");
    assert!(stop.get("state").is_none(), "{stop}");
    assert_eq!(
        holder(runtime.path(), &session),
        None,
        "pid {pid} still holds the session"
    );

    // A daemon that ignores session.shutdown: still "stopping" when the wait ends, its
    // record kept for the next stop; --kill then ends it.
    ok_json(&run(&["--session", &session, "daemon", "start"]));
    let stuck = record_pid(runtime.path(), &session);
    raw_call(runtime.path(), &session, "test.ignore_shutdown");
    let started = Instant::now();
    let stop = ok_json(&run(&["daemon", "stop", "--session", &session]));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the wait is bounded"
    );
    assert_eq!(stop["stopped"], false, "{stop}");
    assert_eq!(stop["state"], "stopping", "{stop}");
    assert_eq!(stop["pid"], stuck, "{stop}");
    assert!(stop["hint"].as_str().unwrap().contains("--kill"), "{stop}");
    assert_eq!(holder(runtime.path(), &session), Some(stuck));
    assert_eq!(record_pid(runtime.path(), &session), stuck);
    let killed = ok_json(&run(&["daemon", "stop", "--session", &session, "--kill"]));
    assert_eq!(killed["stopped"], true, "{killed}");
    assert_eq!(holder(runtime.path(), &session), None);

    // A daemon already exiting (leader thread gone, another one still tearing down) no
    // longer answers a ping but still holds its lock: it is "stopping" until its last
    // thread is gone.
    ok_json(&run(&["--session", &session, "daemon", "start"]));
    let exiting = record_pid(runtime.path(), &session);
    raw_call(runtime.path(), &session, "test.zombie");
    assert_eq!(holder(runtime.path(), &session), Some(exiting));
    let stop = ok_json(&run(&["daemon", "stop", "--session", &session]));
    assert_eq!(stop["state"], "stopping", "{stop}");
    assert_eq!(stop["pid"], exiting, "{stop}");
    let killed = ok_json(&run(&["daemon", "stop", "--session", &session, "--kill"]));
    assert_eq!(killed["stopped"], true, "{killed}");
    assert_eq!(holder(runtime.path(), &session), None);

    // Nothing left: not running, nothing to wait for.
    let again = ok_json(&run(&["daemon", "stop", "--session", &session]));
    assert_eq!(again, json!({"session_id": session, "stopped": false}));
    assert_eq!(
        error_code(&run(&["daemon", "status", "--session", &session, "--kill"])),
        "PARSE_ERROR"
    );
}

#[cfg(unix)]
#[test]
fn a_panicking_test_stops_its_stub_daemon() {
    // Regression: the crash-recovery stub used to ignore --idle-shutdown, so a
    // test that failed before `daemon stop` left a daemon running for hours.
    let runtime = TempDir::new("panicguard");
    let run = stub_runner(runtime.path());
    let observed = Arc::new(AtomicU32::new(0));

    let slot = Arc::clone(&observed);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _daemons = StubDaemons::new(runtime.path()).session("teartest-fix-leaks-panic");
        let start = run(&["--session", "teartest-fix-leaks-panic", "daemon", "start"]);
        assert_eq!(
            start.status.code(),
            Some(0),
            "stderr: {}",
            stderr_text(&start)
        );
        let pid = record_pid(runtime.path(), "teartest-fix-leaks-panic");
        slot.store(pid, Ordering::SeqCst);
        panic!("forced panic: the guard must still stop the stub daemon");
    }));
    assert!(result.is_err(), "the closure must panic");

    let pid = observed.load(Ordering::SeqCst);
    assert!(pid > 0, "the daemon pid was never recorded");
    assert!(
        wait_dead(
            runtime.path(),
            "teartest-fix-leaks-panic",
            pid,
            Duration::from_secs(5)
        ),
        "stub daemon {pid} survived a panicking test"
    );
}

#[test]
fn mcp_handoff_exits_cleanly() {
    let runtime = TempDir::new("mcp");
    let output = ba(runtime.path(), &["--session", "mcp-demo", "mcp"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        stderr_text(&output)
    );
    assert!(stdout_text(&output).is_empty(), "mcp must own stdout");
}

#[test]
fn subcommand_help_prints_usage_and_exits_zero() {
    let runtime = TempDir::new("subhelp");
    for (args, usage) in [
        (&["mcp", "--help"][..], "Usage: ba mcp "),
        (&["daemon", "-h"], "Usage: ba daemon "),
        (&["daemon", "start", "--help"], "Usage: ba daemon "),
        (&["job", "--help"], "Usage: ba job "),
        (&["commands", "--help"], "Usage: ba commands"),
        (&["describe", "--help"], "Usage: ba describe "),
        (&["search", "-h"], "Usage: ba search "),
        (&["--session", "x", "mcp", "--help"], "Usage: ba mcp "),
    ] {
        let output = ba(runtime.path(), args);
        assert_eq!(output.status.code(), Some(0), "ba {args:?}: {output:?}");
        assert!(
            stdout_text(&output).starts_with(usage),
            "ba {args:?} printed {:?}",
            stdout_text(&output)
        );
    }
    // A registry command under job/config prints its describe text instead.
    let output = ba(runtime.path(), &["job", "list", "--help"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stdout_text(&output).starts_with("job.list"), "{output:?}");
}

#[cfg(unix)]
#[test]
fn a_half_exited_stub_dies_with_its_guard() {
    let runtime = TempDir::new("halfguard");
    let run = stub_runner(runtime.path());
    let session = format!("teartest-halfguard{}", std::process::id());
    let daemons = StubDaemons::new(runtime.path()).session(&session);
    ok_json(&run(&["--session", &session, "daemon", "start"]));
    let pid = record_pid(runtime.path(), &session);
    // Its leader exits, another thread lives on: nothing but SIGKILL ends it.
    raw_call(runtime.path(), &session, "test.zombie");
    assert_eq!(holder(runtime.path(), &session), Some(pid));
    assert_eq!(runtime_processes(runtime.path()), vec![pid]);
    drop(daemons);
    assert_eq!(runtime_processes(runtime.path()), Vec::<u32>::new());
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "stub {pid} not reaped"
    );
}

#[cfg(unix)]
#[test]
fn a_half_exited_stub_ends_once_its_test_is_gone() {
    let runtime = TempDir::new("halfowner");
    // Stands in for the test process, killed before its guard could run.
    let mut owner = Command::new("sleep")
        .arg("600")
        .spawn()
        .expect("spawn owner");
    let run = stub_runner_owned_by(runtime.path(), owner.id());
    let session = format!("teartest-halfowner{}", std::process::id());
    let _daemons = StubDaemons::new(runtime.path()).session(&session);
    ok_json(&run(&["--session", &session, "daemon", "start"]));
    let pid = record_pid(runtime.path(), &session);
    raw_call(runtime.path(), &session, "test.zombie");
    assert_eq!(runtime_processes(runtime.path()), vec![pid]);
    owner.kill().expect("kill owner");
    owner.wait().expect("reap owner");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !runtime_processes(runtime.path()).is_empty() {
        assert!(
            Instant::now() < deadline,
            "half-exited stub {pid} outlived its test"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(holder(runtime.path(), &session), None);
}
