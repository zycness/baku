//! RS-15: a frame body that is not a JSON object is answered with PARSE_ERROR
//! and the daemon keeps serving (it must not crash or hang the caller).
//!
//! GPU-free by design: Blender is initialised with init_gpu = false. Blender can
//! be initialised only once per OS process, so the daemon runs on the test's
//! main thread and the client is driven from one helper thread, as in
//! rs15_daemon.rs.

use ba_daemon::ServerOptions;
use ba_protocol::{ErrorCode, Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

mod common;

fn temp_root() -> PathBuf {
    common::root("parse-error")
}

fn connect_retry(socket: &Path) -> ba_protocol::transport::Stream {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match ba_protocol::transport::connect(socket) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(20)))
                    .expect("read timeout");
                stream
                    .set_write_timeout(Some(Duration::from_secs(20)))
                    .expect("write timeout");
                return stream;
            }
            Err(error) => {
                if Instant::now() >= deadline {
                    panic!("daemon never accepted a connection on {socket:?}: {error}");
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn call(stream: &mut ba_protocol::transport::Stream, request: &Request) -> Response {
    write_frame(stream, request).expect("write request");
    Response::read(stream, &mut |_| {})
        .expect("read response frame")
        .expect("daemon closed the connection")
}

fn client_scenario(socket: &Path) {
    // A non-object body: serde's struct-from-array form must not be accepted.
    let mut stream = connect_retry(socket);
    let body = br#"[null,""]"#;
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(body);
    stream.write_all(&frame).expect("write malformed frame");
    let value: Value = read_frame(&mut stream)
        .expect("read parse error frame")
        .expect("daemon closed without answering a malformed frame");
    assert_eq!(value["ok"], json!(false), "expected an error response");
    assert_eq!(value["error"]["code"], "PARSE_ERROR", "{value}");
    assert!(
        value.get("id").is_none(),
        "a malformed frame has no request id to echo: {value}"
    );
    // The connection ends after a parse error, but the daemon keeps serving.
    assert!(
        read_frame::<_, Response>(&mut stream)
            .expect("read after parse error")
            .is_none(),
        "the connection should close after a malformed frame"
    );

    let mut stream = connect_retry(socket);
    let response = call(
        &mut stream,
        &Request::new("session.ping", json!({})).with_id("ping-1"),
    );
    assert!(response.ok, "daemon must still answer after a parse error");
    assert_eq!(response.id.as_deref(), Some("ping-1"));

    // An empty cmd is a string, so it is a well-formed envelope; the daemon
    // rejects it as a command it does not know rather than doing anything.
    let response = call(
        &mut stream,
        &Request::new("", json!({})).with_id("empty-cmd"),
    );
    assert_eq!(
        response.error_code(),
        Some(ErrorCode::UnknownCommand),
        "empty cmd: {:?}",
        response.error
    );
}

#[test]
fn daemon_answers_parse_error_for_non_object_body() {
    let root = temp_root();
    let socket = root.join("ba-parse-error.sock");
    let config_path = root.join("config.json");

    let client_socket = socket.clone();
    let client = thread::spawn(move || client_scenario(&client_socket));

    // Blender init (init_gpu = false) happens on this thread, exactly once.
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),

        runtime_root: socket.parent().unwrap().to_path_buf(),
        session_id: "teartest-fix-request-not-array".to_string(),
        token: None,
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(1)),
        config_path: Some(config_path),
        max_jobs_retained: 8,
        log_level: Some("error".to_string()),
    });

    let client_result = client.join();
    assert!(
        served.is_ok(),
        "daemon returned an error: {:?}",
        served.err()
    );
    client_result.expect("client scenario failed");
    assert!(!socket.exists(), "socket file must not survive shutdown");

    let _ = fs::remove_dir_all(&root);
}
