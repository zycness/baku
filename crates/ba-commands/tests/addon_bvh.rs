//! Native `io_anim_bvh` port: differential tests against stock Blender 5.3.0.
//!
//! Stock's importer/exporter only exist as Python, so every reference value comes from a stock
//! Blender process (`BA_STOCK_BLENDER`, default ~/opt/blender/blender) running the add-on's own
//! operators. The dumps both sides produce are `tools/bvh/dump.js` and its Python twin below.
//! Numbers are compared with the tolerance of two float32 pipelines (1e-4 absolute plus a
//! relative part), strings and structure exactly.
#![cfg(feature = "script")]

use ba_commands::{CommandContext, HandlerRegistry, SessionState, handlers::script};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

fn stock_blender() -> PathBuf {
    let stock = std::env::var_os("BA_STOCK_BLENDER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("opt/blender/blender")
        });
    assert!(
        stock.is_file(),
        "stock Blender not found at {} (set BA_STOCK_BLENDER)",
        stock.display()
    );
    stock
}

fn make_ctx<'a>(
    engine: &'a BlenderEngine,
    state: &'a mut SessionState,
    cfg: &'a mut BaConfig,
    specs: &'a SpecRegistry,
    names: &'a [String],
) -> CommandContext<'a> {
    CommandContext {
        engine,
        state,
        config: cfg,
        registry: specs,
        registered_commands: names,
    }
}

fn run_script(ctx: &mut CommandContext<'_>, code: &str, params: Value) -> Result<Value, String> {
    let result = script::handle_run(ctx, &json!({"code": code, "params": params}))
        .map_err(|e| format!("{}: {:?}", e.message, e))?;
    // A large result is written to result_file instead of inlined.
    if result["result"].is_null()
        && let Some(file) = result["result_file"].as_str()
    {
        let text = std::fs::read_to_string(file)
            .map_err(|e| format!("cannot read script result {file}: {e}"))?;
        return serde_json::from_str(&text)
            .map_err(|e| format!("invalid script result {file}: {e}"));
    }
    Ok(result.get("result").cloned().unwrap_or(result))
}

// --- fixtures ------------------------------------------------------------------------------

/// Deterministic motion for `channels` channels: the first frame is the rest pose, later frames
/// sweep rotations past 180 degrees so euler continuity matters, and translations drift.
fn motion(channels: usize, frames: usize) -> String {
    let mut out = String::new();
    for frame in 0..frames {
        let mut values = Vec::with_capacity(channels);
        for channel in 0..channels {
            let value = if frame == 0 {
                0.0
            } else if channel % 6 < 3 {
                frame as f64 * 0.5 + channel as f64 * 0.25
            } else {
                ((frame * 137 + channel * 53) % 720) as f64 - 360.0
            };
            values.push(format!("{value:.6}"));
        }
        out.push_str(&values.join(" "));
        out.push('\n');
    }
    out
}

fn make_bvh(hierarchy: &str, frames: usize, frame_time: Option<f64>, channels: usize) -> String {
    let mut out = String::from("HIERARCHY");
    out.clear();
    out.push_str("HIERARCHY\n");
    out.push_str(hierarchy);
    out.push_str("MOTION\n");
    out.push_str(&format!("Frames: {frames}\n"));
    if let Some(time) = frame_time {
        out.push_str(&format!("Frame Time: {time:.7}\n"));
    }
    out.push_str(&motion(channels, frames));
    out
}

const SIMPLE_HIERARCHY: &str = "ROOT Hips\n{\n  OFFSET 0.0 0.0 0.0\n  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n  JOINT LeftUpLeg\n  {\n    OFFSET 10.0 -5.0 0.0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    JOINT LeftLeg\n    {\n      OFFSET 0.0 -20.0 0.0\n      CHANNELS 3 Zrotation Xrotation Yrotation\n      End Site\n      {\n        OFFSET 0.0 -22.0 0.0\n      }\n    }\n  }\n  JOINT RightUpLeg\n  {\n    OFFSET -10.0 -5.0 0.0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    End Site\n    {\n      OFFSET 0.0 -22.0 0.0\n    }\n  }\n  JOINT Spine\n  {\n    OFFSET 0.0 12.0 0.0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    End Site\n    {\n      OFFSET 0.0 15.0 0.0\n    }\n  }\n}\n";

const MULTI_ROOT_HIERARCHY: &str = "ROOT RootA\n{\n  OFFSET 1.0 2.0 3.0\n  CHANNELS 3 Xrotation Yrotation Zrotation\n  End Site\n  {\n    OFFSET 0.0 4.0 0.0\n  }\n}\nROOT RootB\n{\n  OFFSET -4.0 0.0 0.0\n  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n  JOINT Child\n  {\n    OFFSET 0.0 6.0 0.0\n    CHANNELS 3 Yrotation Zrotation Xrotation\n    End Site\n    {\n      OFFSET 0.0 5.0 1.0\n    }\n  }\n}\n";

const ORDERS_HIERARCHY: &str = "ROOT OrderXYZ\n{\n  OFFSET 0.0 0.0 0.0\n  CHANNELS 3 Xrotation Yrotation Zrotation\n  End Site\n  {\n    OFFSET 0.0 1.0 0.0\n  }\n}\nROOT OrderXZY\n{\n  OFFSET 1.0 0.0 0.0\n  CHANNELS 3 Xrotation Zrotation Yrotation\n  End Site\n  {\n    OFFSET 0.0 1.0 0.0\n  }\n}\nROOT OrderYXZ\n{\n  OFFSET 2.0 0.0 0.0\n  CHANNELS 3 Yrotation Xrotation Zrotation\n  End Site\n  {\n    OFFSET 0.0 1.0 0.0\n  }\n}\nROOT OrderYZX\n{\n  OFFSET 3.0 0.0 0.0\n  CHANNELS 3 Yrotation Zrotation Xrotation\n  End Site\n  {\n    OFFSET 0.0 1.0 0.0\n  }\n}\nROOT OrderZXY\n{\n  OFFSET 4.0 0.0 0.0\n  CHANNELS 3 Zrotation Xrotation Yrotation\n  End Site\n  {\n    OFFSET 0.0 1.0 0.0\n  }\n}\nROOT OrderZYX\n{\n  OFFSET 5.0 0.0 0.0\n  CHANNELS 3 Zrotation Yrotation Xrotation\n  End Site\n  {\n    OFFSET 0.0 1.0 0.0\n  }\n}\n";

const DUPLICATES_HIERARCHY: &str = "ROOT Root
{
  OFFSET 0.0 0.0 0.0
  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation
  JOINT Arm
  {
    OFFSET 1.0 0.0 0.0
    CHANNELS 3 Zrotation Xrotation Yrotation
    End Site
    {
      OFFSET 0.0 1.0 0.0
    }
  }
  JOINT Arm
  {
    OFFSET 2.0 0.0 0.0
    CHANNELS 3 Zrotation Xrotation Yrotation
    End Site
    {
      OFFSET 0.0 1.0 0.0
    }
  }
}
";

const SPACED_HIERARCHY: &str = "ROOT Root
{
  OFFSET 0.0 0.0 0.0
  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation
  JOINT Left Arm
  {
    OFFSET 1.0 0.0 0.0
    CHANNELS 3 Zrotation Xrotation Yrotation
    End Site
    {
      OFFSET 0.0 1.0 0.0
    }
  }
  JOINT Right Arm
  {
    OFFSET -1.0 0.0 0.0
    CHANNELS 3 Zrotation Xrotation Yrotation
    End Site
    {
      OFFSET 0.0 1.0 0.0
    }
  }
}
";

const ZERO_LEN_HIERARCHY: &str = "ROOT Root\n{\n  OFFSET 0.0 0.0 0.0\n  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n  JOINT Zero\n  {\n    OFFSET 0.0 0.0 0.0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    End Site\n    {\n      OFFSET 0.0 0.0 0.0\n    }\n  }\n}\n";

const BIG_HIERARCHY: &str = "ROOT Root\n{\n  OFFSET 0.0 0.0 0.0\n  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n  JOINT ArmA\n  {\n    OFFSET 110.0 -5.0 0.0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    JOINT HandA\n    {\n      OFFSET 0.0 -220.0 0.0\n      CHANNELS 3 Zrotation Xrotation Yrotation\n      End Site\n      {\n        OFFSET 0.0 -80.0 0.0\n      }\n    }\n    JOINT FingerA\n    {\n      OFFSET 12.0 -200.0 0.0\n      CHANNELS 3 Zrotation Xrotation Yrotation\n      End Site\n      {\n        OFFSET 0.0 -70.0 0.0\n      }\n    }\n  }\n  JOINT ArmB\n  {\n    OFFSET -110.0 -5.0 6.0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    End Site\n    {\n      OFFSET 0.0 -300.0 0.0\n    }\n  }\n}\n";

fn fixture_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ba-bvh-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every fixture: name, hierarchy, frames, frame time, channel count, and whether its motion has
/// a Frame Time line.
fn fixtures() -> Vec<(&'static str, String)> {
    let mut out = vec![("simple", make_bvh(SIMPLE_HIERARCHY, 5, Some(0.0333333), 18))];
    out.push((
        "multi_root",
        make_bvh(MULTI_ROOT_HIERARCHY, 3, Some(0.0417083), 12),
    ));
    out.push(("orders", make_bvh(ORDERS_HIERARCHY, 4, Some(0.02), 18)));
    out.push((
        "zero_len",
        make_bvh(ZERO_LEN_HIERARCHY, 3, Some(0.0333333), 9),
    ));
    out.push((
        "duplicates",
        make_bvh(DUPLICATES_HIERARCHY, 3, Some(0.0333333), 12),
    ));
    out.push(("spaced", make_bvh(SPACED_HIERARCHY, 3, Some(0.0333333), 12)));
    out.push((
        "single_frame",
        make_bvh(SIMPLE_HIERARCHY, 1, Some(0.0333333), 18),
    ));
    out.push(("big", make_bvh(BIG_HIERARCHY, 4, Some(0.0166667), 18)));
    out.push(("no_frame_time", make_bvh(SIMPLE_HIERARCHY, 3, None, 18)));
    out
}

// --- stock reference (Python) ---------------------------------------------------------------

const PY_DUMP: &str = r#"
def _vec(v):
    return [float(x) for x in v]

def _eul(e):
    return [float(e[0]), float(e[1]), float(e[2])]

def _quat(q):
    return [float(q[0]), float(q[1]), float(q[2]), float(q[3])]

def _mat(m):
    return [[float(m[r][c]) for c in range(4)] for r in range(4)]

def dump():
    import bpy
    scene = bpy.context.scene
    out = {"scene": {
        "fps": int(scene.render.fps),
        "fps_base": float(scene.render.fps_base),
        "frame_start": int(scene.frame_start),
        "frame_end": int(scene.frame_end),
        "frame_current": int(scene.frame_current),
    }, "objects": [], "armatures": [], "actions": []}
    active = bpy.context.view_layer.objects.active
    for ob in scene.objects:
        record = {
            "name": ob.name,
            "type": ob.type,
            "parent": ob.parent.name if ob.parent else None,
            "location": _vec(ob.location),
            "rotation_mode": ob.rotation_mode,
            "rotation_euler": _eul(ob.rotation_euler),
            "rotation_quaternion": _quat(ob.rotation_quaternion),
            "delta_location": _vec(ob.delta_location),
            "delta_rotation_euler": _eul(ob.delta_rotation_euler),
            "matrix_world": _mat(ob.matrix_world),
            "select": bool(ob.select_get()),
            "active": active == ob,
        }
        if ob.type == "EMPTY":
            record["empty_display_type"] = ob.empty_display_type
            record["empty_display_size"] = float(ob.empty_display_size)
        out["objects"].append(record)
        if ob.type == "ARMATURE":
            armature = {"object": ob.name, "bones": [], "pose": []}
            for bone in ob.data.bones:
                armature["bones"].append({
                    "name": bone.name,
                    "parent": bone.parent.name if bone.parent else None,
                    "head": _vec(bone.head),
                    "tail": _vec(bone.tail),
                    "head_local": _vec(bone.head_local),
                    "tail_local": _vec(bone.tail_local),
                    "use_connect": bool(bone.use_connect),
                    "matrix_local": _mat(bone.matrix_local),
                })
            for pose_bone in ob.pose.bones:
                armature["pose"].append({
                    "name": pose_bone.name,
                    "rotation_mode": pose_bone.rotation_mode,
                    "rotation_euler": _eul(pose_bone.rotation_euler),
                    "rotation_quaternion": _quat(pose_bone.rotation_quaternion),
                    "location": _vec(pose_bone.location),
                })
            out["armatures"].append(armature)
    for action in bpy.data.actions:
        record = {"name": action.name, "slots": [], "curves": []}
        for slot in action.slots:
            record["slots"].append({"id_type": slot.target_id_type, "name": slot.identifier})
        for layer in action.layers:
            for strip in layer.strips:
                for bag in strip.channelbags:
                    for curve in bag.fcurves:
                        keys = [[float(k.co[0]), float(k.co[1])] for k in curve.keyframe_points]
                        interp = [k.interpolation for k in curve.keyframe_points]
                        record["curves"].append({
                            "data_path": curve.data_path,
                            "index": int(curve.array_index),
                            "group": curve.group.name if curve.group else None,
                            "keys": keys,
                            "interpolation": interp,
                        })
        out["actions"].append(record)
    return out
"#;

/// Run one stock Blender process for a job: import cases, export cases and poll probes.
fn run_stock(job: &Value) -> Value {
    let dir = fixture_dir();
    let job_path = dir.join(format!("stock-job-{}.json", std::process::id()));
    std::fs::write(&job_path, job.to_string()).unwrap();
    let script_path = dir.join(format!("stock-{}.py", std::process::id()));
    let header = "import bpy, json, sys\nJOB = json.load(open(sys.argv[-1]))\n";
    let tail = r#"
results = {'imports': [], 'exports': [], 'polls': {}}

def reset():
    bpy.ops.wm.read_factory_settings(use_empty=True)

for case in JOB['import_cases']:
    reset()
    bpy.ops.import_anim.bvh(filepath=JOB['path'], **case)
    results['imports'].append(dump())

reset()
results['polls']['import_empty'] = bool(bpy.ops.import_anim.bvh.poll())
bpy.ops.import_anim.bvh(filepath=JOB['path'])
results['polls']['import_after'] = bool(bpy.ops.import_anim.bvh.poll())
results['polls']['export_armature'] = bool(bpy.ops.export_anim.bvh.poll())

me = bpy.data.meshes.new('Probe')
me.from_pydata([(0.0, 0.0, 0.0)], [], [])
me.update()
probe = bpy.data.objects.new('Probe', me)
bpy.context.scene.collection.objects.link(probe)
probe.select_set(True)
bpy.context.view_layer.objects.active = probe
results['polls']['export_mesh'] = bool(bpy.ops.export_anim.bvh.poll())
probe.select_set(False)
bpy.context.view_layer.objects.active = None
results['polls']['export_none'] = bool(bpy.ops.export_anim.bvh.poll())

if JOB['export_cases']:
    reset()
    bpy.ops.import_anim.bvh(filepath=JOB['path'], **JOB.get('import_options', {}))
    bpy.ops.wm.save_as_mainfile(filepath=JOB['blend'])
    for case in JOB['export_cases']:
        outcome = bpy.ops.export_anim.bvh(filepath=case['filepath'], **case['options'])
        results['exports'].append(list(outcome))

if JOB.get('reimport'):
    results['reimports'] = []
    results['reimports2'] = []
    for case in JOB['export_cases']:
        reset()
        bpy.ops.import_anim.bvh(filepath=case['filepath'], **JOB.get('import_options', {}))
        results['reimports'].append(dump())
        bpy.ops.export_anim.bvh(filepath=case['reimport_filepath'], **case['options'])
        reset()
        bpy.ops.import_anim.bvh(filepath=case['reimport_filepath'])
        results['reimports2'].append(dump())

def op_meta(idname):
    category, name = idname.split('.')
    op = getattr(getattr(bpy.ops, category), name)
    rna = op.get_rna_type()
    props = []
    for prop in rna.properties:
        if prop.identifier == 'rna_type':
            continue
        item = {'name': prop.identifier, 'type': prop.type, 'description': prop.description,
                'required': bool(prop.is_required)}
        if prop.type in ('INT', 'FLOAT'):
            item['default'] = getattr(prop, 'default', None)
            item['hard_min'] = prop.hard_min
            item['hard_max'] = prop.hard_max
        elif prop.type == 'BOOLEAN':
            item['default'] = bool(prop.default)
        elif prop.type == 'STRING':
            item['default'] = prop.default
        elif prop.type == 'ENUM':
            item['default'] = prop.default
            item['enum'] = [entry.identifier for entry in prop.enum_items]
        props.append(item)
    return {'label': rna.name, 'description': rna.description, 'options': sorted(op.bl_options), 'props': props}

results['meta'] = {idname: op_meta(idname) for idname in ('import_anim.bvh', 'export_anim.bvh')}

print('BVH_JSON ' + json.dumps(results, sort_keys=True))
"#;
    std::fs::write(&script_path, format!("{header}{PY_DUMP}{tail}")).unwrap();
    let out = Command::new(stock_blender())
        // A stock Blender loads its own libs: cargo test puts our no-Python libusd_ms on
        // LD_LIBRARY_PATH, which must not shadow the binary's own.
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
        .args([
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "--python",
        ])
        .arg(&script_path)
        .arg("--")
        .arg(&job_path)
        .output()
        .expect("run stock Blender");
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("BVH_JSON "))
        .unwrap_or_else(|| {
            panic!(
                "no BVH_JSON from stock: {}\n{}",
                text,
                String::from_utf8_lossy(&out.stderr)
            )
        });
    serde_json::from_str(line).unwrap()
}

// --- comparison ----------------------------------------------------------------------------

const ABS_TOLERANCE: f64 = 1e-4;

fn compare_values(path: &str, native: &Value, stock: &Value) {
    match (native, stock) {
        (Value::Number(a), Value::Number(b)) => {
            let (a, b) = (a.as_f64().unwrap(), b.as_f64().unwrap());
            let tolerance = ABS_TOLERANCE + ABS_TOLERANCE * b.abs();
            assert!(
                (a - b).abs() <= tolerance,
                "{path}: {a} != {b} (tolerance {tolerance})"
            );
        }
        (Value::String(a), Value::String(b)) => {
            assert_eq!(a, b, "{path}");
        }
        (Value::Bool(a), Value::Bool(b)) => {
            assert_eq!(a, b, "{path}");
        }
        (Value::Null, Value::Null) => {}
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(a.len(), b.len(), "{path}: array lengths differ");
            for (index, (a, b)) in a.iter().zip(b).enumerate() {
                compare_values(&format!("{path}[{index}]"), a, b);
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            let mut keys: Vec<&String> = a.keys().collect();
            keys.sort();
            let mut other: Vec<&String> = b.keys().collect();
            other.sort();
            assert_eq!(keys, other, "{path}: object keys differ");
            for key in keys {
                compare_values(&format!("{path}.{key}"), &a[key], &b[key]);
            }
        }
        (a, b) => panic!("{path}: type mismatch {a:?} != {b:?}"),
    }
}

fn check_import(case: &str, native: &Value, stock: &Value) {
    for section in ["scene", "objects", "armatures", "actions"] {
        compare_values(
            &format!("{case}.{section}"),
            &native[section],
            &stock[section],
        );
    }
}

/// Parse a BVH file into hierarchy lines and motion numbers for a numeric comparison.
fn parse_bvh_numbers(text: &str) -> (Vec<String>, Vec<Vec<f64>>, Vec<String>) {
    let mut structure = Vec::new();
    let mut motion: Vec<Vec<f64>> = Vec::new();
    let mut motion_headers = Vec::new();
    let mut in_motion = false;
    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        if !in_motion {
            if tokens[0] == "MOTION" {
                in_motion = true;
                structure.push(line.trim().to_string());
                continue;
            }
            structure.push(line.trim().to_string());
            continue;
        }
        if tokens[0] == "Frames:" || tokens[0] == "Frame" {
            motion_headers.push(line.trim().to_string());
            continue;
        }
        motion.push(
            tokens
                .iter()
                .map(|token| {
                    token
                        .parse::<f64>()
                        .unwrap_or_else(|_| panic!("bad number {token}"))
                })
                .collect(),
        );
    }
    (structure, motion, motion_headers)
}

fn check_bvh(name: &str, native: &str, stock: &str) {
    let (native_structure, native_motion, native_headers) = parse_bvh_numbers(native);
    let (stock_structure, stock_motion, stock_headers) = parse_bvh_numbers(stock);
    assert_eq!(
        native_structure,
        stock_structure,
        "{name}: HIERARCHY differs\nnative:\n{}\nstock:\n{}",
        native_structure.join("\n"),
        stock_structure.join("\n")
    );
    assert_eq!(
        native_headers, stock_headers,
        "{name}: MOTION headers differ"
    );
    assert_eq!(
        native_motion.len(),
        stock_motion.len(),
        "{name}: motion line counts differ"
    );
    for (line, (a, b)) in native_motion.iter().zip(&stock_motion).enumerate() {
        assert_eq!(a.len(), b.len(), "{name}: motion line {line} width differs");
        for (channel, (a, b)) in a.iter().zip(b).enumerate() {
            let tolerance = ABS_TOLERANCE + ABS_TOLERANCE * b.abs();
            assert!(
                (a - b).abs() <= tolerance,
                "{name}: motion line {line} channel {channel}: {a} != {b}"
            );
        }
    }
}

// --- tests ---------------------------------------------------------------------------------

fn options_sets(name: &str) -> Vec<Value> {
    let mut sets = vec![
        json!({}),
        json!({"rotate_mode": "QUATERNION"}),
        json!({"rotate_mode": "XYZ"}),
        json!({"rotate_mode": "ZXY"}),
        json!({"rotate_mode": "ZYX"}),
        json!({"target": "OBJECT"}),
        json!({"global_scale": 100.0}),
        json!({"frame_start": 7}),
        json!({"axis_forward": "Z", "axis_up": "Y"}),
        json!({"axis_forward": "X", "axis_up": "Z"}),
        json!({"use_cyclic": true}),
    ];
    if name == "simple" || name == "big" {
        sets.push(json!({"use_fps_scale": true}));
        sets.push(json!({"update_scene_fps": true, "update_scene_duration": true}));
    }
    sets
}

#[test]
fn import_matches_stock() {
    blender_sys::shared_engine(import_matches_stock_run);
}

fn import_matches_stock_run(engine: &BlenderEngine) {
    let specs = SpecRegistry::load_all();
    let names = HandlerRegistry::new().names();
    let mut state = SessionState::new("test-addon-bvh-import");
    let mut cfg = BaConfig::default();
    let dir = fixture_dir();
    for (fixture_name, text) in fixtures() {
        let path = dir.join(format!("{fixture_name}.bvh"));
        std::fs::write(&path, &text).unwrap();
        let cases = options_sets(fixture_name);
        let stock = run_stock(&json!({
            "path": path.to_string_lossy(),
            "import_cases": cases,
            "export_cases": [],
        }));
        for (case_index, options) in cases.into_iter().enumerate() {
            engine.file_reset(320, 180, 4, 24).unwrap();
            let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
            let mut kwargs = options.clone();
            kwargs["filepath"] = json!(path.to_string_lossy());
            let imported = run_script(
                &mut ctx,
                "bpy.ops.import_anim.bvh(params.options); return true;",
                json!({"options": kwargs}),
            )
            .unwrap_or_else(|e| panic!("{fixture_name} case {case_index} ({options}): {e}"));
            assert_eq!(imported, json!(true));
            let native = run_script(
                &mut ctx,
                include_str!("../../../tools/bvh/dump.js"),
                json!({}),
            )
            .unwrap_or_else(|e| panic!("{fixture_name} dump: {e}"));
            let label = format!("{fixture_name} case {case_index} ({options})");
            check_import(&label, &native, &stock["imports"][case_index]);
        }
    }
}

#[test]
fn export_matches_stock() {
    blender_sys::shared_engine(export_matches_stock_run);
}

fn export_matches_stock_run(engine: &BlenderEngine) {
    let specs = SpecRegistry::load_all();
    let names = HandlerRegistry::new().names();
    let mut state = SessionState::new("test-addon-bvh-export");
    let mut cfg = BaConfig::default();
    let dir = fixture_dir();
    let export_sets = [
        json!({}),
        json!({"rotate_mode": "XYZ"}),
        json!({"rotate_mode": "ZYX"}),
        json!({"global_scale": 100.0}),
        json!({"root_transform_only": true}),
        json!({"sort_children_by_names": true}),
        json!({"frame_start": 2, "frame_end": 4}),
    ];
    for (fixture_name, text) in fixtures() {
        if fixture_name == "no_frame_time" {
            continue;
        }
        let path = dir.join(format!("{fixture_name}.bvh"));
        std::fs::write(&path, &text).unwrap();
        let mut export_cases = Vec::new();
        for (index, options) in export_sets.iter().enumerate() {
            let out = dir.join(format!("{fixture_name}.{index}.stock.bvh"));
            export_cases.push(json!({"filepath": out.to_string_lossy(), "options": options}));
        }
        let blend = dir.join(format!("{fixture_name}.stock.blend"));
        let stock = run_stock(&json!({
            "path": path.to_string_lossy(),
            "import_cases": [],
            "blend": blend.to_string_lossy(),
            "export_cases": export_cases,
        }));
        // Export both sides from the very same rig: stock imports and saves a .blend, and the
        // native exporter opens that file, so only the writer's own arithmetic is compared.
        engine.file_open(&blend).unwrap();
        for (index, (options, outcome)) in export_sets
            .iter()
            .zip(stock["exports"].as_array().unwrap())
            .enumerate()
        {
            assert_eq!(
                outcome[0], "FINISHED",
                "{fixture_name} {index}: {outcome:?}"
            );
            let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
            let out = dir.join(format!("{fixture_name}.{index}.native.bvh"));
            let mut kwargs = options.clone();
            kwargs["filepath"] = json!(out.to_string_lossy());
            run_script(
                &mut ctx,
                "bpy.ops.export_anim.bvh(params.options); return true;",
                json!({"options": kwargs}),
            )
            .unwrap_or_else(|e| panic!("{fixture_name} export {index}: {e}"));
            let stock_path = dir.join(format!("{fixture_name}.{index}.stock.bvh"));
            let native_text = std::fs::read_to_string(&out).unwrap();
            let stock_text = std::fs::read_to_string(&stock_path).unwrap();
            check_bvh(
                &format!("{fixture_name} export {index}"),
                &native_text,
                &stock_text,
            );
        }
    }
}

#[test]
fn poll_matches_stock() {
    blender_sys::shared_engine(poll_matches_stock_run);
}

fn poll_matches_stock_run(engine: &BlenderEngine) {
    let specs = SpecRegistry::load_all();
    let names = HandlerRegistry::new().names();
    let mut state = SessionState::new("test-addon-bvh-poll");
    let mut cfg = BaConfig::default();
    let dir = fixture_dir();
    let path = dir.join("simple.bvh");
    std::fs::write(&path, fixtures()[0].1.clone()).unwrap();
    let stock = run_stock(&json!({
        "path": path.to_string_lossy(),
        "import_cases": [],
        "export_cases": [],
    }));
    engine.file_reset(320, 180, 4, 24).unwrap();
    let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
    let poll = |ctx: &mut CommandContext<'_>, id: &str| -> bool {
        run_script(
            ctx,
            "const parts = params.id.split('.'); return !!bpy.ops[parts[0]][parts[1]].poll();",
            json!({"id": id}),
        )
        .unwrap()
        .as_bool()
        .unwrap()
    };
    assert_eq!(
        poll(&mut ctx, "import_anim.bvh"),
        stock["polls"]["import_empty"].as_bool().unwrap()
    );
    run_script(
        &mut ctx,
        "bpy.ops.import_anim.bvh({filepath: params.path}); return true;",
        json!({"path": path.to_string_lossy()}),
    )
    .unwrap();
    assert_eq!(
        poll(&mut ctx, "import_anim.bvh"),
        stock["polls"]["import_after"].as_bool().unwrap()
    );
    assert_eq!(
        poll(&mut ctx, "export_anim.bvh"),
        stock["polls"]["export_armature"].as_bool().unwrap()
    );
    assert!(poll(&mut ctx, "export_anim.bvh"));
    run_script(
        &mut ctx,
        "const me = D.meshes.new('Probe'); me.from_pydata([[0,0,0]], [], []); me.update();\n\
         const probe = D.objects.new('Probe', me); C.scene.collection.objects.link(probe);\n\
         probe.select_set(true); C.view_layer.objects.active = probe; return true;",
        json!({}),
    )
    .unwrap();
    assert_eq!(
        poll(&mut ctx, "export_anim.bvh"),
        stock["polls"]["export_mesh"].as_bool().unwrap()
    );
    assert!(!poll(&mut ctx, "export_anim.bvh"));
    run_script(
        &mut ctx,
        "C.view_layer.objects.active = null; return true;",
        json!({}),
    )
    .unwrap();
    assert_eq!(
        poll(&mut ctx, "export_anim.bvh"),
        stock["polls"]["export_none"].as_bool().unwrap()
    );
}

#[test]
fn schema_matches_stock_rna() {
    blender_sys::shared_engine(schema_matches_stock_run);
}

fn schema_matches_stock_run(engine: &BlenderEngine) {
    let specs = SpecRegistry::load_all();
    let names = HandlerRegistry::new().names();
    let mut state = SessionState::new("test-addon-bvh-schema");
    let mut cfg = BaConfig::default();
    let dir = fixture_dir();
    let path = dir.join("simple.bvh");
    std::fs::write(&path, fixtures()[0].1.clone()).unwrap();
    let stock = run_stock(&json!({
        "path": path.to_string_lossy(),
        "import_cases": [],
        "export_cases": [],
    }));
    let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
    for id in ["import_anim.bvh", "export_anim.bvh"] {
        let native = ba_commands::handlers::schema::handle_describe(&mut ctx, &json!({"id": id}))
            .unwrap_or_else(|e| panic!("{id}: {}", e.message));
        let meta = &stock["meta"][id];
        assert_eq!(native["kind"], "operator", "{id}");
        assert_eq!(native["headless_safe"], true, "{id}");
        assert_eq!(
            native["name"].as_str(),
            meta["label"].as_str(),
            "{id} label"
        );
        assert_eq!(
            native["description"], meta["description"],
            "{id} description"
        );
        let parameters = native["parameters"].as_array().unwrap();
        let props = meta["props"].as_array().unwrap();
        assert_eq!(parameters.len(), props.len(), "{id}: property count");
        for (parameter, prop) in parameters.iter().zip(props) {
            let name = prop["name"].as_str().unwrap();
            let label = format!("{id}.{name}");
            assert_eq!(parameter["name"].as_str().unwrap(), name, "{label}");
            assert_eq!(
                parameter["type"].as_str().unwrap(),
                prop["type"].as_str().unwrap(),
                "{label}"
            );
            assert_eq!(
                parameter["description"].as_str().unwrap(),
                prop["description"].as_str().unwrap(),
                "{label} description: {left:?} != {right:?}",
                left = parameter["description"],
                right = prop["description"]
            );
            assert_eq!(
                parameter["required"].as_bool().unwrap(),
                prop["required"].as_bool().unwrap(),
                "{label} required"
            );
            if let Some(hard_min) = prop.get("hard_min") {
                compare_values(
                    &format!("{label}.hard_min"),
                    &parameter["hard_min"],
                    hard_min,
                );
                compare_values(
                    &format!("{label}.hard_max"),
                    &parameter["hard_max"],
                    &prop["hard_max"],
                );
            }
            if let Some(default) = prop.get("default") {
                compare_values(&format!("{label}.default"), &parameter["default"], default);
            }
            if let Some(items) = prop.get("enum") {
                assert_eq!(parameter["enum"], *items, "{label} enum items");
            }
        }
    }
    let search = ba_commands::handlers::schema::handle_search(
        &mut ctx,
        &json!({"query": "bvh", "category": "operator", "headless_only": true}),
    )
    .unwrap();
    let ids: Vec<&str> = search["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    for id in ["import_anim.bvh", "export_anim.bvh"] {
        assert!(ids.contains(&id), "schema.search misses {id}: {ids:?}");
    }
}

#[test]
fn round_trip_matches_stock() {
    blender_sys::shared_engine(round_trip_matches_stock_run);
}

fn round_trip_matches_stock_run(engine: &BlenderEngine) {
    let specs = SpecRegistry::load_all();
    let names = HandlerRegistry::new().names();
    let mut state = SessionState::new("test-addon-bvh-roundtrip");
    let mut cfg = BaConfig::default();
    let dir = fixture_dir();
    for (fixture_name, text) in fixtures() {
        if fixture_name == "no_frame_time" {
            continue;
        }
        let path = dir.join(format!("{fixture_name}.bvh"));
        std::fs::write(&path, &text).unwrap();
        for (rotate, export_rotate) in [("NATIVE", "NATIVE"), ("QUATERNION", "XYZ"), ("ZYX", "ZYX")]
        {
            // Both sides use the same base names, so armature and action names (which stock
            // derives from the file) line up in the dumps.
            let common = dir.join(format!("{fixture_name}.{rotate}.common"));
            let stock_dir = dir.join(format!("{fixture_name}.{rotate}.stock"));
            let native_dir = dir.join(format!("{fixture_name}.{rotate}.native"));
            std::fs::create_dir_all(&common).unwrap();
            std::fs::create_dir_all(&stock_dir).unwrap();
            std::fs::create_dir_all(&native_dir).unwrap();
            let stock_bvh = common.join("gen1.bvh");
            let stock_bvh2 = stock_dir.join("gen2.bvh");
            let blend = common.join("rig.blend");
            let stock = run_stock(&json!({
                "path": path.to_string_lossy(),
                "import_cases": [],
                "blend": blend.to_string_lossy(),
                "export_cases": [{
                    "filepath": stock_bvh.to_string_lossy(),
                    "reimport_filepath": stock_bvh2.to_string_lossy(),
                    "options": {"rotate_mode": export_rotate},
                }],
                "reimport": true,
                "import_options": {"rotate_mode": rotate},
            }));
            assert_eq!(stock["exports"][0][0], "FINISHED");

            // Generation 1: import stock's own first export (the exact same file stock
            // re-imported), then export it again and re-import that.
            engine.file_reset(320, 180, 4, 24).unwrap();
            let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
            run_script(
                &mut ctx,
                "bpy.ops.import_anim.bvh({filepath: params.path, rotate_mode: params.rotate}); return true;",
                json!({"path": stock_bvh.to_string_lossy(), "rotate": rotate}),
            )
            .unwrap();
            let imported = run_script(
                &mut ctx,
                include_str!("../../../tools/bvh/dump.js"),
                json!({}),
            )
            .unwrap();
            check_import(
                &format!("{fixture_name} {rotate} reimport"),
                &imported,
                &stock["reimports"][0],
            );
            let native_bvh2 = native_dir.join("gen2.bvh");
            run_script(
                &mut ctx,
                "bpy.ops.export_anim.bvh({filepath: params.path, rotate_mode: params.export}); return true;",
                json!({"path": native_bvh2.to_string_lossy(), "export": export_rotate}),
            )
            .unwrap();
            check_bvh(
                &format!("{fixture_name} {rotate} second export"),
                &std::fs::read_to_string(&native_bvh2).unwrap(),
                &std::fs::read_to_string(&stock_bvh2).unwrap(),
            );
            engine.file_reset(320, 180, 4, 24).unwrap();
            let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
            run_script(
                &mut ctx,
                "bpy.ops.import_anim.bvh({filepath: params.path}); return true;",
                json!({"path": native_bvh2.to_string_lossy()}),
            )
            .unwrap();
            let again = run_script(
                &mut ctx,
                include_str!("../../../tools/bvh/dump.js"),
                json!({}),
            )
            .unwrap();
            check_import(
                &format!("{fixture_name} {rotate} native round trip"),
                &again,
                &stock["reimports2"][0],
            );
        }
    }
}

/// A production-sized rig: 32 joints with a child each and End Sites, 400 frames.
fn perf_fixture() -> String {
    let mut hierarchy = String::from(
        "ROOT Root\n{\n  OFFSET 0.0 0.0 0.0\n  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n",
    );
    for joint in 0..32 {
        hierarchy.push_str(&format!(
            "  JOINT Joint{joint}\n  {{\n    OFFSET {} -5.0 {}\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    JOINT Joint{joint}Child\n    {{\n      OFFSET 0.0 -10.0 0.0\n      CHANNELS 3 Zrotation Xrotation Yrotation\n      End Site\n      {{\n        OFFSET 0.0 -8.0 0.5\n      }}\n    }}\n  }}\n",
            joint * 2 - 30,
            joint % 5
        ));
    }
    hierarchy.push_str("}\n");
    make_bvh(&hierarchy, 400, Some(0.0333333), 6 + 32 * 6)
}

#[test]
fn performance_against_stock() {
    // Stock's side is optimized C and CPython, so the comparison is meaningful only for an
    // optimized build of this crate: run `cargo test --release ...` for the benchmark, or set
    // BA_BVH_PERF=1 to force it in a debug build.
    if cfg!(debug_assertions) && std::env::var_os("BA_BVH_PERF").is_none() {
        println!(
            "skipping performance_against_stock: needs an optimized build (cargo test --release)"
        );
        return;
    }
    blender_sys::shared_engine(performance_run);
}

fn performance_run(engine: &BlenderEngine) {
    let specs = SpecRegistry::load_all();
    let names = HandlerRegistry::new().names();
    let mut state = SessionState::new("test-addon-bvh-perf");
    let mut cfg = BaConfig::default();
    let dir = fixture_dir();
    let fixture = dir.join("perf.bvh");
    std::fs::write(&fixture, perf_fixture()).unwrap();
    let reps: usize = std::env::var("BA_BVH_REPS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5)
        .max(3);
    let mut native_import = Vec::new();
    let mut stock_import = Vec::new();
    let mut native_export = Vec::new();
    let mut stock_export = Vec::new();
    for rep in 0..reps {
        let out = dir.join(format!("perf.{rep}.native.bvh"));
        engine.file_reset(320, 180, 4, 24).unwrap();
        let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
        let started = Instant::now();
        run_script(
            &mut ctx,
            "bpy.ops.import_anim.bvh({filepath: params.path}); return true;",
            json!({"path": fixture.to_string_lossy()}),
        )
        .unwrap();
        native_import.push(started.elapsed().as_secs_f64() * 1000.0);
        let started = Instant::now();
        run_script(
            &mut ctx,
            "bpy.ops.export_anim.bvh({filepath: params.path, frame_start: 1, frame_end: 400}); return true;",
            json!({"path": out.to_string_lossy()}),
        )
        .unwrap();
        native_export.push(started.elapsed().as_secs_f64() * 1000.0);

        // The stock pair: one process that times the same two operators, warm within itself.
        let script_path = dir.join(format!("perf-{rep}.py"));
        let out_stock = dir.join(format!("perf.{rep}.stock.bvh"));
        let script = format!(
            "import bpy, json, time\n\
             bpy.ops.wm.read_factory_settings(use_empty=True)\n\
             t = time.perf_counter()\n\
             bpy.ops.import_anim.bvh(filepath={fixture:?})\n\
             imported = (time.perf_counter() - t) * 1000.0\n\
             t = time.perf_counter()\n\
             bpy.ops.export_anim.bvh(filepath={out:?}, frame_start=1, frame_end=400)\n\
             exported = (time.perf_counter() - t) * 1000.0\n\
             print('BVH_PERF ' + json.dumps({{'import': imported, 'export': exported}}))\n",
            fixture = fixture.to_string_lossy(),
            out = out_stock.to_string_lossy()
        );
        std::fs::write(&script_path, script).unwrap();
        let out = Command::new(stock_blender())
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("DYLD_LIBRARY_PATH")
            .args([
                "-b",
                "--factory-startup",
                "--python-exit-code",
                "1",
                "--python",
            ])
            .arg(&script_path)
            .output()
            .expect("run stock Blender");
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text
            .lines()
            .find_map(|line| line.strip_prefix("BVH_PERF "))
            .unwrap_or_else(|| panic!("no BVH_PERF from stock: {text}"));
        let timings: Value = serde_json::from_str(line).unwrap();
        stock_import.push(timings["import"].as_f64().unwrap());
        stock_export.push(timings["export"].as_f64().unwrap());
    }
    let median = |mut values: Vec<f64>| -> f64 {
        values.sort_by(|a, b| a.partial_cmp(b).unwrap());
        values[values.len() / 2]
    };
    let (ni, si) = (median(native_import), median(stock_import));
    let (ne, se) = (median(native_export), median(stock_export));
    println!("import: native {ni:.3} ms, stock {si:.3} ms ({reps} alternating pairs)");
    println!("export: native {ne:.3} ms, stock {se:.3} ms ({reps} alternating pairs)");
    assert!(
        ni <= si,
        "import is slower than stock: {ni:.3} vs {si:.3} ms"
    );
    assert!(
        ne <= se,
        "export is slower than stock: {ne:.3} vs {se:.3} ms"
    );
}

fn rss_bytes() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    stat.split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
        * 4096
}

#[test]
fn soak_cycles() {
    blender_sys::shared_engine(soak_run);
}

fn soak_run(engine: &BlenderEngine) {
    let specs = SpecRegistry::load_all();
    let names = HandlerRegistry::new().names();
    let mut state = SessionState::new("test-addon-bvh-soak");
    let mut cfg = BaConfig::default();
    let dir = fixture_dir();
    let fixture = dir.join("soak.bvh");
    std::fs::write(&fixture, perf_fixture()).unwrap();
    let cycles = 30usize;
    let mut first: Option<String> = None;
    let baseline = rss_bytes();
    let mut peak = baseline;
    let mut samples: Vec<u64> = Vec::with_capacity(cycles);
    for cycle in 0..cycles {
        engine.file_reset(320, 180, 4, 24).unwrap();
        let out = dir.join(format!("soak.{cycle}.bvh"));
        // The soak drives the ported operators directly: script.run compiles the bpy and
        // bl_ops modules per program, and its allocator high-water mark would hide the add-on's
        // own behaviour. The bpy.ops path is covered by the differential tests.
        ba_commands::handlers::asset::import_bvh(
            engine,
            &json!({"filepath": fixture.to_string_lossy()}),
        )
        .unwrap_or_else(|e| panic!("cycle {cycle} import: {e}"));
        ba_commands::handlers::asset::export_bvh(
            engine,
            &json!({"filepath": out.to_string_lossy(), "frame_start": 1, "frame_end": 400}),
            None,
        )
        .unwrap_or_else(|e| panic!("cycle {cycle} export: {e}"));
        let written = std::fs::read_to_string(&out).unwrap();
        match &first {
            None => first = Some(written),
            Some(expected) => assert_eq!(*expected, written, "cycle {cycle} output differs"),
        }
        let counts = {
            let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
            run_script(
                &mut ctx,
                "return [D.objects.length, D.armatures.length, D.actions.length];",
                json!({}),
            )
            .unwrap()
        };
        assert_eq!(counts, json!([1, 1, 1]), "cycle {cycle}");
        // Roll the scene back; the next cycle must start from the same empty state.
        engine.file_reset(320, 180, 4, 24).unwrap();
        let empty = {
            let mut ctx = make_ctx(engine, &mut state, &mut cfg, &specs, &names);
            run_script(
                &mut ctx,
                "return [D.objects.length, D.armatures.length, D.actions.length];",
                json!({}),
            )
            .unwrap()
        };
        assert_eq!(empty, json!([0, 0, 0]), "cycle {cycle} rollback");
        let rss = rss_bytes();
        samples.push(rss);
        peak = peak.max(rss);
        if std::env::var_os("BA_BVH_SOAK_VERBOSE").is_some() {
            println!(
                "cycle {cycle}: rss {:.1} MiB",
                rss as f64 / (1024.0 * 1024.0)
            );
        }
    }
    let growth = peak.saturating_sub(baseline);
    // Blender's allocator keeps freed blocks for reuse, so the first cycles raise the
    // high-water mark; after the warm-up, memory must stay flat.
    let warm = samples.get(5).copied().unwrap_or(baseline);
    let steady = samples.last().copied().unwrap_or(warm).saturating_sub(warm);
    println!(
        "soak: {cycles} cycles, rss baseline {:.1} MiB, peak {:.1} MiB, growth {:.1} MiB",
        baseline as f64 / (1024.0 * 1024.0),
        peak as f64 / (1024.0 * 1024.0),
        growth as f64 / (1024.0 * 1024.0)
    );
    println!(
        "soak steady-state growth (cycle 5..{cycles}): {:.2} MiB",
        steady as f64 / (1024.0 * 1024.0)
    );
    assert!(
        steady < 32 * 1024 * 1024,
        "memory kept growing by {:.1} MiB after warm-up",
        steady as f64 / (1024.0 * 1024.0)
    );
    assert!(
        growth < 256 * 1024 * 1024,
        "memory grew by {:.1} MiB over {cycles} cycles",
        growth as f64 / (1024.0 * 1024.0)
    );
}
