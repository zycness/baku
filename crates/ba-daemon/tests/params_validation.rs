//! Every job.* and config.* request is validated against its spec on the
//! daemon socket, like commands that go through `HandlerRegistry::dispatch`.
//! GPU-free: the daemon runs on this test's main thread with init_gpu = false.

use ba_daemon::ServerOptions;
use ba_protocol::{ErrorCode, Request, Response, write_frame};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

mod common;

fn temp_root() -> PathBuf {
    common::root("params-validation")
}

fn connect(socket: &Path) -> ba_protocol::transport::Stream {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match ba_protocol::transport::connect(socket) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(20)))
                    .unwrap();
                return stream;
            }
            Err(error) => {
                assert!(Instant::now() < deadline, "daemon never listened: {error}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn call(stream: &mut ba_protocol::transport::Stream, cmd: &str, params: Value) -> Response {
    let request = Request {
        id: Some(cmd.to_string()),
        cmd: cmd.to_string(),
        params,
        token: None,
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    write_frame(stream, &request).expect("write request");
    Response::read(stream, &mut |_| {})
        .expect("read response")
        .expect("daemon closed the connection")
}

fn assert_invalid(
    stream: &mut ba_protocol::transport::Stream,
    cmd: &str,
    params: Value,
    needles: &[&str],
) {
    let response = call(stream, cmd, params.clone());
    let error = response
        .error
        .unwrap_or_else(|| panic!("{cmd} {params} must be rejected"));
    assert_eq!(
        error.code,
        ErrorCode::ValidationError,
        "{cmd} {params}: {}",
        error.message
    );
    for needle in needles {
        assert!(
            error.message.contains(needle),
            "{cmd} {params}: {:?} should mention {needle:?}",
            error.message
        );
    }
}

fn client_scenario(socket: &Path, config_path: &Path) {
    let mut stream = connect(socket);
    assert!(call(&mut stream, "job.list", json!({"limit": 5})).ok);

    assert_invalid(
        &mut stream,
        "job.list",
        json!({"bogus": 1, "limit": "x"}),
        &[
            "params.bogus: unexpected parameter",
            "params.limit: expected type integer",
        ],
    );
    assert_invalid(
        &mut stream,
        "job.list",
        json!({"limit": 0}),
        &["params.limit"],
    );
    for cmd in ["job.status", "job.cancel", "job.wait"] {
        assert_invalid(
            &mut stream,
            cmd,
            json!({"job_id": "a", "zz_unknown": 1}),
            &["params.zz_unknown: unexpected parameter"],
        );
        assert_invalid(&mut stream, cmd, json!({}), &["params.job_id"]);
    }
    assert_invalid(
        &mut stream,
        "job.wait",
        json!({"job_id": "a", "timeout_ms": -1}),
        &["params.timeout_ms"],
    );
    assert_invalid(
        &mut stream,
        "job.wait",
        json!({"job_id": "a", "progress": true}),
        &["params.progress: unexpected parameter"],
    );
    // Valid params still reach the job backend.
    let missing = call(&mut stream, "job.status", json!({"job_id": "a"}));
    assert_eq!(
        missing.error.expect("unknown job").code,
        ErrorCode::NotFound
    );

    assert_invalid(
        &mut stream,
        "config.set",
        json!({"log_level": "debug", "persist": "no"}),
        &["params.persist: expected type boolean"],
    );
    assert_invalid(
        &mut stream,
        "config.set",
        json!({"idle_shutdown_secs": 16, "persist": null}),
        &["params.persist"],
    );
    assert_invalid(
        &mut stream,
        "config.set",
        json!({"log_level": "debug", "apply_engine": 1}),
        &["params.apply_engine: expected type boolean"],
    );
    // A bmesh op entry names its op (the MCP and CLI front doors both land here).
    assert_invalid(
        &mut stream,
        "mesh.bmesh_ops",
        json!({"object": "Cube", "ops": [{"cuts": 2}]}),
        &["params.ops[0].op"],
    );
    // The worker pool is gone, so its key is not a config key any more.
    assert_invalid(
        &mut stream,
        "config.set",
        json!({"pool_size": 2}),
        &["pool_size"],
    );
    assert!(!config_path.exists(), "rejected requests must not persist");

    let set = call(
        &mut stream,
        "config.set",
        json!({"log_level": "debug", "persist": false, "apply_engine": false}),
    );
    assert!(set.ok, "{:?}", set.error);
    assert_eq!(set.result.unwrap()["persisted"], false);
    assert!(!config_path.exists());
}

#[test]
fn job_and_config_params_are_validated_on_the_socket() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let config_path = root.join("config.json");

    let client_socket = socket.clone();
    let client_config = config_path.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket, &client_config));

    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),

        runtime_root: socket.parent().unwrap().to_path_buf(),
        session_id: "teartest-fix-params-validation".to_string(),
        token: None,
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(1)),
        config_path: Some(config_path),
        max_jobs_retained: 16,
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
