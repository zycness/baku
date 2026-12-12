//! Exchange-format export ("asset.export"): geometry for another tool. .blend data comes in
//! through asset_library.rs (asset.load) and a .blend is written by session.save.
//!
//! glTF, GLB and FBX are written in Rust over shared scene extraction. Other formats
//! go through Blender operators via ba_asset_io_json, with their specific option names
//! mapped by exporter_options.

mod bvh;
mod fbx;
mod gltf;
mod scene;
pub mod svg;
pub mod uv_layout;

use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

const FORMATS: &str = "glb, gltf, usd, usdz, abc, obj, stl, fbx";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetFormat {
    Glb,
    Gltf,
    Usd,
    Usdz,
    Abc,
    Obj,
    Stl,
    Fbx,
}

impl AssetFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Glb => "glb",
            Self::Gltf => "gltf",
            Self::Usd => "usd",
            Self::Usdz => "usdz",
            Self::Abc => "abc",
            Self::Obj => "obj",
            Self::Stl => "stl",
            Self::Fbx => "fbx",
        }
    }

    fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "glb" => Some(Self::Glb),
            "gltf" => Some(Self::Gltf),
            "usd" | "usda" | "usdc" => Some(Self::Usd),
            "usdz" => Some(Self::Usdz),
            "abc" | "alembic" => Some(Self::Abc),
            "obj" | "wavefront" => Some(Self::Obj),
            "stl" => Some(Self::Stl),
            "fbx" => Some(Self::Fbx),
            _ => None,
        }
    }

    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "glb" => Some(Self::Glb),
            "gltf" => Some(Self::Gltf),
            "usd" | "usda" | "usdc" => Some(Self::Usd),
            "usdz" => Some(Self::Usdz),
            "abc" => Some(Self::Abc),
            "obj" => Some(Self::Obj),
            "stl" => Some(Self::Stl),
            "fbx" => Some(Self::Fbx),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Compression {
    None,
    Meshopt,
    Draco,
}

struct ExportRequest {
    path: String,
    format: AssetFormat,
    objects: Vec<String>,
    selected_only: bool,
    apply_modifiers: bool,
    /// None keeps the exporter's own default.
    export_animations: Option<bool>,
    frame_range: Option<(i64, i64)>,
    compression: Compression,
}

/// The exporter's own option names for asset.export's generic parameters. Selection is
/// on for selected_only and for an objects list (the shim selects exactly those objects
/// for the export and restores the selection). `scene_range` is the scene's frame range,
/// used where an exporter takes explicit frames.
fn exporter_options(
    request: &ExportRequest,
    scene_range: (i64, i64),
    frame_current: i64,
) -> Result<Map<String, Value>, CommandError> {
    let format = request.format;
    let selection = request.selected_only || !request.objects.is_empty();
    let animate = request.export_animations;
    let (start, end) = request.frame_range.unwrap_or(scene_range);
    let mut options = Map::new();
    let mut set = |key: &str, value: Value| {
        options.insert(key.to_string(), value);
    };
    let no_animation = || {
        invalid(
            format!("{} files hold no animation", format.name()),
            "Omit export_animations and frame_start/frame_end, or export to glb/gltf, fbx, usd, abc or obj.",
        )
    };
    let modifiers_always_applied = || {
        invalid(
            format!(
                "The {} exporter always writes modifier results",
                format.name()
            ),
            "Omit apply_modifiers, or export to glb/gltf, fbx, obj or stl to keep modifiers unapplied.",
        )
    };
    match format {
        AssetFormat::Obj => {
            set("export_selected_objects", json!(selection));
            set("apply_modifiers", json!(request.apply_modifiers));
            if let Some(animate) = animate {
                set("export_animation", json!(animate));
            }
            if animate == Some(true) {
                set("start_frame", json!(start));
                set("end_frame", json!(end));
            }
        }
        AssetFormat::Stl => {
            if animate == Some(true) {
                return Err(no_animation());
            }
            set("export_selected_objects", json!(selection));
            set("apply_modifiers", json!(request.apply_modifiers));
        }
        AssetFormat::Usd | AssetFormat::Usdz => {
            if !request.apply_modifiers {
                return Err(modifiers_always_applied());
            }
            set("selected_objects_only", json!(selection));
            if let Some(animate) = animate {
                set("export_animation", json!(animate));
            }
        }
        AssetFormat::Abc => {
            if !request.apply_modifiers {
                return Err(modifiers_always_applied());
            }
            set("selected", json!(selection));
            match animate {
                Some(false) => {
                    set("start", json!(frame_current));
                    set("end", json!(frame_current));
                }
                Some(true) => {
                    set("start", json!(start));
                    set("end", json!(end));
                }
                None => {}
            }
        }
        AssetFormat::Glb | AssetFormat::Gltf => unreachable!("native glTF export"),
        AssetFormat::Fbx => unreachable!("native FBX export"),
    }
    Ok(options)
}

/// frame_start/frame_end as a range: each defaults to the scene's when only the other is
/// given. None when neither is.
fn frame_range_param(
    params: &Value,
    scene_range: impl Fn() -> (i64, i64),
) -> Result<Option<(i64, i64)>, CommandError> {
    let read = |key: &str| match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or_else(|| {
            invalid(
                format!("'{key}' must be an integer frame"),
                "Example: {\"frame_start\": 1, \"frame_end\": 48}.",
            )
        }),
    };
    let (start, end) = (read("frame_start")?, read("frame_end")?);
    if start.is_none() && end.is_none() {
        return Ok(None);
    }
    let (scene_start, scene_end) = scene_range();
    let range = (start.unwrap_or(scene_start), end.unwrap_or(scene_end));
    if range.0 > range.1 {
        return Err(invalid(
            format!("frame_start {} is after frame_end {}", range.0, range.1),
            "Pass frame_start <= frame_end.",
        ));
    }
    Ok(Some(range))
}

fn invalid(message: impl Into<String>, hint: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(hint)
}

fn opt_string(params: &Value, key: &str) -> Result<Option<String>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| invalid(format!("'{}' must be a string", key), "Pass a JSON string.")),
    }
}

fn required_path(params: &Value) -> Result<(String, PathBuf), CommandError> {
    let Some(raw) = opt_string(params, "path")? else {
        return Err(invalid(
            "Missing required field 'path'",
            "Pass the absolute file path, e.g. {\"path\": \"/tmp/hero.glb\"}.",
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid(
            "'path' must not be empty",
            "Pass the absolute file path, e.g. {\"path\": \"/tmp/hero.glb\"}.",
        ));
    }
    // Already home-expanded by HandlerRegistry::dispatch.
    Ok((trimmed.to_string(), PathBuf::from(trimmed)))
}

fn bool_param(params: &Value, key: &str, default: bool) -> Result<bool, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| invalid(format!("'{}' must be a boolean", key), "Use true or false.")),
    }
}

fn string_list(params: &Value, keys: &[&str]) -> Result<Vec<String>, CommandError> {
    let mut key = None;
    let mut value = None;
    for candidate in keys {
        if let Some(found) = params.get(*candidate)
            && !found.is_null()
        {
            key = Some(*candidate);
            value = Some(found);
            break;
        }
    }
    let (Some(key), Some(value)) = (key, value) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid(
            format!("'{}' must be an array of object names", key),
            format!(
                "Pass '{}': [\"Hero\", \"Props\"] or omit it to use the whole scene.",
                key
            ),
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(invalid(
                format!("'{}' must contain only strings", key),
                "Object names must be exact Blender object names.",
            ));
        };
        if name.trim().is_empty() {
            return Err(invalid(
                format!("'{}' contains an empty name", key),
                "Use exact non-empty object names, or omit the filter.",
            ));
        }
        out.push(name.to_string());
    }
    Ok(out)
}

fn resolve_format(params: &Value, path: &Path) -> Result<AssetFormat, CommandError> {
    let requested = opt_string(params, "format")?.unwrap_or_else(|| "auto".to_string());
    if requested.eq_ignore_ascii_case("auto") {
        return AssetFormat::from_path(path).ok_or_else(|| {
            invalid(
                format!(
                    "Cannot determine asset format from '{}'",
                    path.display()
                ),
                format!(
                    "Supported formats: {}. Use a matching extension or pass format explicitly, e.g. \"obj\".",
                    FORMATS
                ),
            )
        });
    }
    if requested.eq_ignore_ascii_case("gltf")
        && AssetFormat::from_path(path) == Some(AssetFormat::Glb)
    {
        return Ok(AssetFormat::Glb);
    }
    AssetFormat::from_token(&requested).ok_or_else(|| {
        invalid(
            format!("Unsupported asset format '{}'", requested),
            format!("Supported formats: {}.", FORMATS),
        )
    })
}

fn scene_object_names(engine: &blender_sys::BlenderEngine) -> Vec<String> {
    engine
        .scene_inspect_json()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| {
            doc.get("objects").and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn ensure_export_parent(path: &Path) -> Result<(), CommandError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!(
                    "Could not create output directory '{}': {}",
                    parent.display(),
                    e
                ),
            )
            .with_hint(
                "Check that the destination is writable, or export to an existing directory.",
            )
        })?;
    }
    Ok(())
}

// Every operator-backed format exports in C through one `ba_asset_io_json("export", ...)`
// call; .blend export already uses the existing ba_file_save C primitive in handle_export.
fn export_asset_via_blender(
    engine: &BlenderEngine,
    request: &ExportRequest,
) -> Result<Value, CommandError> {
    let scene_range = (
        super::bake::scene_frame(engine, "scene.frame_start", 1),
        super::bake::scene_frame(engine, "scene.frame_end", 250),
    );
    let frame_current = super::bake::scene_frame(engine, "scene.frame_current", scene_range.0);
    let options = exporter_options(request, scene_range, frame_current)?;
    let payload = json!({
        "path": request.path,
        "format": request.format.name(),
        "objects": request.objects,
        "options": options,
    });
    // Exporters without explicit frames (USD) export the scene range.
    let raw = match request.frame_range {
        Some((start, end)) => super::bake::with_scene_range(engine, start, end, || {
            engine.asset_io_json("export", &payload.to_string())
        })?,
        None => engine.asset_io_json("export", &payload.to_string()),
    }
    .map_err(map_shim_err)?;
    let mut val: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid ba_asset_io_json output: {e}"),
        )
    })?;
    let exported_list = if !request.objects.is_empty() {
        json!(request.objects)
    } else if request.selected_only {
        val.get("selected_objects")
            .cloned()
            .unwrap_or_else(|| json!([]))
    } else {
        json!(scene_object_names(engine))
    };
    if let Some(obj) = val.as_object_mut() {
        obj.remove("imported_objects");
        obj.remove("selected_objects");
        obj.insert("objects".to_string(), exported_list);
    }
    Ok(val)
}

/// asset.export - export the current scene or selected objects to a 3D asset.
pub fn handle_export(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let (path_text, path) = required_path(params)?;
    if path.is_dir() {
        return Err(invalid(
            format!("Asset export path is a directory: '{}'", path.display()),
            "Pass a file path including a supported extension, e.g. /tmp/hero.glb.",
        ));
    }
    let format = resolve_format(params, &path)?;
    let objects = string_list(params, &["objects"])?;
    let apply_modifiers = bool_param(params, "apply_modifiers", true)?;
    let selected_only = bool_param(params, "selected_only", false)?;
    let export_animations = match params.get("export_animations") {
        None | Some(Value::Null) => None,
        Some(_) => Some(bool_param(params, "export_animations", true)?),
    };
    let frame_range = frame_range_param(params, || {
        (
            super::bake::scene_frame(ctx.engine, "scene.frame_start", 1),
            super::bake::scene_frame(ctx.engine, "scene.frame_end", 250),
        )
    })?;
    if !objects.is_empty() && selected_only {
        return Err(invalid(
            "Pass either objects or selected_only, not both",
            "objects exports exactly the listed objects; selected_only exports the current selection.",
        ));
    }
    // A frame range asks for animation.
    if frame_range.is_some() && export_animations == Some(false) {
        return Err(invalid(
            "frame_start/frame_end need export_animations",
            "Omit export_animations (a frame range turns it on) or drop the frame range for a static export.",
        ));
    }
    let export_animations = export_animations.or(frame_range.map(|_| true));
    ensure_export_parent(&path)?;

    if !objects.is_empty() {
        let available = scene_object_names(ctx.engine);
        let missing: Vec<&String> = objects
            .iter()
            .filter(|name| !available.iter().any(|existing| existing == *name))
            .collect();
        if !missing.is_empty() {
            return Err(CommandError::new(
                ErrorCode::NotFound,
                format!(
                    "Objects not found: {}",
                    missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                ),
            )
            .with_hint("Use scene.inspect to list exact object names, or omit 'objects' to export the whole scene.")
            .with_details(json!({"missing": missing, "available_count": available.len()})));
        }
    }

    let compression = match opt_string(params, "gltf_compression")?.as_deref() {
        None | Some("none") => Compression::None,
        Some("meshopt") => Compression::Meshopt,
        Some("draco") => Compression::Draco,
        Some(_) => {
            return Err(invalid(
                "Invalid gltf_compression",
                "Use none, meshopt or draco.",
            ));
        }
    };
    if compression != Compression::None && !matches!(format, AssetFormat::Glb | AssetFormat::Gltf) {
        return Err(invalid(
            "gltf_compression needs a glTF file",
            "Export to .glb or .gltf, or omit gltf_compression.",
        ));
    }
    let request = ExportRequest {
        path: path_text,
        format,
        objects,
        selected_only,
        apply_modifiers,
        export_animations,
        frame_range,
        compression,
    };
    let mut result = match format {
        AssetFormat::Glb | AssetFormat::Gltf => gltf::export(
            ctx.engine,
            &request,
            &json!({"export_cameras":true,"export_lights":true,"export_tangents":true}),
        )
        .map_err(|e| {
            CommandError::new(ErrorCode::BlenderError, format!("glTF export failed: {e}"))
        })?,
        AssetFormat::Fbx => fbx::export(ctx.engine, &request).map_err(|e| {
            CommandError::new(ErrorCode::BlenderError, format!("FBX export failed: {e}"))
        })?,
        _ => export_asset_via_blender(ctx.engine, &request)?,
    };
    if let Some(obj) = result.as_object_mut() {
        obj.insert("path".to_string(), json!(request.path));
        obj.insert("format".to_string(), json!(format.name()));
        obj.insert("apply_modifiers".to_string(), json!(apply_modifiers));
        obj.insert(
            "elapsed_ms".to_string(),
            json!((started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0),
        );
    }
    Ok(result)
}

/// Native implementation of Blender's import_anim.bvh keyword interface.
pub fn import_bvh(engine: &BlenderEngine, options: &Value) -> Result<Value, String> {
    bvh::import::load(engine, options)
}

/// Native implementation of Blender's export_anim.bvh keyword interface. `active` is a
/// context_override's object name, otherwise the context's active object is exported.
pub fn export_bvh(
    engine: &BlenderEngine,
    options: &Value,
    active: Option<&str>,
) -> Result<Value, String> {
    bvh::export::save(engine, options, active)
}

/// export_anim.bvh's poll(): the active object (or the override's) is an armature.
pub fn bvh_export_poll(engine: &BlenderEngine, active: Option<&str>) -> Result<bool, String> {
    bvh::export::poll(engine, active)
}

/// Native implementation of Blender's export_scene.gltf keyword interface.
pub fn export_gltf(engine: &BlenderEngine, options: &Value) -> Result<Value, String> {
    let path = options["filepath"]
        .as_str()
        .ok_or("missing glTF filepath")?;
    let flag = |key: &str| {
        options[key]
            .as_bool()
            .or_else(|| options[key].as_i64().map(|i| i != 0))
            .unwrap_or(false)
    };
    let range = flag("export_frame_range").then(|| {
        (
            super::bake::scene_frame(engine, "scene.frame_start", 1),
            super::bake::scene_frame(engine, "scene.frame_end", 250),
        )
    });
    let request = ExportRequest {
        path: path.to_string(),
        format: if options["export_format"] == "GLTF_SEPARATE" {
            AssetFormat::Gltf
        } else {
            AssetFormat::Glb
        },
        objects: vec![],
        selected_only: flag("use_selection"),
        apply_modifiers: flag("export_apply"),
        export_animations: options
            .get("export_animations")
            .map(|_| flag("export_animations")),
        frame_range: range,
        compression: if flag("export_draco_mesh_compression_enable") {
            Compression::Draco
        } else if flag("export_meshopt_compression_enable") {
            Compression::Meshopt
        } else {
            Compression::None
        },
    };
    gltf::export(engine, &request, options)
}

/// Native implementation of the io_mesh_uv_layout add-on's uv.export_layout operator: the same
/// keyword arguments, the same context (active and selected objects, with context_override).
pub fn export_uv_layout(
    engine: &BlenderEngine,
    options: &Value,
    override_value: &Value,
) -> Result<Value, String> {
    uv_layout::export(engine, options, override_value)
}

/// uv.export_layout.poll(): the context's active object is a mesh that has a UV layer.
pub fn poll_uv_layout(override_value: &Value) -> Result<bool, String> {
    uv_layout::poll(override_value)
}

/// Import glTF 2.0 through the same native reader used by the Blender-style operator.
pub fn handle_import(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let start = Instant::now();
    let (_, path) = required_path(params)?;
    if !matches!(
        AssetFormat::from_path(&path),
        Some(AssetFormat::Gltf | AssetFormat::Glb)
    ) {
        return Err(invalid(
            "asset.import reads .glb and .gltf files",
            "Use asset.load with datablocks for .blend libraries.",
        ));
    }
    if !path.is_file() {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("glTF file not found: {}", path.display()),
        ));
    }
    bool_param(params, "import_point_as_pointcloud", false)?;
    bool_param(params, "import_merge_material_slots", true)?;
    let mut result = import_gltf(ctx.engine, &path, params).map_err(|message| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("glTF import failed: {message}"),
        )
    })?;
    result["elapsed_ms"] = json!(start.elapsed().as_secs_f64() * 1000.);
    Ok(result)
}

pub fn import_gltf(engine: &BlenderEngine, path: &Path, options: &Value) -> Result<Value, String> {
    gltf::import::load(engine, path, options)
}

/// Import SVG as curves through the native port of Blender's `io_curve_svg` add-on.
pub fn import_svg_operator(
    engine: &BlenderEngine,
    options: &Value,
) -> Result<svg::Outcome, String> {
    svg::import_operator(engine, options)
}
pub fn register(reg: &mut HandlerRegistry) {
    reg.register("asset.export", handle_export);
    reg.register("asset.import", handle_import);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(format: AssetFormat) -> ExportRequest {
        ExportRequest {
            path: "/tmp/x".into(),
            format,
            objects: Vec::new(),
            selected_only: false,
            apply_modifiers: true,
            export_animations: None,
            frame_range: None,
            compression: Compression::None,
        }
    }

    fn options(request: &ExportRequest) -> Value {
        Value::Object(exporter_options(request, (1, 250), 7).unwrap())
    }

    #[test]
    fn generic_parameters_map_to_each_exporters_options() {
        // Omitted export_animations keeps the exporter's default.
        assert_eq!(
            options(&request(AssetFormat::Usd)),
            json!({"selected_objects_only": false})
        );
        let mut abc = request(AssetFormat::Abc);
        abc.export_animations = Some(false);
        assert_eq!(
            options(&abc),
            json!({"selected": false, "start": 7, "end": 7})
        );
        abc.export_animations = Some(true);
        abc.frame_range = Some((3, 9));
        assert_eq!(
            options(&abc),
            json!({"selected": false, "start": 3, "end": 9})
        );
        let mut obj = request(AssetFormat::Obj);
        obj.export_animations = Some(true);
        assert_eq!(
            options(&obj),
            json!({"export_selected_objects": false, "apply_modifiers": true, "export_animation": true, "start_frame": 1, "end_frame": 250})
        );
    }

    #[test]
    fn unsupported_combinations_are_rejected() {
        let mut stl = request(AssetFormat::Stl);
        stl.export_animations = Some(true);
        let error = exporter_options(&stl, (1, 250), 1).unwrap_err();
        assert!(
            error.message.contains("hold no animation"),
            "{}",
            error.message
        );
        for format in [AssetFormat::Usd, AssetFormat::Abc] {
            let mut r = request(format);
            r.apply_modifiers = false;
            let error = exporter_options(&r, (1, 250), 1).unwrap_err();
            assert!(error.message.contains("always writes modifier results"));
        }
    }

    #[test]
    fn frame_range_defaults_the_missing_end_to_the_scene() {
        let scene = || (1, 250);
        assert_eq!(frame_range_param(&json!({}), scene).unwrap(), None);
        assert_eq!(
            frame_range_param(&json!({"frame_end": 24}), scene).unwrap(),
            Some((1, 24))
        );
        assert_eq!(
            frame_range_param(&json!({"frame_start": 100}), scene).unwrap(),
            Some((100, 250))
        );
        assert!(frame_range_param(&json!({"frame_start": 9, "frame_end": 3}), scene).is_err());
    }
}
