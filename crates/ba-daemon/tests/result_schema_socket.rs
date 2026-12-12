//! Result-schema contract for the commands only a running daemon answers:
//! job.list, job.status, job.wait, job.cancel and session.shutdown.
//!
//! A real daemon serves this test over its socket (GPU-free, like rs15_jobs_contract.rs).
//! The job commands run through their main variants: job.status queued, running and
//! finished; job.wait succeeded, failed, timed out and cancelled (stream_progress
//! off); job.cancel queued, running and terminal. Every result must validate against
//! the command's result_schema, and its MCP structuredContent against the projected
//! outputSchema (ba_mcp::tools::output_schema), which code mode types its returns from.

use ba_daemon::ServerOptions;
use ba_protocol::{Request, Response, write_frame};
use ba_spec::SpecRegistry;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

mod common;

const TOKEN: &str = "result-schema-socket-token";
const SESSION: &str = "result-schema-socket";

fn temp_root() -> PathBuf {
    common::root("result-schema-socket")
}

struct Client {
    stream: ba_protocol::transport::Stream,
    next_id: u64,
    registry: SpecRegistry,
}

impl Client {
    fn connect_retry(socket: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match ba_protocol::transport::connect(socket) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(60)))
                        .unwrap();
                    return Self {
                        stream,
                        next_id: 0,
                        registry: SpecRegistry::load_all(),
                    };
                }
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

    fn call(&mut self, cmd: &str, params: Value) -> io::Result<Response> {
        self.next_id += 1;
        let request = Request {
            id: Some(format!("req-{}", self.next_id)),
            cmd: cmd.to_string(),
            params,
            token: Some(TOKEN.to_string()),
            protocol: ba_protocol::PROTOCOL_VERSION,
        };
        write_frame(&mut self.stream, &request)?;
        Response::read(&mut self.stream, &mut |_| {})?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed"))
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        let response = self
            .call(cmd, params.clone())
            .unwrap_or_else(|error| panic!("{cmd} {params}: {error}"));
        assert!(response.ok, "{cmd} {params} failed: {:?}", response.error);
        response.result.unwrap_or(Value::Null)
    }

    /// Call cmd and check its result against the command's result_schema and its
    /// MCP structuredContent against the projected outputSchema.
    fn checked(&mut self, cmd: &str, params: Value) -> Value {
        let result = self.ok(cmd, params.clone());
        self.validate(cmd, &params, &result);
        result
    }

    fn validate(&self, cmd: &str, params: &Value, result: &Value) {
        let spec = self.registry.get(cmd).expect("spec");
        let errors = ba_spec::validator::validate_params(result, &spec.result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} {params} result does not match its result_schema: {}\nresult: {result}",
            errors.join("; ")
        );
        let structured = ba_mcp::result::tool_result(spec, result)["structuredContent"].clone();
        let errors =
            ba_spec::validator::validate_params(&structured, &ba_mcp::tools::output_schema(spec));
        assert!(
            errors.is_empty(),
            "{cmd} {params} structuredContent does not match its MCP outputSchema: {}\nresult: {result}",
            errors.join("; ")
        );
    }

    fn submit(&mut self, cmd: &str, mut params: Value) -> String {
        params["background"] = json!(true);
        let accepted = self.ok(cmd, params);
        accepted["job_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no job_id in {accepted}"))
            .to_string()
    }

    fn selftest(&mut self, steps: u64, step_ms: u64) -> String {
        self.submit(
            "daemon.selftest",
            json!({"steps": steps, "step_ms": step_ms}),
        )
    }

    fn wait_until_running(&mut self, job_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.ok("job.status", json!({"job_id": job_id}))["state"] != "running" {
            assert!(Instant::now() < deadline, "job {job_id} never started");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait(&mut self, job_id: &str, timeout_ms: u64) -> Value {
        self.checked(
            "job.wait",
            json!({"job_id": job_id, "timeout_ms": timeout_ms, "stream_progress": false}),
        )
    }
}

fn jobs_scenario(client: &mut Client) {
    let empty = client.checked("job.list", json!({}));
    assert_eq!(empty["count"], 0, "{empty}");

    // A running blocker keeps later jobs queued.
    let blocker = client.selftest(200, 20);
    client.wait_until_running(&blocker);
    let running = client.checked("job.status", json!({"job_id": blocker}));
    assert_eq!(running["state"], "running", "{running}");

    let later = client.selftest(3, 5);
    let queued = client.checked("job.status", json!({"job_id": later}));
    assert_eq!(queued["state"], "queued", "{queued}");
    let poll = client.wait(&later, 0);
    assert_eq!(
        (&poll["state"], &poll["timed_out"]),
        (&json!("queued"), &json!(true))
    );
    let timed_out = client.wait(&blocker, 50);
    assert_eq!(
        (&timed_out["state"], &timed_out["timed_out"]),
        (&json!("running"), &json!(true))
    );
    let active = client.checked("job.list", json!({"state": ["queued", "running"]}));
    assert_eq!(active["count"], 2, "{active}");

    // Cancel a queued job, then the running one.
    let doomed = client.selftest(3, 5);
    let cancel_queued = client.checked("job.cancel", json!({"job_id": doomed}));
    assert_eq!(
        (&cancel_queued["cancelled"], &cancel_queued["state"]),
        (&json!(true), &json!("cancelled"))
    );
    let cancelled_queued = client.wait(&doomed, 10_000);
    assert_eq!(cancelled_queued["state"], "cancelled", "{cancelled_queued}");
    let cancel_running = client.checked("job.cancel", json!({"job_id": blocker}));
    assert_eq!(cancel_running["cancelled"], true, "{cancel_running}");
    let cancelled_running = client.wait(&blocker, 10_000);
    assert_eq!(
        (&cancelled_running["state"], &cancelled_running["timed_out"]),
        (&json!("cancelled"), &json!(false))
    );

    // Succeeded and failed, as daemon.selftest and as a scene command.
    let succeeded = client.wait(&later, 10_000);
    assert_eq!(succeeded["state"], "succeeded", "{succeeded}");
    let finished = client.checked("job.status", json!({"job_id": later}));
    assert_eq!(finished["state"], "succeeded", "{finished}");
    let created = client.submit(
        "script.run",
        json!({"code": "const ob = D.objects.new('JobCube', null);\nC.scene.collection.objects.link(ob);\nreturn ob.name;"}),
    );
    let created = client.wait(&created, 10_000);
    assert_eq!(created["state"], "succeeded", "{created}");
    assert_eq!(created["kind"], "command", "{created}");
    let missing = client.submit(
        "script.run",
        json!({"code": "throw new Error('no such object');"}),
    );
    let failed = client.wait(&missing, 10_000);
    assert_eq!(failed["state"], "failed", "{failed}");
    assert!(failed["error"]["code"].is_string(), "{failed}");
    let failed_status = client.checked("job.status", json!({"job_id": missing}));
    assert_eq!(failed_status["state"], "failed", "{failed_status}");

    let cancel_terminal = client.checked("job.cancel", json!({"job_id": later}));
    assert_eq!(cancel_terminal["cancelled"], false, "{cancel_terminal}");
    let all = client.checked("job.list", json!({"limit": 100}));
    assert_eq!(all["count"], 5, "{all}");
    client.checked("job.list", json!({"state": "failed", "cmd": "script.run"}));
}

fn client_scenario(socket: &Path) {
    let mut client = Client::connect_retry(socket);
    client.ok("session.ping", json!({}));
    jobs_scenario(&mut client);

    let bye = client.checked("session.shutdown", json!({}));
    assert_eq!(bye["bye"], true, "{bye}");
    assert_eq!(bye["session_id"], SESSION, "{bye}");
    assert_eq!(bye["pid"], std::process::id(), "{bye}");
    // The ba CLI and the MCP server add whether the daemon exited.
    let mut waited = bye.clone();
    waited["exited"] = json!(true);
    client.validate("session.shutdown", &json!({}), &waited);
}

#[test]
fn daemon_only_results_match_their_result_schema() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let client_socket = socket.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket));

    // Blender init (init_gpu = false) happens on this thread, exactly once.
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),

        runtime_root: socket.parent().unwrap().to_path_buf(),
        session_id: SESSION.to_string(),
        token: Some(TOKEN.to_string()),
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(30)),
        config_path: Some(root.join("config.json")),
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
