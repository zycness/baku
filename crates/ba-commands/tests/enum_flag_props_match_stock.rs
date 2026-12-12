//! Enum-flag properties take a list of item names, as bpy takes a set: operator properties
//! (object.align's align_axis, mesh.dissolve_limited's delimit) and RNA properties set through C
//! alike, with the same results as stock Blender 5.3; an empty list clears the flags, an unknown
//! name fails with stock's message, so does a single name given as a string (a set is expected),
//! which leaves the property as it was, and the property reads back as the names that are set.
//! GPU-free; needs stock Blender (BA_STOCK_BLENDER, default ~/opt/blender/blender).

#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;

/// The flag sets each case passes, the same literal in Python (as sets) and JavaScript (as lists).
const FLAGS: &str = r#"{"align": [["X"], ["X", "Z"], []], "delimit": [["NORMAL"], ["NORMAL", "MATERIAL"], []], "snap": ["VERTEX", "EDGE"], "read_data": [["VERT", "POLY"], []]}"#;

const STOCK_PY: &str = r#"
import bpy, json
flags = json.loads(FLAGS)
out = {}
def reset():
    bpy.ops.wm.read_homefile(use_empty=True)
    return bpy.context.scene
def align_scene():
    s = reset()
    for n, loc in (("A", (1, 2, 3)), ("B", (4, -1, 0.5)), ("C", (-2, 3, 1))):
        o = bpy.data.objects.new(n, bpy.data.meshes.new(n)); s.collection.objects.link(o); o.location = loc; o.select_set(True)
    bpy.context.view_layer.objects.active = s.objects["B"]
    return s
for f in flags["align"]:
    s = align_scene()
    bpy.ops.object.align(align_axis=set(f))
    out["align " + ",".join(f)] = {o.name: list(o.location) for o in sorted(s.objects, key=lambda o: o.name)}
def grid():
    s = reset()
    bpy.ops.mesh.primitive_grid_add(x_subdivisions=4, y_subdivisions=4)
    me = bpy.context.active_object.data
    me.materials.append(bpy.data.materials.new("A")); me.materials.append(bpy.data.materials.new("B"))
    for p in me.polygons: p.material_index = p.index % 2
    bpy.ops.object.mode_set(mode="EDIT"); bpy.ops.mesh.select_all(action="SELECT")
    return me
for f in flags["delimit"]:
    me = grid()
    bpy.ops.mesh.dissolve_limited(delimit=set(f))
    bpy.ops.object.mode_set(mode="OBJECT")
    out["delimit " + ",".join(f)] = {"verts": [list(v.co) for v in me.vertices], "faces": [list(p.vertices) for p in me.polygons]}
grid()
try:
    bpy.ops.mesh.dissolve_limited(delimit={"NOPE"}); out["operator unknown"] = None
except ValueError as e:
    out["operator unknown"] = str(e).split(":: ")[-1]
try:
    bpy.ops.mesh.dissolve_limited(delimit="NORMAL"); out["operator string"] = None
except TypeError as e:
    out["operator string"] = str(e).split(":, ")[-1]
s = reset()
ts = s.tool_settings
ts.snap_elements = set(flags["snap"]); out["snap read"] = sorted(ts.snap_elements)
try:
    ts.snap_elements = {"NOPE"}; out["rna unknown"] = None
except ValueError as e:
    out["rna unknown"] = str(e).split(":: ")[-1]
o = bpy.data.objects.new("Cache", bpy.data.meshes.new("Cache")); s.collection.objects.link(o)
cache = o.modifiers.new("Cache", "MESH_SEQUENCE_CACHE")
for f in flags["read_data"]:
    cache.read_data = set(f); out["read_data " + ",".join(f)] = sorted(cache.read_data)
try:
    cache.read_data = "VERT"; out["rna string"] = None
except TypeError as e:
    out["rna string"] = str(e).split(":, ")[-1]
out["rna string kept"] = sorted(cache.read_data)
print("STOCK " + json.dumps(out))
"#;

const BA_JS: &str = r#"
const out = {};
const reset = async () => { await ba.session.reset({}); return C.scene; };
const alignScene = async () => {
  const s = await reset();
  for (const [n, loc] of [["A", [1, 2, 3]], ["B", [4, -1, 0.5]], ["C", [-2, 3, 1]]]) {
    const o = D.objects.new(n, D.meshes.new(n)); s.collection.objects.link(o); o.location = loc; o.select_set(true);
  }
  C.view_layer.objects.active = s.objects.get("B");
  return s;
};
const byName = (s) => Object.fromEntries(Array.from(s.objects).sort((a, b) => a.name < b.name ? -1 : 1).map(o => [o.name, Array.from(o.location)]));
for (const f of FLAGS.align) {
  const s = await alignScene();
  bpy.ops.object.align({align_axis: f});
  out["align " + f.join(",")] = byName(s);
}
const grid = async () => {
  await reset();
  bpy.ops.mesh.primitive_grid_add({x_subdivisions: 4, y_subdivisions: 4});
  const me = C.active_object.data;
  me.materials.append(D.materials.new("A")); me.materials.append(D.materials.new("B"));
  for (const p of me.polygons) p.material_index = p.index % 2;
  bpy.ops.object.mode_set({mode: "EDIT"}); bpy.ops.mesh.select_all({action: "SELECT"});
  return me;
};
for (const f of FLAGS.delimit) {
  const me = await grid();
  bpy.ops.mesh.dissolve_limited({delimit: f});
  bpy.ops.object.mode_set({mode: "OBJECT"});
  out["delimit " + f.join(",")] = {verts: Array.from(me.vertices).map(v => Array.from(v.co)), faces: Array.from(me.polygons).map(p => Array.from(p.vertices))};
}
await grid();
try { bpy.ops.mesh.dissolve_limited({delimit: ["NOPE"]}); out["operator unknown"] = null; }
catch (e) { out["operator unknown"] = e.message.split(": ").slice(-1)[0]; }
try { bpy.ops.mesh.dissolve_limited({delimit: "NORMAL"}); out["operator string"] = null; }
catch (e) { out["operator string"] = e.message.split(": ").slice(-1)[0]; }
const s = await reset();
const ts = s.tool_settings;
ts.snap_elements = FLAGS.snap; out["snap read"] = Array.from(ts.snap_elements).sort();
try { ts.snap_elements = ["NOPE"]; out["rna unknown"] = null; }
catch (e) { out["rna unknown"] = e.message.split(": ").slice(-1)[0]; }
const o = D.objects.new("Cache", D.meshes.new("Cache")); s.collection.objects.link(o);
const cache = o.modifiers.new("Cache", "MESH_SEQUENCE_CACHE");
for (const f of FLAGS.read_data) { cache.read_data = f; out["read_data " + f.join(",")] = Array.from(cache.read_data).sort(); }
try { cache.read_data = "VERT"; out["rna string"] = null; }
catch (e) { out["rna string"] = e.message.split(": ").slice(-1)[0]; }
out["rna string kept"] = Array.from(cache.read_data).sort();
return out;
"#;

fn stock_blender() -> PathBuf {
    support::stock_blender().unwrap_or_else(|| {
        panic!(
            "stock Blender not found (set BA_STOCK_BLENDER or install it at ~/opt/blender/blender)"
        )
    })
}

/// `ba` and `stock` have the same keys, strings and booleans, and numbers of equal value.
fn assert_same(at: &str, ba: &Value, stock: &Value) {
    match (ba, stock) {
        (Value::Object(a), Value::Object(b)) => {
            assert_eq!(
                a.keys().collect::<Vec<_>>(),
                b.keys().collect::<Vec<_>>(),
                "{at}"
            );
            for (k, v) in a {
                assert_same(&format!("{at}.{k}"), v, &b[k]);
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(a.len(), b.len(), "{at}: {ba} vs stock {stock}");
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                assert_same(&format!("{at}[{i}]"), x, y);
            }
        }
        (Value::Number(a), Value::Number(b)) => {
            assert_eq!(a.as_f64(), b.as_f64(), "{at}: ba {a} vs stock {b}")
        }
        _ => assert_eq!(ba, stock, "{at}"),
    }
}

#[test]
fn enum_flag_properties_take_item_lists_as_stock_takes_sets() {
    let dir = std::env::temp_dir().join(format!("ba_enum_flag_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("stock.py");
    std::fs::write(&script, format!("FLAGS = {:?}\n{STOCK_PY}", FLAGS)).unwrap();
    let out = Command::new(stock_blender())
        .args([
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "--python",
        ])
        .arg(&script)
        .output()
        .expect("run stock Blender");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stock Blender failed: {text}");
    let stock: Value = text
        .lines()
        .find_map(|l| l.strip_prefix("STOCK "))
        .map(|line| serde_json::from_str(line).unwrap())
        .unwrap_or_else(|| panic!("no result from stock Blender: {text}"));

    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-enum-flag");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let code = format!("const FLAGS = {FLAGS};\n{BA_JS}");
    let ba = handlers
        .dispatch(
            "script.run",
            &json!({"code": code}),
            &eng,
            &mut state,
            &mut cfg,
            &specs,
        )
        .unwrap_or_else(|e| panic!("script.run failed: {e:?}"))["result"]
        .clone();

    assert_same("", &ba, &stock);
    // The cases do what they test: the axes differ, an empty set moves nothing, MATERIAL keeps
    // more of the grid, and unknown names fail.
    assert_ne!(stock["align X"], stock["align X,Z"], "{stock}");
    assert_ne!(
        stock["delimit NORMAL"], stock["delimit NORMAL,MATERIAL"],
        "{stock}"
    );
    assert!(
        stock["operator unknown"]
            .as_str()
            .is_some_and(|m| m.contains("'NOPE' not found in")),
        "{stock}"
    );
    assert_eq!(stock["snap read"], json!(["EDGE", "VERTEX"]), "{stock}");
    assert_eq!(
        stock["read_data VERT,POLY"],
        json!(["POLY", "VERT"]),
        "{stock}"
    );
    assert_eq!(stock["read_data "], json!([]), "{stock}");
    assert_eq!(
        stock["operator string"],
        json!("MESH_OT_dissolve_limited.delimit expected a set, not a str"),
        "{stock}"
    );
    assert_eq!(
        stock["rna string"],
        json!("MeshSequenceCacheModifier.read_data expected a set, not a str"),
        "{stock}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
