//! The transport end to end: bind, accept, connect and pair through the same API the daemon and
//! its clients use, on this platform's Unix-domain socket.

use ba_protocol::transport;
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let path = transport::test_root().join(format!(
        "ba-transport-{tag}-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn probe_reports_a_bound_and_a_removed_endpoint() {
    let dir = temp_dir("probe");
    let endpoint = dir.join("s.sock");
    assert!(
        !transport::probe(&endpoint),
        "nothing listens at a missing path"
    );

    let listener = transport::bind(&endpoint).unwrap();
    assert!(transport::probe(&endpoint), "a bound listener accepts");
    drop(listener);

    // Closing the listener leaves the socket file behind on both platforms.
    assert!(endpoint.exists());
    transport::remove_endpoint(&endpoint).unwrap();
    assert!(!endpoint.exists());
    assert!(!transport::probe(&endpoint));
    // Removing a missing endpoint is fine.
    transport::remove_endpoint(&endpoint).unwrap();

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bind_refuses_an_existing_endpoint() {
    let dir = temp_dir("in-use");
    let endpoint = dir.join("s.sock");

    let listener = transport::bind(&endpoint).unwrap();
    let err = transport::bind(&endpoint).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    drop(listener);

    transport::remove_endpoint(&endpoint).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn listener_and_client_carry_a_frame() {
    let dir = temp_dir("frame");
    let endpoint = dir.join("s.sock");
    let listener = transport::bind(&endpoint).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let req: Request = read_frame(&mut stream).unwrap().expect("a request");
        let resp = Response::ok(req.id, json!({"pong": true}), 0.25);
        write_frame(&mut stream, &resp).unwrap();
    });

    let mut client = transport::connect(&endpoint).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = Request::new("session.ping", json!({})).with_id("t1");
    write_frame(&mut client, &req).unwrap();
    let resp: Response = read_frame(&mut client).unwrap().expect("a response");
    assert!(resp.is_ok());
    assert_eq!(resp.id.as_deref(), Some("t1"));
    assert_eq!(resp.result.unwrap()["pong"], true);

    server.join().unwrap();
    drop(client);
    transport::remove_endpoint(&endpoint).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[cfg(windows)]
fn a_path_longer_than_sun_path_is_refused_before_winsock() {
    let dir = temp_dir("long");
    let endpoint = dir.join("x".repeat(transport::MAX_ENDPOINT_PATH_BYTES + 1));
    assert!(
        endpoint.to_str().unwrap().len() > transport::MAX_ENDPOINT_PATH_BYTES,
        "the test path must be too long"
    );

    let err = transport::bind(&endpoint).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        err.to_string()
            .contains(&transport::MAX_ENDPOINT_PATH_BYTES.to_string()),
        "the error names the limit: {err}"
    );
    assert!(transport::connect(&endpoint).is_err());

    let _ = fs::remove_dir_all(&dir);
}
