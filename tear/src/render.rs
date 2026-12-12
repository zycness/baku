//! `render` and `render_gpu`: the render commands against cold renders, the scene's own settings,
//! single-frame renders and stock Blender (M-REN-1..5, tear/PROPERTIES.md).
//!
//! Each trial runs a warm daemon A, where a random sequence of scene / material / modifier /
//! light / camera / world / render-settings edits (all through script.run and the bpy binding:
//! `bpy.ops.mesh.primitive_*_add`, `D.objects`, `D.materials` and their node trees,
//! `ob.modifiers`, `C.scene.render` / `C.scene.cycles`, and keyframe edits, the paths the
//! stale-render fix eafe375 covered) is interleaved with renders, and a cold daemon B that only
//! ever opens what A saved.
//!
//! - **M-REN-1** `Cold`: A renders (warm), saves a copy of the .blend, B `session.open`s it and
//!   renders with the identical call; the PNGs must agree within the engine's tolerance.
//! - **M-REN-2** `Override` (render.frame with per-call overrides) and, on the GPU,
//!   `Preview` / `Sheet`: the scene's render settings read through bpy before and after are equal.
//! - **M-REN-3** `Sheet` (GPU): the contact sheet's size is `cols·tw + (cols+1)·gutter` by
//!   `rows·th + (rows+1)·gutter`, gutters and empty cells are the plate colour, and each tile
//!   equals `render.frame` of that frame with the same preset, size and samples
//!   (`label_position: "none"`, so no label covers pixels).
//! - **M-REN-4** every render's `stats` agree with the PNG on disk (recomputed here from the
//!   documented definition: Rec.709 luma of 8-bit sRGB values in 0..1, premultiplied by alpha
//!   (measured over black), `clipped_pct` = share of pixels with luma >= 0.995) and are in range,
//!   and `is_blank` is true on every uniform frame, alpha included (`HideAll` makes those: only
//!   the world shows) and false on every frame with real content (luma std >= 0.01). Frames in between (near-black, a few LSB of variance) aren't judged: the
//!   docs only say "essentially uniform black or no variance".
//! - **M-REN-5** `Stock`: A sets the scene's engine, renders it with the scene's settings and
//!   saves a copy; stock Blender 5.3.0 (`$BA_TEAR_STOCK_BLENDER`, default ~/opt/blender/blender)
//!   renders the same file with `-b --factory-startup --python-expr` (only the output path and an
//!   8-bit PNG are set, plus the Cycles GPU backend the session itself resolved — OptiX on
//!   Linux, Metal on macOS — a preference that isn't in the file). `Feature` builds the
//!   generated material features: inverted-hull outlines (duplicate,
//!   flipped normals, backface culling, black emission), alpha blending (`surface_render_method`
//!   dithered vs blended, alpha < 1), Transparent BSDF / transmission, material displacement,
//!   subsurface scattering, emission and mixed node trees with textures on fixed coordinates.
//!
//! Tolerances come from measuring the same state rendered twice. Renders from one process are
//! compared exactly (`Engine::tolerance`). Across processes (`Engine::cross_process_tolerance`:
//! warm A vs cold B, pool workers, stock Blender) every engine is exact except EEVEE: stock
//! Blender 5.3 EEVEE orders shadow tile-maps by object address, so fresh stock renders of one
//! file differ by a few /255, and EEVEE gets `PixelTolerance::CROSS_PROCESS` (ba-imaging).
//! Cycles CPU with a fixed seed and denoising off is bit-exact across warm/cold daemons and
//! against stock Blender (measured: 0 difference). The
//! scene's `dither_intensity` is 0 from open on, and `Dither` compares one render at 1.0 (Blender's
//! default; stock dithers deterministically, so stock-vs-stock is exact there too).
//!
//! No known bugs are masked: every comparison is exact except EEVEE across processes (all four
//! channels with a transparent film).
//!
//! - **M-REN-1@keys** `Key` animates an object's location through the bpy binding's bulk path
//!   (`ba guide`'s recipe) and checks the scene evaluates to the keyed values, so the renders
//!   above are of animated scenes rather than static ones.
//! - **M-REN-1** `Sequence` too: A sets the scene's engine and renders a short range with
//!   `render.sequence` (random start, length, step and chunk size); B opens a saved copy and
//!   renders each frame alone with `render.frame`. Every frame file must equal its cold single
//!   render, and the full report's `frames` (paths and stats) and `frames_rendered` must list
//!   exactly the requested frames.
//!
//! - **M-REN-6** (`render` only) `GpuFree`: a GPU-only request (Workbench/EEVEE preview, frame or
//!   contact sheet, `session.ping init_gpu`, render.frame's `device: "GPU"`) fails with INVALID_STATE
//!   and the opt-in hint naming BAKU_GPU=1, the scene (bpy probe) and render settings are
//!   unchanged, and neither daemon has a GPU device open (Linux: a /dev/nvidia* or /dev/dri/*
//!   node; macOS: an IOGPUDeviceUserClient for its pid). A daemon whose GPU use can't be
//!   observed fails the property rather than passing it.
//!
//! GPU-free (`render`): Cycles CPU only; everything else is M-REN-6. A render that runs out of GPU
//! memory answers BLENDER_ERROR with `details.gpu_out_of_memory` (the shared card): that step
//! gets no verdict.

use crate::harness::daemon::gpu_allowed;
use crate::harness::{AppTest, Choice, Client, Ctx, Daemon, DaemonOpts};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tear_host::{ErasedTest, Failure, GenDesc, TestInfo, g};

pub fn tests() -> Vec<Box<dyn ErasedTest>> {
    let mut out = vec![crate::harness::test(Render { gpu: false })];
    if gpu_allowed() {
        out.push(crate::harness::test(Render { gpu: true }));
    }
    out
}

// Planted bugs (`--plant-bug` picks the TestInfo one; `--bug-name` the others).
/// M-REN-1: the cold render is compared with the warm render before the latest edits.
const BUG_STALE: &str = "stale-cold";
/// M-REN-2: a render setting changes behind the render.
const BUG_LEAK: &str = "settings-leak";
/// M-REN-3: tiles are cropped one pixel off.
const BUG_TILE: &str = "tile-offset";
/// M-REN-4: the oracle calls uniform frames non-blank.
const BUG_BLANK: &str = "blank-flip";
/// M-REN-5: stock Blender renders one more sample.
const BUG_STOCK: &str = "stock-samples";
/// M-REN-1 (sequence): the cold single renders use one more sample.
const BUG_SEQ: &str = "seq-samples";
/// Planted: the second key lands a frame late, so the scene does not evaluate to what was asked
/// for (M-REN-1@keys).
const BUG_KEY: &str = "key-frames";

const PRIMS: [&str; 8] = [
    "cube",
    "ico_sphere",
    "uv_sphere",
    "cylinder",
    "cone",
    "torus",
    "plane",
    "monkey",
];
const MODS: [&str; 5] = ["SUBSURF", "BEVEL", "ARRAY", "SOLIDIFY", "SIMPLE_DEFORM"];
const LIGHTS: [&str; 4] = ["POINT", "SUN", "SPOT", "AREA"];
const VIEWS: [&str; 3] = ["Standard", "AgX", "Filmic"];
const MODES: [&str; 3] = ["workbench", "eevee_fast", "eevee_full"];
/// Render sizes: tiny, wide and square so tile maths and percentages get exercised.
const SIZES: [(i64, i64); 4] = [(32, 18), (48, 27), (40, 40), (64, 36)];
const FEATURES: [&str; 8] = [
    "hull",
    "alpha_blended",
    "alpha_dithered",
    "transparent",
    "transmission",
    "displacement",
    "sss_emission",
    "node_mix",
];
/// Requests a GPU-free daemon must refuse (M-REN-6): command and params.
const GPU_ONLY: [(&str, &str); 8] = [
    (
        "render.frame",
        r#"{"preset": "workbench", "width": 32, "height": 18}"#,
    ),
    (
        "render.frame",
        r#"{"preset": "eevee_fast", "width": 32, "height": 18}"#,
    ),
    (
        "render.frame",
        r#"{"preset": "eevee_full", "width": 32, "height": 18}"#,
    ),
    ("render.frame", r#"{"engine": "BLENDER_EEVEE"}"#),
    ("render.frame", r#"{"engine": "BLENDER_WORKBENCH"}"#),
    (
        "render.contact_sheet",
        r#"{"frames": [1, 2], "tile_width": 32, "tile_height": 18, "label_position": "none", "preset": "eevee_fast"}"#,
    ),
    ("session.ping", r#"{"init_gpu": true}"#),
    (
        "render.frame",
        r#"{"engine": "CYCLES", "device": "GPU", "width": 32, "height": 18}"#,
    ),
];

/// The first GPU device `pid` has open, if any (`ba_test_support::gpu_devices_open`: Linux
/// device nodes, macOS GPU user clients). A process whose GPU use cannot be observed is a
/// failure, not "no device": M-REN-6 never passes vacuously.
fn gpu_device_open(pid: u32) -> Result<Option<String>, Failure> {
    let open = ba_test_support::gpu_devices_open(pid).map_err(|e| {
        Failure::assert(
            "M-REN-6@vram",
            format!("cannot observe pid {pid}'s GPU devices: {e}"),
        )
    })?;
    Ok(open.into_iter().next())
}

/// The contact sheet's plate colour (ba-imaging DEFAULT_BACKGROUND: the documented "dark
/// borders").
const PLATE: [u8; 3] = [12, 12, 14];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    CyclesCpu,
    CyclesGpu,
    Eevee,
    Workbench,
}

impl Engine {
    fn id(self) -> &'static str {
        match self {
            Engine::CyclesCpu | Engine::CyclesGpu => "CYCLES",
            Engine::Eevee => "BLENDER_EEVEE",
            Engine::Workbench => "BLENDER_WORKBENCH",
        }
    }

    /// scene.cycles.device for this engine: the Cycles engines pick the processor, the GPU
    /// engines have no such choice. Which compute device GPU means is the session's, resolved
    /// at start from config.cycles_device.
    fn device(self) -> Option<&'static str> {
        match self {
            Engine::CyclesCpu => Some("CPU"),
            Engine::CyclesGpu => Some("GPU"),
            _ => None,
        }
    }

    /// Two renders of the same state in one process: exact for every engine.
    fn tolerance(self) -> Tol {
        Tol::EXACT
    }

    /// Two renders of the same state in different processes (warm A vs cold B, pool workers,
    /// stock Blender): exact, except EEVEE (stock Blender 5.3 isn't reproducible across
    /// processes, see `Tol::CROSS_PROCESS`).
    fn cross_process_tolerance(self) -> Tol {
        match self {
            Engine::Eevee => Tol::CROSS_PROCESS,
            Engine::CyclesCpu | Engine::CyclesGpu | Engine::Workbench => Tol::EXACT,
        }
    }
}

/// How far two renders of the same state may differ (defined once, in ba-imaging).
type Tol = ba_imaging::PixelTolerance;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Op {
    Create {
        kind: usize,
        loc: [i64; 3],
        scale: i64,
        smooth: bool,
    },
    Move {
        obj: usize,
        loc: [i64; 3],
        rot: [i64; 3],
    },
    Hide {
        obj: usize,
        hide: bool,
    },
    HideAll {
        hide: bool,
    },
    Delete {
        obj: usize,
    },
    Material {
        mat: usize,
        color: [i64; 3],
        rough: i64,
        metal: i64,
        emit: i64,
        alpha: i64,
    },
    Assign {
        obj: usize,
        mat: usize,
    },
    Feature {
        obj: usize,
        feature: usize,
        a: i64,
        b: i64,
    },
    ModAdd {
        obj: usize,
        kind: usize,
        v: i64,
    },
    ModSet {
        obj: usize,
        m: usize,
        v: i64,
        show: bool,
    },
    ModRemove {
        obj: usize,
        m: usize,
    },
    Light {
        idx: usize,
        kind: usize,
        energy: i64,
        color: [i64; 3],
        loc: [i64; 3],
    },
    Camera {
        loc: [i64; 3],
        lens: i64,
        ortho: bool,
    },
    World {
        color: [i64; 3],
        strength: i64,
    },
    Configure {
        samples: Option<i64>,
        exposure: Option<i64>,
        view: Option<usize>,
        transparent: Option<bool>,
        size: Option<usize>,
    },
    RnaEdit {
        obj: usize,
        what: usize,
        v: i64,
    },
    NodePatch {
        mat: usize,
        color: [i64; 3],
    },
    /// Two keys on location[index], at `frame` and `frame + 2`: renders of animated scenes.
    Key {
        obj: usize,
        index: usize,
        frame: i64,
        v1: i64,
        v2: i64,
    },
    Render {
        engine: usize,
        frame: i64,
    },
    Cold {
        engine: usize,
        frame: i64,
    },
    Override {
        engine: usize,
        samples: i64,
        size: usize,
        percentage: i64,
        transparent: bool,
    },
    Stock {
        engine: usize,
    },
    Dither {
        engine: usize,
    },
    GpuFree {
        req: usize,
    },
    Sequence {
        engine: usize,
        start: i64,
        len: i64,
        step: i64,
        chunk: i64,
    },
    Preview {
        mode: usize,
        size: usize,
        samples: i64,
        frame: i64,
    },
    Sheet {
        mode: usize,
        frames: Vec<i64>,
        size: usize,
        gutter: i64,
        cols: Option<i64>,
        samples: i64,
    },
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Obj {
    name: String,
    /// "TYPE:name" per modifier.
    mods: Vec<String>,
    /// The location index an F-curve animates (`Key`; a copy shares its source's action).
    keyed: Option<usize>,
}

/// What the test tracks of the scene: names only. The pixel oracle is the cold daemon or stock
/// Blender, not a model.
#[derive(Clone, Debug, Default, Serialize)]
pub struct M {
    objects: Vec<Obj>,
    materials: Vec<String>,
    lights: Vec<String>,
    /// Cycles device last set on A (a preference, so B gets it too after opening).
    device: Option<String>,
    next: usize,
    renders: usize,
    colds: usize,
    stocks: usize,
    /// A's last warm render (for the stale-cold plant).
    last_warm: Option<PathBuf>,
}

pub struct App {
    a: Daemon,
    ca: Client,
    b: Daemon,
    cb: Client,
}

struct Render {
    gpu: bool,
}

fn f(v: i64, div: f64) -> f64 {
    v as f64 / div
}

fn v3(v: [i64; 3], div: f64) -> Value {
    json!([f(v[0], div), f(v[1], div), f(v[2], div)])
}

fn pick<T>(v: &[T], i: usize) -> Option<&T> {
    if v.is_empty() {
        None
    } else {
        Some(&v[i % v.len()])
    }
}

/// [`Failure::mismatch`] for JSON values that may hold Blender's -0.0, which tear refuses in a
/// frame (see harness::apptest::no_negative_zero).
fn mismatch(name: impl Into<String>, mut expected: Value, mut observed: Value) -> Failure {
    crate::harness::apptest::no_negative_zero(&mut expected);
    crate::harness::apptest::no_negative_zero(&mut observed);
    Failure::mismatch(name, expected, observed)
}

/// An 8-bit RGBA image read back from a PNG.
pub struct Img {
    w: u32,
    h: u32,
    px: Vec<u8>,
}

impl Img {
    fn read(path: &Path) -> Result<Img, Failure> {
        let img = image::open(path)
            .map_err(|e| Failure::assert("png", format!("{}: {e}", path.display())))?
            .to_rgba8();
        let (w, h) = img.dimensions();
        Ok(Img {
            w,
            h,
            px: img.into_raw(),
        })
    }

    fn at(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.w + x) * 4) as usize;
        [self.px[i], self.px[i + 1], self.px[i + 2], self.px[i + 3]]
    }

    fn crop(&self, x0: u32, y0: u32, w: u32, h: u32) -> Img {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                px.extend_from_slice(&self.at(x, y));
            }
        }
        Img { w, h, px }
    }

    fn opaque(&self) -> bool {
        self.px.chunks(4).all(|p| p[3] == 255)
    }
}

/// `name` fails unless `observed` equals `expected` within `tol` (sizes exactly).
fn same(name: &str, expected: &Img, observed: &Img, tol: Tol, what: Value) -> Result<(), Failure> {
    if (expected.w, expected.h) != (observed.w, observed.h) {
        return Err(mismatch(
            format!("{name}@size"),
            json!([expected.w, expected.h]),
            json!([observed.w, observed.h]),
        ));
    }
    let alpha = !expected.opaque() || !observed.opaque();
    let d = ba_imaging::diff_rgba8(&expected.px, &observed.px, expected.w, alpha);
    if !tol.allows(&d) {
        return Err(Failure::assert(
            format!("{name}@pixels"),
            format!(
                "images differ beyond {tol:?}: {} ({what})",
                serde_json::to_string(&d).unwrap_or_default()
            ),
        ));
    }
    Ok(())
}

/// The documented stats, recomputed from the image on disk.
#[derive(Debug, Serialize)]
struct Stats {
    mean: f64,
    min: f64,
    max: f64,
    std: f64,
    clipped_pct: f64,
}

fn stats_of(img: &Img) -> Stats {
    let n = (img.w * img.h) as f64;
    let (mut sum, mut sq, mut mn, mut mx, mut clipped) = (0.0, 0.0, 1.0f64, 0.0f64, 0usize);
    for p in img.px.chunks(4) {
        // Measured over black: the luma is premultiplied by alpha (opaque images: alpha 1).
        let l = (0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64) / 255.0
            * (p[3] as f64 / 255.0);
        sum += l;
        sq += l * l;
        mn = mn.min(l);
        mx = mx.max(l);
        if l >= 0.995 {
            clipped += 1;
        }
    }
    let mean = sum / n;
    Stats {
        mean,
        min: mn,
        max: mx,
        std: (sq / n - mean * mean).max(0.0).sqrt(),
        clipped_pct: clipped as f64 * 100.0 / n,
    }
}

/// Every pixel the same, alpha included (a silhouette on transparent film is content).
fn uniform(img: &Img) -> bool {
    img.px.chunks(4).all(|p| p == &img.px[..4])
}

/// M-REN-4 on one render reply and its PNG.
fn check_stats(reply: &Value, img: &Img, plant: bool) -> Result<(), Failure> {
    let s = &reply["stats"];
    let mut v = Vec::new();
    for k in [
        "mean_luma",
        "min_luma",
        "max_luma",
        "std_luma",
        "clipped_pct",
    ] {
        match s.get(k).and_then(Value::as_f64) {
            Some(x) if x.is_finite() => v.push(x),
            _ => return Err(Failure::assert("M-REN-4@shape", format!("stats.{k}: {s}"))),
        }
    }
    let (mean, min, max, std, clipped) = (v[0], v[1], v[2], v[3], v[4]);
    let w = s.get("width").and_then(Value::as_u64);
    let h = s.get("height").and_then(Value::as_u64);
    if w != Some(img.w as u64) || h != Some(img.h as u64) {
        return Err(mismatch(
            "M-REN-4@size",
            json!([img.w, img.h]),
            json!([w, h]),
        ));
    }
    if !(0.0 <= min && min <= mean && mean <= max && max <= 1.0)
        || !(0.0..=0.5).contains(&std)
        || !(0.0..=100.0).contains(&clipped)
    {
        return Err(Failure::assert("M-REN-4@range", format!("stats {s}")));
    }
    // The wire rounds to 4 decimals (clipped_pct to 2) and carries f32.
    let ours = stats_of(img);
    let near = |a: f64, b: f64, eps: f64| (a - b).abs() <= eps;
    if !near(mean, ours.mean, 1e-4)
        || !near(min, ours.min, 1e-4)
        || !near(max, ours.max, 1e-4)
        || !near(std, ours.std, 1e-4)
        || !near(clipped, ours.clipped_pct, 1e-2)
    {
        return Err(mismatch(
            "M-REN-4@values",
            serde_json::to_value(&ours).unwrap_or_default(),
            s.clone(),
        ));
    }
    let blank = s.get("is_blank").and_then(Value::as_bool);
    let uni = uniform(img);
    let expect = if uni {
        Some(!plant)
    } else if ours.std >= 0.01 {
        Some(false)
    } else {
        None
    };
    if let Some(e) = expect
        && blank != Some(e)
    {
        return Err(mismatch(
            "M-REN-4@is_blank",
            json!({"is_blank": e, "uniform": uni, "std": ours.std}),
            s.clone(),
        ));
    }
    Ok(())
}

const SETTINGS: &str = r#"
const s = C.scene, r = s.render, im = r.image_settings, v = s.view_settings;
return {engine: r.engine, res: [r.resolution_x, r.resolution_y, r.resolution_percentage],
  eevee_samples: s.eevee.taa_render_samples, cycles_samples: s.cycles.samples,
  use_simplify: r.use_simplify, simplify_subdivision: r.simplify_subdivision,
  simplify_subdivision_render: r.simplify_subdivision_render,
  film_transparent: r.film_transparent, format: [im.file_format, im.color_mode, im.color_depth],
  use_file_extension: r.use_file_extension, filepath: r.filepath, frame_current: s.frame_current,
  view: [v.view_transform, v.look, v.exposure, v.gamma], cycles_device: s.cycles.device,
  denoise: s.cycles.use_denoising, dither: r.dither_intensity,
  camera: s.camera ? s.camera.name : null};
"#;

/// Runs a program through script.run and returns its result.
fn js(c: &mut Client, code: &str) -> Result<Value, Failure> {
    js_with(c, code, json!({}))
}

/// Runs a program with `params` (the program's global) through script.run and returns its result.
fn js_with(c: &mut Client, code: &str, params: Value) -> Result<Value, Failure> {
    let r = c
        .call(
            "script.run",
            json!({ "code": code, "params": params, "timeout_ms": 120_000 }),
        )?
        .ok()?;
    crate::harness::script_value(&r)
}

/// Writes one property through the binding: `target` is its JS path (`C.scene.cycles.device`).
fn set(c: &mut Client, target: &str, value: Value) -> Result<Value, Failure> {
    js(c, &format!("{target} = {value};"))
}

/// Adds `params.primitive` (a bpy.ops.mesh.primitive_<name>_add) at `params.location`, names the
/// new object, sets its object scale and optionally shades it smooth.
const CREATE_JS: &str = r#"
const {primitive, name, location, scale, smooth} = params;
bpy.ops.mesh['primitive_' + primitive + '_add']({location});
const ob = C.active_object;
ob.name = name;
ob.scale = scale;
if (smooth) ob.data.shade_smooth();
return ob.name;
"#;

/// Creates or updates the camera "Cam" aimed at `params.look_at` (-Z towards it, Y up) and
/// makes it the scene camera.
const CAMERA_JS: &str = r#"
const {location, look_at, lens, ortho} = params;
let ob = D.objects.get('Cam');
if (!ob) {
  ob = D.objects.new('Cam', D.cameras.new('Cam'));
  C.scene.collection.objects.link(ob);
}
ob.location = location;
ob.rotation_euler = Vector(look_at).sub(ob.location).to_track_quat('-Z', 'Y').to_euler();
if (lens !== undefined) ob.data.lens = lens;
if (ortho !== undefined) {
  ob.data.type = ortho ? 'ORTHO' : 'PERSP';
  ob.data.ortho_scale = 8;
}
C.scene.camera = ob;
return ob.name;
"#;

/// Creates or updates light `params.name` (type, energy, colour, location, aimed at look_at).
const LIGHT_JS: &str = r#"
const {name, type, energy, color, location, look_at} = params;
let ob = D.objects.get(name);
if (!ob) {
  ob = D.objects.new(name, D.lights.new(name, type));
  C.scene.collection.objects.link(ob);
}
ob.data.type = type;
ob.data.energy = energy;
if (color) ob.data.color = color;
ob.location = location;
if (look_at) ob.rotation_euler = Vector(look_at).sub(ob.location).to_track_quat('-Z', 'Y').to_euler();
return ob.name;
"#;

/// Sets the scene world's colour and its Background node (creating the world when missing).
const WORLD_JS: &str = r#"
const {color, strength} = params;
let w = C.scene.world;
if (!w) {
  w = D.worlds.new('World');
  C.scene.world = w;
}
w.color = color;
const bg = w.node_tree.nodes.get('Background');
bg.inputs.get('Color').default_value = [...color, 1];
if (strength !== undefined) bg.inputs.get('Strength').default_value = strength;
return w.name;
"#;

/// Gets or creates material `params.name` and sets inputs of its Principled BSDF by socket name.
const MATERIAL_JS: &str = r#"
const m = D.materials.get(params.name) || D.materials.new(params.name);
const p = m.node_tree.nodes.get('Principled BSDF');
for (const [k, v] of Object.entries(params.inputs)) p.inputs.get(k).default_value = v;
return m.name;
"#;

/// Puts material `params.material` in the first material slot of `params.object`.
const ASSIGN_JS: &str = r#"
const me = D.objects.get(params.object).data;
const mat = D.materials.get(params.material);
if (me.materials.length) me.materials[0] = mat;
else me.materials.append(mat);
return me.materials.length;
"#;

/// Edits material `params.mat`'s node tree: with `replace` the tree is cleared and the nodes
/// are created (`type`, `name`), otherwise the named nodes are looked up; then their inputs are
/// set by socket name and the links made. A link end is "Node.socket": a socket name, or an index
/// where a node repeats a name (the Mix Shader's two "Shader" inputs are 1 and 2).
const GRAPH_JS: &str = r#"
const nt = D.materials.get(params.mat).node_tree;
if (params.replace) nt.nodes.clear();
for (const n of params.nodes) {
  let node = nt.nodes.get(n.name);
  if (params.replace) {
    node = nt.nodes.new(n.type);
    node.name = n.name;
  }
  for (const [k, v] of Object.entries(n.inputs || {})) node.inputs.get(k).default_value = v;
}
const socket = (list, s) => (/^[0-9]+$/.test(s) ? list[Number(s)] : list.get(s));
for (const l of params.links) {
  const [fn, fs] = l.from.split('.');
  const [tn, ts] = l.to.split('.');
  nt.links.new(socket(nt.nodes.get(fn).outputs, fs), socket(nt.nodes.get(tn).inputs, ts));
}
return nt.nodes.length;
"#;

fn material(c: &mut Client, name: &str, inputs: Value) -> Result<(), Failure> {
    js_with(c, MATERIAL_JS, json!({ "name": name, "inputs": inputs }))?;
    Ok(())
}

fn assign(c: &mut Client, obj: &str, mat: &str) -> Result<(), Failure> {
    js_with(c, ASSIGN_JS, json!({ "object": obj, "material": mat }))?;
    Ok(())
}

fn rgba(c: [f64; 3]) -> Value {
    json!([c[0], c[1], c[2], 1.0])
}

fn settings(c: &mut Client) -> Result<Value, Failure> {
    js(c, SETTINGS)
}

/// Two keys on `name`'s `location[index]`, written the bulk way `ba guide` shows: one action per
/// call, `keyframe_points.add`, a single `foreach_set('co')` and one `update()`. A fresh action
/// each time keeps the channel at exactly these two keys.
fn key_location(
    c: &mut Client,
    name: &str,
    index: usize,
    keys: [(i64, f64); 2],
) -> Result<Value, Failure> {
    let [(f1, v1), (f2, v2)] = keys;
    let code = format!(
        "const ob = D.objects.get('{name}')\n\
         ob.animation_data_create()\n\
         ob.animation_data.action = D.actions.new('{name}Anim')\n\
         const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'location', {{index: {index}}})\n\
         fc.keyframe_points.add(2)\n\
         fc.keyframe_points.foreach_set('co', new Float32Array([{f1}, {v1}, {f2}, {v2}]))\n\
         fc.update()"
    );
    c.call("script.run", json!({ "code": code }))?.ok()
}

/// The stock script: only the output (path, 8-bit PNG in the scene's colour mode) and, for GPU
/// Cycles, the compute device type this session itself renders with (a preference, not stored
/// in the file: OPTIX on Linux, METAL on macOS, read from `session.ping`'s
/// `gpu.cycles_device` rather than named here) are set. The second argument adds samples (the
/// stock-samples plant).
const STOCK: &str = r#"
import bpy, sys
a = sys.argv[sys.argv.index('--') + 1:]
s = bpy.context.scene; r = s.render; im = r.image_settings
r.filepath = a[0]
r.use_file_extension = False
im.file_format = 'PNG'
im.color_depth = '8'
if a[1] != '0':
    s.cycles.samples += int(a[1]); s.eevee.taa_render_samples += int(a[1])
if r.engine == 'CYCLES' and s.cycles.device == 'GPU' and a[2] != '':
    p = bpy.context.preferences.addons['cycles'].preferences
    p.compute_device_type = a[2]
    p.get_devices()
    for d in p.devices:
        d.use = d.type == a[2]
bpy.ops.render.render(write_still=True)
"#;

fn stock_bin() -> PathBuf {
    std::env::var_os("BA_TEAR_STOCK_BLENDER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            ba_protocol::platform::home_dir()
                .unwrap_or_default()
                .join("opt")
                .join("blender")
                .join(format!("blender{}", std::env::consts::EXE_SUFFIX))
        })
}

/// Ok(false) when stock Blender ran out of GPU memory (the card is shared): no verdict.
/// `device` is the session's Cycles compute device type (`gpu.cycles_device`), empty when it
/// has none. With `gpu`, stock Blender takes a slot of the run's own GPU slots through ba's
/// queue, like the trials' daemons' renders, and holds it while it runs: it never renders beside
/// them, and the run as a whole holds one of the machine's slots (`ba-tear --hold-gpu-slot`).
fn stock_render(
    blend: &Path,
    out: &Path,
    extra_samples: i64,
    device: &str,
    gpu: bool,
) -> Result<bool, Failure> {
    let started = std::time::Instant::now();
    let slot = if gpu {
        let request = ba_supervisor::gpu_slot::SlotRequest {
            holder: Some("tear-stock-blender".into()),
            ..ba_supervisor::gpu_slot::SlotRequest::new(
                crate::harness::daemon::RUN_GPU_SLOTS,
                0,
                crate::harness::daemon::run_gpu_slot_prefix()?,
            )
        };
        let admission = ba_supervisor::gpu_slot::acquire(
            &request,
            &mut ba_supervisor::gpu_slot::system_free_mib,
            || false,
            |_| {},
        )
        .map_err(|e| Failure::assert("stock", format!("GPU slot for stock Blender: {e}")))?;
        Some(admission)
    } else {
        None
    };
    let waited = started.elapsed();
    // Stock Blender keeps its own caches, as a user's does. Pointed at the daemons' shared cache
    // it would trim NVIDIA's part of it to the driver's default size (1 GiB), which is less than
    // the daemons' bound. On macOS the first stock render compiles Cycles' Metal kernels once into
    // its own cache (145 s for one tiny frame on an M4).
    let o = std::process::Command::new(stock_bin())
        .arg("-b")
        .arg("--factory-startup")
        .arg(blend)
        .arg("--python-expr")
        .arg(STOCK)
        .arg("--")
        .arg(out)
        .arg(extra_samples.to_string())
        .arg(device)
        .output()
        .map_err(|e| Failure::assert("stock", format!("{}: {e}", stock_bin().display())))?;
    drop(slot);
    eprintln!(
        "ba-tear: render: stock Blender rendered {} in {:.1} s after {:.1} s waiting for a GPU slot",
        blend.display(),
        (started.elapsed() - waited).as_secs_f64(),
        waited.as_secs_f64()
    );
    if !o.status.success() || !out.exists() {
        let text =
            String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
        let start = text
            .char_indices()
            .map(|(i, _)| i)
            .find(|&i| i + 1500 >= text.len())
            .unwrap_or(0);
        let low = text.to_lowercase();
        if low.contains("out of memory") || low.contains("out of gpu memory") {
            eprintln!(
                "ba-tear: render: stock Blender ran out of GPU memory, no verdict for {}",
                blend.display()
            );
            return Ok(false);
        }
        return Err(Failure::assert(
            "stock",
            format!("stock Blender failed ({}): {}", o.status, &text[start..]),
        ));
    }
    Ok(true)
}

fn nodes(c: &mut Client, mat: &str, nodes: Value, links: Value) -> Result<(), Failure> {
    js_with(
        c,
        GRAPH_JS,
        json!({ "mat": mat, "replace": true, "nodes": nodes, "links": links }),
    )?;
    Ok(())
}

fn nodes_patch(c: &mut Client, mat: &str, nodes: Value) -> Result<(), Failure> {
    js_with(
        c,
        GRAPH_JS,
        json!({ "mat": mat, "replace": false, "nodes": nodes, "links": [] }),
    )?;
    Ok(())
}

/// Builds one material feature on `obj` (see the module docs).
fn feature(
    c: &mut Client,
    m: &mut M,
    obj: &str,
    feature: usize,
    a: i64,
    b: i64,
) -> Result<(), Failure> {
    m.next += 1;
    let mat = format!("F{}", m.next);
    let fa = a.rem_euclid(10) as f64 / 10.0;
    let fb = b.rem_euclid(10) as f64 / 10.0;
    let kind = FEATURES[feature % FEATURES.len()];
    match kind {
        "hull" => {
            // Inverted hull: a scaled-up copy with its own flipped mesh, backface culling and
            // black emission, so only its back faces show, as an outline around the object.
            let hull = format!("{obj}_hull{}", m.next);
            let s = 1.03 + fa * 0.1;
            js(
                c,
                &format!(
                    "const src = D.objects.get({obj:?});\nconst o = src.copy();\no.name = {hull:?};\nC.scene.collection.objects.link(o);\no.scale = src.scale.toArray().map((v) => v * {s});\no.data = o.data.copy();\no.data.flip_normals();\no.data.update();\nreturn o.name;"
                ),
            )?;
            material(
                c,
                &mat,
                json!({ "Base Color": rgba([0.0, 0.0, 0.0]), "Emission Color": rgba([0.0, 0.0, 0.0]),
                        "Emission Strength": 1.0, "Roughness": 1.0 }),
            )?;
            set(
                c,
                &format!("D.materials.get({mat:?}).use_backface_culling"),
                json!(true),
            )?;
            assign(c, &hull, &mat)?;
            m.objects.push(Obj {
                name: hull,
                mods: Vec::new(),
                keyed: m
                    .objects
                    .iter()
                    .find(|o| o.name == obj)
                    .and_then(|o| o.keyed),
            });
            m.materials.push(mat);
            return Ok(());
        }
        "alpha_blended" | "alpha_dithered" => {
            material(
                c,
                &mat,
                json!({ "Base Color": rgba([fa, 0.4, 1.0 - fa]), "Alpha": 0.2 + fb * 0.6 }),
            )?;
            set(
                c,
                &format!("D.materials.get({mat:?}).surface_render_method"),
                json!(if kind == "alpha_blended" {
                    "BLENDED"
                } else {
                    "DITHERED"
                }),
            )?;
            set(
                c,
                &format!("D.materials.get({mat:?}).use_backface_culling"),
                json!(b % 2 == 0),
            )?;
        }
        "transparent" => {
            material(c, &mat, json!({}))?;
            nodes(
                c,
                &mat,
                json!([
                    {"name": "T", "type": "ShaderNodeBsdfTransparent", "inputs": {"Color": [1.0, fa, fb, 1.0]}},
                    {"name": "D", "type": "ShaderNodeBsdfDiffuse", "inputs": {"Color": [0.8, 0.8, 0.2, 1.0]}},
                    {"name": "Mix", "type": "ShaderNodeMixShader", "inputs": {"Fac": 0.3 + fb * 0.5}},
                    {"name": "Out", "type": "ShaderNodeOutputMaterial"}
                ]),
                json!([
                    {"from": "D.BSDF", "to": "Mix.1"},
                    {"from": "T.BSDF", "to": "Mix.2"},
                    {"from": "Mix.Shader", "to": "Out.Surface"}
                ]),
            )?;
        }
        "transmission" => {
            material(c, &mat, json!({ "Roughness": fa * 0.5, "IOR": 1.1 + fb }))?;
            nodes_patch(
                c,
                &mat,
                json!([{"name": "Principled BSDF", "inputs": {"Transmission Weight": 1.0}}]),
            )?;
        }
        "displacement" => {
            material(c, &mat, json!({ "Base Color": rgba([0.6, 0.5, 0.3]) }))?;
            nodes(
                c,
                &mat,
                json!([
                    {"name": "TC", "type": "ShaderNodeTexCoord"},
                    {"name": "Tex", "type": "ShaderNodeTexChecker", "inputs": {"Scale": 2.0 + a.rem_euclid(6) as f64}},
                    {"name": "Disp", "type": "ShaderNodeDisplacement", "inputs": {"Scale": 0.05 + fb * 0.2, "Midlevel": 0.5}},
                    {"name": "P", "type": "ShaderNodeBsdfPrincipled", "inputs": {"Base Color": [0.6, 0.5, 0.3, 1.0]}},
                    {"name": "Out", "type": "ShaderNodeOutputMaterial"}
                ]),
                json!([
                    {"from": "TC.Generated", "to": "Tex.Vector"},
                    {"from": "Tex.Fac", "to": "Disp.Height"},
                    {"from": "Disp.Displacement", "to": "Out.Displacement"},
                    {"from": "P.BSDF", "to": "Out.Surface"}
                ]),
            )?;
            set(
                c,
                &format!("D.materials.get({mat:?}).displacement_method"),
                json!(if b % 2 == 0 { "BOTH" } else { "BUMP" }),
            )?;
        }
        "sss_emission" => {
            material(
                c,
                &mat,
                json!({ "Base Color": rgba([0.9, 0.6, 0.5]), "Subsurface Weight": 0.2 + fa * 0.8,
                        "Subsurface Scale": 0.05 + fb * 0.3, "Emission Color": rgba([fb, 0.2, fa]),
                        "Emission Strength": b.rem_euclid(4) as f64 }),
            )?;
        }
        _ => {
            material(c, &mat, json!({}))?;
            nodes(
                c,
                &mat,
                json!([
                    {"name": "TC", "type": "ShaderNodeTexCoord"},
                    {"name": "Noise", "type": "ShaderNodeTexNoise", "inputs": {"Scale": 1.0 + a.rem_euclid(8) as f64, "Detail": 2.0}},
                    {"name": "Wave", "type": "ShaderNodeTexWave", "inputs": {"Scale": 1.0 + b.rem_euclid(5) as f64}},
                    {"name": "E", "type": "ShaderNodeEmission", "inputs": {"Strength": 1.0 + fa * 3.0}},
                    {"name": "G", "type": "ShaderNodeBsdfDiffuse"},
                    {"name": "Mix", "type": "ShaderNodeMixShader"},
                    {"name": "Out", "type": "ShaderNodeOutputMaterial"}
                ]),
                json!([
                    {"from": "TC.Object", "to": "Noise.Vector"},
                    {"from": "TC.Generated", "to": "Wave.Vector"},
                    {"from": "Noise.Color", "to": "E.Color"},
                    {"from": "Wave.Color", "to": "G.Color"},
                    {"from": "Noise.Fac", "to": "Mix.Fac"},
                    {"from": "G.BSDF", "to": "Mix.1"},
                    {"from": "E.Emission", "to": "Mix.2"},
                    {"from": "Mix.Shader", "to": "Out.Surface"}
                ]),
            )?;
        }
    }
    assign(c, obj, &mat)?;
    m.materials.push(mat);
    Ok(())
}

/// The modifier's settings as binding writes on `m`.
fn mod_props(ty: &str, v: i64) -> String {
    let props = match ty {
        "SUBSURF" => json!({ "levels": v.clamp(0, 2), "render_levels": v.clamp(0, 2) }),
        "BEVEL" => json!({ "width": 0.02 + v as f64 * 0.03, "segments": 1 + v.clamp(0, 3) }),
        "ARRAY" => json!({ "count": 1 + v.clamp(0, 3) }),
        "SOLIDIFY" => json!({ "thickness": 0.05 + v as f64 * 0.05 }),
        _ => json!({ "deform_method": "TWIST", "angle": 0.3 * v as f64 }),
    };
    props
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("m.{k} = {v};\n"))
        .collect()
}

/// A script write of `name`'s location: it lands as in bpy, and when an F-curve animates
/// location[keyed] the result's warnings name exactly that channel (`ba guide`: an unkeyed write
/// to an animated property holds until the next frame change).
fn animated_write(
    r: crate::harness::Reply,
    name: &str,
    keyed: Option<usize>,
) -> Result<(), Failure> {
    let result = r.ok()?;
    let prefix = format!("Object '{name}' location");
    let got: Vec<&str> = result["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|w| w.starts_with(&prefix))
        .collect();
    let want: Vec<String> = keyed
        .map(|k| format!("{prefix}[{k}] "))
        .into_iter()
        .collect();
    if got.len() != want.len()
        || !got
            .iter()
            .zip(&want)
            .all(|(g, w)| g.starts_with(w.as_str()))
    {
        return Err(mismatch(
            "render-model@animated-write",
            json!(want),
            json!(got),
        ));
    }
    Ok(())
}

/// True for the documented answer to a render that ran out of GPU memory on the shared card:
/// BLENDER_ERROR with details.gpu_out_of_memory (no verdict on the step).
fn gpu_oom_error(r: &crate::harness::Reply) -> bool {
    r.code() == Some(ba_protocol::ErrorCode::BlenderError)
        && r.error
            .as_ref()
            .and_then(|e| e.details.as_ref())
            .and_then(|d| d.get("gpu_out_of_memory"))
            .and_then(Value::as_bool)
            == Some(true)
}

/// render.frame on `c` with `params` to `out`; M-REN-4 on the result. None when the GPU ran out
/// of memory ([`gpu_oom_error`]).
fn frame(
    c: &mut Client,
    mut params: Value,
    out: &Path,
    plant_blank: bool,
) -> Result<Option<(Value, Img)>, Failure> {
    params["path"] = json!(out);
    let r = c.call("render.frame", params)?;
    if gpu_oom_error(&r) {
        return Ok(None);
    }
    let r = r.ok()?;
    let img = Img::read(out)?;
    check_stats(&r, &img, plant_blank)?;
    Ok(Some((r, img)))
}

const NO_VERDICT: &str = "GPU out of memory: no verdict";

/// Selects the processor the Cycles engine needs on A (a scene edit like any other).
fn device(c: &mut Client, m: &mut M, e: Engine) -> Result<(), Failure> {
    if let Some(dev) = e.device()
        && m.device.as_deref() != Some(dev)
    {
        set(c, "C.scene.cycles.device", json!(dev))?;
        m.device = Some(dev.to_string());
    }
    Ok(())
}

fn ints(n: usize, lo: i64, hi: i64) -> GenDesc {
    g::tuple((0..n).map(|_| g::int(lo, hi)).collect::<Vec<_>>())
}

fn op(name: &str, fields: Vec<(&str, GenDesc)>) -> GenDesc {
    g::object([(name, g::object(fields))])
}

/// An index into a model list (taken modulo its length, so it shrinks towards the first).
fn ix() -> GenDesc {
    g::int(0, 15)
}

impl Render {
    fn engines(&self) -> Vec<Engine> {
        if self.gpu {
            vec![
                Engine::Eevee,
                Engine::Workbench,
                Engine::CyclesGpu,
                Engine::CyclesCpu,
            ]
        } else {
            vec![Engine::CyclesCpu]
        }
    }

    fn engine(&self, i: usize) -> Engine {
        let e = self.engines();
        e[i % e.len()]
    }

    fn name(&self, which: &str) -> String {
        format!("{}-{which}", if self.gpu { "rgpu" } else { "ren" })
    }

    fn cold(
        &self,
        app: &mut App,
        ctx: &mut Ctx<M>,
        engine: usize,
        fr: i64,
    ) -> Result<Value, Failure> {
        let e = self.engine(engine);
        let plant_blank = ctx.bug(BUG_BLANK);
        let plant_stale = ctx.bug(BUG_STALE);
        let m = &mut ctx.state;
        device(&mut app.ca, m, e)?;
        let params = json!({ "engine": e.id(), "frame": fr });
        let prev = m.last_warm.clone();
        m.renders += 1;
        let warm_path = app.a.dir().join(format!("warm-{}.png", m.renders));
        let Some((_, warm)) = frame(&mut app.ca, params.clone(), &warm_path, plant_blank)? else {
            return Ok(json!(NO_VERDICT));
        };
        m.last_warm = Some(warm_path.clone());
        m.colds += 1;
        let blend = app.a.dir().join(format!("cold-{}.blend", m.colds));
        app.ca
            .call("session.save", json!({ "path": blend, "copy": true }))?
            .ok()?;
        app.cb
            .call("session.open", json!({ "path": blend }))?
            .ok()?;
        if let Some(dev) = m.device.clone() {
            set(&mut app.cb, "C.scene.cycles.device", json!(dev))?;
        }
        m.renders += 1;
        let cold_path = app.a.dir().join(format!("cold-{}.png", m.renders));
        let Some((_, cold)) = frame(&mut app.cb, params, &cold_path, plant_blank)? else {
            return Ok(json!(NO_VERDICT));
        };
        let expected = match (plant_stale, prev) {
            (true, Some(p)) => Img::read(&p)?,
            _ => warm,
        };
        same(
            "M-REN-1",
            &cold,
            &expected,
            e.cross_process_tolerance(),
            json!({"engine": e.id(), "frame": fr, "warm": warm_path, "cold": cold_path, "blend": blend}),
        )?;
        Ok(json!("cold equal"))
    }

    fn stock(
        &self,
        app: &mut App,
        ctx: &mut Ctx<M>,
        engine: usize,
        dither: bool,
    ) -> Result<Value, Failure> {
        let e = self.engine(engine);
        let plant_blank = ctx.bug(BUG_BLANK);
        let extra = if ctx.bug(BUG_STOCK) { 1 } else { 0 };
        let m = &mut ctx.state;
        // The engine is the scene's; which processor Cycles uses is scene.cycles.device.
        set(&mut app.ca, "C.scene.render.engine", json!(e.id()))?;
        if let Some(dev) = e.device() {
            m.device = Some(dev.to_string());
            set(&mut app.ca, "C.scene.cycles.device", json!(dev))?;
        }
        if dither {
            set(&mut app.ca, "C.scene.render.dither_intensity", json!(1.0))?;
        }
        // Stock Blender needs the same Cycles compute device ba's session resolved: it lives in
        // the process's preferences, not in the .blend, so it must be applied again here.
        let device = app.ca.call("session.ping", json!({}))?.ok()?["gpu"]["cycles_device"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        m.renders += 1;
        let ours_path = app.a.dir().join(format!("ours-{}.png", m.renders));
        let Some((_, ours)) = frame(&mut app.ca, json!({}), &ours_path, plant_blank)? else {
            if dither {
                set(&mut app.ca, "C.scene.render.dither_intensity", json!(0.0))?;
            }
            return Ok(json!(NO_VERDICT));
        };
        m.stocks += 1;
        let blend = app.a.dir().join(format!("stock-{}.blend", m.stocks));
        app.ca
            .call("session.save", json!({ "path": blend, "copy": true }))?
            .ok()?;
        if dither {
            set(&mut app.ca, "C.scene.render.dither_intensity", json!(0.0))?;
        }
        let stock_path = app.a.dir().join(format!("stock-{}.png", m.stocks));
        if !stock_render(&blend, &stock_path, extra, &device, self.gpu)? {
            return Ok(json!("stock out of GPU memory: no verdict"));
        }
        let stock = Img::read(&stock_path)?;
        let what =
            json!({"engine": e.id(), "ours": ours_path, "stock": stock_path, "blend": blend});
        // Every channel (alpha too when the film is transparent: see `same`); stock is another
        // process.
        same("M-REN-5", &stock, &ours, e.cross_process_tolerance(), what)?;
        Ok(json!("stock equal"))
    }

    #[allow(clippy::too_many_arguments)]
    fn sequence(
        &self,
        app: &mut App,
        ctx: &mut Ctx<M>,
        engine: usize,
        start: i64,
        len: i64,
        step: i64,
        chunk: i64,
    ) -> Result<Value, Failure> {
        let e = self.engine(engine);
        let plant_seq = ctx.bug(BUG_SEQ);
        let m = &mut ctx.state;
        // render.sequence has no engine override: the scene's engine is set like Stock does.
        set(&mut app.ca, "C.scene.render.engine", json!(e.id()))?;
        if let Some(dev) = e.device() {
            m.device = Some(dev.to_string());
            set(&mut app.ca, "C.scene.cycles.device", json!(dev))?;
        }
        let end = start + (len - 1) * step;
        let frames: Vec<i64> = (0..len).map(|i| start + i * step).collect();
        m.renders += 1;
        let n = m.renders;
        let dir = app.a.dir().join(format!("seq-{n}"));
        // detail: the per-frame rows this property checks are the full report; the compact
        // result keeps the counts, which do not grow with the range.
        let r = app.ca.call(
            "render.sequence",
            json!({ "frame_start": start, "frame_end": end, "frame_step": step, "chunk_size": chunk,
                    "out_dir": dir, "detail": true }),
        )?;
        if gpu_oom_error(&r) {
            return Ok(json!(NO_VERDICT));
        }
        let r = r.ok()?;
        let rows = r["frames"].as_array().cloned().unwrap_or_default();
        let files: Vec<String> = rows
            .iter()
            .filter_map(|row| row["path"].as_str().map(String::from))
            .collect();
        let stats: Vec<&Value> = rows
            .iter()
            .filter(|row| row.get("mean_luma").is_some())
            .collect();
        if files.len() != frames.len()
            || r["frames_rendered"] != json!(frames.len())
            || stats.len() != frames.len()
        {
            return Err(mismatch(
                "M-REN-1@sequence-frames",
                json!({ "frames": frames }),
                json!({ "frames": files, "frames_rendered": r["frames_rendered"],
                        "frame_stats": stats.len() }),
            ));
        }
        m.colds += 1;
        let blend = app.a.dir().join(format!("seq-{n}.blend"));
        app.ca
            .call("session.save", json!({ "path": blend, "copy": true }))?
            .ok()?;
        app.cb
            .call("session.open", json!({ "path": blend }))?
            .ok()?;
        if let Some(dev) = m.device.clone() {
            set(&mut app.cb, "C.scene.cycles.device", json!(dev))?;
        }
        let extra = if plant_seq {
            let s = settings(&mut app.cb)?;
            let k = if e == Engine::Eevee {
                "eevee_samples"
            } else {
                "cycles_samples"
            };
            json!(s[k].as_i64().unwrap_or(1) + 1)
        } else {
            Value::Null
        };
        for (i, (&fr, file)) in frames.iter().zip(&files).enumerate() {
            let name = format!("frame_{fr:04}.png");
            if !file.ends_with(&name) {
                return Err(mismatch("M-REN-1@sequence-files", json!(name), json!(file)));
            }
            let seq = Img::read(Path::new(file))?;
            let mean = stats[i]["mean_luma"].as_f64();
            if mean.is_none_or(|v| (v - stats_of(&seq).mean).abs() > 1e-4) {
                return Err(mismatch(
                    "M-REN-4@sequence",
                    json!(stats_of(&seq).mean),
                    stats[i].clone(),
                ));
            }
            let mut params = json!({ "engine": e.id(), "frame": fr });
            if !extra.is_null() {
                params["samples"] = extra.clone();
            }
            let cold_path = dir.join(format!("cold-{fr}.png"));
            let Some((_, cold)) = frame(&mut app.cb, params, &cold_path, false)? else {
                return Ok(json!(NO_VERDICT));
            };
            same(
                "M-REN-1@sequence",
                &cold,
                &seq,
                e.cross_process_tolerance(),
                json!({"engine": e.id(), "frame": fr, "sequence": file, "cold": cold_path, "blend": blend}),
            )?;
        }
        Ok(json!("sequence equal"))
    }

    fn preview(
        &self,
        app: &mut App,
        ctx: &mut Ctx<M>,
        mode: usize,
        size: usize,
        samples: i64,
        fr: i64,
    ) -> Result<Value, Failure> {
        let c = &mut app.ca;
        let before = settings(c)?;
        let (w, h) = SIZES[size % SIZES.len()];
        ctx.state.renders += 1;
        let out = app
            .a
            .dir()
            .join(format!("preview-{}.png", ctx.state.renders));
        let r = c
            .call(
                "render.frame",
                json!({ "preset": MODES[mode % MODES.len()], "width": w, "height": h,
                        "samples": samples, "frame": fr, "path": out }),
            )?
            .ok()?;
        let img = Img::read(&out)?;
        check_stats(&r, &img, ctx.bug(BUG_BLANK))?;
        if (img.w as i64, img.h as i64) != (w, h) {
            return Err(mismatch(
                "M-REN-2@preview-size",
                json!([w, h]),
                json!([img.w, img.h]),
            ));
        }
        if ctx.bug(BUG_LEAK) {
            set(c, "C.scene.render.resolution_percentage", json!(99))?;
        }
        let after = settings(c)?;
        if before != after {
            return Err(mismatch("M-REN-2@preview", before, after));
        }
        Ok(json!("ok"))
    }

    /// M-REN-6: a GPU-only request to the GPU-free daemon A fails with INVALID_STATE and the
    /// opt-in hint, leaves the scene and its render settings as they were, and neither daemon
    /// has a GPU device open afterwards.
    fn gpu_free(&self, app: &mut App, ctx: &mut Ctx<M>, req: usize) -> Result<Value, Failure> {
        let (cmd, params) = GPU_ONLY[req % GPU_ONLY.len()];
        let mut params: Value = serde_json::from_str(params).unwrap_or_default();
        ctx.state.renders += 1;
        if cmd.starts_with("render.") {
            params["path"] = json!(
                app.a
                    .dir()
                    .join(format!("gpufree-{}.png", ctx.state.renders))
            );
        }
        let c = &mut app.ca;
        let before = (settings(c)?, crate::harness::probe::probe(c)?);
        let e = c
            .call(cmd, params.clone())?
            .expect_err("M-REN-6", ba_protocol::ErrorCode::InvalidState)?;
        let hint = e.fix_hint.clone().unwrap_or_default();
        if !hint.contains("BAKU_GPU=1") {
            return Err(mismatch(
                format!("M-REN-6@hint@{cmd}"),
                json!("a hint naming BAKU_GPU=1"),
                json!(hint),
            ));
        }
        if ctx.bug(BUG_LEAK) {
            set(c, "C.scene.render.resolution_percentage", json!(99))?;
        }
        let after = (settings(c)?, crate::harness::probe::probe(c)?);
        if before != after {
            return Err(mismatch(
                format!("M-REN-6@scene@{cmd}"),
                json!([before.0, before.1]),
                json!([after.0, after.1]),
            ));
        }
        for d in [&app.a, &app.b] {
            if let Some(dev) = gpu_device_open(d.pid())? {
                return Err(Failure::assert(
                    "M-REN-6@vram",
                    format!("GPU-free daemon pid {} has {dev} open after {cmd}", d.pid()),
                ));
            }
        }
        Ok(json!("refused"))
    }

    #[allow(clippy::too_many_arguments)]
    fn sheet(
        &self,
        app: &mut App,
        ctx: &mut Ctx<M>,
        mode: usize,
        frames: Vec<i64>,
        size: usize,
        gutter: i64,
        cols: Option<i64>,
        samples: i64,
    ) -> Result<Value, Failure> {
        let c = &mut app.ca;
        let mode = MODES[mode % MODES.len()];
        let (tw, th) = SIZES[size % SIZES.len()];
        let before = settings(c)?;
        ctx.state.renders += 1;
        let n = ctx.state.renders;
        let out = app.a.dir().join(format!("sheet-{n}.png"));
        let mut p = json!({ "preset": mode, "frames": frames, "tile_width": tw, "tile_height": th,
                            "gutter": gutter, "samples": samples, "label_position": "none", "path": out,
                            "detail": true });
        if let Some(k) = cols {
            p["cols"] = json!(k);
        }
        let r = c.call("render.contact_sheet", p)?.ok()?;
        if ctx.bug(BUG_LEAK) {
            set(c, "C.scene.render.resolution_percentage", json!(99))?;
        }
        let after = settings(c)?;
        if before != after {
            return Err(mismatch("M-REN-2@contact_sheet", before, after));
        }
        let sheet = Img::read(&out)?;
        // Layout: cols defaults to ceil(sqrt(n)) and is never more than the frame count.
        let nf = frames.len() as i64;
        let mut auto = 1;
        while auto * auto < nf {
            auto += 1;
        }
        let k = cols.unwrap_or(auto).min(nf).max(1);
        let rows = (nf + k - 1) / k;
        let ew = k * tw + (k + 1) * gutter;
        let eh = rows * th + (rows + 1) * gutter;
        let layout = json!({"width": ew, "height": eh, "cols": k, "rows": rows, "frames": frames, "label_position": "none"});
        let got = json!({"width": sheet.w, "height": sheet.h, "cols": r["cols"], "rows": r["rows"],
                         "frames": r["frames"], "label_position": r["label_position"]});
        if layout != got || r["width"] != json!(ew) || r["height"] != json!(eh) {
            return Err(mismatch("M-REN-3@layout", layout, got));
        }
        let cell = |i: i64| {
            (
                gutter + (i % k) * (tw + gutter),
                gutter + (i / k) * (th + gutter),
            )
        };
        // Gutters and empty cells are the plate colour.
        let mut covered = vec![false; (ew * eh) as usize];
        for i in 0..nf {
            let (x0, y0) = cell(i);
            for y in y0..y0 + th {
                for x in x0..x0 + tw {
                    covered[(y * ew + x) as usize] = true;
                }
            }
        }
        for y in 0..eh {
            for x in 0..ew {
                let px = sheet.at(x as u32, y as u32);
                if !covered[(y * ew + x) as usize] && px[..3] != PLATE {
                    return Err(mismatch(
                        "M-REN-3@plate",
                        json!(PLATE),
                        json!({"x": x, "y": y, "pixel": px}),
                    ));
                }
            }
        }
        // Each tile equals render.frame (same preset) of its frame alone.
        let shift = if ctx.bug(BUG_TILE) { 1 } else { 0 };
        // Sheet and previews come from the same daemon: exact.
        let tol = if mode == "workbench" {
            Engine::Workbench.tolerance()
        } else {
            Engine::Eevee.tolerance()
        };
        for (i, &fr) in frames.iter().enumerate() {
            let (x0, y0) = cell(i as i64);
            let x0 = (x0 + shift).min(ew - tw);
            let tile = sheet.crop(x0 as u32, y0 as u32, tw as u32, th as u32);
            let single = app.a.dir().join(format!("sheet-{n}-{i}-f{fr}.png"));
            let pr = c
                .call(
                    "render.frame",
                    json!({ "preset": mode, "width": tw, "height": th, "samples": samples,
                            "frame": fr, "path": single }),
                )?
                .ok()?;
            let mut alone = Img::read(&single)?;
            check_stats(&pr, &alone, ctx.bug(BUG_BLANK))?;
            // The sheet is RGB: compare colour only.
            for p in alone.px.chunks_mut(4) {
                p[3] = 255;
            }
            same(
                "M-REN-3",
                &alone,
                &tile,
                tol,
                json!({"frame": fr, "tile": i, "mode": mode, "sheet": out, "single": single}),
            )?;
        }
        Ok(json!("ok"))
    }
}

impl AppTest for Render {
    type App = App;
    type Action = Op;
    type Reply = Value;
    type State = M;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: if self.gpu { "render_gpu" } else { "render" }.into(),
            description: Some(if self.gpu {
                "M-REN-1..5 on the GPU: warm vs cold, settings restored, contact sheets vs previews, stats, ours vs stock Blender (EEVEE, Workbench, Cycles GPU/CPU)".into()
            } else {
                "M-REN-1/2/4/5 GPU-free with Cycles CPU: warm vs cold, render.frame overrides restored, stats, ours vs stock Blender".into()
            }),
            max_steps: Some(if self.gpu { 16 } else { 24 }),
            bug: Some(BUG_STALE.into()),
            ..Default::default()
        }
    }

    fn open(&self, ctx: &mut Ctx<M>) -> Result<App, Failure> {
        let a = Daemon::start(&ctx.host, DaemonOpts::direct(&self.name("a")).gpu(self.gpu))?;
        let b = Daemon::start(&ctx.host, DaemonOpts::direct(&self.name("b")).gpu(self.gpu))?;
        let mut ca = a.client()?;
        let cb = b.client()?;
        let (w, h) = SIZES[0];
        ca.call("session.reset", json!({ "width": w, "height": h }))?
            .ok()?;
        js(
            &mut ca,
            "const s = C.scene;\ns.render.engine = 'CYCLES';\ns.cycles.samples = 4;\ns.eevee.taa_render_samples = 4;\ns.view_settings.view_transform = 'Standard';",
        )?;
        // A fixed, never animated seed, no denoiser and no dithering: see the module docs.
        set(&mut ca, "C.scene.cycles.use_denoising", json!(false))?;
        set(&mut ca, "C.scene.cycles.seed", json!(0))?;
        set(&mut ca, "C.scene.cycles.use_animated_seed", json!(false))?;
        set(&mut ca, "C.scene.render.dither_intensity", json!(0.0))?;
        js_with(
            &mut ca,
            CAMERA_JS,
            json!({ "location": [5.0, -5.0, 3.5], "look_at": [0.0, 0.0, 0.0] }),
        )?;
        js_with(
            &mut ca,
            CREATE_JS,
            json!({ "primitive": "monkey", "name": "Base", "location": [0.0, 0.0, 0.0],
                    "scale": [1.0, 1.0, 1.0], "smooth": false }),
        )?;
        js_with(
            &mut ca,
            LIGHT_JS,
            json!({ "name": "Key", "type": "POINT", "energy": 800.0, "location": [3.0, -2.0, 4.0] }),
        )?;
        js_with(&mut ca, WORLD_JS, json!({ "color": [0.05, 0.06, 0.08] }))?;
        ctx.state = M {
            objects: vec![Obj {
                name: "Base".into(),
                mods: Vec::new(),
                keyed: None,
            }],
            lights: vec!["Key".into()],
            device: Some("CPU".into()),
            ..M::default()
        };
        Ok(App { a, ca, b, cb })
    }

    fn daemons<'a>(&self, app: &'a mut App) -> Vec<&'a mut Daemon> {
        vec![&mut app.a, &mut app.b]
    }

    fn choices(&self, _app: &App, _ctx: &Ctx<M>) -> Vec<Choice<Op>> {
        let ne = self.engines().len() as i64 - 1;
        let eng = || g::int(0, ne);
        let size = || g::int(0, SIZES.len() as i64 - 1);
        let mut out = vec![
            Choice::generated(
                "create",
                op(
                    "Create",
                    vec![
                        ("kind", g::int(0, PRIMS.len() as i64 - 1)),
                        ("loc", ints(3, -15, 15)),
                        ("scale", g::int(3, 15)),
                        ("smooth", g::boolean()),
                    ],
                ),
            )
            .weight(3),
            Choice::generated(
                "move",
                op(
                    "Move",
                    vec![
                        ("obj", ix()),
                        ("loc", ints(3, -15, 15)),
                        ("rot", ints(3, -18, 18)),
                    ],
                ),
            )
            .weight(3),
            Choice::generated(
                "hide",
                op("Hide", vec![("obj", ix()), ("hide", g::boolean())]),
            ),
            Choice::generated("hide_all", op("HideAll", vec![("hide", g::boolean())])),
            Choice::generated("delete", op("Delete", vec![("obj", ix())])),
            Choice::generated(
                "material",
                op(
                    "Material",
                    vec![
                        ("mat", g::int(0, 3)),
                        ("color", ints(3, 0, 10)),
                        ("rough", g::int(0, 10)),
                        ("metal", g::int(0, 10)),
                        ("emit", g::int(0, 3)),
                        ("alpha", g::int(0, 10)),
                    ],
                ),
            )
            .weight(3),
            Choice::generated("assign", op("Assign", vec![("obj", ix()), ("mat", ix())])).weight(2),
            Choice::generated(
                "feature",
                op(
                    "Feature",
                    vec![
                        ("obj", ix()),
                        ("feature", g::int(0, FEATURES.len() as i64 - 1)),
                        ("a", g::int(0, 9)),
                        ("b", g::int(0, 9)),
                    ],
                ),
            )
            .weight(3),
            Choice::generated(
                "mod_add",
                op(
                    "ModAdd",
                    vec![
                        ("obj", ix()),
                        ("kind", g::int(0, MODS.len() as i64 - 1)),
                        ("v", g::int(1, 3)),
                    ],
                ),
            )
            .weight(2),
            Choice::generated(
                "mod_set",
                op(
                    "ModSet",
                    vec![
                        ("obj", ix()),
                        ("m", ix()),
                        ("v", g::int(0, 3)),
                        ("show", g::boolean()),
                    ],
                ),
            ),
            Choice::generated(
                "mod_remove",
                op("ModRemove", vec![("obj", ix()), ("m", ix())]),
            ),
            Choice::generated(
                "light",
                op(
                    "Light",
                    vec![
                        ("idx", g::int(0, 2)),
                        ("kind", g::int(0, LIGHTS.len() as i64 - 1)),
                        ("energy", g::int(0, 20)),
                        ("color", ints(3, 1, 10)),
                        ("loc", ints(3, -40, 40)),
                    ],
                ),
            )
            .weight(2),
            Choice::generated(
                "camera",
                op(
                    "Camera",
                    vec![
                        ("loc", ints(3, -8, 8)),
                        ("lens", g::int(18, 85)),
                        ("ortho", g::boolean()),
                    ],
                ),
            ),
            Choice::generated(
                "world",
                op(
                    "World",
                    vec![("color", ints(3, 0, 10)), ("strength", g::int(0, 20))],
                ),
            ),
            Choice::generated(
                "configure",
                op(
                    "Configure",
                    vec![
                        ("samples", g::option(g::int(1, 8))),
                        ("exposure", g::option(g::int(-2, 2))),
                        ("view", g::option(g::int(0, VIEWS.len() as i64 - 1))),
                        ("transparent", g::option(g::boolean())),
                        ("size", g::option(size())),
                    ],
                ),
            ),
            Choice::generated(
                "rna_edit",
                op(
                    "RnaEdit",
                    vec![
                        ("obj", ix()),
                        ("what", g::int(0, 3)),
                        ("v", g::int(-10, 10)),
                    ],
                ),
            ),
            Choice::generated(
                "node_patch",
                op("NodePatch", vec![("mat", ix()), ("color", ints(3, 0, 10))]),
            ),
            Choice::generated(
                "key",
                op(
                    "Key",
                    vec![
                        ("obj", ix()),
                        ("index", g::int(0, 2)),
                        ("frame", g::int(1, 3)),
                        ("v1", g::int(-10, 10)),
                        ("v2", g::int(-10, 10)),
                    ],
                ),
            ),
            Choice::generated(
                "render",
                op("Render", vec![("engine", eng()), ("frame", g::int(1, 5))]),
            )
            .weight(2),
            Choice::generated(
                "cold",
                op("Cold", vec![("engine", eng()), ("frame", g::int(1, 5))]),
            )
            .weight(4),
            Choice::generated(
                "override",
                op(
                    "Override",
                    vec![
                        ("engine", eng()),
                        ("samples", g::int(1, 6)),
                        ("size", size()),
                        ("percentage", g::int(50, 150)),
                        ("transparent", g::boolean()),
                    ],
                ),
            ),
            Choice::generated("stock", op("Stock", vec![("engine", eng())])).weight(3),
        ];
        out.push(
            Choice::generated(
                "sequence",
                op(
                    "Sequence",
                    vec![
                        ("engine", eng()),
                        ("start", g::int(1, 4)),
                        ("len", g::int(1, 3)),
                        ("step", g::int(1, 2)),
                        ("chunk", g::int(1, 3)),
                    ],
                ),
            )
            .weight(2),
        );
        out.push(Choice::generated(
            "dither",
            op("Dither", vec![("engine", eng())]),
        ));
        if !self.gpu {
            out.push(
                Choice::generated(
                    "gpu_free",
                    op(
                        "GpuFree",
                        vec![("req", g::int(0, GPU_ONLY.len() as i64 - 1))],
                    ),
                )
                .weight(2),
            );
        }
        if self.gpu {
            out.push(
                Choice::generated(
                    "preview",
                    op(
                        "Preview",
                        vec![
                            ("mode", g::int(0, MODES.len() as i64 - 1)),
                            ("size", size()),
                            ("samples", g::int(1, 8)),
                            ("frame", g::int(1, 5)),
                        ],
                    ),
                )
                .weight(2),
            );
            out.push(
                Choice::generated(
                    "sheet",
                    op(
                        "Sheet",
                        vec![
                            ("mode", g::int(0, MODES.len() as i64 - 1)),
                            ("frames", g::array(g::int(1, 6)).min_len(1).max_len(5)),
                            ("size", size()),
                            ("gutter", g::int(0, 4)),
                            ("cols", g::option(g::int(1, 4))),
                            ("samples", g::int(1, 4)),
                        ],
                    ),
                )
                .weight(2),
            );
        }
        out
    }

    fn act(&self, app: &mut App, action: Op, ctx: &mut Ctx<M>) -> Result<Value, Failure> {
        let plant_blank = ctx.bug(BUG_BLANK);
        let plant_leak = ctx.bug(BUG_LEAK);
        let plant_key = ctx.bug(BUG_KEY);
        let skip = || Ok(json!("skip"));
        match action {
            Op::Cold { engine, frame } => return self.cold(app, ctx, engine, frame),
            Op::Stock { engine } => return self.stock(app, ctx, engine, false),
            Op::Dither { engine } => return self.stock(app, ctx, engine, true),
            Op::GpuFree { req } => return self.gpu_free(app, ctx, req),
            Op::Sequence {
                engine,
                start,
                len,
                step,
                chunk,
            } => return self.sequence(app, ctx, engine, start, len, step, chunk),
            Op::Preview {
                mode,
                size,
                samples,
                frame,
            } => return self.preview(app, ctx, mode, size, samples, frame),
            Op::Sheet {
                mode,
                frames,
                size,
                gutter,
                cols,
                samples,
            } => return self.sheet(app, ctx, mode, frames, size, gutter, cols, samples),
            _ => {}
        }
        let m = &mut ctx.state;
        let c = &mut app.ca;
        let obj = |i: usize, m: &M| pick(&m.objects, i).map(|o| o.name.clone());
        match action {
            Op::Create {
                kind,
                loc,
                scale,
                smooth,
            } => {
                m.next += 1;
                let name = format!("O{}", m.next);
                let s = f(scale, 10.0);
                js_with(
                    c,
                    CREATE_JS,
                    json!({ "primitive": PRIMS[kind % PRIMS.len()], "name": name, "location": v3(loc, 10.0),
                            "scale": [s, s, s], "smooth": smooth }),
                )?;
                m.objects.push(Obj {
                    name,
                    mods: Vec::new(),
                    keyed: None,
                });
            }
            Op::Move { obj: i, loc, rot } => {
                let Some(o) = pick(&m.objects, i) else {
                    return skip();
                };
                let r = c.call(
                    "script.run",
                    json!({ "code": "const ob = D.objects.get(params.name);\nob.location = params.location;\nob.rotation_euler = params.rotation_degrees.map((d) => d * Math.PI / 180);",
                            "params": { "name": o.name, "location": v3(loc, 10.0), "rotation_degrees": v3(rot, 0.1) } }),
                )?;
                animated_write(r, &o.name, o.keyed)?;
            }
            Op::Hide { obj: i, hide } => {
                let Some(name) = obj(i, m) else {
                    return skip();
                };
                set(
                    c,
                    &format!("D.objects.get({name:?}).hide_render"),
                    json!(hide),
                )?;
            }
            Op::HideAll { hide } => {
                let names: Vec<&str> = m.objects.iter().map(|o| o.name.as_str()).collect();
                js_with(
                    c,
                    "for (const n of params.names) D.objects.get(n).hide_render = params.hide;",
                    json!({ "names": names, "hide": hide }),
                )?;
            }
            Op::Delete { obj: i } => {
                if m.objects.is_empty() {
                    return skip();
                }
                let k = i % m.objects.len();
                let name = m.objects[k].name.clone();
                js(c, &format!("D.objects.remove(D.objects.get({name:?}));"))?;
                m.objects.remove(k);
            }
            Op::Material {
                mat,
                color,
                rough,
                metal,
                emit,
                alpha,
            } => {
                let name = format!("Mat{mat}");
                let col = [f(color[0], 10.0), f(color[1], 10.0), f(color[2], 10.0)];
                material(
                    c,
                    &name,
                    json!({ "Base Color": rgba(col), "Roughness": f(rough, 10.0),
                            "Metallic": f(metal, 10.0), "Emission Color": rgba(col),
                            "Emission Strength": emit as f64, "Alpha": f(alpha.max(2), 10.0) }),
                )?;
                if !m.materials.contains(&name) {
                    m.materials.push(name);
                }
            }
            Op::Assign { obj: i, mat } => {
                let (Some(name), Some(mat)) = (obj(i, m), pick(&m.materials, mat).cloned()) else {
                    return skip();
                };
                assign(c, &name, &mat)?;
            }
            Op::Feature {
                obj: i,
                feature: k,
                a,
                b,
            } => {
                let Some(name) = obj(i, m) else {
                    return skip();
                };
                feature(c, m, &name, k, a, b)?;
            }
            Op::ModAdd { obj: i, kind, v } => {
                if m.objects.is_empty() {
                    return skip();
                }
                let k = i % m.objects.len();
                let ty = MODS[kind % MODS.len()];
                m.next += 1;
                let mname = format!("Mod{}", m.next);
                js(
                    c,
                    &format!(
                        "const m = D.objects.get({:?}).modifiers.new({mname:?}, {ty:?});\n{}",
                        m.objects[k].name,
                        mod_props(ty, v)
                    ),
                )?;
                m.objects[k].mods.push(format!("{ty}:{mname}"));
            }
            Op::ModSet {
                obj: i,
                m: mi,
                v,
                show,
            } => {
                let Some(o) = pick(&m.objects, i) else {
                    return skip();
                };
                let Some((ty, mname)) = pick(&o.mods, mi).and_then(|s| s.split_once(':')) else {
                    return skip();
                };
                js(
                    c,
                    &format!(
                        "const m = D.objects.get({:?}).modifiers.get({mname:?});\n{}m.show_render = {show};",
                        o.name,
                        mod_props(ty, v)
                    ),
                )?;
            }
            Op::ModRemove { obj: i, m: mi } => {
                if m.objects.is_empty() {
                    return skip();
                }
                let k = i % m.objects.len();
                if m.objects[k].mods.is_empty() {
                    return skip();
                }
                let j = mi % m.objects[k].mods.len();
                let md = m.objects[k].mods.remove(j);
                let (_, mname) = md.split_once(':').unwrap_or_default();
                js(
                    c,
                    &format!(
                        "const ob = D.objects.get({:?});\nob.modifiers.remove(ob.modifiers.get({mname:?}));",
                        m.objects[k].name
                    ),
                )?;
            }
            Op::Light {
                idx,
                kind,
                energy,
                color,
                loc,
            } => {
                let name = format!("L{idx}");
                let ty = LIGHTS[kind % LIGHTS.len()];
                let energy = if ty == "SUN" {
                    energy as f64 / 4.0
                } else {
                    energy as f64 * 100.0
                };
                let mut l = v3(loc, 10.0);
                if loc.iter().all(|v| v.abs() < 5) {
                    l = json!([0.0, -3.0, 3.0]);
                }
                js_with(
                    c,
                    LIGHT_JS,
                    json!({ "name": name, "type": ty, "energy": energy, "color": v3(color, 10.0),
                            "location": l, "look_at": [0.0, 0.0, 0.0] }),
                )?;
                if !m.lights.contains(&name) {
                    m.lights.push(name);
                }
            }
            Op::Camera { loc, lens, ortho } => {
                let mut l = v3(loc, 1.0);
                if loc.iter().all(|v| v.abs() < 2) {
                    l = json!([4.0, -4.0, 3.0]);
                }
                js_with(
                    c,
                    CAMERA_JS,
                    json!({ "location": l, "look_at": [0.0, 0.0, 0.0], "lens": lens as f64, "ortho": ortho }),
                )?;
            }
            Op::World { color, strength } => {
                js_with(
                    c,
                    WORLD_JS,
                    json!({ "color": v3(color, 10.0), "strength": f(strength, 10.0) }),
                )?;
            }
            Op::Configure {
                samples,
                exposure,
                view,
                transparent,
                size,
            } => {
                let mut code = String::from("const s = C.scene, r = s.render;\n");
                if let Some(n) = samples {
                    code +=
                        &format!("s.cycles.samples = {n};\ns.eevee.taa_render_samples = {n};\n");
                }
                if let Some(e) = exposure {
                    code += &format!("s.view_settings.exposure = {};\n", e as f64 * 0.5);
                }
                if let Some(v) = view {
                    code += &format!(
                        "s.view_settings.view_transform = {:?};\n",
                        VIEWS[v % VIEWS.len()]
                    );
                }
                if let Some(t) = transparent {
                    code += &format!("r.film_transparent = {t};\n");
                }
                if let Some(s) = size {
                    let (w, h) = SIZES[s % SIZES.len()];
                    code += &format!("r.resolution_x = {w};\nr.resolution_y = {h};\n");
                }
                code += "return s.cycles.device;";
                // Only the written settings change: the scene's device stays (mbt-render.md #2).
                let want = match m.device.as_deref() {
                    Some("CPU") | None => "CPU",
                    _ => "GPU",
                };
                let dev = js(c, &code)?;
                if dev != json!(want) {
                    return Err(mismatch("render.configure@scene_device", json!(want), dev));
                }
            }
            Op::RnaEdit { obj: i, what, v } => {
                // Direct writes through the binding, the way a script edits the scene.
                if what % 4 == 0
                    && let Some(o) = pick(&m.objects, i)
                {
                    let code = format!(
                        "D.objects.get({:?}).location[2] = {};\nreturn true;",
                        o.name,
                        f(v, 10.0)
                    );
                    let r = c.call("script.run", json!({ "code": code }))?;
                    animated_write(r, &o.name, o.keyed.filter(|&k| k == 2))?;
                    return Ok(json!("ok"));
                }
                let code = match (what % 4, obj(i, m), pick(&m.materials, i)) {
                    (0, Some(o), _) => format!(
                        "D.objects.get({o:?}).location[2] = {};\nreturn true;",
                        f(v, 10.0)
                    ),
                    (1, Some(o), _) => format!(
                        "D.objects.get({o:?}).scale = [{s}, {s}, {s}];\nreturn true;",
                        s = 0.5 + f(v.abs(), 10.0)
                    ),
                    (2, _, Some(mat)) => format!(
                        "const n = D.materials.get({mat:?}).node_tree.nodes.get('Principled BSDF');\nif (n) n.inputs.get('Base Color').default_value = [{}, 0.3, 0.6, 1.0];\nreturn true;",
                        f(v.abs(), 10.0)
                    ),
                    _ => format!(
                        "for (const l of D.lights) l.energy = {};\nreturn true;",
                        100.0 + 50.0 * v.abs() as f64
                    ),
                };
                js(c, &code)?;
            }
            Op::NodePatch { mat, color } => {
                let Some(mat) = pick(&m.materials, mat).cloned() else {
                    return skip();
                };
                if mat.starts_with('F') {
                    // Feature materials may have no Principled node (replace-mode trees).
                    return skip();
                }
                let mut col: Vec<f64> = color.iter().map(|&v| f(v, 10.0)).collect();
                col.push(1.0);
                nodes_patch(
                    c,
                    &mat,
                    json!([{"name": "Principled BSDF", "inputs": {"Base Color": col}}]),
                )?;
            }
            Op::Key {
                obj: i,
                index,
                frame,
                v1,
                v2,
            } => {
                let Some(name) = obj(i, m) else {
                    return skip();
                };
                let idx = index % 3;
                let (f1, f2) = (frame, frame + 2);
                let (a, b) = (f(v1, 10.0), f(v2, 10.0));
                let late = if plant_key { 1 } else { 0 };
                key_location(c, &name, idx, [(f1, a), (f2 + late, b)])?;
                if let Some(o) = m.objects.iter_mut().find(|o| o.name == name) {
                    o.keyed = Some(idx);
                }
                // M-REN-1@keys: the scene evaluates to the values the keys were written with, so
                // the renders below are of the animation the trial asked for.
                let rows = c
                    .call(
                        "scene.object_inspect",
                        json!({ "objects": [&name], "frames": [f1, f2] }),
                    )?
                    .ok()?;
                for (want, at) in [(a, f1), (b, f2)] {
                    let got = rows["frames"]
                        .as_array()
                        .and_then(|fs| fs.iter().find(|r| r["frame"] == json!(at)))
                        .and_then(|r| r["objects"][0]["local_location"][idx].as_f64());
                    if got.is_none_or(|g| (g - want).abs() > 1e-4) {
                        return Err(mismatch(
                            "M-REN-1@keys",
                            json!({"object": name, "index": idx, "frame": at, "location": want}),
                            json!({"object": name, "index": idx, "frame": at, "location": got}),
                        ));
                    }
                }
            }
            Op::Render { engine, frame: fr } => {
                let e = self.engine(engine);
                device(c, m, e)?;
                m.renders += 1;
                let out = app.a.dir().join(format!("render-{}.png", m.renders));
                if frame(
                    c,
                    json!({ "engine": e.id(), "frame": fr }),
                    &out,
                    plant_blank,
                )?
                .is_some()
                {
                    m.last_warm = Some(out);
                }
            }
            Op::Override {
                engine,
                samples,
                size,
                percentage,
                transparent,
            } => {
                let e = self.engine(engine);
                device(c, m, e)?;
                let before = settings(c)?;
                let (w, h) = SIZES[size % SIZES.len()];
                m.renders += 1;
                let out = app.a.dir().join(format!("override-{}.png", m.renders));
                let rendered = frame(
                    c,
                    json!({ "engine": e.id(), "samples": samples, "width": w, "height": h,
                            "percentage": percentage, "film_transparent": transparent }),
                    &out,
                    plant_blank,
                )?;
                // Blender's own size: resolution * percentage / 100, integer division.
                let (ew, eh) = ((w * percentage / 100) as u32, (h * percentage / 100) as u32);
                if let Some((r, img)) = rendered
                    && ((img.w, img.h) != (ew, eh)
                        || r["width"] != json!(img.w)
                        || r["height"] != json!(img.h))
                {
                    return Err(mismatch(
                        "M-REN-2@size",
                        json!([ew, eh]),
                        json!([img.w, img.h, r["width"], r["height"]]),
                    ));
                }
                if plant_leak {
                    set(c, "C.scene.render.resolution_percentage", json!(99))?;
                }
                let after = settings(c)?;
                if before != after {
                    return Err(mismatch("M-REN-2@frame", before, after));
                }
            }
            _ => unreachable!("handled above"),
        }
        Ok(json!("ok"))
    }
}
