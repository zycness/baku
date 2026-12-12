//! A warm render equals a cold render of the same file, after the render's object set changed.
//!
//! Regression (tear M-REN-1@pixels): ba turns Cycles' persistent render data on for every render
//! (`scene->r.mode |= R_PERSISTENT_DATA` in ba_render_frame), and Cycles' incremental re-sync of
//! that persistent scene is not bit-exact when the set of objects changes. With two lights and the
//! scene's only mesh hidden, adding one object left one pixel 1/255 off a cold render of the same
//! saved file. Stock Blender reproduces it with use_persistent_data on and is exact without it, so
//! the shim now starts a render cold when the object set differs from the one the persistent scene
//! was built from. Cycles CPU, so this runs without a GPU.

use ba_imaging::{PixelTolerance, diff_rgba8};
use ba_supervisor::{SessionClient, SessionManager};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

mod common;

const PREFIX: &str = "teartest-warm-cold-render";

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        Self(common::root(&format!("warm-cold-{tag}")))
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

fn manager(root: &Path) -> SessionManager {
    let config_file = root.join("config.json");
    std::fs::write(
        &config_file,
        json!({"gpu": false, "cycles_device": "CPU", "idle_shutdown_secs": 120}).to_string(),
    )
    .unwrap();
    let base = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("cache")),
        cycles_device: "CPU".into(),
        idle_shutdown_secs: 120,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    manager.set_daemon_launcher(
        ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BAKU_CONFIG", config_file.as_os_str()),
    );
    manager.set_init_gpu(false);
    manager
}

fn call(client: &SessionClient, cmd: &str, params: Value) -> Value {
    client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"))
}

fn rgba(path: &Path) -> (u32, Vec<u8>) {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .to_rgba8();
    (img.width(), img.into_raw())
}

/// Render frame 1 with Cycles into `path` and read the pixels back.
fn render(client: &SessionClient, path: &Path) -> (u32, Vec<u8>) {
    call(
        client,
        "render.frame",
        json!({"engine": "CYCLES", "frame": 1, "path": path}),
    );
    rgba(path)
}

#[test]
fn a_warm_render_equals_a_cold_render_after_the_object_set_changed() {
    let tmp = Tmp::new("objset");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let warm_session = format!("{PREFIX}-warm");
    let cold_session = format!("{PREFIX}-cold");
    let warm = manager.ensure_running(&warm_session).expect("warm daemon");

    // tear's render fixture: a fixed seed, no denoiser and no dithering, so Cycles CPU is
    // bit-exact across processes.
    call(&warm, "session.reset", json!({"width": 32, "height": 18}));
    call(
        &warm,
        "script.run",
        json!({"code": "const sc = C.scene;\n\
            sc.render.engine = 'CYCLES';\n\
            sc.cycles.samples = 4;\n\
            sc.view_settings.view_transform = 'Standard';\n\
            sc.cycles.use_denoising = false;\n\
            sc.cycles.seed = 0;\n\
            sc.cycles.use_animated_seed = false;\n\
            sc.render.dither_intensity = 0.0;\n\
            const cam = D.objects.new('Cam', D.cameras.new('Cam'));\n\
            C.scene.collection.objects.link(cam);\n\
            cam.location = [5, -5, 3.5];\n\
            cam.rotation_euler = Vector([0, 0, 0]).sub(cam.location).to_track_quat('-Z', 'Y').to_euler();\n\
            sc.camera = cam;\n\
            bpy.ops.mesh.primitive_monkey_add();\n\
            C.active_object.name = 'Base';\n\
            const key = D.objects.new('Key', D.lights.new('Key', 'POINT'));\n\
            C.scene.collection.objects.link(key);\n\
            key.data.energy = 800;\n\
            key.location = [3, -2, 4];\n\
            if (!sc.world) sc.world = D.worlds.new('World');\n\
            sc.world.use_nodes = true;\n\
            sc.world.node_tree.nodes.get('Background').inputs.get('Color').default_value = [0.05, 0.06, 0.08, 1];\n\
            return true;"}),
    );

    // The trigger: a render, then the only mesh hidden and a second light added, a second render
    // (a persistent Cycles scene with two lights and no visible mesh), then a new object.
    render(&warm, &tmp.0.join("r1.png"));
    call(
        &warm,
        "script.run",
        json!({"code": "D.objects.get('Base').hide_render = true;\nreturn true;"}),
    );
    call(
        &warm,
        "script.run",
        json!({"code": "const light = D.objects.new('L0', D.lights.new('L0', 'POINT'));\n\
            C.scene.collection.objects.link(light);\n\
            light.data.energy = 100;\n\
            light.data.color = [0.1, 0.1, 0.1];\n\
            light.location = [3, 0, 0];\n\
            return true;"}),
    );
    render(&warm, &tmp.0.join("r2.png"));
    call(
        &warm,
        "script.run",
        json!({"code": "bpy.ops.mesh.primitive_cube_add({size: 2});\n\
            C.active_object.name = 'O1';\n\
            C.active_object.scale = [0.3, 0.3, 0.3];\n\
            return true;"}),
    );

    let warm_path = tmp.0.join("warm.png");
    let (width, warm_px) = render(&warm, &warm_path);
    let blend = tmp.0.join("cold.blend");
    call(&warm, "session.save", json!({"path": &blend, "copy": true}));

    // The same file, opened cold in a second daemon.
    let cold = manager.ensure_running(&cold_session).expect("cold daemon");
    call(&cold, "session.open", json!({"path": &blend}));
    call(
        &cold,
        "script.run",
        json!({"code": "C.scene.cycles.device = 'CPU';\nreturn C.scene.cycles.device;"}),
    );
    let (cold_width, cold_px) = render(&cold, &tmp.0.join("cold.png"));

    assert_eq!(width, cold_width, "warm and cold rendered different sizes");
    let diff = diff_rgba8(&warm_px, &cold_px, width, true);
    assert!(
        PixelTolerance::EXACT.allows(&diff),
        "the warm render differs from a cold render of the same file: {diff:?}"
    );
}
