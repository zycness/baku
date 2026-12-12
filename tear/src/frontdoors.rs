//! M-FD-1..3: the three front doors of one daemon must behave as one.
//!
//! One direct (GPU-free) daemon per trial, started in the trial's own runtime directory, and
//! three ways in: the harness socket client, the real "ba" CLI (--socket/--token) and a "ba mcp"
//! child speaking MCP JSON-RPC over stdio, all aimed at that daemon. Every step draws a compact
//! command plan from a small generator and sends it through one door:
//!
//! - **M-FD-1** a read-only command run through all three doors on the same state returns the
//!   same result (after dropping the volatile fields documented below), or the same error code;
//!   a mutating command one door rejects fails with the same code when the socket runs it.
//! - **M-FD-2** the CLI exit status and the JSON error code on stderr, and MCP isError plus the
//!   tool error's code, agree with the socket's error code, following the documented mapping
//!   (ba_mcp::result::exit_code: 2 usage, 3 not found, 5 state, 1 other failures; a success
//!   whose result says ok: false, scene.validate with errors, exits 6; an unknown command is an
//!   unknown MCP tool, JSON-RPC -32602).
//! - **M-FD-3** after a mutating command through the CLI or MCP, the scene (a bpy probe through
//!   script.run) equals what the socket path would have produced: the reference model's view.
//!
//! The model is crate::model::Scene; mutations are session.reset and script.run programs that
//! edit through the bpy binding (fixed code, the values in `params`): create a cube, plane or
//! empty (D.meshes.new + from_pydata, D.objects.new, link), set its transform, D.objects.remove,
//! get-or-create a material, put it in material slot 0, and add a named SUBSURF modifier. Each
//! mutation carries its outcome in the current state: a program that reaches a missing name
//! (D.objects.get gives null), an object type without material slots or modifiers (data is null,
//! modifiers.new gives null), or a name Blender made unique (an existing object or modifier name
//! comes back with a .001 suffix, which the program refuses after creating it) fails with
//! SCRIPT_ERROR, and the atomic run must leave the scene exactly as before (M-FD-3's probe).
//! Modifier names are explicit and drawn from a tiny set, so duplicates are generated on purpose.
//!
//! Also spot-checks **P-CLI-2** for read-only commands: the typed-flag form (--flag value) and
//! --json produce the same result and exit status.

use crate::harness::probe::probe;
use crate::harness::{AppTest, Choice, Client, Ctx, Daemon, DaemonOpts};
use crate::model::{self, MeshCounts, Modifier, Obj, Scene, Source};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};
use tear_host::{Failure, GenDesc, TestInfo, g};

// ---------------------------------------------------------------------------------------------
// The plan: one action is either a read compared across the doors, a typed-flag comparison, one
// mutation through one door, or an unknown command through one door.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Door {
    Socket,
    Cli,
    Mcp,
}

impl Door {
    fn name(self) -> &'static str {
        match self {
            Door::Socket => "socket",
            Door::Cli => "cli",
            Door::Mcp => "mcp",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op")]
enum Op {
    Read { read: Read },
    Typed { read: Read },
    Mutate { door: Door, mutation: Mut },
    Unknown { door: Door },
}

/// Read-only commands. Every variant maps to one (command, params) pair; a few are deliberately
/// invalid so the error path is compared across the doors too.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "read")]
enum Read {
    Ping,
    Info,
    /// A read-only script.run listing the materials and their users.
    Materials,
    /// snapshot.diff of the live scene against the baseline saved at open.
    Snapshots,
    Validate,
    Inspect {
        #[serde(default)]
        limit: Option<u32>,
        #[serde(default)]
        prefix: Option<String>,
        #[serde(default)]
        types: Option<Vec<String>>,
        #[serde(default)]
        detail: bool,
    },
    /// limit has the wrong JSON type.
    InspectBadLimit,
    /// detail has the wrong JSON type.
    InspectBadDetail,
    /// An unknown parameter.
    InspectExtra,
    ObjectInspect {
        slot: u32,
    },
    /// Missing the required "name".
    ObjectInspectNoName,
}

impl Read {
    /// The wire command and its params.
    fn command(&self) -> (String, Value) {
        match self {
            Read::Ping => ("session.ping".into(), json!({})),
            Read::Info => ("session.info".into(), json!({})),
            Read::Materials => ("script.run".into(), json!({"code": MATERIALS_JS})),
            Read::Snapshots => ("snapshot.diff".into(), json!({})),
            Read::Validate => ("scene.validate".into(), json!({})),
            Read::Inspect {
                limit,
                prefix,
                types,
                detail,
            } => {
                let mut p = serde_json::Map::new();
                if let Some(limit) = limit {
                    p.insert("limit".into(), json!(limit));
                }
                if let Some(prefix) = prefix {
                    p.insert("name_prefix".into(), json!(prefix));
                }
                if let Some(types) = types {
                    p.insert("type_filter".into(), json!(types));
                }
                if *detail {
                    p.insert("detail".into(), json!(true));
                }
                ("scene.inspect".into(), Value::Object(p))
            }
            Read::InspectBadLimit => ("scene.inspect".into(), json!({"limit": "many"})),
            Read::InspectBadDetail => ("scene.inspect".into(), json!({"detail": 3})),
            Read::InspectExtra => ("scene.inspect".into(), json!({"bogus": 1})),
            Read::ObjectInspect { slot } => (
                "scene.object_inspect".into(),
                json!({"name": object_name(*slot)}),
            ),
            Read::ObjectInspectNoName => ("scene.object_inspect".into(), json!({})),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum Prim {
    Cube,
    Plane,
    Empty,
}

impl Prim {
    fn kind(self) -> &'static str {
        match self {
            Prim::Cube => "cube",
            Prim::Plane => "plane",
            Prim::Empty => "empty",
        }
    }
}

/// One mutation, with its parameters as small integers so the generator stays tape-friendly.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum Mut {
    Reset,
    Create {
        primitive: Prim,
        slot: u32,
        loc: [i32; 3],
        rot: [i32; 3],
        scale: [i32; 3],
    },
    Transform {
        slot: u32,
        loc: [i32; 3],
        rot: [i32; 3],
        scale: [i32; 3],
    },
    Delete {
        slot: u32,
    },
    Material {
        mi: u32,
    },
    Assign {
        slot: u32,
        mi: u32,
    },
    Modifier {
        slot: u32,
        name: u32,
    },
}

/// What the model expects a mutation to do in the current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Ok,
    /// Must fail with exactly this documented error code.
    Err(&'static str),
}

/// The Materials read: names and user counts, read-only.
const MATERIALS_JS: &str = "return D.materials.keys().map((n) => [n, D.materials.get(n).users]);";

/// Creates `params.name` as a cube, plane (unit-size meshes from from_pydata) or empty in the
/// scene collection, with the given transform (rotation in degrees). Blender gives a taken name
/// a .001 suffix; the program refuses that after creating it, so the run rolls back.
const CREATE_JS: &str = r#"
const {name, primitive, location, rotation_degrees, scale} = params;
const shapes = {
  cube: [[[-1, -1, -1], [1, -1, -1], [1, 1, -1], [-1, 1, -1], [-1, -1, 1], [1, -1, 1], [1, 1, 1], [-1, 1, 1]],
         [[0, 3, 2, 1], [4, 5, 6, 7], [0, 1, 5, 4], [1, 2, 6, 5], [2, 3, 7, 6], [3, 0, 4, 7]]],
  plane: [[[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0]], [[0, 1, 2, 3]]],
};
let me = null;
if (shapes[primitive]) {
  me = D.meshes.new(name);
  me.from_pydata(shapes[primitive][0], [], shapes[primitive][1]);
  me.update();
}
const ob = D.objects.new(name, me);
C.scene.collection.objects.link(ob);
if (ob.name !== name) throw new Error(`an object named ${name} already exists`);
ob.location = location;
ob.rotation_euler = rotation_degrees.map((d) => d * Math.PI / 180);
ob.scale = scale;
return ob.name;
"#;

/// Sets an object's transform (rotation in degrees).
const TRANSFORM_JS: &str = r#"
const ob = D.objects.get(params.name);
ob.location = params.location;
ob.rotation_euler = params.rotation_degrees.map((d) => d * Math.PI / 180);
ob.scale = params.scale;
return ob.name;
"#;

const DELETE_JS: &str = "D.objects.remove(D.objects.get(params.name));";

/// Get-or-create: an existing material is kept as it is.
const MATERIAL_JS: &str =
    "return (D.materials.get(params.name) || D.materials.new(params.name)).name;";

/// Puts the material in the object's first material slot (appending one when there is none).
const ASSIGN_JS: &str = r#"
const ob = D.objects.get(params.object);
const mat = D.materials.get(params.material);
if (!mat) throw new Error(`no material ${params.material}`);
const slots = ob.data.materials;
if (slots.length) slots[0] = mat;
else slots.append(mat);
return ob.material_slots.length;
"#;

/// Adds a named SUBSURF modifier; Blender gives a taken name a .001 suffix, which the program
/// refuses after adding it, so the run rolls back.
const MODIFIER_JS: &str = r#"
const ob = D.objects.get(params.object);
const m = ob.modifiers.new(params.name, 'SUBSURF');
m.levels = params.levels;
m.render_levels = params.levels;
if (m.name !== params.name) throw new Error(`a modifier named ${params.name} already exists`);
return m.name;
"#;

fn script(code: &str, params: Value) -> (String, Value) {
    (
        "script.run".into(),
        json!({"code": code.trim(), "params": params}),
    )
}

fn object_name(slot: u32) -> String {
    format!("fd{slot}")
}

fn material_name(mi: u32) -> String {
    format!("mat{mi}")
}

fn quarters(v: [i32; 3]) -> Vec<f64> {
    v.iter().map(|x| f64::from(*x) / 4.0).collect()
}

fn ints(v: [i32; 3]) -> Vec<i64> {
    v.iter().map(|x| i64::from(*x)).collect()
}

impl Mut {
    fn command(&self) -> (String, Value) {
        match self {
            Mut::Reset => ("session.reset".into(), json!({})),
            Mut::Create {
                primitive,
                slot,
                loc,
                rot,
                scale,
            } => script(
                CREATE_JS,
                json!({
                    "primitive": primitive.kind(),
                    "name": object_name(*slot),
                    "location": quarters(*loc),
                    "rotation_degrees": ints(*rot),
                    "scale": ints(*scale),
                }),
            ),
            Mut::Transform {
                slot,
                loc,
                rot,
                scale,
            } => script(
                TRANSFORM_JS,
                json!({
                    "name": object_name(*slot),
                    "location": quarters(*loc),
                    "rotation_degrees": ints(*rot),
                    "scale": ints(*scale),
                }),
            ),
            Mut::Delete { slot } => script(DELETE_JS, json!({"name": object_name(*slot)})),
            Mut::Material { mi } => script(MATERIAL_JS, json!({"name": material_name(*mi)})),
            Mut::Assign { slot, mi } => script(
                ASSIGN_JS,
                json!({"object": object_name(*slot), "material": material_name(*mi)}),
            ),
            // Names come from a tiny generated set, so a repeat on the same object is an
            // explicit duplicate the program refuses.
            Mut::Modifier { slot, name } => script(
                MODIFIER_JS,
                json!({"object": object_name(*slot), "name": format!("Sub{name}"), "levels": 2}),
            ),
        }
    }

    /// What the program does with these params in this state: it must succeed, or fail with
    /// SCRIPT_ERROR, and a failure must leave the scene alone (the run is atomic).
    fn expect(&self, scene: &Scene) -> Expect {
        let fail = Expect::Err("SCRIPT_ERROR");
        match self {
            Mut::Reset | Mut::Material { .. } => Expect::Ok,
            // The name is taken: Blender suffixes it and the program refuses that.
            Mut::Create { slot, .. } => {
                if scene.objects.contains_key(&object_name(*slot)) {
                    fail
                } else {
                    Expect::Ok
                }
            }
            Mut::Transform { slot, .. } | Mut::Delete { slot } => {
                if scene.objects.contains_key(&object_name(*slot)) {
                    Expect::Ok
                } else {
                    fail
                }
            }
            // A missing object or material, or an object without data (an EMPTY has no
            // material slots).
            Mut::Assign { slot, mi } => match scene.objects.get(&object_name(*slot)) {
                Some(o) if o.kind == "MESH" && scene.materials.contains(&material_name(*mi)) => {
                    Expect::Ok
                }
                _ => fail,
            },
            // A missing object, a type that takes no modifier (modifiers.new gives null) or a
            // taken modifier name.
            Mut::Modifier { slot, name } => match scene.objects.get(&object_name(*slot)) {
                Some(o)
                    if o.kind == "MESH"
                        && !o.modifiers.iter().any(|m| m.name == format!("Sub{name}")) =>
                {
                    Expect::Ok
                }
                _ => fail,
            },
        }
    }

    /// Applies the mutation to the model after the daemon accepted it.
    fn apply(&self, scene: &mut Scene) {
        match self {
            Mut::Reset => *scene = Scene::default(),
            Mut::Create {
                primitive,
                slot,
                loc,
                rot,
                scale,
            } => {
                let (kind, mesh) = match primitive {
                    Prim::Cube => (
                        "MESH",
                        Some(MeshCounts {
                            v: 8,
                            e: 12,
                            f: 6,
                            l: 24,
                        }),
                    ),
                    Prim::Plane => (
                        "MESH",
                        Some(MeshCounts {
                            v: 4,
                            e: 4,
                            f: 1,
                            l: 4,
                        }),
                    ),
                    Prim::Empty => ("EMPTY", None),
                };
                let data = mesh.map(|m| scene.new_data(Some(m)));
                let mut obj = Obj::new(kind, data);
                obj.location = [
                    f64::from(loc[0]) / 4.0,
                    f64::from(loc[1]) / 4.0,
                    f64::from(loc[2]) / 4.0,
                ];
                obj.rotation = [
                    f64::from(rot[0]).to_radians(),
                    f64::from(rot[1]).to_radians(),
                    f64::from(rot[2]).to_radians(),
                ];
                obj.scale = [
                    f64::from(scale[0]),
                    f64::from(scale[1]),
                    f64::from(scale[2]),
                ];
                scene.objects.insert(object_name(*slot), obj);
            }
            Mut::Transform {
                slot,
                loc,
                rot,
                scale,
            } => {
                let name = object_name(*slot);
                if let Some(obj) = scene.objects.get_mut(&name) {
                    obj.location = [
                        f64::from(loc[0]) / 4.0,
                        f64::from(loc[1]) / 4.0,
                        f64::from(loc[2]) / 4.0,
                    ];
                    obj.rotation = [
                        f64::from(rot[0]).to_radians(),
                        f64::from(rot[1]).to_radians(),
                        f64::from(rot[2]).to_radians(),
                    ];
                    obj.scale = [
                        f64::from(scale[0]),
                        f64::from(scale[1]),
                        f64::from(scale[2]),
                    ];
                }
            }
            Mut::Delete { slot } => scene.delete(&[object_name(*slot)]),
            Mut::Material { mi } => {
                scene.materials.insert(material_name(*mi));
            }
            Mut::Assign { slot, mi } => {
                let name = object_name(*slot);
                if let Some(data) = scene.objects[&name].data
                    && let Some(datablock) = scene.datas.get_mut(&data)
                {
                    // slot_index defaults to 0; the model keeps one slot.
                    if datablock.materials.is_empty() {
                        datablock.materials.push(None);
                    }
                    datablock.materials[0] = Some(material_name(*mi));
                }
            }
            Mut::Modifier { slot, name } => {
                if let Some(obj) = scene.objects.get_mut(&object_name(*slot)) {
                    obj.modifiers.push(Modifier {
                        name: format!("Sub{name}"),
                        kind: "SUBSURF".into(),
                        show_viewport: true,
                        show_render: true,
                        levels: 2,
                    });
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------------------------

fn door_gen() -> GenDesc {
    g::element(["Socket", "Cli", "Mcp"])
}

fn vec3(min: i64, max: i64) -> GenDesc {
    g::tuple([g::int(min, max), g::int(min, max), g::int(min, max)])
}

fn valid_read_gen() -> GenDesc {
    g::frequency([
        (3, g::constant(json!({"read": "Ping"}))),
        (3, g::constant(json!({"read": "Info"}))),
        (3, g::constant(json!({"read": "Materials"}))),
        (2, g::constant(json!({"read": "Snapshots"}))),
        (2, g::constant(json!({"read": "Validate"}))),
        (
            8,
            g::object([
                ("read", g::constant("Inspect")),
                ("limit", g::one_of([g::constant(Value::Null), g::int(0, 3)])),
                (
                    "prefix",
                    g::one_of([g::constant(Value::Null), g::element(["fd", "mat", "zz"])]),
                ),
                (
                    "types",
                    g::one_of([
                        g::constant(Value::Null),
                        g::constant(json!(["MESH"])),
                        g::constant(json!(["EMPTY"])),
                    ]),
                ),
                ("detail", g::boolean()),
            ]),
        ),
        (
            6,
            g::object([
                ("read", g::constant("ObjectInspect")),
                ("slot", g::int(0, 3)),
            ]),
        ),
    ])
}

fn read_gen() -> GenDesc {
    g::object([
        ("op", g::constant("Read")),
        (
            "read",
            g::frequency([
                (10, valid_read_gen()),
                (1, g::constant(json!({"read": "InspectBadLimit"}))),
                (1, g::constant(json!({"read": "InspectBadDetail"}))),
                (1, g::constant(json!({"read": "InspectExtra"}))),
                (1, g::constant(json!({"read": "ObjectInspectNoName"}))),
            ]),
        ),
    ])
}

fn typed_gen() -> GenDesc {
    g::object([("op", g::constant("Typed")), ("read", valid_read_gen())])
}

fn mutate_gen() -> GenDesc {
    g::object([
        ("op", g::constant("Mutate")),
        ("door", door_gen()),
        (
            "mutation",
            g::frequency([
                (1, g::object([("kind", g::constant("Reset"))])),
                (
                    5,
                    g::object([
                        ("kind", g::constant("Create")),
                        ("primitive", g::element(["Cube", "Plane", "Empty"])),
                        ("slot", g::int(0, 3)),
                        ("loc", vec3(-8, 8)),
                        ("rot", vec3(-180, 180)),
                        ("scale", vec3(1, 3)),
                    ]),
                ),
                (
                    4,
                    g::object([
                        ("kind", g::constant("Transform")),
                        ("slot", g::int(0, 3)),
                        ("loc", vec3(-8, 8)),
                        ("rot", vec3(-180, 180)),
                        ("scale", vec3(1, 3)),
                    ]),
                ),
                (
                    2,
                    g::object([("kind", g::constant("Delete")), ("slot", g::int(0, 3))]),
                ),
                (
                    2,
                    g::object([("kind", g::constant("Material")), ("mi", g::int(0, 2))]),
                ),
                (
                    3,
                    g::object([
                        ("kind", g::constant("Assign")),
                        ("slot", g::int(0, 3)),
                        ("mi", g::int(0, 2)),
                    ]),
                ),
                (
                    3,
                    g::object([
                        ("kind", g::constant("Modifier")),
                        ("slot", g::int(0, 3)),
                        ("name", g::int(0, 1)),
                    ]),
                ),
            ]),
        ),
    ])
}

// ---------------------------------------------------------------------------------------------
// The CLI and MCP child processes
// ---------------------------------------------------------------------------------------------

struct CliCall {
    exit: Option<i32>,
    stdout: String,
    stderr: String,
}

impl CliCall {
    fn out_json(&self) -> Option<Value> {
        parse_json(&self.stdout)
    }

    fn err_json(&self) -> Option<Value> {
        parse_json(&self.stderr)
    }

    /// The error code in the CLI's stderr JSON: {"ok":false,"error":{"code":..}}.
    fn err_code(&self) -> Option<String> {
        self.err_json()?
            .get("error")?
            .get("code")?
            .as_str()
            .map(str::to_string)
    }

    /// A locally-rejected invocation (bad argv/params/unknown command) carries no request id;
    /// a daemon error reply echoes the request id. That is the documented 2-vs-1 split.
    fn local_rejection(&self) -> Option<bool> {
        Some(self.err_json()?.get("id").is_none())
    }
}

fn parse_json(text: &str) -> Option<Value> {
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        serde_json::from_str(text).ok()
    }
}

struct McpCall {
    raw: Option<Value>,
    transport: Option<String>,
}

impl McpCall {
    fn is_error(&self) -> Option<bool> {
        self.raw.as_ref()?.get("result")?.get("isError")?.as_bool()
    }

    /// A tool result's structuredContent (the result, or the error object), else the JSON
    /// of its first text block.
    fn payload(&self) -> Option<Value> {
        let result = self.raw.as_ref()?.get("result")?;
        if let Some(structured) = result.get("structuredContent") {
            return Some(structured.clone());
        }
        parse_json(
            result
                .get("content")?
                .as_array()?
                .first()?
                .get("text")?
                .as_str()?,
        )
    }

    fn protocol_code(&self) -> Option<i64> {
        self.raw.as_ref()?.get("error")?.get("code")?.as_i64()
    }

    fn describe(&self) -> String {
        match (&self.raw, &self.transport) {
            (_, Some(t)) => format!("transport error: {t}"),
            (Some(v), _) => v.to_string(),
            (None, None) => "no reply".into(),
        }
    }
}

/// One long-lived "ba mcp" child per trial.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    closed: bool,
}

impl Mcp {
    fn start(daemon: &Daemon) -> Result<Self, Failure> {
        let bin = crate::harness::daemon::bin_tool("ba")?;
        let mut cmd = Command::new(&bin);
        cmd.arg("mcp")
            .arg("--session")
            .arg(daemon.session())
            .env("BAKU_SOCKET", daemon.socket())
            // An explicit socket never autostarts; be explicit so a vanished daemon can never
            // make the child spawn a second one.
            .env("BAKU_MCP_AUTOSTART", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(token) = daemon.token() {
            cmd.env("BAKU_TOKEN", token);
        }
        let mut child = cmd.spawn().map_err(|e| {
            Failure::assert("mcp-start", format!("spawn {} mcp: {e}", bin.display()))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Failure::assert("mcp-start", "ba mcp child has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Failure::assert("mcp-start", "ba mcp child has no stdout"))?;
        let mut mcp = Mcp {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            next_id: 0,
            closed: false,
        };
        mcp.handshake()?;
        Ok(mcp)
    }

    fn handshake(&mut self) -> Result<(), Failure> {
        let v = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "ba-tear", "version": "0"},
            }),
        )?;
        if v.get("protocolVersion").and_then(Value::as_str).is_none() {
            return Err(Failure::assert(
                "mcp-start",
                format!("initialize returned no protocolVersion: {v}"),
            ));
        }
        self.notify("notifications/initialized")?;
        let tools = self.request("tools/list", json!({}))?;
        let names: Vec<&str> = tools
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        for needed in ["scene_inspect", "session_ping"] {
            if !names.contains(&needed) {
                return Err(Failure::assert(
                    "mcp-start",
                    format!("tools/list has no {needed} ({} tools)", names.len()),
                ));
            }
        }
        Ok(())
    }

    fn send(&mut self, message: &Value) -> Result<(), Failure> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| Failure::assert("mcp-transport", "ba mcp stdin is closed"))?;
        let line = serde_json::to_string(message)
            .map_err(|e| Failure::assert("mcp-transport", e.to_string()))?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
            .map_err(|e| Failure::assert("mcp-transport", format!("write to ba mcp: {e}")))
    }

    fn read_reply(&mut self) -> Result<Value, Failure> {
        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|e| Failure::assert("mcp-transport", format!("read from ba mcp: {e}")))?;
        if n == 0 {
            return Err(Failure::assert(
                "mcp-transport",
                "ba mcp closed stdout before replying",
            ));
        }
        parse_json(&line).ok_or_else(|| {
            Failure::assert("mcp-transport", format!("ba mcp wrote non-JSON: {line:?}"))
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let reply = self.read_reply()?;
        if reply.get("id").and_then(Value::as_i64) != Some(id as i64) {
            return Err(Failure::assert(
                "mcp-transport",
                format!("reply id mismatch for {method}: {reply}"),
            ));
        }
        if let Some(error) = reply.get("error") {
            return Err(Failure::assert(
                "mcp-transport",
                format!("{method} failed at the JSON-RPC layer: {error}"),
            ));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }

    fn notify(&mut self, method: &str) -> Result<(), Failure> {
        self.send(&json!({"jsonrpc": "2.0", "method": method}))
    }

    /// One tools/call, with protocol errors and transport errors kept as data so the caller can
    /// judge them (M-FD-2 counts an unknown command as an unknown tool).
    fn call_tool(&mut self, cmd: &str, params: &Value) -> Result<McpCall, Failure> {
        self.next_id += 1;
        let id = self.next_id;
        let tool = cmd.replace('.', "_");
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": tool, "arguments": params},
        }))?;
        let reply = match self.read_reply() {
            Ok(reply) => reply,
            Err(e) => {
                return Ok(McpCall {
                    raw: None,
                    transport: Some(e.message),
                });
            }
        };
        if reply.get("id").and_then(Value::as_i64) != Some(id as i64) {
            return Ok(McpCall {
                raw: None,
                transport: Some(format!("reply id mismatch: {reply}")),
            });
        }
        Ok(McpCall {
            raw: Some(reply),
            transport: None,
        })
    }

    /// Closes stdin (EOF) and waits for (and reaps) the child.
    fn finish(&mut self) -> Result<(), Failure> {
        self.closed = true;
        drop(self.stdin.take());
        let pid = self.child.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break None,
            }
        };
        let status = match status {
            Some(status) => status,
            None => {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err(Failure::assert(
                    "M-ALL-3@mcp",
                    format!("ba mcp pid {pid} didn't exit after stdin closed"),
                ));
            }
        };
        if !status.success() {
            return Err(Failure::assert(
                "M-ALL-3@mcp",
                format!("ba mcp exited with {status}"),
            ));
        }
        Ok(())
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.closed {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------------------------

struct App {
    d: Daemon,
    c: Client,
    mcp: Mcp,
    scene: Scene,
    cli: PathBuf,
    token: Option<String>,
    plant: Option<String>,
}

struct Frontdoors;

impl AppTest for Frontdoors {
    type App = App;
    type Action = Op;
    type Reply = Value;
    type State = Value;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "frontdoors".into(),
            description: Some(
                "M-FD-1..3: the socket, ba CLI and ba mcp front doors agree, error for error, and \
                 leave one state"
                    .into(),
            ),
            max_steps: Some(14),
            // The default plant breaks the CLI result comparison (M-FD-1); --bug-name fd-exit
            // and --bug-name fd-state break M-FD-2 and M-FD-3.
            bug: Some("fd-result".into()),
            ..Default::default()
        }
    }

    fn open(&self, ctx: &mut Ctx<Value>) -> Result<App, Failure> {
        let mut d = Daemon::start(
            &ctx.host,
            DaemonOpts::direct("frontdoors").token("teartest-frontdoors"),
        )?;
        let mut c = d.client()?;
        // A deterministic empty scene, so the model starts at Scene::default().
        c.call("session.reset", json!({}))?
            .expect_ok("frontdoors-open")?;
        // The baseline the Snapshots read diffs against (session.reset keeps snapshots).
        c.call("snapshot.save", json!({}))?
            .expect_ok("frontdoors-open")?;
        let observed = probe(&mut c)?;
        let expected = Scene::default().view(Source::Probe);
        if let Err(m) = model::compare(&expected, &model::probe_view(&observed)) {
            return Err(Failure::assert(
                "frontdoors-open@scene",
                format!("after session.reset the scene isn't empty: {}", m.message()),
            ));
        }
        let mcp = Mcp::start(&d)?;
        let cli = crate::harness::daemon::bin_tool("ba")?;
        let token = d.token().map(str::to_string);
        // M-ALL-1 already covers the daemon's liveness from here on.
        d.ping()?;
        Ok(App {
            d,
            c,
            mcp,
            scene: Scene::default(),
            cli,
            token,
            plant: ctx.bug.clone(),
        })
    }

    fn choices(&self, app: &App, _ctx: &Ctx<Value>) -> Vec<Choice<Op>> {
        let mut out = vec![
            Choice::generated("read", read_gen()).weight(5),
            Choice::generated("typed", typed_gen()).weight(1),
            Choice::generated("mutate", mutate_gen()).weight(7),
            Choice::generated(
                "unknown",
                g::object([("op", g::constant("Unknown")), ("door", door_gen())]),
            )
            .weight(1),
        ];
        // Valid mutations need something to target; the random generator often picks a missing
        // slot, so also offer exact ones against what the model says is there. This keeps the
        // successful CLI/MCP paths (M-FD-3) in every trial's reach and still shrinks well.
        let doors = [Door::Socket, Door::Cli, Door::Mcp];
        let first_material = app.scene.materials.iter().find_map(|m| {
            m.strip_prefix("mat")?
                .parse::<u32>()
                .ok()
                .map(|_| m.clone())
        });
        for (name, obj) in app.scene.objects.iter().take(1) {
            let Some(slot) = name
                .strip_prefix("fd")
                .and_then(|rest| rest.parse::<u32>().ok())
            else {
                continue;
            };
            for door in doors {
                out.push(
                    Choice::exact(Op::Mutate {
                        door,
                        mutation: Mut::Transform {
                            slot,
                            loc: [1, -2, 3],
                            rot: [15, -30, 45],
                            scale: [2, 1, 3],
                        },
                    })
                    .weight(1),
                );
            }
            if obj.kind == "MESH" {
                for door in doors {
                    out.push(
                        Choice::exact(Op::Mutate {
                            door,
                            mutation: Mut::Modifier {
                                slot,
                                name: obj.modifiers.len() as u32,
                            },
                        })
                        .weight(3),
                    );
                }
            }
            if obj.kind == "MESH"
                && let Some(name) = obj
                    .modifiers
                    .first()
                    .and_then(|m| m.name.strip_prefix("Sub"))
                    .and_then(|rest| rest.parse::<u32>().ok())
            {
                // The explicit duplicate name is INVALID_STATE (223b8c5); keep it in reach.
                for door in doors {
                    out.push(
                        Choice::exact(Op::Mutate {
                            door,
                            mutation: Mut::Modifier { slot, name },
                        })
                        .weight(1),
                    );
                }
            }
            if obj.kind == "MESH"
                && let Some(material) = &first_material
            {
                let mi = material
                    .strip_prefix("mat")
                    .and_then(|rest| rest.parse::<u32>().ok())
                    .unwrap_or(0);
                for door in doors {
                    out.push(
                        Choice::exact(Op::Mutate {
                            door,
                            mutation: Mut::Assign { slot, mi },
                        })
                        .weight(1),
                    );
                }
            }
        }
        out
    }

    fn act(&self, app: &mut App, action: Op, _ctx: &mut Ctx<Value>) -> Result<Value, Failure> {
        match action {
            Op::Read { read } => app.read(&read, false),
            Op::Typed { read } => app.read(&read, true),
            Op::Mutate { door, mutation } => app.mutate(door, &mutation),
            Op::Unknown { door } => app.unknown(door),
        }
    }

    fn observe(&self, app: &App) -> Value {
        json!({
            "objects": app.scene.objects.keys().collect::<Vec<_>>(),
            "materials": app.scene.materials,
        })
    }

    fn daemons<'a>(&self, app: &'a mut App) -> Vec<&'a mut Daemon> {
        vec![&mut app.d]
    }

    fn finish(&self, app: &mut App, _ctx: &mut Ctx<Value>) -> Result<(), Failure> {
        app.mcp.finish()
    }
}

impl App {
    fn run_cli(
        &self,
        cmd: &str,
        params: &Value,
        typed: Option<&[String]>,
    ) -> Result<CliCall, Failure> {
        let socket = self.d.socket();
        let mut command = Command::new(&self.cli);
        command.arg("--socket").arg(socket);
        if let Some(token) = &self.token {
            command.arg("--token").arg(token);
        }
        command.arg(cmd);
        match typed {
            Some(flags) => {
                command.args(flags);
            }
            None => {
                command.arg("--json").arg(params.to_string());
            }
        }
        let output = command.output().map_err(|e| {
            Failure::assert(
                "cli-run",
                format!("spawn {} {cmd}: {e}", self.cli.display()),
            )
        })?;
        Ok(CliCall {
            exit: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// A read-only command: the same command through all three doors on the same state.
    fn read(&mut self, read: &Read, typed: bool) -> Result<Value, Failure> {
        let (cmd, params) = read.command();
        if typed {
            // P-CLI-2 spot check: --flag value equals --json (read-only, so a second call is
            // harmless). A typed form can't express an invalid payload, so only valid reads.
            let flags = typed_flags(&params);
            let by_json = self.run_cli(&cmd, &params, None)?;
            let by_flags = self.run_cli(&cmd, &params, Some(&flags))?;
            if by_json.exit != by_flags.exit {
                return Err(Failure::mismatch(
                    format!("P-CLI-2@{cmd}.typed-exit"),
                    by_json.exit,
                    by_flags.exit,
                ));
            }
            match (by_json.exit, by_flags.exit) {
                (Some(0), Some(0)) => {
                    let want = self.expect_success(&cmd, &by_json)?;
                    let got = self.expect_success(&cmd, &by_flags)?;
                    compare_values(
                        &format!("P-CLI-2@{cmd}.typed"),
                        &normalize(&cmd, want),
                        &normalize(&cmd, got),
                        "the typed-flag form and --json differ",
                    )?;
                }
                _ => {
                    // Both rejected the command (e.g. object_inspect of a name that doesn't
                    // exist): the error code and the local/daemon split must agree.
                    let a = by_json.err_code();
                    let b = by_flags.err_code();
                    if a != b {
                        return Err(Failure::mismatch(
                            format!("P-CLI-2@{cmd}.typed-error"),
                            a.unwrap_or_else(|| "<none>".into()),
                            b.unwrap_or_else(|| "<none>".into()),
                        ));
                    }
                    if by_json.local_rejection() != by_flags.local_rejection() {
                        return Err(Failure::assert(
                            format!("P-CLI-2@{cmd}.typed-error-form"),
                            format!(
                                "one form rejected locally: {:?} vs {:?}",
                                by_json.stderr.trim(),
                                by_flags.stderr.trim()
                            ),
                        ));
                    }
                }
            }
            return Ok(json!({"cmd": cmd, "params": params, "typed": flags}));
        }

        let socket = self.c.call(&cmd, params.clone())?;
        let cli = self.run_cli(&cmd, &params, None)?;
        let mcp = self.mcp.call_tool(&cmd, &params)?;
        let socket_code = socket.code().map(|c| c.as_str().to_string());
        let compare_result = socket.is_ok();
        let want = if compare_result {
            Some(normalize(&cmd, socket.result.clone()))
        } else {
            None
        };
        self.check_cli(&cmd, &cli, socket_code.as_deref(), want.as_ref())?;
        self.check_mcp(&cmd, &mcp, socket_code.as_deref(), want.as_ref())?;
        Ok(json!({
            "cmd": cmd,
            "params": params,
            "code": socket_code,
        }))
    }

    fn unknown(&mut self, door: Door) -> Result<Value, Failure> {
        let cmd = "teartest.nope".to_string();
        let params = json!({});
        match door {
            Door::Socket => {
                let r = self.c.call(&cmd, params)?;
                let code = r.code().map(|c| c.as_str().to_string());
                if code.as_deref() != Some("UNKNOWN_COMMAND") {
                    return Err(Failure::mismatch(
                        "frontdoors-model@unknown-command.socket",
                        "UNKNOWN_COMMAND",
                        code.unwrap_or_else(|| "ok".into()),
                    ));
                }
                Ok(json!({"cmd": cmd, "door": door.name(), "code": code}))
            }
            Door::Cli | Door::Mcp => {
                let cli = if door == Door::Cli {
                    Some(self.run_cli(&cmd, &params, None)?)
                } else {
                    None
                };
                let mcp = if door == Door::Mcp {
                    Some(self.mcp.call_tool(&cmd, &params)?)
                } else {
                    None
                };
                // The socket is the reference: an unknown command is UNKNOWN_COMMAND there.
                let socket = self.c.call(&cmd, params)?;
                if socket.is_ok() {
                    return Err(Failure::assert(
                        "frontdoors-model@unknown-command",
                        "the daemon accepted teartest.nope",
                    ));
                }
                if let Some(cli) = &cli {
                    self.check_cli(&cmd, cli, Some("UNKNOWN_COMMAND"), None)?;
                }
                if let Some(mcp) = &mcp {
                    self.check_mcp(&cmd, mcp, Some("UNKNOWN_COMMAND"), None)?;
                }
                Ok(json!({"cmd": cmd, "door": door.name()}))
            }
        }
    }

    fn mutate(&mut self, door: Door, mutation: &Mut) -> Result<Value, Failure> {
        let (cmd, params) = mutation.command();
        let expect = mutation.expect(&self.scene);
        let valid = expect == Expect::Ok;
        match door {
            Door::Socket => {
                let reply = self.c.call(&cmd, params.clone())?;
                let code = reply.code().map(|c| c.as_str().to_string());
                if reply.is_ok() != valid {
                    return Err(Failure::assert(
                        format!("frontdoors-model@{cmd}.result"),
                        format!(
                            "the model expected {} but the daemon answered {}: {}",
                            if valid { "ok" } else { "an error" },
                            code.as_deref().unwrap_or("ok"),
                            reply.raw
                        ),
                    ));
                }
                if let Expect::Err(want) = expect
                    && code.as_deref() != Some(want)
                {
                    return Err(Failure::mismatch(
                        format!("frontdoors-model@{cmd}.code"),
                        want,
                        code.unwrap_or_else(|| "ok".into()),
                    ));
                }
                if valid {
                    mutation.apply(&mut self.scene);
                }
                self.check_state("frontdoors-model", &cmd, &params)?;
                Ok(json!({"cmd": cmd, "door": door.name(), "code": code}))
            }
            Door::Cli | Door::Mcp => {
                let (door_ok, detail) = match door {
                    Door::Cli => {
                        let cli = self.run_cli(&cmd, &params, None)?;
                        let ok = cli.exit == Some(0);
                        (ok, json!({"exit": cli.exit, "stderr": cli.stderr.trim()}))
                    }
                    Door::Mcp => {
                        let mcp = self.mcp.call_tool(&cmd, &params)?;
                        let ok = mcp.is_error() == Some(false);
                        (ok, json!({"reply": mcp.describe()}))
                    }
                    Door::Socket => unreachable!(),
                };
                if !valid && door_ok {
                    // The door accepted a command the socket rejects: a front-door divergence,
                    // not a scene difference.
                    return Err(Failure::assert(
                        format!("M-FD-1@{cmd}.door-accepts"),
                        format!(
                            "the socket rejects this command but {} accepted it: {}",
                            door.name(),
                            detail
                        ),
                    ));
                }
                if valid && !door_ok {
                    // A command the socket would apply failed at this door: the door lost a
                    // mutation (M-FD-3), e.g. a broken CLI/MCP params path.
                    return Err(Failure::assert(
                        format!("M-FD-3@{cmd}.result"),
                        format!(
                            "the socket applies this command but {} failed it: {}",
                            door.name(),
                            detail
                        ),
                    ));
                }
                if valid {
                    // The plant for M-FD-3: a CLI/MCP mutation that the daemon applied but the
                    // reference model did not, exactly what a door that lost a side effect does.
                    if self.plant.as_deref() != Some("fd-state") {
                        mutation.apply(&mut self.scene);
                    }
                    self.check_state("M-FD-3", &cmd, &params)?;
                    return Ok(json!({"cmd": cmd, "door": door.name(), "code": null}));
                }
                // The command failed at the door. The same params on the same state must fail
                // through the socket with the same code (M-FD-1), map to the same CLI/MCP form
                // (M-FD-2), and leave the scene alone (M-FD-3).
                let reference = self.c.call(&cmd, params.clone())?;
                if reference.is_ok() {
                    return Err(Failure::assert(
                        format!("M-FD-1@{cmd}.socket-accepts"),
                        format!(
                            "{} rejected this command but the socket accepted it: {}",
                            door.name(),
                            detail
                        ),
                    ));
                }
                let code = reference.code().map(|c| c.as_str().to_string());
                if let Expect::Err(want) = expect
                    && code.as_deref() != Some(want)
                {
                    return Err(Failure::mismatch(
                        format!("frontdoors-model@{cmd}.code"),
                        want,
                        code.unwrap_or_else(|| "ok".into()),
                    ));
                }
                match door {
                    Door::Cli => {
                        let cli = self.run_cli(&cmd, &params, None)?;
                        self.check_cli(&cmd, &cli, code.as_deref(), None)?;
                    }
                    Door::Mcp => {
                        let mcp = self.mcp.call_tool(&cmd, &params)?;
                        self.check_mcp(&cmd, &mcp, code.as_deref(), None)?;
                    }
                    Door::Socket => unreachable!(),
                }
                self.check_state("M-FD-3", &cmd, &params)?;
                Ok(json!({"cmd": cmd, "door": door.name(), "code": code}))
            }
        }
    }

    /// The CLI call must be a success, returning its JSON result: exit 0, or 6 for a check
    /// whose result says ok: false.
    fn expect_success(&self, cmd: &str, cli: &CliCall) -> Result<Value, Failure> {
        let out = cli.out_json().ok_or_else(|| {
            Failure::assert(
                format!("M-FD-2@{cmd}.cli-stdout"),
                format!(
                    "exit {:?} but stdout isn't JSON: {:?}",
                    cli.exit, cli.stdout
                ),
            )
        })?;
        let expected = if out.get("ok") == Some(&Value::Bool(false)) {
            ba_protocol::error::EXIT_CHECK_FAILED
        } else {
            0
        };
        if cli.exit != Some(expected) {
            return Err(Failure::mismatch(
                format!("M-FD-2@{cmd}.cli-exit"),
                Some(expected),
                cli.exit,
            ));
        }
        Ok(out)
    }

    /// M-FD-2 and M-FD-1 for one CLI call against the socket's outcome.
    fn check_cli(
        &self,
        cmd: &str,
        cli: &CliCall,
        socket_code: Option<&str>,
        want: Option<&Value>,
    ) -> Result<(), Failure> {
        match socket_code {
            None => {
                let got = self.expect_success(cmd, cli)?;
                if let Some(want) = want {
                    let want = self.planted(want.clone());
                    compare_values(
                        &format!("M-FD-1@{cmd}.cli"),
                        &want,
                        &normalize(cmd, got),
                        "the CLI result differs from the socket's",
                    )?;
                }
            }
            Some(code) => {
                let err = cli.err_json().ok_or_else(|| {
                    Failure::assert(
                        format!("M-FD-2@{cmd}.cli-stderr"),
                        format!(
                            "exit {:?} with non-JSON stderr: {:?} (stdout {:?})",
                            cli.exit, cli.stderr, cli.stdout
                        ),
                    )
                })?;
                if err.get("ok").and_then(Value::as_bool) != Some(false) {
                    return Err(Failure::assert(
                        format!("M-FD-2@{cmd}.cli-error-shape"),
                        format!("stderr is not an error body: {err}"),
                    ));
                }
                let got = cli.err_code();
                if got.as_deref() != Some(code) {
                    return Err(Failure::mismatch(
                        format!("M-FD-1@{cmd}.cli-error"),
                        code,
                        got.unwrap_or_else(|| "<none>".into()),
                    ));
                }
                let mut expected = serde_json::from_value::<ba_protocol::ErrorCode>(json!(code))
                    .map(ba_protocol::ErrorCode::exit_code)
                    .unwrap_or(ba_protocol::error::EXIT_FAILURE);
                if self.plant.as_deref() == Some("fd-exit") {
                    expected = if expected == 2 { 1 } else { 2 };
                }
                if cli.exit != Some(expected) {
                    return Err(Failure::mismatch(
                        format!("M-FD-2@{cmd}.cli-exit"),
                        expected,
                        cli.exit,
                    ));
                }
                if !cli.stdout.trim().is_empty() {
                    return Err(Failure::assert(
                        format!("M-FD-2@{cmd}.cli-stdout"),
                        format!("a failed call wrote stdout: {:?}", cli.stdout),
                    ));
                }
            }
        }
        Ok(())
    }

    /// M-FD-2 and M-FD-1 for one MCP tools/call against the socket's outcome.
    fn check_mcp(
        &self,
        cmd: &str,
        mcp: &McpCall,
        socket_code: Option<&str>,
        want: Option<&Value>,
    ) -> Result<(), Failure> {
        match socket_code {
            None => {
                if mcp.is_error() != Some(false) {
                    return Err(Failure::assert(
                        format!("M-FD-2@{cmd}.mcp-iserror"),
                        format!("expected isError=false: {}", mcp.describe()),
                    ));
                }
                if let Some(want) = want {
                    let payload = mcp.payload().ok_or_else(|| {
                        Failure::assert(
                            format!("M-FD-2@{cmd}.mcp-content"),
                            format!("no JSON tool payload: {}", mcp.describe()),
                        )
                    })?;
                    let want = self.planted(want.clone());
                    compare_values(
                        &format!("M-FD-1@{cmd}.mcp"),
                        &want,
                        &normalize(cmd, payload),
                        "the MCP result differs from the socket's",
                    )?;
                }
            }
            // A command the registry doesn't know is a tool the registry doesn't know: MCP
            // rejects it at the JSON-RPC layer (INVALID_PARAMS, -32602), it never reaches the
            // daemon. That is the documented mapping, not an isError tool result.
            Some("UNKNOWN_COMMAND") => {
                if mcp.protocol_code() != Some(-32602) {
                    return Err(Failure::mismatch(
                        format!("M-FD-2@{cmd}.mcp-unknown-tool"),
                        -32602,
                        mcp.protocol_code(),
                    ));
                }
            }
            Some(code) => {
                if mcp.is_error() != Some(true) {
                    return Err(Failure::assert(
                        format!("M-FD-2@{cmd}.mcp-iserror"),
                        format!("expected isError=true: {}", mcp.describe()),
                    ));
                }
                let payload = mcp.payload().ok_or_else(|| {
                    Failure::assert(
                        format!("M-FD-2@{cmd}.mcp-content"),
                        format!("no JSON tool payload: {}", mcp.describe()),
                    )
                })?;
                let got = payload
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("code").and_then(Value::as_str));
                if got != Some(code) {
                    return Err(Failure::mismatch(
                        format!("M-FD-1@{cmd}.mcp-error"),
                        code,
                        got.unwrap_or("<none>"),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The M-FD-3 state check: the bpy probe equals the model's view of the scene.
    fn check_state(&mut self, prop: &str, cmd: &str, params: &Value) -> Result<(), Failure> {
        let observed = probe(&mut self.c)?;
        let observed = model::probe_view(&observed);
        let expected = self.scene.view(Source::Probe);
        match model::compare(&expected, &observed) {
            Ok(()) => Ok(()),
            Err(m) => Err(Failure {
                name: Some(format!("{prop}@{cmd}.{}", m.field)),
                message: format!("after {cmd} {params}: {}", m.message()),
                expected: Some(Box::new(m.expected.clone())),
                observed: Some(Box::new(m.observed.clone())),
                pattern: None,
                known_bug: false,
                issue: None,
            }),
        }
    }

    /// The plant: perturb the value the CLI/MCP result is compared against, so M-FD-1 fails.
    fn planted(&self, mut want: Value) -> Value {
        if self.plant.as_deref() == Some("fd-result")
            && let Some(obj) = want.as_object_mut()
        {
            obj.insert("__planted".into(), json!(true));
        }
        want
    }
}

/// Fields a door legitimately reports differently on two calls of the same read-only command:
/// uptime and idle_seconds count wall time and command_count counts the calls themselves; pid is
/// the process (documented in "ba describe session.ping" / "session.info"); a script run's
/// summary.elapsed_ms is its wall time. Everything else must match.
fn normalize(cmd: &str, mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        match cmd {
            "session.ping" => {
                for key in ["uptime_s", "idle_seconds"] {
                    obj.remove(key);
                }
            }
            "session.info" => {
                for key in ["pid", "uptime_s", "command_count", "idle_seconds"] {
                    obj.remove(key);
                }
            }
            "script.run" => {
                if let Some(summary) = obj.get_mut("summary").and_then(Value::as_object_mut) {
                    summary.remove("elapsed_ms");
                }
            }
            _ => {}
        }
    }
    value
}

fn compare_values(
    name: &str,
    expected: &Value,
    observed: &Value,
    why: &str,
) -> Result<(), Failure> {
    if expected == observed {
        Ok(())
    } else {
        Err(Failure {
            name: Some(name.into()),
            message: format!("{why}: {observed} != {expected}"),
            expected: Some(Box::new(expected.clone())),
            observed: Some(Box::new(observed.clone())),
            pattern: None,
            known_bug: false,
            issue: None,
        })
    }
}

/// Renders params as typed flags (--flag value), the CLI form P-CLI-2 compares with --json.
/// The generated read params are flat: strings, integers, booleans and arrays.
fn typed_flags(params: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(obj) = params.as_object() else {
        return out;
    };
    for (key, value) in obj {
        let flag = format!("--{key}");
        match value {
            Value::String(s) => {
                out.push(flag);
                out.push(s.clone());
            }
            Value::Bool(b) => {
                out.push(flag);
                out.push(b.to_string());
            }
            Value::Number(n) => {
                out.push(flag);
                out.push(n.to_string());
            }
            Value::Array(_) | Value::Object(_) => {
                out.push(flag);
                out.push(value.to_string());
            }
            Value::Null => {}
        }
    }
    out
}

pub fn tests() -> Vec<Box<dyn tear_host::ErasedTest>> {
    vec![crate::harness::test(Frontdoors)]
}
