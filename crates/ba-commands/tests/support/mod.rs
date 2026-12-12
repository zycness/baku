//! Shared helpers for the ba-commands integration tests.
//!
//! Keys are written through the bpy binding inside `script.run`, the way `ba guide`'s bulk
//! path does it, so the tests that need animation build it the way an agent would.

// Each test crate compiles this module and uses part of it.
#![allow(dead_code)]

use serde_json::{Value, json};
use std::path::PathBuf;

/// `script.run` params that put two keys on `object`'s `data_path[index]`: create the action
/// when the object has none, add the points, write them in one `foreach_set`, set the
/// interpolation, then update the curve once.
pub fn key_two_interp(
    object: &str,
    data_path: &str,
    index: i64,
    keys: [(f64, f64); 2],
    interpolation: &str,
) -> Value {
    let [(f1, v1), (f2, v2)] = keys;
    json!({"code": format!(
        "const ob = D.objects.get('{object}')\n\
         ob.animation_data_create()\n\
         if (!ob.animation_data.action) ob.animation_data.action = D.actions.new('{object}Anim')\n\
         const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, '{data_path}', {{index: {index}}})\n\
         fc.keyframe_points.add(2)\n\
         fc.keyframe_points.foreach_set('co', new Float32Array([{f1}, {v1}, {f2}, {v2}]))\n\
         for (const k of fc.keyframe_points) k.interpolation = '{interpolation}'\n\
         fc.update()"
    )})
}

/// [`key_two_interp`] with LINEAR interpolation.
pub fn key_two(object: &str, data_path: &str, index: i64, keys: [(f64, f64); 2]) -> Value {
    key_two_interp(object, data_path, index, keys, "LINEAR")
}

/// Stock Blender for the tests that compare against it: `BA_STOCK_BLENDER`, else
/// `~/opt/blender/blender` (`blender.exe` on Windows). None when it is not installed.
pub fn stock_blender() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("BA_STOCK_BLENDER") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let exe = if cfg!(windows) {
        "blender.exe"
    } else {
        "blender"
    };
    let path = ba_protocol::platform::home_dir()?
        .join("opt")
        .join("blender")
        .join(exe);
    path.is_file().then_some(path)
}
