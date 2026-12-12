//! Library .blend handlers ("asset.library", "asset.load", "asset.catalog").
//!
//! asset.library and asset.load go through the shim's ba_library_json, Blender's own
//! link/append API (what bpy.data.libraries.load uses). asset.load checks every requested
//! name against the library's index first, so a missing name fails before anything is loaded.
//! Asset catalogs live in a blender_assets.cats.txt file next to the library and have no
//! Blender API, so asset.catalog reads and writes that file here.

use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Blender's name for the catalog definition file of a library.
const CATALOG_FILE: &str = "blender_assets.cats.txt";

fn invalid(message: impl Into<String>, hint: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(hint)
}

fn elapsed_ms(started: Instant) -> Value {
    json!((started.elapsed().as_secs_f64() * 1_000_000.0).round() / 1000.0)
}

/// The 'path' parameter as a trimmed string and a path.
fn path_param(params: &Value) -> Result<(String, PathBuf), CommandError> {
    let raw = params
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            invalid(
                "Missing required field 'path'",
                "Pass the library's path, e.g. {\"path\": \"/assets/characters.blend\"}.",
            )
        })?;
    Ok((raw.to_string(), PathBuf::from(raw)))
}

/// An existing library .blend file at 'path'.
fn library_path(params: &Value) -> Result<(String, PathBuf), CommandError> {
    let (text, path) = path_param(params)?;
    let metadata = std::fs::metadata(&path).map_err(|e| {
        CommandError::new(
            ErrorCode::NotFound,
            format!("Library file not found: '{}' ({e})", path.display()),
        )
        .with_hint("Check the path; it must be an existing .blend file.")
    })?;
    if !metadata.is_file() {
        return Err(invalid(
            format!("Library path is not a file: '{}'", path.display()),
            "Pass the .blend file's path, not a directory.",
        ));
    }
    Ok((text, path))
}

fn string_array(params: &Value, key: &str) -> Result<Vec<String>, CommandError> {
    match params.get(key).filter(|value| !value.is_null()) {
        Some(value) => names(key, value),
        None => Ok(Vec::new()),
    }
}

/// The non-empty names of an array parameter.
fn names(key: &str, value: &Value) -> Result<Vec<String>, CommandError> {
    let items = value.as_array().ok_or_else(|| {
        invalid(
            format!("'{key}' must be an array of strings"),
            "Pass a JSON array.",
        )
    })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let name = item
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                invalid(
                    format!("'{key}' must contain only non-empty strings"),
                    "Each entry is an exact name.",
                )
            })?;
        out.push(name.to_string());
    }
    Ok(out)
}

fn library_json(
    ctx: &CommandContext<'_>,
    op: &str,
    payload: &Value,
) -> Result<Value, CommandError> {
    let raw = ctx
        .engine
        .library_json(op, &payload.to_string())
        .map_err(map_shim_err)?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid ba_library_json output: {e}"),
        )
    })
}

/// asset.library - what another .blend contains, read from its index.
pub fn handle_library(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let (path, library) = library_path(params)?;
    let payload = json!({
        "path": path,
        "assets_only": params.get("assets_only").and_then(Value::as_bool).unwrap_or(false),
        "types": string_array(params, "types")?,
    });
    let mut result = library_json(ctx, "list", &payload)?;
    add_catalogs(&library, &mut result);
    if let Some(object) = result.as_object_mut() {
        object.insert("elapsed_ms".to_string(), elapsed_ms(started));
    }
    Ok(result)
}

/// The library's catalogs, and the catalog path of each asset: a .blend stores only the
/// catalog's UUID (and its simple name when an asset browser wrote it), so both come from
/// the library's catalog file.
fn add_catalogs(library: &Path, listing: &mut Value) {
    let catalogs = std::fs::read_to_string(catalog_file(library))
        .map(|text| parse_catalogs(&text))
        .unwrap_or_default();
    for asset in listing
        .get_mut("assets")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let Some(found) = asset
            .get("catalog_id")
            .and_then(Value::as_str)
            .and_then(|id| catalogs.iter().find(|catalog| catalog.id == id))
        else {
            continue;
        };
        let path = json!(found.path.clone());
        if let Some(object) = asset.as_object_mut() {
            object.insert("catalog".to_string(), path);
        }
    }
    if let Some(object) = listing.as_object_mut() {
        object.insert("catalogs".to_string(), catalog_values(&catalogs));
    }
}

/// Catalogs as the result schema lists them.
fn catalog_values(catalogs: &[Catalog]) -> Value {
    json!(
        catalogs
            .iter()
            .map(|catalog| json!({
                "id": catalog.id,
                "path": catalog.path,
                "simple_name": catalog.simple_name,
            }))
            .collect::<Vec<_>>()
    )
}

/// The names the library offers for each requested bpy.data collection.
fn available(
    ctx: &CommandContext<'_>,
    path: &str,
    assets_only: bool,
    types: &[String],
) -> Result<BTreeMap<String, Vec<String>>, CommandError> {
    let payload = json!({"path": path, "assets_only": assets_only, "types": types});
    let listing = library_json(ctx, "list", &payload)?;
    let mut out = BTreeMap::new();
    if let Some(blocks) = listing.get("datablocks").and_then(Value::as_object) {
        for (plural, names) in blocks {
            out.insert(
                plural.clone(),
                names
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            );
        }
    }
    Ok(out)
}

/// asset.load - append or link named data-blocks from a library .blend.
pub fn handle_load(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let (path, _) = library_path(params)?;
    let link = params.get("link").and_then(Value::as_bool).unwrap_or(false);
    let make_override = params
        .get("override")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let assets_only = params
        .get("assets_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if make_override && !link {
        return Err(invalid(
            "override needs link: an appended data-block is local already",
            "Pass link: true with override: true, or drop override to append an editable copy.",
        ));
    }
    let requested: Map<String, Value> = params
        .get("datablocks")
        .and_then(Value::as_object)
        .cloned()
        .filter(|blocks| !blocks.is_empty())
        .ok_or_else(|| {
            invalid(
                "Missing required field 'datablocks'",
                "Name what to load per bpy.data collection, e.g. {\"datablocks\": {\"collections\": [\"Hero\"]}}; asset.library lists a library's data-blocks.",
            )
        })?;
    let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (plural, listed) in &requested {
        let names = names(&format!("datablocks.{plural}"), listed)?;
        if names.is_empty() {
            return Err(invalid(
                format!("datablocks.{plural} is empty"),
                "Leave the type out, or name at least one data-block.",
            ));
        }
        wanted.insert(plural.clone(), names);
    }

    // Every name is checked against the library's index first, so a missing one fails before
    // anything is loaded.
    let types: Vec<String> = wanted.keys().cloned().collect();
    let offered = available(ctx, &path, assets_only, &types)?;
    let mut missing = Vec::new();
    for (plural, names) in &wanted {
        let have = offered.get(plural);
        for name in names {
            if !have.is_some_and(|have| have.iter().any(|other| other == name)) {
                missing.push(format!("{plural}: '{name}'"));
            }
        }
    }
    if !missing.is_empty() {
        let hint = if assets_only {
            format!(
                "With assets_only only data-blocks marked as assets are loadable. 'ba asset.library --path {path} --assets_only true' lists them."
            )
        } else {
            format!("'ba asset.library --path {path}' lists what the library contains.")
        };
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Library '{path}' has no {}", missing.join(", ")),
        )
        .with_hint(hint));
    }

    let payload = json!({
        "path": path,
        "link": link,
        "override": make_override,
        "relative": params.get("relative").and_then(Value::as_bool).unwrap_or(false),
        "assets_only": assets_only,
        "reuse_local": params.get("reuse_local").and_then(Value::as_bool).unwrap_or(false),
        "datablocks": wanted,
    });
    let mut result = library_json(ctx, "load", &payload)?;
    let still_missing: Vec<String> = result
        .get("missing")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let kind = entry.get("type").and_then(Value::as_str)?;
            let name = entry.get("name").and_then(Value::as_str)?;
            Some(format!("{kind}: '{name}'"))
        })
        .collect();
    if !still_missing.is_empty() {
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!(
                "Blender did not load {} from '{path}' although the library lists them",
                still_missing.join(", ")
            ),
        )
        .with_hint("Check the library file for broken or missing dependencies."));
    }
    if let Some(object) = result.as_object_mut() {
        object.remove("missing");
        object.remove("missing_count");
        // Loaded data is in the file; what no scene references would not render, and the
        // field is there only when that is the case.
        if object
            .get("not_in_scene")
            .and_then(Value::as_array)
            .is_some_and(|entries| entries.is_empty())
        {
            object.remove("not_in_scene");
        }
        object.insert("elapsed_ms".to_string(), elapsed_ms(started));
    }
    Ok(result)
}

/// One catalog of a library's catalog definition file.
#[derive(Clone)]
struct Catalog {
    id: String,
    path: String,
    simple_name: String,
}

/// Blender's simple name for a catalog path: the path with '-' for '/', within MAX_NAME.
fn simple_name_for(path: &str) -> String {
    path.replace('/', "-").chars().take(63).collect()
}

/// A random UUID (version 4), as asset catalog ids are.
fn random_uuid() -> Result<String, CommandError> {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Cannot read random bytes for a catalog id: {e}"),
        )
    })?;
    // Version 4, variant 1, as BLI_uuid_generate_random writes them.
    buf[6] = (buf[6] & 0x0f) | 0x40;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (index, byte) in buf.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// The catalog definition file next to a library .blend, or in a directory.
fn catalog_file(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join(CATALOG_FILE)
    } else if path.file_name() == Some(std::ffi::OsStr::new(CATALOG_FILE)) {
        path.to_path_buf()
    } else {
        path.parent()
            .unwrap_or_else(|| Path::new("."))
            .join(CATALOG_FILE)
    }
}

fn parse_catalogs(text: &str) -> Vec<Catalog> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("VERSION") {
            continue;
        }
        let mut parts = line.splitn(3, ':');
        let (Some(id), Some(path)) = (parts.next(), parts.next()) else {
            continue;
        };
        if id.len() != 36 || path.is_empty() {
            continue;
        }
        out.push(Catalog {
            id: id.to_string(),
            path: path.to_string(),
            simple_name: parts
                .next()
                .map(str::to_string)
                .unwrap_or_else(|| simple_name_for(path)),
        });
    }
    out
}

/// The header Blender writes when it creates a catalog definition file.
fn catalog_header() -> String {
    String::from(
        "# This is an Asset Catalog Definition file for Blender.\n\
         #\n\
         # Empty lines and lines starting with `#` will be ignored.\n\
         # The first non-ignored line should be the version indicator.\n\
         # Other lines are of the format \"UUID:catalog/path/for/assets:simple catalog name\"\n\
         \n\
         VERSION 1\n\
         \n",
    )
}

/// Append new catalogs to the file's existing text, which stays byte for byte as it was.
fn append_catalogs(file: &Path, existing: &str, added: &[Catalog]) -> Result<(), CommandError> {
    let mut text = if existing.is_empty() {
        catalog_header()
    } else {
        let mut text = existing.to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text
    };
    for catalog in added {
        let _ = writeln!(
            text,
            "{}:{}:{}",
            catalog.id, catalog.path, catalog.simple_name
        );
    }
    std::fs::write(file, text).map_err(|e| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Cannot write '{}': {e}", file.display()),
        )
        .with_hint("The library's directory must exist and be writable.")
    })
}

/// asset.catalog - read, and with create extend, a library's asset catalogs.
pub fn handle_catalog(
    _ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let (_, path) = path_param(params)?;
    let file = catalog_file(&path);
    let existed = file.is_file();
    let text = if existed {
        std::fs::read_to_string(&file).map_err(|e| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("Cannot read '{}': {e}", file.display()),
            )
        })?
    } else {
        String::new()
    };
    let mut catalogs = parse_catalogs(&text);

    // A catalog path already in the file keeps its UUID: assigning the same path twice must
    // give both assets the same catalog.
    let mut added = Vec::new();
    let mut created = Vec::new();
    for wanted in string_array(params, "create")? {
        let wanted = wanted.trim_matches('/').to_string();
        if wanted.is_empty() {
            return Err(invalid(
                "'create' contains an empty catalog path",
                "Use '/'-separated paths, e.g. \"character/hero\".",
            ));
        }
        if catalogs.iter().any(|catalog| catalog.path == wanted) {
            continue;
        }
        let catalog = Catalog {
            id: random_uuid()?,
            simple_name: simple_name_for(&wanted),
            path: wanted.clone(),
        };
        catalogs.push(catalog.clone());
        added.push(catalog);
        created.push(wanted);
    }
    if !added.is_empty() {
        if let Some(parent) = file.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            return Err(CommandError::new(
                ErrorCode::NotFound,
                format!("Directory not found: '{}'", parent.display()),
            )
            .with_hint("Pass the path of an existing library .blend or its directory."));
        }
        append_catalogs(&file, &text, &added)?;
    }

    Ok(json!({
        "file": file.display().to_string(),
        "exists": existed,
        "catalogs": catalog_values(&catalogs),
        "created": created,
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("asset.library", handle_library);
    reg.register("asset.load", handle_load);
    reg.register("asset.catalog", handle_catalog);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_has_the_shape_blender_writes() {
        let id = random_uuid().expect("random bytes");
        assert_eq!(id.len(), 36);
        assert_eq!(
            id.chars().filter(|c| *c == '-').count(),
            4,
            "four dashes: {id}"
        );
        assert_eq!(&id[14..15], "4", "version 4: {id}");
        assert_ne!(id, random_uuid().expect("random bytes"), "ids differ");
    }

    #[test]
    fn catalog_lines_round_trip_through_the_file_format() {
        let text = "# comment\n\nVERSION 1\n\n\
                    7f3b5c21-11aa-4e31-9b00-5d2c9a0e1f10:character/hero:character-hero\n\
                    not-a-catalog-line\n";
        let catalogs = parse_catalogs(text);
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0].path, "character/hero");
        assert_eq!(catalogs[0].simple_name, "character-hero");
        let dir = std::env::temp_dir().join(format!("ba-cats-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join(CATALOG_FILE);
        append_catalogs(&file, "", &catalogs).expect("write");
        let written = std::fs::read_to_string(&file).expect("read");
        let again = parse_catalogs(&written);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].id, catalogs[0].id);
        assert_eq!(again[0].path, catalogs[0].path);
        assert!(written.contains("VERSION 1"), "version header: {written}");

        // A second catalog is appended: the bytes before it stay as they were.
        let added = Catalog {
            id: "11111111-2222-4333-8444-555555555555".into(),
            path: "prop/crate".into(),
            simple_name: "prop-crate".into(),
        };
        append_catalogs(&file, &written, std::slice::from_ref(&added)).expect("append");
        let grown = std::fs::read_to_string(&file).expect("read");
        assert_eq!(&grown[..written.len()], written, "earlier bytes kept");
        assert_eq!(parse_catalogs(&grown).len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_catalog_file_sits_next_to_the_library() {
        assert_eq!(
            catalog_file(Path::new("/assets/characters.blend")),
            PathBuf::from("/assets/blender_assets.cats.txt")
        );
        assert_eq!(
            catalog_file(Path::new("/assets/blender_assets.cats.txt")),
            PathBuf::from("/assets/blender_assets.cats.txt")
        );
    }

    #[test]
    fn a_catalog_path_becomes_a_simple_name() {
        assert_eq!(simple_name_for("character/hero"), "character-hero");
        assert_eq!(simple_name_for(&"a/".repeat(64)).len(), 63);
    }
}
