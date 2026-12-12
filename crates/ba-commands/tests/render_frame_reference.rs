//! render.frame's `reference`: the render compared with a target image. The preview becomes
//! the render | reference | difference composite and the result carries the numbers; through
//! script.run the composite is what MCP attaches. Cycles CPU, so it runs without a GPU.

#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, ErrorCode};
use ba_spec::SpecRegistry;
use base64::Engine as _;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

const SCENE: &str = r#"
const sc = C.scene;
bpy.ops.mesh.primitive_plane_add({size: 20});
const mat = D.materials.new('Noise');
mat.use_nodes = true;
const nt = mat.node_tree;
const tex = nt.nodes.new('ShaderNodeTexNoise');
tex.inputs.get('Scale').default_value = 6;
nt.links.new(tex.outputs.get('Color'), nt.nodes.get('Principled BSDF').inputs.get('Base Color'));
D.objects.get('Plane').data.materials.append(mat);
bpy.ops.mesh.primitive_cube_add({location: [0, 0, 1]});
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.location = [0, -6, 6];
cam.rotation_euler = [0.785, 0, 0];
sc.camera = cam;
const sun = D.objects.new('Sun', D.lights.new('Sun', 'SUN'));
sc.collection.objects.link(sun);
sun.data.energy = 3;
sun.rotation_euler = [0.6, 0.2, 0.4];
sc.render.engine = 'CYCLES';
sc.cycles.samples = 4;
sc.cycles.seed = 1;
"#;

#[test]
fn render_frame_compares_the_render_with_a_reference() {
    shared_engine(compares_with_a_reference);
}

fn compares_with_a_reference(eng: &BlenderEngine) {
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-render-frame-reference");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let schema = specs.get("render.frame").unwrap().result_schema.clone();
    let mut call = |cmd: &str, params: Value| {
        handlers.dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
    };
    macro_rules! ok {
        ($cmd:expr, $params:expr $(,)?) => {{
            let params: Value = $params;
            call($cmd, params.clone()).unwrap_or_else(|e| panic!("{} {params} failed: {e:?}", $cmd))
        }};
    }
    let dir =
        std::env::temp_dir().join(format!("ba_render_frame_reference_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    ok!("session.reset", json!({"width": 192, "height": 108}));
    ok!("script.run", json!({"code": SCENE}));

    let target = dir.join("target.png");
    ok!("render.frame", json!({"path": target}));

    // The same view: no shift, no edge distance, the same means.
    let same = ok!(
        "render.frame",
        json!({"path": dir.join("same.png"), "reference": target}),
    );
    let errors = ba_spec::validate_params(&same, &schema);
    assert!(errors.is_empty(), "{errors:?}\n{same}");
    let r = &same["reference"];
    assert_eq!(r["global"]["shift_px"], json!([0.0, 0.0]), "{r}");
    assert_eq!(r["global"]["scale"], json!(1.0), "{r}");
    assert_eq!(r["global"]["rotation_deg"], json!(0.0), "{r}");
    assert_eq!(r["global"]["edge_distance_px"], json!(0.0), "{r}");
    assert_eq!(
        r["global"]["luma_mean"]["render"],
        r["global"]["luma_mean"]["reference"]
    );
    let regions = &r["regions"];
    assert_eq!(regions["shift_px"], json!(vec![[0.0, 0.0]; 16]), "{r}");
    assert_eq!(regions["luma_diff"], json!(vec![0.0; 16]), "{r}");
    assert_eq!(
        regions["edge_distance_px"].as_array().unwrap().len(),
        16,
        "{r}"
    );
    assert_eq!(
        (r["aspect_differs"].clone(), r["crop"].clone()),
        (json!(false), json!([0, 0, 192, 108]))
    );

    // The camera moved right: the render shows the scene further left than the target does,
    // so the target shows the render's content to the right (dx > 0).
    ok!(
        "script.run",
        json!({"code": "D.objects.get('Cam').location.x = 0.25;"}),
    );
    let moved = ok!(
        "render.frame",
        json!({"path": dir.join("moved.png"), "reference": target}),
    );
    let shift = &moved["reference"]["global"]["shift_px"];
    assert!(shift[0].as_f64().unwrap() > 1.0, "{moved}");
    assert!(
        shift[0].as_f64().unwrap() > shift[1].as_f64().unwrap().abs(),
        "{moved}"
    );
    assert!(
        moved["reference"]["global"]["edge_distance_px"]
            .as_f64()
            .unwrap()
            > 0.0,
        "{moved}"
    );

    // The preview is the composite: three panels of the render's size side by side, JPEG,
    // within the model image cap; the written render stays as it was.
    let preview = &moved["preview"];
    assert_eq!(preview["mime"], "image/jpeg", "{moved}");
    assert_ne!(preview["path"], moved["path"], "{moved}");
    let composite = image::open(preview["path"].as_str().unwrap()).unwrap();
    assert!(
        composite.width() >= 3 * 192 && composite.height() >= 108,
        "{moved}"
    );
    assert_eq!(
        ba_imaging::image_dimensions(&dir.join("moved.png")).unwrap(),
        (192, 108)
    );

    // Same inputs, same numbers and bytes.
    let again = ok!(
        "render.frame",
        json!({"path": dir.join("moved.png"), "reference": target}),
    );
    assert_eq!(again["reference"], moved["reference"]);
    assert_eq!(
        std::fs::read(again["preview"]["path"].as_str().unwrap()).unwrap(),
        std::fs::read(preview["path"].as_str().unwrap()).unwrap()
    );

    // A reference of another aspect is cropped to the render's, centred, and says so.
    let wide = dir.join("wide.png");
    image::RgbImage::from_fn(400, 100, |x, _| image::Rgb([(x % 256) as u8, 90, 30]))
        .save(&wide)
        .unwrap();
    let cropped = ok!(
        "render.frame",
        json!({"path": dir.join("c.png"), "reference": wide}),
    );
    let r = &cropped["reference"];
    assert_eq!(r["aspect_differs"], json!(true), "{r}");
    assert_eq!(
        (r["width"].clone(), r["height"].clone()),
        (json!(400), json!(100))
    );
    assert_eq!(r["crop"], json!([111, 0, 178, 100]), "{r}");

    // A missing reference fails before rendering.
    let err = call(
        "render.frame",
        json!({"path": dir.join("none.png"), "reference": dir.join("missing.png")}),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
    assert!(!dir.join("none.png").exists());

    // Through script.run: one call renders and compares, and MCP attaches the composite.
    let run = ok!(
        "script.run",
        json!({"code": format!(
            "const r = await ba.render.frame({{path: {:?}, reference: {:?}}});\n\
             return r.reference.global.shift_px;",
            dir.join("round.png"),
            target
        )}),
    );
    assert_eq!(run["result"], shift.clone(), "{run}");
    let content =
        ba_mcp::result::tool_result(specs.get("script.run").unwrap(), &run)["content"].clone();
    let images: Vec<&Value> = content
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "image")
        .collect();
    assert_eq!(images.len(), 1, "{content}");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(images[0]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        image::load_from_memory(&bytes).unwrap().to_rgb8(),
        composite.to_rgb8(),
        "the attached image is the composite"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
