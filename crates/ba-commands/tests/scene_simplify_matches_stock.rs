//! Renders use the scene's own Simplify settings, like stock `blender -b`: a Cycles CPU scene
//! with Simplify on (max subdivision 0 over a SUBSURF at render level 2) renders bit for bit
//! as stock renders the same .blend, and differs from the same scene with Simplify off.
//! GPU-free; needs stock Blender (BA_STOCK_BLENDER, default ~/opt/blender/blender).

#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

const SCENE: &str = r#"
const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
bpy.ops.mesh.primitive_cube_add({size: 2});
const cube = C.active_object;
cube.modifiers.new("S", "SUBSURF").render_levels = 2;
const cam = D.objects.new("Cam", D.cameras.new("Cam"));
sc.collection.objects.link(cam);
cam.location = [4, -4, 3];
cam.rotation_euler = [1.1, 0, 0.785];
sc.camera = cam;
const light = D.objects.new("Key", D.lights.new("Key", "SUN"));
sc.collection.objects.link(light);
light.rotation_euler = [0.6, 0.2, 0.4];
const r = sc.render;
r.engine = "CYCLES";
sc.cycles.device = "CPU";
sc.cycles.samples = 2;
sc.cycles.seed = 0;
sc.cycles.use_denoising = false;
r.resolution_x = 64;
r.resolution_y = 36;
r.resolution_percentage = 100;
r.dither_intensity = 0;
sc.view_settings.view_transform = "Standard";
r.image_settings.file_format = "PNG";
r.image_settings.color_mode = "RGB";
r.use_simplify = true;
r.simplify_subdivision_render = 0;
"#;

fn rgb(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()))
        .to_rgb8()
        .into_raw()
}

/// Render frame 1 of `blend` with stock Blender to `<prefix>1.png`.
fn stock_render(stock: &Path, blend: &Path, prefix: &Path) {
    let status = Command::new(stock)
        .args(["-b", "--factory-startup"])
        .arg(blend)
        .arg("-o")
        .arg(format!("{}#", prefix.display()))
        .args(["-F", "PNG", "-x", "1", "-f", "1"])
        .output()
        .expect("run stock Blender");
    assert!(status.status.success(), "stock render failed: {status:?}");
}

#[test]
fn scene_simplify_renders_like_stock_blender() {
    let stock = support::stock_blender().unwrap_or_else(|| {
        panic!(
            "stock Blender not found (set BA_STOCK_BLENDER or install it at ~/opt/blender/blender)"
        )
    });
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-scene-simplify");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_scene_simplify_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    ok("session.reset", json!({}));
    ok("script.run", json!({"code": SCENE}));
    let mut render = |simplify: bool, name: &str| -> (Vec<u8>, Vec<u8>) {
        ok(
            "script.run",
            json!({"code": format!("C.scene.render.use_simplify = {simplify}")}),
        );
        let blend = dir.join(format!("{name}.blend"));
        ok("session.save", json!({"path": blend}));
        let ours = dir.join(format!("{name}_ba.png"));
        ok("render.frame", json!({"frame": 1, "path": ours}));
        stock_render(&stock, &blend, &dir.join(format!("{name}_stock_")));
        (rgb(&ours), rgb(&dir.join(format!("{name}_stock_1.png"))))
    };
    let (ba_on, stock_on) = render(true, "simplify_on");
    let (ba_off, stock_off) = render(false, "simplify_off");
    assert!(
        ba_on == stock_on,
        "Simplify on: ba differs from stock Blender"
    );
    assert!(
        ba_off == stock_off,
        "Simplify off: ba differs from stock Blender"
    );
    // The scene's Simplify really changes the render (it used to be cleared for every render).
    assert!(ba_on != ba_off, "Simplify on and off render the same");
    let _ = std::fs::remove_dir_all(&dir);
}
