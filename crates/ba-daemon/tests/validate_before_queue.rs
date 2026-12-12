//! A request that can't run is answered as it arrives, whatever the queue holds (GPU-free, like
//! rs15_job_order.rs):
//! * with long background jobs queued, an unknown command, a valid command with an unknown
//!   parameter and one with a parameter of the wrong type are refused while the first job is
//!   still running and the second still queued, as background submissions too;
//! * the answers are the same VALIDATION_ERROR / UNKNOWN_COMMAND as with an empty queue;
//! * valid requests keep their place: a background job submitted after the refused ones still
//!   runs after the jobs ahead of it, and a synchronous command sent while the jobs are queued
//!   answers only after all of them have finished.
//!
//! Blender can be initialised only once per process, so the daemon runs on the test's main
//! thread and the scenario drives it from helper threads.

use ba_daemon::ServerOptions;
use ba_protocol::{ErrorCode, Request, Response, write_frame};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

mod common;

const TOKEN: &str = "teartest-validate-before-queue-token";
const SESSION: &str = "teartest-validate-before-queue";

fn temp_root() -> PathBuf {
    common::root("validate")
}

struct Client {
    stream: ba_protocol::transport::Stream,
    next_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> io::Result<Self> {
        let stream = ba_protocol::transport::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        Ok(Self { stream, next_id: 0 })
    }

    fn connect_retry(socket: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match Self::connect(socket) {
                Ok(client) => return client,
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "daemon never accepted a connection on {socket:?}: {error}"
                    );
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
        panic!("{what} failed: {:?}", response.error);
    }
    response.result.unwrap_or(Value::Null)
}

fn job_state(client: &mut Client, job_id: &str) -> String {
    let view = ok(
        client.call("job.status", json!({ "job_id": job_id })),
        "job.status",
    );
    view["state"].as_str().unwrap_or_default().to_string()
}

fn wait_until_running(client: &mut Client, job_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match job_state(client, job_id).as_str() {
            "running" => return,
            "queued" => {}
            other => panic!("job {job_id} is {other} while we waited for it to run"),
        }
        assert!(Instant::now() < deadline, "job {job_id} never started");
        thread::sleep(Duration::from_millis(10));
    }
}

/// A selftest job of `steps` × 25 ms.
fn submit_selftest(client: &mut Client, steps: u32) -> String {
    let accepted = ok(
        client.call(
            "daemon.selftest",
            json!({"background": true, "steps": steps, "step_ms": 25}),
        ),
        "daemon.selftest submit",
    );
    accepted["job_id"].as_str().expect("a job_id").to_string()
}

/// The requests that can't run, with the error each gets.
fn invalid_requests() -> Vec<(&'static str, Value, ErrorCode)> {
    vec![
        (
            "scene.no_such_command",
            json!({}),
            ErrorCode::UnknownCommand,
        ),
        (
            "script.run",
            json!({"code": "return 1;", "no_such_param": 1}),
            ErrorCode::ValidationError,
        ),
        ("script.run", json!({"code": 5}), ErrorCode::ValidationError),
    ]
}

/// Each invalid request, synchronous and as a background submission: its (code, message).
fn refusals(client: &mut Client) -> Vec<(ErrorCode, String)> {
    let mut answers = Vec::new();
    for (cmd, params, code) in invalid_requests() {
        let mut background = params.clone();
        background["background"] = json!(true);
        for params in [params, background] {
            let response = client.call(cmd, params.clone());
            let error = response
                .error
                .unwrap_or_else(|| panic!("{cmd} {params} was accepted"));
            assert_eq!(error.code, code, "{cmd} {params}: {}", error.message);
            answers.push((error.code, error.message));
        }
    }
    answers
}

fn client_scenario(socket: &Path) {
    let mut client = Client::connect_retry(socket);
    let empty_queue = refusals(&mut client);

    // Two 3 s jobs: the first running, the second queued behind it.
    let first = submit_selftest(&mut client, 120);
    wait_until_running(&mut client, &first);
    let second = submit_selftest(&mut client, 120);
    assert_eq!(job_state(&mut client, &second), "queued");

    // A valid synchronous command sent now waits for both jobs.
    let sync_socket = socket.to_path_buf();
    let sync = thread::spawn(move || {
        let mut c = Client::connect_retry(&sync_socket);
        ok(
            c.call("script.run", json!({"code": "return 7;"})),
            "sync script.run",
        )
    });

    // The invalid requests are answered before the first job finishes, with the same answers.
    let mut other = Client::connect_retry(socket);
    let busy_queue = refusals(&mut other);
    assert_eq!(job_state(&mut other, &first), "running");
    assert_eq!(job_state(&mut other, &second), "queued");
    assert_eq!(busy_queue, empty_queue);
    assert!(
        !sync.is_finished(),
        "the synchronous command overtook the jobs"
    );

    // A valid job submitted after the refusals keeps its place behind the others.
    let third = submit_selftest(&mut other, 1);
    assert_eq!(job_state(&mut other, &third), "queued");

    let result = sync.join().expect("sync client");
    assert_eq!(result["result"], 7, "{result}");
    for job in [&first, &second, &third] {
        assert_eq!(
            job_state(&mut other, job),
            "succeeded",
            "job {job} had not finished when the command sent after it answered"
        );
    }

    let bye = ok(
        other.call("session.shutdown", json!({})),
        "session.shutdown",
    );
    assert_eq!(bye["bye"], true);
    drop((client, other));
    let deadline = Instant::now() + Duration::from_secs(10);
    while socket.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon still serving 10 s after session.shutdown"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn invalid_requests_are_refused_without_waiting_for_the_queue() {
    let root = temp_root();
    let socket = root.join("ba-validate.sock");
    let config_path = root.join("config.json");

    let client_socket = socket.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket));

    // Blender init (init_gpu = false) happens on this thread, exactly once.
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        runtime_root: root.clone(),
        session_id: SESSION.to_string(),
        token: Some(TOKEN.to_string()),
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(30)),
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

    let _ = fs::remove_dir_all(&root);
}
