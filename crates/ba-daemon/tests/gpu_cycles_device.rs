//! A GPU session resolves Cycles' compute device type at session start, so Blender's own
//! `scene.cycles.device` alone decides where a Cycles render runs, reports the resolved device
//! as `gpu.cycles_device`, names the GPU module in `gpu.backend` after a render instead of
//! "lazy", and admits only renders that use the card: GPU takes a slot, CPU takes none.
//!
//! Machine-generic: when this machine has no usable compute device (no CUDA/OptiX/HIP/oneAPI/
//! Metal), the session reports CPU with a reason and no Cycles render waits for the card, which
//! is what this checks instead.
//!
//! Run with: cargo test -p ba-daemon --test gpu_cycles_device -- --ignored

use ba_daemon::ServerOptions;
use ba_protocol::{Request, Response, write_frame};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

mod common;

fn temp_root() -> PathBuf {
    common::root("gpu-cycles-device")
}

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

/// The one gpu block session.ping and session.info share.
fn gpu_state(stream: &mut ba_protocol::transport::Stream) -> Value {
    let ping = ok(stream, "session.ping", json!({}));
    let info = ok(stream, "session.info", json!({}));
    assert_eq!(ping["gpu"], info["gpu"], "one gpu block, one shape");
    ping["gpu"].clone()
}

fn set_scene_device(stream: &mut ba_protocol::transport::Stream, device: &str) {
    ok(
        stream,
        "script.run",
        json!({"code": format!("C.scene.cycles.device = '{device}';\nreturn C.scene.cycles.device;")}),
    );
}

fn cycles_frame(stream: &mut ba_protocol::transport::Stream, path: &Path) -> Value {
    ok(
        stream,
        "render.frame",
        json!({"path": path, "engine": "CYCLES", "width": 64, "height": 36, "samples": 2}),
    )
}

/// Whether a render took a GPU slot, checking the report is complete when it did.
fn took_a_slot(result: &Value) -> bool {
    match result.get("gpu_slot") {
        None | Some(Value::Null) => {
            assert!(
                result.get("gpu_wait_ms").is_none(),
                "no slot, so no wait is reported: {result}"
            );
            false
        }
        Some(slot) => {
            assert!(slot["slot"].is_u64(), "{result}");
            assert!(result["gpu_wait_ms"].is_number(), "{result}");
            true
        }
    }
}

fn client_scenario(socket: &Path, root: &Path) {
    let mut stream = connect(socket);

    // Session start resolved the compute device type: no render, no init_gpu, no extra call.
    let gpu = gpu_state(&mut stream);
    assert_eq!(gpu["enabled"], true, "{gpu}");
    let device = gpu["cycles_device"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        !matches!(device.as_str(), "" | "NONE" | "lazy"),
        "the gpu block must name the resolved Cycles device: {gpu}"
    );
    let on_card = device != "CPU";

    ok(
        &mut stream,
        "session.reset",
        json!({"width": 64, "height": 36}),
    );
    ok(
        &mut stream,
        "script.run",
        json!({"code": "const cam = D.objects.new('Cam', D.cameras.new('Cam'));\n\
            C.scene.collection.objects.link(cam);\n\
            cam.location = [4, -4, 3];\n\
            cam.rotation_euler = Vector([0, 0, 0]).sub(cam.location).to_track_quat('-Z', 'Y').to_euler();\n\
            C.scene.camera = cam;\n\
            return true;"}),
    );
    // The scene's engine, so render.sequence (which has no engine override) renders Cycles too.
    ok(
        &mut stream,
        "script.run",
        json!({"code": "const sc = C.scene;\n\
            sc.render.engine = 'CYCLES';\n\
            sc.cycles.samples = 2;\n\
            sc.render.resolution_x = 64;\n\
            sc.render.resolution_y = 36;\n\
            return sc.render.engine;"}),
    );

    if !on_card {
        // No usable compute device here: the reason says so, and a Cycles render neither takes
        // a slot nor waits for one. That is the whole contract on such a machine.
        let reason = gpu["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("Cycles compute device"),
            "a GPU session without a compute device must say why: {gpu}"
        );
        set_scene_device(&mut stream, "GPU");
        let cpu = cycles_frame(&mut stream, &root.join("f1.png"));
        assert_eq!(cpu["device"], "CPU", "{cpu}");
        assert!(!took_a_slot(&cpu), "{cpu}");
        return;
    }

    // scene.cycles.device = GPU alone renders on the resolved compute device and takes a slot.
    set_scene_device(&mut stream, "GPU");
    let on_gpu = cycles_frame(&mut stream, &root.join("f1.png"));
    assert!(root.join("f1.png").exists(), "{on_gpu}");
    assert_eq!(on_gpu["engine"], "CYCLES", "{on_gpu}");
    assert_eq!(
        on_gpu["device"],
        device.as_str(),
        "the render reports the device the gpu block names: {on_gpu}"
    );
    assert!(took_a_slot(&on_gpu), "{on_gpu}");

    // backend names Blender's GPU module after a render: "lazy" means not initialised, nothing
    // else. The resolved compute device is unchanged by rendering.
    let after = gpu_state(&mut stream);
    assert_ne!(after["backend"], "lazy", "{after}");
    assert_eq!(after["cycles_device"], device.as_str(), "{after}");

    // Blender's own property is honoured the other way: CPU renders on the CPU, takes no slot
    // and waits for nothing, without changing the session's compute device.
    set_scene_device(&mut stream, "CPU");
    let on_cpu = cycles_frame(&mut stream, &root.join("f2.png"));
    assert_eq!(on_cpu["device"], "CPU", "{on_cpu}");
    assert!(
        !took_a_slot(&on_cpu),
        "a Cycles render on the CPU must not take or wait for a GPU slot: {on_cpu}"
    );
    assert_eq!(
        gpu_state(&mut stream)["cycles_device"],
        device.as_str(),
        "the session's compute device is not the scene's choice of processor"
    );

    // EEVEE in the same scene still renders on the card, so it still takes a slot.
    let eevee = ok(
        &mut stream,
        "render.frame",
        json!({"path": root.join("f3.png"), "engine": "BLENDER_EEVEE", "width": 64, "height": 36, "samples": 1}),
    );
    assert_eq!(eevee["device"], "GPU", "{eevee}");
    assert!(took_a_slot(&eevee), "{eevee}");

    // Back to the GPU: the device and its admission come back, and render.sequence agrees.
    set_scene_device(&mut stream, "GPU");
    let again = cycles_frame(&mut stream, &root.join("f4.png"));
    assert_eq!(again["device"], device.as_str(), "{again}");
    assert!(took_a_slot(&again), "{again}");
    let seq = ok(
        &mut stream,
        "render.sequence",
        json!({"out_dir": root.join("seq"), "frame_start": 1, "frame_end": 1, "width": 64, "height": 36, "samples": 2}),
    );
    assert_eq!(seq["device"], device.as_str(), "{seq}");
}

#[test]
#[ignore = "needs the GPU"]
fn a_gpu_session_resolves_reports_and_admits_its_cycles_device() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let config_path = root.join("config.json");
    // Private slot files and no VRAM gate: this checks which renders ask for admission, not how
    // they share the machine's slots with other sessions.
    fs::write(
        &config_path,
        json!({
            "gpu": true,
            "gpu_slots": 1,
            "gpu_min_free_mib": 0,
            "gpu_slot_prefix": root.join("slot"),
            "cycles_device": "AUTO",
        })
        .to_string(),
    )
    .expect("write config");

    let client_socket = socket.clone();
    let client_root = root.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket, &client_root));

    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),

        runtime_root: socket.parent().unwrap().to_path_buf(),
        session_id: "teartest-fix-cycles-gpu-device".to_string(),
        token: None,
        gpu: true,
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
