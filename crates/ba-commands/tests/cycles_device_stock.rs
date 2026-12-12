//! scene.cycles.device is the scene's, as in stock Blender: a GPU-free session's fresh scene says
//! what stock's factory scene says (CPU), saves it, and a script's GPU and CPU survive a render and
//! a save. Its Cycles renders run on the CPU and never warn about the scene's device (GPU-free is
//! CPU by design). Compared with stock Blender 5.3 (`~/opt/blender/blender -b --factory-startup`;
//! that part is skipped when it is missing).
#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

/// A cube, a camera and a sun, rendered with Cycles at 32x18 and 1 sample.
const SCENE: &str = r#"
const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
await bpy.ops.mesh.primitive_cube_add({size: 2});
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.location = [4, -4, 3];
cam.rotation_euler = [1.1, 0, 0.785];
sc.camera = cam;
sc.collection.objects.link(D.objects.new('Key', D.lights.new('Key', 'SUN')));
sc.render.engine = 'CYCLES';
sc.cycles.samples = 1;
sc.render.resolution_x = 32;
sc.render.resolution_y = 18;
"#;

/// What stock Blender's factory scene says, in the same steps: the fresh scene, it saved and
/// reopened, then a script's GPU and CPU, each saved and reopened.
const STOCK_PY: &str = r#"
import bpy, json, sys
out = sys.argv[sys.argv.index("--") + 1]
seen = [bpy.context.scene.cycles.device]
for device in (None, "GPU", "CPU"):
    if device:
        bpy.context.scene.cycles.device = device
    bpy.ops.wm.save_as_mainfile(filepath=out)
    bpy.ops.wm.open_mainfile(filepath=out)
    seen.append(bpy.context.scene.cycles.device)
print("DEVICES" + json.dumps(seen))
"#;

/// Stock Blender's answer (`~/opt/blender/blender`, BA_STOCK_BLENDER overrides), None when it
/// is not installed.
fn stock_devices(dir: &Path) -> Option<Value> {
    let stock = support::stock_blender()?;
    let out = Command::new(&stock)
        .args(["-b", "--factory-startup", "--python-expr", STOCK_PY, "--"])
        .arg(dir.join("stock.blend"))
        .output()
        .expect("run stock blender");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("DEVICES"))
        .unwrap_or_else(|| panic!("stock Blender printed no devices: {stdout}"));
    Some(serde_json::from_str(line).unwrap())
}

/// Whether a render result warns that the scene's device kept Cycles on the CPU.
fn warns_cpu(result: &Value) -> bool {
    result["warnings"].as_array().is_some_and(|w| {
        w.iter().any(|w| {
            w.as_str()
                .is_some_and(|w| w.contains("scene.cycles.device"))
        })
    })
}

/// The session as a daemon starts it (its Cycles compute device resolved), then the stock
/// steps, rendering before each save. Returns the devices seen and, per render, whether it
/// warned and the device it reports.
fn run_session(eng: &BlenderEngine, gpu: bool, dir: &Path) -> (Value, Vec<(bool, String)>) {
    {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-cycles-device-stock");
        let mut cfg = BaConfig {
            gpu: if gpu {
                ba_protocol::GpuMode::On
            } else {
                ba_protocol::GpuMode::Off
            },
            ..BaConfig::default()
        };
        ba_commands::handlers::render::init_cycles_device(eng, &cfg);
        let mut ok = |cmd: &str, params: Value| {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
        };
        let device = |ok: &mut dyn FnMut(&str, Value) -> Value| {
            ok(
                "script.run",
                json!({"code": "return C.scene.cycles.device"}),
            )["result"]
                .clone()
        };
        let mut seen = vec![device(&mut ok)];
        let mut renders = Vec::new();
        let blend = dir.join("ba.blend");
        for set in [None, Some("GPU"), Some("CPU")] {
            ok("script.run", json!({"code": SCENE}));
            if let Some(set) = set {
                ok(
                    "script.run",
                    json!({"code": format!("C.scene.cycles.device = '{set}'")}),
                );
            }
            let frame = ok("render.frame", json!({"path": dir.join("f.png")}));
            renders.push((
                warns_cpu(&frame),
                frame["device"].as_str().unwrap_or_default().to_string(),
            ));
            ok("session.save", json!({"path": blend}));
            ok("session.open", json!({"path": blend}));
            seen.push(device(&mut ok));
        }
        (json!(seen), renders)
    }
}

#[test]
fn a_gpu_free_session_keeps_the_scenes_cycles_device_as_stock_does() {
    let dir = std::env::temp_dir().join(format!("ba_cycles_device_stock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir_in = dir.clone();
    let (seen, renders) = blender_sys::shared_engine(move |eng| run_session(eng, false, &dir_in));
    assert_eq!(seen, json!(["CPU", "CPU", "GPU", "CPU"]));
    for (warned, device) in &renders {
        assert!(!warned, "a GPU-free render does not warn: {renders:?}");
        assert_eq!(device, "CPU");
    }
    if let Some(stock) = stock_devices(&dir) {
        assert_eq!(seen, stock, "stock Blender 5.3");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
