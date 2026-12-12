//! A GPU session compiles the Cycles kernels GPU renders load in the background from session
//! start, into Cycles' own cache, so the first GPU render after a cold start doesn't pay the
//! compile: commands answer while it runs, and once `gpu.cycles_kernels` says ready the first
//! render compiles no generic kernel. Cycles writes a kernel's archive
//! (`kernels/<device>/<kernel>/PSO_GENERIC/<md5>.bin`) before it counts as loaded, so the
//! archives on disk say what was compiled. The cache starts empty.
//!
//! Machine-generic: only Metal compiles kernels on first use; on another device the session
//! reports no `cycles_kernels`, which is what this checks instead.
//!
//! Run with: cargo test -p ba-daemon --test cycles_warm_kernels -- --ignored

use ba_daemon::ServerOptions;
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

mod common;

fn connect(socket: &Path) -> ba_protocol::transport::Stream {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match ba_protocol::transport::connect(socket) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(300)))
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

fn ok(stream: &mut ba_protocol::transport::Stream, cmd: &str, params: Value) -> Value {
    let request = Request {
        id: Some(cmd.to_string()),
        cmd: cmd.to_string(),
        params: params.clone(),
        token: None,
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    write_frame(stream, &request).expect("write request");
    let response = Response::read(stream, &mut |_| {})
        .expect("read response")
        .expect("daemon closed the connection");
    assert!(response.ok, "{cmd} {params}: {:?}", response.error);
    response.result.unwrap_or(Value::Null)
}

/// The generic kernel archives in Cycles' cache under `cache` (XDG_CACHE_HOME).
fn generic_kernels(cache: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let Ok(devices) = fs::read_dir(cache.join("cycles").join("kernels")) else {
        return found;
    };
    for device in devices.flatten() {
        for kernel in fs::read_dir(device.path()).into_iter().flatten().flatten() {
            let generic = kernel.path().join("PSO_GENERIC");
            for archive in fs::read_dir(generic).into_iter().flatten().flatten() {
                found.insert(archive.path());
            }
        }
    }
    found
}

/// Stops the daemon when the client is done or has failed: session.ping doesn't count as
/// activity, so no idle limit both outlasts a slow warm-up and ends a failed test soon.
struct ShutdownOnDrop<'a>(&'a Path);

impl Drop for ShutdownOnDrop<'_> {
    fn drop(&mut self) {
        if let Ok(mut stream) = ba_protocol::transport::connect(self.0) {
            let request = Request {
                id: Some("shutdown".to_string()),
                cmd: "session.shutdown".to_string(),
                params: json!({}),
                token: None,
                protocol: ba_protocol::PROTOCOL_VERSION,
            };
            if write_frame(&mut stream, &request).is_ok() {
                let _ = read_frame::<_, Value>(&mut stream);
            }
        }
    }
}

fn client_scenario(socket: &Path, cache: &Path) {
    let _shutdown = ShutdownOnDrop(socket);
    let mut stream = connect(socket);
    let gpu = ok(&mut stream, "session.ping", json!({}))["gpu"].clone();
    if gpu["cycles_device"] != "METAL" {
        assert!(
            gpu.get("cycles_kernels").is_none(),
            "nothing to compile: {gpu}"
        );
        return;
    }
    let state = gpu["cycles_kernels"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        state == "compiling" || state == "ready",
        "a Metal session warms Cycles' kernels from the start: {gpu}"
    );

    // Commands answer while the kernels compile.
    let asked = Instant::now();
    ok(&mut stream, "script.run", json!({"code": "return 1;"}));
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "a command waited {:?} for the warm-up",
        asked.elapsed()
    );

    // Ready without any render (a cold system shader cache takes minutes).
    let deadline = Instant::now() + Duration::from_secs(900);
    loop {
        let gpu = ok(&mut stream, "session.ping", json!({}))["gpu"].clone();
        match gpu["cycles_kernels"].as_str() {
            Some("ready") => break,
            Some("compiling") => {}
            _ => panic!("the warm-up did not finish: {gpu}"),
        }
        assert!(Instant::now() < deadline, "kernels still compiling: {gpu}");
        thread::sleep(Duration::from_millis(500));
    }
    let warmed = generic_kernels(cache);
    assert!(
        !warmed.is_empty(),
        "the warm-up wrote nothing to Cycles' cache"
    );

    let frame = ok(
        &mut stream,
        "render.frame",
        json!({"path": cache.join("frame.png"), "engine": "CYCLES", "device": "GPU",
               "width": 64, "height": 36, "samples": 2}),
    );
    assert_eq!(frame["device"], "METAL", "{frame}");
    let compiled: Vec<_> = generic_kernels(cache)
        .difference(&warmed)
        .cloned()
        .collect();
    assert!(
        compiled.is_empty(),
        "the first render compiled generic kernels the warm-up should have: {compiled:?}"
    );
}

#[test]
#[ignore = "needs the GPU"]
fn the_first_gpu_render_finds_the_kernels_compiled() {
    let root = common::root("warm-kernels");
    let cache = root.join("cache");
    fs::create_dir_all(&cache).unwrap();
    // An empty Cycles cache for this process; set before Blender starts and any thread runs.
    unsafe { std::env::set_var("XDG_CACHE_HOME", &cache) };
    let socket = root.join("ba.sock");
    let config_path = root.join("config.json");
    fs::write(
        &config_path,
        json!({"gpu": true, "gpu_slots": 1, "gpu_min_free_mib": 0,
               "gpu_slot_prefix": root.join("slot"), "cycles_device": "AUTO"})
        .to_string(),
    )
    .unwrap();

    let client_socket = socket.clone();
    let client_cache = cache.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket, &client_cache));
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        runtime_root: root.clone(),
        session_id: "teartest-warm-kernels".to_string(),
        token: None,
        gpu: true,
        // Longer than any warm-up: the client stops the daemon when it is done or has failed.
        idle_shutdown: Some(Duration::from_secs(900)),
        config_path: Some(config_path),
        max_jobs_retained: 16,
        log_level: None,
    });
    let outcome = clients.join();
    let _ = fs::remove_dir_all(&root);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
    served.expect("daemon served");
}
