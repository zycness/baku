//! Blender's static Vulkan pipeline cache (`<shader cache>/blender/vk-pipeline-cache/static.bin`)
//! is shared by every daemon, and each one rewrites it when it exits.
//!
//! Regression: a daemon wrote only the pipelines it held in memory, so one that started before
//! another wrote the file (and so never read that daemon's pipelines) replaced them with its own
//! smaller set when it exited after it: last writer wins. Here a Workbench daemon starts first,
//! an EEVEE daemon renders and exits, then the Workbench daemon exits. The file must still hold
//! the EEVEE daemon's pipelines. The cache data is the driver's own opaque format, so what the
//! test can observe is the file: after the Workbench daemon it must be no smaller than the EEVEE
//! daemon left it (a Workbench-only set is a fraction of EEVEE's).
//!
//!   cargo test -p ba-daemon --test gpu_pipeline_cache -- --ignored
//!
//! Unix only: the file is asserted under `config.cache_dir`, which Blender reads as
//! XDG_CACHE_HOME on Unix; on Windows its cache folder comes from %LOCALAPPDATA% instead.

#![cfg(unix)]

use ba_supervisor::{SessionClient, SessionManager};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

mod common;

const PREFIX: &str = "teartest-pipeline-cache";

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        Self(common::root(&format!("pipecache-{tag}")))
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
    std::fs::write(&config_file, json!({"gpu": true}).to_string()).unwrap();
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

/// A small scene (a sphere, a light, a camera) rendered once with `engine`.
fn render(client: &SessionClient, engine: &str, out: &Path) {
    call(client, "session.reset", json!({"width": 64, "height": 36}));
    call(
        client,
        "script.run",
        json!({"code": "await bpy.ops.mesh.primitive_uv_sphere_add({radius: 1});\n\
            await bpy.ops.object.light_add({type: 'SUN'});\n\
            await bpy.ops.object.camera_add({location: [0, -6, 0], rotation: [Math.PI / 2, 0, 0]});\n\
            C.scene.camera = C.active_object;\n\
            true;"}),
    );
    call(
        client,
        "render.frame",
        json!({"engine": engine, "path": out, "samples": 1}),
    );
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .len()
}

#[test]
#[ignore = "needs the GPU"]
fn a_daemon_exiting_last_keeps_the_pipelines_another_wrote_meanwhile() {
    let tmp = Tmp::new("lastwriter");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let file = tmp.0.join("cache/blender/vk-pipeline-cache/static.bin");

    // The Workbench daemon starts first: the file does not exist yet when it reads it.
    let workbench_session = format!("{PREFIX}-workbench");
    let workbench = manager.ensure_running(&workbench_session).expect("daemon");
    render(
        &workbench,
        "BLENDER_WORKBENCH",
        &tmp.0.join("workbench.png"),
    );
    assert!(!file.exists(), "no daemon has exited yet");

    let eevee_session = format!("{PREFIX}-eevee");
    let eevee = manager.ensure_running(&eevee_session).expect("daemon");
    render(&eevee, "BLENDER_EEVEE", &tmp.0.join("eevee.png"));
    drop(eevee);
    assert!(manager.stop(&eevee_session).unwrap());
    let eevee_len = file_len(&file);

    drop(workbench);
    assert!(manager.stop(&workbench_session).unwrap());
    let after = file_len(&file);
    assert!(
        after >= eevee_len,
        "the Workbench daemon exiting last cut the pipeline cache from {eevee_len} to {after} bytes"
    );
}
