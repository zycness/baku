//! script.run: runs a confined JavaScript program (psychoscript) that calls ba commands.
//!
//! The actor thread, the only one that touches Blender, runs the program for its whole duration
//! (psychoscript's offload off), so its host functions are direct calls: ba calls go through the
//! same deprecated-name canonicalisation, validation and dispatch as a socket request, without
//! the socket, and the RNA binding (D, C: bpy's layer) reaches Blender data in place.
//! A ba-daemon built with --no-default-features leaves the VM out; the command then says so.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use serde_json::Value;
#[cfg(feature = "script")]
use serde_json::json;

/// Whether a nested command should reuse the running program's RNA handles.
pub(super) fn rna_active() -> bool {
    #[cfg(feature = "script")]
    {
        vm::on_session_thread()
    }
    #[cfg(not(feature = "script"))]
    {
        false
    }
}

/// The program's budget: timeout_ms, else config.default_timeout_ms. It bounds the run's own work,
/// its wall time less what its commands wait for GPU admission.
pub fn timeout_ms(params: &Value, config: &BaConfig) -> u64 {
    budget(params, config).0
}

/// The program's budget in ms and the setting it comes from (`timeout_ms` or
/// `config.default_timeout_ms`). Nothing else bounds a run: clients wait as long as it works.
pub fn budget(params: &Value, config: &BaConfig) -> (u64, &'static str) {
    match params.get("timeout_ms").and_then(Value::as_u64) {
        Some(ms) => (ms.max(1), "timeout_ms"),
        None => (
            config.default_timeout_ms.max(1),
            "config.default_timeout_ms",
        ),
    }
}

/// The cap on the program's reachable memory in MiB.
pub fn max_heap_mb(params: &Value) -> u64 {
    params
        .get("max_heap_mb")
        .and_then(Value::as_u64)
        .unwrap_or(1024)
        .max(1)
}

/// The cap on the JSON of the program's result in MiB.
pub fn max_result_mb(params: &Value) -> u64 {
    params
        .get("max_result_mb")
        .and_then(Value::as_u64)
        .unwrap_or(64)
        .max(1)
}

/// The cap on the objects the program holds live at once.
pub fn max_objects(params: &Value) -> u64 {
    engine_cap(params, "max_objects", 2_000_000)
}

/// The cap on the strings the program holds live at once.
pub fn max_strings(params: &Value) -> u64 {
    engine_cap(params, "max_strings", 4_000_000)
}

/// The cap on an array's length (and, times 8, an ArrayBuffer's bytes).
pub fn max_array_length(params: &Value) -> u64 {
    engine_cap(params, "max_array_length", 10_000_000)
}

/// One of the engine's count caps: the param, else the engine's default, within 1..=u32::MAX.
fn engine_cap(params: &Value, key: &str, default: u64) -> u64 {
    params
        .get(key)
        .and_then(Value::as_u64)
        .unwrap_or(default)
        .clamp(1, u64::from(u32::MAX))
}

/// The cap on the bytes of logs kept.
pub fn max_output_bytes(params: &Value) -> u64 {
    params
        .get("max_output_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(4 << 20)
        .max(1)
}

/// The most bytes of a run's compact JSON return value its result holds (~8k tokens); a larger
/// one is written to a file in the session's scratch dir instead.
pub const MAX_RESULT_BYTES: usize = 32 << 10;

/// The JavaScript every run carries, by module id: the builtin modules as compiled and the
/// program's first line ("<program>").
#[cfg(feature = "script")]
pub fn js_sources() -> Vec<(&'static str, String)> {
    vm::module_sources()
        .iter()
        .map(|(id, source)| (*id, source.clone()))
        .chain([("<program>", vm::STUB.to_string())])
        .collect()
}

/// Whether a script.run program is running on this thread: Blender's thread, by its confined VM.
/// A command that would start another VM here (session.open's run_scripts) must refuse: it would
/// replace the running program's state.
#[cfg(feature = "script")]
pub fn in_script() -> bool {
    vm::in_script()
}

#[cfg(not(feature = "script"))]
pub fn in_script() -> bool {
    false
}

/// session.open's run_scripts: every Text datablock Blender would register (use_module, the
/// Register flag) runs in the confined VM, in bpy.data.texts order, each atomic and with the
/// default runtime caps (no root, no module paths: nothing comes from the file but the source).
/// Returns the names run, in order. The first failure stops it, with that block's name in the
/// error and the blocks that did run in `details.scripts_ran`.
#[cfg(feature = "script")]
pub fn run_text_scripts(ctx: &mut CommandContext<'_>) -> Result<Vec<String>, CommandError> {
    let blocks = crate::handlers::texts::listing().map_err(|message| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("session.open: reading bpy.data.texts failed: {message}"),
        )
    })?;
    let mut ran: Vec<String> = Vec::new();
    for block in blocks.iter().filter(|block| block.use_module) {
        // Nothing comes from the file or the config: no root, no module paths, the default caps.
        let params = json!({"text": block.name, "atomic": true, "module_paths": []});
        if let Err(error) = handle_run(ctx, &params) {
            let mut details = error.details.clone().unwrap_or_else(|| json!({}));
            if let Value::Object(map) = &mut details {
                map.insert("text".into(), json!(block.name));
                map.insert("scripts_ran".into(), json!(ran));
            }
            return Err(CommandError {
                details: Some(details),
                ..error
            });
        }
        ran.push(block.name.clone());
    }
    Ok(ran)
}

/// Without the VM there is nothing to run a file's scripts with.
#[cfg(not(feature = "script"))]
pub fn run_text_scripts(_ctx: &mut CommandContext<'_>) -> Result<Vec<String>, CommandError> {
    Err(CommandError::new(
        ErrorCode::InvalidState,
        "session.open run_scripts needs script.run's confined VM, and this ba-daemon was built without it (--no-default-features)",
    )
    .with_hint("Rebuild ba-daemon with its default features to run a file's Psychoscript text blocks."))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("script.run", handle_run);
}

#[cfg(not(feature = "script"))]
pub fn handle_run(_ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    Err(CommandError::new(
        ErrorCode::InvalidState,
        "script.run is not built into this ba-daemon (built with --no-default-features)",
    )
    .with_hint("Rebuild ba-daemon with its default features to run scripts."))
}

#[cfg(feature = "script")]
pub fn handle_run(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    vm::run(ctx, params)
}

/// The source of a builtin module ("bpy", "mathutils", "bpy_extras.object_utils", "bl_ops"), which
/// the module loader hands the module system to compile: Baku's own code, larger than the 256 KiB a
/// module defaults to, so it is not precompiled under that default.
#[cfg(feature = "script")]
pub(crate) fn builtin_source(id: &str) -> Option<&'static str> {
    vm::builtin_source(id)
}

#[cfg(feature = "script")]
mod vm {
    use super::*;
    use crate::eval::Pending;
    use crate::handlers::script_modules::{self, Roots};
    use blender_sys::{app, rna};
    use psychoscript::{
        Args, DiagnosticKind, HostCtx, HostError, HostFunction, HostValue, LimitNames, Limits,
        Outcome, RunOutcome, Runtime, Suspender, TypedArray, TypedKind, Val,
    };
    use psychoscript_std::modules::{ModuleError, Modules, PreparedEntry};
    use serde_json::{Map, json};
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::{Duration, Instant};

    /// ba results nest deeper than the VM's default of 32 (scene graphs, node trees).
    const MAX_VALUE_DEPTH: usize = 128;
    /// How long to wait for the program when it is not ready (a timeout or slice wakes it).
    const CANCEL_POLL: Duration = Duration::from_millis(5);

    /// Canonical lowercase `category.name` form of an operator identifier (handling
    /// surrounding whitespace, mixed case and Blender's `CATEGORY_OT_name` form).
    pub(super) fn canonical_operator(raw: &str) -> String {
        let trimmed = raw.trim();
        if let Some((cat, name)) = trimmed.split_once("_OT_") {
            format!("{}.{}", cat.to_ascii_lowercase(), name.to_ascii_lowercase())
        } else {
            trimmed.to_ascii_lowercase()
        }
    }
    /// The builtin module "bpy", the JavaScript side of the RNA binding: one accessor prototype
    /// per RNA type, built from the type's description on first use, over the __rna host
    /// functions. Evaluated once per run by its first importer (the program's first line imports
    /// it), so its state (the wrapper cache, the D and C roots) is the run's.
    const BPY: &str = r#"
import { Vector as __Vector, Matrix as __Matrix, Euler as __Euler, Quaternion as __Quaternion, Color as __Color } from "mathutils";
import { bind as __blops_bind, has as __blops_has, poll as __blops_poll, call as __blops_call } from "bl_ops";
const __T = [];
const __VP = new Map();
const __CK = [];
const __CG = function (k) { const n = +k; const e = Number.isInteger(n) && n >= -2147483648 && n <= 2147483647 && String(n) === k ? __rna.at(this.__h, n) : __rna.key(this.__h, k); return e < 0 ? undefined : __wrap(e); };
const __CS = function (k, v) { if (/^[-]?\d+$/.test(String(k))) { __rna.cset(this.__h, Number(k), __unwrap(v)); return; } const e = new TypeError(this.__type + "['" + k + "'] = ...: collections are changed through their functions (new, link, remove, ...)"); e.code = "RNA_TYPE"; throw e; };
const __CD = function (k) { const e = new TypeError(this.__type + "['" + k + "']: del bpy_prop_collection[key]: not supported; collections are changed through their functions (remove, unlink, ...)"); e.code = "RNA_TYPE"; throw e; };
const __SG = function (k) { return __rna.pg(this.__h, k); };
function __near(a, b) { if (Math.abs(a.length - b.length) > 2) return false; let p = Array.from({ length: b.length + 1 }, (_, j) => j); for (let i = 1; i <= a.length; i++) { const q = [i]; for (let j = 1; j <= b.length; j++) q[j] = Math.min(p[j] + 1, q[j - 1] + 1, p[j - 1] + (a[i - 1] === b[j - 1] ? 0 : 1)); p = q; } return p[b.length] <= 2; }
/* A near-name is refused for ob.name = v only: ob['name'] = v always sets the ID property, as in bpy. */
const __SS = function (k, v, computed) {
  if (!computed && k.length > 3 && __rna.pg(this.__h, k) === undefined) { const m = this.__names.find((n) => __near(k, n)); if (m !== undefined) { const e = new TypeError("'" + this.__type + "' object has no attribute '" + k + "' (did you mean '" + m + "'? A new name this close to a property name is refused: it would silently become an ID property)"); e.code = "RNA_TYPE"; throw e; } }
  __rna.ps(this.__h, k, __unwrap(v));
};
/* delete ob['k'] is bpy's del ob['k']: a missing key raises pop's KeyError. */
const __SD = function (k) { if (__rna.pg(this.__h, k) === undefined) { const e = new Error("KeyError: '" + k + "'"); e.code = "RNA_TYPE"; throw e; } __rna.pdel(this.__h, k); return true; };
const __WC = new Map();
function __wrap(e) { if (e === null || e === undefined || e < 0) return null; const w = __WC.get(e); if (w !== undefined) return w; const t = e % 65536; const p = __proto(t); const c = __CK[t]; const o = __rna.hi(p, c ? __CG : __SG, c ? __CS : __SS, c ? __CD : __SD); Object.defineProperty(o, "__h", { value: e }); __WC.set(e, o); return o; }
/* One encoded handle is one JS object for the run: ob === D.objects.get(ob.name). A stale handle is a
   new epoch's new handle, so the cache never resurrects one. */
function __out(k, x) { return k === "p" ? __wrap(x) : k === "m" ? __Matrix(x) : k === "V" ? __Vector(x) : k === "u" ? __Euler(x) : k === "q" ? __Quaternion(x) : k === "k" ? __Color(x) : x; }
function __unwrap(v) { if (v !== null && typeof v === "object") { if (v.__h !== undefined && v.__o === undefined) return v; if (typeof v.toFlat === "function") return v.toFlat(); if (typeof v.toArray === "function") return v.toArray(); } return v; }
const __RAW = { Int32Array: 0, Int16Array: 1, Float64Array: 4, Float32Array: 5, Uint8Array: 6, Uint16Array: 7, BigInt64Array: 8, BigUint64Array: 9, Int8Array: 10 };
const __CTOR = { 0: Int32Array, 1: Int16Array, 4: Float64Array, 5: Float32Array, 6: Uint8Array, 7: Uint16Array, 8: BigInt64Array, 9: BigUint64Array, 10: Int8Array };
const __AK = new Map();
const __TI = new Map();
function __kind(a) { const n = a && a.constructor ? a.constructor.name : ""; const k = __RAW[n]; if (k === undefined) { throw new TypeError("foreach_get/foreach_set take a typed array (e.g. new Float32Array([...])) or a plain array, got " + (n || typeof a)); } return k; }
function __ta(a, k) { const t = new __CTOR[k](a.length); if (k === 8 || k === 9) { for (let i = 0; i < a.length; i++) { const v = a[i]; t[i] = typeof v === "bigint" ? v : BigInt(Math.trunc(Number(v))); } } else { for (let i = 0; i < a.length; i++) { t[i] = a[i]; } } return t; }
function __info(t) { let i = __TI.get(t); if (i === undefined) { i = JSON.parse(__rna.type(t)); __TI.set(t, i); } return i; }
function __rawkind(kind) { return kind === "f" ? 5 : kind === "i" ? 0 : kind === "b" ? 6 : -1; }
function __ckind(h, attr) { const key = "a" + (h % 65536) + ":" + attr; let k = __AK.get(key); if (k === undefined) { const ih = __rna.at(h, 0); k = -1; if (ih >= 0) { const d = __info(ih % 65536).props.find((x) => x[0] === attr); if (d !== undefined) { k = __rawkind(d[1]); } } if (k < 0) { throw new TypeError("foreach: '" + attr + "' is not a float, int or boolean array property"); } __AK.set(key, k); } return k; }
function __pkind(o, i) { const key = "p" + (o % 65536) + ":" + i; let k = __AK.get(key); if (k === undefined) { const d = __info(o % 65536).props[i]; k = d === undefined ? -1 : __rawkind(d[1]); if (k < 0) { throw new TypeError("foreach: property " + i + " is not a float, int or boolean array"); } __AK.set(key, k); } return k; }
const __SB = {
  get(k, d) { const v = __rna.pg(this.__h, String(k)); return v === undefined ? (d === undefined ? null : d) : v; },
  keys() { return JSON.parse(__rna.pk(this.__h)); },
  values() { return this.keys().map((k) => __rna.pg(this.__h, k)); },
  items() { return this.keys().map((k) => [k, __rna.pg(this.__h, k)]); },
  pop(k, d) { const v = __rna.pg(this.__h, String(k)); if (v === undefined) { if (d === undefined) { const e = new Error("KeyError: '" + k + "'"); e.code = "RNA_TYPE"; throw e; } return d; } __rna.pdel(this.__h, String(k)); return v; },
  keyframe_insert(data_path, index, frame) { if (index !== null && typeof index === "object") { frame = index.frame; index = index.index; } __rna.kf(this.__h, data_path, index === undefined ? -1 : index, frame === undefined ? null : frame); return true; },
  get id_data() { return __wrap(__rna.idd(this.__h)); },
  driver_add(data_path, index) { const r = __rna.drvadd(this.__h, data_path, index === undefined ? -1 : index); return Array.isArray(r) ? r.map(__wrap) : __wrap(r); },
  driver_remove(data_path, index) { return __rna.drvrem(this.__h, data_path, index === undefined ? -1 : index); },
  keyframe_delete(data_path, opts, frame) { let index = -1; if (opts !== undefined && opts !== null && typeof opts === "object") { index = opts.index === undefined ? -1 : opts.index; frame = opts.frame; } else if (typeof opts === "number") { index = opts; } return __rna.kfd(this.__h, data_path, index, frame === undefined ? null : frame); },
  id_properties_ui(key) { const h = this.__h; return { update(spec) { __rna.uiu(h, key, JSON.stringify(spec || {})); }, as_dict() { return JSON.parse(__rna.uig(h, key)); }, clear() { __rna.uic(h, key); } }; },
  is_property_set(prop_name) { return __rna.ipset(this.__h, prop_name); },
  is_property_overridable_library(property) { return __rna.ipovr(this.__h, property); },
  property_overridable_library_set(property, overridable) { return __rna.povrset(this.__h, property, !!overridable); },
  path_resolve(path, coerce) { const c = coerce === undefined ? true : !!coerce; const r = __rna.pr(this.__h, path, c); return r[0] ? __wrap(r[1]) : r[1]; },
  path_from_id(property) { return __rna.pfid(this.__h, property === undefined ? null : property); },
  toString() { return "<" + this.__type + ">"; },
};
function __ro(o) { for (const k of Object.keys(o)) { const d = Object.getOwnPropertyDescriptor(o, k); if (d && "value" in d) { const val = d.value; Object.defineProperty(o, k, { get() { return val; }, set() { throw new TypeError("cannot overwrite member '" + k + "'"); } }); } } return o; }
__ro(__SB);
const __VB = {
  toArray() { return __rna.get(this.__o, this.__i); },
  [Symbol.iterator]() { return this.toArray()[Symbol.iterator](); },
  toJSON() { return this.toArray(); },
  toString() { return "[" + this.toArray().join(", ") + "]"; },
};
[["x", 0], ["y", 1], ["z", 2], ["w", 3], ["r", 0], ["g", 1], ["b", 2], ["a", 3]].forEach(([k, n]) => { Object.defineProperty(__VB, k, { get() { return __rna.geti(this.__o, this.__i, n); }, set(v) { __rna.seti(this.__o, this.__i, n, v); } }); });
const __EORDERS = ["XYZ", "XZY", "YXZ", "YZX", "ZXY", "ZYX"];
function __vmath(p, len, sub, rmode) {
  const def = (name, fn) => Object.defineProperty(p, name, { configurable: true, value: fn });
  const write = function (self, v, count) { for (let i = 0; i < count; i++) { __rna.seti(self.__o, self.__i, i, v[i]); } };
  def("slice", function (a, b) { return this.toArray().slice(a, b); });
  def("map", function (f) { return this.toArray().map(f); });
  def("forEach", function (f) { this.toArray().forEach(f); });
  def("join", function (s) { return this.toArray().join(s); });
  def("indexOf", function (v) { return this.toArray().indexOf(v); });
  /* A live value is its mathutils type: the same repr, never a number, and a Vector's length is its magnitude. */
  const M = { v: __Vector, u: __Euler, q: __Quaternion, k: __Color }[sub];
  Object.defineProperty(p, "__mu", { value: M.prototype.__mu });
  def(Symbol.toPrimitive, M.prototype[Symbol.toPrimitive]);
  def("toString", function () { return (sub === "u" ? M(this.toArray(), this.order) : M(this.toArray())).toString(); });
  if (sub === "v") {
    const V = function (self) { return __Vector(self.toArray()); };
    def("copy", function () { return V(this); });
    def("add", function (o) { return V(this).add(o); });
    def("sub", function (o) { return V(this).sub(o); });
    def("mul", function (o) { return V(this).mul(o); });
    def("div", function (o) { return V(this).div(o); });
    def("neg", function () { return V(this).neg(); });
    def("dot", function (o) { return V(this).dot(o); });
    def("cross", function (o) { return V(this).cross(o); });
    def("normalized", function () { return V(this).normalized(); });
    def("normalize", function () { write(this, V(this).normalized(), len); return this; });
    def("lerp", function (o, t) { return V(this).lerp(o, t); });
    def("slerp", function (o, t) { return V(this).slerp(o, t); });
    def("angle", function (o, fallback) { return V(this).angle(o, fallback); });
    def("project", function (o) { return V(this).project(o); });
    def("reflect", function (o) { return V(this).reflect(o); });
    def("rotation_difference", function (o) { return V(this).rotation_difference(o); });
    def("to_track_quat", function (t, u) { return V(this).to_track_quat(t, u); });
    const magnitude = { configurable: true, get() { const a = this.toArray(); let s = 0; for (let i = 0; i < a.length; i++) { s += a[i] * a[i]; } return Math.fround(Math.sqrt(s)); } };
    Object.defineProperty(p, "magnitude", magnitude);
    Object.defineProperty(p, "length", magnitude);
    Object.defineProperty(p, "length_squared", { configurable: true, get() { const a = this.toArray(); let s = 0; for (let i = 0; i < a.length; i++) { s += a[i] * a[i]; } return Math.fround(s); } });
  }
  if (sub === "u") {
    def("copy", function () { return __Euler(this.toArray(), this.order); });
    /* bpy's Euler.order: the owner's rotation_mode while that is an Euler order (setting it sets the mode), else the Euler's own. */
    const mode = function (self) { const m = rmode < 0 ? undefined : __rna.get(self.__o, rmode); return __EORDERS.indexOf(m) >= 0 ? m : undefined; };
    Object.defineProperty(p, "order", { configurable: true, get() { return mode(this) || this.__u || "XYZ"; }, set(o) { if (typeof o !== "string") { throw new TypeError("euler.order: expected a string, got " + typeof o); } if (__EORDERS.indexOf(o) < 0) { throw new Error("euler.order: invalid euler order '" + o + "'"); } this.__u = o; const m = mode(this); if (m !== undefined && m !== o) { __rna.set(this.__o, rmode, o); } } });
    def("to_matrix", function () { return __Euler(this.toArray(), this.order).to_matrix(); });
    def("to_quaternion", function () { return __Euler(this.toArray(), this.order).to_quaternion(); });
    def("rotate", function (o) { const e = __Euler(this.toArray(), this.order); e.rotate(o); write(this, e, 3); return this; });
    def("rotate_axis", function (a, g) { const e = __Euler(this.toArray(), this.order); e.rotate_axis(a, g); write(this, e, 3); return this; });
  }
  if (sub === "q") {
    const Q = function (self) { return __Quaternion(self.toArray()); };
    [["w", 0], ["x", 1], ["y", 2], ["z", 3]].forEach(([k, n]) => Object.defineProperty(p, k, { configurable: true, get() { return __rna.geti(this.__o, this.__i, n); }, set(v) { __rna.seti(this.__o, this.__i, n, v); } }));
    def("copy", function () { return Q(this); });
    def("normalized", function () { return Q(this).normalized(); });
    def("normalize", function () { write(this, Q(this).normalized(), 4); return this; });
    def("conjugated", function () { return Q(this).conjugated(); });
    def("inverted", function () { return Q(this).inverted(); });
    def("mul", function (o) { return Q(this).mul(o); });
    def("matmul", function (o) { return Q(this).matmul(o); });
    def("slerp", function (o, t) { return Q(this).slerp(o, t); });
    def("dot", function (o) { return Q(this).dot(o); });
    def("to_matrix", function () { return Q(this).to_matrix(); });
    def("to_euler", function (o) { return Q(this).to_euler(o); });
    def("to_axis_angle", function () { return Q(this).to_axis_angle(); });
    Object.defineProperty(p, "magnitude", { configurable: true, get() { const a = this.toArray(); return Math.fround(Math.sqrt(a[0] * a[0] + a[1] * a[1] + a[2] * a[2] + a[3] * a[3])); } });
  }
  if (sub === "k") {
    def("copy", function () { return __Color(this.toArray()); });
    Object.defineProperty(p, "h", { configurable: true, get() { return __Color(this.toArray()).h; }, set(x) { const c = __Color(this.toArray()); c.h = x; write(this, c, 3); } });
    Object.defineProperty(p, "s", { configurable: true, get() { return __Color(this.toArray()).s; }, set(x) { const c = __Color(this.toArray()); c.s = x; write(this, c, 3); } });
    Object.defineProperty(p, "v", { configurable: true, get() { return __Color(this.toArray()).v; }, set(x) { const c = __Color(this.toArray()); c.v = x; write(this, c, 3); } });
  }
}
function __vec(o, i, len, key, sub, rmode) { let p = __VP.get(key); if (p === undefined) { p = Object.create(__VB); for (let n = 0; n < len; n++) { Object.defineProperty(p, n, { get() { return __rna.geti(this.__o, this.__i, n); }, set(v) { __rna.seti(this.__o, this.__i, n, v); } }); } if (sub !== "v") { Object.defineProperty(p, "length", { value: len }); } if (sub !== undefined) { __vmath(p, len, sub, rmode); } __VP.set(key, p); } const v = Object.create(p); v.__o = o; v.__i = i; if (sub === "u") { v.__u = undefined; } return Object.preventExtensions(v); }
const __DB = {
  toArray() { return __rna.get(this.__o, this.__i); },
  [Symbol.iterator]() { return this.toArray()[Symbol.iterator](); },
  toJSON() { return this.toArray(); },
  toString() { return "[" + this.toArray().join(", ") + "]"; },
  foreach_get(arr) { if (ArrayBuffer.isView(arr)) { __rna.pf(this.__o, this.__i, arr, false, __kind(arr)); return; } if (!Array.isArray(arr)) { __kind(arr); } const k = __pkind(this.__o, this.__i); const t = new __CTOR[k](arr.length); __rna.pf(this.__o, this.__i, t, false, k); for (let i = 0; i < arr.length; i++) { arr[i] = (k === 6 || k === 10) ? t[i] !== 0 : t[i]; } },
  foreach_set(arr) { if (ArrayBuffer.isView(arr)) { __rna.pf(this.__o, this.__i, arr, true, __kind(arr)); return; } if (!Array.isArray(arr)) { __kind(arr); } const k = __pkind(this.__o, this.__i); __rna.pf(this.__o, this.__i, __ta(arr, k), true, k); },
  map(f) { return this.toArray().map(f); },
  forEach(f) { this.toArray().forEach(f); },
  filter(f) { return this.toArray().filter(f); },
  find(f) { return this.toArray().find(f); },
  slice(a, b) { return this.toArray().slice(a, b); },
  join(s) { return this.toArray().join(s); },
  indexOf(v) { return this.toArray().indexOf(v); },
  includes(v) { return this.toArray().includes(v); },
  reduce(f, init) { return init === undefined ? this.toArray().reduce(f) : this.toArray().reduce(f, init); },
  some(f) { return this.toArray().some(f); },
  every(f) { return this.toArray().every(f); },
};
Object.defineProperty(__DB, "length", { get() { return __rna.plen(this.__o, this.__i); } });
function __dyn_index(k) { const n = +k; return String(n) === k && n >= 0 ? n : -1; }
function __dyn_get(k) { const n = __dyn_index(k); return n < 0 || n >= __rna.plen(this.__o, this.__i) ? undefined : __rna.geti(this.__o, this.__i, n); }
function __dyn_set(k, v) { const n = __dyn_index(k); if (n >= 0) { __rna.seti(this.__o, this.__i, n, __unwrap(v)); } }
function __dvec(o, i) { const v = __rna.hi(__DB, __dyn_get, __dyn_set); Object.defineProperty(v, "__o", { value: o }); Object.defineProperty(v, "__i", { value: i }); return v; }
const __CB = {
  get length() { return __rna.len(this.__h); },
  path_from_id() { return __rna.pfid(this.__h, null); },
  get(k, d) { const e = typeof k === "number" ? __rna.at(this.__h, k) : __rna.key(this.__h, String(k)); return e < 0 ? (d === undefined ? null : d) : __wrap(e); },
  at(i) { return this.get(i); },
  values() { return __rna.items(this.__h).map(__wrap); },
  keys() { const out = []; for (const o of this.values()) { const k = o.name; if (k !== undefined && k !== null) { out.push(k); } } return out; },
  items() { return this.values().map((o, i) => { const k = o.name; return [k === undefined || k === null ? i : k, o]; }); },
  [Symbol.iterator]() { return this.values()[Symbol.iterator](); },
  forEach(f) { this.values().forEach(f); },
  map(f) { return this.values().map(f); },
  filter(f) { return this.values().filter(f); },
  find(f) { if (typeof f === "function") { return this.values().find(f); } return this.values().findIndex((o) => o.name === f); },
  foreach_get(attr, arr) { if (ArrayBuffer.isView(arr)) { __rna.foreach(this.__h, attr, arr, false, __kind(arr)); return; } if (!Array.isArray(arr)) { __kind(arr); } if (this.length === 0) { if (arr.length !== 0) { throw new TypeError("foreach_get('" + attr + "'): expected 0 items, got " + arr.length); } return; } const k = __ckind(this.__h, attr); const t = new __CTOR[k](arr.length); __rna.foreach(this.__h, attr, t, false, k); for (let i = 0; i < arr.length; i++) { arr[i] = (k === 6 || k === 10) ? t[i] !== 0 : t[i]; } },
  foreach_set(attr, arr) { if (ArrayBuffer.isView(arr)) { __rna.foreach(this.__h, attr, arr, true, __kind(arr)); return; } if (!Array.isArray(arr)) { __kind(arr); } if (this.length === 0) { if (arr.length !== 0) { throw new TypeError("foreach_set('" + attr + "'): expected 0 items, got " + arr.length); } return; } const k = __ckind(this.__h, attr); __rna.foreach(this.__h, attr, __ta(arr, k), true, k); },
  toString() { return "<" + this.__type + ">"; },
};
__ro(__CB);
function __args(name, names, args) {
  let n = args.length; let kw = null;
  if (n > 0) { const last = args[n - 1]; if (last !== null && typeof last === "object" && !Array.isArray(last) && last.__h === undefined && last.__o === undefined && typeof last.toArray !== "function" && typeof last.toFlat !== "function" && !ArrayBuffer.isView(last)) { kw = last; n--; } }
  if (n > names.length) { throw new TypeError(name + "() takes " + names.length + " arguments (" + names.join(", ") + "), got " + n); }
  const out = [];
  for (let i = 0; i < names.length; i++) { out.push(i < n ? __unwrap(args[i]) : (kw !== null && kw[names[i]] !== undefined ? __unwrap(kw[names[i]]) : undefined)); }
  if (kw !== null) { for (const k of Object.keys(kw)) { if (!names.includes(k)) { throw new TypeError(name + "(): unexpected argument '" + k + "'; parameters: " + names.join(", ")); } } }
  return out;
}
function __proto(t) {
  const known = __T[t]; if (known !== undefined) { return known; }
  const info = JSON.parse(__rna.type(t));
  const p = Object.create(info.coll ? __CB : __SB);
  __CK[t] = info.coll;
  p.__names = info.props.map((d) => d[0]);
  p.__type = info.coll ? (info.name || info.item + " collection") : info.name;
  const rmode = info.props.findIndex((d) => d[0] === "rotation_mode");
  info.props.forEach((d, i) => {
    const kind = d[1]; const len = d[2]; const sub = d[4]; let get;
    if (kind === "p" || kind === "c") { get = function () { return __wrap(__rna.get(this.__h, i)); }; }
    else if (sub === "m") { get = function () { const h = this.__h; return __Matrix.__owned(() => __Matrix(__rna.get(h, i)).m, (a) => __rna.set(h, i, Array.from(a))); }; }
    else if (len > 0) { const key = t * 65536 + i; get = function () { return __vec(this.__h, i, len, key, sub, rmode); }; }
    else if (len < 0) { get = function () { return __dvec(this.__h, i); }; }
    else { get = function () { return __rna.get(this.__h, i); }; }
    Object.defineProperty(p, d[0], { configurable: true, get, set(v) { __rna.set(this.__h, i, __unwrap(v)); } });
  });
  info.funcs.forEach((d, fi) => {
    const name = d[0]; const names = d[1].map((x) => x[0]); const ret = d[2];
    const call = function (...args) { const r = __rna.call(this.__h, fi, __args(name, names, args)); if (typeof ret === "string" && ret.length > 1) { return r.map((x, i) => __out(ret[i], x)); } return __out(ret, r); };
    const fn = info.coll && name === "find" ? function (f) { if (typeof f === "function") { const e = new TypeError(p.__type + ".find() takes a name or data_path (Blender RNA), not a function; use [...coll].find(fn)"); e.code = "RNA_TYPE"; throw e; } return call.apply(this, arguments); } : call;
    Object.defineProperty(p, name, { configurable: true, get() { return fn; }, set() { throw new TypeError("cannot overwrite member '" + name + "'"); } });
  });
  if (!info.coll && info.name === "Mesh") { __mesh_members(p); }
  if (!info.coll) { __extra_members(p, info.name); }
  if (!info.coll && info.name === "Object") { const bbi = info.props.findIndex((d) => d[0] === "bound_box"); if (bbi >= 0) { const bbs = Object.getOwnPropertyDescriptor(p, "bound_box").set; Object.defineProperty(p, "bound_box", { configurable: true, get() { const b = __rna.get(this.__h, bbi); const c = []; for (let i = 0; i < 8; i++) { c.push([b[i * 3], b[i * 3 + 1], b[i * 3 + 2]]); } return c; }, set: bbs }); } Object.defineProperty(p, "children", { configurable: true, get() { return __D.objects.filter((o) => { const par = o.parent; return par !== null && par.name === this.name; }); }, set() { throw new TypeError("cannot overwrite member 'children'"); } }); Object.defineProperty(p, "users_collection", { configurable: true, get() { const out = []; for (const c of __D.collections) { if (c.objects.get(this.name) !== null) { out.push(c); } } for (const s of __D.scenes) { const c = s.collection; if (c.objects.get(this.name) !== null) { out.push(c); } } return out; }, set() { throw new TypeError("cannot overwrite member 'users_collection'"); } }); }
  if (!info.coll && typeof info.name === "string" && info.name.startsWith("NodeSocket") && !Object.prototype.hasOwnProperty.call(p, "links")) { Object.defineProperty(p, "links", { configurable: true, get() { return __rna.links(this.__h).map(__wrap); }, set() { throw new TypeError("cannot overwrite member 'links'"); } }); }
  if (!info.coll && info.name === "Context") {
    const ctx_ro = (name, fn) => { if (!Object.prototype.hasOwnProperty.call(p, name)) { Object.defineProperty(p, name, { configurable: true, get: fn, set() { throw new TypeError("cannot overwrite member '" + name + "'"); } }); } };
    ctx_ro("active_object", function () { const vl = this.view_layer; return vl ? vl.objects.active : null; });
    ctx_ro("object", function () { const vl = this.view_layer; return vl ? vl.objects.active : null; });
    ctx_ro("selected_objects", function () { const vl = this.view_layer; return vl ? vl.objects.filter((o) => o.select_get()) : []; });
  }
  __T[t] = p; return p;
}
function __mesh_members(p) {
  const add = (name, fn) => { if (Object.prototype.hasOwnProperty.call(p, name)) { return; } Object.defineProperty(p, name, { configurable: true, get() { return fn; }, set() { throw new TypeError("cannot overwrite member '" + name + "'"); } }); };
  add("shade_flat", function () { const n = this.polygons.length; if (n > 0) { this.polygons.foreach_set("use_smooth", new Uint8Array(n)); } });
  add("shade_smooth", function () { const n = this.polygons.length; if (n > 0) { this.polygons.foreach_set("use_smooth", new Uint8Array(n).fill(1)); } });
  add("from_pydata", function (vertices, edges, faces, shade_flat) {
    const verts = vertices === undefined || vertices === null ? [] : vertices;
    const edge_list = edges === undefined || edges === null ? [] : edges;
    const face_list = faces === undefined || faces === null ? [] : faces;
    const vlen = verts.length || 0; const elen = edge_list.length || 0; const flen = face_list.length || 0;
    if (!vlen && !elen && !flen) { return; }
    if (vlen) {
      const co = new Float32Array(vlen * 3);
      for (let i = 0; i < vlen; i++) { const v = verts[i]; if (!v || v.length !== 3) { throw __pydata_error("vertices[" + i + "] must be [x, y, z]"); } co[i * 3] = v[0]; co[i * 3 + 1] = v[1]; co[i * 3 + 2] = v[2]; }
      this.vertices.add(vlen);
      this.vertices.foreach_set("co", co);
    }
    if (elen) {
      const pairs = new Int32Array(elen * 2);
      for (let i = 0; i < elen; i++) { const e = edge_list[i]; if (!e || e.length !== 2) { throw __pydata_error("edges[" + i + "] must be [v0, v1]"); } pairs[i * 2] = e[0]; pairs[i * 2 + 1] = e[1]; }
      this.edges.add(elen);
      this.edges.foreach_set("vertices", pairs);
    }
    if (flen) {
      const loop_start = new Int32Array(flen); let total = 0;
      for (let i = 0; i < flen; i++) { const f = face_list[i]; if (!f || f.length < 3) { throw __pydata_error("faces[" + i + "] needs at least three vertices"); } loop_start[i] = total; total += f.length; }
      const indices = new Int32Array(total); let at = 0;
      for (let i = 0; i < flen; i++) { const f = face_list[i]; for (let j = 0; j < f.length; j++) { indices[at++] = f[j]; } }
      this.loops.add(total);
      this.polygons.add(flen);
      this.polygons.foreach_set("loop_start", loop_start);
      this.polygons.foreach_set("vertices", indices);
    }
    if (shade_flat !== false) { this.shade_flat(); }
    this.update({ calc_edges: flen > 0, calc_edges_loose: elen > 0 });
  });
}
function __pydata_error(message) { const e = new TypeError("from_pydata(): " + message); e.code = "RNA_VALUE"; return e; }
/* The members _bpy_types.py adds over RNA: same names, same results, read in JavaScript. */
function __member(p, name, get) { if (Object.prototype.hasOwnProperty.call(p, name)) { return; } Object.defineProperty(p, name, { configurable: true, get, set() { throw new TypeError("cannot overwrite member '" + name + "'"); } }); }
function __method(p, name, fn) { if (Object.prototype.hasOwnProperty.call(p, name)) { return; } Object.defineProperty(p, name, { configurable: true, get() { return fn; }, set() { throw new TypeError("cannot overwrite member '" + name + "'"); } }); }
/* bpy compares data-blocks by identity; two wraps of one data-block share name and library. */
const __same = function (a, b) { if (a === null || a === undefined || b === null || b === undefined || a.__h === undefined || b.__h === undefined) { return false; } if (a.name !== b.name) { return false; } const la = a.library; const lb = b.library; return la === null || la === undefined ? lb === null || lb === undefined : (lb !== null && lb !== undefined && la.name === lb.name); };
function __children_map() { const map = new Map(); for (const ob of __D.objects.values()) { const parent = ob.parent; if (parent === null) { continue; } let list = map.get(parent.name); if (list === undefined) { list = []; map.set(parent.name, list); } list.push(ob); } return map; }
function __object_members(p) {
  __member(p, "children_recursive", function () { const map = __children_map(); const out = []; const walk = (parent) => { const kids = map.get(parent.name); if (kids === undefined) { return; } for (const child of kids) { out.push(child); walk(child); } }; walk(this); return out; });
  __member(p, "users_scene", function () { const self = this; return __D.scenes.values().filter((scene) => scene.objects.values().some((ob) => __same(ob, self))); });
}
function __collection_members(p) {
  __member(p, "children_recursive", function () { const out = []; const walk = (parent) => { for (const child of parent.children.values()) { out.push(child); walk(child); } }; walk(this); return out; });
  __member(p, "users_dupli_group", function () { const self = this; return __D.objects.values().filter((ob) => ob.instance_type === "COLLECTION" && __same(ob.instance_collection, self)); });
}
function __bone_list(b) { const owner = b.id_data; if (owner === null) { return []; } if (b.__type === "PoseBone") { return owner.pose.bones.values(); } return b.__type === "EditBone" ? owner.edit_bones.values() : owner.bones.values(); }
function __bone_parent_index(b, test) { const name = test.name; let parent = b.parent; let i = 1; while (parent !== null && parent !== undefined) { if (parent.name === name) { return i; } parent = parent.parent; i += 1; } return 0; }
function __bone_children(b) { const self = b; return __bone_list(b).filter((bone) => { const parent = bone.parent; return parent !== null && parent !== undefined && parent.name === self.name; }); }
function __bone_children_recursive(b) { const rows = []; for (const bone of __bone_list(b)) { const depth = __bone_parent_index(bone, b); if (depth > 0) { rows.push([depth, bone]); } } rows.sort((x, y) => x[0] - y[0]); return rows.map((row) => row[1]); }
function __bone_center(b) { const h = b.head; const t = b.tail; return __Vector([(h[0] + t[0]) * 0.5, (h[1] + t[1]) * 0.5, (h[2] + t[2]) * 0.5]); }
function __bone_vector(b) { const h = b.head; const t = b.tail; return __Vector([t[0] - h[0], t[1] - h[1], t[2] - h[2]]); }
function __bone_members(p, name) {
  __member(p, "parent_recursive", function () { const out = []; let parent = this.parent; while (parent !== null && parent !== undefined) { out.push(parent); parent = parent.parent; } return out; });
  __member(p, "children_recursive", function () { return __bone_children_recursive(this); });
  __member(p, "basename", function () { return this.name.split(".")[0]; });
  __member(p, "center", function () { return __bone_center(this); });
  __member(p, "vector", function () { return __bone_vector(this); });
  __member(p, "x_axis", function () { return this.matrix.to_3x3().col(0); });
  __member(p, "y_axis", function () { return this.matrix.to_3x3().col(1); });
  __member(p, "z_axis", function () { return this.matrix.to_3x3().col(2); });
  __method(p, "parent_index", function (test) { return __bone_parent_index(this, test); });
  __method(p, "translate", function (vec) { const d = __Vector(vec); this.head = __Vector(this.head).add(d).toArray(); this.tail = __Vector(this.tail).add(d).toArray(); });
  if (name === "PoseBone" || name === "EditBone") { __member(p, "children", function () { return __bone_children(this); }); }
  if (name === "EditBone") {
    __method(p, "align_orientation", function (other) { const d = __Vector(other.vector).normalized().mul(this.length); this.tail = __Vector(this.head).add(d).toArray(); this.roll = other.roll; });
    __method(p, "transform", function (matrix, opts) { const o = opts === undefined || opts === null ? {} : opts; const m = matrix instanceof __Matrix ? matrix : __Matrix(matrix); const z = this.matrix.to_3x3().col(2); const head = m.matmul(__Vector(this.head)); const tail = m.matmul(__Vector(this.tail)); this.tail = tail.toArray(); this.head = head.toArray(); if (o.scale !== false) { const scale = m.median_scale; this.head_radius *= scale; this.tail_radius *= scale; } if (o.roll !== false) { this.align_roll(m.matmul(z)); } });
  }
}
function __bonecollection_members(p) {
  __member(p, "bones_recursive", function () { const out = []; const seen = new Set(); const stack = [this]; while (stack.length > 0) { const coll = stack.pop(); for (const bone of coll.bones.values()) { if (!seen.has(bone.name)) { seen.add(bone.name); out.push(bone); } } for (const child of coll.children.values()) { stack.push(child); } } return out; });
}
function __attr_get(attrs, name, domain, type) { const attr = attrs.get(name); if (attr === null) { return null; } return attr.domain === domain && attr.data_type === type ? attr : null; }
function __attr_ensure(attrs, name, domain, type) { const attr = attrs.get(name); if (attr === null) { return attrs.new(name, type, domain); } if (attr.domain === domain && attr.data_type === type) { return attr; } attrs.remove(attr); return attrs.new(name, type, domain); }
function __attr_remove(attrs, name) { const attr = attrs.get(name); if (attr !== null) { attrs.remove(attr); } }
function __mesh_members_extra(p) {
  __member(p, "edge_keys", function () { return this.edges.values().map((edge) => edge.key); });
  __member(p, "vertex_creases", function () { return __attr_get(this.attributes, "crease_vert", "POINT", "FLOAT"); });
  __method(p, "vertex_creases_ensure", function () { return __attr_ensure(this.attributes, "crease_vert", "POINT", "FLOAT"); });
  __method(p, "vertex_creases_remove", function () { __attr_remove(this.attributes, "crease_vert"); });
  __member(p, "edge_creases", function () { return __attr_get(this.attributes, "crease_edge", "EDGE", "FLOAT"); });
  __method(p, "edge_creases_ensure", function () { return __attr_ensure(this.attributes, "crease_edge", "EDGE", "FLOAT"); });
  __method(p, "edge_creases_remove", function () { __attr_remove(this.attributes, "crease_edge"); });
  __member(p, "vertex_paint_mask", function () { return __attr_get(this.attributes, ".sculpt_mask", "POINT", "FLOAT"); });
  __method(p, "vertex_paint_mask_ensure", function () { return __attr_ensure(this.attributes, ".sculpt_mask", "POINT", "FLOAT"); });
  __method(p, "vertex_paint_mask_remove", function () { __attr_remove(this.attributes, ".sculpt_mask"); });
}
function __ord_pair(a, b) { return a <= b ? [a, b] : [b, a]; }
function __extra_members(p, name) {
  if (name === "Object") { __object_members(p); }
  else if (name === "Collection") { __collection_members(p); }
  else if (name === "Bone" || name === "PoseBone" || name === "EditBone") { __bone_members(p, name); }
  else if (name === "BoneCollection") { __bonecollection_members(p); }
  else if (name === "Mesh") { __mesh_members_extra(p); }
  else if (name === "MeshEdge") { __member(p, "key", function () { const v = this.vertices.toArray(); return __ord_pair(v[0], v[1]); }); }
  else if (name === "MeshPolygon") {
    __member(p, "edge_keys", function () { const v = this.vertices.toArray(); const n = v.length; const out = []; for (let i = 0; i < n; i++) { out.push(__ord_pair(v[i], v[(i + 1) % n])); } return out; });
    __member(p, "loop_indices", function () { const start = this.loop_start; const out = []; for (let i = 0; i < this.loop_total; i++) { out.push(start + i); } return out; });
  }
  else if (name === "MeshLoopTriangle") {
    __member(p, "center", function () { const corners = this.vertices.toArray(); const verts = this.id_data.vertices; const a = verts.get(corners[0]).co; const b = verts.get(corners[1]).co; const c = verts.get(corners[2]).co; return __Vector([(a[0] + b[0] + c[0]) / 3, (a[1] + b[1] + c[1]) / 3, (a[2] + b[2] + c[2]) / 3]); });
    __member(p, "edge_keys", function () { const v = this.vertices.toArray(); return [__ord_pair(v[0], v[1]), __ord_pair(v[1], v[2]), __ord_pair(v[2], v[0])]; });
  }
  else if (name === "Library") {
    __member(p, "users_id", function () { const self = this; const out = []; const kinds = ["actions", "armatures", "brushes", "cameras", "curves", "grease_pencils", "collections", "images", "lights", "lattices", "materials", "metaballs", "meshes", "node_groups", "objects", "scenes", "sounds", "speakers", "textures", "texts", "fonts", "worlds"]; for (const kind of kinds) { const list = __D[kind]; if (list === null || list === undefined) { continue; } for (const id of list.values()) { const library = id.library; if (library !== null && library !== undefined && library.name === self.name) { out.push(id); } } } return out; });
  }
  else if (typeof name === "string" && name.endsWith("Texture")) {
    __member(p, "users_material", function () { const self = this; const out = []; for (const mat of __D.materials.values()) { const slots = mat.texture_slots; if (slots === null || slots === undefined) { continue; } for (const slot of slots.values()) { if (__same(slot.texture, self)) { out.push(mat); break; } } } return out; });
    __member(p, "users_object_modifier", function () { const self = this; const out = []; for (const ob of __D.objects.values()) { for (const mod of ob.modifiers.values()) { if (mod.type === "DISPLACE" && __same(mod.texture, self)) { out.push(ob); break; } } } return out; });
  }
}
__rna.global("__wrap", __wrap);
const __D = __wrap(__rna.root(0));
const __C = __wrap(__rna.root(1));
function __orphans_purge(opts) { const o = opts || {}; return __rna.purge(o.do_local_ids === undefined ? true : !!o.do_local_ids, o.do_linked_ids === undefined ? true : !!o.do_linked_ids, o.do_recursive === undefined ? false : !!o.do_recursive); }
Object.defineProperty(__D, "orphans_purge", { configurable: true, get() { return __orphans_purge; }, set() { throw new TypeError("cannot overwrite member 'orphans_purge'"); } });
const __OM = new Map();
function __nm(v) { return v !== null && typeof v === "object" && v.__h !== undefined ? v.name : Array.isArray(v) ? v.map(__nm) : v; }
function __names(o) { if (o === undefined || o === null) return null; const r = {}; for (const k of Object.keys(o)) { r[k] = __nm(o[k]); } return JSON.stringify(r); }
function __opfn(id) { const f = function (kw, override) { if (__blops_has(id)) { return __blops_call(id, __C, __D, kw === undefined ? {} : kw, override); } return __rna.op(id, __names(kw === undefined ? {} : kw), __names(override)); }; f.poll = function () { if (__blops_has(id)) { return __blops_poll(id, __C, __D, null); } return __rna.op(id, null, null); }; return f; }
function __opmod(m) { let o = __OM.get(m); if (o === undefined) { const fns = new Map(); o = __rna.hi(Object.prototype, function (n) { let f = fns.get(n); if (f === undefined) { f = __opfn(m + "." + n); fns.set(n, f); } return f; }, undefined); __OM.set(m, o); } return o; }
const __LIBFLAGS = ["link", "override", "relative", "assets_only", "reuse_local"];
/* What only a listing reads: they narrow what it lists, so on their own they are not a load. */
const __LIBLIST = ["assets_only", "types"];
function __libcall(cmd, params) { return JSON.parse(__rna.lib(cmd, JSON.stringify(params))); }
function __libnothing(given) {
  const e = new TypeError("D.libraries.load(path, {" + Object.keys(given).join(", ") + "}): nothing to load. Name data-blocks per bpy.data collection, e.g. {collections: ['Hero'], objects: ['Prop'], materials: ['Skin']}, or call D.libraries.load(path) without options to list the library");
  e.code = "RNA_TYPE";
  return e;
}
function __libload(path, options) {
  const bare = options === undefined || options === null;
  const given = bare ? {} : options;
  const flags = {}; const datablocks = {}; let listingTypes = [];
  for (const key of Object.keys(given)) {
    if (key === 'types') { listingTypes = Array.isArray(given[key]) ? given[key] : []; }
    else if (__LIBFLAGS.includes(key)) { flags[key] = given[key]; }
    else { datablocks[key] = given[key]; }
  }
  const types = Object.keys(datablocks);
  const keys = Object.keys(given);
  /* No data-block collection named: a listing, which the listing's own filters narrow. A call
     with an empty selector ({}) or only flags a load reads (link, override, relative,
     reuse_local) has nothing to load, so it raises rather than quietly listing the library. */
  if (types.length === 0) {
    if (!bare && !(keys.length > 0 && keys.every((key) => __LIBLIST.includes(key)))) { throw __libnothing(given); }
    const listed = __libcall("asset.library", { path: path, assets_only: flags.assets_only === true, types: listingTypes });
    const out = { path: listed.path, version: listed.version, assets: listed.assets, catalogs: listed.catalogs };
    for (const type of Object.keys(listed.datablocks)) { out[type] = listed.datablocks[type]; }
    return out;
  }
  /* The selectors named nothing: the same as no selector at all. */
  if (types.every((type) => Array.isArray(datablocks[type]) && datablocks[type].length === 0)) { throw __libnothing(given); }
  const got = __libcall("asset.load", Object.assign({ path: path, datablocks: datablocks }, flags));
  const out = { path: got.path, link: got.link, override: got.override, shadowed: got.shadowed, libraries: got.libraries };
  if (got.not_in_scene !== undefined) { out.not_in_scene = got.not_in_scene; }
  for (const type of Object.keys(got.datablocks)) { out[type] = got.datablocks[type].map((name) => __D[type].get(name)); }
  return out;
}
function __libmember(proto, name, fn) { Object.defineProperty(proto, name, { configurable: true, get() { return fn; }, set() { throw new TypeError("cannot overwrite member '" + name + "'"); } }); }
function __libfile() { const path = __D.filepath; if (!path) { const e = new Error("D.libraries.catalog: this file has no path yet, and catalogs live in blender_assets.cats.txt beside it; save it first (await ba.session.save({path}))"); e.code = "RNA_CALL"; throw e; } return path; }
function __libcatalog(datablock, catalog_path) {
  if (datablock === null || datablock === undefined || datablock.__h === undefined) { const e = new TypeError("D.libraries.catalog(datablock, 'character/hero'): first argument must be a data-block, e.g. D.collections.get('Hero')"); e.code = "RNA_TYPE"; throw e; }
  if (catalog_path === undefined) { const current = datablock.asset_data; if (current === null) { return null; } const id = current.catalog_id; const found = __libcall("asset.catalog", { path: __libfile() }).catalogs.find((entry) => entry.id === id); return found === undefined ? null : found; }
  const want = String(catalog_path).replace(/^\/+/, "").replace(/\/+$/, "");
  const answer = __libcall("asset.catalog", { path: __libfile(), create: [want] });
  const found = answer.catalogs.find((entry) => entry.path === want);
  if (datablock.asset_data === null) { datablock.asset_mark(); }
  datablock.asset_data.catalog_id = found.id;
  return { id: found.id, path: found.path, simple_name: found.simple_name, created: answer.created.includes(want) };
}
/* Installed at module evaluation: a run evaluates bpy once, so the collection bpy.data.libraries
   wraps, its prototype and the members on it are that run's. */
function __lib_install() { const libraries = __D.libraries; const proto = Object.getPrototypeOf(libraries); __libmember(proto, "load", __libload); __libmember(proto, "catalog", __libcatalog); __libmember(libraries, "load", __libload); __libmember(libraries, "catalog", __libcatalog); }
__lib_install();
/* bpy.path (scripts/modules/bpy/path.py): "//" against the open file, and bpy's path helpers,
   with POSIX os.path rules (ba runs on POSIX). module_names lists Python modules, and ba has
   no Python. */
function __path_error(message) { const e = new TypeError(message); e.code = "RNA_TYPE"; return e; }
function __path_kw(fn, opts, names) { const o = opts === undefined || opts === null ? {} : opts; for (const k of Object.keys(o)) { if (!names.includes(k)) { throw __path_error("bpy.path." + fn + "(): unexpected argument '" + k + "'; parameters: " + names.join(", ")); } } return o; }
function __path_str(fn, name, value) { if (typeof value !== "string") { throw __path_error("bpy.path." + fn + "(): " + name + " must be a string"); } return value; }
/* os.path.split: (head, tail) at the last separator; a head of slashes alone stays as it is. */
function __path_split(p) { const i = p.lastIndexOf("/") + 1; const head = p.slice(0, i); return [head !== "" && !/^\/+$/.test(head) ? head.replace(/\/+$/, "") : head, p.slice(i)]; }
function __path_dirname(p) { return __path_split(p)[0]; }
function __path_basename(p) { return p.slice(p.lastIndexOf("/") + 1); }
/* os.path.join: b absolute replaces a; otherwise one separator between them. */
function __path_join(a, b) { if (b.startsWith("/")) { return b; } return a === "" || a.endsWith("/") ? a + b : a + "/" + b; }
/* os.path.normpath: one or two leading slashes stand (POSIX), ".." pops a component. */
function __path_norm(p) { if (p === "") { return "."; } const root = p.startsWith("///") ? "/" : p.startsWith("//") ? "//" : p.startsWith("/") ? "/" : ""; const comps = []; for (const comp of p.slice(root.length).split("/")) { if (comp === "" || comp === ".") { continue; } if (comp !== ".." || (root === "" && comps.length === 0) || (comps.length > 0 && comps[comps.length - 1] === "..")) { comps.push(comp); } else if (comps.length > 0) { comps.pop(); } } return root + comps.join("/") || "."; }
/* os.path.splitext: the last dot after the last separator, not a leading dot of the name. */
function __path_splitext(p) { const sep = p.lastIndexOf("/"); const dot = p.lastIndexOf("."); if (dot > sep) { for (let i = sep + 1; i < dot; i++) { if (p.charAt(i) !== ".") { return [p.slice(0, dot), p.slice(dot)]; } } } return [p, ""]; }
let __PATH_CWD = null;
/* os.getcwd, read once a run needs it: a relative path resolves against it. */
function __path_cwd() { if (__PATH_CWD === null) { __PATH_CWD = __rna.cwd(); } return __PATH_CWD; }
/* os.path.abspath: a relative path joined onto the working directory, then normalized. */
function __path_abs(p) { return __path_norm(p.startsWith("/") ? p : __path_join(__path_cwd(), p)); }
/* os.path.relpath: both absolute, then the components they share are dropped. */
function __path_relative(path, start) { if (path === "") { throw __path_error("bpy.path.relpath(): no path specified"); } const from = __path_abs(start).replace(/^\/+/, "").split("/").filter((c) => c !== ""); const to = __path_abs(path).replace(/^\/+/, "").split("/").filter((c) => c !== ""); let i = 0; while (i < from.length && i < to.length && from[i] === to[i]) { i++; } const parts = []; for (let n = i; n < from.length; n++) { parts.push(".."); } for (let n = i; n < to.length; n++) { parts.push(to[n]); } return parts.length === 0 ? "." : parts.join("/"); }
/* str.islower / str.title, on cased characters. */
function __path_islower(s) { let cased = false; for (let i = 0; i < s.length; i++) { const ch = s.charAt(i); if (ch.toLowerCase() !== ch.toUpperCase()) { if (ch !== ch.toLowerCase()) { return false; } cased = true; } } return cased; }
function __path_title(s) { let out = ""; let before = false; for (let i = 0; i < s.length; i++) { const ch = s.charAt(i); const cased = ch.toLowerCase() !== ch.toUpperCase(); out += cased ? (before ? ch.toLowerCase() : ch.toUpperCase()) : ch; before = cased; } return out; }
/* path.py's utf8 round trip for a str: a lone surrogate becomes "?", as "replace" gives. */
function __path_utf8(name) { let out = ""; for (let i = 0; i < name.length; i++) { const c = name.charCodeAt(i); if (c >= 0xd800 && c <= 0xdfff) { const next = name.charCodeAt(i + 1); if (c <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) { out += name.charAt(i) + name.charAt(i + 1); i++; continue; } out += "?"; } else { out += name.charAt(i); } } return out; }
const __PATH_LITERALS = [[":", "_colon_"], ["+", "_plus_"], ["/", "_slash_"]];
const __PATH_DIRTY = /[\u0000-\u002c\u002e\u002f\u003a-\u0040\u005b-\u005e\u0060\u007b-\u00fe]/g;
const __path = {
  abspath(path, opts) {
    const o = __path_kw("abspath", opts, ["start", "library"]);
    path = __path_str("abspath", "path", path);
    if (path.slice(0, 2) !== "//") { return path; }
    let start = o.start === undefined || o.start === null ? __path_dirname(__D.filepath) : __path_str("abspath", "start", o.start);
    if (o.library !== undefined && o.library !== null) { start = __path_dirname(__path.abspath(__path_str("abspath", "library.filepath", o.library.filepath))); }
    return __path_join(start, path.slice(2).replace(/^\/+/, ""));
  },
  relpath(path, opts) {
    const o = __path_kw("relpath", opts, ["start"]);
    path = __path_str("relpath", "path", path);
    if (path.slice(0, 2) === "//") { return path; }
    const start = o.start === undefined || o.start === null ? __path_dirname(__D.filepath) : __path_str("relpath", "start", o.start);
    return "//" + __path_relative(path, start);
  },
  basename(path) { path = __path_str("basename", "path", path); return __path_basename(path.slice(0, 2) === "//" ? path.slice(2) : path); },
  clean_name(name, opts) {
    const o = __path_kw("clean_name", opts, ["replace"]);
    name = __path_str("clean_name", "name", name);
    const replace = o.replace === undefined ? "_" : o.replace;
    if (replace !== "_" && (typeof replace !== "string" || replace.length !== 1 || replace.charCodeAt(0) > 255)) { throw __path_error("bpy.path.clean_name(): replace must be a single ascii character"); }
    return name.replace(__PATH_DIRTY, () => replace);
  },
  display_name(name, opts) {
    const o = __path_kw("display_name", opts, ["has_ext", "title_case"]);
    name = __path_str("display_name", "name", name);
    if (o.has_ext === undefined || o.has_ext) { name = __path_splitext(__path_basename(name))[0]; }
    for (const [shown, stored] of __PATH_LITERALS) { name = name.split(stored).join(shown); }
    name = name.replace(/_/g, " ").replace(/^ +/, "");
    if ((o.title_case === undefined || o.title_case) && __path_islower(name)) { name = __path_title(name.toLowerCase()); }
    return __path_utf8(name);
  },
  display_name_to_filepath(name) { name = __path_str("display_name_to_filepath", "name", name); for (const [shown, stored] of __PATH_LITERALS) { name = name.split(shown).join(stored); } return name; },
  display_name_from_filepath(name) { name = __path_str("display_name_from_filepath", "name", name); return __path_utf8(__path_splitext(__path_basename(name))[0]); },
  ensure_ext(filepath, ext, opts) {
    const o = __path_kw("ensure_ext", opts, ["case_sensitive"]);
    filepath = __path_str("ensure_ext", "filepath", filepath);
    ext = __path_str("ensure_ext", "ext", ext);
    const tail = filepath.slice(-ext.length);
    return (o.case_sensitive ? tail.endsWith(ext) : tail.toLowerCase().endsWith(ext.toLowerCase())) ? filepath : filepath + ext;
  },
  is_subdir(path, directory) { path = __path_norm(__path_str("is_subdir", "path", path)); directory = __path_norm(__path_str("is_subdir", "directory", directory)); return path.length > directory.length && path.startsWith(directory.replace(/\/+$/, "") + "/"); },
  native_pathsep(path) { return __path_str("native_pathsep", "path", path).replace(/\\/g, "/"); },
  reduce_dirs(dirs) {
    if (dirs === null || dirs === undefined || typeof dirs.length !== "number") { throw __path_error("bpy.path.reduce_dirs(): dirs is a sequence of directory paths"); }
    const list = [];
    for (let i = 0; i < dirs.length; i++) { const dir = __path_norm(__path_abs(__path_str("reduce_dirs", "dirs[" + i + "]", dirs[i]))); if (!list.includes(dir)) { list.push(dir); } }
    list.sort((a, b) => a.length - b.length);
    for (let i = list.length - 1; i >= 0; i--) { for (let j = 0; j < i; j++) { if (list[i].length === list[j].length) { break; } if (__path.is_subdir(list[i], list[j])) { list.splice(i, 1); break; } } }
    return list;
  },
  resolve_ncase(path) { return __rna.ncase(__path_str("resolve_ncase", "path", path)); },
  /* imbuf's imb_ext_image, imb_ext_movie and imb_ext_audio (util.cc), format options on as
     the release build has them. */
  extensions_image: new Set([".avif", ".bmp", ".cin", ".dds", ".dpx", ".exr", ".hdr", ".j2c", ".jp2", ".jpeg", ".jpg", ".pdd", ".png", ".psb", ".psd", ".rgb", ".rgba", ".sgi", ".tga", ".tif", ".tiff", ".tx", ".webp"]),
  extensions_movie: new Set([".avi", ".avs", ".divx", ".dv", ".flc", ".flv", ".gif", ".m2t", ".m2ts", ".m2v", ".m4v", ".mkv", ".mov", ".movie", ".mp4", ".mpeg", ".mpg", ".mpg2", ".mts", ".mv", ".mxf", ".ogg", ".ogv", ".r3d", ".ts", ".vob", ".webm", ".wmv", ".xvid"]),
  extensions_audio: new Set([".aac", ".ac3", ".aif", ".aiff", ".eac3", ".flac", ".m4a", ".mka", ".mp2", ".mp3", ".oga", ".ogg", ".opus", ".wav", ".wma"]),
};
const __ops = __rna.hi(Object.prototype, __opmod, undefined);
/* The native operators' bodies reach bpy through this one handle. */
__blops_bind({ data: __D, context: __C, ops: __ops, get path() { return __path; } });
export { __D as data, __C as context, __ops as ops, __path as path };
/* bpy.app (bpy_app*.cc), read from the library each time a member is read. Members holding Python
 * objects (handlers, timers, translations, icons, driver_namespace, python_args, help_text) have no
 * counterpart: script.run runs no Python. Tuples are arrays, bytes are strings. */
const __APP_PYTHON = ["handlers", "timers", "translations", "icons", "driver_namespace", "python_args", "help_text"];
function __app_error(e) { const m = /^(\w+Error): ([\s\S]*)$/.exec(e && e.message); return m === null ? e : m[1] === "TypeError" ? new TypeError(m[2]) : new Error(e.message); }
function __app_do(f) { try { return f(); } catch (e) { throw __app_error(e); } }
function __app_freeze(v) { if (v !== null && typeof v === "object") { for (const k of Object.keys(v)) __app_freeze(v[k]); Object.freeze(v); } return v; }
let __APP = null;
function __app() {
  if (__APP !== null) return __APP;
  const o = __rna.hi(Object.prototype, function (k) { if (typeof k !== "string" || k === "then" || k === "toJSON") return undefined; throw new Error("AttributeError: 'bpy.app' has no attribute '" + k + "'" + (__APP_PYTHON.includes(k) ? " (it holds Python objects; script.run runs no Python)" : "")); });
  for (const name of Object.keys(JSON.parse(__app_do(() => __rna.app())))) {
    Object.defineProperty(o, name, { enumerable: true, get() { return __app_freeze(JSON.parse(__app_do(() => __rna.app()))[name]); }, set(v) { __app_do(() => __rna.appset(name, JSON.stringify(v === undefined ? null : v))); } });
  }
  Object.defineProperty(o, "is_job_running", { enumerable: true, value: function is_job_running(job_type) { const t = job_type !== null && typeof job_type === "object" ? job_type.job_type : job_type; if (typeof t !== "string") { throw new TypeError("bpy.app.is_job_running(): job_type must be a string, e.g. 'RENDER'"); } return __app_do(() => __rna.appjob(t)); } });
  Object.defineProperty(o, "memory_usage_undo", { enumerable: true, value: function memory_usage_undo() { return __app_do(() => __rna.appundo()); } });
  __APP = Object.freeze(o);
  return __APP;
}
export default Object.freeze({ data: __D, context: __C, ops: __ops, path: __path, get app() { return __app(); } });
"#;

    /// The builtin module "mathutils": pure-JS Vector, Matrix, Euler, Quaternion and Color.
    const MATHUTILS: &str = include_str!("mathutils.js");

    /// The builtin module "bpy_extras.object_utils": world_to_camera_view, as Blender's.
    const BPY_EXTRAS_OBJECT_UTILS: &str = include_str!("bpy_extras_object_utils.js");

    /// The program's first line: it imports the builtins, so their one instance in the run is
    /// the program's, and makes the program's conveniences globals (D, C, bpy, mathutils and
    /// its types, globalThis), which the program may shadow. A module's top level runs before
    /// it, so a module imports what it uses. globalThis's keys are the globals.
    ///
    /// The builtins are module sources like a program's own modules: each run evaluates them
    /// once, so their caches (`__T`, `__WC`) start empty and nothing here clears them. Clearing
    /// them after the modules' top levels ran would orphan every wrapper a module made there.
    pub(super) const STUB: &str = r#"import * as __ba_bpy from "bpy"; import * as __ba_mathutils from "mathutils"; for (const [__ba_name, __ba_value] of [["D", __ba_bpy.data], ["C", __ba_bpy.context], ["bpy", __ba_bpy.default], ["mathutils", __ba_mathutils.default], ["Vector", __ba_mathutils.Vector], ["Matrix", __ba_mathutils.Matrix], ["Euler", __ba_mathutils.Euler], ["Quaternion", __ba_mathutils.Quaternion], ["Color", __ba_mathutils.Color]]) { __rna.global(__ba_name, __ba_value); } __rna.global("globalThis", __rna.hi(Object.prototype, __rna.gget, __rna.gset));"#;

    /// fs, made by "bpy" (the first module a run evaluates, before any import binds fs): reading a
    /// member fs does not have throws a TypeError naming its methods, at the read, and for an append
    /// (appendFileSync, append, ...) the read-modify-write that does it. then and toJSON, which
    /// await and JSON.stringify look for, stay undefined.
    const FS: &str = r#"
{ const __ba_fs = __rna.hi(Object.prototype, function (k) { if (k === "then" || k === "toJSON") return undefined; throw new TypeError("fs has no member '" + k + "': its methods are " + Object.keys(this).map((m) => "fs." + m).join(", ") + (/append/i.test(String(k)) ? "; append: fs.write(p, (fs.exists(p) ? fs.read(p) : '') + text)" : "")); }); for (const k of Object.keys(fs)) Object.defineProperty(__ba_fs, k, { value: fs[k], enumerable: true }); __rna.global("fs", __ba_fs); }
"#;

    /// The source of a builtin module, by the specifier its import names it with.
    pub(super) fn builtin_source(id: &str) -> Option<&'static str> {
        module_sources()
            .iter()
            .find(|(name, _)| *name == id)
            .map(|(_, source)| source.as_str())
    }

    /// The builtin modules' sources: bpy (with fs), mathutils, bpy_extras.object_utils, and
    /// bl_ops, the native operator framework whose source carries its metadata table.
    pub(super) fn module_sources() -> &'static [(&'static str, String)] {
        static SOURCES: OnceLock<Vec<(&'static str, String)>> = OnceLock::new();
        SOURCES.get_or_init(|| {
            vec![
                ("bpy", [BPY, FS].concat()),
                ("mathutils", MATHUTILS.to_string()),
                (
                    "bpy_extras.object_utils",
                    BPY_EXTRAS_OBJECT_UTILS.to_string(),
                ),
                ("bl_ops", ba_bl_ops::js_module_source()),
            ]
        })
    }

    type HostWork = Box<dyn FnOnce(&mut CommandContext<'_>) -> Result<Reply, CommandError>>;

    /// What a bulk.* call gives back to the program.
    enum Reply {
        Json(Value),
        /// Dense per-vertex weights of named vertex groups.
        Weights {
            vertices: usize,
            groups: Vec<(String, Vec<f32>)>,
        },
    }

    struct MeshArrays {
        object: String,
        positions: Vec<f32>,
        face_vertices: Vec<i32>,
        face_sizes: Vec<i32>,
        smooth: bool,
    }

    #[derive(Default)]
    struct Stats {
        count: u64,
        ms: f64,
        commands: BTreeMap<String, (u64, u64, f64)>,
        first_error: Option<Value>,
        last_error: Option<(String, CommandError)>,
    }

    /// The run in progress on this thread, the actor's: the program's host functions reach the
    /// session through it. Set only while run drives the program here, so a host function that
    /// ran anywhere else would find it unset.
    struct Active {
        ctx: *mut CommandContext<'static>,
        stats: Stats,
        run: RunState,
        /// The line of the run's source the program's first line is.
        program_line: u32,
    }

    /// What a run does with the scene besides its calls: the pre-run snapshot that a failure
    /// rolls back to and the datablock hashes that say what it changed.
    #[derive(Default)]
    struct RunState {
        atomic: bool,
        prerun: Option<std::path::PathBuf>,
        prerun_filepath: Option<String>,
        prerun_dirty: Option<bool>,
        /// The pixels of the images the pre-run copy cannot bring back (see keep_unsaved_pixels).
        prerun_pixels: Vec<KeptPixels>,
        /// The run changed the scene (or was about to): report what changed.
        touched: bool,
        /// Every datablock's hash before the run's first change (crate::blend_digest).
        before_ids: Option<BTreeMap<(String, String), u64>>,
        /// The pre-run datablock hashes could not be read: the run must say "not verified".
        ids_unverified: bool,
        warnings: Vec<String>,
        files: Vec<String>,
        /// The `preview` of each image a call rendered, for the model to look at.
        previews: Vec<String>,
        /// The last session.save's problems (what the saved file loses on reopen).
        save_issues: Vec<Value>,
        /// The .blend files session.save wrote: they keep the run's state when it is rolled back.
        saved: Vec<String>,
        /// The run's last call that replaced the file (session.open, session.reset,
        /// snapshot.restore) and what it loaded: a rollback undoes it.
        replaced: Option<Value>,
    }

    thread_local! {
        static ACTIVE: Cell<*mut Active> = const { Cell::new(std::ptr::null_mut()) };
    }

    /// Clears ACTIVE when run ends, a panic included.
    struct ActiveGuard;

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            ACTIVE.with(|active| active.set(std::ptr::null_mut()));
        }
    }

    /// A place in the run's source as the program's own line and column.
    fn program_location(location: Option<(u32, u32)>) -> Option<(u32, u32)> {
        let active = ACTIVE.with(Cell::get);
        // SAFETY: as in with_session; only a field is read.
        let first = if active.is_null() {
            1
        } else {
            unsafe { (*active).program_line }
        };
        location.map(|(line, column)| (line.saturating_sub(first - 1).max(1), column))
    }

    /// Whether this thread is running a script: Blender (and the RNA binding) is reachable.
    pub(super) fn on_session_thread() -> bool {
        !ACTIVE.with(Cell::get).is_null()
    }

    /// Whether a program is running on this thread (see the top-level `in_script`).
    pub(super) fn in_script() -> bool {
        on_session_thread()
    }

    /// f with the session and stats of the script running on this thread.
    fn with_session<R>(f: impl FnOnce(&mut CommandContext<'_>, &mut Stats) -> R) -> Option<R> {
        let active = ACTIVE.with(Cell::get);
        if active.is_null() {
            return None;
        }
        // SAFETY: ACTIVE points at run's Active, alive while run drives the program on this
        // thread; host functions run one at a time and none runs another, so this is the only
        // reference meanwhile.
        let active = unsafe { &mut *active };
        let ctx = unsafe { &mut *active.ctx };
        Some(f(ctx, &mut active.stats))
    }

    /// f with the session and the run's state.
    fn with_run<R>(f: impl FnOnce(&mut CommandContext<'_>, &mut RunState) -> R) -> Option<R> {
        let active = ACTIVE.with(Cell::get);
        if active.is_null() {
            return None;
        }
        // SAFETY: as in with_session.
        let active = unsafe { &mut *active };
        let ctx = unsafe { &mut *active.ctx };
        Some(f(ctx, &mut active.run))
    }

    /// Before the run's first change to the scene: every datablock's hash (for what the run
    /// changed) and, when atomic, a saved copy that a failure rolls back to.
    fn save_prerun(ctx: &mut CommandContext<'_>, run: &mut RunState) -> Result<(), CommandError> {
        run.touched = true;
        if run.atomic && run.prerun.is_none() {
            let path = ctx.state.scratch_dir.join("script-prerun.blend");
            run.prerun_pixels = keep_unsaved_pixels();
            save_scene_file(ctx, &path)?;
            run.prerun = Some(path);
            run.prerun_filepath = Some(ctx.engine.file_path());
            run.prerun_dirty = Some(ctx.state.dirty);
        }
        // Every datablock's hash before the first change: the run must not claim "unchanged"
        // about a light, camera, modifier, mesh, timeline marker or scene setting. The pre-run
        // copy is hashed where its file is, mapped (no copy); without one, from an exact save
        // kept in memory at the same place.
        if run.before_ids.is_none() && !run.ids_unverified {
            run.before_ids = match &run.prerun {
                Some(path) => MappedFile::open(path).and_then(|file| digest_ids(file.bytes())),
                None => save_scene(ctx, "script-digest-before.blend")
                    .ok()
                    .and_then(|bytes| digest_ids(&bytes)),
            };
            run.ids_unverified = run.before_ids.is_none();
        }
        Ok(())
    }

    /// An image's pixels as they were before the run, by its full name.
    struct KeptPixels {
        name: String,
        /// Image.pixels as floats (exact for byte buffers too: b / 255 rounds back to b).
        pixels: Vec<u8>,
    }

    /// RNA's RawPropertyType PROP_RAW_FLOAT.
    const RAW_FLOAT: i32 = 5;

    /// The index of property `name` of the handle's type (a handle is handle * 65536 + type id).
    fn rna_prop(h: f64, name: &str) -> Option<u32> {
        let json = rna::type_json((h as u64 % 65536) as u32).ok()?;
        let ty: Value = serde_json::from_str(&json).ok()?;
        let index = ty["props"].as_array()?.iter().position(|p| p[0] == name)?;
        Some(index as u32)
    }

    /// bpy.data.images' handles and the indices of their is_dirty, name_full and pixels; None
    /// without images.
    fn images() -> Option<(Vec<f64>, [u32; 3])> {
        let data = rna::root(0).ok()?;
        let coll = rna::get(data, rna_prop(data, "images")?).ok()?;
        if coll.tag != rna::HANDLE {
            return None;
        }
        let images = rna::coll_items(coll.num, |items| items.to_vec()).ok()?;
        let first = *images.first()?;
        let props = ["is_dirty", "name_full", "pixels"].map(|p| rna_prop(first, p));
        Some((
            images,
            props
                .into_iter()
                .collect::<Option<Vec<_>>>()?
                .try_into()
                .ok()?,
        ))
    }

    /// The pixels of every image whose buffer the saved pre-run copy does not hold: a dirty one
    /// (a generated image reopens regenerated, a file one as its file is, a packed one as its
    /// packed file, which holds the pixels it had when packed). Clean images reopen exactly, so a
    /// run without dirty images copies nothing.
    fn keep_unsaved_pixels() -> Vec<KeptPixels> {
        let Some((images, [dirty, name, pixels])) = images() else {
            return Vec::new();
        };
        images
            .into_iter()
            .filter_map(|image| {
                if rna::get(image, dirty).ok()?.num == 0.0 {
                    return None;
                }
                let name = rna::get(image, name).ok()?.text().into_owned();
                let len = rna::prop_len(image, pixels).ok()?;
                let mut buf = vec![0u8; len as usize * 4];
                rna::prop_foreach(image, pixels, false, &mut buf, RAW_FLOAT, len).ok()?;
                Some(KeptPixels { name, pixels: buf })
            })
            .collect()
    }

    /// Write the kept pixels back into the reopened images (which marks them dirty, as they
    /// were); the names of those that could not be, for the error to say so.
    fn restore_unsaved_pixels(kept: &[KeptPixels]) -> Vec<String> {
        if kept.is_empty() {
            return Vec::new();
        }
        let mut lost: Vec<String> = kept.iter().map(|k| k.name.clone()).collect();
        if let Some((images, [_, name, pixels])) = images() {
            for image in images {
                let Ok(value) = rna::get(image, name) else {
                    continue;
                };
                let image_name = value.text().into_owned();
                let Some(at) = lost.iter().position(|n| *n == image_name) else {
                    continue;
                };
                let kept = kept.iter().find(|k| k.name == image_name).expect("kept");
                let len = (kept.pixels.len() / 4) as u32;
                let mut buf = kept.pixels.clone();
                if rna::prop_len(image, pixels).ok() == Some(len)
                    && rna::prop_foreach(image, pixels, true, &mut buf, RAW_FLOAT, len).is_ok()
                {
                    lost.remove(at);
                }
            }
        }
        // Writing them back is the pre-run state, not a change of the run's.
        rna::sync(false);
        lost
    }

    /// Every datablock's hash in the bytes of an exact save (crate::blend_digest).
    fn digest_ids(bytes: &[u8]) -> Option<BTreeMap<(String, String), u64>> {
        crate::blend_digest::digest_blend_ids(bytes).ok()
    }

    /// Hash every datablock of the live scene.
    fn capture_ids_now(ctx: &mut CommandContext<'_>) -> Option<BTreeMap<(String, String), u64>> {
        save_scene(ctx, "script-digest-after.blend")
            .ok()
            .and_then(|bytes| digest_ids(&bytes))
    }

    /// Before the program changes the scene, the pre-run state is kept.
    fn prepare(write: bool) -> Result<(), CommandError> {
        with_run(|ctx, run| {
            if write {
                save_prerun(ctx, run)?;
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
    }

    /// After the program: on success the digest is added; on failure the scene is rolled back
    /// (atomic) or what was kept is reported.
    fn after_run(
        ctx: &mut CommandContext<'_>,
        run: &mut RunState,
        result: Result<Value, CommandError>,
    ) -> Result<Value, CommandError> {
        let result = result.map(|mut value| {
            if run.touched {
                digest_into(ctx, run, &mut value);
            }
            value
        });
        let result = match result {
            Err(mut error) => {
                let mut rolled = false;
                if run.atomic
                    && let Some(path) = run.prerun.clone()
                {
                    rolled = open_scene(ctx, &path).is_ok();
                    let mut lost_pixels = Vec::new();
                    if rolled {
                        lost_pixels = restore_unsaved_pixels(&run.prerun_pixels);
                        if let Some(fp) = run.prerun_filepath.take() {
                            // Opening the pre-run copy made Blender report that copy's path: the
                            // file bpy.data.filepath names is the session's own again.
                            let _ = ctx
                                .engine
                                .file_set_filepath((!fp.is_empty()).then_some(fp.as_str()));
                        }
                        if let Some(dirty) = run.prerun_dirty.take() {
                            ctx.state.dirty = dirty;
                        }
                    }
                    let details = error.details.get_or_insert_with(|| json!({}));
                    details["rolled_back"] = json!(rolled);
                    if !lost_pixels.is_empty() {
                        // Their unsaved pixels are as the pre-run file has them, not as they were.
                        details["pixels_not_restored"] = json!(lost_pixels);
                    }
                    if rolled {
                        let rolled_back = match rolled_back_to(ctx, run) {
                            Some((scene, sentence)) => {
                                details["scene"] = scene;
                                if let Some(replaced) = &run.replaced {
                                    details["undone"] = replaced.clone();
                                }
                                sentence
                            }
                            None => "The scene was rolled back to before the run.".into(),
                        };
                        error.fix_hint = Some(match error.fix_hint.take() {
                            Some(hint) => format!("{hint} {rolled_back}"),
                            None => rolled_back,
                        });
                        // Rolling back reverts the live scene, not what the run saved.
                        if !run.saved.is_empty() {
                            details["saved"] = json!(run.saved);
                            let hint = error.fix_hint.get_or_insert_default();
                            hint.push_str(&format!(
                                " Saved during the run, still holding its state: {}.",
                                run.saved.join(", ")
                            ));
                        }
                    }
                }
                // Kept changes (atomic: false, or a rollback that failed): say what they were.
                if !rolled && run.touched {
                    let changed = describe_changes(ctx, run);
                    error.details.get_or_insert_with(|| json!({}))["changed"] = changed;
                }
                Err(error)
            }
            ok => ok,
        };
        if let Some(path) = &run.prerun {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    /// When the run replaced the file or the pre-run scene is empty, what the rolled-back
    /// session holds (its file or an unsaved scene, objects, camera) and the sentence that
    /// says so, naming what the run had loaded: a run that built or opened its scene leaves
    /// nothing of it.
    fn rolled_back_to(ctx: &mut CommandContext<'_>, run: &RunState) -> Option<(Value, String)> {
        let view = crate::handlers::scene::scene_view(ctx.engine).ok()?;
        if run.replaced.is_none() && !view.objects.is_empty() {
            return None;
        }
        let path = ctx.engine.file_path();
        let objects = view.objects.len();
        let camera = match &view.camera {
            Some(name) => format!("camera '{name}'"),
            None => "no camera".into(),
        };
        let counted = match objects {
            1 => "1 object".to_string(),
            n => format!("{n} objects"),
        };
        let held = if path.is_empty() {
            format!("an unsaved scene ({counted}, {camera})")
        } else {
            format!("{path} ({counted}, {camera})")
        };
        let mut sentence = format!("The scene was rolled back to before the run: {held}.");
        if let Some(replaced) = &run.replaced {
            let command = replaced["command"].as_str().unwrap_or_default();
            sentence.push_str(
                &match (replaced["path"].as_str(), replaced["name"].as_str()) {
                    (Some(loaded), _) => format!(" The run's {command} of {loaded} was undone."),
                    (_, Some(name)) => format!(" The run's {command} of '{name}' was undone."),
                    _ => format!(" The run's {command} was undone."),
                },
            );
        }
        let scene = json!({
            "filepath": (!path.is_empty()).then_some(path),
            "objects": objects,
            "camera": view.camera,
        });
        Some((scene, sentence))
    }

    fn handlers() -> &'static HandlerRegistry {
        static HANDLERS: OnceLock<HandlerRegistry> = OnceLock::new();
        HANDLERS.get_or_init(HandlerRegistry::new)
    }

    /// RNA writes are pending evaluation for the commands that read evaluated state.
    fn note_rna_writes(ctx: &mut CommandContext<'_>) {
        if rna::sync(false) {
            ctx.state.dirty = true;
            crate::eval::mark(ctx.state, Pending::Tagged);
        }
    }

    /// The program file `path` names. With a root it resolves under it exactly as fs.read
    /// does, relative or absolute, and a path outside the root is refused; without one, an
    /// absolute path to a readable file (what `ba script FILE` sends). The module paths are
    /// where its imports come from, not where the program itself has to live.
    fn entry_path(
        path: &str,
        root: Option<&std::path::Path>,
    ) -> Result<std::path::PathBuf, CommandError> {
        let refused = |message: String| {
            // fs's own wording, about the program's file rather than an fs call.
            let message = message.replace("fs.script ", "path ");
            CommandError::new(ErrorCode::ValidationError, format!("script.run: {message}"))
                .with_hint(
                    "path names the program's file: under root when one is set, else an absolute path to a readable file.",
                )
        };
        if root.is_some() {
            let bases = crate::handlers::script_fs::Roots {
                root: root.map(std::path::Path::to_path_buf),
                modules: Vec::new(),
                max_bytes: u64::MAX,
            };
            let resolved = bases.resolve("script", path, false).map_err(refused)?;
            if !resolved.is_file() {
                return Err(refused(format!(
                    "path {} is not a file",
                    resolved.display()
                )));
            }
            return Ok(std::fs::canonicalize(&resolved).unwrap_or(resolved));
        }
        // Already home-expanded by HandlerRegistry::dispatch (never under root, which is
        // confined: a ~ there is a file name like any other).
        let given = std::path::PathBuf::from(path);
        given
            .is_absolute()
            .then(|| std::fs::canonicalize(&given).ok())
            .flatten()
            .filter(|p| p.is_file())
            .ok_or_else(|| {
                refused(format!(
                    "path {} is not an absolute path to a readable file",
                    given.display()
                ))
            })
    }
    pub(super) fn run(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
        let data = params.get("params").cloned().unwrap_or_else(|| json!({}));
        let max_source = ctx.config.script_max_source_bytes as usize;
        let root = match params.get("root").and_then(Value::as_str) {
            Some(path) => Some(
                // Already home-expanded by HandlerRegistry::dispatch.
                crate::handlers::script_fs::Roots::root_param(path).map_err(|message| {
                    CommandError::new(ErrorCode::ValidationError, format!("script.run: {message}"))
                        .with_hint("root is the existing directory fs reads and writes under.")
                })?,
            ),
            None => None,
        };
        let mut roots = module_roots(params, ctx.config)?;
        // One way to pass the program: code, the path of its file, or the name of a Text
        // datablock in the open file. The params are checked before any of them is read.
        let code_param = params.get("code").and_then(Value::as_str);
        let path_param = params.get("path").and_then(Value::as_str);
        let text_name = params.get("text").and_then(Value::as_str);
        let ways: Vec<&str> = [
            code_param.map(|_| "code"),
            path_param.map(|_| "path"),
            text_name.map(|_| "text"),
        ]
        .into_iter()
        .flatten()
        .collect();
        if ways.len() > 1 {
            let mut given = Vec::new();
            if code_param.is_some() {
                given.push("code".to_string());
            }
            if let Some(path) = path_param {
                given.push(format!("path '{path}'"));
            }
            if let Some(name) = text_name {
                given.push(format!("text '{name}'"));
            }
            let list = match ways.as_slice() {
                [a, b] => format!("{a} and {b}"),
                [a, b, c] => format!("{a}, {b} and {c}"),
                _ => ways.join(", "),
            };
            let word = if ways.len() == 2 { "both" } else { "all" };
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("script.run: {list} {word} given ({})", given.join(" and ")),
            )
            .with_hint(
                "Pass the program one way: code with the source, path with its file, or text with the name of a Text datablock in the open .blend.",
            ));
        }
        // The program's file: path runs it, errors name it, and its directory is a module root
        // for its relative imports.
        let entry = match path_param {
            Some(path) => Some(entry_path(path, root.as_deref())?),
            None => None,
        };
        // The program's source and the name errors report it by: <program> for code, the file
        // for path, the Text datablock for text.
        let (code, program, program_param) = match (code_param, &entry, text_name) {
            (Some(code), None, None) => (code.to_string(), "<program>".to_string(), "code"),
            (None, Some(path), None) => (
                std::fs::read_to_string(path).map_err(|error| {
                    CommandError::new(
                        ErrorCode::ValidationError,
                        format!(
                            "script.run: path '{}' is not readable: {error}",
                            path.display()
                        ),
                    )
                    .with_hint("Pass a readable UTF-8 .js file.")
                })?,
                path.to_string_lossy().into_owned(),
                "path",
            ),
            (None, None, Some(name)) => {
                let block = crate::handlers::texts::get(name).map_err(|message| {
                    CommandError::new(
                        ErrorCode::InternalError,
                        format!("script.run: reading bpy.data.texts failed: {message}"),
                    )
                })?;
                let Some(block) = block else {
                    return Err(CommandError::new(
                        ErrorCode::NotFound,
                        format!("script.run: no Text datablock named '{name}' in bpy.data.texts"),
                    )
                    .with_hint(
                        "text names a Text datablock of the open .blend; D.texts lists them, and session.open opens the file.",
                    ));
                };
                (block.source, block.meta.name, "text")
            }
            _ => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "script.run: no program: pass code, path or text",
                )
                .with_hint(
                    "code carries the source; path names its file (ba script FILE sends it); text names a Text datablock in the open .blend.",
                ));
            }
        };
        if code.len() > max_source {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "script.run: the program is {} bytes, over config.script_max_source_bytes {max_source}",
                    code.len()
                ),
            )
            .with_hint("Raise config.script_max_source_bytes, or split the program into modules (module_paths).")
            .with_details(json!({"bytes": code.len(), "script_max_source_bytes": max_source})));
        }
        if let Some(dir) = entry.as_deref().and_then(std::path::Path::parent)
            && !roots.0.iter().any(|root| root == dir)
        {
            roots.0.push(dir.to_path_buf());
        }
        let source = format!("{STUB}\n{code}");
        // The program was measured above; its source has the stub's line too.
        let (modules, loader) = script_modules::modules(
            &roots,
            entry.as_deref(),
            max_source + source.len() - code.len(),
        );
        let mut shape = Shape {
            detail: params
                .get("detail")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            result_file: ctx
                .state
                .scratch_dir
                .join(format!("script-result-{}.json", ctx.state.command_count)),
            program,
            program_param,
            program_line: 1,
            roots: roots.clone(),
        };
        loader.begin();
        // The program's imports are found and compiled before it runs; their errors are the
        // program's, as a syntax error is.
        let prepared = modules
            .prepare_entry(&source, "<program>", false)
            .map_err(|error| prepare_error(error, &shape))?;
        // The lowered program: its prologue, the stub, then the program's own lines.
        shape.program_line = prepared.line_offset() + 2;
        let fs = Arc::new(crate::handlers::script_fs::Roots {
            root,
            modules: roots.0,
            max_bytes: max_source as u64,
        });
        let written: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        // The budget is kept by the run's watcher ([`Budget`]), not the VM: the VM's clock counts
        // the commands' GPU admission waits.
        let limits = Limits {
            max_heap_bytes: Some(super::max_heap_mb(params) << 20),
            max_objects: Some(super::max_objects(params) as usize),
            max_strings: Some(super::max_strings(params) as usize),
            max_array_length: Some(super::max_array_length(params) as usize),
            max_output_bytes: Some(super::max_output_bytes(params) as usize),
            max_result_bytes: Some((super::max_result_mb(params) << 20) as usize),
            max_value_depth: Some(MAX_VALUE_DEPTH),
            max_source_bytes: Some(max_source.max(prepared.code().len())),
            // A limit stop's message names the setting that raises it.
            names: LimitNames {
                max_objects: Some("max_objects"),
                max_strings: Some("max_strings"),
                max_heap_bytes: Some("max_heap_mb"),
                max_result_bytes: Some("max_result_mb"),
            },
            ..Limits::default()
        };
        // Every command with a handler, except those that need the socket or would recurse.
        let commands: Vec<String> = ctx
            .registry
            .names()
            .into_iter()
            .filter(|name| ctx.registered_commands.contains(name))
            .filter(|name| name != "script.run" && !name.starts_with("job."))
            .collect();

        let started = Instant::now();
        let (budget_ms, budget_from) = super::budget(params, ctx.config);
        let budget = Arc::new(Budget {
            ms: budget_ms,
            from: budget_from,
            started,
            waits: Arc::default(),
            spent: AtomicBool::new(false),
        });
        rna::begin().map_err(crate::handlers::scene::shim_err)?;
        // The program runs on this thread, Blender's, so every RNA access is a direct call; its
        // host functions reach ctx through ACTIVE while it runs.
        let mut active = Active {
            ctx: (ctx as *mut CommandContext<'_>).cast(),
            stats: Stats::default(),
            run: RunState {
                atomic: params
                    .get("atomic")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                ..RunState::default()
            },
            program_line: shape.program_line,
        };
        let outcome = {
            let _guard = ActiveGuard;
            ACTIVE.with(|slot| slot.set(&mut active));
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute(
                    &prepared,
                    &modules,
                    shape.program_line,
                    data,
                    limits,
                    &commands,
                    (Arc::clone(&fs), Arc::clone(&written)),
                    Arc::clone(&budget),
                )
            }))
        };
        let imports = loader.stats();
        let mut run = std::mem::take(&mut active.run);
        run.warnings
            .extend(animated_write_warnings(&rna::animated_writes()));
        run.files.extend(
            written
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .cloned(),
        );
        // A file named by a call and also written by fs.write is listed once, in first-seen
        // order.
        let mut seen = std::collections::BTreeSet::new();
        run.files.retain(|file| seen.insert(file.clone()));
        let result = match outcome {
            Ok(Some(outcome)) => finish(
                outcome,
                active.stats,
                imports,
                &run,
                &shape,
                started,
                budget.waits.total(),
            ),
            // Stopped by the watcher: its budget, or a cancel.
            Ok(None) if budget.spent() => Err(budget.timed_out(&active.stats, &shape)),
            Ok(None) => Err(cancelled()),
            Err(_) => Err(CommandError::new(
                ErrorCode::InternalError,
                "the script VM panicked; the session is unaffected",
            )),
        };
        // Still inside the RNA table: a restore re-checks the program's handles.
        let result = after_run(ctx, &mut run, result);
        if rna::end() {
            ctx.state.dirty = true;
            crate::eval::mark(ctx.state, Pending::Tagged);
        }
        result
    }

    /// What a run that changed the scene changed (objects and materials: counts, a few names;
    /// other datablocks under `datablocks`) and the scene's problems after it, most severe
    /// first, each with its fix when one is known (the facts scene.validate reports).
    fn digest_into(ctx: &mut CommandContext<'_>, run: &RunState, value: &mut Value) {
        use crate::handlers::health;
        digest_changed(ctx, run, value);
        // What the run's last session.save warned the file loses on reopen, with the scene's
        // own problems.
        let mut issues = run.save_issues.clone();
        if let Ok(facts) = health::health_facts(ctx.engine, health::HEALTH_LIST_CAP) {
            crate::handlers::scene::push_health_issues(ctx.engine, &mut issues, &facts);
        }
        if let Some(problems) =
            crate::handlers::scene::problems(issues, Some("scene.validate lists all of them"))
        {
            value["problems"] = problems;
        }
    }

    fn digest_changed(ctx: &mut CommandContext<'_>, run: &RunState, value: &mut Value) {
        value["changed"] = describe_changes(ctx, run);
    }

    /// What the run changed: every datablock is hashed before the first change and again
    /// after the program, and the difference is grouped by kind. When the hashes could not be
    /// read on a run that changed the scene, the result says "touched, not verified".
    fn describe_changes(ctx: &mut CommandContext<'_>, run: &RunState) -> Value {
        let mut changed = json!({});
        let after_ids = if run.before_ids.is_some() {
            capture_ids_now(ctx)
        } else {
            None
        };
        match (&run.before_ids, after_ids) {
            (Some(before_ids), Some(after_ids)) => {
                let diff = crate::blend_digest::diff_id_digests(before_ids, &after_ids);
                merge_id_diff(&mut changed, &diff, 10);
            }
            _ => changed["status"] = json!("touched, not verified"),
        }
        changed
    }

    /// Fold a datablock diff into the compact `changed` block: objects and materials with
    /// counts and capped names, every other kind under `datablocks`.
    fn merge_id_diff(changed: &mut Value, diff: &crate::blend_digest::IdDigestDiff, cap: usize) {
        fn section(names: Option<&crate::blend_digest::IdDigestCategory>, cap: usize) -> Value {
            let names = names.cloned().unwrap_or_default();
            let listed = |values: &[String]| -> Value {
                json!(values.iter().take(cap).cloned().collect::<Vec<_>>())
            };
            let mut block = Map::new();
            block.insert("added".into(), json!(names.added.len()));
            block.insert("removed".into(), json!(names.removed.len()));
            block.insert("changed".into(), json!(names.changed.len()));
            if !names.added.is_empty() {
                block.insert("added_names".into(), listed(&names.added));
            }
            if !names.removed.is_empty() {
                block.insert("removed_names".into(), listed(&names.removed));
            }
            if !names.changed.is_empty() {
                block.insert("changed_names".into(), listed(&names.changed));
            }
            Value::Object(block)
        }

        changed["objects"] = section(diff.category("objects"), cap);
        changed["materials"] = section(diff.category("materials"), cap);
        let mut datablocks = Map::new();
        for (category, names) in &diff.categories {
            if category == &"objects" || category == &"materials" {
                continue;
            }
            datablocks.insert((*category).into(), section(Some(names), cap));
        }
        if !datablocks.is_empty() {
            changed["datablocks"] = Value::Object(datablocks);
        }
    }

    /// How the result is shaped: compact by default.
    struct Shape {
        detail: bool,
        /// Where a result over MAX_RESULT_BYTES is written: the session's scratch dir, which goes
        /// with the session.
        result_file: std::path::PathBuf,
        /// The program's name in errors: its file, its Text datablock, else <program>.
        program: String,
        /// The parameter the program came from (code, path or text), for a fix to name.
        program_param: &'static str,
        /// The line of the run's source the program's first line is.
        program_line: u32,
        /// The module paths, which module names in errors are relative to.
        roots: Roots,
    }

    /// An exact save of the scene at `path`: the pre-run copy a rollback reopens.
    fn save_scene_file(
        ctx: &mut CommandContext<'_>,
        path: &std::path::Path,
    ) -> Result<u64, CommandError> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        ctx.engine
            .file_save_exact(path)
            .map_err(crate::handlers::scene::shim_err)
    }

    /// A file's bytes mapped read-only: read where they are, never copied.
    struct MappedFile {
        ptr: *mut libc::c_void,
        len: usize,
    }

    impl MappedFile {
        fn open(path: &std::path::Path) -> Option<Self> {
            use std::os::fd::AsRawFd;
            let file = std::fs::File::open(path).ok()?;
            let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
            if len == 0 {
                return None;
            }
            // SAFETY: a private read-only mapping of a file this run wrote and nothing else
            // writes while it is mapped; the descriptor may close once mapped.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    file.as_raw_fd(),
                    0,
                )
            };
            (ptr != libc::MAP_FAILED).then_some(Self { ptr, len })
        }

        fn bytes(&self) -> &[u8] {
            // SAFETY: ptr maps len readable bytes for as long as self lives.
            unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
        }
    }

    impl Drop for MappedFile {
        fn drop(&mut self) {
            // SAFETY: unmaps exactly the mapping open made.
            unsafe { libc::munmap(self.ptr, self.len) };
        }
    }

    /// The bytes of an exact save of the scene, as it would be at `name` in the session's scratch dir,
    /// kept in memory.
    fn save_scene(ctx: &mut CommandContext<'_>, name: &str) -> Result<Vec<u8>, CommandError> {
        ctx.engine
            .file_save_exact_bytes(ctx.state.scratch_dir.join(name))
            .map_err(crate::handlers::scene::shim_err)
    }

    /// Restore the scene from an exact copy, keeping the session's own file path.
    fn open_scene(
        ctx: &mut CommandContext<'_>,
        path: &std::path::Path,
    ) -> Result<(), CommandError> {
        let keep = ctx.engine.file_path();
        ctx.engine
            .file_open_copy(path)
            .map_err(crate::handlers::scene::shim_err)?;
        let _ = ctx
            .engine
            .file_set_filepath((!keep.is_empty()).then_some(keep.as_str()));
        ctx.state.dirty = true;
        ctx.state.eval_pending = None;
        // Every RNA handle the program holds is checked again before its next use.
        rna::sync(true);
        Ok(())
    }

    /// Warnings, written files and previews of a call's result, for the run's compact summary.
    fn collect(run: &mut RunState, cmd: &str, value: &Value) {
        match cmd {
            "session.open" => {
                run.replaced = Some(json!({"command": cmd, "path": value["path"]}));
            }
            "snapshot.restore" => {
                run.replaced = Some(json!({"command": cmd, "name": value["name"]}));
            }
            "session.reset" => run.replaced = Some(json!({"command": cmd})),
            _ => {}
        }
        if cmd == "session.save" {
            run.save_issues = value["problems"]["top"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if let Some(path) = value["path"].as_str()
                && !run.saved.iter().any(|f| f == path)
            {
                run.saved.push(path.to_string());
            }
        }
        if let Some(warnings) = value.get("warnings").and_then(Value::as_array) {
            for w in warnings.iter().filter_map(Value::as_str) {
                let line = format!("{cmd}: {w}");
                if run.warnings.len() < 20 && !run.warnings.contains(&line) {
                    run.warnings.push(line);
                }
            }
        }
        if let Some(path) = value["preview"]["path"].as_str()
            && !run.previews.iter().any(|f| f == path)
        {
            run.previews.push(path.to_string());
        }
        // A call whose path is an input or internal scratch, not a file it wrote for the
        // caller: session.open reads a .blend, snapshot.save writes one in the scratch dir.
        const NOT_WRITTEN: [&str; 7] = [
            "session.open",
            "snapshot.save",
            "snapshot.restore",
            "asset.library",
            "asset.import",
            "asset.load",
            "asset.catalog",
        ];
        if NOT_WRITTEN.contains(&cmd) {
            return;
        }
        const FILES: [&str; 6] = [".png", ".jpg", ".jpeg", ".exr", ".mp4", ".blend"];
        for key in ["path", "out_path", "mp4", "video", "video_path"] {
            if let Some(path) = value.get(key).and_then(Value::as_str)
                && FILES
                    .iter()
                    .any(|ext| path.to_ascii_lowercase().ends_with(ext))
                && run.files.len() < 20
                && !run.files.iter().any(|f| f == path)
            {
                run.files.push(path.to_string());
            }
        }
    }

    /// One ba call from the program, run here on the actor thread.
    fn call(
        ctx: &mut CommandContext<'_>,
        cmd: &str,
        mut params: Value,
        location: Option<(u32, u32)>,
        stats: &mut Stats,
    ) -> Result<Value, CommandError> {
        let started = Instant::now();
        // A background job is a client's handle on a call, not something a program can wait on:
        // the daemon would run it in line with this script and block the run for its duration.
        if params.get("background") == Some(&Value::Bool(true)) {
            let error = background_refused(cmd);
            record(
                stats,
                cmd,
                &Err::<Value, CommandError>(error.clone()),
                location,
                started,
            );
            return Err(error);
        }
        let result = ba_spec::deprecated::canonicalize(cmd, &mut params)
            .map_err(|message| {
                CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Invalid parameters for '{cmd}': {message}"),
                )
                .with_hint(format!(
                    "Run `ba describe {cmd}` to see the parameter names."
                ))
            })
            .and_then(|warnings| {
                // The program gets full results; a call can still ask for the compact one.
                if params.get("detail").is_none()
                    && ctx.registry.get(cmd).is_some_and(ba_spec::accepts_detail)
                    && let Some(map) = params.as_object_mut()
                {
                    map.insert("detail".into(), Value::Bool(true));
                }
                let mut value = handlers().dispatch(
                    cmd,
                    &params,
                    ctx.engine,
                    ctx.state,
                    ctx.config,
                    ctx.registry,
                )?;
                ba_spec::deprecated::attach_warnings(&mut value, &warnings);
                Ok(value)
            });
        record(stats, cmd, &result, location, started);
        result
    }

    fn cancelled() -> CommandError {
        CommandError::new(ErrorCode::JobCancelled, "script.run cancelled")
    }

    /// A background job is the client's handle on a top-level call; inside a program the call
    /// would only block the run for its whole duration, so naming one is a parameter mistake.
    fn background_refused(cmd: &str) -> CommandError {
        CommandError::new(
            ErrorCode::ValidationError,
            "background: true is only supported on top-level CLI/MCP calls, not inside script.run",
        )
        .with_hint(format!(
            "Run 'ba {cmd} --background true' at the top level (or the MCP tool with background: true), then job.wait for the result; a call inside script.run always runs synchronously, so drop background here."
        ))
    }

    fn record<T>(
        stats: &mut Stats,
        cmd: &str,
        result: &Result<T, CommandError>,
        location: Option<(u32, u32)>,
        started: Instant,
    ) {
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        stats.count += 1;
        stats.ms += ms;
        let entry = stats.commands.entry(cmd.to_string()).or_default();
        entry.0 += 1;
        entry.2 += ms;
        if let Err(error) = result {
            entry.1 += 1;
            if stats.first_error.is_none() {
                let mut first =
                    json!({"command": cmd, "code": error.code.as_str(), "message": error.message});
                if let Some(hint) = &error.fix_hint {
                    first["fix_hint"] = json!(hint);
                }
                if let Some(details) = &error.details {
                    first["details"] = details.clone();
                }
                if let Some((line, column)) = location {
                    first["line"] = json!(line);
                    first["column"] = json!(column);
                }
                stats.first_error = Some(first);
            }
            stats.last_error = Some((format!("{cmd}: {}", error.message), error.clone()));
        }
    }

    /// Replace a mesh object's geometry from flat arrays (xyz per vertex; face vertex
    /// indices and per-face sizes), without JSON.
    fn mesh_upload(ctx: &mut CommandContext<'_>, mesh: &MeshArrays) -> Result<Value, CommandError> {
        let invalid = |message: &str| bulk_invalid("bulk.mesh_upload", message);
        if !mesh.positions.len().is_multiple_of(3) {
            return Err(invalid("positions length must be a multiple of 3"));
        }
        let corners: i64 = mesh.face_sizes.iter().map(|size| i64::from(*size)).sum();
        if mesh.face_sizes.iter().any(|size| *size < 3)
            || corners != mesh.face_vertices.len() as i64
        {
            return Err(invalid(
                "face_sizes must be at least 3 each and sum to face_vertices' length",
            ));
        }
        let vertices = (mesh.positions.len() / 3) as i64;
        if mesh
            .face_vertices
            .iter()
            .any(|index| i64::from(*index) >= vertices || *index < 0)
        {
            return Err(invalid("face_vertices holds an index outside positions"));
        }
        ctx.state.dirty = true;
        ctx.engine
            .mesh_upload(
                &mesh.object,
                &mesh.positions,
                &mesh.face_vertices,
                &mesh.face_sizes,
                mesh.smooth,
            )
            .map_err(crate::handlers::scene::shim_err)?;
        if !mesh.smooth {
            crate::handlers::mesh::set_smooth(ctx.engine, &mesh.object, false)?;
        }
        Ok(json!({"object": mesh.object, "vertices": vertices, "polygons": mesh.face_sizes.len()}))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute(
        prepared: &PreparedEntry,
        modules: &Modules,
        program_line: u32,
        data: Value,
        limits: Limits,
        commands: &[String],
        fs: (Arc<crate::handlers::script_fs::Roots>, Written),
        budget: Arc<Budget>,
    ) -> Option<Outcome> {
        let fs = fs_object(fs.0, fs.1);
        let bulk = bulk();
        let mut ba = namespace("", commands);
        // Also ba.bulk: agents look for everything under ba.
        if let HostValue::Object(entries) = &mut ba {
            entries.push(("bulk".into(), bulk.clone()));
            entries.push(("describe".into(), HostValue::Function(describe_fn())));
            entries.push(("search".into(), HostValue::Function(search_fn())));
        }
        let data = HostValue::from_json(&data);
        let rna = rna_functions();
        let program = Runtime::make()
            .globals(move |_| {
                [
                    ("ba", ba.clone()),
                    ("bulk", bulk.clone()),
                    ("params", data.clone()),
                    ("__rna", rna.clone()),
                    ("fs", fs.clone()),
                ]
            })
            .extension(modules.clone())
            .limits(limits)
            .offload(false)
            .program_lines(program_line, u32::MAX)
            .program(prepared.code(), &prepared.program_options());
        // A cancelled run (job.cancel, its client gone, daemon shutdown) or one whose budget is
        // spent: the program computes on this thread, so a watcher stops it at its next step; host
        // calls check the same themselves.
        let _watch = RunWatch::start(
            crate::handlers::jobs::cancel_check(),
            Arc::clone(&budget),
            program.suspender(),
        );
        let waits = Arc::clone(&budget.waits);
        with_budget(budget, || {
            crate::handlers::gpu::with_admission_wait(waits, || {
                match block_on(program.run_resumable_async()) {
                    Ok(RunOutcome::Done(outcome)) => Some(outcome),
                    Ok(RunOutcome::Suspended(_)) | Err(_) => None,
                }
            })
        })
    }

    fn specs() -> &'static ba_spec::SpecRegistry {
        static SPECS: OnceLock<ba_spec::SpecRegistry> = OnceLock::new();
        SPECS.get_or_init(ba_spec::SpecRegistry::load_all)
    }

    /// ba.describe(name, {full?}): what ba describe NAME --json prints (the short form), or
    /// with full: true the whole spec.
    fn describe_fn() -> HostFunction {
        HostFunction::new(move |args, _| {
            let name = match args.first() {
                Some(HostValue::String(s)) => s.to_string_lossy().into_owned(),
                _ => String::new(),
            };
            let full = args
                .get(1)
                .and_then(HostValue::to_json)
                .and_then(|options| options.get("full").and_then(Value::as_bool))
                .unwrap_or(false);
            let registry = specs();
            let Some(spec) = registry.describable(&name) else {
                let nearest = ba_spec::search::nearest(registry, &name);
                let error = CommandError::new(ErrorCode::NotFound, format!("no command '{name}'"))
                    .with_hint(format!(
                        "Nearest: {}; ba.search(words) finds commands.",
                        nearest.join(", ")
                    ))
                    .with_details(json!({"nearest": nearest}));
                with_session(|_, stats| {
                    stats.last_error =
                        Some((format!("ba.describe: {}", error.message), error.clone()));
                });
                return Err(error_value("ba.describe", &error));
            };
            let value = if full {
                let mut value = serde_json::to_value(spec).unwrap_or(Value::Null);
                if registry.script_function(&name).is_none() {
                    value["mcp_name"] = json!(spec.mcp_tool_name());
                }
                value
            } else {
                let more = format!("More: ba.describe('{}', {{full: true}})", spec.name);
                ba_spec::describe::short_value(spec, &more)
            };
            Ok(HostValue::from_json(&value))
        })
    }

    /// ba.search(words): what ba search WORDS --json prints: {query, count, matches: [{name,
    /// category, summary}], nearest when nothing matched}.
    fn search_fn() -> HostFunction {
        HostFunction::new(move |args, _| {
            let query = match args.first() {
                Some(HostValue::String(s)) => s.to_string_lossy().into_owned(),
                _ => String::new(),
            };
            let registry = specs();
            let found = ba_spec::search::search(registry, &query);
            let mut value = json!({
                "query": query,
                "count": found.len(),
                "matches": found
                    .iter()
                    .map(|spec| json!({
                        "name": spec.name,
                        "category": spec.category,
                        "summary": ba_spec::describe::first_sentence(&spec.summary),
                    }))
                    .collect::<Vec<_>>(),
            });
            if found.is_empty() {
                value["nearest"] = json!(ba_spec::search::nearest(registry, &query));
            }
            Ok(HostValue::from_json(&value))
        })
    }

    /// The module paths: module_paths, else config.script_module_paths.
    fn module_roots(params: &Value, config: &ba_protocol::BaConfig) -> Result<Roots, CommandError> {
        let paths: Vec<std::path::PathBuf> =
            match params.get("module_paths").and_then(Value::as_array) {
                // Already home-expanded by HandlerRegistry::dispatch.
                Some(list) => list
                    .iter()
                    .filter_map(Value::as_str)
                    .map(std::path::PathBuf::from)
                    .collect(),
                None => config.script_module_paths.clone(),
            };
        Roots::new(&paths).map_err(|message| {
            CommandError::new(ErrorCode::ValidationError, format!("script.run: {message}"))
                .with_hint(
                    "module_paths (or config.script_module_paths) must name existing directories.",
                )
        })
    }

    /// The run's budget (timeout_ms): its wall time less what its commands waited for GPU
    /// admission (slot and VRAM), which the caller does not control. Kept by ba, not by the VM,
    /// whose clock cannot leave the waits out.
    pub(super) struct Budget {
        ms: u64,
        from: &'static str,
        started: Instant,
        waits: Arc<crate::handlers::gpu::AdmissionWait>,
        spent: AtomicBool,
    }

    impl Budget {
        /// True once the run's own work reached the budget, and from then on.
        fn spent(&self) -> bool {
            if !self.spent.load(Ordering::SeqCst) {
                let work = self.started.elapsed().saturating_sub(self.waits.total());
                if work >= Duration::from_millis(self.ms) {
                    self.spent.store(true, Ordering::SeqCst);
                }
            }
            self.spent.load(Ordering::SeqCst)
        }

        /// The TIMEOUT of a run stopped by its budget, the elapsed time split into its own work
        /// and the GPU admission wait left out of it.
        fn timed_out(&self, stats: &Stats, shape: &Shape) -> CommandError {
            let elapsed = self.started.elapsed();
            let waited = self.waits.total().min(elapsed);
            let ms = |d: Duration| round3(d.as_secs_f64() * 1000.0);
            let (budget, from) = (self.ms, self.from);
            let raise = match from {
                "timeout_ms" => "pass a larger timeout_ms",
                _ => "pass timeout_ms, or raise config.default_timeout_ms (config.set)",
            };
            let errors: u64 = stats.commands.values().map(|c| c.1).sum();
            CommandError::new(
                ErrorCode::Timeout,
                format!(
                    "{}: its own work reached its budget, {from} = {budget} ms: {} ms elapsed, of which {} ms waiting for GPU admission (not counted).",
                    shape.program,
                    ms(elapsed),
                    ms(waited),
                ),
            )
            .with_hint(format!(
                "{raise}. Waiting for GPU admission does not count; only this budget stops a run: the client waits as long as it works."
            ))
            .with_details(json!({
                "kind": "TimeoutExceeded",
                "timeout_ms": budget,
                "timeout_from": from,
                "elapsed_ms": ms(elapsed),
                "gpu_wait_ms": ms(waited),
                "work_ms": ms(elapsed - waited),
                "summary": {"calls": stats.count, "errors": errors},
            }))
        }
    }

    thread_local! {
        /// The budget of the run on this thread, for its host calls.
        static BUDGET: std::cell::RefCell<Option<Arc<Budget>>> = const { std::cell::RefCell::new(None) };
    }

    fn with_budget<T>(budget: Arc<Budget>, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<Arc<Budget>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                BUDGET.with(|b| *b.borrow_mut() = self.0.take());
            }
        }
        let _restore = Restore(BUDGET.with(|b| b.borrow_mut().replace(budget)));
        f()
    }

    /// The run on this thread is to stop: cancelled, or its budget spent.
    fn run_stopped() -> bool {
        crate::handlers::jobs::is_cancelled()
            || BUDGET.with(|b| b.borrow().as_ref().is_some_and(|b| b.spent()))
    }

    /// A thread that suspends the run once it is cancelled or its budget is spent; it ends with
    /// the run.
    struct RunWatch {
        done: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl RunWatch {
        fn start(
            cancelled: impl Fn() -> bool + Send + 'static,
            budget: Arc<Budget>,
            suspender: Suspender,
        ) -> Self {
            let done = Arc::new(AtomicBool::new(false));
            let watching = Arc::clone(&done);
            let thread = std::thread::Builder::new()
                .name("ba-script-watch".into())
                .spawn(move || {
                    while !watching.load(Ordering::Relaxed) {
                        // A suspend is refused while a host call runs; the call checks the same.
                        if (cancelled() || budget.spent()) && suspender.suspend(None).is_ok() {
                            return;
                        }
                        std::thread::sleep(CANCEL_POLL);
                    }
                })
                .ok();
            Self { done, thread }
        }
    }

    impl Drop for RunWatch {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct Unpark(std::thread::Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    /// Drive the future on this thread to its end. A cancelled run ends too, never abandoned:
    /// the [`RunWatch`] suspends it at its next step (host calls check the flag and fail),
    /// and dropping it unanswered would leave that suspend, and the actor joining the watcher,
    /// waiting forever.
    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
            std::thread::park_timeout(CANCEL_POLL);
        }
    }

    /// The `ba` global: `ba.<category>.<command>(params)` for every callable command, as
    /// plain objects, so a name that is not a command reads as undefined.
    fn namespace(prefix: &str, commands: &[String]) -> HostValue {
        let mut keys: Vec<&str> = commands
            .iter()
            .filter_map(|name| name.strip_prefix(prefix)?.split('.').next())
            .collect();
        keys.dedup();
        HostValue::Object(
            keys.into_iter()
                .map(|key| {
                    let name = format!("{prefix}{key}");
                    let value = if commands.contains(&name) {
                        HostValue::Function(command_fn(name))
                    } else {
                        namespace(&format!("{name}."), commands)
                    };
                    (key.into(), value)
                })
                .collect(),
        )
    }

    /// A command as a function of the program: it runs at the call, in order, and the program
    /// gets a promise of its result.
    fn command_fn(cmd: String) -> HostFunction {
        HostFunction::new(move |args, call| {
            let params = match args.first() {
                None | Some(HostValue::Undefined) | Some(HostValue::Null) => json!({}),
                Some(value) => value.to_json().unwrap_or(Value::Null),
            };
            let location = program_location(call.location());
            // The pre-run state is kept before the first call that can change the scene (its
            // spec's scene_write for these parameters): a call that cannot leaves nothing to
            // roll back, and a run of only such calls keeps no copy and digests nothing.
            let mut writes = true;
            let result = with_session(|ctx, _| {
                if run_stopped() {
                    return Err(cancelled());
                }
                writes = ctx
                    .registry
                    .get(&cmd)
                    .is_none_or(|spec| spec.writes_scene(&params));
                Ok(writes)
            })
            .map(|ready| ready.and_then(prepare))
            .and_then(|ready| {
                with_session(|ctx, stats| {
                    ready?;
                    // The command sees the script's RNA writes; a mutating one may change or
                    // free anything the script holds handles to.
                    note_rna_writes(ctx);
                    let result = self::call(ctx, &cmd, params, location, stats);
                    if writes {
                        // These replace the file: a handle the program holds into the old one is
                        // stale, so every later use says so instead of reading the new file.
                        if matches!(
                            cmd.as_str(),
                            "session.open" | "session.reset" | "snapshot.restore"
                        ) {
                            rna::file_replaced();
                        } else {
                            rna::sync(true);
                        }
                    }
                    result
                })
            });
            if let Some(Ok(value)) = &result {
                with_run(|_, run| collect(run, &cmd, value));
            }
            let value = match result {
                Some(Ok(value)) => Ok(HostValue::from_json(&value)),
                Some(Err(error)) if error.code == ErrorCode::JobCancelled => {
                    Err(HostValue::Interrupt)
                }
                Some(Err(error)) => Err(error_value(&cmd, &error)),
                None => Err(not_serving(&cmd)),
            };
            psychoscript::Returned::Pending(Box::pin(std::future::ready(value)))
        })
    }

    fn not_serving(name: &str) -> HostValue {
        HostValue::Error(Box::new(HostError::new(format!(
            "{name}: the session is no longer serving this script"
        ))))
    }

    /// Run a bulk.* call's work with the session and turn its reply into the program's value.
    /// A read-only one (bulk.vertex_group_weights) keeps the pre-run state unsaved and the
    /// scene clean: it reads the mesh and changes nothing.
    fn host_call(
        name: &'static str,
        location: Option<(u32, u32)>,
        work: HostWork,
    ) -> Result<HostValue, HostValue> {
        let location = program_location(location);
        // Whether the function changes the scene: its spec's scene_write.
        let write = with_session(|ctx, _| {
            ctx.registry
                .script_function(name)
                .is_none_or(|spec| spec.writes_scene(&Value::Null))
        })
        .unwrap_or(true);
        // Not inside with_session: prepare reaches the run the same way.
        let ready = if run_stopped() {
            Err(cancelled())
        } else if write {
            prepare(true)
        } else {
            Ok(())
        };
        let result = with_session(|ctx, stats| {
            let started = Instant::now();
            let result = if let Err(error) = ready {
                Err(error)
            } else {
                if write {
                    note_rna_writes(ctx);
                    ctx.state.dirty = true;
                }
                let result = work(ctx);
                rna::sync(write);
                result
            };
            record(stats, name, &result, location, started);
            result
        });
        match result {
            Some(Ok(Reply::Json(value))) => Ok(HostValue::from_json(&value)),
            Some(Ok(Reply::Weights { vertices, groups })) => Ok(HostValue::Object(vec![
                ("vertices".into(), HostValue::from(vertices as f64)),
                (
                    "groups".into(),
                    HostValue::Array(
                        groups
                            .into_iter()
                            .map(|(group, weights)| {
                                Some(HostValue::Object(vec![
                                    ("name".into(), HostValue::from(group.as_str())),
                                    (
                                        "weights".into(),
                                        HostValue::TypedArray(TypedArray::from_f32(&weights)),
                                    ),
                                ]))
                            })
                            .collect(),
                    ),
                ),
            ])),
            Some(Err(error)) if error.code == ErrorCode::JobCancelled => Err(HostValue::Interrupt),
            Some(Err(error)) => Err(error_value(name, &error)),
            None => Err(not_serving(name)),
        }
    }

    /// The `bulk` global: calls that take or give typed arrays, each argument checked against its
    /// spec (ba describe bulk.<name>) before it reaches the session.
    fn bulk() -> HostValue {
        let upload = HostFunction::new(move |args, call| {
            let mesh = bulk_arg("bulk.mesh_upload", args.first()).map(mesh_arrays);
            host_call(
                "bulk.mesh_upload",
                call.location(),
                Box::new(move |ctx| {
                    mesh.and_then(|mesh| mesh_upload(ctx, &mesh))
                        .map(Reply::Json)
                }),
            )
        });
        let vertex_groups = HostFunction::new(move |args, call| {
            let parsed = bulk_arg("bulk.vertex_groups", args.first()).and_then(vertex_group_arrays);
            host_call(
                "bulk.vertex_groups",
                call.location(),
                Box::new(move |ctx| {
                    let (object, groups, remove, clear) = parsed?;
                    crate::handlers::mesh::apply_vertex_groups(
                        ctx.engine, &object, &groups, &remove, clear,
                    )
                    .map(Reply::Json)
                }),
            )
        });
        let weights = HostFunction::new(move |args, call| {
            let parsed = bulk_arg("bulk.vertex_group_weights", args.first()).map(|arg| {
                let only = arg.get("groups").map(|_| strings(arg.get("groups")));
                (string_field(arg, "object"), only)
            });
            host_call(
                "bulk.vertex_group_weights",
                call.location(),
                Box::new(move |ctx| {
                    let (object, only) = parsed?;
                    let listed = crate::handlers::mesh::apply_vertex_groups(
                        ctx.engine,
                        &object,
                        &[],
                        &[],
                        false,
                    )?;
                    let vertices = listed["vertices"].as_u64().unwrap_or(0) as usize;
                    let names: Vec<String> = match only {
                        Some(names) => names,
                        None => listed["groups"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|g| g["name"].as_str().map(str::to_string))
                            .collect(),
                    };
                    let mut groups: Vec<(String, Vec<f32>)> = Vec::with_capacity(names.len());
                    for name in names {
                        let weights = ctx
                            .engine
                            .vertex_group_weights(&object, &name, vertices)
                            .map_err(crate::handlers::scene::shim_err)?;
                        groups.push((name, weights));
                    }
                    Ok(Reply::Weights { vertices, groups })
                }),
            )
        });
        HostValue::Object(vec![
            ("mesh_upload".into(), HostValue::Function(upload)),
            ("vertex_groups".into(), HostValue::Function(vertex_groups)),
            ("vertex_group_weights".into(), HostValue::Function(weights)),
        ])
    }

    /// error_value names the function, so the message does not.
    fn bulk_invalid(name: &str, message: &str) -> CommandError {
        CommandError::new(ErrorCode::ValidationError, message)
            .with_hint(format!("Run ba describe {name} --full for its arguments."))
    }

    /// A bulk.* call's argument, once it matches the function's params_schema.
    fn bulk_arg<'v>(name: &str, arg: Option<&'v HostValue>) -> Result<&'v HostValue, CommandError> {
        let spec = specs()
            .script_function(name)
            .expect("every bulk.* function has a spec");
        let arg = arg.unwrap_or(&HostValue::Undefined);
        conform(arg, &spec.params_schema, "argument").map_err(|m| bulk_invalid(name, &m))?;
        Ok(arg)
    }

    /// Check a value against the schema subset the bulk.* specs use (type, with the typed-array
    /// types by constructor name; enum; required, properties and no other keys; items). An
    /// undefined property is an absent one, as in JavaScript.
    fn conform(value: &HostValue, schema: &Value, path: &str) -> Result<(), String> {
        let types: Vec<&str> = match schema.get("type") {
            Some(Value::String(name)) => vec![name.as_str()],
            Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let allowed = schema.get("enum").and_then(Value::as_array);
        let matches = types.iter().any(|name| is_type(value, name))
            && allowed.is_none_or(|allowed| {
                allowed.iter().any(|item| {
                    item.as_str()
                        .is_some_and(|item| value.as_str() == Some(item))
                })
            });
        if !matches {
            return Err(format!(
                "{path}: expected {}, got {}",
                shape(schema),
                host_kind(value)
            ));
        }
        let child = |key: &str| {
            if path == "argument" {
                key.to_string()
            } else {
                format!("{path}.{key}")
            }
        };
        match value {
            HostValue::Object(fields) => {
                let properties = schema.get("properties").and_then(Value::as_object);
                let given = |key: &str| {
                    fields
                        .iter()
                        .any(|(k, v)| k == key && !matches!(v, HostValue::Undefined))
                };
                for key in schema["required"].as_array().into_iter().flatten() {
                    let key = key.as_str().unwrap_or_default();
                    if !given(key) {
                        let expected = properties.map(|p| shape(&p[key])).unwrap_or_default();
                        return Err(format!("{}: missing, expected {expected}", child(key)));
                    }
                }
                for (key, field) in fields {
                    if matches!(field, HostValue::Undefined) {
                        continue;
                    }
                    let key = key.to_string_lossy();
                    let Some(property) = properties.and_then(|p| p.get(key.as_ref())) else {
                        return Err(format!(
                            "{}: not accepted, {path} is {}",
                            child(&key),
                            shape(schema)
                        ));
                    };
                    conform(field, property, &child(&key))?;
                }
            }
            HostValue::Array(items) => {
                if let Some(item) = schema.get("items") {
                    for (i, value) in items.iter().enumerate() {
                        let value = value.as_ref().unwrap_or(&HostValue::Undefined);
                        conform(value, item, &format!("{path}[{i}]"))?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn is_type(value: &HostValue, name: &str) -> bool {
        match (name, value) {
            ("object", HostValue::Object(_))
            | ("array", HostValue::Array(_))
            | ("string", HostValue::String(_))
            | ("boolean", HostValue::Bool(_)) => true,
            ("number", HostValue::Number(n)) => n.is_finite(),
            (name, HostValue::TypedArray(array)) => array.kind().name() == name,
            _ => false,
        }
    }

    /// What a value is, for "got ...".
    fn host_kind(value: &HostValue) -> &'static str {
        match value {
            HostValue::Undefined => "undefined",
            HostValue::Null => "null",
            HostValue::Bool(_) => "a boolean",
            HostValue::Number(n) if n.is_finite() => "a number",
            HostValue::Number(_) => "a non-finite number",
            HostValue::String(_) => "a string",
            HostValue::Array(_) => "an array",
            HostValue::Object(_) => "an object",
            HostValue::TypedArray(array) => array.kind().name(),
            _ => "another kind of value",
        }
    }

    /// A schema as the JavaScript value it asks for: {name: string, indices?: Int32Array},
    /// [string], "REPLACE" | "ADD", Float32Array | number.
    fn shape(schema: &Value) -> String {
        if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
            return allowed
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(" | ");
        }
        let one = |name: &str| match name {
            "object" => {
                let required: Vec<&str> = schema["required"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let keys: Vec<String> = schema["properties"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(key, property)| {
                        let mark = if required.contains(&key.as_str()) {
                            ""
                        } else {
                            "?"
                        };
                        format!("{key}{mark}: {}", shape(property))
                    })
                    .collect();
                format!("{{{}}}", keys.join(", "))
            }
            "array" => format!("[{}]", schema.get("items").map(shape).unwrap_or_default()),
            other => other.to_string(),
        };
        match schema.get("type") {
            Some(Value::String(name)) => one(name),
            Some(Value::Array(names)) => names
                .iter()
                .filter_map(Value::as_str)
                .map(one)
                .collect::<Vec<_>>()
                .join(" | "),
            _ => "any value".into(),
        }
    }

    fn string_field(arg: &HostValue, key: &str) -> String {
        arg.get(key)
            .and_then(HostValue::as_str)
            .unwrap_or_default()
            .to_string()
    }

    /// A checked array of strings; empty when absent.
    fn strings(value: Option<&HostValue>) -> Vec<String> {
        match value {
            Some(HostValue::Array(items)) => items
                .iter()
                .flatten()
                .filter_map(HostValue::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        }
    }

    type VertexGroupArgs = (
        String,
        Vec<crate::handlers::mesh::GroupWeights>,
        Vec<String>,
        bool,
    );

    /// The checked argument of `bulk.vertex_groups`: one number as weights needs indices.
    fn vertex_group_arrays(arg: &HostValue) -> Result<VertexGroupArgs, CommandError> {
        let mode_of = |value: Option<&HostValue>| match value.and_then(HostValue::as_str) {
            Some("REPLACE") => Some(0),
            Some("ADD") => Some(1),
            Some("SUBTRACT") => Some(2),
            _ => None,
        };
        let default_mode = mode_of(arg.get("mode")).unwrap_or(0);
        let mut groups = Vec::new();
        if let Some(HostValue::Array(items)) = arg.get("groups") {
            for (i, item) in items.iter().flatten().enumerate() {
                let indices = typed(item.get("indices"), TypedKind::I32, i32::from_le_bytes)
                    .unwrap_or_default();
                let weights = match item.get("weights") {
                    Some(HostValue::Number(_)) if indices.is_empty() => {
                        return Err(bulk_invalid(
                            "bulk.vertex_groups",
                            &format!(
                                "groups[{i}].weights: one number needs indices (an Int32Array of at least one vertex); without them, a Float32Array of one weight per vertex"
                            ),
                        ));
                    }
                    Some(HostValue::Number(n)) => vec![*n as f32],
                    value => typed(value, TypedKind::F32, f32::from_le_bytes).unwrap_or_default(),
                };
                groups.push(crate::handlers::mesh::GroupWeights {
                    name: string_field(item, "name"),
                    indices,
                    weights,
                    mode: mode_of(item.get("mode")).unwrap_or(default_mode),
                });
            }
        }
        let remove = strings(arg.get("remove"));
        let clear = matches!(arg.get("clear"), Some(HostValue::Bool(true)));
        Ok((string_field(arg, "object"), groups, remove, clear))
    }

    /// The checked argument of `bulk.mesh_upload`.
    fn mesh_arrays(arg: &HostValue) -> MeshArrays {
        let field = |key: &str| arg.get(key);
        MeshArrays {
            object: string_field(arg, "object"),
            positions: typed(field("positions"), TypedKind::F32, f32::from_le_bytes)
                .unwrap_or_default(),
            face_vertices: typed(field("face_vertices"), TypedKind::I32, i32::from_le_bytes)
                .unwrap_or_default(),
            face_sizes: typed(field("face_sizes"), TypedKind::I32, i32::from_le_bytes)
                .unwrap_or_default(),
            smooth: matches!(field("smooth"), Some(HostValue::Bool(true))),
        }
    }

    /// A typed array of `kind`, copied out of the program's buffer once.
    fn typed<T>(
        value: Option<&HostValue>,
        kind: TypedKind,
        read: fn([u8; 4]) -> T,
    ) -> Option<Vec<T>> {
        match value {
            Some(HostValue::TypedArray(array)) if array.kind() == kind => {
                Some(array.with_bytes(|bytes| {
                    bytes.as_chunks::<4>().0.iter().map(|b| read(*b)).collect()
                }))
            }
            _ => None,
        }
    }

    /// A failed command as a catchable Error carrying the wire error's fields.
    /// Paths fs.write wrote in a run, for its files.
    type Written = Arc<std::sync::Mutex<Vec<String>>>;

    /// fs: read, write, list, exists and stat under root and the module paths (read and write
    /// are text; the others work for any file).
    fn fs_object(roots: Arc<crate::handlers::script_fs::Roots>, written: Written) -> HostValue {
        fn text(args: &[HostValue], i: usize) -> Option<String> {
            match args.get(i) {
                Some(HostValue::String(s)) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            }
        }
        fn thrown(op: &str, message: String) -> HostValue {
            let code = if message.contains("No such file") || message.contains("not found") {
                ErrorCode::NotFound
            } else {
                ErrorCode::ValidationError
            };
            let error = CommandError::new(code, message).with_hint(
                "fs reads and writes UTF-8 text under script.run root (module paths read only); fs.list, fs.exists and fs.stat work for any file. Paths are relative to the root, or absolute inside it.",
            );
            with_session(|_, stats| {
                stats.last_error = Some((error.message.clone(), error.clone()));
            });
            let mut value = error_value(&format!("fs.{op}"), &error);
            // The message already names fs.<op>.
            if let HostValue::Error(e) = &mut value {
                **e = HostError::new(error.message.clone())
                    .with_field("code", error.code.as_str())
                    .with_field("command", format!("fs.{op}"))
                    .with_field("fix_hint", error.fix_hint.clone().unwrap_or_default());
            }
            value
        }
        fn path_arg(
            op: &str,
            args: &[HostValue],
            default: Option<&str>,
        ) -> Result<String, HostValue> {
            text(args, 0)
                .or(default.map(String::from))
                .ok_or_else(|| thrown(op, format!("fs.{op}(path): path is a string")))
        }
        let read_roots = Arc::clone(&roots);
        let read = HostFunction::new(move |args, _| {
            let path = path_arg("read", &args, None)?;
            read_roots
                .read(&path)
                .map(|t| HostValue::from_json(&Value::String(t)))
                .map_err(|m| thrown("read", m))
        });
        let write_roots = Arc::clone(&roots);
        let write = HostFunction::new(move |args, _| {
            let path = path_arg("write", &args, None)?;
            let Some(body) = text(&args, 1) else {
                return Err(thrown(
                    "write",
                    format!(
                        "fs.write('{path}', text): text is a string; JSON.stringify data first"
                    ),
                ));
            };
            let full = write_roots
                .write(&path, &body)
                .map_err(|m| thrown("write", m))?;
            let full = full.to_string_lossy().into_owned();
            let mut list = written.lock().unwrap_or_else(|e| e.into_inner());
            if !list.contains(&full) {
                list.push(full.clone());
            }
            Ok(HostValue::from_json(&Value::String(full)))
        });
        let list_roots = Arc::clone(&roots);
        let list = HostFunction::new(move |args, _| {
            let path = path_arg("list", &args, Some("."))?;
            list_roots
                .list(&path)
                .map(|names| HostValue::from_json(&json!(names)))
                .map_err(|m| thrown("list", m))
        });
        let exists_roots = Arc::clone(&roots);
        let exists = HostFunction::new(move |args, _| {
            let path = path_arg("exists", &args, None)?;
            exists_roots
                .exists(&path)
                .map(|b| HostValue::from_json(&json!(b)))
                .map_err(|m| thrown("exists", m))
        });
        let stat = HostFunction::new(move |args, _| {
            let path = path_arg("stat", &args, None)?;
            roots
                .stat(&path)
                .map(|value| HostValue::from_json(&value))
                .map_err(|m| thrown("stat", m))
        });
        HostValue::Object(vec![
            ("read".into(), HostValue::Function(read)),
            ("write".into(), HostValue::Function(write)),
            ("list".into(), HostValue::Function(list)),
            ("exists".into(), HostValue::Function(exists)),
            ("stat".into(), HostValue::Function(stat)),
        ])
    }

    fn error_value(cmd: &str, error: &CommandError) -> HostValue {
        let mut thrown = HostError::new(format!("{cmd}: {}", error.message))
            .with_field("code", error.code.as_str())
            .with_field("retryable", error.code.is_retryable())
            .with_field("command", cmd);
        if let Some(hint) = &error.fix_hint {
            thrown = thrown.with_field("fix_hint", hint.as_str());
        }
        if let Some(details) = &error.details {
            thrown = thrown.with_field("details", HostValue::from_json(details));
        }
        HostValue::Error(Box::new(thrown))
    }

    /// One warning per property the program left overwritten that an F-curve still animates
    /// (its written elements together): the value holds, as in bpy, until the next frame change
    /// evaluates the F-curve again.
    fn animated_write_warnings(entries: &[Value]) -> Vec<String> {
        let mut props: Vec<(&str, &str, &str, Vec<i64>)> = Vec::new();
        for entry in entries {
            let id = entry["id"].as_str().unwrap_or_default();
            let path = entry["data_path"].as_str().unwrap_or_default();
            let action = entry["action"].as_str().unwrap_or_default();
            let index = entry["index"].as_i64().unwrap_or(-1);
            match props
                .iter_mut()
                .find(|p| p.0 == id && p.1 == path && p.2 == action)
            {
                Some(prop) => prop.3.push(index),
                None => props.push((id, path, action, vec![index])),
            }
        }
        props
            .into_iter()
            .map(|(id, path, action, indices)| {
                let elements = indices
                    .iter()
                    .filter(|&&i| i >= 0)
                    .map(i64::to_string)
                    .collect::<Vec<_>>();
                let elements = if elements.is_empty() {
                    String::new()
                } else {
                    format!("[{}]", elements.join(", "))
                };
                format!(
                    "{id} {path}{elements} (action '{action}'): an F-curve animates it; the written value holds until the next frame change evaluates the F-curve again (keyframe_insert() keeps it)"
                )
            })
            .collect()
    }

    // --- RNA binding: host functions over blender_sys::rna, working on the program's values in
    // place (HostFunction::direct). They run on this thread, Blender's: offload is off, so the
    // program never computes elsewhere.

    type Direct = for<'a> fn(&mut HostCtx<'a>, Args<'a>) -> Result<Val<'a>, Val<'a>>;

    fn rna_functions() -> HostValue {
        let functions: [(&str, Direct); 46] = [
            ("pg", rna_idprop_get),
            ("ps", rna_idprop_set),
            ("pk", rna_idprop_keys),
            ("pdel", rna_idprop_remove),
            ("global", rna_global),
            ("hi", rna_host_items),
            ("gget", rna_global_get),
            ("gset", rna_global_set),
            ("op", rna_operator),
            ("lib", rna_library),
            ("type", rna_type),
            ("root", rna_root),
            ("get", rna_get),
            ("geti", rna_get_index),
            ("set", rna_set),
            ("seti", rna_set_index),
            ("cset", rna_coll_set_item),
            ("len", rna_len),
            ("at", rna_at),
            ("key", rna_key),
            ("items", rna_items),
            ("call", rna_call),
            ("foreach", rna_foreach),
            ("plen", rna_prop_len),
            ("pf", rna_prop_foreach),
            ("purge", rna_orphans_purge),
            ("kf", rna_keyframe_insert),
            ("idd", rna_id_data),
            ("links", rna_socket_links),
            ("drvadd", rna_driver_add),
            ("drvrem", rna_driver_remove),
            ("kfd", rna_keyframe_delete),
            ("uiu", rna_idprop_ui_update),
            ("uig", rna_idprop_ui_get),
            ("uic", rna_idprop_ui_clear),
            ("ipset", rna_is_property_set),
            ("ipovr", rna_is_property_overridable_library),
            ("povrset", rna_property_overridable_library_set),
            ("pfid", rna_path_from_id),
            ("pr", rna_path_resolve),
            ("cwd", rna_cwd),
            ("ncase", rna_ncase),
            ("app", rna_app),
            ("appset", rna_app_set),
            ("appjob", rna_app_job),
            ("appundo", rna_app_undo),
        ];
        HostValue::Object(
            functions
                .into_iter()
                .map(|(name, f)| {
                    (
                        name.into(),
                        HostValue::Function(HostFunction::direct(move |cx, args| {
                            if !on_session_thread() {
                                return Err(cx.string("RNA access outside the script's run"));
                            }
                            // The pre-run state is kept before a write, for rollback and the changed block.
                            let write = match name {
                                "global" | "type" | "app" | "appset" | "appjob" | "appundo" => None,
                                "set" | "seti" | "cset" | "call" | "kf" | "ps" | "pdel"
                                | "drvadd" | "drvrem" | "kfd" | "uiu" | "uic" | "povrset" => {
                                    Some(true)
                                }
                                "op" => Some(!args.get(1).is_null()),
                                "lib" => {
                                    Some(cx.text(args.get(0)).as_deref() == Some("asset.load"))
                                }
                                "foreach" | "pf" => Some(args.get(3).as_bool().unwrap_or(false)),
                                "purge" => Some(true),
                                _ => Some(false),
                            };
                            if let Some(write) = write
                                && let Err(error) = prepare(write)
                            {
                                return Err(rna_error(cx, &error.message));
                            }
                            f(cx, args)
                        })),
                    )
                })
                .collect(),
        )
    }

    fn rna_error<'a>(cx: &mut HostCtx<'a>, message: &str) -> Val<'a> {
        cx.error(message)
    }

    /// A failed shim call as an Error with the failure's code.
    fn shim<'a, T>(cx: &mut HostCtx<'a>, result: blender_sys::Result<T>) -> Result<T, Val<'a>> {
        result.map_err(|e| {
            let error = cx.error(&e.message);
            let code = cx.string(&rna::error_code());
            let _ = cx.set(error, "code", code);
            error
        })
    }

    fn number<'a>(cx: &mut HostCtx<'a>, args: &Args<'a>, index: usize) -> Result<f64, Val<'a>> {
        args.get(index)
            .as_f64()
            .ok_or_else(|| rna_error(cx, "RNA binding: expected a number argument"))
    }

    fn text_arg<'a>(
        cx: &mut HostCtx<'a>,
        args: &Args<'a>,
        index: usize,
    ) -> Result<String, Val<'a>> {
        match cx.text(args.get(index)) {
            Some(text) => Ok(text.into_owned()),
            None => Err(rna_error(cx, "RNA binding: expected a string argument")),
        }
    }

    /// The program's value of an RNA value; handles stay encoded numbers (bpy wraps them).
    fn out_value<'a>(cx: &mut HostCtx<'a>, value: &rna::Value) -> Val<'a> {
        match value.tag {
            rna::BOOL => Val::bool(value.num != 0.0),
            rna::NUMBER | rna::HANDLE => Val::num(value.num),
            rna::STRING => {
                let text = value.text();
                cx.string(&text)
            }
            rna::FLAGS => {
                let text = value.text().into_owned();
                let items: Vec<Val<'a>> = text
                    .split(',')
                    .filter(|flag| !flag.is_empty())
                    .map(|flag| cx.string(flag))
                    .collect();
                cx.array(&items)
            }
            rna::ARRAY => {
                let items: Vec<Val<'a>> = value.numbers().iter().map(|n| Val::num(*n)).collect();
                cx.array(&items)
            }
            rna::BOOL_ARRAY => {
                let items: Vec<Val<'a>> = value
                    .numbers()
                    .iter()
                    .map(|n| Val::bool(*n != 0.0))
                    .collect();
                cx.array(&items)
            }
            // A function's several outputs: an array, each item converted as a lone result
            // (no nested tuples).
            rna::TUPLE => {
                let items: Vec<Val<'a>> = rna::tuple_data()
                    .iter()
                    .map(|item| out_value(cx, item))
                    .collect();
                cx.array(&items)
            }
            _ => Val::null(),
        }
    }

    /// Strings and arrays the RNA values of one call point into.
    #[derive(Default)]
    struct Owned {
        strings: Vec<CString>,
        arrays: Vec<Vec<f64>>,
    }

    /// An RNA value of the program's value: undefined is UNSET, an object with __h a handle.
    fn in_value<'a>(
        cx: &mut HostCtx<'a>,
        value: Val<'a>,
        owned: &mut Owned,
    ) -> Result<rna::Value, String> {
        if value.is_undefined() {
            return Ok(rna::Value::number(rna::UNSET, 0.0));
        }
        if value.is_null() {
            return Ok(rna::Value::default());
        }
        if let Some(b) = value.as_bool() {
            return Ok(rna::Value::number(rna::BOOL, f64::from(u8::from(b))));
        }
        if let Some(n) = value.as_f64() {
            return Ok(rna::Value::number(rna::NUMBER, n));
        }
        if let Some(text) = cx.text(value) {
            let text = CString::new(text.as_ref()).map_err(|_| "a string with a NUL character")?;
            owned.strings.push(text);
            let text = owned.strings.last().expect("pushed");
            return Ok(rna::Value::text_of(rna::STRING, text));
        }
        if cx.is_array(value) || cx.bytes(value).is_some() {
            let len = cx
                .get(value, "length")
                .ok()
                .and_then(Val::as_f64)
                .unwrap_or(0.0) as u32;
            let mut numbers = Vec::with_capacity(len as usize);
            let mut names: Vec<String> = Vec::new();
            for i in 0..len {
                let item = cx
                    .get_index(value, i)
                    .map_err(|_| "an unreadable element")?;
                if let Some(n) = item.as_f64() {
                    numbers.push(n);
                } else if let Some(b) = item.as_bool() {
                    numbers.push(f64::from(u8::from(b)));
                } else if let Some(text) = cx.text(item) {
                    names.push(text.into_owned());
                } else if cx.is_array(item) {
                    // Matrix rows.
                    let row = cx
                        .get(item, "length")
                        .ok()
                        .and_then(Val::as_f64)
                        .unwrap_or(0.0);
                    for j in 0..row as u32 {
                        let n = cx.get_index(item, j).ok().and_then(Val::as_f64);
                        numbers.push(n.ok_or("rows of numbers")?);
                    }
                } else {
                    return Err("an array of numbers or of enum identifiers".into());
                }
            }
            if !names.is_empty() {
                let joined = CString::new(names.join(",")).map_err(|_| "a NUL character")?;
                owned.strings.push(joined);
                let joined = owned.strings.last().expect("pushed");
                return Ok(rna::Value::text_of(rna::FLAGS, joined));
            }
            owned.arrays.push(numbers);
            return Ok(rna::Value::array_of(owned.arrays.last().expect("pushed")));
        }
        if let Ok(handle) = cx.get(value, "__h")
            && let Some(n) = handle.as_f64()
        {
            return Ok(rna::Value::number(rna::HANDLE, n));
        }
        Err("a number, string, boolean, array, RNA struct or null".into())
    }

    fn rna_global<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let name = text_arg(cx, &args, 0)?;
        cx.set_global(&name, args.get(1))?;
        Ok(Val::undefined())
    }

    /// struct[key]: the ID property, or undefined when there is none.
    fn rna_idprop_get<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let key = text_arg(cx, &args, 1)?;
        let value = shim(cx, rna::idprop_get(h, &key))?;
        match value.tag {
            rna::UNSET => Ok(Val::undefined()),
            rna::NONE => Ok(Val::null()),
            // An ID reference: the struct object, made as bpy makes every one.
            rna::HANDLE => {
                let wrap = cx.get_global("__wrap")?;
                cx.call(wrap, Val::undefined(), &[Val::num(value.num)])
            }
            _ => Ok(out_value(cx, &value)),
        }
    }

    /// struct[key] = value: sets the ID property (null stores an empty data-block pointer, as bpy
    /// stores None).
    fn rna_idprop_set<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let key = text_arg(cx, &args, 1)?;
        let mut owned = Owned::default();
        let value = match in_value(cx, args.get(2), &mut owned) {
            Ok(value) if value.tag != rna::UNSET => value,
            Ok(_) => {
                return Err(rna_error(
                    cx,
                    "cannot assign undefined to an ID property; pop(key) removes it",
                ));
            }
            Err(want) => return Err(rna_error(cx, &format!("expected {want}"))),
        };
        shim(cx, rna::idprop_set(h, &key, &value))?;
        Ok(Val::undefined())
    }

    fn rna_idprop_remove<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let key = text_arg(cx, &args, 1)?;
        shim(cx, rna::idprop_remove(h, &key))?;
        Ok(Val::undefined())
    }

    fn rna_idprop_keys<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let keys = shim(cx, rna::idprop_keys(h))?;
        Ok(cx.string(&keys))
    }

    fn rna_host_items<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        cx.host_items_with_delete(args.get(0), args.get(1), args.get(2), args.get(3))
    }

    /// globalThis: its keys are the globals.
    fn rna_global_get<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let name = text_arg(cx, &args, 0)?;
        cx.get_global(&name)
    }

    fn rna_global_set<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let name = text_arg(cx, &args, 0)?;
        cx.set_global(&name, args.get(1))?;
        Ok(Val::undefined())
    }

    /// Whether an operator renders (and so takes a GPU slot when one is configured).
    fn renders_on_gpu(op: &str) -> bool {
        matches!(
            op,
            "render.render" | "render.opengl" | "object.bake" | "object.bake_image"
        )
    }

    /// Run one Blender operator in place without dispatching a command:
    /// public command: bpy.ops calls it from inside the program with its own kwargs. The native
    /// bl_ops operators never reach it: bpy.ops runs them itself, on a build without Python too.
    fn op_call(
        ctx: &mut CommandContext<'_>,
        op: &str,
        args: Value,
        override_value: Value,
    ) -> Result<Value, CommandError> {
        let (category, name) = op.split_once('.').unwrap_or(("", ""));
        let valid_ident = |text: &str| {
            !text.is_empty()
                && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !text.as_bytes()[0].is_ascii_digit()
        };
        if !valid_ident(category) || !valid_ident(name) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("Operator must be a 'category.name' identifier, got '{op}'"),
            )
            .with_hint(
                "Example: mesh.primitive_cube_add. Use schema.search category=operator to find ids.",
            ));
        }
        let args = match args {
            Value::Null => json!({}),
            value @ Value::Object(_) => value,
            _ => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "args must be a JSON object",
                )
                .with_hint("Operator kwargs go in args, e.g. {\"size\": 2.0}."));
            }
        };
        let override_value = match override_value {
            Value::Null => json!({}),
            value @ Value::Object(_) => value,
            _ => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "context_override must be a JSON object",
                )
                .with_hint("Supported keys: active_object, object, selected_objects."));
            }
        };
        if let Some(fields) = override_value.as_object() {
            for key in fields.keys() {
                if !["active_object", "object", "selected_objects"].contains(&key.as_str()) {
                    return Err(CommandError::new(
                        ErrorCode::ValidationError,
                        format!("context_override.{key} is not supported"),
                    )
                    .with_hint(
                        "context_override accepts active_object, object and selected_objects.",
                    ));
                }
            }
        }
        let has_override = override_value
            .as_object()
            .is_some_and(|object| !object.is_empty());
        if canonical_operator(op) == "uv.export_layout" {
            // The io_mesh_uv_layout add-on is a native port: poll its own context (stock's
            // active_object is a mesh with a UV layer), then write the layout.
            let polled = crate::handlers::asset::poll_uv_layout(&override_value).map_err(|e| {
                CommandError::new(ErrorCode::BlenderError, format!("Operator '{op}': {e}"))
            })?;
            if !polled {
                return Err(CommandError::new(
                    ErrorCode::InvalidState,
                    format!("Operator '{}' poll() is false in this context", op),
                )
                .with_hint("uv.export_layout needs an active mesh object with a UV layer; supply context_override with active_object/selected_objects to pick another one.")
                .with_details(json!({"op": op, "context_override": override_value})));
            }
            let started = Instant::now();
            let result =
                crate::handlers::asset::export_uv_layout(ctx.engine, &args, &override_value)
                    .map_err(|e| {
                        CommandError::new(ErrorCode::BlenderError, format!("Operator '{op}': {e}"))
                    })?;
            return Ok(json!({
                "op": op,
                "polled": true,
                "status": ["FINISHED"],
                "elapsed_ms": round3(started.elapsed().as_secs_f64() * 1000.0),
                "files": result.get("files").cloned().unwrap_or(Value::Null),
            }));
        }
        // The BVH add-on's operators are host-dispatched (ba-bl-ops carries their metadata, so
        // schema exposes them, but their bodies live in asset::bvh). Their poll is the add-on's:
        // import always runs, export needs an active armature.
        if matches!(op, "import_anim.bvh" | "export_anim.bvh") {
            let started = Instant::now();
            if op == "export_anim.bvh" {
                let active = override_value
                    .get("active_object")
                    .or_else(|| override_value.get("object"))
                    .and_then(Value::as_str);
                let polled = crate::handlers::asset::bvh_export_poll(ctx.engine, active)
                    .map_err(|e| CommandError::new(ErrorCode::BlenderError, e))?;
                if !polled {
                    return Err(CommandError::new(
                        ErrorCode::InvalidState,
                        "Operator 'export_anim.bvh' poll() is false: no active armature object",
                    )
                    .with_hint(
                        "Make an armature object active (view_layer.objects.active) or pass context_override.active_object.",
                    ));
                }
            }
            if op == "import_anim.bvh" {
                crate::handlers::asset::import_bvh(ctx.engine, &args)
            } else {
                let active = override_value
                    .get("active_object")
                    .or_else(|| override_value.get("object"))
                    .and_then(Value::as_str);
                crate::handlers::asset::export_bvh(ctx.engine, &args, active)
            }
            .map_err(|e| CommandError::new(ErrorCode::BlenderError, e))?;
            return Ok(
                json!({"op":op,"polled":true,"status":["FINISHED"],"elapsed_ms":round3(started.elapsed().as_secs_f64()*1000.)}),
            );
        }
        if matches!(op, "import_scene.gltf" | "export_scene.gltf") {
            let path = args["filepath"]
                .as_str()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    CommandError::new(ErrorCode::ValidationError, "glTF needs a filepath")
                })?;
            let started = Instant::now();
            if op == "import_scene.gltf" {
                crate::handlers::asset::import_gltf(ctx.engine, std::path::Path::new(path), &args)
            } else {
                crate::handlers::asset::export_gltf(ctx.engine, &args)
            }
            .map_err(|e| CommandError::new(ErrorCode::BlenderError, e))?;
            return Ok(
                json!({"op":op,"polled":true,"status":["FINISHED"],"elapsed_ms":round3(started.elapsed().as_secs_f64()*1000.)}),
            );
        }
        if canonical_operator(op) == "import_curve.svg" {
            let started = Instant::now();
            let outcome = crate::handlers::asset::import_svg_operator(ctx.engine, &args)
                .map_err(|e| CommandError::new(ErrorCode::BlenderError, e))?;
            let (status, reports) = match outcome {
                crate::handlers::asset::svg::Outcome::Finished => (json!(["FINISHED"]), json!([])),
                crate::handlers::asset::svg::Outcome::Cancelled(message) => (
                    json!(["CANCELLED"]),
                    if message.is_empty() {
                        json!([])
                    } else {
                        json!([{"type": "WARNING", "message": message}])
                    },
                ),
            };
            return Ok(
                json!({"op":op,"polled":true,"status":status,"reports":reports,"elapsed_ms":round3(started.elapsed().as_secs_f64()*1000.)}),
            );
        }
        let polled = ctx.engine.op_poll(op).map_err(|e| {
            if e.code == blender_sys::BA_ERR_OP_REFUSED {
                return crate::handlers::session::map_shim_err(e);
            }
            let mut mapped = crate::handlers::session::map_shim_err(e);
            mapped.message = format!("Operator '{}': {}", op, mapped.message);
            mapped.with_hint("Use schema.search category=operator to find a valid operator id.")
        })?;
        if !polled && !has_override {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("Operator '{}' poll() is false in this headless context", op),
            )
            .with_hint("Prefer a curated command or bpy.data; alternatively supply context_override with active_object/object/selected_objects.")
            .with_details(json!({"op": op, "context_override": override_value})));
        }
        if renders_on_gpu(op) {
            crate::handlers::gpu::acquire()?;
        }
        let started = Instant::now();
        let raw = ctx
            .engine
            .op_call_json(op, &args.to_string(), Some(&override_value.to_string()))
            .map_err(crate::handlers::scene::shim_err)?;
        let outcome: Value = serde_json::from_str(&raw).map_err(|e| {
            CommandError::new(
                ErrorCode::InternalError,
                format!("Invalid op_call JSON: {e}"),
            )
        })?;
        let elapsed_ms = round3(started.elapsed().as_secs_f64() * 1000.0);
        if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
            let kind = outcome
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("operator_failed");
            let message = outcome
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("operator failed");
            return match kind {
                "object_not_found" => Err(CommandError::new(
                    ErrorCode::NotFound,
                    format!("Operator '{}': {}", op, message),
                )
                .with_hint("Create/select the object first, or edit through D and C in script.run.")),
                "operator_not_found" => Err(CommandError::new(
                    ErrorCode::NotFound,
                    format!("Operator '{}' not found", op),
                )
                .with_hint("Use schema.search category=operator to find a headless-safe operator.")),
                _ => Err(CommandError::new(
                    ErrorCode::BlenderError,
                    format!("Operator '{}' failed: {}", op, message),
                )
                .with_hint("Prefer bpy.data APIs or a curated command; operators can depend on UI context.")),
            };
        }
        if outcome.get("polled").and_then(Value::as_bool) != Some(true) {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("Operator '{}' poll() is false in this context", op),
            )
            .with_hint("Supply context_override with active_object/object/selected_objects, or use a curated command.")
            .with_details(json!({
                "op": op,
                "context_override": override_value,
                "poll_error": outcome.get("poll_error").cloned().unwrap_or(Value::Null),
            })));
        }
        Ok(json!({
            "op": op,
            "polled": true,
            "status": outcome.get("status").cloned().unwrap_or_else(|| json!([])),
            "elapsed_ms": elapsed_ms,
            "active_object": outcome.get("active_object").cloned().unwrap_or(Value::Null),
        }))
    }

    /// The error bpy.ops.`shown` throws for `error`, with its code and hint.
    fn op_thrown<'a>(cx: &mut HostCtx<'a>, shown: &str, error: &CommandError) -> Val<'a> {
        let thrown = cx.error(&format!("bpy.ops.{shown}: {}", error.message));
        let code = cx.string(error.code.as_str());
        let _ = cx.set(thrown, "code", code);
        if let Some(hint) = &error.fix_hint {
            let hint = cx.string(hint);
            let _ = cx.set(thrown, "fix_hint", hint);
        }
        thrown
    }

    /// bpy.ops.<module>.<op>(kwargs, override): the operator runs in place; its status as an
    /// array of strings (bpy gives a set); a failed poll throws, as bpy does. kwargs null:
    /// only the poll (op.poll()), whether it can run.
    fn rna_operator<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let op = text_arg(cx, &args, 0)?;
        // The spelling is the user's, but a name with surrounding whitespace must not split the
        // message across lines: trim it wherever it is named.
        let shown = op.trim();
        // The native operators run in the bl_ops runtime (bpy.ops checks __bl_ops first), so a
        // call reaching here means that check was bypassed: refuse rather than fall back to the
        // stock Python operator, which a build without Python does not have at all.
        // Host-dispatched native Rust I/O operators live in the bl_ops metadata table (so
        // schema.search/describe expose them), while their bodies run behind op_call here.
        let canonical = canonical_operator(&op);
        let host_dispatched = matches!(canonical.as_str(), "uv.export_layout" | "import_curve.svg");
        if !host_dispatched && ba_bl_ops::is_native_bl_op(&canonical) {
            return Err(cx.error(&format!(
                "bpy.ops.{shown} is a native bl_ops operator and runs through the bl_ops module, not RNA"
            )));
        }
        let parse = |cx: &mut HostCtx<'a>, index: usize| -> Option<Value> {
            cx.text(args.get(index))
                .and_then(|t| serde_json::from_str(&t).ok())
        };
        if args.get(1).is_null() {
            if canonical == "uv.export_layout" {
                return match crate::handlers::asset::poll_uv_layout(&Value::Null) {
                    Ok(polled) => Ok(Val::bool(polled)),
                    Err(error) => Err(cx.error(&format!("bpy.ops.{shown}: {error}"))),
                };
            }
            if matches!(
                canonical.as_str(),
                "import_scene.gltf" | "export_scene.gltf" | "import_curve.svg"
            ) {
                return Ok(Val::bool(true));
            }
            if matches!(op.as_str(), "import_anim.bvh" | "export_anim.bvh") {
                if op == "import_anim.bvh" {
                    return Ok(Val::bool(true));
                }
                let polled = with_session(|ctx, _| {
                    crate::handlers::asset::bvh_export_poll(ctx.engine, None)
                });
                return match polled {
                    Some(Ok(can_run)) => Ok(Val::bool(can_run)),
                    Some(Err(error)) => Err(op_thrown(
                        cx,
                        shown,
                        &CommandError::new(ErrorCode::BlenderError, error),
                    )),
                    None => Err(cx.error("bpy.ops: the session is no longer serving this script")),
                };
            }
            let polled = with_session(|ctx, _| ctx.engine.op_poll(&op));
            return match polled {
                Some(Ok(can_run)) => Ok(Val::bool(can_run)),
                Some(Err(e)) => Err(op_thrown(
                    cx,
                    shown,
                    &crate::handlers::session::map_shim_err(e),
                )),
                None => Err(cx.error("bpy.ops: the session is no longer serving this script")),
            };
        }
        let op_args = parse(cx, 1).unwrap_or_else(|| json!({}));
        let override_ = parse(cx, 2).unwrap_or(Value::Null);
        let result = with_session(|ctx, stats| {
            note_rna_writes(ctx);
            let started = Instant::now();
            let result = op_call(ctx, &op, op_args, override_);
            record(stats, &format!("bpy.ops.{shown}"), &result, None, started);
            rna::sync(true);
            result
        });
        let value = match result {
            Some(Ok(value)) => value,
            Some(Err(error)) => return Err(op_thrown(cx, shown, &error)),
            None => return Err(cx.error("bpy.ops: the session is no longer serving this script")),
        };
        let status: Vec<Val<'a>> = value
            .get("status")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|s| cx.string(s))
            .collect();
        Ok(cx.array(&status))
    }

    /// D.libraries.load / .catalog / .catalogs: the asset.load, asset.library and asset.catalog
    /// commands under bpy's spelling, since bpy's own loader is a Python context manager and
    /// catalogs have no API at all. The result comes back as JSON for bpy to shape.
    fn rna_library<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let cmd = text_arg(cx, &args, 0)?;
        let params: Value = cx
            .text(args.get(1))
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({}));
        let result = with_session(|ctx, stats| {
            note_rna_writes(ctx);
            let result = self::call(ctx, &cmd, params, None, stats);
            rna::sync(true);
            result
        });
        match result {
            Some(Ok(value)) => Ok(cx.string(&value.to_string())),
            Some(Err(error)) => {
                let thrown = cx.error(&format!("D.libraries: {}", error.message));
                let code = cx.string(error.code.as_str());
                let _ = cx.set(thrown, "code", code);
                if let Some(hint) = &error.fix_hint {
                    let hint = cx.string(hint);
                    let _ = cx.set(thrown, "fix_hint", hint);
                }
                Err(thrown)
            }
            None => Err(cx.error("D.libraries: the session is no longer serving this script")),
        }
    }

    fn rna_type<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let ty = number(cx, &args, 0)? as u32;
        let json = shim(cx, rna::type_json(ty))?;
        Ok(cx.string(&json))
    }

    fn rna_root<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let root = number(cx, &args, 0)? as i32;
        Ok(Val::num(shim(cx, rna::root(root))?))
    }

    fn rna_get<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, prop) = (number(cx, &args, 0)?, number(cx, &args, 1)? as u32);
        let value = shim(cx, rna::get(h, prop))?;
        Ok(out_value(cx, &value))
    }

    fn rna_get_index<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, prop) = (number(cx, &args, 0)?, number(cx, &args, 1)? as u32);
        let index = number(cx, &args, 2)? as i32;
        Ok(Val::num(shim(cx, rna::get_index(h, prop, index))?))
    }

    fn set_value<'a>(
        cx: &mut HostCtx<'a>,
        args: &Args<'a>,
        index: i32,
        value: Val<'a>,
    ) -> Result<Val<'a>, Val<'a>> {
        let (h, prop) = (number(cx, args, 0)?, number(cx, args, 1)? as u32);
        let mut owned = Owned::default();
        let value = match in_value(cx, value, &mut owned) {
            Ok(value) if value.tag != rna::UNSET => value,
            Ok(_) => return Err(rna_error(cx, "cannot assign undefined to an RNA property")),
            Err(want) => return Err(rna_error(cx, &format!("expected {want}"))),
        };
        shim(cx, rna::set(h, prop, index, &value))?;
        Ok(Val::undefined())
    }

    fn rna_set<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        set_value(cx, &args, -1, args.get(2))
    }

    fn rna_set_index<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let index = number(cx, &args, 2)? as i32;
        set_value(cx, &args, index, args.get(3))
    }

    /// collection[index] = value: an assignable collection's slot takes the item, or null clears
    /// it; a collection that is not assignable is refused by the shim.
    fn rna_coll_set_item<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, index) = (number(cx, &args, 0)?, number(cx, &args, 1)? as i32);
        let mut owned = Owned::default();
        let value = match in_value(cx, args.get(2), &mut owned) {
            Ok(value) if value.tag != rna::UNSET => value,
            Ok(_) => {
                return Err(rna_error(
                    cx,
                    "cannot assign undefined to a collection item; null clears the slot",
                ));
            }
            Err(want) => return Err(rna_error(cx, &format!("expected {want}"))),
        };
        shim(cx, rna::coll_set_item(h, index, &value))?;
        Ok(Val::undefined())
    }

    fn rna_len<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        Ok(Val::num(f64::from(shim(cx, rna::coll_len(h))?)))
    }

    fn rna_at<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, index) = (number(cx, &args, 0)?, number(cx, &args, 1)? as i32);
        Ok(Val::num(
            shim(cx, rna::coll_get(h, index, None))?.unwrap_or(-1.0),
        ))
    }

    fn rna_key<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let name = text_arg(cx, &args, 1)?;
        Ok(Val::num(
            shim(cx, rna::coll_get(h, 0, Some(&name)))?.unwrap_or(-1.0),
        ))
    }

    fn rna_items<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let items = shim(
            cx,
            rna::coll_items(h, |items| {
                items.iter().map(|h| Val::num(*h)).collect::<Vec<_>>()
            }),
        )?;
        Ok(cx.array(&items))
    }

    fn rna_call<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, func) = (number(cx, &args, 0)?, number(cx, &args, 1)? as u32);
        let list = args.get(2);
        let len = cx
            .get(list, "length")
            .ok()
            .and_then(Val::as_f64)
            .unwrap_or(0.0) as u32;
        let mut owned = Owned::default();
        let mut values = Vec::with_capacity(len as usize);
        for i in 0..len {
            let item = cx.get_index(list, i).unwrap_or(Val::undefined());
            match in_value(cx, item, &mut owned) {
                Ok(value) => values.push(value),
                Err(want) => {
                    return Err(rna_error(
                        cx,
                        &format!("argument {}: expected {want}", i + 1),
                    ));
                }
            }
        }
        let value = shim(cx, rna::call(h, func, &values))?;
        Ok(out_value(cx, &value))
    }

    /// Bytes per element of RNA's RawPropertyType.
    fn raw_size(raw_type: i32) -> Option<usize> {
        match raw_type {
            0 | 5 => Some(4),
            1 | 7 => Some(2),
            2 | 3 | 6 | 10 => Some(1),
            4 | 8 | 9 => Some(8),
            _ => None,
        }
    }

    fn rna_foreach<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let attr = text_arg(cx, &args, 1)?;
        let set = args.get(3).as_bool().unwrap_or(false);
        let raw_type = number(cx, &args, 4)? as i32;
        let Some(size) = raw_size(raw_type) else {
            return Err(rna_error(cx, "foreach: unsupported typed array"));
        };
        let result = match cx.bytes_mut(args.get(2)) {
            Some(bytes) => {
                let count = (bytes.len() / size) as u32;
                rna::foreach(h, &attr, set, bytes, raw_type, count)
            }
            None => return Err(rna_error(cx, "foreach: expected a typed array")),
        };
        shim(cx, result)?;
        Ok(Val::undefined())
    }

    /// The live length of a struct's own array property (Image.pixels, ...).
    fn rna_prop_len<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, prop) = (number(cx, &args, 0)?, number(cx, &args, 1)? as u32);
        Ok(Val::num(f64::from(shim(cx, rna::prop_len(h, prop))?)))
    }

    /// foreach_get / foreach_set of a struct's own array property (bpy's array.foreach_*).
    fn rna_prop_foreach<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, prop) = (number(cx, &args, 0)?, number(cx, &args, 1)? as u32);
        let set = args.get(3).as_bool().unwrap_or(false);
        let raw_type = number(cx, &args, 4)? as i32;
        let Some(size) = raw_size(raw_type) else {
            return Err(rna_error(cx, "foreach: unsupported typed array"));
        };
        let result = match cx.bytes_mut(args.get(2)) {
            Some(bytes) => {
                let count = (bytes.len() / size) as u32;
                rna::prop_foreach(h, prop, set, bytes, raw_type, count)
            }
            None => return Err(rna_error(cx, "foreach: expected a typed array")),
        };
        shim(cx, result)?;
        Ok(Val::undefined())
    }

    /// bpy.app's values now, as JSON (blender_sys::app). A refusal is thrown with the shim's
    /// message, "<Python exception type>: <message>", for the prelude to raise as bpy does.
    fn rna_app<'a>(cx: &mut HostCtx<'a>, _args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let json = app::values_json().map_err(|e| cx.error(&e.message))?;
        Ok(cx.string(&json))
    }

    /// bpy.app.<name> = value (value as JSON).
    fn rna_app_set<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (name, value) = (text_arg(cx, &args, 0)?, text_arg(cx, &args, 1)?);
        app::set(&name, &value).map_err(|e| cx.error(&e.message))?;
        Ok(Val::undefined())
    }

    /// bpy.app.is_job_running(job_type).
    fn rna_app_job<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let job_type = text_arg(cx, &args, 0)?;
        let running = app::is_job_running(&job_type).map_err(|e| cx.error(&e.message))?;
        Ok(Val::bool(running))
    }

    /// bpy.app.memory_usage_undo().
    fn rna_app_undo<'a>(cx: &mut HostCtx<'a>, _args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let bytes = app::memory_usage_undo().map_err(|e| cx.error(&e.message))?;
        Ok(Val::num(bytes as f64))
    }
    /// bpy.data.orphans_purge: the number of unused data-blocks removed.
    fn rna_orphans_purge<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let local = args.get(0).as_bool().unwrap_or(true);
        let linked = args.get(1).as_bool().unwrap_or(true);
        let recursive = args.get(2).as_bool().unwrap_or(false);
        Ok(Val::num(f64::from(shim(
            cx,
            rna::orphans_purge(local, linked, recursive),
        )?)))
    }

    fn rna_keyframe_insert<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let path = text_arg(cx, &args, 1)?;
        let index = args.get(2).as_f64().unwrap_or(-1.0) as i32;
        let frame = args.get(3).as_f64();
        shim(cx, rna::keyframe_insert(h, &path, index, frame))?;
        Ok(Val::bool(true))
    }

    /// bpy_struct.id_data: the ID a struct belongs to (null when it has none).
    fn rna_id_data<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let value = shim(cx, rna::id_data(h))?;
        Ok(out_value(cx, &value))
    }

    /// NodeSocket.links: a TUPLE of NodeLink handles, as bpy's links getter wraps them.
    fn rna_socket_links<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let value = shim(cx, rna::socket_links(h))?;
        Ok(out_value(cx, &value))
    }

    /// bpy_struct.driver_add: one FCurve handle, or an array of them for index -1 on an array.
    fn rna_driver_add<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let path = text_arg(cx, &args, 1)?;
        let index = args.get(2).as_f64().unwrap_or(-1.0) as i32;
        let value = shim(cx, rna::driver_add(h, &path, index))?;
        Ok(out_value(cx, &value))
    }

    fn rna_driver_remove<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let path = text_arg(cx, &args, 1)?;
        let index = args.get(2).as_f64().unwrap_or(-1.0) as i32;
        Ok(Val::bool(shim(cx, rna::driver_remove(h, &path, index))?))
    }

    /// bpy_struct.keyframe_delete: whether a keyframe was deleted.
    fn rna_keyframe_delete<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let path = text_arg(cx, &args, 1)?;
        let index = args.get(2).as_f64().unwrap_or(-1.0) as i32;
        let frame = args.get(3).as_f64();
        Ok(Val::bool(shim(
            cx,
            rna::keyframe_delete(h, &path, index, frame),
        )?))
    }

    fn rna_idprop_ui_update<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let key = text_arg(cx, &args, 1)?;
        let spec = text_arg(cx, &args, 2)?;
        shim(cx, rna::idprop_ui_update(h, &key, &spec))?;
        Ok(Val::undefined())
    }

    /// id_properties_ui(key).as_dict(): its UI data as a JSON object.
    fn rna_idprop_ui_get<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let key = text_arg(cx, &args, 1)?;
        let json = shim(cx, rna::idprop_ui_get(h, &key))?;
        Ok(cx.string(&json))
    }

    fn rna_idprop_ui_clear<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let key = text_arg(cx, &args, 1)?;
        shim(cx, rna::idprop_ui_clear(h, &key))?;
        Ok(Val::undefined())
    }

    fn rna_is_property_set<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let name = text_arg(cx, &args, 1)?;
        Ok(Val::bool(shim(cx, rna::is_property_set(h, &name))?))
    }

    /// bpy_struct.path_from_id(property) and bpy_prop_collection.path_from_id(): a string.
    fn rna_path_from_id<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let name = cx.text(args.get(1)).map(|name| name.into_owned());
        let path = shim(cx, rna::path_from_id(h, name.as_deref()))?;
        Ok(cx.string(&path))
    }

    /// bpy.path's working directory (os.getcwd), which a relative path resolves against.
    fn rna_cwd<'a>(cx: &mut HostCtx<'a>, _: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let cwd = std::env::current_dir()
            .map_err(|_| rna_error(cx, "bpy.path: the working directory is not readable"))?;
        Ok(cx.string(&cwd.to_string_lossy()))
    }

    /// bpy.path.resolve_ncase: the path with each component's case matched to the directory
    /// entry that exists, or the path as given when one is not found.
    fn rna_ncase<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let path = text_arg(cx, &args, 0)?;
        let resolved = ncase_path(&path).unwrap_or(path);
        Ok(cx.string(&resolved))
    }

    /// os.path.split (POSIX): (head, tail) at the last separator; a head of slashes alone
    /// stands, otherwise its trailing slashes go.
    fn posix_split(path: &str) -> (&str, &str) {
        let i = path.rfind('/').map_or(0, |i| i + 1);
        let head = &path[..i];
        let head = if head.is_empty() || head.bytes().all(|b| b == b'/') {
            head
        } else {
            head.trim_end_matches('/')
        };
        (head, &path[i..])
    }

    /// os.path.join (POSIX): b replaces a when it is absolute.
    fn posix_join(a: &str, b: &str) -> String {
        if b.starts_with('/') {
            b.to_string()
        } else if a.is_empty() || a.ends_with('/') {
            format!("{a}{b}")
        } else {
            format!("{a}/{b}")
        }
    }

    /// bpy.path.resolve_ncase's search (path.py): the directory entry whose name matches each
    /// component's case, joined back with the trailing slashes the path came with; None when a
    /// component has no match.
    fn ncase_path(path: &str) -> Option<String> {
        if path.is_empty() || std::path::Path::new(path).exists() {
            return Some(path.to_string());
        }
        let (head, tail) = posix_split(path);
        let (mut dirpath, mut filename, mut suffix) =
            (head.to_string(), tail.to_string(), String::new());
        if filename.is_empty() {
            // The path ends in a slash: the suffix is what split gave back to the head.
            if dirpath.len() < path.len() {
                suffix = path[dirpath.len()..].to_string();
            }
            let (directory, name) = posix_split(&dirpath);
            filename = name.to_string();
            dirpath = directory.to_string();
        }
        if !std::path::Path::new(&dirpath).exists() {
            if dirpath == path {
                return None;
            }
            dirpath = ncase_path(&dirpath)?;
        }
        if !std::path::Path::new(&dirpath).is_dir() {
            return None;
        }
        let wanted = filename.to_lowercase();
        for entry in std::fs::read_dir(&dirpath).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.to_lowercase() == wanted {
                return Some(posix_join(&dirpath, &name) + &suffix);
            }
        }
        None
    }

    fn rna_is_property_overridable_library<'a>(
        cx: &mut HostCtx<'a>,
        args: Args<'a>,
    ) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let name = text_arg(cx, &args, 1)?;
        Ok(Val::bool(shim(
            cx,
            rna::is_property_overridable_library(h, &name),
        )?))
    }

    fn rna_property_overridable_library_set<'a>(
        cx: &mut HostCtx<'a>,
        args: Args<'a>,
    ) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let name = text_arg(cx, &args, 1)?;
        let overridable = args.get(2).as_bool().unwrap_or(false);
        Ok(Val::bool(shim(
            cx,
            rna::property_overridable_library_set(h, &name, overridable),
        )?))
    }

    /// struct.path_resolve(path, coerce): [is a handle, the value], so bpy can wrap a
    /// struct result and leave a number, string or array alone.
    fn rna_path_resolve<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let path = text_arg(cx, &args, 1)?;
        let coerce = args.get(2).as_bool().unwrap_or(true);
        let value = shim(cx, rna::path_resolve(h, &path, coerce))?;
        let items = [Val::bool(value.tag == rna::HANDLE), out_value(cx, &value)];
        Ok(cx.array(&items))
    }

    fn finish(
        outcome: Outcome,
        stats: Stats,
        modules: script_modules::Stats,
        run: &RunState,
        shape: &Shape,
        started: Instant,
        gpu_wait: Duration,
    ) -> Result<Value, CommandError> {
        let elapsed_ms = round3(started.elapsed().as_secs_f64() * 1000.0);
        let logs: Vec<String> = outcome.log_lines();
        let errors: u64 = stats.commands.values().map(|c| c.1).sum();
        let summary = json!({
            "calls": stats.count,
            "errors": errors,
            "logs": logs.len(),
            "elapsed_ms": elapsed_ms,
            "gpu_wait_ms": round3(gpu_wait.as_secs_f64() * 1000.0),
        });
        let detail = || {
            let mut commands = Map::new();
            for (name, (count, errors, ms)) in &stats.commands {
                commands.insert(
                    name.clone(),
                    json!({"count": count, "errors": errors, "elapsed_ms": round3(*ms)}),
                );
            }
            let mut d = json!({
                "logs": logs,
                "calls": {"count": stats.count, "elapsed_ms": round3(stats.ms), "commands": commands},
            });
            if modules.loaded > 0 {
                d["modules"] = json!({"loaded": modules.loaded, "cache_hits": modules.cache_hits, "compile_ms": round3(modules.compile_ms)});
            }
            d
        };
        match outcome.json() {
            Ok(result) => {
                let mut value = json!({"summary": summary, "truncated": outcome.truncated});
                let text = result.to_string();
                // The result is the whole value, inline or in a file, never part of it.
                if text.len() <= super::MAX_RESULT_BYTES {
                    value["result"] = result;
                } else {
                    std::fs::write(&shape.result_file, &text).map_err(|e| {
                        CommandError::new(
                            ErrorCode::InternalError,
                            format!(
                                "Could not write the result to {}: {e}",
                                shape.result_file.display()
                            ),
                        )
                        .with_hint("Check free space in the session scratch directory.")
                    })?;
                    value["result"] = Value::Null;
                    value["result_file"] = json!(shape.result_file.to_string_lossy());
                    value["result_bytes"] = json!(text.len());
                }
                if !run.warnings.is_empty() {
                    value["warnings"] = json!(run.warnings);
                }
                if !run.files.is_empty() {
                    value["files"] = json!(run.files);
                }
                if !run.previews.is_empty() {
                    value["previews"] = json!(run.previews);
                }
                if let Some(first) = stats.first_error {
                    value["first_error"] = first;
                }
                if shape.detail {
                    value["detail"] = detail();
                }
                Ok(value)
            }
            Err(diagnostic) => {
                let message = diagnostic.message_lossy();
                let first = message.lines().next().unwrap_or("").trim();
                let raw_err = first.strip_prefix("Error: ").unwrap_or(first);
                // An uncaught failure of a ba/fs/describe call keeps that call's code and hint.
                let from_command = stats
                    .last_error
                    .as_ref()
                    .filter(|(exact, _)| raw_err == exact.as_str())
                    .map(|(_, error)| error);
                let (code, hint) = match (&diagnostic.kind, from_command) {
                    (_, Some(error)) => (error.code, error.fix_hint.clone()),
                    (DiagnosticKind::ParseError | DiagnosticKind::UnsupportedSyntax, _) => (
                        ErrorCode::ValidationError,
                        diagnostic.suggestions_lossy().into_iter().next(),
                    ),
                    _ => (ErrorCode::ScriptError, None),
                };
                let hint = hint.or_else(|| name_hint(&message));
                let site = error_site(&message, diagnostic.location, shape);
                let hint = match (&diagnostic.kind, hint) {
                    (_, Some(hint)) => Some(hint),
                    // The message names the setting that raises a limit; a hint adds only another way.
                    (DiagnosticKind::ObjectLimitExceeded, None) => Some(
                        "Keep bulk data in typed arrays (one object each) and build meshes with bulk.mesh_upload."
                            .to_string(),
                    ),
                    (
                        DiagnosticKind::MemoryLimitExceeded
                        | DiagnosticKind::StringLimitExceeded
                        | DiagnosticKind::ResultLimitExceeded,
                        None,
                    ) => None,
                    (_, None) if site.is_none() && code == ErrorCode::ScriptError => Some(
                        "The failure has no line in the program; details carry its logs and calls."
                            .to_string(),
                    ),
                    (_, None) => None,
                };
                let at = match &site {
                    Some((file, line, column)) => format!("{file}:{line}:{column}"),
                    None => shape.program.clone(),
                };
                // One line: the message without its stack (the stack goes in details).
                let first_line = message.lines().next().unwrap_or("").trim().to_string();
                let mut details = json!({"kind": diagnostic.kind.name(), "summary": summary});
                if let Some((file, line, column)) = &site {
                    details["file"] = json!(file);
                    details["line"] = json!(line);
                    details["column"] = json!(column);
                }
                if let Some(first) = stats.first_error {
                    details["first_error"] = first;
                }
                let stack: Vec<String> = message
                    .lines()
                    .skip(1)
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .filter_map(|l| program_frame(l, shape))
                    .collect();
                if !stack.is_empty() {
                    details["stack"] = json!(stack);
                }
                if !logs.is_empty() {
                    // The last lines usually say where it went wrong.
                    details["logs_tail"] = json!(logs[logs.len().saturating_sub(5)..]);
                }
                if shape.detail {
                    details["detail"] = detail();
                }
                let mut error =
                    CommandError::new(code, format!("{at}: {first_line}")).with_details(details);
                if let Some(hint) = hint {
                    error = error.with_hint(hint);
                }
                Err(error)
            }
        }
    }

    /// The modules that are ba's, not the program's: the builtins and psychoscript's module
    /// runtime. Their frames are left out of what an error reports, as Blender's C code is.
    fn builtin_frame(file: &str) -> bool {
        matches!(file, "bpy" | "mathutils") || file.starts_with("std:")
    }

    /// (file, line, column) of a stack line: `at f (file:1:2)` or `at file:1:2`.
    fn frame_location(line: &str) -> Option<(String, u32, u32)> {
        let rest = line.trim().strip_prefix("at ")?;
        let inner = match (rest.rfind('('), rest.strip_suffix(')')) {
            (Some(open), Some(body)) => &body[open + 1..],
            _ => rest.rsplit(' ').next()?,
        };
        let mut parts = inner.rsplitn(3, ':');
        let column = parts.next()?.parse().ok()?;
        let line = parts.next()?.parse().ok()?;
        let file = parts.next()?.to_string();
        (!file.is_empty()).then_some((file, line, column))
    }

    /// A frame's place as the program knows it: the program's by its name and its own line
    /// numbers, a module's by its name under the module paths.
    fn program_site(file: &str, line: u32, column: u32, shape: &Shape) -> (String, u32, u32) {
        if file == "<program>" {
            let line = line.saturating_sub(shape.program_line - 1).max(1);
            (shape.program.clone(), line, column)
        } else {
            (shape.roots.display(file), line, column)
        }
    }

    /// A stack line with its frame as the program knows it; None for a builtin's frame.
    fn program_frame(line: &str, shape: &Shape) -> Option<String> {
        let Some((file, at, column)) = frame_location(line) else {
            return Some(line.to_string());
        };
        if builtin_frame(&file) {
            return None;
        }
        let raw = format!("{file}:{at}:{column}");
        let (file, at, column) = program_site(&file, at, column, shape);
        Some(line.replacen(&raw, &format!("{file}:{at}:{column}"), 1))
    }

    /// Where an error happened, as the program knows it: the innermost frame that is not a
    /// builtin's, or, for an error without frames (a syntax error), its place in the program.
    fn error_site(
        message: &str,
        location: Option<(u32, u32)>,
        shape: &Shape,
    ) -> Option<(String, u32, u32)> {
        let frames: Vec<_> = message.lines().filter_map(frame_location).collect();
        if frames.is_empty() {
            return location.map(|(line, column)| program_site("<program>", line, column, shape));
        }
        frames
            .into_iter()
            .find(|(file, ..)| !builtin_frame(file))
            .map(|(file, line, column)| program_site(&file, line, column, shape))
    }

    /// A program whose imports could not be prepared: a module (or the program) that does not
    /// parse or compile is a syntax error at its place in its file, an import that does not
    /// resolve names its specifier. `details.param` is the input to fix: the program's (code,
    /// path or text), or module_paths for a module file's.
    fn prepare_error(error: ModuleError, shape: &Shape) -> CommandError {
        let program_param = shape.program_param;
        match error {
            ModuleError::Parse { name, diagnostic } | ModuleError::Compile { name, diagnostic } => {
                // The program's source starts with the stub's line.
                let (file, location, param) = if name == "<program>" {
                    let location = diagnostic
                        .location
                        .map(|(line, column)| (line.saturating_sub(1).max(1), column));
                    (shape.program.clone(), location, program_param)
                } else {
                    (
                        shape.roots.display(&name),
                        diagnostic.location,
                        "module_paths",
                    )
                };
                let message = diagnostic.message_lossy();
                let first = message.lines().next().unwrap_or("").trim();
                let mut details =
                    json!({"kind": diagnostic.kind.name(), "file": file, "param": param});
                let at = match location {
                    Some((line, column)) => {
                        details["line"] = json!(line);
                        details["column"] = json!(column);
                        format!("{file}:{line}:{column}")
                    }
                    None => file,
                };
                // Without a place, the source was refused for its size.
                let hint = match location {
                    Some(_) => diagnostic.suggestions_lossy().into_iter().next(),
                    None => Some("config.script_max_source_bytes caps the program and each module; raise it or split the module.".to_string()),
                };
                let error = CommandError::new(ErrorCode::ValidationError, format!("{at}: {first}"))
                    .with_details(details);
                match hint {
                    Some(hint) => error.with_hint(hint),
                    None => error,
                }
            }
            ModuleError::Load {
                referrer,
                specifier,
                message,
            } => {
                let message = if message.contains(&format!("'{specifier}'")) {
                    message
                } else {
                    format!("import '{specifier}': {message}")
                };
                let (by, param) = match referrer {
                    Some(referrer) => (
                        format!(" (imported by {})", shape.roots.display(&referrer)),
                        "module_paths",
                    ),
                    None => (String::new(), program_param),
                };
                CommandError::new(
                    ErrorCode::ValidationError,
                    format!("script.run: {message}{by}"),
                )
                .with_details(json!({"import": specifier, "param": param}))
                .with_hint("Imports load \"bpy\", \"mathutils\", \"bpy_extras.object_utils\" and files under module_paths (or config.script_module_paths): import './x.js' or 'dir/x.js', never an absolute path or one leaving them.")
            }
            other => CommandError::new(ErrorCode::InternalError, format!("script.run: {other}")),
        }
    }
    /// For "ba.x.y is not a function": the closest ba command name.
    fn name_hint(message: &str) -> Option<String> {
        let first = message.lines().next()?;
        let start = first.find("ba.")?;
        let name: String = first[start + 3..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
            .collect();
        let name = name.trim_end_matches('.');
        if !first.contains("is not a function") || name.is_empty() {
            return None;
        }
        let registry = ba_spec::SpecRegistry::load_all();
        let best = registry
            .names()
            .into_iter()
            .map(|cmd| (ba_spec::edit_distance(&cmd, name), cmd))
            .min()?;
        (best.0 <= 3).then(|| {
            format!(
                "No command ba.{name}; did you mean ba.{}? ba describe {} lists its parameters.",
                best.1, best.1
            )
        })
    }

    fn round3(value: f64) -> f64 {
        (value * 1000.0).round() / 1000.0
    }
}
