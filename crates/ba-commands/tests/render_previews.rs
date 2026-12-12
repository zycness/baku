//! The preview every image command hands a model: the written file when a model can take it
//! as it is, else a copy at most ba_imaging::MODEL_IMAGE_MAX_EDGE on the long side, JPEG unless
//! the image has alpha; an OPEN_EXR's preview is its render colour-managed as Blender saves a
//! PNG of it. The written file stays full-resolution. Cycles CPU, so it runs without a GPU.

#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_imaging::MODEL_IMAGE_MAX_EDGE;
use ba_protocol::{BaConfig, ErrorCode};
use ba_spec::SpecRegistry;
use base64::Engine as _;
use blender_sys::{BlenderEngine, shared_engine};
use image::GenericImageView;
use serde_json::{Value, json};
use std::path::Path;

const SCENE: &str = r#"
const sc = C.scene;
bpy.ops.mesh.primitive_cube_add();
const cam = D.objects.new("Cam", D.cameras.new("Cam"));
sc.collection.objects.link(cam);
cam.location = [4, -4, 3];
cam.rotation_euler = [1.1, 0, 0.785];
sc.camera = cam;
const sun = D.objects.new("Sun", D.lights.new("Sun", "SUN"));
sc.collection.objects.link(sun);
sun.data.energy = 3;
sun.rotation_euler = [0.6, 0.2, 0.4];
sc.render.engine = 'CYCLES';
sc.cycles.samples = 1;
"#;

fn preview_path(result: &Value) -> &Path {
    Path::new(result["preview"]["path"].as_str().unwrap())
}

/// The preview's file and the size and format the result reports for it agree.
fn check_preview(result: &Value) -> image::DynamicImage {
    let preview = &result["preview"];
    let bytes = std::fs::read(preview_path(result)).unwrap();
    assert_eq!(preview["bytes"], bytes.len(), "{result}");
    let format = image::guess_format(&bytes).unwrap();
    let mime = match format {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        other => panic!("preview is {other:?}: {result}"),
    };
    assert_eq!(preview["mime"], mime, "{result}");
    let img = image::load_from_memory(&bytes).unwrap();
    assert_eq!(
        (json!(img.width()), json!(img.height())),
        (preview["width"].clone(), preview["height"].clone()),
        "{result}"
    );
    img
}

#[test]
fn render_previews_are_model_sized_and_the_written_files_stay_full_size() {
    shared_engine(previews_are_model_sized);
}

fn previews_are_model_sized(eng: &BlenderEngine) {
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-render-previews");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut call = |cmd: &str, params: Value| {
        handlers.dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
    };
    macro_rules! ok {
        ($cmd:expr, $params:expr $(,)?) => {{
            let params: Value = $params;
            call($cmd, params.clone()).unwrap_or_else(|e| panic!("{} {params} failed: {e:?}", $cmd))
        }};
    }
    let dir = std::env::temp_dir().join(format!("ba_render_previews_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    ok!("session.reset", json!({"width": 64, "height": 36}));
    ok!("script.run", json!({"code": SCENE}));

    // A small PNG or JPEG reaches a model as it is: its preview is the written file's bytes,
    // nothing re-encoded and nothing upscaled.
    for format in ["PNG", "JPEG"] {
        let out = dir.join(format!("small.{}", format.to_lowercase()));
        let result = ok!("render.frame", json!({"file_format": format, "path": out}));
        assert_eq!(
            std::fs::read(preview_path(&result)).unwrap(),
            std::fs::read(&out).unwrap(),
            "{result}"
        );
        let img = check_preview(&result);
        assert_eq!(img.dimensions(), (64, 36), "{result}");
    }

    // Past the edge cap: a model-sized copy, JPEG for an opaque render, PNG with alpha for
    // transparent film, the long side at the cap; the file written is the full render.
    let (wide, high) = (MODEL_IMAGE_MAX_EDGE + 32, 300);
    for (format, film_transparent, mime) in [
        ("PNG", false, "image/jpeg"),
        ("PNG", true, "image/png"),
        ("JPEG", false, "image/jpeg"),
        ("OPEN_EXR", false, "image/jpeg"),
        ("OPEN_EXR", true, "image/png"),
    ] {
        let out = dir.join(format!("wide_{film_transparent}.{}", format.to_lowercase()));
        let result = ok!(
            "render.frame",
            json!({"file_format": format, "film_transparent": film_transparent, "path": out,
                   "width": wide, "height": high}),
        );
        let preview = preview_path(&result);
        assert_ne!(preview, out, "{result}");
        assert_eq!(result["preview"]["mime"], mime, "{result}");
        let img = check_preview(&result);
        assert_eq!(img.width(), MODEL_IMAGE_MAX_EDGE, "{result}");
        let want_h = (high as f64 * MODEL_IMAGE_MAX_EDGE as f64 / wide as f64).round() as u32;
        assert_eq!(img.height(), want_h, "{result}");
        if film_transparent {
            let rgba = img.to_rgba8();
            assert!(
                rgba.pixels().any(|p| p[3] == 0),
                "transparent film kept: {result}"
            );
            assert!(rgba.pixels().any(|p| p[3] == 255), "{result}");
        }
        assert_eq!(
            std::fs::metadata(&out).unwrap().len(),
            result["bytes"].as_u64().unwrap()
        );
        assert_eq!(
            (result["width"].clone(), result["height"].clone()),
            (json!(wide), json!(high))
        );
        if format != "OPEN_EXR" {
            assert_eq!(ba_imaging::image_dimensions(&out).unwrap(), (wide, high));
        }
        assert!(result["stats"]["width"].is_u64(), "measured: {result}");
        assert_eq!(result["warnings"], json!([]), "{result}");
    }

    // A contact sheet wider than the cap gets a model-sized JPEG; the sheet stays as composed.
    let sheet = dir.join("sheet.png");
    let result = ok!(
        "render.contact_sheet",
        json!({"images": [{"path": dir.join("wide_false.png"), "frame": 1}], "tile_width": 2048, "tile_height": 384,
               "path": sheet}),
    );
    assert_ne!(preview_path(&result), sheet, "{result}");
    assert_eq!(result["preview"]["mime"], "image/jpeg", "{result}");
    assert_eq!(
        check_preview(&result).width(),
        MODEL_IMAGE_MAX_EDGE,
        "{result}"
    );
    let sheet_size = ba_imaging::image_dimensions(&sheet).unwrap();
    assert!(sheet_size.0 >= 2048, "{sheet_size:?}");
    assert_eq!(json!(sheet_size.0), result["width"]);

    // A tall image is capped on its long side too.
    let result = ok!(
        "render.frame",
        json!({"path": dir.join("tall.png"), "width": 200, "height": MODEL_IMAGE_MAX_EDGE + 100}),
    );
    assert_eq!(
        check_preview(&result).height(),
        MODEL_IMAGE_MAX_EDGE,
        "{result}"
    );

    // script.run lists the previews of the images its calls rendered.
    let run = ok!(
        "script.run",
        json!({"code": format!(
            "const r = await ba.render.frame({{path: {:?}, width: {wide}, height: {high}}}); return r.preview.path;",
            dir.join("run.png")
        )}),
    );
    assert_eq!(run["previews"], json!([run["result"]]), "{run}");

    // Over MCP a script.run that edits, saves and renders twice shows the model both renders, in
    // call order, model-sized; one that renders nothing attaches nothing.
    let script_spec = specs.get("script.run").unwrap();
    let mcp_images = |result: &Value| -> Vec<(String, (u32, u32))> {
        let content = ba_mcp::result::tool_result(script_spec, result)["content"].clone();
        content.as_array().unwrap()[1..]
            .iter()
            .map(|block| {
                assert_eq!(block["type"], "image", "{block}");
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(block["data"].as_str().unwrap())
                    .unwrap();
                let size = image::load_from_memory(&bytes).unwrap().dimensions();
                (block["mimeType"].as_str().unwrap().to_string(), size)
            })
            .collect()
    };
    let round = ok!(
        "script.run",
        json!({"code": format!(
            "D.objects.get('Cube').location.z = 0.5;\n\
             await ba.session.save({{path: {blend:?}}});\n\
             await ba.render.frame({{path: {a:?}, width: {wide}, height: {high}}});\n\
             await ba.render.frame({{path: {b:?}}});\n\
             return 'ok';",
            blend = dir.join("round.blend"),
            a = dir.join("round_a.png"),
            b = dir.join("round_b.png"),
        )}),
    );
    assert_eq!(
        mcp_images(&round),
        vec![
            (
                "image/jpeg".to_string(),
                (MODEL_IMAGE_MAX_EDGE, 300 * MODEL_IMAGE_MAX_EDGE / wide)
            ),
            ("image/png".to_string(), (64, 36)),
        ],
        "{round}"
    );
    let edit_only = ok!(
        "script.run",
        json!({"code": "D.objects.get('Cube').location.z = 0; return 'ok';"}),
    );
    assert_eq!(mcp_images(&edit_only), vec![], "{edit_only}");
    // inline_thumbnail is gone: the preview is the one picture.
    let err = call(
        "render.frame",
        json!({"path": dir.join("t.png"), "inline_thumbnail": true}),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
    let err = call(
        "config.set",
        json!({"inline_thumbnail_max_dim": 512, "persist": false}),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");

    // A PNG within the edge cap that OpenCode would re-encode (over 384 KiB of base64, over
    // 256x256 px, opaque) is not handed over as it is: its preview is a JPEG of the same size,
    // which OpenCode passes on unchanged.
    ok!("session.reset", json!({"width": 64, "height": 36}));
    ok!(
        "script.run",
        json!({"code": "bpy.ops.mesh.primitive_plane_add({size: 20});\n\
                        const sc = C.scene;\n\
                        const cam = D.objects.new('Cam', D.cameras.new('Cam'));\n\
                        sc.collection.objects.link(cam);\n\
                        cam.location = [0, 0, 5];\n\
                        sc.camera = cam;\n\
                        const mat = D.materials.new('Noise');\n\
                        mat.use_nodes = true;\n\
                        const nt = mat.node_tree;\n\
                        const tex = nt.nodes.new('ShaderNodeTexNoise');\n\
                        tex.inputs.get('Scale').default_value = 200;\n\
                        nt.links.new(tex.outputs.get('Color'), nt.nodes.get('Principled BSDF').inputs.get('Base Color'));\n\
                        D.objects.get('Plane').data.materials.append(mat);\n\
                        const sun = D.objects.new('Sun', D.lights.new('Sun', 'SUN'));\n\
                        sc.collection.objects.link(sun);\n\
                        sc.render.engine = 'CYCLES';\n\
                        sc.cycles.samples = 1;"}),
    );
    let out = dir.join("detailed.png");
    let result = ok!(
        "render.frame",
        json!({"path": out, "width": 1024, "height": 1024}),
    );
    assert!(
        result["bytes"].as_u64().unwrap().div_ceil(3) * 4 > 384 * 1024,
        "the PNG is one OpenCode re-encodes: {result}"
    );
    assert_ne!(preview_path(&result), out, "{result}");
    assert_eq!(result["preview"]["mime"], "image/jpeg", "{result}");
    assert_eq!(
        check_preview(&result).dimensions(),
        (1024, 1024),
        "{result}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An OPEN_EXR's preview is the frame as render.frame writes it as a PNG: the scene's view
/// transform, look, exposure, gamma and display applied, with no second render.
#[test]
fn exr_previews_are_colour_managed_as_blender_saves_a_png() {
    shared_engine(exr_previews_are_colour_managed);
}

fn exr_previews_are_colour_managed(eng: &BlenderEngine) {
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-exr-previews");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_exr_previews_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    ok("session.reset", json!({"width": 96, "height": 54}));
    ok("script.run", json!({"code": SCENE}));
    ok(
        "script.run",
        json!({"code": "const v = C.scene.view_settings;\n\
                        v.view_transform = 'Filmic';\n\
                        v.look = 'Medium High Contrast';\n\
                        v.exposure = 0.7;\n\
                        v.gamma = 1.3;"}),
    );
    for film_transparent in [false, true] {
        let png = dir.join(format!("frame_{film_transparent}.png"));
        let png_result = ok(
            "render.frame",
            json!({"file_format": "PNG", "film_transparent": film_transparent, "path": png}),
        );
        let exr = dir.join(format!("frame_{film_transparent}.exr"));
        let exr_result = ok(
            "render.frame",
            json!({"file_format": "OPEN_EXR", "film_transparent": film_transparent, "path": exr}),
        );
        assert!(
            std::fs::read(&exr)
                .unwrap()
                .starts_with(&[0x76, 0x2f, 0x31, 0x01])
        );
        // What the PNG holds, made into a model image the same way, is the EXR's preview.
        let written = image::open(&png).unwrap();
        let want = ba_imaging::model_image_rgba8(
            written.width(),
            written.height(),
            written.to_rgba8().as_raw(),
            film_transparent,
        )
        .unwrap();
        let got = std::fs::read(preview_path(&exr_result)).unwrap();
        assert_eq!(exr_result["preview"]["mime"], want.mime, "{exr_result}");
        let (got_px, want_px) = (
            image::load_from_memory(&got).unwrap().to_rgba8(),
            image::load_from_memory(&want.bytes).unwrap().to_rgba8(),
        );
        let diff = ba_imaging::diff_rgba8(&got_px, &want_px, got_px.width(), film_transparent);
        assert!(
            ba_imaging::PixelTolerance::EXACT.allows(&diff),
            "EXR preview differs from the PNG render (transparent film {film_transparent}): {diff:?}"
        );
        assert_eq!(exr_result["stats"], png_result["stats"], "{exr_result}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
