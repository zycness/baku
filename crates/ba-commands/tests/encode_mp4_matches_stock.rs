//! render.sequence's encode_mp4 writes the movie stock Blender writes for the same scene with
//! FFMPEG output (MPEG-4, H.264, CRF 20 HIGH, its other settings as Blender sets them when FFMPEG
//! is chosen): both movies, decoded the same way (as an image texture through the library's
//! FFmpeg, rendered with Cycles CPU), give the same pixels frame for frame, and the same size and
//! frame count. Compares against `~/opt/blender/blender -b` (BA_STOCK_BLENDER overrides); skipped
//! when stock Blender is missing.

#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

const FRAMES: i32 = 6;

/// A lit, coloured scene under a moving camera, with the default AgX view: every frame differs and
/// the movie carries colour management.
const SCENE: &str = r#"
const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
sc.render.engine = 'CYCLES';
sc.cycles.samples = 4;
sc.cycles.use_denoising = false;
sc.cycles.seed = 1;
sc.render.resolution_x = 64;
sc.render.resolution_y = 48;
sc.render.resolution_percentage = 100;
sc.render.dither_intensity = 0;
sc.frame_start = 1;
sc.frame_end = 6;
sc.world = sc.world || D.worlds.new('World');
sc.world.use_nodes = true;
sc.world.node_tree.nodes.get('Background').inputs.get('Color').default_value = [0.2, 0.3, 0.5, 1];
for (const [i, color] of [[0, [0.9, 0.2, 0.1, 1]], [1, [0.1, 0.8, 0.2, 1]], [2, [0.9, 0.8, 0.1, 1]]]) {
  const me = D.meshes.new('M' + i);
  me.from_pydata([[-0.5, -0.5, 0], [0.5, -0.5, 0], [0.5, 0.5, 0], [-0.5, 0.5, 0]], [], [[0, 1, 2, 3]]);
  const ob = D.objects.new('P' + i, me);
  ob.location = [i - 1, 0, 0];
  sc.collection.objects.link(ob);
  const mat = D.materials.new('Mat' + i);
  mat.node_tree.nodes.get('Principled BSDF').inputs.get('Base Color').default_value = color;
  mat.node_tree.nodes.get('Principled BSDF').inputs.get('Emission Color').default_value = color;
  mat.node_tree.nodes.get('Principled BSDF').inputs.get('Emission Strength').default_value = 2;
  me.materials.append(mat);
}
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
sc.camera = cam;
cam.location = [0, 0, 3];
cam.keyframe_insert('location', {frame: 1});
cam.location = [0.8, 0.3, 2.5];
cam.keyframe_insert('location', {frame: 6});
return true;
"#;

/// Stock's own FFMPEG output for the scene: chosen as in its UI, then MPEG-4, H.264, CRF HIGH.
const STOCK_OUTPUT: &str = r#"
const sc = C.scene;
const is = sc.render.image_settings;
is.media_type = 'VIDEO';
is.file_format = 'FFMPEG';
sc.render.ffmpeg.format = 'MPEG4';
sc.render.ffmpeg.codec = 'H264';
sc.render.ffmpeg.constant_rate_factor = 'HIGH';
sc.render.filepath = STOCK_MOVIE;
sc.render.use_file_extension = false;
return true;
"#;

/// The movie MOVIE on an emissive plane filling an orthographic camera, frame for frame, in a scene
/// of its own (Standard view, no dither).
const DECODE: &str = r#"
const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
sc.render.engine = 'CYCLES';
sc.cycles.samples = 1;
sc.render.resolution_x = 64;
sc.render.resolution_y = 48;
sc.render.resolution_percentage = 100;
sc.render.dither_intensity = 0;
sc.view_settings.view_transform = 'Standard';
sc.frame_start = 1;
sc.frame_end = 6;
sc.world = sc.world || D.worlds.new('World');
sc.world.use_nodes = true;
sc.world.node_tree.nodes.get('Background').inputs.get('Color').default_value = [0, 0, 0, 1];
const me = D.meshes.new('Plane');
me.from_pydata([[-1, -0.75, 0], [1, -0.75, 0], [1, 0.75, 0], [-1, 0.75, 0]], [], [[0, 1, 2, 3]]);
const plane = D.objects.new('Plane', me);
sc.collection.objects.link(plane);
const mat = D.materials.new('Movie');
const nt = mat.node_tree;
nt.nodes.clear();
const coords = nt.nodes.new('ShaderNodeTexCoord');
const tex = nt.nodes.new('ShaderNodeTexImage');
tex.interpolation = 'Closest';
tex.image = D.images.load(MOVIE);
tex.image_user.frame_duration = 6;
tex.image_user.frame_start = 1;
tex.image_user.use_auto_refresh = true;
const emit = nt.nodes.new('ShaderNodeEmission');
const out = nt.nodes.new('ShaderNodeOutputMaterial');
nt.links.new(coords.outputs.get('Generated'), tex.inputs.get('Vector'));
nt.links.new(tex.outputs.get('Color'), emit.inputs.get('Color'));
nt.links.new(emit.outputs[0], out.inputs[0]);
me.materials.append(mat);
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.data.type = 'ORTHO';
cam.data.ortho_scale = 2;
cam.location = [0, 0, 2];
sc.camera = cam;
return {size: [tex.image.size[0], tex.image.size[1]], frames: tex.image.frame_duration};
"#;

fn stock_blender() -> Option<PathBuf> {
    support::stock_blender()
}

fn read_rgba(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgba8()
        .into_raw()
}

/// One Blender per process, so every case shares one test.
#[test]
fn encode_mp4_matches_stock_blenders_movie() {
    let Some(stock) = stock_blender() else {
        eprintln!("skipping: stock Blender not found");
        return;
    };
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-encode-stock");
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
    let dir = std::env::temp_dir().join(format!("ba_encode_stock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let ours = dir.join("ours.mp4");
    let theirs = dir.join("stock.mp4");

    ok("session.reset", json!({}));
    ok("script.run", json!({"code": SCENE}));
    ok(
        "render.sequence",
        json!({"out_dir": dir.join("frames"), "encode_mp4": ours}),
    );
    let consts = format!("const STOCK_MOVIE = {};\n", json!(theirs.to_string_lossy()));
    ok("script.run", json!({"code": consts + STOCK_OUTPUT}));
    let blend = dir.join("scene.blend");
    ok(
        "session.save",
        json!({"path": blend.to_string_lossy(), "copy": true}),
    );
    let out = Command::new(&stock)
        .args(["-b", "--factory-startup"])
        .arg(&blend)
        .arg("-a")
        .output()
        .expect("run stock blender");
    assert!(
        theirs.is_file(),
        "stock Blender wrote no movie: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    let mut decoded = Vec::new();
    for (label, movie) in [("ours", &ours), ("stock", &theirs)] {
        ok("session.reset", json!({}));
        let consts = format!("const MOVIE = {};\n", json!(movie.to_string_lossy()));
        let info = ok("script.run", json!({"code": consts + DECODE}))["result"].clone();
        assert_eq!(info, json!({"size": [64, 48], "frames": FRAMES}), "{label}");
        let frames: Vec<Vec<u8>> = (1..=FRAMES)
            .map(|frame| {
                let png = dir.join(format!("{label}_{frame}.png"));
                ok(
                    "render.frame",
                    json!({"frame": frame, "path": png.to_string_lossy()}),
                );
                read_rgba(&png)
            })
            .collect();
        decoded.push(frames);
    }
    for (frame, (a, b)) in decoded[0].iter().zip(&decoded[1]).enumerate() {
        let diffs = a.chunks(4).zip(b.chunks(4)).filter(|(x, y)| x != y).count();
        assert_eq!(
            diffs,
            0,
            "frame {}: {diffs} px of our movie differ from stock Blender's",
            frame + 1
        );
    }
    assert_ne!(
        decoded[0][0], decoded[0][5],
        "the movie's frames do not change"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
