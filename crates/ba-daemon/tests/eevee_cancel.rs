//! An EEVEE render cancelled mid-frame stops at its next sample: stock EEVEE's final-render loop
//! had no break check, so a cancelled frame rendered all its samples. GPU only.
//!
//! Everything is measured in the run itself: a full uncancelled render of the frame, then the
//! same frame cancelled part-way, whose cancel must take a small fraction of the full render.
//! A failing run still ends its daemon: the cleanup is bounded and ends in SIGKILL.

use ba_supervisor::ba_protocol::BaConfig;
use ba_supervisor::{SessionClient, SessionManager};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod common;

const SESSION: &str = "teartest-eevee-cancel";

/// Samples of the frame: long enough (tens of seconds here) that a cancel's latency is a small
/// fraction of it, short enough to render once in full.
const SAMPLES: u32 = 8193;

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Ends the test's daemon however the test went: session.shutdown, a bounded wait, then SIGKILL
/// (TerminateProcess on Windows), and waits until the process is gone (the supervisor that
/// spawned it reaps it).
struct Cleanup(SessionManager);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let Some(pid) = self.0.liveness(SESSION).ok().and_then(|l| l.pid()) else {
            return;
        };
        if let Some(record) = self.0.read_record(SESSION) {
            let _ = SessionClient::new(record.socket_path, record.token)
                .call("session.shutdown", json!({}));
        }
        let mut done = || common::process_gone(pid);
        if !common::wait_for(Duration::from_secs(30), &mut done) {
            let Ok(lock) = self.0.life_lock_path(SESSION) else {
                return;
            };
            let _ = ba_supervisor::signal(&lock, ba_supervisor::liveness::KILL);
            assert!(
                common::wait_for(Duration::from_secs(30), &mut done),
                "daemon {pid} survived SIGKILL or was not reaped"
            );
        }
    }
}

fn call(client: &SessionClient, cmd: &str, params: Value) -> Value {
    client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"))
}

#[test]
#[ignore = "needs the GPU"]
fn a_cancelled_eevee_render_stops_at_its_next_sample() {
    let root = common::root("eevee-cancel");
    let tmp = Tmp(root);
    let config = tmp.0.join("config.json");
    std::fs::write(&config, json!({"gpu": true}).to_string()).unwrap();
    let base = BaConfig {
        cache_dir: Some(tmp.0.join("cache")),
        idle_shutdown_secs: 120,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(tmp.0.join("rt")), base);
    manager.set_daemon_launcher(
        ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BAKU_CONFIG", config.as_os_str()),
    );
    manager.set_init_gpu(true);
    let a = manager.ensure_running(SESSION).expect("daemon");
    let _cleanup = Cleanup(manager.clone());
    call(
        &a,
        "script.run",
        json!({"code": format!("const cam = D.cameras.new('c'); const ob = D.objects.new('c', cam);\n\
            C.scene.collection.objects.link(ob); C.scene.camera = ob;\n\
            ob.location = [0, -6, 1]; ob.rotation_euler = [1.4, 0, 0];\n\
            const s = C.scene; s.render.engine = 'BLENDER_EEVEE'; s.eevee.taa_render_samples = {SAMPLES};\n\
            s.render.resolution_x = 1920; s.render.resolution_y = 1080; return true;")}),
    );
    let out = |name: &str| tmp.0.join(name).to_string_lossy().into_owned();

    // The full frame, uncancelled (shaders compiled by a first render).
    call(&a, "render.frame", json!({"path": out("warm.png")}));
    let started = Instant::now();
    call(&a, "render.frame", json!({"path": out("full.png")}));
    let full = started.elapsed();

    // The same frame as a job, cancelled 40% of the way in.
    let started = Instant::now();
    let job = call(
        &a,
        "render.frame",
        json!({"path": out("cancelled.png"), "background": true}),
    );
    let id = job["job_id"].as_str().unwrap().to_string();
    std::thread::sleep(full * 2 / 5);
    let running = call(&a, "job.status", json!({"job_id": id}));
    assert_eq!(running["state"], "running", "cancelled too late: {running}");
    let cancelled = Instant::now();
    call(&a, "job.cancel", json!({"job_id": id}));
    let wait_ms = (full * 2).as_millis() as u64;
    let done = call(&a, "job.wait", json!({"job_id": id, "timeout_ms": wait_ms}));
    let latency = cancelled.elapsed();
    let whole = started.elapsed();
    eprintln!(
        "EEVEE_CANCEL full render {full:?}, cancel latency {latency:?}, cancelled job {whole:?}"
    );
    assert_eq!(done["state"], "cancelled", "{done}");
    assert!(
        !Path::new(&out("cancelled.png")).exists(),
        "a cancelled frame writes nothing"
    );
    // The cancel took a small fraction of the frame: it stopped at the next sample, not after
    // the rest of the frame's samples.
    assert!(
        latency < full / 10,
        "cancel latency {latency:?} against the full render's {full:?}"
    );
    assert!(
        whole < full * 3 / 4,
        "the cancelled job ran {whole:?}, the full frame takes {full:?}"
    );
}
