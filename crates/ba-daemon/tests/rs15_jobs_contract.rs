//! Job contract regression test (GPU-free, like rs15_daemon.rs).
//!
//! Covers three contract bugs found by the tear 'jobs' MBT:
//! * job.wait honours the documented timeout_ms (milliseconds, default 600000,
//!   0 = non-blocking poll);
//! * a job.* call without job_id is a VALIDATION_ERROR that names params.job_id
//!   (spec validation on the daemon control path);
//! * every real job.list/job.status/job.wait/job.cancel result validates
//!   against its command's result_schema, so result-schema drift fails here.
//!
//! Blender can be initialised only once per process, so the daemon runs on the
//! test's main thread and the scenario drives it from one helper thread.

use ba_daemon::ServerOptions;
use ba_protocol::{ErrorCode, Request, Response, write_frame};
use ba_spec::SpecRegistry;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

mod common;

const TOKEN: &str = "teartest-fix-jobs-contract-token";
const SESSION: &str = "teartest-fix-jobs-contract";

fn temp_root() -> PathBuf {
    common::root("jobs-contract")
}

struct Client {
    stream: ba_protocol::transport::Stream,
    next_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> io::Result<Self> {
        let stream = ba_protocol::transport::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(20)))?;
        stream.set_write_timeout(Some(Duration::from_secs(20)))?;
        Ok(Self { stream, next_id: 0 })
    }

    fn connect_retry(socket: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match Self::connect(socket) {
                Ok(client) => return client,
                Err(error) => {
                    if Instant::now() >= deadline {
                        panic!(
                            "daemon never accepted a connection on {:?}: {}",
                            socket, error
                        );
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    fn call(&mut self, cmd: &str, params: Value) -> Response {
        self.next_id += 1;
        let request = Request {
            id: Some(format!("req-{}", self.next_id)),
            cmd: cmd.to_string(),
            params,
            token: Some(TOKEN.to_string()),
            protocol: ba_protocol::PROTOCOL_VERSION,
        };
        write_frame(&mut self.stream, &request).expect("write request");
        Response::read(&mut self.stream, &mut |_| {})
            .expect("read response frame")
            .expect("daemon closed the connection")
    }
}

fn ok(response: Response, what: &str) -> Value {
    if !response.ok {
        panic!("{} failed: {:?}", what, response.error);
    }
    response.result.unwrap_or(Value::Null)
}

fn error_code(response: &Response) -> ErrorCode {
    match &response.error {
        Some(error) => error.code,
        None => panic!("expected an error body, got a successful response"),
    }
}

fn job_id_from(value: &Value) -> String {
    value["job_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no job_id in {}", value))
        .to_string()
}

fn wait_until_running(client: &mut Client, job_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let view = ok(
            client.call("job.status", json!({ "job_id": job_id })),
            "job.status",
        );
        match view["state"].as_str() {
            Some("running") => return,
            Some("succeeded") | Some("failed") | Some("cancelled") => {
                panic!(
                    "job {} finished while we waited for it to run: {}",
                    job_id, view
                )
            }
            _ => {}
        }
        assert!(Instant::now() < deadline, "job {} never started", job_id);
        thread::sleep(Duration::from_millis(10));
    }
}

/// Validate one real result against its command's published result schema, so a
/// spec that drifts away from the daemon's output fails this test.
fn validate_result(registry: &SpecRegistry, cmd: &str, result: &Value) {
    let spec = registry
        .get(cmd)
        .unwrap_or_else(|| panic!("no spec registered for {}", cmd));
    let errs = ba_spec::validator::validate_params(result, &spec.result_schema);
    assert!(
        errs.is_empty(),
        "{} result violates its own result_schema: {}\nresult: {}",
        cmd,
        errs.join("; "),
        serde_json::to_string(result).unwrap_or_default()
    );
}

fn client_scenario(socket: &Path) {
    let registry = SpecRegistry::load_all();
    let mut client = Client::connect_retry(socket);
    let _ = ok(client.call("session.ping", json!({})), "session.ping");

    // --- an empty job.list also has to match the published schema ---------
    let empty = ok(client.call("job.list", json!({})), "job.list empty");
    assert_eq!(empty["count"], 0);
    validate_result(&registry, "job.list", &empty);

    // --- BUG-3: a missing job_id names the params path --------------------
    for cmd in ["job.status", "job.wait", "job.cancel"] {
        let response = client.call(cmd, json!({}));
        assert_eq!(
            error_code(&response),
            ErrorCode::ValidationError,
            "{} without job_id must be a VALIDATION_ERROR",
            cmd
        );
        let message = response
            .error
            .map(|error| error.message)
            .unwrap_or_default();
        assert!(
            message.contains("params.job_id"),
            "{} without job_id must name params.job_id, got: {}",
            cmd,
            message
        );
    }

    // --- BUG-2: timeout_ms is honoured -------------------------------------
    // ~1.5 s of CPU-only work, so a 200 ms wait must return long before the job.
    let submitted = ok(
        client.call(
            "daemon.selftest",
            json!({ "steps": 60, "step_ms": 25, "background": true }),
        ),
        "submit selftest",
    );
    let job = job_id_from(&submitted);
    wait_until_running(&mut client, &job);

    let started = Instant::now();
    let partial = ok(
        client.call("job.wait", json!({ "job_id": job, "timeout_ms": 200 })),
        "job.wait timeout_ms 200",
    );
    let elapsed = started.elapsed();
    assert_eq!(partial["state"], "running", "the job must still be running");
    assert_eq!(
        partial["timed_out"], true,
        "a timed out wait must say so: {}",
        partial
    );
    assert!(
        elapsed >= Duration::from_millis(150) && elapsed < Duration::from_millis(1100),
        "timeout_ms 200 must wait roughly 200 ms, not the job's ~1.5 s (took {:?})",
        elapsed
    );
    validate_result(&registry, "job.wait", &partial);

    // timeout_ms 0 is a non-blocking poll, not a 60 s wait.
    let started = Instant::now();
    let poll = ok(
        client.call("job.wait", json!({ "job_id": job, "timeout_ms": 0 })),
        "job.wait timeout_ms 0",
    );
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "timeout_ms 0 must return immediately (took {:?})",
        started.elapsed()
    );
    assert_eq!(poll["state"], "running");
    assert_eq!(poll["timed_out"], true);
    validate_result(&registry, "job.wait", &poll);

    // A short timeout_ms waits roughly that long and reports the job still running.
    let started = Instant::now();
    let short = ok(
        client.call("job.wait", json!({ "job_id": job, "timeout_ms": 100 })),
        "job.wait timeout_ms 100",
    );
    assert!(
        started.elapsed() >= Duration::from_millis(80)
            && started.elapsed() < Duration::from_millis(1100),
        "timeout_ms 100 must wait roughly 100 ms (took {:?})",
        started.elapsed()
    );
    assert_eq!(short["state"], "running");
    assert_eq!(short["timed_out"], true);
    validate_result(&registry, "job.wait", &short);

    // A completed wait reports timed_out=false and the full record.
    let done = ok(
        client.call("job.wait", json!({ "job_id": job, "timeout_ms": 30_000 })),
        "job.wait to completion",
    );
    assert_eq!(done["state"], "succeeded", "{}", done);
    assert_eq!(done["timed_out"], false);
    assert_eq!(done["result"]["steps"], 60);
    validate_result(&registry, "job.wait", &done);

    let status = ok(
        client.call("job.status", json!({ "job_id": job })),
        "job.status",
    );
    assert_eq!(status["state"], "succeeded");
    validate_result(&registry, "job.status", &status);

    // --- real list records match the summary schema ------------------------
    let list = ok(client.call("job.list", json!({ "limit": 10 })), "job.list");
    assert!(list["count"].as_u64().unwrap() >= 1);
    let listed = list["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["job_id"] == job.as_str())
        .expect("finished job is listed");
    assert_eq!(listed["state"], "succeeded");
    assert_eq!(listed["cmd"], "daemon.selftest");
    assert!(listed.get("status").is_none(), "records use state");
    assert!(listed.get("current_frame").is_none(), "records use frame");
    validate_result(&registry, "job.list", &list);

    // --- job.cancel returns the documented shape ---------------------------
    let terminal_cancel = ok(
        client.call("job.cancel", json!({ "job_id": job })),
        "job.cancel terminal",
    );
    assert_eq!(terminal_cancel["job_id"], job);
    assert_eq!(terminal_cancel["cancelled"], false);
    assert_eq!(terminal_cancel["state"], "succeeded");
    validate_result(&registry, "job.cancel", &terminal_cancel);

    // Cancel a queued job: cancelled=true and it never starts.
    let blocker = job_id_from(&ok(
        client.call(
            "daemon.selftest",
            json!({ "steps": 100, "step_ms": 20, "background": true }),
        ),
        "submit blocker",
    ));
    wait_until_running(&mut client, &blocker);
    let doomed = job_id_from(&ok(
        client.call(
            "daemon.selftest",
            json!({ "steps": 50, "step_ms": 10, "background": true }),
        ),
        "submit doomed",
    ));
    let doomed_status = ok(
        client.call("job.status", json!({ "job_id": doomed })),
        "job.status doomed",
    );
    assert_eq!(doomed_status["state"], "queued", "{}", doomed_status);
    let queued_cancel = ok(
        client.call("job.cancel", json!({ "job_id": doomed })),
        "job.cancel queued",
    );
    assert_eq!(queued_cancel["cancelled"], true);
    assert_eq!(queued_cancel["state"], "cancelled");
    validate_result(&registry, "job.cancel", &queued_cancel);
    let doomed_done = ok(
        client.call("job.wait", json!({ "job_id": doomed, "timeout_ms": 0 })),
        "job.wait cancelled",
    );
    assert_eq!(doomed_done["state"], "cancelled");
    assert_eq!(doomed_done["timed_out"], false);
    validate_result(&registry, "job.wait", &doomed_done);

    // Stop the blocker so the daemon can idle-shutdown.
    let _ = client.call("job.cancel", json!({ "job_id": blocker }));
    let _ = client.call(
        "job.wait",
        json!({ "job_id": blocker, "timeout_ms": 10_000 }),
    );
    drop(client);
}

#[test]
fn job_contract_matches_docs_without_gpu() {
    let root = temp_root();
    let socket = root.join("ba-jobs-contract.sock");
    let config_path = root.join("config.json");

    let client_socket = socket.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket));

    // Blender init (init_gpu = false) happens on this thread, exactly once.
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),

        runtime_root: socket.parent().unwrap().to_path_buf(),
        session_id: SESSION.to_string(),
        token: Some(TOKEN.to_string()),
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(2)),
        config_path: Some(config_path),
        max_jobs_retained: 64,
        log_level: Some("error".to_string()),
    });

    let client_result = clients.join();
    assert!(
        served.is_ok(),
        "daemon returned an error: {:?}",
        served.err()
    );
    client_result.expect("client scenario failed");
    assert!(!socket.exists(), "socket file must not survive shutdown");

    let _ = fs::remove_dir_all(&root);
}
