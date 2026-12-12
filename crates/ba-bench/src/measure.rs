//! Measurement runners for the toy scene, an optional external scene,
//! init probes, and optional Cycles checks.
//!
//! Every timing is a median of `repeat` runs unless the metric name says
//! otherwise. Previews are rendered twice and the warm (second) call is reported;
//! the first call's cost is attached as a note. Renders use the same preview
//! modes the agent-facing commands use: Workbench, EEVEE with `simplify_subdiv
//! = 0`, and full-fidelity EEVEE.

use crate::report::{Comparison, Metric, Report, round3};
use crate::scene;
use ba_imaging::compute_image_stats;
use ba_protocol::transport;
use ba_protocol::{Request, Response, read_frame, write_frame};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

pub const EEVEE: &str = "BLENDER_EEVEE";
pub const WORKBENCH: &str = "BLENDER_WORKBENCH";
pub const CYCLES: &str = "CYCLES";

const PREVIEW_W: i32 = 320;
const PREVIEW_H: i32 = 180;
const PREVIEW_SAMPLES: i32 = 4;
const TOY_ANIM_FRAMES: i32 = 16;
const SCENE_ANIM_FRAMES: i32 = 16;

/// Control empty and property the external-scene section creates for its measurements.
const BENCH_CONTROL: &str = "BA_BenchControl";
const BENCH_PROP: &str = "amount";

/// Init a fresh process (only used by the `--init-probe` child mode) and report
/// how long `ba_init` took. Blender may only be initialized once per process,
/// which is why the parent runs each probe in a child process.
pub fn probe_init(gpu: bool) -> Result<Value, String> {
    let t = Instant::now();
    let eng = BlenderEngine::init_default(gpu).map_err(|e| e.to_string())?;
    let init_ms = elapsed_ms(t);
    let version = eng.version();
    let gpu_info = eng
        .gpu_info_json()
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or(Value::Null);
    drop(eng);
    Ok(json!({
        "init_ms": round3(init_ms),
        "init_gpu": gpu,
        "blender_version": version,
        "gpu": gpu_info,
    }))
}

pub fn measure_toy(
    eng: &BlenderEngine,
    out_dir: &Path,
    repeat: usize,
    gpu: bool,
    report: &mut Report,
) {
    let build = match scene::build_toy_scene(eng) {
        Ok(b) => b,
        Err(e) => {
            report.add(Metric::skipped(
                "toy",
                "build",
                format!("toy scene build failed: {e}"),
            ));
            return;
        }
    };
    report.add(Metric::ms("toy", "file_reset", round3(build.reset_ms)).at_most(30.0));
    report.add(Metric::ms(
        "toy",
        "build_24_objects",
        round3(build.build_ms),
    ));
    report.add(
        Metric::ms(
            "toy",
            "object_create_upload_transform",
            round3(build.per_object_ms),
        )
        .with_note("object_create + mesh_upload + transform, per object"),
    );
    report.add(Metric::ms(
        "toy",
        "camera_lights_setup",
        round3(build.setup_ms),
    ));
    report.add(Metric::count("toy", "objects", build.object_count as f64));
    for note in &build.notes {
        report.note(format!("toy: {note}"));
    }

    // Custom property hot path (controls agents drive through custom properties).
    let prop_runs = (repeat.max(5) * 20).max(50);
    let mut prop_us = Vec::with_capacity(prop_runs);
    for i in 0..prop_runs {
        let value = (i % 100) as f64 / 100.0;
        let t = Instant::now();
        if let Err(e) = scene::set_custom_prop(eng, "Controls_Toy", "amount", value) {
            report.add(Metric::skipped("toy", "custom_prop_set", e));
            return;
        }
        prop_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
    }
    report.add(Metric::us("toy", "custom_prop_set", round3(median(prop_us))).at_most(1.0));

    match median_ms(repeat, || eng.depsgraph_update().map(|_| ())) {
        Ok(ms) => report.add(Metric::ms("toy", "depsgraph_update", round3(ms)).at_most(1.0)),
        Err(e) => report.add(Metric::skipped("toy", "depsgraph_update", e)),
    }

    let mut inspect_bytes = 0usize;
    match median_ms(repeat, || {
        eng.scene_inspect_json().map(|s| {
            inspect_bytes = s.len();
        })
    }) {
        Ok(ms) => {
            report.add(Metric::ms("toy", "scene_inspect", round3(ms)).at_most(0.5));
            report.add(Metric::bytes(
                "toy",
                "scene_inspect_bytes",
                inspect_bytes as f64,
            ));
        }
        Err(e) => report.add(Metric::skipped("toy", "scene_inspect", e)),
    }

    measure_snapshots(eng, out_dir, "toy", report);

    if gpu {
        if warm_up(eng, out_dir, report, "toy") {
            measure_previews(eng, out_dir, "toy", report);
            measure_animation(eng, out_dir, "toy", TOY_ANIM_FRAMES, report);
            measure_contact_sheets(eng, out_dir, "toy", report);
        }
    } else {
        report.add(Metric::skipped(
            "toy",
            "gpu_renders",
            "GPU benchmarks disabled (default); pass --gpu when the GPU is free",
        ));
    }
}

pub fn measure_scene(
    eng: &BlenderEngine,
    scene: &Path,
    out_dir: &Path,
    repeat: usize,
    gpu: bool,
    heavy: bool,
    report: &mut Report,
) {
    let t = Instant::now();
    let first_open = eng.file_open(scene);
    let first_open_ms = elapsed_ms(t);
    let mut count = match first_open {
        Ok(count) => count,
        Err(e) => {
            report.add(Metric::skipped(
                "scene",
                "open_scene",
                format!("could not open {}: {e}", scene.display()),
            ));
            return;
        }
    };
    // A warm daemon opens production scenes from page cache; report the first
    // open separately and the median of repeat warm opens against the target.
    let mut open_samples = vec![first_open_ms];
    for _ in 1..repeat.max(2) {
        let t = Instant::now();
        match eng.file_open(scene) {
            Ok(n) => {
                count = n;
                open_samples.push(elapsed_ms(t));
            }
            Err(e) => {
                report.note(format!("warm reopen failed: {e}"));
                break;
            }
        }
    }
    report.add(
        Metric::ms("scene", "open_scene", round3(median(open_samples.clone())))
            .at_most(25.0)
            .with_note(format!(
                "warm median of {} opens; first open {:.1} ms (page-cache dependent)",
                open_samples.len(),
                first_open_ms
            )),
    );
    report.add(Metric::ms(
        "scene",
        "open_scene_first",
        round3(first_open_ms),
    ));
    report.add(Metric::count("scene", "objects", count as f64));

    // The scene gets its own control empty, so any .blend works.
    let mut prop_error = scene::add_object(eng, "EMPTY", BENCH_CONTROL)
        .and_then(|_| scene::set_custom_prop(eng, BENCH_CONTROL, BENCH_PROP, 0.0))
        .err();
    let mut prop_us = Vec::with_capacity(200);
    for i in 0..200 {
        if prop_error.is_some() {
            break;
        }
        let value = (i % 100) as f64 / 100.0;
        let t = Instant::now();
        match scene::set_custom_prop(eng, BENCH_CONTROL, BENCH_PROP, value) {
            Ok(()) => prop_us.push(t.elapsed().as_secs_f64() * 1_000_000.0),
            Err(e) => {
                prop_error = Some(e);
                break;
            }
        }
    }
    match prop_error {
        None if !prop_us.is_empty() => {
            report.add(Metric::us("scene", "custom_prop_set", round3(median(prop_us))).at_most(1.0))
        }
        _ => report.add(Metric::skipped(
            "scene",
            "custom_prop_set",
            prop_error.unwrap_or_else(|| "no samples".into()),
        )),
    }

    match median_ms(repeat, || eng.depsgraph_update().map(|_| ())) {
        Ok(ms) => report.add(Metric::ms("scene", "depsgraph_update", round3(ms)).at_most(1.0)),
        Err(e) => report.add(Metric::skipped("scene", "depsgraph_update", e)),
    }

    let mut inspect_bytes = 0usize;
    match median_ms(repeat, || {
        eng.scene_inspect_json().map(|s| {
            inspect_bytes = s.len();
        })
    }) {
        Ok(ms) => {
            report.add(Metric::ms("scene", "scene_inspect", round3(ms)).at_most(0.5));
            report.add(Metric::bytes(
                "scene",
                "scene_inspect_bytes",
                inspect_bytes as f64,
            ));
        }
        Err(e) => report.add(Metric::skipped("scene", "scene_inspect", e)),
    }

    measure_snapshots(eng, out_dir, "scene", report);

    if !gpu {
        report.add(Metric::skipped(
            "scene",
            "gpu_renders",
            "GPU benchmarks disabled (default); pass --gpu when the GPU is free",
        ));
        return;
    }

    if warm_up(eng, out_dir, report, "scene") {
        measure_previews(eng, out_dir, "scene", report);
        measure_animation(eng, out_dir, "scene", SCENE_ANIM_FRAMES, report);
        measure_contact_sheets(eng, out_dir, "scene", report);
        if heavy {
            measure_heavy_sequence(eng, out_dir, report);
        } else {
            report.add(Metric::skipped(
                "scene",
                "anim_16f_1080p_12spp",
                "pass --heavy to render the 16-frame 1080p 12spp sequence",
            ));
        }
    }
}

pub fn measure_cycles(eng: &BlenderEngine, out_dir: &Path, report: &mut Report) {
    for (device, first_name, warm_name) in [
        ("OPTIX", "optix_first", "optix_warm"),
        ("CUDA", "cuda_first", "cuda_warm"),
        ("HIP", "hip_first", "hip_warm"),
        ("METAL", "metal_first", "metal_warm"),
        ("ONEAPI", "oneapi_first", "oneapi_warm"),
    ] {
        let device_json = match eng.cycles_set_device(device) {
            Ok(v) => v,
            Err(e) => {
                report.add(Metric::skipped(
                    "cycles",
                    first_name,
                    format!("{device} device setup failed: {e}"),
                ));
                continue;
            }
        };
        let path = out_dir.join(format!("cycles_{}.png", device.to_ascii_lowercase()));
        let mut times = Vec::with_capacity(2);
        let mut last_bytes = 0u64;
        let mut err_msg = None;
        for _ in 0..2 {
            match eng.render_frame(
                path.to_str().unwrap_or("cycles.png"),
                Some(CYCLES),
                Some(1),
                PREVIEW_W,
                PREVIEW_H,
                8,
                0,
            ) {
                Ok(result) => {
                    times.push(result.render_ms);
                    last_bytes = result.bytes;
                }
                Err(e) => {
                    err_msg = Some(e.to_string());
                    break;
                }
            }
        }
        match (err_msg, times.as_slice()) {
            (None, [first, warm, ..]) => {
                let stats = compute_image_stats(&path)
                    .map(|s| format!("mean_luma={:.3} is_blank={}", s.mean_luma, s.is_blank))
                    .unwrap_or_else(|e| format!("stats unavailable: {e}"));
                let dev_note = summarize_device(&device_json);
                report.add(
                    Metric::ms("cycles", first_name, round3(*first))
                        .with_note(format!("first 320x180 8spp; device={dev_note}")),
                );
                report.add(
                    Metric::ms("cycles", warm_name, round3(*warm))
                        .at_most(3000.0)
                        .with_note(format!(
                            "warm persistent 320x180 8spp; {stats}; device={dev_note}"
                        )),
                );
                if last_bytes == 0 {
                    report.note(format!("cycles {device}: render produced no PNG bytes"));
                }
            }
            (Some(e), _) => report.add(Metric::skipped(
                "cycles",
                first_name,
                format!("{device} render failed: {e}"),
            )),
            _ => report.add(Metric::skipped("cycles", first_name, "no render result")),
        }
    }
}

/// CPU-only transport cost: a full JSON request/response round trip over a local
/// socket, exactly the framing the `ba` CLI and `ba-daemon` use. Process
/// startup is measured by the RS-16 CLI tests.
pub fn measure_ipc(repeat: usize, report: &mut Report) {
    let iterations = (repeat.max(5) * 20).max(100);
    let request = Request {
        id: Some("bench".into()),
        cmd: "scene.inspect".into(),
        params: json!({"limit": 20, "include_bounds": true}),
        token: None,
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    let small = Response::ok(
        Some("bench".into()),
        json!({"objects": 30, "truncated": false}),
        0.05,
    );
    match ipc_samples(&request, &small, iterations) {
        Ok(samples) => report.add(
            Metric::us("ipc", "cli_daemon_round_trip", round3(median(samples)))
                .at_most(1500.0)
                .with_note(format!(
                    "{iterations} length-prefixed request/response frames over a local socket pair (ba_protocol::transport)"
                )),
        ),
        Err(e) => report.add(Metric::skipped("ipc", "cli_daemon_round_trip", e)),
    }

    // ~22 KB response: the measured size of scene.inspect on one 122-object example scene.
    let objects: Vec<Value> = (0..122)
        .map(|i| {
            json!({
                "name": format!("Obj_{i:03}"),
                "type": "MESH",
                "loc": [i as f64 * 0.01, 0.0, 0.5],
                "rot": [0.0, 0.0, 0.0],
                "scale": [1.0, 1.0, 1.0],
                "parent": Value::Null,
                "materials": ["Base", "Detail"],
                "modifiers": ["SUBSURF", "DISPLACE"],
                "custom_props": {"amount": 0.5},
                "bounds": [-1.0, -1.0, -1.0, 1.0, 1.0, 1.0]
            })
        })
        .collect();
    let large = Response::ok(
        Some("bench".into()),
        json!({"objects": objects, "materials": 58, "world": "World"}),
        0.25,
    );
    let bytes = serde_json::to_vec(&large).map(|v| v.len()).unwrap_or(0);
    match ipc_samples(&request, &large, iterations.min(100)) {
        Ok(samples) => report.add(
            Metric::us("ipc", "cli_daemon_round_trip_22kb", round3(median(samples))).with_note(
                format!(
                    "122-object response, {} bytes; no target (the 1.5 ms target is for session.ping)",
                    crate::report::format_bytes(bytes as f64)
                ),
            ),
        ),
        Err(e) => report.add(Metric::skipped("ipc", "cli_daemon_round_trip_22kb", e)),
    }
}

/// Measure full end-to-end fresh-connection and full CLI process invocation
/// (spawn `ba`, connect, `session.ping`, exit) against a real warm GPU-free `ba-daemon`.
pub fn measure_cli_e2e(repeat: usize, report: &mut Report) {
    let Ok(exe) = std::env::current_exe() else {
        report.add(Metric::skipped(
            "ipc",
            "cli_process_ping",
            "current_exe unavailable",
        ));
        return;
    };
    let Some(bin_dir) = exe.parent() else {
        report.add(Metric::skipped(
            "ipc",
            "cli_process_ping",
            "binary directory unavailable",
        ));
        return;
    };
    let suffix = std::env::consts::EXE_SUFFIX;
    let ba_bin = bin_dir.join(format!("ba{suffix}"));
    let daemon_bin = bin_dir.join(format!("ba-daemon{suffix}"));
    if !ba_bin.is_file() || !daemon_bin.is_file() {
        report.add(Metric::skipped(
            "ipc",
            "cli_process_ping",
            format!(
                "sibling ba / ba-daemon binaries not found in {}",
                bin_dir.display()
            ),
        ));
        return;
    }

    let rt_base = std::env::temp_dir().join(format!("ba-bench-cli-{}", std::process::id()));
    let rt_dir = rt_base.join("baku");
    let _ = std::fs::remove_dir_all(&rt_base);
    if let Err(e) = std::fs::create_dir_all(&rt_dir) {
        report.add(Metric::skipped(
            "ipc",
            "cli_process_ping",
            format!("mkdir: {e}"),
        ));
        return;
    }

    let start = std::process::Command::new(&ba_bin)
        .args(["--session", "bench", "daemon", "start"])
        .env("BAKU_RUNTIME_DIR", &rt_dir)
        .env("BAKU_DAEMON_BIN", &daemon_bin)
        .env("BAKU_GPU", "0")
        .output();
    let start_ok = matches!(&start, Ok(o) if o.status.success());
    if !start_ok {
        let _ = std::fs::remove_dir_all(&rt_dir);
        report.add(Metric::skipped(
            "ipc",
            "cli_process_ping",
            "failed to start warm ba-daemon",
        ));
        return;
    }

    // Read session record for socket path + token so we can time fresh raw socket connects too.
    let rec_path = rt_dir.join("sessions").join("bench.json");
    let rec: Option<Value> = std::fs::read_to_string(&rec_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let sock_path = rec
        .as_ref()
        .and_then(|v| v.get("socket_path").and_then(Value::as_str))
        .map(PathBuf::from);
    let token = rec
        .as_ref()
        .and_then(|v| v.get("token").and_then(Value::as_str))
        .map(str::to_string);

    let runs = repeat.clamp(10, 30);

    // 1. Fresh local socket connect + session.ping + close against the real warm daemon.
    if let Some(sock) = &sock_path {
        let mut conn_samples = Vec::with_capacity(runs);
        let req = Request {
            id: Some("bench-conn".into()),
            cmd: "session.ping".into(),
            params: json!({}),
            token: token.clone(),
            protocol: ba_protocol::PROTOCOL_VERSION,
        };
        let mut ok_all = true;
        for _ in 0..2 {
            if let Ok(mut s) = transport::connect(sock) {
                let _ = write_frame(&mut s, &req);
                let _ = read_frame::<_, Response>(&mut s);
            }
        }
        for _ in 0..runs {
            let t = Instant::now();
            match transport::connect(sock) {
                Ok(mut s) => {
                    if write_frame(&mut s, &req).is_err() {
                        ok_all = false;
                        break;
                    }
                    match read_frame::<_, Response>(&mut s) {
                        Ok(Some(r)) if r.ok => conn_samples.push(elapsed_ms(t)),
                        _ => {
                            ok_all = false;
                            break;
                        }
                    }
                }
                Err(_) => {
                    ok_all = false;
                    break;
                }
            }
        }
        if ok_all && !conn_samples.is_empty() {
            report.add(
                Metric::ms("ipc", "fresh_conn_ping", round3(median(conn_samples)))
                    .at_most(1.0)
                    .with_note(format!(
                        "{runs} fresh connect + session.ping + close against warm ba-daemon"
                    )),
            );
        }
    }

    // 2. Full CLI process path: spawn `ba --session bench session.ping`, connect, reply, exit.
    for _ in 0..2 {
        let _ = std::process::Command::new(&ba_bin)
            .args(["--session", "bench", "session.ping"])
            .env("BAKU_RUNTIME_DIR", &rt_dir)
            .output();
    }
    let mut cli_samples = Vec::with_capacity(runs);
    let mut cli_ok = true;
    for _ in 0..runs {
        let t = Instant::now();
        let out = std::process::Command::new(&ba_bin)
            .args(["--session", "bench", "session.ping"])
            .env("BAKU_RUNTIME_DIR", &rt_dir)
            .output();
        match out {
            Ok(o) if o.status.success() => cli_samples.push(elapsed_ms(t)),
            _ => {
                cli_ok = false;
                break;
            }
        }
    }
    if cli_ok && !cli_samples.is_empty() {
        report.add(
            Metric::ms("ipc", "cli_process_ping", round3(median(cli_samples)))
                .at_most(1.5)
                .with_note(format!(
                    "{runs} full `ba --session bench session.ping` process spawns against warm ba-daemon"
                )),
        );
    } else {
        report.add(Metric::skipped(
            "ipc",
            "cli_process_ping",
            "CLI ping failed",
        ));
    }

    let _ = std::process::Command::new(&ba_bin)
        .args(["--session", "bench", "daemon", "stop"])
        .env("BAKU_RUNTIME_DIR", &rt_dir)
        .output();
    let _ = std::fs::remove_dir_all(&rt_base);
}

/// Round trips over a connected socket pair, the daemon side answering from its own thread as
/// ba-daemon does: a frame larger than the socket buffer (8 KiB on macOS) is only written while
/// the other end reads it.
fn ipc_samples(
    request: &Request,
    response: &Response,
    iterations: usize,
) -> Result<Vec<f64>, String> {
    let (cli, mut daemon) = transport::pair().map_err(|e| e.to_string())?;
    std::thread::scope(|s| {
        let peer = s.spawn(move || -> Result<(), String> {
            for _ in 0..iterations {
                let got: Option<Request> = read_frame(&mut daemon).map_err(|e| e.to_string())?;
                if got.is_none() {
                    return Err("daemon read EOF mid-round-trip".into());
                }
                write_frame(&mut daemon, response).map_err(|e| e.to_string())?;
            }
            Ok(())
        });
        // Owns the client end, so a failure closes it and the daemon side sees EOF.
        let asked = (move || -> Result<Vec<f64>, String> {
            let mut cli = cli;
            let mut samples = Vec::with_capacity(iterations);
            for _ in 0..iterations {
                let t = Instant::now();
                write_frame(&mut cli, request).map_err(|e| e.to_string())?;
                let got: Option<Response> = read_frame(&mut cli).map_err(|e| e.to_string())?;
                if got.is_none() {
                    return Err("cli read EOF mid-round-trip".into());
                }
                samples.push(t.elapsed().as_secs_f64() * 1_000_000.0);
            }
            Ok(samples)
        })();
        let answered = peer
            .join()
            .map_err(|_| "daemon side panicked".to_string())?;
        let samples = asked?;
        answered?;
        Ok(samples)
    })
}

fn summarize_device(raw: &str) -> String {
    let mut s = raw.replace('\n', " ");
    if s.len() > 120 {
        s.truncate(120);
        s.push_str("...");
    }
    s
}

fn measure_previews(
    eng: &BlenderEngine,
    out_dir: &Path,
    scene_name: &'static str,
    report: &mut Report,
) {
    let modes: [(&'static str, &'static str, i32, f64); 3] = [
        ("preview_workbench", WORKBENCH, 0, 35.0),
        ("preview_eevee_fast", EEVEE, 0, 300.0),
        ("preview_eevee_full", EEVEE, -1, 1000.0),
    ];
    for (metric, engine, simplify, target) in modes {
        let path = out_dir.join(format!("{scene_name}_{metric}.png"));
        let mut runs = Vec::with_capacity(2);
        let mut note = String::new();
        let mut failed = None;
        for _ in 0..2 {
            match eng.render_frame(
                path.to_str().unwrap_or("preview.png"),
                Some(engine),
                Some(1),
                PREVIEW_W,
                PREVIEW_H,
                PREVIEW_SAMPLES,
                simplify,
            ) {
                Ok(result) => {
                    runs.push(result.render_ms);
                    match compute_image_stats(&path) {
                        Ok(stats) => {
                            note = format!(
                                "mean_luma={:.3} clipped={:.2}% is_blank={}",
                                stats.mean_luma, stats.clipped_pct, stats.is_blank
                            );
                        }
                        Err(e) => note = format!("stats unavailable: {e}"),
                    }
                }
                Err(e) => {
                    failed = Some(e.to_string());
                    break;
                }
            }
        }
        match (failed, runs.as_slice()) {
            (None, [first, warm, ..]) => {
                let cold_metric = match metric {
                    "preview_eevee_fast" => Some("preview_eevee_fast_cold"),
                    "preview_eevee_full" => Some("preview_eevee_full_cold"),
                    _ => None,
                };
                if let Some(cm) = cold_metric {
                    report.add(
                        Metric::ms(scene_name, cm, round3(*first))
                            .with_note(format!("cold first render; {note}")),
                    );
                }
                report.add(
                    Metric::ms(scene_name, metric, round3(*warm))
                        .at_most(target)
                        .with_note(format!("warm repeat (first={first:.1} ms); {note}")),
                );
            }
            (None, [only]) => {
                report.add(
                    Metric::ms(scene_name, metric, round3(*only))
                        .at_most(target)
                        .with_note(note),
                );
            }
            (Some(e), _) => report.add(Metric::skipped(
                scene_name,
                metric,
                format!("{engine} preview failed: {e}"),
            )),
            _ => report.add(Metric::skipped(
                scene_name,
                metric,
                "no render result returned",
            )),
        }
    }
}

fn measure_animation(
    eng: &BlenderEngine,
    out_dir: &Path,
    scene_name: &'static str,
    frames: i32,
    report: &mut Report,
) {
    let dir = out_dir.join(format!("{scene_name}_anim"));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        report.add(Metric::skipped(
            scene_name,
            "anim_16f_320x180",
            format!("mkdir {} failed: {e}", dir.display()),
        ));
        return;
    }
    let pattern = dir.join("f_####");
    let counter = AtomicUsize::new(0);
    let t = Instant::now();
    let result = unsafe {
        eng.render_anim(
            pattern.to_str().unwrap_or("f_####"),
            Some(EEVEE),
            1,
            frames * 2 - 1,
            2,
            PREVIEW_W,
            PREVIEW_H,
            PREVIEW_SAMPLES,
            -1,
            Some(count_progress),
            &counter as *const AtomicUsize as *mut c_void,
        )
    };
    let wall_ms = elapsed_ms(t);
    match result {
        Ok(anim) if anim.frames_rendered > 0 => {
            let per_frame = anim.total_ms / anim.frames_rendered as f64;
            report.add(
                Metric::ms(scene_name, "anim_16f_320x180", round3(per_frame))
                    .at_most(400.0)
                    .with_note(format!(
                        "{} frames via one RE_RenderAnim; total {:.1} ms, wall {:.1} ms",
                        anim.frames_rendered, anim.total_ms, wall_ms
                    )),
            );
            report.add(
                Metric::count(
                    scene_name,
                    "anim_progress_events",
                    counter.load(Ordering::Relaxed) as f64,
                )
                .target(anim.frames_rendered as f64, Comparison::AtLeast)
                .with_note("per-frame progress callbacks delivered"),
            );
        }
        Ok(anim) => report.add(Metric::skipped(
            scene_name,
            "anim_16f_320x180",
            format!("render_anim rendered {} frames", anim.frames_rendered),
        )),
        Err(e) => report.add(Metric::skipped(
            scene_name,
            "anim_16f_320x180",
            format!("render_anim failed: {e}"),
        )),
    }
}

fn measure_contact_sheets(
    eng: &BlenderEngine,
    out_dir: &Path,
    scene_name: &'static str,
    report: &mut Report,
) {
    // 6 tiles (frames 1,3,5,7,9,11) rendered through ONE RE_RenderAnim each.
    // Compositing itself is ba-imaging's job (RS-02 target: < 25 ms).
    for (metric, engine, simplify, target) in [
        ("contact_sheet_6f_workbench", WORKBENCH, 0, 200.0),
        ("contact_sheet_6f_eevee_fast", EEVEE, 0, 1600.0),
        ("contact_sheet_6f_eevee_full", EEVEE, -1, 2500.0),
    ] {
        let dir = out_dir.join(format!("{scene_name}_{metric}"));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            report.add(Metric::skipped(
                scene_name,
                metric,
                format!("mkdir {} failed: {e}", dir.display()),
            ));
            continue;
        }
        let pattern = dir.join("f_####");
        let frames = [1, 3, 5, 7, 9, 11];
        match unsafe {
            eng.render_frames(
                pattern.to_str().unwrap_or("f_####"),
                Some(engine),
                &frames,
                PREVIEW_W,
                PREVIEW_H,
                PREVIEW_SAMPLES,
                simplify,
                None,
                std::ptr::null_mut(),
            )
        } {
            Ok(anim) => report.add(
                Metric::ms(scene_name, metric, round3(anim.total_ms))
                    .at_most(target)
                    .with_note(format!(
                        "{} tiles, render only; add ba-imaging compositing (<25 ms)",
                        anim.frames_rendered
                    )),
            ),
            Err(e) => report.add(Metric::skipped(
                scene_name,
                metric,
                format!("{engine} contact-sheet render failed: {e}"),
            )),
        }
    }
}

fn measure_heavy_sequence(eng: &BlenderEngine, out_dir: &Path, report: &mut Report) {
    let dir = out_dir.join("scene_anim_1080p");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        report.add(Metric::skipped(
            "scene",
            "anim_16f_1080p_12spp",
            format!("mkdir {} failed: {e}", dir.display()),
        ));
        return;
    }
    let pattern = dir.join("f_####");
    match unsafe {
        eng.render_anim(
            pattern.to_str().unwrap_or("f_####"),
            Some(EEVEE),
            1,
            31,
            2,
            1920,
            1080,
            12,
            -1,
            None,
            std::ptr::null_mut(),
        )
    } {
        Ok(anim) if anim.frames_rendered > 0 => report.add(
            Metric::ms(
                "scene",
                "anim_16f_1080p_12spp",
                round3(anim.total_ms / anim.frames_rendered as f64),
            )
            .at_most(600.0)
            .with_note(format!(
                "{} frames via one RE_RenderAnim; total {:.0} ms",
                anim.frames_rendered, anim.total_ms
            )),
        ),
        Ok(anim) => report.add(Metric::skipped(
            "scene",
            "anim_16f_1080p_12spp",
            format!("rendered {} frames", anim.frames_rendered),
        )),
        Err(e) => report.add(Metric::skipped(
            "scene",
            "anim_16f_1080p_12spp",
            format!("render failed: {e}"),
        )),
    }
}

fn measure_snapshots(
    eng: &BlenderEngine,
    out_dir: &Path,
    scene_name: &'static str,
    report: &mut Report,
) {
    let dir = snapshot_dir(out_dir);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        report.add(Metric::skipped(
            scene_name,
            "snapshot_save",
            format!("snapshot dir {} unavailable: {e}", dir.display()),
        ));
        return;
    }
    let name = if scene_name == "scene" {
        "scene"
    } else {
        "toy"
    };
    let path = dir.join(format!("{name}.blend"));

    let t = Instant::now();
    match eng.file_save_exact(&path) {
        Ok(bytes) => {
            let save_ms = elapsed_ms(t);
            report.add(
                Metric::ms(scene_name, "snapshot_save", round3(save_ms)).with_note(format!(
                    "{name}.blend via BLO_write_file (scratch dir), {} bytes",
                    bytes
                )),
            );
            let t = Instant::now();
            match eng.file_open_copy(&path) {
                Ok(count) => report.add(
                    Metric::ms(scene_name, "snapshot_restore", round3(elapsed_ms(t)))
                        .with_note(format!("reopened snapshot with {count} objects")),
                ),
                Err(e) => report.add(Metric::skipped(
                    scene_name,
                    "snapshot_restore",
                    format!("reopening snapshot failed: {e}"),
                )),
            }
        }
        Err(e) => report.add(Metric::skipped(
            scene_name,
            "snapshot_save",
            format!("save to {} failed: {e}", path.display()),
        )),
    }

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

fn snapshot_dir(_out_dir: &Path) -> PathBuf {
    ba_protocol::scratch_dir().join(format!("ba-bench-{}", std::process::id()))
}

fn warm_up(
    eng: &BlenderEngine,
    out_dir: &Path,
    report: &mut Report,
    scene_name: &'static str,
) -> bool {
    let mut ok = true;
    for engine in [WORKBENCH, EEVEE] {
        let slug = if engine == WORKBENCH {
            "workbench"
        } else {
            "eevee"
        };
        let path = out_dir.join(format!("{scene_name}_warm_{slug}.png"));
        if let Err(e) = eng.render_frame(
            path.to_str().unwrap_or("warm.png"),
            Some(engine),
            Some(1),
            160,
            90,
            1,
            0,
        ) {
            report.add(Metric::skipped(
                scene_name,
                if engine == WORKBENCH {
                    "warmup_workbench"
                } else {
                    "warmup_eevee"
                },
                format!("{engine} warm-up failed: {e}"),
            ));
            ok = false;
        }
    }
    ok
}

unsafe extern "C" fn count_progress(
    _frame: i32,
    _frames_done: i32,
    _total_frames: i32,
    _progress: f32,
    user_data: *mut c_void,
) {
    if !user_data.is_null() {
        let counter = unsafe { &*(user_data as *const AtomicUsize) };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

fn median_ms<F>(repeat: usize, mut f: F) -> Result<f64, String>
where
    F: FnMut() -> Result<(), blender_sys::ShimError>,
{
    let runs = repeat.max(1);
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = Instant::now();
        f().map_err(|e| e.to_string())?;
        samples.push(elapsed_ms(t));
    }
    Ok(median(samples))
}

pub fn median(mut samples: Vec<f64>) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = samples.len() / 2;
    if samples.len().is_multiple_of(2) {
        (samples[mid - 1] + samples[mid]) / 2.0
    } else {
        samples[mid]
    }
}

fn elapsed_ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_handles_odd_even_and_empty() {
        assert_eq!(median(vec![]), 0.0);
        assert_eq!(median(vec![3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(vec![4.0, 1.0, 3.0, 2.0]), 2.5);
    }

    #[test]
    fn progress_callback_counts_events() {
        let counter = AtomicUsize::new(0);
        unsafe {
            count_progress(1, 1, 4, 0.25, &counter as *const AtomicUsize as *mut c_void);
            count_progress(2, 2, 4, 0.5, &counter as *const AtomicUsize as *mut c_void);
        }
        assert_eq!(counter.load(Ordering::Relaxed), 2);
        // A null user data pointer must be ignored, not crash.
        unsafe { count_progress(3, 3, 4, 0.75, std::ptr::null_mut()) };
    }

    #[test]
    fn median_ms_propagates_errors() {
        let mut calls = 0;
        let result = median_ms(2, || {
            calls += 1;
            Err(blender_sys::ShimError {
                code: blender_sys::BA_ERR_BLENDER,
                message: "boom".into(),
            })
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn ipc_round_trip_is_clean_and_measured() {
        let mut report = Report::default();
        measure_ipc(1, &mut report);
        let small = report
            .metrics
            .iter()
            .find(|m| m.name == "cli_daemon_round_trip")
            .expect("small round-trip metric");
        assert!(small.value.unwrap() > 0.0);
        assert_eq!(small.status(), crate::report::Status::Pass);
        let large = report
            .metrics
            .iter()
            .find(|m| m.name == "cli_daemon_round_trip_22kb")
            .expect("large round-trip metric");
        assert!(large.value.unwrap() >= small.value.unwrap());
    }

    /// GPU smoke test. Ignored by default so a busy RTX 5090 is never touched by
    /// `cargo test`; run it after training with:
    /// `cargo test -p ba-bench -- --ignored`.
    #[test]
    #[ignore = "needs GPU; run after training"]
    fn gpu_toy_benchmark_smoke() {
        let eng = BlenderEngine::init_default(true).expect("Vulkan GPU init failed");
        let out = std::env::temp_dir().join(format!("ba_bench_gpu_smoke_{}", std::process::id()));
        std::fs::create_dir_all(&out).expect("temp dir");
        let build = scene::build_toy_scene(&eng).expect("toy scene build");
        assert!(build.object_count >= 24);
        let path = out.join("gpu_smoke.png");
        let result = eng
            .render_frame(
                path.to_str().unwrap(),
                Some(WORKBENCH),
                Some(1),
                160,
                90,
                2,
                0,
            )
            .expect("workbench render");
        assert!(result.bytes > 0);
        let stats = compute_image_stats(&path).expect("decode rendered PNG");
        assert_eq!((stats.width, stats.height), (160, 90));
        drop(eng);
        let _ = std::fs::remove_dir_all(&out);
    }
}
