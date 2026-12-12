//! An idle daemon gives back the GPU render data its renders keep only under VRAM pressure, and
//! never inside a command.
//!
//! Pressure is a request in the GPU queue that waits for VRAM. Here it is simulated by a request
//! on the test's own slot prefix that asks for more free VRAM than any card has, so it waits for
//! as long as the test runs. Without it, a daemon that rendered and then sat idle keeps its data.
//! With it, a script that renders, keeps the daemon busy past several pressure readings and
//! renders again is never released in between (the script reads `session.info` itself at each
//! step); once the script has returned, the daemon releases its data and the VRAM it holds drops.
//!
//!   cargo test -p ba-daemon --test gpu_idle_release -- --ignored

use ba_supervisor::gpu_slot::{self, SlotRequest};
use ba_supervisor::{SessionClient, SessionManager};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod common;

const PREFIX: &str = "teartest-idle-release";

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        Self(common::root(&format!("idlerel-{tag}")))
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stops every session of the test's runtime dir, even on panic.
struct Cleanup(SessionManager);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for record in self.0.list_records() {
            let _ = self.0.stop(&record.session_id);
        }
    }
}

fn manager(root: &Path, slot_prefix: &Path) -> SessionManager {
    let config_file = root.join("config.json");
    // The daemon's own renders are admitted without a VRAM check; the pressure comes from the
    // simulated waiter on the same (private) slot prefix.
    std::fs::write(
        &config_file,
        json!({"gpu": true, "gpu_slots": 2, "gpu_min_free_mib": 0, "gpu_slot_prefix": slot_prefix})
            .to_string(),
    )
    .unwrap();
    let base = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("cache")),
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    manager.set_daemon_launcher(
        ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BAKU_CONFIG", config_file.as_os_str()),
    );
    manager.set_init_gpu(true);
    manager
}

fn call(client: &SessionClient, cmd: &str, params: Value) -> Value {
    client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"))
}

fn gpu_state(client: &SessionClient) -> Value {
    call(client, "session.info", json!({}))["gpu"].clone()
}

/// A request that waits for VRAM until `stop`: it asks for more free VRAM than any card has.
fn waiter(prefix: &Path, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let prefix = prefix.to_path_buf();
    std::thread::spawn(move || {
        let request = SlotRequest::new(2, u64::MAX / 4, &prefix);
        let result = gpu_slot::acquire(
            &request,
            &mut gpu_slot::system_free_mib,
            || stop.load(Ordering::SeqCst),
            |_| {},
        );
        assert!(result.is_err(), "the simulated waiter was admitted");
    })
}

const SCENE: &str = "await bpy.ops.mesh.primitive_uv_sphere_add({radius: 1});
await bpy.ops.object.light_add({type: 'SUN'});
await bpy.ops.object.camera_add({location: [0, -6, 0], rotation: [Math.PI / 2, 0, 0]});
C.scene.camera = C.active_object;
C.scene.render.engine = 'BLENDER_EEVEE';
true;";

#[test]
#[ignore = "needs the GPU"]
fn render_data_is_released_only_under_pressure_and_never_inside_a_command() {
    let tmp = Tmp::new("guard");
    let slot_prefix = tmp.0.join("slot");
    let manager = manager(&tmp.0, &slot_prefix);
    let _cleanup = Cleanup(manager.clone());
    let client = manager
        .ensure_running(&format!("{PREFIX}-a"))
        .expect("daemon");
    call(
        &client,
        "session.reset",
        json!({"width": 128, "height": 72}),
    );
    call(&client, "script.run", json!({"code": SCENE}));
    let out = |name: &str| tmp.0.join(name).to_string_lossy().into_owned();

    // No pressure: a daemon that rendered and then sat idle keeps its render data.
    call(
        &client,
        "render.frame",
        json!({"path": out("a.png"), "samples": 4}),
    );
    std::thread::sleep(Duration::from_secs(3));
    let gpu = gpu_state(&client);
    assert!(
        gpu["released"].is_null(),
        "released without pressure: {gpu}"
    );

    // Pressure from here on.
    let stop = Arc::new(AtomicBool::new(false));
    let waiting = waiter(&slot_prefix, stop.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    while gpu_slot::vram_pressure(&slot_prefix, &mut gpu_slot::system_free_mib)
        .unwrap()
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "the simulated waiter never waited for VRAM"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // One script: render, stay busy past several pressure readings (one a second), render
    // again. The daemon is inside a command throughout, so nothing is released in between.
    let script = format!(
        "const seen = [];
const note = async (step) => {{ const info = await ba.session.info({{}}); seen.push([step, info.gpu.released === undefined ? null : info.gpu.released]); }};
await ba.render.frame({{ path: '{first}', samples: 4 }});
await note('after the first render');
const until = Date.now() + 4000; let spin = 0; while (Date.now() < until) spin++;
await note('after 4 s busy');
await ba.render.frame({{ path: '{second}', samples: 4 }});
await note('after the second render');
seen;",
        first = out("b1.png"),
        second = out("b2.png")
    );
    let seen = call(&client, "script.run", json!({"code": script}));
    for row in seen["result"].as_array().expect("the script's notes") {
        assert!(row[1].is_null(), "released inside the script: {row}");
    }

    // The script has returned: the daemon is idle under pressure and gives its data back.
    let deadline = Instant::now() + Duration::from_secs(20);
    let released = loop {
        let gpu = gpu_state(&client);
        if !gpu["released"].is_null() {
            break gpu["released"].clone();
        }
        assert!(Instant::now() < deadline, "never released once idle: {gpu}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(
        released["freed_mib"].as_u64().is_some_and(|mib| mib > 0),
        "the release gave no VRAM back: {released}"
    );

    stop.store(true, Ordering::SeqCst);
    waiting.join().unwrap();
}
