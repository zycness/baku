//! A keyed `scene.render.*` setting renders as in stock Blender: `render.frame({frame})` alone
//! uses the value of the last evaluation, as `blender -b -f N` does, and `frame_set(N)` before
//! `render.frame()` uses the keyed value, as stock `frame_set(N)` and a still render do, also on
//! a warm session that already rendered that frame (Cycles' persistent data resamples the
//! objects' motion when the shutter interval changes, and lowers its sample count). Keyed: the
//! motion blur shutter, the motion blur position and Cycles' samples, on a monkey moving along x.
//! Cycles CPU, so it runs without a GPU.
//! Compares against `~/opt/blender/blender -b` (BA_STOCK_BLENDER overrides); skipped when stock
//! Blender is missing.

#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Deterministic Cycles CPU settings, a camera looking at the origin and a monkey moving +0.75
/// along x per frame around frames 1 to 5, with motion blur on. Lit by the world only: an object
/// Cycles re-syncs on every render (a light) would resample every object's motion and hide a
/// stale shutter interval.
const SCENE: &str = r#"
const sc = C.scene;
sc.render.engine = 'CYCLES';
sc.cycles.samples = 4;
sc.cycles.use_denoising = false;
sc.cycles.seed = 0;
sc.cycles.use_animated_seed = false;
sc.render.dither_intensity = 0.0;
sc.render.use_motion_blur = true;
sc.view_settings.view_transform = 'Standard';
const look = (ob, at) => {
  const d = Vector(at).sub(ob.location);
  const back = d.mul(-1 / d.length);
  const right = Vector([0, 0, 1]).cross(back).normalized();
  const up = back.cross(right);
  ob.rotation_euler = Matrix([[right.x, up.x, back.x], [right.y, up.y, back.y], [right.z, up.z, back.z]]).to_euler('XYZ').toArray();
};
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.location = [0.0, -8.0, 0.0];
look(cam, [0, 0, 0]);
sc.camera = cam;
await bpy.ops.mesh.primitive_monkey_add();
const base = C.active_object;
base.name = 'Base';
for (const [frame, x] of [[-20, -17.25], [1, -1.5], [5, 1.5], [25, 16.5]]) {
  base.location = [x, 0, 0];
  base.keyframe_insert('location', {index: 0, frame});
}
if (!sc.world) sc.world = D.worlds.new('World');
sc.world.use_nodes = true;
const background = sc.world.node_tree.nodes.get('Background');
background.inputs.get('Color').default_value = [0.05, 0.06, 0.08, 1];
background.inputs.get('Strength').default_value = 3.0;
return true;
"#;

/// Stock: `frame_set(N)`, then a still render to the given path.
const STOCK_FRAME_SET: &str = "import bpy, sys\n\
args = sys.argv[sys.argv.index('--') + 1:]\n\
sc = bpy.context.scene\n\
sc.frame_set(int(args[0]))\n\
sc.render.image_settings.file_format = 'PNG'\n\
sc.render.filepath = args[1]\n\
bpy.ops.render.render(write_still=True)\n";

fn read_rgba(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgba8()
        .into_raw()
}

fn differing_px(a: &Path, b: &Path) -> usize {
    let (a, b) = (read_rgba(a), read_rgba(b));
    assert_eq!(a.len(), b.len(), "image sizes differ");
    a.chunks(4).zip(b.chunks(4)).filter(|(x, y)| x != y).count()
}

#[test]
fn keyed_render_settings_match_stock_blender() {
    let Some(stock) = support::stock_blender() else {
        eprintln!("skipping: stock Blender not found (set BA_STOCK_BLENDER)");
        return;
    };
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-keyed-render-settings");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_keyed_settings_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let png = |name: &str| dir.join(format!("{name}.png"));

    // (label, owner, property, value at frame 1, value at frame 5, whether render.frame({frame})
    // alone keeps the last evaluation's value (scene.render's do, Cycles reads its own settings
    // from the evaluated scene), the frames frame_set renders after render.frame({frame: 5}):
    // frame 5 first warm-renders the frame just rendered with the other shutter, frame 1 first
    // drops from 16 spp to 1 while the scene's own value stays 1)
    let cases = [
        (
            "shutter",
            "render",
            "motion_blur_shutter",
            "0.05",
            "1.5",
            true,
            [5, 1],
        ),
        (
            "position",
            "render",
            "motion_blur_position",
            "'START'",
            "'END'",
            true,
            [5, 1],
        ),
        ("samples", "cycles", "samples", "1", "16", false, [1, 5]),
    ];
    let mut failures = Vec::new();
    for (label, owner, prop, at1, at5, stale_alone, frames) in cases {
        ok("session.reset", json!({"width": 64, "height": 36}));
        ok("script.run", json!({"code": SCENE}));
        ok(
            "script.run",
            json!({"code": format!(
                "const r = C.scene.{owner};\n\
                 r.{prop} = {at1}; r.keyframe_insert('{prop}', {{frame: 1}});\n\
                 r.{prop} = {at5}; r.keyframe_insert('{prop}', {{frame: 5}});\n\
                 C.scene.frame_set(1);\n\
                 return true;"
            )}),
        );
        let blend = dir.join(format!("{label}.blend"));
        ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        ok("session.open", json!({"path": blend.to_string_lossy()}));

        // render.frame({frame: 5}) alone, as `blender -b -f 5`: the value of the last evaluation.
        let ours = png(&format!("{label}_frame5"));
        ok(
            "render.frame",
            json!({"frame": 5, "path": ours.to_string_lossy()}),
        );
        let prefix = dir.join(format!("stock_{label}_f"));
        Command::new(&stock)
            .args(["-b", "--factory-startup"])
            .arg(&blend)
            .arg("-o")
            .arg(format!("{}#", prefix.display()))
            .args(["-F", "PNG", "-f", "5"])
            .output()
            .expect("run stock blender");
        let stock_f5 = PathBuf::from(format!("{}5.png", prefix.display()));
        // frame_set(N), then render.frame(), as stock frame_set(N) and a still render.
        let stock_set = |frame: i32| -> PathBuf {
            let out = png(&format!("stock_{label}_set{frame}"));
            Command::new(&stock)
                .args(["-b", "--factory-startup"])
                .arg(&blend)
                .args(["--python-expr", STOCK_FRAME_SET, "--"])
                .arg(frame.to_string())
                .arg(&out)
                .output()
                .expect("run stock blender");
            out
        };
        let mut compare = |name: &str, ours: &Path, stock: &Path| {
            assert!(stock.is_file(), "{name}: stock Blender wrote no frame");
            let n = differing_px(ours, stock);
            eprintln!("CASE {name}: {n} px differ from stock");
            if n != 0 {
                failures.push(format!("{name}: {n} px differ from stock Blender"));
            }
        };
        compare(&format!("{label}_frame5"), &ours, &stock_f5);
        for frame in frames {
            ok(
                "script.run",
                json!({"code": format!("C.scene.frame_set({frame}); return true;")}),
            );
            let ours = png(&format!("{label}_set{frame}"));
            ok("render.frame", json!({"path": ours.to_string_lossy()}));
            let theirs = stock_set(frame);
            compare(&format!("{label}_set{frame}"), &ours, &theirs);
        }
        // The keys reach the render: the keyed value at frame 5 differs from the stale one.
        if stale_alone
            && read_rgba(&png(&format!("{label}_set5")))
                == read_rgba(&png(&format!("{label}_frame5")))
        {
            failures.push(format!(
                "{label}: the keyed value has no visible effect; the case tests nothing"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "keyed render settings differ from stock:\n{}",
        failures.join("\n")
    );
}
