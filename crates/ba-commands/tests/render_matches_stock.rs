//! render.frame's 8-bit PNG equals stock Blender's for the same .blend, as stock-vs-stock does:
//! dither (scene.render.dither_intensity, also next to clipping), AgX, and straight alpha with
//! film_transparent. Cycles CPU, so it runs without a GPU. Compares against
//! `~/opt/blender/blender -b` (BA_STOCK_BLENDER overrides); skipped when stock Blender is missing.

#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

const SCENE: &str = r#"
const sc = C.scene;
sc.render.engine = 'CYCLES';
sc.cycles.samples = 4;
sc.cycles.use_denoising = false;
sc.cycles.seed = 0;
sc.cycles.use_animated_seed = false;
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
cam.location = [5.0, -5.0, 3.5];
look(cam, [0, 0, 0]);
sc.camera = cam;
await bpy.ops.mesh.primitive_monkey_add();
C.active_object.name = 'Base';
const key = D.lights.new('Key', 'POINT');
const keyObject = D.objects.new('Key', key);
sc.collection.objects.link(keyObject);
key.energy = 800.0;
keyObject.location = [3.0, -2.0, 4.0];
if (!sc.world) sc.world = D.worlds.new('World');
sc.world.use_nodes = true;
const background = sc.world.node_tree.nodes.get('Background');
background.inputs.get('Color').default_value = [0.05, 0.06, 0.08, 1];
background.inputs.get('Strength').default_value = 1.0;
return true;
"#;

fn read_rgba(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgba8()
        .into_raw()
}

/// A JSON value as the JavaScript literal for it.
fn js_value(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{}'", text.replace('\'', "\\'")),
        other => other.to_string(),
    }
}

fn run(ok: &mut impl FnMut(&str, Value) -> Value, code: &str) {
    ok("script.run", json!({"code": code}));
}

#[test]
fn render_frame_matches_stock_blender() {
    let Some(stock) = support::stock_blender() else {
        eprintln!("skipping: stock Blender not found (set BA_STOCK_BLENDER)");
        return;
    };
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-render-stock-parity");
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
    let dir = std::env::temp_dir().join(format!("ba_render_stock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    ok("session.reset", json!({"width": 48, "height": 27}));
    ok("script.run", json!({"code": SCENE}));

    // Each case changes the scene, then ours and stock render the same saved file.
    let cases: [(&str, Vec<(&str, Value)>); 6] = [
        (
            "dither_1",
            vec![("rna:scene.render.dither_intensity", json!(1.0))],
        ),
        (
            "dither_0",
            vec![("rna:scene.render.dither_intensity", json!(0.0))],
        ),
        (
            "agx_dither_0",
            vec![("configure", json!({"view_transform": "AgX"}))],
        ),
        (
            "clipping_dither_1",
            vec![
                ("configure", json!({"view_transform": "Standard"})),
                ("rna:scene.render.dither_intensity", json!(1.0)),
                ("world", json!({"color": [0.0, 0.0, 0.3], "strength": 1.7})),
            ],
        ),
        (
            "film_transparent_rgba",
            vec![
                ("rna:scene.render.dither_intensity", json!(0.0)),
                (
                    "world",
                    json!({"color": [0.05, 0.06, 0.08], "strength": 1.0}),
                ),
                ("configure", json!({"film_transparent": true})),
                ("rna:scene.render.image_settings.color_mode", json!("RGBA")),
            ],
        ),
        // Greyscale, one channel, over the still transparent film.
        (
            "bw",
            vec![("rna:scene.render.image_settings.color_mode", json!("BW"))],
        ),
    ];
    for (label, steps) in cases {
        for (step, value) in steps {
            match step.strip_prefix("rna:") {
                Some(path) => run(
                    &mut ok,
                    &format!("C.{} = {}; return true;", path, js_value(&value)),
                ),
                None if step == "configure" => {
                    let params = value.as_object().expect("configure params");
                    for (key, val) in params {
                        match key.as_str() {
                            "view_transform" => run(
                                &mut ok,
                                &format!(
                                    "C.scene.view_settings.view_transform = '{}'; return true;",
                                    val.as_str().expect("view transform")
                                ),
                            ),
                            "film_transparent" => run(
                                &mut ok,
                                &format!("C.scene.render.film_transparent = {val}; return true;"),
                            ),
                            other => panic!("unknown configure key '{other}'"),
                        }
                    }
                }
                None => {
                    let params = value.as_object().expect("world params");
                    let color: Vec<f64> = params["color"]
                        .as_array()
                        .expect("world color")
                        .iter()
                        .map(|channel| channel.as_f64().expect("world channel"))
                        .collect();
                    let strength = params["strength"].as_f64().expect("world strength");
                    run(
                        &mut ok,
                        &format!(
                            "const sc = C.scene;\n\
                             if (!sc.world) sc.world = D.worlds.new('World');\n\
                             sc.world.use_nodes = true;\n\
                             const background = sc.world.node_tree.nodes.get('Background');\n\
                             background.inputs.get('Color').default_value = [{}, {}, {}, 1];\n\
                             background.inputs.get('Strength').default_value = {strength};\n\
                             return true;",
                            color[0], color[1], color[2]
                        ),
                    );
                }
            }
        }
        let ours = dir.join(format!("ours_{label}.png"));
        ok(
            "render.frame",
            json!({"frame": 1, "path": ours.to_string_lossy()}),
        );
        let blend = dir.join(format!("scene_{label}.blend"));
        ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        let prefix = dir.join(format!("stock_{label}_"));
        let out = Command::new(&stock)
            .args(["-b", "--factory-startup"])
            .arg(&blend)
            .arg("-o")
            .arg(format!("{}#", prefix.display()))
            .args(["-F", "PNG", "-f", "1"])
            .output()
            .expect("run stock blender");
        let stock_png = PathBuf::from(format!("{}1.png", prefix.display()));
        assert!(
            stock_png.is_file(),
            "stock Blender wrote no frame: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let channels = |path: &Path| {
            image::open(path)
                .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
                .color()
                .channel_count()
        };
        assert_eq!(
            channels(&ours),
            channels(&stock_png),
            "{label}: channels differ from stock Blender's"
        );
        let (a, b) = (read_rgba(&ours), read_rgba(&stock_png));
        assert_eq!(a.len(), b.len(), "{label}: image sizes differ");
        let diffs: Vec<(usize, &[u8], &[u8])> = a
            .chunks(4)
            .zip(b.chunks(4))
            .enumerate()
            .filter(|(_, (x, y))| x != y)
            .map(|(i, (x, y))| (i, x, y))
            .collect();
        assert!(
            diffs.is_empty(),
            "{label}: {} px differ from stock Blender, first (px, ours, stock): {:?}",
            diffs.len(),
            &diffs[..diffs.len().min(4)]
        );
        if label == "bw" {
            // JPEG, which Blender's writer also writes with one channel.
            let ours_jpg = dir.join("ours_bw.jpg");
            ok(
                "render.frame",
                json!({"frame": 1, "file_format": "JPEG", "path": ours_jpg.to_string_lossy()}),
            );
            Command::new(&stock)
                .args(["-b", "--factory-startup"])
                .arg(&blend)
                .arg("-o")
                .arg(format!("{}#", prefix.display()))
                .args(["-F", "JPEG", "-f", "1"])
                .output()
                .expect("run stock blender");
            let stock_jpg = PathBuf::from(format!("{}1.jpg", prefix.display()));
            assert_eq!(channels(&ours_jpg), 1, "bw: render.frame's JPEG");
            assert_eq!(
                channels(&ours_jpg),
                channels(&stock_jpg),
                "bw: JPEG channels differ from stock Blender's"
            );
            assert!(
                read_rgba(&ours_jpg) == read_rgba(&stock_jpg),
                "bw: JPEG pixels differ from stock Blender's"
            );
        }
        if label == "film_transparent_rgba" {
            assert!(
                a.chunks(4).any(|p| p[3] > 0 && p[3] < 255),
                "no partially transparent pixels to compare"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
