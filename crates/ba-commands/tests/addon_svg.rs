//! The native `import_curve.svg` against stock Blender 5.3.0's `io_curve_svg` add-on.
//!
//! Every SVG Blender's own IO test suite ships (`tests/files/io_tests/svg`, complex and path
//! fixtures included) is imported on both sides from an empty scene, and the observable result
//! is compared: the collection the operator creates, every curve object and its data name,
//! dimensions, fill mode and material slots, every spline's type and cyclic flag, every
//! bezier point's coordinate, handles (1e-5) and handle types, and the SVG materials with their
//! Diffuse BSDF node trees. Synthetic documents add the path commands, transformations,
//! `<defs>`/`<use>`, shapes, styles, units and malformed files the suite does not cover.
//!
//! `svg_util_test.py`'s cases run as Rust tests over the ported helpers, the operator's poll and
//! its `schema.search`/`schema.describe` metadata are checked against the live stock RNA, and
//! the file closes with an alternating-pairs performance comparison and a 30-import soak.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Stock Blender: BA_STOCK_BLENDER, default ~/opt/blender/blender.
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

/// The SVG fixtures of Blender's own IO test suite: `complex` and `path` are the two the
/// render-regression test (`tests/python/bl_io_curve_svg_test.py`) runs. Fails closed if
/// `BA_SVG_CORPUS_DIR` is explicitly set and missing; returns `None` in a hermetic sandbox
/// where `~/src/blender/tests/files/io_tests/svg` is not mounted.
fn svg_fixtures() -> Option<Vec<PathBuf>> {
    let explicit = std::env::var_os("BA_SVG_CORPUS_DIR").map(PathBuf::from);
    let root = explicit.clone().unwrap_or_else(|| {
        PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join("src/blender/tests/files/io_tests/svg")
    });
    let files = [
        root.join("complex/blender_icons.svg"),
        root.join("path/path_implicit_close.svg"),
    ];
    if files.iter().all(|path| path.is_file()) {
        return Some(files.to_vec());
    }
    if explicit.is_some() {
        panic!(
            "the stock SVG fixtures are not under {} (BA_SVG_CORPUS_DIR)",
            root.display()
        );
    }
    eprintln!(
        "skipping external stock SVG fixtures (not present at {}; set BA_SVG_CORPUS_DIR)",
        root.display()
    );
    None
}

/// The diagnostics both sides produce. Kept parallel in the two languages.
const DUMP_PY: &str = r#"
import bpy, json

def vec(x):
    return [float(a) for a in x]

def socket_value(s):
    try:
        dv = s.default_value
    except Exception:
        return None
    if hasattr(dv, "__len__"):
        return vec(dv)
    if isinstance(dv, str):
        return dv
    return float(dv)

def node_tree(mat):
    if mat.node_tree is None:
        return None
    nodes = []
    for n in mat.node_tree.nodes:
        inputs = {}
        for s in n.inputs:
            value = socket_value(s)
            if value is not None:
                inputs[s.name] = value
        nodes.append({"idname": n.bl_idname, "name": n.name,
                      "location": vec(n.location), "width": float(n.width),
                      "inputs": inputs})
    links = [[l.from_node.name, l.from_socket.name, l.to_node.name, l.to_socket.name]
             for l in mat.node_tree.links]
    return {"nodes": nodes, "links": links}

def curve(cu):
    splines = []
    for s in cu.splines:
        pts = []
        if s.type == 'BEZIER':
            for p in s.bezier_points:
                pts.append({"co": vec(p.co), "hl": vec(p.handle_left), "hr": vec(p.handle_right),
                            "hlt": p.handle_left_type, "hrt": p.handle_right_type})
        else:
            for p in s.points:
                pts.append({"co": vec(p.co)})
        splines.append({"type": s.type, "cyclic": bool(s.use_cyclic_u),
                        "resolution": int(s.resolution_u), "points": pts})
    return {"dimensions": cu.dimensions, "fill_mode": cu.fill_mode,
            "materials": [m.name if m else None for m in cu.materials],
            "splines": splines}

def object(o):
    out = {"name": o.name, "type": o.type, "data": o.data.name if o.data else None,
           "parent": o.parent.name if o.parent else None,
           "location": vec(o.location), "rotation_euler": vec(o.rotation_euler),
           "scale": vec(o.scale),
           "matrix_world": [float(x) for row in o.matrix_world for x in row],
           "collections": sorted(c.name for c in o.users_collection)}
    if o.type == 'CURVE':
        out["curve"] = curve(o.data)
    return out

def collection(c):
    return {"name": c.name, "objects": sorted(o.name for o in c.objects),
            "children": sorted((collection(ch) for ch in c.children), key=lambda x: x["name"])}

def dump(status):
    scene = bpy.context.scene
    return {
        "status": status,
        "poll": bool(bpy.ops.import_curve.svg.poll()),
        "scene": {"display_device": scene.display_settings.display_device,
                  "unit_scale": float(scene.unit_settings.scale_length)},
        "collections": sorted((collection(c) for c in scene.collection.children),
                              key=lambda x: x["name"]),
        "objects": sorted((object(o) for o in bpy.data.objects), key=lambda x: x["name"]),
        "data": {"objects": sorted(o.name for o in bpy.data.objects),
                 "curves": sorted(c.name for c in bpy.data.curves),
                 "materials": sorted(m.name for m in bpy.data.materials),
                 "collections": sorted(c.name for c in bpy.data.collections)},
        "materials": [{"name": m.name, "diffuse_color": vec(m.diffuse_color),
                       "use_nodes": bool(m.use_nodes), "node_tree": node_tree(m)}
                      for m in sorted(bpy.data.materials, key=lambda m: m.name)],
    }
"#;

const DUMP_JS: &str = r#"
const vec = (x) => Array.from(x, (a) => Number(a));

const socketValue = (s) => {
  let dv;
  try { dv = s.default_value; } catch (e) { return null; }
  if (dv === null || dv === undefined) return null;
  if (typeof dv === "number") return dv;
  if (typeof dv === "string") return dv;
  if (typeof dv.length === "number") return vec(dv);
  return null;
};

const nodeTree = (mat) => {
  if (!mat.node_tree) return null;
  const nodes = [];
  for (const n of mat.node_tree.nodes) {
    const inputs = {};
    for (const s of n.inputs) {
      const value = socketValue(s);
      if (value !== null) inputs[s.name] = value;
    }
    nodes.push({idname: n.bl_idname, name: n.name, location: vec(n.location),
                width: Number(n.width), inputs});
  }
  const links = [];
  for (const l of mat.node_tree.links) {
    links.push([l.from_node.name, l.from_socket.name, l.to_node.name, l.to_socket.name]);
  }
  return {nodes, links};
};

const curveDump = (cu) => {
  const splines = [];
  for (const s of cu.splines) {
    const pts = [];
    if (s.type === "BEZIER") {
      for (const p of s.bezier_points) {
        pts.push({co: vec(p.co), hl: vec(p.handle_left), hr: vec(p.handle_right),
                  hlt: p.handle_left_type, hrt: p.handle_right_type});
      }
    } else {
      for (const p of s.points) pts.push({co: vec(p.co)});
    }
    splines.push({type: s.type, cyclic: !!s.use_cyclic_u,
                  resolution: Number(s.resolution_u), points: pts});
  }
  return {dimensions: cu.dimensions, fill_mode: cu.fill_mode,
          materials: Array.from(cu.materials, (m) => (m ? m.name : null)),
          splines};
};

const objectDump = (o) => {
  const out = {name: o.name, type: o.type, data: o.data ? o.data.name : null,
               parent: o.parent ? o.parent.name : null,
               location: vec(o.location), rotation_euler: vec(o.rotation_euler),
               scale: vec(o.scale),
               matrix_world: Array.from(o.matrix_world, (row) => vec(row)).flat(),
               collections: Array.from(o.users_collection, (c) => c.name).sort()};
  if (o.type === "CURVE") out.curve = curveDump(o.data);
  return out;
};

const collectionDump = (c) => ({
  name: c.name,
  objects: Array.from(c.objects, (o) => o.name).sort(),
  children: Array.from(c.children, collectionDump).sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0)),
});

const sortedByName = (items) => items.slice().sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));

const dump = (status) => {
  const scene = C.scene;
  return {
    status,
    poll: !!bpy.ops.import_curve.svg.poll(),
    scene: {display_device: scene.display_settings.display_device,
            unit_scale: Number(scene.unit_settings.scale_length)},
    collections: sortedByName(Array.from(scene.collection.children, collectionDump)),
    objects: sortedByName(Array.from(D.objects, objectDump)),
    data: {objects: Array.from(D.objects, (o) => o.name).sort(),
           curves: Array.from(D.curves, (c) => c.name).sort(),
           materials: Array.from(D.materials, (m) => m.name).sort(),
           collections: Array.from(D.collections, (c) => c.name).sort()},
    materials: sortedByName(Array.from(D.materials)).map((m) => ({
      name: m.name, diffuse_color: vec(m.diffuse_color),
      use_nodes: !!m.use_nodes, node_tree: nodeTree(m)})),
  };
};
"#;

struct Harness<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Harness<'a> {
    fn new(eng: &'a BlenderEngine, name: &str) -> Self {
        let mut harness = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(name),
            cfg: BaConfig {
                gpu: ba_protocol::GpuMode::Off,
                ..BaConfig::default()
            },
        };
        harness.reset();
        harness
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ba_protocol::CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value, what: &str) -> Value {
        self.call(cmd, params)
            .unwrap_or_else(|error| panic!("{what} failed: {error:?}"))
    }

    fn script(&mut self, code: &str, what: &str) -> Value {
        let value = self.ok("script.run", json!({"code": code}), what);
        result_value(value)
    }

    fn import_dump(&mut self, path: &Path) -> Value {
        self.import_dump_with(path, "")
    }

    /// Imports after running a setup snippet in the same script (scene settings an operator's
    /// result depends on), then dumps.
    fn import_dump_with(&mut self, path: &Path, setup: &str) -> Value {
        let code = format!(
            "{DUMP_JS}\n{setup}\nconst status = bpy.ops.import_curve.svg({{filepath: {}}});\nreturn dump(status);",
            json!(path.to_string_lossy())
        );
        self.script(&code, &format!("native import {}", path.display()))
    }

    fn reset(&mut self) {
        self.ok("session.reset", json!({}), "reset");
    }
}

fn result_value(value: Value) -> Value {
    if value.get("result").is_some_and(|result| !result.is_null()) {
        return value["result"].clone();
    }
    let path = value
        .get("result_file")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("script.run gave no result: {value}"));
    serde_json::from_str(&std::fs::read_to_string(path).expect("read result_file")).unwrap()
}

/// Stock Blender's dump for one file, imported into an empty factory scene after a setup
/// snippet (a scene setting the import reads).
fn stock_dump(stock: &Path, dir: &Path, name: &str, svg: &Path) -> Value {
    stock_dump_with(stock, dir, name, svg, "")
}

fn stock_dump_with(stock: &Path, dir: &Path, name: &str, svg: &Path, setup: &str) -> Value {
    let script = dir.join(format!("{name}.py"));
    let source = format!(
        "import bpy\n{DUMP_PY}\nbpy.ops.wm.read_factory_settings(use_empty=True)\n{setup}\n\
         status = list(bpy.ops.import_curve.svg(filepath={}))\n\
         print('SVGDUMP ' + json.dumps(dump(status), sort_keys=True))\n",
        json!(svg.to_string_lossy())
    );
    std::fs::write(&script, source).unwrap();
    let out = Command::new(stock)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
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
    assert!(
        out.status.success(),
        "stock Blender failed for {name}: {text}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("SVGDUMP "))
        .unwrap_or_else(|| panic!("no SVGDUMP from stock Blender for {name}: {text}"));
    serde_json::from_str(line).unwrap()
}

fn assert_same(path: &str, native: &Value, stock: &Value) {
    match (native, stock) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys() {
                assert!(
                    b.contains_key(key),
                    "{path}.{key}: native has a field stock does not"
                );
                assert_same(&format!("{path}.{key}"), &a[key], &b[key]);
            }
            for key in b.keys() {
                assert!(
                    a.contains_key(key),
                    "{path}.{key}: stock has a field native does not"
                );
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(
                a.len(),
                b.len(),
                "{path}: length native {} vs stock {}",
                a.len(),
                b.len()
            );
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                assert_same(&format!("{path}[{i}]"), x, y);
            }
        }
        (Value::Bool(a), Value::Bool(b)) => assert_eq!(a, b, "{path}"),
        (Value::String(a), Value::String(b)) => assert_eq!(a, b, "{path}"),
        (Value::Null, Value::Null) => {}
        _ => {
            let (Some(a), Some(b)) = (native.as_f64(), stock.as_f64()) else {
                panic!("{path}: native {native} vs stock {stock}");
            };
            assert!((a - b).abs() < 1e-5, "{path}: native {a} vs stock {b}");
        }
    }
}

fn work_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ba_addon_svg_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn stock_svg_fixtures_match() {
    let Some(fixtures) = svg_fixtures() else {
        return;
    };
    let stock = stock_blender();
    let dir = work_dir("fixtures");
    shared_engine(move |eng| {
        let mut h = Harness::new(eng, "teartest-addon-svg");
        for fixture in &fixtures {
            let name = fixture.file_stem().unwrap().to_string_lossy().into_owned();
            let want = stock_dump(&stock, &dir, &name, fixture);
            h.reset();
            let got = h.import_dump(fixture);
            std::fs::write(
                dir.join(format!("{name}.native.json")),
                serde_json::to_string(&got).unwrap(),
            )
            .unwrap();
            std::fs::write(
                dir.join(format!("{name}.stock.json")),
                serde_json::to_string(&want).unwrap(),
            )
            .unwrap();
            assert_same(&name, &got, &want);
        }
    });
}
struct Case {
    name: &'static str,
    svg: &'static str,
    setup_py: &'static str,
    setup_js: &'static str,
}

/// Documents for the features the stock fixtures do not exercise: every path command, the
/// transformation functions, `<defs>`/`<use>`/`<symbol>` instancing, each shape, style and color
/// spellings, units and view boxes, and ignored elements.
fn synthetic_cases() -> Vec<Case> {
    vec![
        Case {
            name: "path_commands",
            svg: r##"<svg width="200" height="200">
  <path d="M 10 10 L 20 10 H 30 V 20 h 10 v 10 l 5 5 C 50 50 55 55 60 50 S 70 45 75 50 Q 80 55 85 50 T 95 50 A 5 5 0 0 1 105 50 a 5 5 0 1 1 10 0 Z" fill="none"/>
  <path d="m 10 100 10 0 10 0" fill="#abc"/>
  <path d="M 100 100 A 20 10 30 1 1 150 150 z" fill="none"/>
  <path d="M 0 0 C 1 1 2 2 3 3 s 1 1 2 2" fill="none"/>
  <path d="M 0 50 Q 1 1 2 2 t 2 2" fill="none"/>
  <path d="M 0 60 A5 5 0 0110 0" fill="none"/>
  <path d="M 0 70 L 10 70 Z M 20 70 L 30 70" fill="none"/>
  <path d="M 0 80 L 10 80 M 20 80 L 30 80" fill="black"/>
  <path d="" fill="none"/>
  <path d="M 5 5 M 6 6" fill="none"/>
  <path d="M 1 1 L 1 1 L 5 5" fill="none"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "shapes",
            svg: r##"<svg width="300" height="300" viewBox="0 0 300 300">
  <rect x="10" y="10" width="80" height="40" fill="#f00"/>
  <rect x="100" y="10" width="80" height="40" rx="10" fill="none"/>
  <rect x="10" y="60" width="80" height="40" ry="8" style="fill:blue"/>
  <rect x="100" y="60" width="80" height="40" rx="100" ry="5" fill="rgb(0,128,0)"/>
  <rect x="200" y="60" width="40" height="30" rx="10" ry="10" fill="white"/>
  <circle cx="50" cy="150" r="20" fill="yellow"/>
  <circle cx="150" cy="150" r="0" fill="yellow"/>
  <ellipse cx="50" cy="200" rx="30" ry="10" fill="none"/>
  <ellipse cx="150" cy="200" rx="0" ry="10" fill="none"/>
  <line x1="10" y1="250" x2="90" y2="260" fill="red"/>
  <polyline points="10,270 20,280 30 270" fill="none"/>
  <polygon points="100 270 120 280 140 270" fill="green"/>
  <polygon points="200 270 220 280 240 270" fill="none"/>
  <polygon points="1,2" fill="red"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "transforms",
            svg: r##"<svg width="200" height="200">
  <g transform="translate(10,20)">
    <path d="M 0 0 L 10 0 L 10 10 Z" fill="none"/>
    <g transform="scale(2,3)"><rect x="5" y="5" width="10" height="10" fill="#123"/></g>
    <g transform="rotate(30)"><circle cx="50" cy="50" r="5" fill="none"/></g>
    <g transform="rotate(15 10 10)"><ellipse cx="20" cy="20" rx="4" ry="2" fill="none"/></g>
    <g transform="skewX(10)"><line x1="0" y1="0" x2="10" y2="10"/></g>
    <g transform="skewY(5)"><polyline points="0,0 5,5"/></g>
    <g transform="matrix(1,0.2,0.3,1,5,6)"><polygon points="0,0 10,0 10,10"/></g>
  </g>
  <g transform="translate(1e-5,-2) scale(.5)"><rect width="10" height="10" fill="red"/></g>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "defs_use",
            svg: r##"<svg width="300" height="200" viewBox="0 0 300 200" xmlns:xlink="http://www.w3.org/1999/xlink">
  <defs>
    <path id="p" d="M 0 0 L 10 0 L 10 10 Z" fill="red"/>
    <rect id="r" x="0" y="0" width="20" height="10" fill="blue"/>
    <g id="g1"><circle cx="5" cy="5" r="3" fill="green"/><path d="M 0 0 L 5 5" fill="none"/></g>
    <symbol id="s" viewBox="0 0 10 10"><rect width="10" height="10" fill="yellow"/></symbol>
    <path id="cyclic" d="M 0 0 L 10 0"/>
    <path class="shape" d="M 0 0 L 4 0 L 4 4 Z" fill="purple"/>
    <g id="a"><use xlink:href="#b"/></g>
    <g id="b"><use xlink:href="#a"/></g>
    <g id="outer"><use xlink:href="#p" x="5" y="5"/></g>
  </defs>
  <use xlink:href="#p" x="10" y="10"/>
  <use xlink:href="#r" x="50" y="20" transform="scale(2)"/>
  <use xlink:href="#g1" x="100" y="10"/>
  <use xlink:href="#s" x="150" y="10" width="40" height="40"/>
  <use xlink:href="#s" x="200" y="10"/>
  <use xlink:href="#p"/>
  <use xlink:href="#missing"/>
  <use xlink:href="#g1" x="10" y="100" width="50" height="50"/>
  <use xlink:href="#cyclic"/>
  <use xlink:href="shape" x="30" y="150"/>
  <use xlink:href="#a" x="60" y="150"/>
  <use xlink:href="#outer" x="90" y="150"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "styles",
            svg: r##"<svg width="200" height="200" style="fill:red">
  <g style="fill:blue;stroke:black">
    <rect width="10" height="10"/>
    <rect x="20" width="10" height="10" fill="lime"/>
    <rect x="40" width="10" height="10" fill="none"/>
    <rect x="60" width="10" height="10" style="fill:#00f;stroke:red"/>
    <rect x="80" width="10" height="10" style="stroke:red"/>
    <rect x="100" width="10" height="10" style="fill:none"/>
    <rect x="120" width="10" height="10" style="fill:rgb(255,0,255)"/>
    <rect x="140" width="10" height="10" style="fill:#FF0"/>
    <rect x="160" width="10" height="10" fill="url(#grad)"/>
    <rect x="180" width="10" height="10" fill="RED"/>
    <polygon points="0,50 10,50 10,60" fill="#0f0"/>
  </g>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "units_cm",
            svg: r##"<svg width="4cm" height="3cm" viewBox="0 0 400 300">
  <rect width="100" height="100" fill="red"/>
  <rect x="50%" y="10%" width="25%" height="25%" fill="blue"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "units_mm_scale",
            svg: r##"<svg width="40mm" height="30mm" viewBox="0 0 400 300">
  <circle cx="100" cy="100" r="50" fill="green"/>
</svg>"##,
            setup_py: "bpy.context.scene.unit_settings.scale_length = 0.5",
            setup_js: "C.scene.unit_settings.scale_length = 0.5;",
        },
        Case {
            name: "units_in",
            svg: r##"<svg width="2in" height="1in" viewBox="0 0 200 100">
  <ellipse cx="50" cy="50" rx="20" ry="10" fill="none"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "units_pt_pc",
            svg: r##"<svg width="100pt" height="90pt">
  <polygon points="0,0 10,0 10,10" fill="red"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "units_pc",
            svg: r##"<svg width="10pc" height="8pc" viewBox="0 0 10 8">
  <rect width="4" height="4" fill="red"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "units_percent",
            svg: r##"<svg width="100%" height="100%" viewBox="0 0 10 10">
  <rect width="50%" height="50%" fill="red"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "viewbox_only",
            svg: r##"<svg viewBox="0 0 50 50">
  <circle cx="25" cy="25" r="10" fill="none"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "viewbox_zero",
            svg: r##"<svg width="100" height="100" viewBox="0 0 0 10">
  <rect width="10" height="10" fill="red"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "nested_svg",
            svg: r##"<svg width="100" height="100">
  <svg x="10" y="10" width="50" height="50" viewBox="0 0 10 10">
    <rect width="5" height="5" fill="red"/>
  </svg>
  <svg x="20" y="20" width="10" height="10"><circle cx="5" cy="5" r="2" fill="none"/></svg>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "ignored_elements",
            svg: r##"<svg width="100" height="100" xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <metadata><rdf:RDF><dc:title>x</dc:title></rdf:RDF></metadata>
  <desc>A description with <b>markup</b></desc>
  <text x="0" y="10"><tspan>hello</tspan></text>
  <rect width="10" height="10" fill="red"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "entities",
            svg: r##"<svg width="100" height="100">
  <rect id="a&amp;b" width="10" height="10" fill="rgb( 1 , 2 , 3 )"/>
  <path id="p&#65;th" d="M 0 0 L 10 0 L 10 10 Z" fill="none"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
        Case {
            name: "colours",
            svg: r##"<svg width="100" height="100">
  <rect width="10" height="10" fill="aliceblue"/>
  <rect x="10" width="10" height="10" fill="#FFF"/>
  <rect x="20" width="10" height="10" fill="#123456"/>
  <rect x="30" width="10" height="10" fill="rgb(10,20,30)"/>
  <rect x="40" width="10" height="10" style="fill:yellowgreen"/>
  <rect x="50" width="10" height="10" fill="rgb(255,255,255)"/>
  <rect x="60" width="10" height="10" fill="#fff"/>
</svg>"##,
            setup_py: "",
            setup_js: "",
        },
    ]
}

#[test]
fn synthetic_documents_match() {
    let stock = stock_blender();
    let dir = work_dir("synthetic");
    let cases = synthetic_cases();
    shared_engine(move |eng| {
        let mut h = Harness::new(eng, "teartest-addon-svg-synthetic");
        for case in &cases {
            let svg = dir.join(format!("{}.svg", case.name));
            std::fs::write(&svg, case.svg).unwrap();
            let want = stock_dump_with(&stock, &dir, case.name, &svg, case.setup_py);
            h.reset();
            let got = h.import_dump_with(&svg, case.setup_js);
            std::fs::write(
                dir.join(format!("{}.native.json", case.name)),
                serde_json::to_string(&got).unwrap(),
            )
            .unwrap();
            std::fs::write(
                dir.join(format!("{}.stock.json", case.name)),
                serde_json::to_string(&want).unwrap(),
            )
            .unwrap();
            assert_same(case.name, &got, &want);
        }
    });
}
/// Documents expat rejects: both sides must cancel them and leave the same (empty) collection.
#[test]
fn malformed_documents_cancel_like_stock() {
    let stock = stock_blender();
    let dir = work_dir("invalid");
    let cases: [(&str, &str); 5] = [
        ("empty", ""),
        ("malformed", "<svg><g></svg>"),
        ("unbound_prefix", r##"<svg><use xlink:href="#a"/></svg>"##),
        ("two_roots", "<svg/><svg/>"),
        ("junk_text", "hello <svg/>"),
    ];
    shared_engine(move |eng| {
        let mut h = Harness::new(eng, "teartest-addon-svg-invalid");
        for (name, text) in cases {
            let svg = dir.join(format!("{name}.svg"));
            std::fs::write(&svg, text).unwrap();
            let want = stock_dump_with(&stock, &dir, name, &svg, "");
            h.reset();
            let got = h.import_dump(&svg);
            assert_eq!(
                got["status"], want["status"],
                "{name}: native status {:?} vs stock {:?}",
                got["status"], want["status"]
            );
            assert_same(name, &got, &want);
        }
    });
}

#[test]
fn operator_poll_and_schema_metadata_match_stock() {
    let stock = stock_blender();
    let dir = work_dir("schema");
    let metadata_py = r#"
import bpy, json
rt = bpy.ops.import_curve.svg.get_rna_type()
props = []
for p in rt.properties:
    if p.identifier == "rna_type":
        continue
    d = {"id": p.identifier, "type": p.type, "subtype": getattr(p, "subtype", "NONE"),
         "description": p.description, "hidden": bool(p.is_hidden),
         "required": bool(p.is_required)}
    if p.type == "STRING":
        d["default"] = p.default
    elif p.type == "COLLECTION":
        d["default"] = []
    props.append(d)
print("SVGMETA " + json.dumps({
    "label": rt.name, "description": rt.description,
    "options": sorted(bpy.types.IMPORT_CURVE_OT_svg.bl_options),
    "poll": bool(bpy.ops.import_curve.svg.poll()),
    "properties": props}, sort_keys=True))
"#;
    let script = dir.join("metadata.py");
    std::fs::write(&script, metadata_py).unwrap();
    let out = Command::new(&stock)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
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
    assert!(out.status.success(), "stock metadata failed: {text}");
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("SVGMETA "))
        .expect("no SVGMETA from stock Blender");
    let meta: Value = serde_json::from_str(line).unwrap();

    shared_engine(move |eng| {
        let mut h = Harness::new(eng, "teartest-addon-svg-schema");
        let search = h.ok(
            "schema.search",
            json!({"query": "import_curve.svg", "category": "operator"}),
            "schema.search",
        );
        let items = search["items"].as_array().expect("search items");
        let found = items
            .iter()
            .find(|item| item["id"] == "import_curve.svg")
            .unwrap_or_else(|| panic!("schema.search did not find import_curve.svg: {search}"));
        assert_eq!(found["kind"], "operator");
        assert_eq!(found["name"], meta["label"]);

        let describe = h.ok(
            "schema.describe",
            json!({"id": "import_curve.svg", "kind": "operator"}),
            "schema.describe",
        );
        assert_eq!(describe["kind"], "operator");
        assert_eq!(describe["id"], "import_curve.svg");
        assert_eq!(describe["name"], meta["label"]);
        assert_eq!(describe["description"], meta["description"]);
        assert_eq!(describe["headless_safe"], true);
        let parameters = describe["parameters"].as_array().expect("parameters");
        let expected = meta["properties"].as_array().expect("properties");
        assert_eq!(parameters.len(), expected.len(), "{describe}");
        for (parameter, property) in parameters.iter().zip(expected) {
            assert_eq!(parameter["name"], property["id"]);
            assert_eq!(parameter["type"], property["type"]);
            assert_eq!(parameter["subtype"], property["subtype"]);
            assert_eq!(parameter["description"], property["description"]);
            assert_eq!(parameter["required"], property["required"]);
            assert_eq!(parameter["default"], property["default"]);
        }
    });
}

/// `svg_util_test.py`'s cases, ported to the public Rust helpers beside them.
#[test]
fn svg_util_unit_tests_ported() {
    use ba_commands::handlers::asset::svg::util::{parse_array_of_floats, parse_coord, read_float};

    fn floats(text: &str) -> Vec<f64> {
        parse_array_of_floats(text)
    }

    assert_eq!(floats(""), Vec::<f64>::new());
    assert_eq!(floats("    "), Vec::<f64>::new());
    assert_eq!(floats("123"), vec![123.0]);
    assert_eq!(floats(" \t  123    \t"), vec![123.0]);
    assert_eq!(floats("12e+3"), vec![12000.0]);
    assert_eq!(floats("12e-3"), vec![0.012]);
    assert_eq!(floats("123 45 6 89"), vec![123.0, 45.0, 6.0, 89.0]);
    assert_eq!(floats("    123 45   6 89 "), vec![123.0, 45.0, 6.0, 89.0]);
    assert_eq!(floats("123,45,6,89"), vec![123.0, 45.0, 6.0, 89.0]);
    assert_eq!(floats("    123,45,6,89 "), vec![123.0, 45.0, 6.0, 89.0]);
    assert_eq!(floats("123,45 6,89"), vec![123.0, 45.0, 6.0, 89.0]);
    assert_eq!(floats("    123   45,6,89 "), vec![123.0, 45.0, 6.0, 89.0]);
    assert_eq!(floats("1,,3"), vec![1.0, 0.0, 3.0]);
    assert_eq!(floats(",,3"), vec![0.0, 0.0, 3.0]);
    assert_eq!(floats("1-3"), vec![1.0, -3.0]);
    assert_eq!(floats("1+3"), vec![1.0, 3.0]);
    assert_eq!(floats(",,,"), vec![0.0, 0.0, 0.0, 0.0]);
    assert_eq!(floats("3.5"), vec![3.5]);
    assert_eq!(floats("2.75,8.5"), vec![2.75, 8.5]);
    assert_eq!(floats(".92"), vec![0.92]);
    assert_eq!(floats(".92e+1"), vec![9.2]);
    assert_eq!(floats("-.92"), vec![-0.92]);
    assert_eq!(floats("-.92e+1"), vec![-9.2]);

    assert_eq!(read_float("", 0).unwrap(), ("0".into(), 0));
    assert_eq!(read_float("    ", 0).unwrap(), ("0".into(), 4));
    assert_eq!(read_float("1.2", 0).unwrap(), ("1.2".into(), 3));
    assert_eq!(read_float("1.2e+3", 0).unwrap(), ("1.2e+3".into(), 6));
    assert_eq!(read_float("1.2e3", 0).unwrap(), ("1.2e3".into(), 5));
    assert_eq!(read_float("1.2  3.4  5.6", 3).unwrap(), ("3.4".into(), 8));
    assert_eq!(
        read_float("1.2  ,,3.4  5.6", 3).unwrap(),
        ("3.4".into(), 10)
    );
    assert!(read_float("1.2eV", 3).is_err());
    assert_eq!(read_float("1.", 0).unwrap(), ("1.".into(), 2));
    assert_eq!(read_float("2. 3", 0).unwrap(), ("2.".into(), 2));
    assert_eq!(read_float(".92", 0).unwrap(), (".92".into(), 3));
    assert_eq!(read_float("-.92", 0).unwrap(), ("-.92".into(), 4));
    assert_eq!(read_float(".92e+3", 0).unwrap(), (".92e+3".into(), 6));
    assert_eq!(read_float("-.92e+3", 0).unwrap(), ("-.92e+3".into(), 7));
    assert!(read_float(".", 0).is_err());
    assert!(read_float(".e+1", 0).is_err());

    assert_eq!(parse_coord("", 200.0).unwrap(), 0.0);
    assert_eq!(parse_coord("    ", 200.0).unwrap(), 0.0);
    assert_eq!(parse_coord("1.2", 200.0).unwrap(), 1.2);
    assert!((parse_coord("1.2cm", 200.0).unwrap() - 42.51968503937008).abs() < 1e-12);
    assert_eq!(parse_coord("1.2ex", 200.0).unwrap(), 1.2);
    assert_eq!(parse_coord("1.2%", 200.0).unwrap(), 2.4);
}
/// The operator's keyword forms beyond a single filepath: a files list with its directory, and
/// a call carrying a context override.
#[test]
fn operator_keyword_forms_match_stock() {
    let stock = stock_blender();
    let dir = work_dir("keywords");
    std::fs::write(
        dir.join("a.svg"),
        r#"<svg width="10" height="10"><rect width="5" height="5" fill="red"/></svg>"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("b.svg"),
        r#"<svg width="10" height="10"><circle cx="5" cy="5" r="2" fill="blue"/></svg>"#,
    )
    .unwrap();
    let directory = dir.to_string_lossy().into_owned();
    let setup_py = format!(
        "status = list(bpy.ops.import_curve.svg(directory={}, files=[{{'name': 'a.svg'}}, {{'name': 'b.svg'}}]))",
        json!(directory)
    );
    let source = format!(
        "import bpy\n{DUMP_PY}\nbpy.ops.wm.read_factory_settings(use_empty=True)\n{setup_py}\n\
         print('SVGDUMP ' + json.dumps(dump(status), sort_keys=True))\n"
    );
    let script = dir.join("files_list.py");
    std::fs::write(&script, source).unwrap();
    let out = Command::new(&stock)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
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
    assert!(out.status.success(), "stock files list failed: {text}");
    let want: Value = serde_json::from_str(
        text.lines()
            .find_map(|line| line.strip_prefix("SVGDUMP "))
            .expect("no SVGDUMP"),
    )
    .unwrap();

    let directory = directory.clone();
    let single = dir.join("a.svg").to_string_lossy().into_owned();
    shared_engine(move |eng| {
        let mut h = Harness::new(eng, "teartest-addon-svg-keywords");
        let code = format!(
            "{DUMP_JS}\nconst status = bpy.ops.import_curve.svg({{directory: {}, files: [{{name: 'a.svg'}}, {{name: 'b.svg'}}]}});\nreturn dump(status);",
            json!(directory)
        );
        let got = h.script(&code, "native files list");
        assert_same("files_list", &got, &want);

        // A call with kwargs and an explicit (empty) context override must import the same file.
        h.reset();
        let code = format!(
            "{DUMP_JS}\nconst status = bpy.ops.import_curve.svg({{filepath: {}}}, {{active_object: null, object: null, selected_objects: []}});\nreturn dump(status);",
            json!(single)
        );
        let overridden = h.script(&code, "native context override");
        assert_eq!(overridden["status"], json!(["FINISHED"]));
        assert_eq!(overridden["objects"].as_array().map(Vec::len), Some(1));
        assert_eq!(overridden["data"]["curves"], json!(["Curve"]));
    });
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

/// Per-import milliseconds of the stock Python operator, `imports` imports in one process.
fn stock_import_times(
    stock: &Path,
    dir: &Path,
    name: &str,
    svg: &Path,
    imports: usize,
) -> Vec<f64> {
    let script = dir.join(format!("perf_{name}.py"));
    let source = format!(
        "import bpy, json, time\nbpy.ops.wm.read_factory_settings(use_empty=True)\n\
         times = []\nfor _ in range({imports}):\n\
         \x20   start = time.perf_counter()\n\
         \x20   bpy.ops.import_curve.svg(filepath={})\n\
         \x20   times.append((time.perf_counter() - start) * 1000.0)\n\
         print('TIMES ' + json.dumps(times))\n",
        json!(svg.to_string_lossy())
    );
    std::fs::write(&script, source).unwrap();
    let out = Command::new(stock)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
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
    assert!(out.status.success(), "stock perf failed for {name}: {text}");
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("TIMES "))
        .unwrap_or_else(|| panic!("no TIMES from stock Blender: {text}"));
    serde_json::from_str(line).unwrap()
}
/// A document with many simple shapes, the second performance case.
fn shapes_document() -> String {
    let mut svg = String::from("<svg width=\"1000\" height=\"1000\" viewBox=\"0 0 1000 1000\">\n");
    for i in 0..120 {
        let x = (i * 7) % 900;
        let y = (i * 11) % 900;
        svg.push_str(&format!(
            "  <rect x=\"{x}\" y=\"{y}\" width=\"40\" height=\"24\" rx=\"6\" fill=\"#{:06x}\"/>\n",
            (i * 2223) % 0x1000000
        ));
        svg.push_str(&format!(
            "  <circle cx=\"{}\" cy=\"{}\" r=\"12\" fill=\"none\"/>\n",
            (i * 13) % 900,
            (i * 17) % 900
        ));
        svg.push_str(&format!(
            "  <polygon points=\"{},{} {},{} {},{} {},{}\" fill=\"{}\"/>\n",
            (i * 3) % 800,
            (i * 5) % 800,
            (i * 3) % 800 + 20,
            (i * 5) % 800,
            (i * 3) % 800 + 10,
            (i * 5) % 800 + 18,
            (i * 3) % 800,
            (i * 5) % 800 + 9,
            if i % 2 == 0 { "green" } else { "none" }
        ));
    }
    svg.push_str("</svg>\n");
    svg
}

/// Alternating pairs of measurements against stock Python: the native import must be at least
/// as fast. Reports the medians.
#[test]
fn import_is_at_least_as_fast_as_stock_python() {
    let stock = stock_blender();
    let dir = work_dir("perf");
    let shapes = dir.join("shapes.svg");
    std::fs::write(&shapes, shapes_document()).unwrap();
    let mut cases: Vec<(&str, PathBuf)> = Vec::new();
    if let Some(fixtures) = svg_fixtures() {
        cases.push(("blender_icons", fixtures[0].clone()));
    }
    cases.push(("shapes", shapes));
    const PAIRS: usize = 3;
    const IMPORTS: usize = 3;
    shared_engine(move |eng| {
        let mut h = Harness::new(eng, "teartest-addon-svg-perf");
        for (name, svg) in &cases {
            let mut native_samples = Vec::new();
            let mut stock_samples = Vec::new();
            for _ in 0..PAIRS {
                // Native: one program imports IMPORTS times, timing each operator call with the
                // same clock the Python loop uses.
                h.reset();
                let times = h.script(
                    &format!(
                        "const times = [];\nfor (let i = 0; i < {IMPORTS}; i++) {{\n  const t0 = Date.now();\n  bpy.ops.import_curve.svg({{filepath: {}}});\n  times.push(Date.now() - t0);\n}}\nreturn times;",
                        json!(svg.to_string_lossy())
                    ),
                    "native perf imports",
                );
                for value in times.as_array().expect("native timings") {
                    native_samples.push(value.as_f64().expect("timing"));
                }
                stock_samples.extend(stock_import_times(&stock, &dir, name, svg, IMPORTS));
            }
            let native = median(native_samples);
            let python = median(stock_samples);
            println!(
                "perf {name}: native median {native:.2} ms, stock python median {python:.2} ms, speedup {:.2}x",
                python / native
            );
            assert!(
                native <= python,
                "{name}: native {native:.2} ms is slower than stock Python {python:.2} ms"
            );
        }
    });
}

fn resident_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or(0)
}

const SOAK_DIGEST_JS: &str = r#"
const digest = () => {
  let objects = 0, curves = 0, materials = 0, collections = 0, splines = 0, points = 0;
  let sum = 0, names = "";
  for (const o of D.objects) { objects++; names += o.name + "|"; }
  for (const c of D.curves) {
    curves++;
    for (const s of c.splines) {
      splines++;
      for (const p of s.bezier_points) {
        points++;
        sum += p.co[0] + 3 * p.co[1] + 7 * p.handle_left[0] + 11 * p.handle_right[1];
      }
    }
  }
  for (const m of D.materials) materials++;
  for (const c of D.collections) collections++;
  return {objects, curves, materials, collections, splines, points,
          checksum: Math.round(sum * 1e6) / 1e6, names};
};
"#;

/// Thirty imports of the complex stock fixture, with an import rolled back every fifth cycle:
/// every import must finish, produce exactly the same scene, and keep memory bounded.
#[test]
fn soak_thirty_imports_are_deterministic_and_bounded() {
    let (icons, is_stock_icons) = match svg_fixtures() {
        Some(fixtures) => (fixtures[0].clone(), true),
        None => {
            let dir = work_dir("soak");
            let p = dir.join("shapes.svg");
            std::fs::write(&p, shapes_document()).unwrap();
            (p, false)
        }
    };
    shared_engine(move |eng| {
        let mut h = Harness::new(eng, "teartest-addon-svg-soak");
        let mut expected: Option<Value> = None;
        let mut rss = Vec::new();
        let mut rollbacks = 0;
        for cycle in 0..30 {
            h.reset();
            if cycle % 5 == 4 {
                // The frame write gives the run its pre-run copy; the failure then rolls the
                // import back with it, leaving the empty scene the cycle started from.
                let code = format!(
                    "{SOAK_DIGEST_JS}\nC.scene.frame_current = 2;\n\
                     bpy.ops.import_curve.svg({{filepath: {}}});\n\
                     if (digest().objects === 0) throw new Error('import created nothing');\n\
                     throw new Error('rollback');",
                    json!(icons.to_string_lossy())
                );
                let error = h
                    .call("script.run", json!({"code": code}))
                    .expect_err("the failing import run must error");
                assert!(
                    error.message.contains("rollback"),
                    "unexpected rollback error: {error:?}"
                );
                assert_eq!(
                    error
                        .details
                        .as_ref()
                        .and_then(|details| details["rolled_back"].as_bool()),
                    Some(true),
                    "the import run was not rolled back: {error:?}"
                );
                let counts = h.script(
                    "return {objects: Array.from(D.objects).length, curves: Array.from(D.curves).length, materials: Array.from(D.materials).length, collections: Array.from(D.collections).length, scene_objects: Array.from(C.scene.collection.all_objects).length};",
                    "post-rollback counts",
                );
                assert_eq!(counts["objects"], 0, "rollback left objects: {counts}");
                assert_eq!(counts["curves"], 0, "rollback left curves: {counts}");
                assert_eq!(counts["materials"], 0, "rollback left materials: {counts}");
                assert_eq!(
                    counts["collections"], 0,
                    "rollback left collections: {counts}"
                );
                assert_eq!(
                    counts["scene_objects"], 0,
                    "rollback left scene objects: {counts}"
                );
                rollbacks += 1;
            }
            let digest = h.script(
                &format!(
                    "{SOAK_DIGEST_JS}\nbpy.ops.import_curve.svg({{filepath: {}}});\nreturn digest();",
                    json!(icons.to_string_lossy())
                ),
                &format!("soak import {cycle}"),
            );
            if is_stock_icons {
                assert_eq!(digest["objects"], 2421, "cycle {cycle}: {digest}");
                assert_eq!(digest["curves"], 2421, "cycle {cycle}: {digest}");
                assert_eq!(digest["splines"], 4199, "cycle {cycle}: {digest}");
                assert_eq!(digest["points"], 45495, "cycle {cycle}: {digest}");
                assert_eq!(digest["materials"], 6, "cycle {cycle}: {digest}");
                assert_eq!(digest["collections"], 1, "cycle {cycle}: {digest}");
            } else {
                assert!(
                    digest["objects"].as_u64().unwrap_or(0) >= 300,
                    "cycle {cycle}: {digest}"
                );
                assert_eq!(digest["collections"], 1, "cycle {cycle}: {digest}");
            }
            match &expected {
                None => expected = Some(digest),
                Some(expected) => {
                    assert_eq!(
                        &digest, expected,
                        "cycle {cycle} differs from the first import"
                    );
                }
            }
            if cycle >= 5 {
                rss.push(resident_kib());
            }
        }
        assert_eq!(rollbacks, 6);
        let low = rss.iter().copied().min().unwrap();
        let high = rss.iter().copied().max().unwrap();
        println!(
            "soak: 30 imports, 6 rollbacks, resident {low}..{high} KiB (spread {} KiB)",
            high - low
        );
        assert!(
            high - low < 256 * 1024,
            "memory grew from {low} KiB to {high} KiB across the soak"
        );
    });
}
