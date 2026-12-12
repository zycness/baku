//! Movie files, as stock Blender reads and writes them through its own FFmpeg: the library writes
//! a short H.264 MP4 (the scene's VIDEO output), loads it as an image and as a movie clip with its
//! size and frame count, and an image texture of it renders a chosen frame with the pixels stock
//! Blender renders from the same .blend. bpy.app reports FFmpeg as stock does. Cycles CPU, so it
//! runs without a GPU. Compares against `~/opt/blender/blender -b` (BA_STOCK_BLENDER overrides);
//! skipped when stock Blender is missing.

#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

const FRAMES: i32 = 12;

/// 64x48, 12 frames whose world colour runs red, green, blue: each frame differs.
const WRITE_MOVIE: &str = r#"
const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
sc.render.engine = 'CYCLES';
sc.cycles.samples = 1;
sc.cycles.use_denoising = false;
sc.render.resolution_x = 64;
sc.render.resolution_y = 48;
sc.render.resolution_percentage = 100;
sc.render.dither_intensity = 0;
sc.frame_start = 1;
sc.frame_end = 12;
sc.view_settings.view_transform = 'Standard';
sc.world = sc.world || D.worlds.new('World');
sc.world.use_nodes = true;
const color = sc.world.node_tree.nodes.get('Background').inputs.get('Color');
for (const [frame, value] of [[1, [1, 0, 0, 1]], [6, [0, 1, 0, 1]], [12, [0, 0, 1, 1]]]) {
  color.default_value = value;
  color.keyframe_insert('default_value', {frame});
}
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
sc.camera = cam;
const is = sc.render.image_settings;
is.media_type = 'VIDEO';
is.file_format = 'FFMPEG';
sc.render.ffmpeg.format = 'MPEG4';
sc.render.ffmpeg.codec = 'H264';
sc.render.filepath = PREFIX;
return bpy.ops.render.render({animation: true});
"#;

/// The movie on an emissive plane filling an orthographic camera, frame for frame.
const TEXTURED: &str = r#"
const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
sc.animation_data_clear();
sc.world.animation_data_clear();
sc.world.node_tree.animation_data_clear();
sc.world.node_tree.nodes.get('Background').inputs.get('Color').default_value = [0, 0, 0, 1];
const is = sc.render.image_settings;
is.media_type = 'IMAGE';
is.file_format = 'PNG';
const me = D.meshes.new('Plane');
me.from_pydata([[-1, -0.75, 0], [1, -0.75, 0], [1, 0.75, 0], [-1, 0.75, 0]], [], [[0, 1, 2, 3]]);
const plane = D.objects.new('Plane', me);
sc.collection.objects.link(plane);
const mat = D.materials.new('Movie');
const nt = mat.node_tree;
nt.nodes.clear();
const coords = nt.nodes.new('ShaderNodeTexCoord');
const tex = nt.nodes.new('ShaderNodeTexImage');
tex.image = D.images.load(MOVIE);
tex.image_user.frame_duration = 12;
tex.image_user.frame_start = 1;
tex.image_user.use_auto_refresh = true;
const emit = nt.nodes.new('ShaderNodeEmission');
const out = nt.nodes.new('ShaderNodeOutputMaterial');
nt.links.new(coords.outputs.get('Generated'), tex.inputs.get('Vector'));
nt.links.new(tex.outputs.get('Color'), emit.inputs.get('Color'));
nt.links.new(emit.outputs[0], out.inputs[0]);
me.materials.append(mat);
const cam = D.objects.get('Cam') || D.objects.new('Cam', D.cameras.new('Cam'));
if (!cam.users_collection.length) sc.collection.objects.link(cam);
cam.data.type = 'ORTHO';
cam.data.ortho_scale = 2;
cam.location = [0, 0, 2];
cam.rotation_euler = [0, 0, 0];
sc.camera = cam;
return true;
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

/// Stock Blender's bpy.app.ffmpeg and version_string, through its Python.
fn stock_app(stock: &Path) -> Value {
    let out = Command::new(stock)
        .args(["-b", "--factory-startup", "--python-expr"])
        .arg(
            "import bpy, json; f = bpy.app.ffmpeg; print('APP' + json.dumps({'supported': f.supported, \
             'avcodec_version': list(f.avcodec_version), 'avformat_version': list(f.avformat_version), \
             'version_string': bpy.app.version_string}))",
        )
        .output()
        .expect("run stock blender");
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("APP"))
        .unwrap_or_else(|| panic!("stock Blender printed no bpy.app: {text}"));
    serde_json::from_str(line).expect("stock bpy.app JSON")
}

/// One Blender per process, so every case shares one test.
#[test]
fn movies_load_and_render_as_stock_blender_does() {
    let Some(stock) = stock_blender() else {
        eprintln!("skipping: stock Blender not found");
        return;
    };
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-movie-files");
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
    let dir = std::env::temp_dir().join(format!("ba_movie_files_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let script = |code: &str| {
        let consts = format!(
            "const PREFIX = {}; const MOVIE = {};\n",
            json!(dir.join("clip-").to_string_lossy()),
            json!(dir.join("clip-0001-0012.mp4").to_string_lossy())
        );
        json!({"code": consts + code})
    };

    let app = ok(
        "script.run",
        json!({"code": "const f = bpy.app.ffmpeg; return {supported: f.supported, \
                avcodec_version: f.avcodec_version, avformat_version: f.avformat_version, \
                version_string: bpy.app.version_string, codec_ffmpeg: bpy.app.build_options.codec_ffmpeg};"}),
    )["result"]
        .clone();
    assert_eq!(app["codec_ffmpeg"], true, "{app}");
    let stock_app = stock_app(&stock);
    for key in [
        "supported",
        "avcodec_version",
        "avformat_version",
        "version_string",
    ] {
        assert_eq!(
            app[key], stock_app[key],
            "bpy.app {key}: ours {app}, stock {stock_app}"
        );
    }

    ok("session.reset", json!({}));
    ok("script.run", script(WRITE_MOVIE));
    let movie = dir.join("clip-0001-0012.mp4");
    assert!(
        movie.is_file(),
        "the movie writer wrote no {}",
        movie.display()
    );

    let loaded = ok(
        "script.run",
        script(
            "const img = D.images.load(MOVIE);\n\
             const clip = D.movieclips.load(MOVIE);\n\
             return {source: img.source, size: [img.size[0], img.size[1]], frames: img.frame_duration,\n\
               has_data: img.has_data, clip_size: [clip.size[0], clip.size[1]], clip_frames: clip.frame_duration};",
        ),
    )["result"]
        .clone();
    assert_eq!(
        loaded,
        json!({"source": "MOVIE", "size": [64, 48], "frames": FRAMES, "has_data": true,
               "clip_size": [64, 48], "clip_frames": FRAMES}),
    );

    ok("script.run", script(TEXTURED));
    let blend = dir.join("textured.blend");
    ok(
        "session.save",
        json!({"path": blend.to_string_lossy(), "copy": true}),
    );
    let mut renders = Vec::new();
    for frame in [3, 9] {
        let ours = dir.join(format!("ours_{frame}.png"));
        ok(
            "render.frame",
            json!({"frame": frame, "path": ours.to_string_lossy()}),
        );
        let prefix = dir.join("stock_");
        let out = Command::new(&stock)
            .args(["-b", "--factory-startup"])
            .arg(&blend)
            .arg("-o")
            .arg(format!("{}#", prefix.display()))
            .args(["-F", "PNG", "-f", &frame.to_string()])
            .output()
            .expect("run stock blender");
        let stock_png = PathBuf::from(format!("{}{frame}.png", prefix.display()));
        assert!(
            stock_png.is_file(),
            "stock Blender wrote no frame: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let (a, b) = (read_rgba(&ours), read_rgba(&stock_png));
        assert_eq!(a.len(), b.len(), "frame {frame}: image sizes differ");
        let diffs = a.chunks(4).zip(b.chunks(4)).filter(|(x, y)| x != y).count();
        assert_eq!(
            diffs, 0,
            "frame {frame}: {diffs} px differ from stock Blender"
        );
        let centre = &a[(24 * 64 + 32) * 4..(24 * 64 + 32) * 4 + 4];
        assert_ne!(
            &centre[..3],
            &[255, 0, 255],
            "frame {frame}: the movie texture is missing (magenta)"
        );
        renders.push(a);
    }
    assert_ne!(
        renders[0], renders[1],
        "frames 3 and 9 of the movie render alike"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
