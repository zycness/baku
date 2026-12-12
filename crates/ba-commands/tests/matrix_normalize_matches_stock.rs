//! Matrix.normalize() and Matrix.normalized() match stock Blender 5.3's mathutils on 3x3 and 4x4
//! matrices (scaled, sheared, a zero column, a translation, a non-trivial bottom row): normalize
//! works in place and returns nothing, normalized returns what normalize makes of a copy, and a
//! 2x2 throws stock's ValueError text, unchanged. (Stock raises that ValueError as the context of
//! a SystemError: its C function sets the error and returns None; the error a program can act on
//! is the ValueError, which ba throws as an Error.) GPU-free; needs stock Blender
//! (BA_STOCK_BLENDER, default ~/opt/blender/blender).

#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;

/// The matrices, as rows: the same literal in Python and JavaScript.
const CASES: &str = r#"{
  "m3_scaled": [[2, 0, 0], [0, 3, 0], [0, 0, 0.5]],
  "m3_sheared": [[1, 0.5, 0.25], [0.3, 2, 0.1], [0.2, -0.4, 1.5]],
  "m3_zero_col": [[0, 1, 0], [0, 2, 0], [0, 0, 3]],
  "m4_translated": [[2, 0.5, 0, 3], [0, 3, 0.2, -1], [0.1, 0, 0.5, 2], [0, 0, 0, 1]],
  "m4_sheared_w": [[1, 0.7, 0.1, 4], [0.2, 1.3, -0.6, 5], [0.4, 0, 2.2, 6], [0.5, 0.25, 0.125, 2]]
}"#;

const STOCK_PY: &str = r#"
import json
from mathutils import Matrix
cases = json.loads(CASES)
out = {}
for name, rows in cases.items():
    m = Matrix(rows)
    a = m.copy()
    r = a.normalize()
    out[name] = {"normalize": [list(row) for row in a], "returns": r is None,
                 "normalized": [list(row) for row in m.normalized()], "source": [list(row) for row in m]}
for meth in ("normalize", "normalized"):
    m = Matrix(((1, 2), (3, 4)))
    try:
        getattr(m, meth)()
        out["m2." + meth] = {"error": None}
    except SystemError as e:
        cause = e.__context__
        out["m2." + meth] = {"error": type(cause).__name__, "message": str(cause), "after": [list(row) for row in m]}
print("STOCK " + json.dumps(out))
"#;

const BA_JS: &str = r#"
const out = {};
for (const [name, rows] of Object.entries(CASES)) {
  const m = Matrix(rows);
  const a = m.copy();
  const r = a.normalize();
  out[name] = {normalize: a.toArray(), returns: r === undefined, normalized: m.normalized().toArray(), source: m.toArray()};
}
for (const meth of ["normalize", "normalized"]) {
  const m = Matrix([[1, 2], [3, 4]]);
  try {
    m[meth]();
    out["m2." + meth] = {error: null};
  } catch (e) {
    out["m2." + meth] = {error: e.name === "Error" ? "ValueError" : e.name, message: e.message, after: m.toArray()};
  }
}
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
fn matrix_normalize_matches_stock() {
    let dir = std::env::temp_dir().join(format!("ba_matrix_normalize_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("stock.py");
    std::fs::write(&script, format!("CASES = {:?}\n{STOCK_PY}", CASES)).unwrap();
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
    let mut state = SessionState::new("teartest-matrix-normalize");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let code = format!("const CASES = {CASES};\n{BA_JS}");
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

    // Both sides store float32, so every number is the same double.
    assert_same("", &ba, &stock);
    assert_eq!(stock["m2.normalize"]["error"], "ValueError", "{stock}");
    let _ = std::fs::remove_dir_all(&dir);
}
