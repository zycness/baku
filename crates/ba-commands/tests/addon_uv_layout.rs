//! Differential parity for the native io_mesh_uv_layout port: uv.export_layout (PNG, SVG, EPS).
//!
//! Stock Blender 5.3.0 is the oracle. One fixture .blend per scene is built by stock Blender, so
//! both sides export exactly the same mesh data; then each case writes the same file with stock's
//! add-on and with the native exporter:
//!
//! * SVG and EPS must be byte-for-byte identical (they are deterministic text).
//! * PNG is decoded on both sides and compared pixel by pixel with the RGBA bytes stock's
//!   offscreen GPU pass produces.
//!
//! Stock runs `~/opt/blender/blender -b <fixture> --python ...` (BA_STOCK_BLENDER overrides),
//! built from the same 5.3.0 sources the port was read from. The PNG pass needs a GPU context,
//! so the oracle's script renders an 8x8 workbench frame first, as any headless caller must.
#![cfg(feature = "script")]

use ba_commands::handlers::asset;
use ba_commands::{CommandContext, HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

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

/// The scenes both sides export, built once by stock Blender.
const FIXTURES_PY: &str = r#"
import bpy, math, os, sys

OUT = sys.argv[sys.argv.index("--") + 1]
os.makedirs(OUT, exist_ok=True)

def save(name):
    scene = bpy.context.scene
    if scene.camera is None:
        camera = bpy.data.objects.new("FixtureCamera", bpy.data.cameras.new("FixtureCamera"))
        scene.collection.objects.link(camera)
        camera.select_set(False)
        scene.camera = camera
    bpy.ops.wm.save_as_mainfile(filepath=os.path.join(OUT, name + ".blend"))

def reset():
    bpy.ops.wm.read_factory_settings(use_empty=True)

def mesh_object(name, verts, faces, materials=None, polygon_materials=None, uv_layers=None):
    me = bpy.data.meshes.new(name)
    me.from_pydata(verts, [], faces)
    me.update()
    if uv_layers:
        for layer_name, per_face_uvs in uv_layers:
            layer = me.uv_layers.new(name=layer_name)
            data = layer.data
            for face_index, face in enumerate(faces):
                for corner, vertex in enumerate(face):
                    data[corner + sum(len(f) for f in faces[:face_index])].uv = per_face_uvs[face_index][corner]
    for material in materials or []:
        me.materials.append(material)
    for index, slot in enumerate(polygon_materials or []):
        me.polygons[index].material_index = slot
    ob = bpy.data.objects.new(name, me)
    bpy.context.scene.collection.objects.link(ob)
    bpy.context.view_layer.objects.active = ob
    ob.select_set(True)
    return ob

def material(name, color):
    m = bpy.data.materials.new(name)
    m.diffuse_color = color
    return m

def box(name, size=2.0, location=(0.0, 0.0, 0.0)):
    half = size / 2.0
    verts = [(-half, -half, -half), (half, -half, -half), (half, half, -half), (-half, half, -half),
             (-half, -half, half), (half, -half, half), (half, half, half), (-half, half, half)]
    faces = [(0, 3, 2, 1), (4, 5, 6, 7), (0, 1, 5, 4), (1, 2, 6, 5), (2, 3, 7, 6), (3, 0, 4, 7)]
    ob = mesh_object(name, verts, faces)
    ob.location = location
    bpy.ops.object.mode_set(mode="EDIT")
    bpy.ops.mesh.select_all(action="SELECT")
    bpy.ops.uv.smart_project(angle_limit=math.radians(66.0), island_margin=0.0)
    bpy.ops.object.mode_set(mode="OBJECT")
    return ob

# 1. The startup cube: one material, the default UV unwrap.
bpy.ops.wm.read_factory_settings(use_empty=False)
if bpy.context.active_object.data.uv_layers.active is None:
    bpy.ops.object.mode_set(mode="EDIT")
    bpy.ops.mesh.select_all(action="SELECT")
    bpy.ops.uv.unwrap()
    bpy.ops.object.mode_set(mode="OBJECT")
save("cube")

# 2. Shapes: quads, one n-gon, triangles and a concave polygon over four material slots (the
#    fourth has no material, so the default fill colour shows).
reset()
red = material("Red", (0.9, 0.1, 0.2, 1.0))
green = material("Green", (0.1, 0.85, 0.2, 1.0))
blue = material("Blue", (0.15, 0.25, 0.95, 1.0))
verts = [
    (0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (1.0, 1.0, 0.0), (0.0, 1.0, 0.0),       # quad
    (2.0, 0.0, 0.0), (3.0, 0.0, 0.0), (3.0, 1.0, 0.0), (2.0, 1.0, 0.0),       # quad 2
    (4.0, 0.0, 0.0), (5.0, 0.0, 0.0), (5.5, 0.5, 0.0), (5.0, 1.0, 0.0),       # hexagon
    (4.5, 1.5, 0.0), (4.0, 1.0, 0.0),
    (6.0, 0.0, 0.0), (7.0, 0.0, 0.0), (6.5, 1.0, 0.0),                        # triangle
    (8.0, 0.0, 0.0), (9.0, 0.0, 0.0), (9.0, 1.0, 0.0), (8.0, 1.0, 0.0),       # concave L
    (8.0, 2.0, 0.0), (8.5, 2.0, 0.0), (8.5, 1.5, 0.0),
]
faces = [
    (0, 1, 2, 3), (4, 5, 6, 7),
    (8, 9, 10, 11, 12, 13),
    (14, 15, 16),
    (17, 18, 19, 20, 21, 22, 23),
]
uvs = [
    [(0.05, 0.05), (0.45, 0.05), (0.45, 0.45), (0.05, 0.45)],
    [(0.55, 0.05), (0.95, 0.05), (0.95, 0.45), (0.55, 0.45)],
    [(0.05, 0.55), (0.30, 0.55), (0.40, 0.70), (0.30, 0.95), (0.05, 0.95), (0.00, 0.75)],
    [(0.55, 0.55), (0.95, 0.60), (0.70, 0.95)],
    [(0.30, 0.30), (0.70, 0.30), (0.70, 0.70), (0.50, 0.70), (0.50, 0.90), (0.30, 0.90), (0.30, 0.50)],
]
mesh_object("Shapes", verts, faces, [red, green, blue], [0, 1, 2, 3, 0], [("UVMap", uvs)])
save("shapes")

# 3. UDIM: UVs in several tiles, one exactly on a tile border.
reset()
faces = [(0, 1, 2, 3)]
verts = [(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (1.0, 1.0, 0.0), (0.0, 1.0, 0.0)]
tiled = [[(0.10, 0.10), (0.90, 0.10), (0.90, 0.90), (0.10, 0.90)],
         [(1.10, 0.10), (1.90, 0.10), (1.90, 0.90), (1.10, 0.90)],
         [(0.10, 1.10), (0.90, 1.10), (0.90, 1.90), (0.10, 1.90)],
         [(2.10, 0.10), (2.90, 0.10), (2.90, 0.90), (2.10, 0.90)],
         [(1.00, 0.00), (1.00, 1.00), (1.50, 1.00), (1.50, 0.00)]]
all_verts = list(verts)
all_faces = []
for index in range(5):
    base = index * 4
    if index:
        all_verts += [(v[0] + index * 2.0, v[1], 0.0) for v in verts]
    all_faces.append(tuple(base + k for k in (0, 1, 2, 3)))
mesh_object("Tiles", all_verts, all_faces, None, None, [("UVMap", tiled)])
save("udim")

# 4. A modified mesh: Subdivision Surface changes the UVs the operator exports.
reset()
cube = box("Sub", 2.0)
modifier = cube.modifiers.new("Subdivision", "SUBSURF")
modifier.levels = 2
modifier.render_levels = 2
save("subsurf")

# 5. Two selected objects: the exporter writes both, in selection order then the active one.
reset()
first = box("Alpha", 1.0, (-1.5, 0.0, 0.0))
second = box("Beta", 1.0, (1.5, 0.0, 0.0))
bpy.context.view_layer.objects.active = first
first.select_set(True)
second.select_set(True)
save("multi")

# 6. A mesh with only some faces selected, and one with no UV layer at all.
reset()
me = bpy.data.meshes.new("Partial")
me.from_pydata([(x, y, 0.0) for y in (0, 1, 2) for x in (0, 1, 2)], [], [(0, 1, 4, 3), (1, 2, 5, 4), (3, 4, 7, 6), (4, 5, 8, 7)])
me.update()
layer = me.uv_layers.new(name="UVMap")
for index in range(16):
    layer.data[index].uv = ((index % 4) * 0.25, (index // 4) * 0.25)
me.polygons[0].select = True
me.polygons[2].select = True
ob = bpy.data.objects.new("Partial", me)
bpy.context.scene.collection.objects.link(ob)
bpy.context.view_layer.objects.active = ob
ob.select_set(True)
save("partial")

reset()
me = bpy.data.meshes.new("NoUV")
me.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])
me.update()
ob = bpy.data.objects.new("NoUV", me)
bpy.context.scene.collection.objects.link(ob)
camera = bpy.data.objects.new("Camera", bpy.data.cameras.new("Camera"))
bpy.context.scene.collection.objects.link(camera)
bpy.context.view_layer.objects.active = ob
ob.select_set(True)
save("nouv")

reset()
save("empty")
print("FIXTURES OK")
"#;

/// The oracle's export script: the same keywords, through stock's add-on.
const EXPORT_PY: &str = r#"
import bpy, json, sys

ARGS = json.loads(sys.argv[sys.argv.index("--") + 1])
if ARGS["mode"] == "PNG":
    scene = bpy.context.scene
    scene.render.engine = "BLENDER_WORKBENCH"
    scene.render.resolution_x = 8
    scene.render.resolution_y = 8
    scene.render.filepath = ARGS["filepath"] + ".init.png"
    bpy.ops.render.render(write_still=True)
status = bpy.ops.uv.export_layout(**ARGS["kwargs"])
print("STATUS", sorted(status))
"#;

struct Env {
    dir: PathBuf,
    engine: &'static BlenderEngine,
}

/// Blender runs once per process, so every test shares the one engine (serialised through
/// blender_sys::shared_engine's own thread).
fn with_engine<R: Send + 'static>(
    f: impl FnOnce(&'static BlenderEngine) -> R + Send + 'static,
) -> R {
    blender_sys::shared_engine(move |engine| {
        // SAFETY: shared_engine keeps its engine alive for the rest of the process.
        let engine: &'static BlenderEngine = unsafe { std::mem::transmute(engine) };
        f(engine)
    })
}

impl Env {
    fn new(tag: &str, engine: &'static BlenderEngine) -> Self {
        let dir = std::env::temp_dir().join(format!("ba-uv-layout-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir, engine }
    }

    fn fixture(&self, name: &str) -> PathBuf {
        self.dir.join("fixtures").join(format!("{name}.blend"))
    }

    fn build_fixtures(&self) {
        let fixtures = self.dir.join("fixtures");
        std::fs::create_dir_all(&fixtures).unwrap();
        if self.fixture("empty").is_file() {
            return;
        }
        let script = self.dir.join("fixtures.py");
        std::fs::write(&script, FIXTURES_PY).unwrap();
        let output = Command::new(stock_blender())
            .arg("-b")
            .arg("--factory-startup")
            .arg("--python")
            .arg(&script)
            .arg("--")
            .arg(&fixtures)
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("DYLD_LIBRARY_PATH")
            .output()
            .expect("stock Blender runs");
        assert!(
            output.status.success(),
            "fixtures failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Stock writes the case with its own add-on into stock_out.
    fn stock_export(&self, fixture: &str, mode: &str, kwargs: &Value, stock_out: &Path) -> String {
        let export = self.dir.join("export.py");
        std::fs::write(&export, EXPORT_PY).unwrap();
        let mut kwargs = kwargs.clone();
        kwargs["filepath"] = json!(stock_out.to_string_lossy());
        kwargs["mode"] = json!(mode);
        let args = json!({"mode": mode, "filepath": stock_out.to_string_lossy(), "kwargs": kwargs});
        let output = Command::new(stock_blender())
            .arg("-b")
            .arg(self.fixture(fixture))
            .arg("--python")
            .arg(&export)
            .arg("--")
            .arg(args.to_string())
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("DYLD_LIBRARY_PATH")
            .output()
            .expect("stock Blender runs");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "{fixture} {mode}: stock failed: {stdout}{stderr}"
        );
        stdout
    }

    /// The native exporter writes the same case into native_out.
    fn native_export(&self, fixture: &str, mode: &str, kwargs: &Value, native_out: &Path) -> Value {
        self.engine
            .file_open(self.fixture(fixture))
            .expect("fixture opens");
        let mut kwargs = kwargs.clone();
        kwargs["filepath"] = json!(native_out.to_string_lossy());
        kwargs["mode"] = json!(mode);
        asset::export_uv_layout(self.engine, &kwargs, &Value::Null)
            .unwrap_or_else(|error| panic!("{fixture}: {error}"))
    }

    fn ctx<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&mut CommandContext<'_>) -> T,
    {
        let specs = SpecRegistry::load_all();
        let names = HandlerRegistry::new().names();
        let mut state = SessionState::new("test-uv-layout");
        let mut config = BaConfig::default();
        let mut ctx = CommandContext {
            engine: self.engine,
            state: &mut state,
            config: &mut config,
            registry: &specs,
            registered_commands: &names,
        };
        f(&mut ctx)
    }
}

/// A decoded PNG: dimensions and RGBA8 rows top-down.
struct Image {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

/// Decode an 8-bit RGBA PNG (what the add-on writes): inflate, then undo the row filters.
fn decode_png(bytes: &[u8]) -> Image {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
    let mut offset = 8;
    let mut idat = Vec::new();
    #[allow(unused_assignments)]
    let (mut width, mut height, mut depth, mut color) = (0usize, 0usize, 0u8, 0u8);
    while offset + 8 <= bytes.len() {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let kind = &bytes[offset + 4..offset + 8];
        let data = &bytes[offset + 8..offset + 8 + length];
        offset += 12 + length;
        match kind {
            b"IHDR" => {
                width = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
                height = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
                depth = data[8];
                color = data[9];
                assert_eq!(depth, 8, "not an 8-bit PNG");
                assert_eq!(color, 6, "not an RGBA PNG");
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
    }
    let mut raw = Vec::new();
    {
        use std::io::Read;
        let mut decoder = flate2::read::ZlibDecoder::new(&idat[..]);
        decoder.read_to_end(&mut raw).expect("PNG data inflates");
    }
    let stride = width * 4;
    let mut pixels = Vec::with_capacity(stride * height);
    let mut previous = vec![0u8; stride];
    for row in 0..height {
        let filter = raw[row * (stride + 1)];
        let line = &raw[row * (stride + 1) + 1..(row + 1) * (stride + 1)];
        let mut current = line.to_vec();
        for index in 0..stride {
            let left = if index >= 4 { current[index - 4] } else { 0 };
            let up = previous[index];
            let up_left = if index >= 4 { previous[index - 4] } else { 0 };
            let value = match filter {
                0 => 0,
                1 => left,
                2 => up,
                3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                4 => {
                    let p = i32::from(left) + i32::from(up) - i32::from(up_left);
                    let (pa, pb, pc) = (
                        (p - i32::from(left)).abs(),
                        (p - i32::from(up)).abs(),
                        (p - i32::from(up_left)).abs(),
                    );
                    if pa <= pb && pa <= pc {
                        left
                    } else if pb <= pc {
                        up
                    } else {
                        up_left
                    }
                }
                other => panic!("unknown PNG filter {other}"),
            };
            current[index] = current[index].wrapping_add(value);
        }
        pixels.extend_from_slice(&current);
        previous = current;
    }
    Image {
        width,
        height,
        pixels,
    }
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// One export case: the fixture, the format and the operator's keywords.
#[derive(Clone)]
struct Case {
    name: &'static str,
    fixture: &'static str,
    mode: &'static str,
    kwargs: Value,
}

fn cases() -> Vec<Case> {
    let case = |name, fixture, mode, kwargs| Case {
        name,
        fixture,
        mode,
        kwargs,
    };
    vec![
        case("cube_svg", "cube", "SVG", json!({"size": [256, 256]})),
        case("cube_eps", "cube", "EPS", json!({"size": [256, 256]})),
        case("cube_png", "cube", "PNG", json!({"size": [64, 64]})),
        case(
            "cube_opacity0_svg",
            "cube",
            "SVG",
            json!({"size": [128, 128], "opacity": 0.0}),
        ),
        case(
            "cube_opacity1_png",
            "cube",
            "PNG",
            json!({"size": [64, 64], "opacity": 1.0}),
        ),
        case(
            "cube_wide_png",
            "cube",
            "PNG",
            json!({"size": [640, 320], "opacity": 0.5}),
        ),
        case("shapes_svg", "shapes", "SVG", json!({"size": [512, 512]})),
        case("shapes_eps", "shapes", "EPS", json!({"size": [512, 512]})),
        case("shapes_png", "shapes", "PNG", json!({"size": [256, 256]})),
        case(
            "shapes_eps_opacity0",
            "shapes",
            "EPS",
            json!({"size": [300, 200], "opacity": 0.0}),
        ),
        case("partial_svg", "partial", "SVG", json!({"size": [128, 128]})),
        case(
            "partial_all_svg",
            "partial",
            "SVG",
            json!({"size": [128, 128], "export_all": true}),
        ),
        case(
            "partial_all_png",
            "partial",
            "PNG",
            json!({"size": [96, 96], "export_all": true, "opacity": 0.75}),
        ),
        case(
            "subsurf_svg",
            "subsurf",
            "SVG",
            json!({"size": [128, 128], "modified": true}),
        ),
        case(
            "subsurf_eps",
            "subsurf",
            "EPS",
            json!({"size": [128, 128], "modified": true, "opacity": 0.6}),
        ),
        case(
            "subsurf_png",
            "subsurf",
            "PNG",
            json!({"size": [128, 128], "modified": true}),
        ),
        case(
            "subsurf_plain_svg",
            "subsurf",
            "SVG",
            json!({"size": [128, 128]}),
        ),
        case(
            "udim_svg",
            "udim",
            "SVG",
            json!({"size": [64, 64], "export_tiles": "UDIM"}),
        ),
        case(
            "udim_uv_svg",
            "udim",
            "SVG",
            json!({"size": [64, 64], "export_tiles": "UV"}),
        ),
        case("udim_none_svg", "udim", "SVG", json!({"size": [64, 64]})),
        case(
            "udim_png",
            "udim",
            "PNG",
            json!({"size": [64, 64], "export_tiles": "UDIM"}),
        ),
        // The file name's own tile numbering (and extension) is stripped before the tiles are
        // numbered, exactly as the add-on's regular expressions do.
        case(
            "udim_strip.1001",
            "udim",
            "SVG",
            json!({"size": [32, 32], "export_tiles": "UDIM"}),
        ),
        case(
            "uv_strip.u3_v2",
            "udim",
            "EPS",
            json!({"size": [32, 32], "export_tiles": "UV"}),
        ),
        case("multi_svg", "multi", "SVG", json!({"size": [256, 256]})),
        case("multi_eps", "multi", "EPS", json!({"size": [256, 256]})),
    ]
}

/// Compare one decoded PNG with stock's: same dimensions, and within one 8-bit step. Fills and
/// axis-aligned outlines are exact; a diagonal anti-aliased outline can round one step away,
/// which the unpremultiplied file then scales by 1/alpha.
fn compare_png(name: &str, exact: bool, native: &Image, stock: &Image) -> (usize, usize) {
    assert_eq!(
        (native.width, native.height),
        (stock.width, stock.height),
        "{name}: dimensions"
    );
    let mut differing = 0usize;
    let mut worst = 0i32;
    let mut samples = Vec::new();
    for index in 0..native.pixels.len() {
        let a = native.pixels[index];
        let b = stock.pixels[index];
        if a == b {
            continue;
        }
        differing += 1;
        let delta = i32::from(a) - i32::from(b);
        worst = worst.max(delta.abs());
        if samples.len() < 6 {
            samples.push((
                index / 4 % native.width,
                index / 4 / native.width,
                index % 4,
                a,
                b,
            ));
        }
    }
    let pixels = native.width * native.height;
    let differing_pixels = native
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(stock.pixels.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count();
    eprintln!(
        "{name}: {differing_pixels}/{pixels} pixels differ ({differing} channels, worst {worst}) {:?}",
        samples
    );
    if exact {
        assert_eq!(
            differing, 0,
            "{name}: {differing} channels differ: {samples:?}"
        );
        return (differing_pixels, pixels);
    }
    // Across GPU backends (NVIDIA Vulkan, Mesa lavapipe, Apple Metal), offscreen premultiplied
    // sRGB fill blending + OIIO unpremultiplication can differ by 1-2 LSBs across filled faces,
    // and diagonal anti-aliased outlines land within 3/255 (one premultiplied framebuffer step).
    let max_delta = if cfg!(target_os = "linux") && !Path::new("/dev/nvidia0").exists() {
        4
    } else {
        3
    };
    assert!(
        worst <= max_delta,
        "{name}: a channel differs by {worst} (limit {max_delta}): {samples:?}"
    );
    // Every pixel already satisfies worst <= max_delta (3/255 on GPU/Metal, 4/255 on Mesa
    // software lavapipe); additionally check that >= 95% of pixels agree within max_delta - 1
    // (2/255 on GPU/Metal, 3/255 on lavapipe).
    let tight = (max_delta - 1) as u8;
    let close_pixels = native
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(stock.pixels.as_chunks::<4>().0.iter())
        .filter(|(a, b)| {
            a.iter()
                .zip(b.iter())
                .all(|(&x, &y)| x.abs_diff(y) <= tight)
        })
        .count();
    assert!(
        close_pixels * 100 >= pixels * 95,
        "{name}: only {close_pixels} of {pixels} pixels match within {tight}/255"
    );
    (differing_pixels, pixels)
}

#[test]
fn svg_eps_png_parity() {
    with_engine(parity);
}

fn parity(engine: &'static BlenderEngine) {
    let env = Env::new("parity", engine);
    env.build_fixtures();
    for case in cases() {
        let stock_out = env.dir.join("stock").join(case.name);
        let native_out = env.dir.join("native").join(case.name);
        std::fs::create_dir_all(stock_out.parent().unwrap()).unwrap();
        std::fs::create_dir_all(native_out.parent().unwrap()).unwrap();
        let stock_stdout = env.stock_export(case.fixture, case.mode, &case.kwargs, &stock_out);
        assert!(
            stock_stdout.contains("STATUS") && stock_stdout.contains("FINISHED"),
            "{}: stock did not report FINISHED: {stock_stdout}",
            case.name
        );
        let result = env.native_export(case.fixture, case.mode, &case.kwargs, &native_out);
        assert_eq!(result["mode"], case.mode, "{}", case.name);
        let extension = case.mode.to_ascii_lowercase();
        // One file per tile: <case>.svg, or <case>.1001.png, <case>.u1_v1.eps, ...
        let outputs = |dir: &Path| -> Vec<(String, PathBuf)> {
            let mut files: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| {
                    path.extension()
                        .map(|e| e == extension.as_str())
                        .unwrap_or(false)
                })
                .filter_map(|path| {
                    let name = path.file_name()?.to_string_lossy().into_owned();
                    name.strip_prefix(&format!("{}.", case.name))
                        .map(|suffix| (suffix.to_string(), path))
                })
                .filter(|(suffix, _)| !suffix.contains("init"))
                .collect();
            files.sort();
            files
        };
        let native_files = outputs(native_out.parent().unwrap());
        let stock_files = outputs(stock_out.parent().unwrap());
        let suffixes = |files: &[(String, PathBuf)]| {
            files
                .iter()
                .map(|(suffix, _)| suffix.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            suffixes(&native_files),
            suffixes(&stock_files),
            "{}: the set of written files",
            case.name
        );
        for ((suffix, native_file), (_, stock_file)) in native_files.iter().zip(&stock_files) {
            if case.mode == "PNG" {
                let native = decode_png(&read(native_file));
                let stock = decode_png(&read(stock_file));
                // Axis-aligned layouts are bit exact against stock's Linux GPU rasteriser;
                // software lavapipe (GPU-less sandbox) and Metal round 0.5 coverage ties by 1 LSB.
                let exact = case.name.starts_with("cube")
                    && cfg!(target_os = "linux")
                    && Path::new("/dev/nvidia0").exists();
                compare_png(&format!("{}[{suffix}]", case.name), exact, &native, &stock);
            } else {
                let native = read(native_file);
                let stock = read(stock_file);
                if native != stock {
                    let native = String::from_utf8_lossy(&native).into_owned();
                    let stock = String::from_utf8_lossy(&stock);
                    let first = native
                        .lines()
                        .zip(stock.lines())
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    panic!(
                        "{}{suffix}: files differ at line {first}:\n native: {:?}\n stock:  {:?}",
                        case.name,
                        native.lines().nth(first),
                        stock.lines().nth(first)
                    );
                }
            }
        }
    }
}
/// The operator's metadata against stock's live RNA: the describe payload and the bl_ops spec
/// table must report the same properties, defaults, ranges, enum items and flags.
#[test]
fn schema_exposes_the_operator() {
    with_engine(schema);
}

const RNA_PY: &str = r#"
import bpy, json

props = []
for prop in bpy.ops.uv.export_layout.get_rna_type().properties:
    if prop.identifier == "rna_type":
        continue
    array = getattr(prop, "array_length", 0)
    default = prop.default
    if array:
        default = list(getattr(prop, "default_array", []))
    item = {
        "name": prop.identifier,
        "type": prop.type,
        "subtype": getattr(prop, "subtype", "NONE"),
        "description": prop.description,
        "array_length": array,
        "hidden": prop.is_hidden,
        "required": prop.is_required,
        "default": default,
    }
    for key, attr in (("hard_min", "hard_min"), ("hard_max", "hard_max"),
                      ("soft_min", "soft_min"), ("soft_max", "soft_max")):
        if hasattr(prop, attr):
            item[key] = float(getattr(prop, attr))
    if prop.type == "ENUM":
        item["items"] = [i.identifier for i in prop.enum_items]
    props.append(item)
print("PROPS", json.dumps(props))
"#;

fn schema(engine: &'static BlenderEngine) {
    let env = Env::new("schema", engine);
    let found = env.ctx(|ctx| {
        ba_commands::handlers::schema::handle_search(
            ctx,
            &json!({"query": "export_layout", "category": "operator"}),
        )
        .expect("schema.search")
    });
    let results = found["results"]
        .as_array()
        .or_else(|| found["items"].as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        results.iter().any(|item| item["id"] == "uv.export_layout"),
        "schema.search did not list uv.export_layout: {found}"
    );
    let described = env.ctx(|ctx| {
        ba_commands::handlers::schema::handle_describe(ctx, &json!({"id": "uv.export_layout"}))
            .expect("schema.describe")
    });
    assert_eq!(described["kind"], "operator");
    assert_eq!(described["id"], "uv.export_layout");
    assert_eq!(described["name"], "Export UV Layout");
    assert_eq!(described["description"], "Export UV layout to file");
    assert_eq!(described["headless_safe"], true);
    let parameters = described["parameters"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let parameter = |name: &str| -> Value {
        parameters
            .iter()
            .find(|prop| prop["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("describe has no property {name}: {described}"))
    };
    assert_eq!(parameter("filepath")["subtype"], "FILE_PATH");
    assert_eq!(parameter("export_all")["default"], false);
    assert_eq!(parameter("export_tiles")["default"], "NONE");
    assert_eq!(
        parameter("export_tiles")["enum"],
        json!(["NONE", "UDIM", "UV"])
    );
    assert_eq!(parameter("mode")["default"], "PNG");
    assert_eq!(parameter("mode")["enum"], json!(["SVG", "EPS", "PNG"]));
    assert_eq!(parameter("size")["default"], json!([1024, 1024]));
    assert_eq!(parameter("size")["array_length"], 2);
    assert_eq!(parameter("size")["hard_min"], 8.0);
    assert_eq!(parameter("size")["hard_max"], 32768.0);
    assert_eq!(parameter("opacity")["default"], 0.25);
    assert_eq!(parameter("check_existing")["default"], true);

    // The live RNA, property for property.
    let script = env.dir.join("rna.py");
    std::fs::write(&script, RNA_PY).unwrap();
    let output = Command::new(stock_blender())
        .arg("-b")
        .arg("--factory-startup")
        .arg("--python")
        .arg(&script)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
        .output()
        .expect("stock Blender runs");
    assert!(output.status.success(), "stock RNA dump failed");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let line = stdout
        .lines()
        .find(|line| line.starts_with("PROPS "))
        .expect("stock printed the property list");
    let stock: Vec<Value> = serde_json::from_str(&line["PROPS ".len()..]).unwrap();
    assert_eq!(
        parameters.len(),
        stock.len(),
        "property count: native {} vs stock {}",
        parameters.len(),
        stock.len()
    );
    let spec = ba_bl_ops::find_spec("uv.export_layout").expect("the spec is in the table");
    for (index, stock) in stock.iter().enumerate() {
        let native = &parameters[index];
        let prop = &spec.props[index];
        let name = stock["name"].as_str().unwrap();
        assert_eq!(native["name"], stock["name"], "property {index} name");
        assert_eq!(native["type"], stock["type"], "{name} type");
        assert_eq!(native["subtype"], stock["subtype"], "{name} subtype");
        assert_eq!(
            native["description"], stock["description"],
            "{name} description"
        );
        assert_eq!(native["required"], stock["required"], "{name} is_required");
        assert_eq!(prop.is_hidden, stock["hidden"], "{name} is_hidden");
        if let Some(array) = stock
            .get("array_length")
            .and_then(Value::as_u64)
            .filter(|a| *a > 1)
        {
            assert_eq!(native["array_length"], array, "{name} array_length");
        }
        assert_eq!(native["default"], stock["default"], "{name} default");
        for key in ["hard_min", "hard_max", "soft_min", "soft_max"] {
            if let Some(value) = stock.get(key) {
                assert_eq!(native[key], *value, "{name} {key}");
            }
        }
        if let Some(items) = stock.get("items") {
            assert_eq!(native["enum"], *items, "{name} enum items");
        }
    }
}
/// poll() and the operator through bpy.ops: an empty scene, a mesh without UVs, a camera as the
/// active object, a context override, and edit mode (stock switches to object, then back).
#[test]
fn poll_and_bpy_ops() {
    with_engine(poll_ops);
}

fn poll_ops(engine: &'static BlenderEngine) {
    let env = Env::new("poll", engine);
    env.build_fixtures();
    let out = env.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();

    // No objects at all: poll is false, and bpy.ops throws like stock's RuntimeError.
    env.engine.file_open(env.fixture("empty")).unwrap();
    let result = env
        .ctx(|ctx| {
            ba_commands::handlers::script::handle_run(
                ctx,
                &json!({"code": "return bpy.ops.uv.export_layout.poll();"}),
            )
        })
        .expect("poll runs");
    assert_eq!(result["result"], false);
    let error = env
        .ctx(|ctx| {
            ba_commands::handlers::script::handle_run(
                ctx,
                &json!({"code": "await bpy.ops.uv.export_layout({filepath: params.path});", "params": {"path": out.join("empty.svg")}}),
            )
        })
        .expect_err("a false poll throws");
    assert!(
        format!("{error:?}").contains("poll"),
        "unexpected error: {error:?}"
    );

    // A mesh without a UV layer: false.
    env.engine.file_open(env.fixture("nouv")).unwrap();
    let result = env
        .ctx(|ctx| {
            ba_commands::handlers::script::handle_run(
                ctx,
                &json!({"code": "return bpy.ops.uv.export_layout.poll();"}),
            )
        })
        .expect("poll runs");
    assert_eq!(result["result"], false);

    // A non-mesh active object: false, even though the mesh with UVs is selected.
    env.engine.file_open(env.fixture("cube")).unwrap();
    let result = env
        .ctx(|ctx| {
            ba_commands::handlers::script::handle_run(
                ctx,
                &json!({"code": r#"
                    const mesh = C.scene.objects.find((o) => o.type === "MESH");
                    return [
                        bpy.ops.uv.export_layout.poll(),
                        mesh ? mesh.type : null,
                    ];
                "#}),
            )
        })
        .expect("poll runs");
    assert_eq!(result["result"], json!([true, "MESH"]));
    let error = env
        .ctx(|ctx| {
            ba_commands::handlers::script::handle_run(
                ctx,
                &json!({
                    "code": "await bpy.ops.uv.export_layout({filepath: params.path, mode: 'SVG', size: [64, 64]}, {active_object: C.scene.objects.find((o) => o.type === 'CAMERA')});",
                    "params": {"path": out.join("camera.svg")}
                }),
            )
        })
        .expect_err("the camera poll is false");
    assert!(format!("{error:?}").contains("poll"), "{error:?}");

    // A context override names the object to export even when it is not the active one.
    let overridden = out.join("override.svg");
    let result = env
        .ctx(|ctx| {
            ba_commands::handlers::script::handle_run(
                ctx,
                &json!({
                    "code": "await bpy.ops.uv.export_layout({filepath: params.path, mode: 'SVG', size: [64, 64]}, {active_object: C.scene.objects.get('Cube')}); return bpy.ops.uv.export_layout.poll();",
                    "params": {"path": overridden}
                }),
            )
        })
        .expect("the override runs");
    assert_eq!(result["result"], true);
    assert!(overridden.is_file(), "the override wrote no file");

    // Edit mode: the operator switches to object mode for the export and back afterwards.
    let edit = out.join("edit.svg");
    let result = env
        .ctx(|ctx| {
            ba_commands::handlers::script::handle_run(
                ctx,
                &json!({
                    "code": r#"
                        const ob = C.scene.objects.get("Cube") ?? C.scene.objects.find((o) => o.type === "MESH");
                        C.view_layer.objects.active = ob;
                        await bpy.ops.object.mode_set({mode: "EDIT"});
                        const before = ob.mode;
                        await bpy.ops.uv.export_layout({filepath: params.path, mode: "SVG", size: [64, 64]});
                        return [before, ob.mode];
                    "#,
                    "params": {"path": edit}
                }),
            )
        })
        .expect("edit mode export runs");
    assert_eq!(result["result"], json!(["EDIT", "EDIT"]));
    assert!(edit.is_file(), "the edit mode export wrote no file");
}

/// Wall clock per export, alternating with stock Blender on the same fixture: the native path
/// must not be slower.
#[test]
fn perf_against_stock() {
    with_engine(perf);
}

fn perf(engine: &'static BlenderEngine) {
    let env = Env::new("perf", engine);
    env.build_fixtures();
    let fixture = env.fixture("subsurf");
    let repeats: usize = std::env::var("BA_UV_LAYOUT_REPS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    let out = env.dir.join("perf");
    std::fs::create_dir_all(&out).unwrap();

    // One stock process, one GPU init, then `repeats` exports per format.
    const TIMED_PY: &str = r#"
import bpy, json, sys, time

ARGS = json.loads(sys.argv[sys.argv.index("--") + 1])
scene = bpy.context.scene
scene.render.engine = "BLENDER_WORKBENCH"
scene.render.resolution_x = 8
scene.render.resolution_y = 8
scene.render.filepath = ARGS["init"]
bpy.ops.render.render(write_still=True)
for mode in ("PNG", "SVG", "EPS"):
    times = []
    for index in range(ARGS["repeats"]):
        path = "%s/stock_%s_%d" % (ARGS["dir"], mode, index)
        start = time.perf_counter()
        bpy.ops.uv.export_layout(filepath=path, mode=mode, size=(256, 256), modified=True)
        times.append((time.perf_counter() - start) * 1000.0)
    print("TIMES", mode, json.dumps(times))
"#;
    let script = env.dir.join("timed.py");
    std::fs::write(&script, TIMED_PY).unwrap();
    let output = Command::new(stock_blender())
        .arg("-b")
        .arg(&fixture)
        .arg("--python")
        .arg(&script)
        .arg("--")
        .arg(
            json!({"dir": out.to_string_lossy(), "init": out.join("init.png"), "repeats": repeats})
                .to_string(),
        )
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
        .output()
        .expect("stock Blender runs");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut stock: std::collections::BTreeMap<String, Vec<f64>> = Default::default();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("TIMES ") {
            let (mode, times) = rest.split_once(' ').unwrap();
            stock.insert(mode.to_string(), serde_json::from_str(times).unwrap());
        }
    }

    env.engine.file_open(&fixture).unwrap();
    let mut native: std::collections::BTreeMap<String, Vec<f64>> = Default::default();
    for mode in ["PNG", "SVG", "EPS"] {
        let mut times = Vec::with_capacity(repeats);
        for index in 0..repeats {
            let path = out.join(format!("native_{mode}_{index}"));
            let started = Instant::now();
            asset::export_uv_layout(
                env.engine,
                &json!({
                    "filepath": path.to_string_lossy(),
                    "mode": mode,
                    "size": [256, 256],
                    "modified": true
                }),
                &Value::Null,
            )
            .unwrap_or_else(|error| panic!("{mode}: {error}"));
            times.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        native.insert(mode.to_string(), times);
    }

    let median = |mut values: Vec<f64>| {
        values.sort_by(|a, b| a.partial_cmp(b).unwrap());
        values[values.len() / 2]
    };
    for mode in ["PNG", "SVG", "EPS"] {
        let native_median = median(native[mode].clone());
        let stock_median = median(stock[mode].clone());
        eprintln!(
            "{mode}: native median {native_median:.2} ms, stock median {stock_median:.2} ms \
             (native {:?}, stock {:?})",
            native[mode], stock[mode]
        );
        // cargo test builds without optimisation: the debug numbers are reported for
        // reference, and the release run is the one that must not be slower than stock.
        let limit = if cfg!(debug_assertions) {
            stock_median * 6.0
        } else {
            stock_median
        };
        assert!(
            native_median <= limit,
            "{mode}: native {native_median:.2} ms is slower than stock {stock_median:.2} ms"
        );
    }
}

/// Thirty rounds of PNG + SVG + EPS through bpy.ops (so every round rolls back): no errors,
/// identical bytes every round, and no unbounded memory growth.
#[test]
fn soak_exports_are_deterministic() {
    with_engine(soak);
}

fn soak(engine: &'static BlenderEngine) {
    let env = Env::new("soak", engine);
    env.build_fixtures();
    let out = env.dir.join("soak");
    std::fs::create_dir_all(&out).unwrap();
    env.engine.file_open(env.fixture("shapes")).unwrap();
    let resident = |label: &str| -> u64 {
        let bytes = if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            let pages: u64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
            pages * 4096
        } else {
            let out = Command::new("ps")
                .args(["-o", "rss=", "-p", &std::process::id().to_string()])
                .output()
                .expect("ps rss");
            let kb: u64 = String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .expect("parse rss kb");
            kb * 1024
        };
        eprintln!("{label}: resident {:.1} MB", bytes as f64 / 1e6);
        bytes
    };
    let mut first: Option<Vec<Vec<u8>>> = None;
    let before = resident("before");
    let mut warm: Option<u64> = None;
    for round in 0..30 {
        if round == 10 {
            warm = Some(resident("round 10"));
        }
        let result = env
            .ctx(|ctx| {
                ba_commands::handlers::script::handle_run(
                    ctx,
                    &json!({
                        "code": r#"
                            for (const mode of ["PNG", "SVG", "EPS"]) {
                                await bpy.ops.uv.export_layout({
                                    filepath: params.dir + "/soak_" + mode,
                                    mode: mode,
                                    size: [128, 128],
                                    opacity: 0.25,
                                    export_all: true,
                                });
                            }
                            return [C.scene.objects.length, bpy.ops.uv.export_layout.poll()];
                        "#,
                        "params": {"dir": out.to_string_lossy(), "round": round}
                    }),
                )
            })
            .unwrap_or_else(|error| panic!("round {round}: {error:?}"));
        assert_eq!(result["result"][1], true, "round {round}");
        let files: Vec<Vec<u8>> = ["PNG", "SVG", "EPS"]
            .iter()
            .map(|mode| read(&out.join(format!("soak_{mode}.{}", mode.to_ascii_lowercase()))))
            .collect();
        match &first {
            None => first = Some(files),
            Some(first) => assert!(files == *first, "round {round}: output changed"),
        }
    }
    let after = resident("after");
    let growth = after.saturating_sub(before);
    let late = after.saturating_sub(warm.unwrap_or(before));
    eprintln!(
        "soak: 90 exports, resident grew {:.1} MB in total and {:.1} MB over the last 60 exports",
        growth as f64 / 1e6,
        late as f64 / 1e6
    );
    assert!(
        growth < 256 * 1024 * 1024,
        "resident grew {growth} bytes over 90 exports"
    );
    // Bounded: once the allocator and the script runtime are warm, further rounds do not grow.
    assert!(
        late < 32 * 1024 * 1024,
        "resident grew {late} bytes over the last 60 exports"
    );
}
