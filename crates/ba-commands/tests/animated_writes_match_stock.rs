//! A plain write to a property an F-curve animates behaves as in stock Blender 5.3: the value
//! holds (read back, after a depsgraph update, in the next run) until a frame change or a render
//! evaluates the F-curve again, and the run succeeds with a warning naming each property still
//! overwritten at its end. Checked against stock `blender -b --python` step by step on a keyed
//! pose bone, an object's location and a material node input, and for render.frame and
//! render.sequence on Cycles CPU. The animation edits a script makes through RNA functions tag
//! what stock's functions tag. GPU-free; needs stock Blender (BA_STOCK_BLENDER, default
//! ~/opt/blender/blender).

#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::shared_engine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The scene, the same in both: keys at frames 1 and 10 on a pose bone's rotation_quaternion, an
/// object's location, a Principled Roughness input and an Emission Strength seen by the camera.
const SETUP_JS: &str = r#"
const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
const arm = D.armatures.new("Arm"); const rig = D.objects.new("Rig", arm);
sc.collection.objects.link(rig);
C.view_layer.objects.active = rig;
bpy.ops.object.mode_set({mode: "EDIT"});
const b = arm.edit_bones.new("B"); b.head = [0, 0, 0]; b.tail = [0, 0, 1];
bpy.ops.object.mode_set({mode: "OBJECT"});
const pb = rig.pose.bones["B"]; pb.rotation_mode = "QUATERNION";
sc.frame_set(1);
pb.rotation_quaternion = [1, 0, 0, 0]; pb.keyframe_insert("rotation_quaternion", {frame: 1});
pb.rotation_quaternion = [0, 0, 0, 1]; pb.keyframe_insert("rotation_quaternion", {frame: 10});
const probe = D.objects.new("Probe", null); sc.collection.objects.link(probe);
probe.location = [0, 0, 0]; probe.keyframe_insert("location", {frame: 1});
probe.location = [10, 0, 0]; probe.keyframe_insert("location", {frame: 10});
const mat = D.materials.new("M"); mat.use_nodes = true;
const rough = mat.node_tree.nodes["Principled BSDF"].inputs["Roughness"];
rough.default_value = 0; rough.keyframe_insert("default_value", {frame: 1});
rough.default_value = 1; rough.keyframe_insert("default_value", {frame: 10});
const tri = D.meshes.new("Tri");
tri.from_pydata([[20, 0, 0], [21, 0, 0], [21, 1, 0]], [], [[0, 1, 2]]); tri.materials.append(mat);
sc.collection.objects.link(D.objects.new("Tri", tri));
const glow = D.materials.new("E"); glow.use_nodes = true;
const nt = glow.node_tree; nt.nodes.clear();
const em = nt.nodes.new("ShaderNodeEmission"); const out = nt.nodes.new("ShaderNodeOutputMaterial");
nt.links.new(em.outputs[0], out.inputs[0]);
const strength = em.inputs["Strength"];
strength.default_value = 0; strength.keyframe_insert("default_value", {frame: 1});
strength.default_value = 0; strength.keyframe_insert("default_value", {frame: 10});
const plane = D.meshes.new("Plane");
plane.from_pydata([[-5, -5, -50], [5, -5, -50], [5, 5, -50], [-5, 5, -50]], [], [[0, 1, 2, 3]]);
plane.materials.append(glow);
sc.collection.objects.link(D.objects.new("Plane", plane));
const cam = D.objects.new("Cam", D.cameras.new("Cam")); sc.collection.objects.link(cam);
cam.location = [0, 0, -45]; sc.camera = cam;
sc.render.engine = "CYCLES"; sc.cycles.device = "CPU"; sc.cycles.samples = 1;
sc.render.resolution_x = 8; sc.render.resolution_y = 8; sc.render.resolution_percentage = 100;
sc.view_settings.view_transform = "Standard";
sc.render.image_settings.file_format = "PNG";
sc.frame_set(1);
"#;

/// The values the steps compare, read the same way in both.
const STATE_JS: &str = r#"
const st = () => {
  const r = (v) => Array.from(v);
  return {
    q: r(D.objects["Rig"].pose.bones["B"].rotation_quaternion),
    loc: r(D.objects["Probe"].location),
    rough: D.materials["M"].node_tree.nodes["Principled BSDF"].inputs["Roughness"].default_value,
    strength: D.materials["E"].node_tree.nodes["Emission"].inputs["Strength"].default_value,
  };
};
const write = () => {
  D.objects["Rig"].pose.bones["B"].rotation_quaternion = [0.7071, 0.7071, 0, 0];
  D.objects["Probe"].location = [3, 4, 5];
  D.materials["M"].node_tree.nodes["Principled BSDF"].inputs["Roughness"].default_value = 0.42;
  D.materials["E"].node_tree.nodes["Emission"].inputs["Strength"].default_value = 1;
};
"#;

const STOCK_PY: &str = r#"
import bpy, json, sys
D = bpy.data; C = bpy.context; sc = C.scene
out_dir = sys.argv[sys.argv.index("--") + 1]
for o in list(D.objects): D.objects.remove(o, do_unlink=True)
arm = D.armatures.new("Arm"); rig = D.objects.new("Rig", arm); sc.collection.objects.link(rig)
C.view_layer.objects.active = rig
bpy.ops.object.mode_set(mode="EDIT")
b = arm.edit_bones.new("B"); b.head = (0, 0, 0); b.tail = (0, 0, 1)
bpy.ops.object.mode_set(mode="OBJECT")
pb = rig.pose.bones["B"]; pb.rotation_mode = "QUATERNION"
sc.frame_set(1)
pb.rotation_quaternion = (1, 0, 0, 0); pb.keyframe_insert("rotation_quaternion", frame=1)
pb.rotation_quaternion = (0, 0, 0, 1); pb.keyframe_insert("rotation_quaternion", frame=10)
probe = D.objects.new("Probe", None); sc.collection.objects.link(probe)
probe.location = (0, 0, 0); probe.keyframe_insert("location", frame=1)
probe.location = (10, 0, 0); probe.keyframe_insert("location", frame=10)
mat = D.materials.new("M"); mat.use_nodes = True
rough = mat.node_tree.nodes["Principled BSDF"].inputs["Roughness"]
rough.default_value = 0; rough.keyframe_insert("default_value", frame=1)
rough.default_value = 1; rough.keyframe_insert("default_value", frame=10)
tri = D.meshes.new("Tri")
tri.from_pydata([(20, 0, 0), (21, 0, 0), (21, 1, 0)], [], [(0, 1, 2)]); tri.materials.append(mat)
sc.collection.objects.link(D.objects.new("Tri", tri))
glow = D.materials.new("E"); glow.use_nodes = True
nt = glow.node_tree; nt.nodes.clear()
em = nt.nodes.new("ShaderNodeEmission"); out = nt.nodes.new("ShaderNodeOutputMaterial")
nt.links.new(em.outputs[0], out.inputs[0])
strength = em.inputs["Strength"]
strength.default_value = 0; strength.keyframe_insert("default_value", frame=1)
strength.default_value = 0; strength.keyframe_insert("default_value", frame=10)
plane = D.meshes.new("Plane")
plane.from_pydata([(-5, -5, -50), (5, -5, -50), (5, 5, -50), (-5, 5, -50)], [], [(0, 1, 2, 3)])
plane.materials.append(glow)
sc.collection.objects.link(D.objects.new("Plane", plane))
cam = D.objects.new("Cam", D.cameras.new("Cam")); sc.collection.objects.link(cam)
cam.location = (0, 0, -45); sc.camera = cam
sc.render.engine = "CYCLES"; sc.cycles.device = "CPU"; sc.cycles.samples = 1
sc.render.resolution_x = 8; sc.render.resolution_y = 8; sc.render.resolution_percentage = 100
sc.view_settings.view_transform = "Standard"
sc.render.image_settings.file_format = "PNG"
sc.frame_set(1)

def st():
    return {
        "q": list(rig.pose.bones["B"].rotation_quaternion),
        "loc": list(probe.location),
        "rough": rough.default_value,
        "strength": strength.default_value,
    }

def write():
    rig.pose.bones["B"].rotation_quaternion = (0.7071, 0.7071, 0, 0)
    probe.location = (3, 4, 5)
    rough.default_value = 0.42
    strength.default_value = 1

steps = {}
write()
steps["read_back"] = st()
dg = C.evaluated_depsgraph_get(); dg.update()
steps["depsgraph_update"] = st()
steps["evaluated"] = {
    "q": list(rig.evaluated_get(dg).pose.bones["B"].rotation_quaternion),
    "loc": list(probe.evaluated_get(dg).matrix_world.translation),
}
C.view_layer.update()
steps["view_layer_update"] = st()
steps["next_run"] = st()
sc.frame_set(5)
steps["frame_set_5"] = st()
sc.frame_set(1)
write()
sc.render.filepath = out_dir + "/stock_frame.png"
bpy.ops.render.render(write_still=True)
steps["after_render_frame"] = st()
write()
sc.render.filepath = out_dir + "/stock_seq_"
sc.frame_start = 1; sc.frame_end = 1
bpy.ops.render.render(animation=True)
steps["after_render_sequence"] = st()
print("STOCK_STEPS " + json.dumps(steps))
"#;

/// Stock Blender: BA_STOCK_BLENDER, default ~/opt/blender/blender.
fn stock_blender() -> PathBuf {
    support::stock_blender().unwrap_or_else(|| {
        panic!(
            "stock Blender not found (set BA_STOCK_BLENDER or install it at ~/opt/blender/blender)"
        )
    })
}

/// What `py` prints as its STOCK_STEPS line when stock Blender runs it with `dir` as argument.
fn stock_steps(stock: &Path, dir: &Path, py: &str) -> Value {
    let script = dir.join("stock_steps.py");
    std::fs::write(&script, py).unwrap();
    let out = Command::new(stock)
        .args([
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "--python",
        ])
        .arg(&script)
        .arg("--")
        .arg(dir)
        .output()
        .expect("run stock Blender");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stock Blender failed: {text}");
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("STOCK_STEPS "))
        .unwrap_or_else(|| panic!("no steps from stock Blender: {text}"));
    serde_json::from_str(line).unwrap()
}

/// Every number in `ba` equals stock's at the same place (float32 storage on both sides).
fn assert_same(step: &str, ba: &Value, stock: &Value) {
    match (ba, stock) {
        (Value::Object(a), Value::Object(b)) => {
            assert_eq!(
                a.keys().collect::<Vec<_>>(),
                b.keys().collect::<Vec<_>>(),
                "{step}"
            );
            for (k, v) in a {
                assert_same(&format!("{step}.{k}"), v, &b[k]);
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(a.len(), b.len(), "{step}: {ba} vs stock {stock}");
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                assert_same(&format!("{step}[{i}]"), x, y);
            }
        }
        _ => {
            let (a, b) = (ba.as_f64().unwrap(), stock.as_f64().unwrap());
            assert!((a - b).abs() < 1e-5, "{step}: ba {a} vs stock {b}");
        }
    }
}

fn first_pixel(path: &Path) -> [u8; 4] {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()))
        .to_rgba8();
    img.get_pixel(4, 4).0
}

#[test]
fn animated_writes_hold_until_a_frame_change_like_stock() {
    let stock = stock_blender();
    let dir = std::env::temp_dir().join(format!("ba_animated_writes_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let want = stock_steps(&stock, &dir, STOCK_PY);

    shared_engine(move |eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-animated-writes");
        let mut cfg = BaConfig {
            gpu: ba_protocol::GpuMode::Off,
            cycles_device: "CPU".into(),
            ..BaConfig::default()
        };
        let mut ok = |cmd: &str, params: Value| -> Value {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
        };
        let script =
            |code: &str| json!({"code": format!("{STATE_JS}\n{code}"), "params": {"dir": dir}});
        let warnings = |value: &Value| -> Vec<String> {
            value["warnings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        };
        ok("session.reset", json!({}));
        ok("script.run", json!({"code": SETUP_JS}));

        let mut got = serde_json::Map::new();
        // The write succeeds and holds through a depsgraph update; the run's warnings name each
        // property it left overwritten, with its owner and data path.
        let first = ok(
            "script.run",
            script(
                r#"
        const steps = {};
        write();
        steps.read_back = st();
        const dg = C.evaluated_depsgraph_get(); dg.update();
        steps.depsgraph_update = st();
        steps.evaluated = {
          q: Array.from(D.objects["Rig"].evaluated_get(dg).pose.bones["B"].rotation_quaternion),
          loc: Array.from(D.objects["Probe"].evaluated_get(dg).matrix_world.translation),
        };
        C.view_layer.update();
        steps.view_layer_update = st();
        return steps;
        "#,
            ),
        );
        for (k, v) in first["result"].as_object().unwrap() {
            got.insert(k.clone(), v.clone());
        }
        let named = warnings(&first);
        for prop in [
            "Object 'Rig' pose.bones[\"B\"].rotation_quaternion[0, 1, 2, 3]",
            "Object 'Probe' location[0, 1, 2]",
            "Material 'M' node_tree.nodes[\"Principled BSDF\"].inputs[2].default_value",
            "Material 'E' node_tree.nodes[\"Emission\"].inputs[1].default_value",
        ] {
            assert_eq!(
                named.iter().filter(|w| w.starts_with(prop)).count(),
                1,
                "no warning names {prop}: {named:?}"
            );
        }
        assert_eq!(named.len(), 4, "{named:?}");

        // session.save writes the file as stock does.
        let blend = dir.join("written.blend");
        ok("session.save", json!({"path": blend}));
        assert!(blend.is_file(), "session.save wrote nothing");

        // The next run still sees the written values; a frame change evaluates the F-curves again,
        // and nothing is left overwritten to warn about.
        let second = ok(
            "script.run",
            script(
                r#"
        const steps = {next_run: st()};
        C.scene.frame_set(5);
        steps.frame_set_5 = st();
        return steps;
        "#,
            ),
        );
        for (k, v) in second["result"].as_object().unwrap() {
            got.insert(k.clone(), v.clone());
        }
        assert_eq!(warnings(&second), Vec::<String>::new());

        // A render without a frame change renders the keyed value and puts the keyed values back.
        let frame = ok(
            "script.run",
            script(
                r#"
        C.scene.frame_set(1);
        write();
        await ba.render.frame({path: params.dir + "/ba_frame.png", preset: "scene"});
        return st();
        "#,
            ),
        );
        got.insert("after_render_frame".into(), frame["result"].clone());
        assert_eq!(warnings(&frame), Vec::<String>::new());
        let sequence = ok(
            "script.run",
            script(
                r#"
        write();
        await ba.render.sequence({out_dir: params.dir + "/seq", frame_start: 1, frame_end: 1});
        return st();
        "#,
            ),
        );
        got.insert("after_render_sequence".into(), sequence["result"].clone());
        assert_eq!(warnings(&sequence), Vec::<String>::new());

        assert_same("steps", &Value::Object(got), &want);
        let stock_frame = first_pixel(&dir.join("stock_frame.png"));
        assert_eq!(first_pixel(&dir.join("ba_frame.png")), stock_frame);
        assert_eq!(
            first_pixel(&dir.join("seq/frame_0001.png")),
            first_pixel(&dir.join("stock_seq_0001.png"))
        );
        assert_eq!(
            &stock_frame[..3],
            &[0, 0, 0],
            "the keyed Strength 0 renders black"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// The animation edits a script makes through RNA functions, each followed by an update and a
/// frame change, in the same order in both: ba tags exactly what stock's functions tag (a lookup
/// such as channelbag() nothing, modifiers.new nothing, keyframe_points.insert the animation).
const EDITS_JS: &str = r#"
const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
const ob = D.objects.new("Probe", null); sc.collection.objects.link(ob);
sc.frame_set(1);
ob.location = [0, 0, 0]; ob.keyframe_insert("location", {index: 0, frame: 1});
ob.location = [10, 0, 0]; ob.keyframe_insert("location", {index: 0, frame: 10});
sc.frame_set(1);
const ad = ob.animation_data, act = ad.action;
const fc = act.layers[0].strips[0].channelbag(ad.action_slot).fcurves[0];
const loc = () => Array.from(ob.location);
const steps = {};
fc.keyframe_points.insert(1, 5);
steps.insert = loc(); C.view_layer.update(); steps.insert_update = loc();
sc.frame_set(1); steps.insert_frame = loc();
const m = fc.modifiers.new("GENERATOR");
C.view_layer.update(); steps.mod_update = loc(); sc.frame_set(3); steps.mod_frame = loc();
fc.modifiers.remove(m);
C.view_layer.update(); steps.modrm_update = loc(); sc.frame_set(3); steps.modrm_frame = loc();
ob.location.x = 7;
act.layers[0].strips[0].channelbag(ad.action_slot);
C.view_layer.update(); steps.lookup_update = loc();
const fc2 = act.fcurve_ensure_for_datablock(ob, "location", {index: 1});
C.view_layer.update(); steps.ensure_update = loc();
fc2.keyframe_points.add(2); fc2.keyframe_points.foreach_set("co", new Float32Array([1, 2, 10, 4]));
fc2.update();
C.view_layer.update(); steps.add_update = loc(); sc.frame_set(4); steps.add_frame = loc();
fc.keyframe_points.remove(fc.keyframe_points[0]);
C.view_layer.update(); steps.remove_update = loc(); sc.frame_set(4); steps.remove_frame = loc();
return steps;
"#;

const EDITS_PY: &str = r#"
import bpy, json
D = bpy.data; C = bpy.context; sc = C.scene
for o in list(D.objects): D.objects.remove(o, do_unlink=True)
ob = D.objects.new("Probe", None); sc.collection.objects.link(ob)
sc.frame_set(1)
ob.location = (0, 0, 0); ob.keyframe_insert("location", index=0, frame=1)
ob.location = (10, 0, 0); ob.keyframe_insert("location", index=0, frame=10)
sc.frame_set(1)
ad = ob.animation_data; act = ad.action
fc = act.layers[0].strips[0].channelbag(ad.action_slot).fcurves[0]
loc = lambda: list(ob.location)
steps = {}
fc.keyframe_points.insert(1, 5)
steps["insert"] = loc(); C.view_layer.update(); steps["insert_update"] = loc()
sc.frame_set(1); steps["insert_frame"] = loc()
m = fc.modifiers.new("GENERATOR")
C.view_layer.update(); steps["mod_update"] = loc(); sc.frame_set(3); steps["mod_frame"] = loc()
fc.modifiers.remove(m)
C.view_layer.update(); steps["modrm_update"] = loc(); sc.frame_set(3); steps["modrm_frame"] = loc()
ob.location.x = 7
act.layers[0].strips[0].channelbag(ad.action_slot)
C.view_layer.update(); steps["lookup_update"] = loc()
fc2 = act.fcurve_ensure_for_datablock(ob, "location", index=1)
C.view_layer.update(); steps["ensure_update"] = loc()
fc2.keyframe_points.add(2); fc2.keyframe_points.foreach_set("co", [1, 2, 10, 4])
fc2.update()
C.view_layer.update(); steps["add_update"] = loc(); sc.frame_set(4); steps["add_frame"] = loc()
fc.keyframe_points.remove(fc.keyframe_points[0])
C.view_layer.update(); steps["remove_update"] = loc(); sc.frame_set(4); steps["remove_frame"] = loc()
print("STOCK_STEPS " + json.dumps(steps))
"#;

#[test]
fn animation_edits_tag_like_stock() {
    let stock = stock_blender();
    let dir = std::env::temp_dir().join(format!("ba_animation_edits_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let want = stock_steps(&stock, &dir, EDITS_PY);

    shared_engine(move |eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-animation-edits");
        let mut cfg = BaConfig {
            gpu: ba_protocol::GpuMode::Off,
            cycles_device: "CPU".into(),
            ..BaConfig::default()
        };
        let mut ok = |cmd: &str, params: Value| -> Value {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
        };
        ok("session.reset", json!({}));
        let got = ok("script.run", json!({"code": EDITS_JS}))["result"].take();
        assert_same("edits", &got, &want);
        let _ = std::fs::remove_dir_all(&dir);
    });
}
