//! Checkpoint of a parked logical session: one exact .blend copy plus the session state a fresh
//! worker cannot rebuild from the file alone (filepath, dirty flag, frame, active scene and view
//! layer, object count, content digest and the snapshot index).
//!
//! [`save`] writes the live scene with [`BlenderEngine::file_save_exact`], never `session.save`:
//! the exact writer runs no pre-save steps, drops no zero-user datablock and leaves the session's
//! filepath and dirty flag alone. [`restore`] loads that copy with
//! `BlenderEngine::file_open_copy` (a recovery read: it never runs a script and keeps the recorded
//! filepath), then puts the session state back. Nothing here executes a script or resurrects a
//! pointer from the parked process; every value is data from the file or the metadata.
//!
//! Integrity is layered. The supervisor hashes every file of a checkpoint on wake, so [`restore`]
//! verifies the content digest against a fresh exact save of the *loaded* scene. The scene
//! identity (inspect report, object list, active view layer) is read through the RNA shim; a part
//! that cannot be read fails the park or the restore instead of being recorded as absent.
//!
//! Storage is the caller's: `dir` is a new checkpoint epoch directory of the logical session. The
//! supervisor publishes the returned metadata as the manifest once the files are committed and
//! keeps admission closed until this process exits, so a failed save leaves an unreferenced
//! staging dir to discard.

use crate::SessionState;
use ba_supervisor::durable::{now_secs, sync_dir};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::fs::File;
use std::path::Path;
use std::time::Instant;

/// The exact-scene copy inside the checkpoint dir. `meta["scene_file"]` may name another plain
/// file there, never a path.
const SCENE_FILE: &str = "scene.blend";

/// Version of the metadata [`save`] returns and [`restore`] reads.
const FORMAT: u64 = 1;

/// What a scene reports about itself, read once before the save and once after the restore.
#[derive(Debug)]
struct Identity {
    scene: String,
    frame: i64,
    objects: i64,
    /// bpy.data.filepath: empty for a scene that was never opened from or saved to a file.
    filepath: String,
    /// The headless active view layer (the first of scene.view_layers). Always recorded: a park
    /// refuses a scene whose view layer cannot be read, so a restore never loads another silently.
    view_layer: Option<String>,
    /// Camera object names, so the recorded digest is the one session.info reports.
    cameras: Vec<String>,
}

// ---------------------------------------------------------------------------
// Park
// ---------------------------------------------------------------------------

/// Write a checkpoint of the live scene into `dir` and return its metadata.
///
/// The pending depsgraph evaluation is flushed first (it writes animated values back into the
/// originals, so an unflushed scene is not the scene the user sees). Eligibility is checked next:
/// a scene that does not round-trip must be pinned, not parked (the resident quota is the
/// supervisor's, not this module's).
/// On success the directory holds scene.blend (owner-only, flushed, renamed into place) and the
/// session's snapshots, and the returned metadata records everything the fresh worker must verify.
/// On any error the staging file is removed and no manifest is returned; the caller keeps
/// admission closed, discards the staging dir, pins the session and reports the reason.
pub fn save(dir: &Path, engine: &BlenderEngine, state: &mut SessionState) -> Result<Value, String> {
    let tmp = dir.join(format!(".{SCENE_FILE}.{}.tmp", std::process::id()));
    let out = save_into(&tmp, dir, engine, state);
    if out.is_err() {
        // A failed park commits nothing: the staging file is ours to remove.
        let _ = std::fs::remove_file(&tmp);
    }
    out
}

fn save_into(
    tmp: &Path,
    dir: &Path,
    engine: &BlenderEngine,
    state: &mut SessionState,
) -> Result<Value, String> {
    if !dir.is_dir() {
        return Err(format!(
            "checkpoint: staging dir {} does not exist; parks write a new epoch dir",
            dir.display()
        ));
    }
    let scene_file = dir.join(SCENE_FILE);
    if scene_file.exists() {
        return Err(format!(
            "checkpoint: {} already exists; a park never overwrites a committed epoch",
            scene_file.display()
        ));
    }

    crate::eval::flush(engine, state).map_err(|e| {
        format!(
            "checkpoint: pending scene evaluation could not be flushed: {}",
            e.message
        )
    })?;
    crate::eligibility::check()?;
    let identity = read_identity(engine)?;

    let started = Instant::now();
    let written = engine.file_save_exact(tmp).map_err(|e| {
        format!(
            "checkpoint: exact save of the scene to {} failed: {} (check free space and permissions; the session stays live)",
            tmp.display(),
            e.message
        )
    })?;
    private(tmp).map_err(|e| format!("checkpoint: could not restrict {}: {e}", tmp.display()))?;
    sync_file(tmp).map_err(|e| format!("checkpoint: could not flush {}: {e}", tmp.display()))?;

    // The semantic digest complements the supervisor’s file checksums.
    let raw = std::fs::read(tmp)
        .map_err(|e| format!("checkpoint: could not read back {}: {e}", tmp.display()))?;
    if raw.len() as u64 != written {
        return Err(format!(
            "checkpoint: {} holds {} bytes, the exact save reported {written}",
            tmp.display(),
            raw.len()
        ));
    }
    let digest = digest_of(&raw, &identity.cameras)
        .map_err(|e| format!("checkpoint: could not digest {}: {e}", tmp.display()))?;
    let snapshots = state.save_snapshots(dir).map_err(|e| {
        format!("checkpoint: could not move the session's snapshots into the checkpoint: {e}")
    })?;
    // The scratch dir this process owns dies at exit: a snapshot whose blob is not in the
    // checkpoint would be lost, so a park must not commit that checkpoint.
    if let Some(pinned) = snapshots.get("pinned").and_then(Value::as_array)
        && !pinned.is_empty()
    {
        let names: Vec<&str> = pinned
            .iter()
            .filter_map(|row| row.get("name").and_then(Value::as_str))
            .collect();
        return Err(format!(
            "checkpoint: {} snapshot blob(s) are missing ({}); the checkpoint would lose them, so the session stays live and must be pinned",
            pinned.len(),
            names.join(", ")
        ));
    }

    std::fs::rename(tmp, &scene_file)
        .map_err(|e| format!("checkpoint: could not commit {}: {e}", scene_file.display()))?;
    // The rename is only durable once its directory is on disk; the caller publishes the manifest
    // after this returns.
    sync_dir(dir).map_err(|e| format!("checkpoint: could not flush {}: {e}", dir.display()))?;

    let (version, commit, date) = crate::BUILD
        .get()
        .copied()
        .unwrap_or(("unknown", "unknown", "unknown"));
    let lib_patch = blender_sys::lib_patch();
    Ok(json!({
        "format": FORMAT,
        "scene_file": SCENE_FILE,
        "bytes": raw.len(),
        "digest": digest,
        "objects": identity.objects,
        // The supervisor's parking manifest reads 'file' to protect an unsaved scene from its
        // byte budget until its retention period expires.
        "file": identity.filepath,
        "dirty": state.dirty,
        "frame": identity.frame,
        "scene": identity.scene,
        "view_layer": identity.view_layer,
        "command_count": state.command_count,
        "gpu_capable": engine.gpu_enabled(),
        "blender_version": engine.version(),
        "lib_patch": lib_patch,
        "build": {
            "version": version,
            "commit": commit,
            "date": date,
            "lib": blender_sys::loaded_lib_path(),
            "lib_patch": lib_patch,
        },
        "snapshots": snapshots,
        "created_at": now_secs(),
        "elapsed_ms": (started.elapsed().as_secs_f64() * 100_000.0).round() / 100.0,
    }))
}

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

/// Restore a parked session from the checkpoint in `dir` into this (fresh) worker.
///
/// The supervisor checks file hashes before calling this function. Check format, byte length, Blender
/// version, shim patch and rendering capability. The copy is then opened with a recovery read and
/// the recorded state is restored and verified (filepath, scene, frame, view layer, object count,
/// and the content digest of the loaded scene), together with dirty, the command count and the
/// snapshot index. A mismatch fails the restore: the worker must be shut down and the checkpoint
/// kept, never reported as the current scene.
pub fn restore(
    dir: &Path,
    meta: &Value,
    engine: &BlenderEngine,
    state: &mut SessionState,
) -> Result<(), String> {
    let fields = fields(meta)?;
    if fields.get("format").and_then(Value::as_u64) != Some(FORMAT) {
        return Err(format!(
            "checkpoint: unsupported metadata format {:?}; this build writes {FORMAT}",
            fields.get("format")
        ));
    }
    let scene_file = checked_scene_file(fields)?;
    let path = dir.join(&scene_file);
    let expected_bytes = meta_u64(fields, "bytes")?;
    let expected = expected_identity(fields)?;
    check_build(
        fields,
        &engine.version(),
        blender_sys::lib_patch().as_deref(),
    )?;
    check_capability(fields, engine.gpu_enabled())?;

    // The supervisor has verified the immutable file set and its FNV
    // checksums once under the life lock. Do not re-read the .blend to
    // verify those same bytes; the second digest must measure loaded state.
    let bytes = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
    if bytes != expected_bytes || bytes == 0 {
        return Err(format!(
            "checkpoint: {bytes} bytes, expected {expected_bytes}"
        ));
    }
    if !fields.get("digest").is_some_and(|d| {
        d["scene"]
            .as_str()
            .is_some_and(|v| v.len() == 16 && v.bytes().all(|b| b.is_ascii_hexdigit()))
    }) {
        return Err("checkpoint: missing or invalid content digest".into());
    }

    // The snapshot manifest must be here too; a checkpoint without it cannot restore the history.
    // It is the value save_snapshots returned, which load_snapshots takes as its meta.
    let snapshots = fields.get("snapshots").ok_or_else(|| {
        "checkpoint: metadata has no 'snapshots' manifest; the checkpoint cannot restore the session's snapshots"
            .to_string()
    })?;

    engine.file_open_copy(&path).map_err(|e| {
        format!(
            "checkpoint: could not open {}: {}; the checkpoint stays, do not edit or discard it",
            path.display(),
            e.message
        )
    })?;

    // A copy reports the file it was taken in; enforce it, and the frame, when the recovery read
    // did not (it usually does: both are saved in the file).
    let got = read_identity(engine)?;
    if got.filepath != expected.filepath {
        restore_filepath(engine, &expected.filepath)?;
    }
    if got.frame != expected.frame {
        restore_frame(engine, expected.frame)?;
    }

    // Everything the file cannot carry is the session's, not Blender's.
    state.eval_pending = None;
    state.oracle_cache = None;
    state.shot_tiles = Default::default();
    state.shutdown_requested = false;
    state.dirty = meta_bool(fields, "dirty")?;
    state.command_count = meta_u64(fields, "command_count")?;
    // Snapshot blobs, parents, order, current, sequence and digests, back under the new scratch dir.
    state.load_snapshots(dir, snapshots)?;

    let restored = read_identity(engine)?;
    verify_identity(&expected, &restored)?;
    // Hash a fresh exact image of what Blender actually loaded. Hashing
    // the input file here would accept a lossy recovery read.
    let loaded = engine
        .file_save_exact_bytes(state.scratch_dir.join("verify-restored.blend"))
        .map_err(|e| {
            format!(
                "checkpoint: cannot digest the restored scene: {}",
                e.message
            )
        })?;
    verify_digest(fields, &loaded, &restored)
}

fn restore_filepath(engine: &BlenderEngine, expected: &str) -> Result<(), String> {
    engine
        .file_set_filepath((!expected.is_empty()).then_some(expected))
        .map_err(|e| {
            format!(
                "checkpoint: could not restore the .blend filepath '{expected}': {}",
                e.message
            )
        })?;
    let now = engine.file_path();
    if now != expected {
        return Err(format!(
            "checkpoint: filepath did not restore: the checkpoint records '{expected}', the worker reports '{now}'"
        ));
    }
    Ok(())
}

fn restore_frame(engine: &BlenderEngine, expected: i64) -> Result<(), String> {
    let frame = i32::try_from(expected)
        .map_err(|_| format!("checkpoint: frame {expected} is outside Blender's frame range"))?;
    engine
        .scene_set_frame(frame)
        .map_err(|e| format!("checkpoint: could not restore frame {frame}: {}", e.message))
}

// ---------------------------------------------------------------------------
// Scene identity
// ---------------------------------------------------------------------------

fn read_identity(engine: &BlenderEngine) -> Result<Identity, String> {
    let raw = engine
        .scene_inspect_json()
        .map_err(|e| format!("checkpoint: could not inspect the scene: {}", e.message))?;
    let report: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("checkpoint: scene.inspect returned invalid JSON: {e}"))?;
    let mut identity = identity_from_inspect(&report)?;
    identity.filepath = engine.file_path();
    // The headless active view layer is the first of scene.view_layers, read through RNA.
    let mut layers = view_layers(engine)?;
    identity.view_layer = Some(layers.remove(0));
    Ok(identity)
}

/// The scene fields a checkpoint verifies, from the shim's scene.inspect report.
fn identity_from_inspect(report: &Value) -> Result<Identity, String> {
    let scene = report
        .get("scene_name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "checkpoint: scene.inspect reported no 'scene_name'".to_string())?;
    let frame = report
        .get("frame_current")
        .and_then(Value::as_i64)
        .ok_or_else(|| "checkpoint: scene.inspect reported no 'frame_current'".to_string())?;
    let objects = report
        .get("objects_total")
        .and_then(Value::as_i64)
        .ok_or_else(|| "checkpoint: scene.inspect reported no 'objects_total'".to_string())?;
    // The report always carries the object list, empty for a scene with no objects. A missing or
    // unreadable list would drop every camera from the digest, so it fails closed.
    let rows = report
        .get("objects")
        .and_then(Value::as_array)
        .ok_or_else(|| "checkpoint: scene.inspect reported no 'objects' list".to_string())?;
    if rows.len() as i64 != objects {
        return Err("checkpoint: incomplete objects list".into());
    }
    let mut cameras = Vec::new();
    for row in rows {
        let name = row.get("name").and_then(Value::as_str).ok_or_else(|| {
            "checkpoint: scene.inspect reported an object without a name".to_string()
        })?;
        if row
            .get("type")
            .and_then(Value::as_str)
            .ok_or("checkpoint: missing object type")?
            == "CAMERA"
        {
            cameras.push(name.to_string());
        }
    }
    Ok(Identity {
        scene,
        frame,
        objects,
        filepath: String::new(),
        view_layer: None,
        cameras,
    })
}

/// `scene.view_layers` names, in order: the headless active view layer is the first. A scene
/// always has one, so an unreadable list is an error, never a checkpoint with no view layer.
fn view_layers(engine: &BlenderEngine) -> Result<Vec<String>, String> {
    let raw = engine.rna_get_json("scene.view_layers").map_err(|e| {
        format!(
            "checkpoint: could not read the scene's view layers: {}",
            e.message
        )
    })?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("checkpoint: scene.view_layers returned invalid JSON: {e}"))?;
    let layers = value
        .as_array()
        .ok_or_else(|| "checkpoint: scene.view_layers is not a list".to_string())?
        .iter()
        .map(|layer| {
            layer
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "checkpoint: scene.view_layers names a non-string layer".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    if layers.is_empty() {
        return Err(
            "checkpoint: the scene reports no view layer; the active one cannot be recorded".into(),
        );
    }
    Ok(layers)
}

/// The manifest's recorded identity.
fn expected_identity(fields: &Map<String, Value>) -> Result<Identity, String> {
    Ok(Identity {
        scene: meta_str(fields, "scene")?.to_string(),
        frame: meta_i64(fields, "frame")?,
        objects: meta_i64(fields, "objects")?,
        filepath: meta_path(fields)?.to_string(),
        view_layer: Some(meta_str(fields, "view_layer")?.to_owned()),
        cameras: Vec::new(),
    })
}

fn verify_identity(expected: &Identity, got: &Identity) -> Result<(), String> {
    for (field, want, have) in [
        ("filepath", &expected.filepath, &got.filepath),
        ("scene", &expected.scene, &got.scene),
    ] {
        if want != have {
            return Err(format!(
                "checkpoint: restored {field} '{have}' does not match the checkpoint's '{want}'"
            ));
        }
    }
    if got.frame != expected.frame {
        return Err(format!(
            "checkpoint: restored frame {} does not match the checkpoint's {}",
            got.frame, expected.frame
        ));
    }
    if got.objects != expected.objects {
        return Err(format!(
            "checkpoint: restored scene has {} objects, the checkpoint recorded {}",
            got.objects, expected.objects
        ));
    }
    if let Some(view_layer) = &expected.view_layer
        && got.view_layer.as_deref() != Some(view_layer.as_str())
    {
        return Err(format!(
            "checkpoint: restored view layer {:?} does not match the checkpoint's '{view_layer}'",
            got.view_layer
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Content digest and manifest checks
// ---------------------------------------------------------------------------

/// The checkpoint's content digest: the scene hash `session.info digest=true` reports for the same
/// camera list, and the number of hashed datablocks.
fn digest_of(raw: &[u8], cameras: &[String]) -> Result<Value, String> {
    let digest = crate::blend_digest::digest_blend(raw, cameras)?;
    let cameras: Map<String, Value> = digest
        .cameras
        .iter()
        .filter(|(_, camera)| camera.isolated)
        .map(|(name, camera)| (name.clone(), json!(format!("{:016x}", camera.local))))
        .collect();
    Ok(json!({
        "scene": format!("{:016x}", digest.global),
        "cameras": cameras,
        "datablocks": digest.datablocks,
    }))
}

/// After the load, the recorded digest must describe this copy and the camera set that came back
/// with it: a mismatch means the metadata and the scene are not the same parked state.
fn verify_digest(fields: &Map<String, Value>, raw: &[u8], got: &Identity) -> Result<(), String> {
    let recorded = fields.get("digest").ok_or_else(|| {
        "checkpoint: metadata has no 'digest'; the restored scene cannot be verified".to_string()
    })?;
    let computed = digest_of(raw, &got.cameras)
        .map_err(|e| format!("checkpoint: could not digest the restored scene: {e}"))?;
    if computed != *recorded {
        return Err(format!(
            "checkpoint: the restored scene's digest {computed} does not match the checkpoint's {recorded}; the copy and the metadata are not the same parked state"
        ));
    }
    Ok(())
}

/// The metadata object, either the value [`save`] returned or a manifest that stores it under
/// `"checkpoint"`.
fn fields(meta: &Value) -> Result<&Map<String, Value>, String> {
    let top = meta
        .as_object()
        .ok_or_else(|| "checkpoint: metadata is not a JSON object".to_string())?;
    if let Some(inner) = top.get("checkpoint").and_then(Value::as_object) {
        return Ok(inner);
    }
    Ok(top)
}

fn checked_scene_file(fields: &Map<String, Value>) -> Result<String, String> {
    let name = fields
        .get("scene_file")
        .and_then(Value::as_str)
        .unwrap_or(SCENE_FILE);
    if !crate::state::plain_file_name(name) {
        return Err(format!(
            "checkpoint: scene file '{name}' must be a plain file name inside the checkpoint dir"
        ));
    }
    Ok(name.to_string())
}

fn check_build(
    fields: &Map<String, Value>,
    blender: &str,
    lib_patch: Option<&str>,
) -> Result<(), String> {
    let recorded = meta_str(fields, "blender_version")?;
    if recorded != blender {
        return Err(format!(
            "checkpoint: written by Blender {recorded}, this worker runs {blender}; a parked session resumes only on the build it was parked with"
        ));
    }
    if let Some(recorded_patch) = fields.get("lib_patch").and_then(Value::as_str) {
        let current = lib_patch.unwrap_or("");
        if recorded_patch != current {
            return Err(format!(
                "checkpoint: written with ba lib patch {recorded_patch}, this worker has {}; restore refuses a different shim",
                if current.is_empty() { "none" } else { current }
            ));
        }
    }
    Ok(())
}

fn check_capability(fields: &Map<String, Value>, gpu: bool) -> Result<(), String> {
    if !meta_bool(fields, "gpu_capable")? && gpu {
        return Err(
            "checkpoint: parked in a GPU-free session; this worker is GPU-capable, and automatic promotion is disabled"
                .to_string(),
        );
    }
    Ok(())
}

/// The .blend the session was parked in: `file` in the returned metadata (the supervisor's
/// parking manifest reads that key), `filepath` in an older one. Null or absent-ish means an
/// unsaved scene.
fn meta_path(fields: &Map<String, Value>) -> Result<&str, String> {
    for key in ["file", "filepath"] {
        match fields.get(key) {
            Some(Value::String(path)) => return Ok(path),
            Some(Value::Null) => return Ok(""),
            Some(_) => return Err(format!("checkpoint: metadata '{key}' is not a string")),
            None => {}
        }
    }
    Err("checkpoint: metadata has no .blend file path ('file')".to_string())
}

fn meta_value<'a>(fields: &'a Map<String, Value>, key: &str) -> Result<&'a Value, String> {
    fields
        .get(key)
        .ok_or_else(|| format!("checkpoint: metadata has no '{key}'"))
}

fn meta_str<'a>(fields: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    meta_value(fields, key)?
        .as_str()
        .ok_or_else(|| format!("checkpoint: metadata '{key}' is not a string"))
}

fn meta_u64(fields: &Map<String, Value>, key: &str) -> Result<u64, String> {
    meta_value(fields, key)?
        .as_u64()
        .ok_or_else(|| format!("checkpoint: metadata '{key}' is not an unsigned integer"))
}

fn meta_i64(fields: &Map<String, Value>, key: &str) -> Result<i64, String> {
    meta_value(fields, key)?
        .as_i64()
        .ok_or_else(|| format!("checkpoint: metadata '{key}' is not an integer"))
}

fn meta_bool(fields: &Map<String, Value>, key: &str) -> Result<bool, String> {
    meta_value(fields, key)?
        .as_bool()
        .ok_or_else(|| format!("checkpoint: metadata '{key}' is not a boolean"))
}

/// Owner-only where the platform has modes; elsewhere the checkpoint dir's ACL is the guard.
#[cfg(unix)]
fn private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn private(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn sync_file(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    fn identity(filepath: &str, scene: &str, frame: i64, objects: i64) -> Identity {
        Identity {
            scene: scene.to_string(),
            frame,
            objects,
            filepath: filepath.to_string(),
            view_layer: Some("ViewLayer".to_string()),
            cameras: Vec::new(),
        }
    }

    #[test]
    fn scene_file_must_be_a_plain_name_inside_the_dir() {
        let found = meta(json!({"scene_file": "scene.blend"}));
        assert_eq!(checked_scene_file(&found).unwrap(), "scene.blend");
        let found = meta(json!({}));
        assert_eq!(checked_scene_file(&found).unwrap(), SCENE_FILE);
        for bad in ["", ".", "..", "../scene.blend", "a/b", "/tmp/scene.blend"] {
            let found = meta(json!({"scene_file": bad}));
            assert!(checked_scene_file(&found).is_err(), "{bad:?} is refused");
        }
        // Windows names that are no file inside the checkpoint dir: a path with a separator, a
        // drive or stream, and a device.
        #[cfg(windows)]
        for bad in [
            "a\\b",
            "C:scene.blend",
            "scene.blend:stream",
            "NUL",
            "con.blend",
        ] {
            let found = meta(json!({"scene_file": bad}));
            assert!(checked_scene_file(&found).is_err(), "{bad:?} is refused");
        }
    }

    #[test]
    fn metadata_may_live_under_checkpoint() {
        let nested = json!({"session": "shot04", "checkpoint": {"format": FORMAT}});
        assert_eq!(fields(&nested).unwrap()["format"], json!(FORMAT));
        let flat = json!({"format": FORMAT});
        assert_eq!(fields(&flat).unwrap()["format"], json!(FORMAT));
        assert!(fields(&json!([])).is_err());
    }

    #[test]
    fn restore_requires_the_same_build_and_allows_only_a_gpu_downgrade() {
        let found = meta(json!({
            "blender_version": "5.3.0",
            "lib_patch": "abc123",
            "gpu_capable": true,
        }));
        assert!(check_build(&found, "5.3.0", Some("abc123")).is_ok());
        assert!(check_build(&found, "5.2.0", Some("abc123")).is_err());
        assert!(check_build(&found, "5.3.0", Some("def456")).is_err());
        assert!(check_build(&meta(json!({})), "5.3.0", None).is_err());
        let found = meta(json!({"blender_version": "5.3.0", "gpu_capable": true}));
        assert!(check_capability(&found, true).is_ok());
        assert!(check_capability(&found, false).is_ok());
        assert!(check_capability(&meta(json!({"gpu_capable": false})), true).is_err());
        assert!(check_capability(&meta(json!({})), true).is_err());
    }

    #[test]
    fn identity_mismatch_names_the_field() {
        let expected = identity("/work/shot.blend", "Scene", 42, 3);
        assert!(verify_identity(&expected, &expected).is_ok());
        let mut got = identity("/work/other.blend", "Scene", 42, 3);
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("filepath")
        );
        got.filepath = expected.filepath.clone();
        got.frame = 1;
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("frame")
        );
        got.frame = 42;
        got.objects = 2;
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("objects")
        );
        got.objects = 3;
        got.view_layer = None;
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("view layer")
        );
        got.view_layer = Some("RenderLayer".to_string());
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("view layer")
        );
        got.view_layer = expected.view_layer.clone();
        got.scene = "Other".to_string();
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("scene")
        );
    }

    #[test]
    fn expected_identity_reads_the_recorded_scene_state() {
        let found = meta(json!({
            "scene": "Scene",
            "frame": 12,
            "objects": 7,
            "file": "/work/shot.blend",
            "view_layer": "ViewLayer",
        }));
        let scene = expected_identity(&found).unwrap();
        assert_eq!(scene.scene, "Scene");
        assert_eq!(scene.frame, 12);
        assert_eq!(scene.objects, 7);
        assert_eq!(scene.filepath, "/work/shot.blend");
        assert_eq!(scene.view_layer.as_deref(), Some("ViewLayer"));
        // An unsaved scene still needs a valid view layer.
        let found = meta(json!({
            "scene": "Scene", "frame": 1, "objects": 0, "file": "", "view_layer": null,
        }));
        assert!(expected_identity(&found).is_err());
        // Older metadata spelled it `filepath`; both are read, a manifest without either is not.
        let found = meta(json!({
            "scene": "Scene", "frame": 1, "objects": 0, "filepath": "/work/a.blend","view_layer":"ViewLayer",
        }));
        assert_eq!(expected_identity(&found).unwrap().filepath, "/work/a.blend");
        assert!(expected_identity(&meta(json!({"scene": "Scene"}))).is_err());
    }

    #[test]
    fn inspect_report_supplies_scene_frame_objects_and_cameras() {
        let report = json!({
            "scene_name": "Scene",
            "frame_current": 24,
            "objects_total": 3,
            "objects": [
                {"name": "Cam", "type": "CAMERA"},
                {"name": "Box", "type": "MESH"},
                {"name": "Cam2", "type": "CAMERA"},
            ],
        });
        let scene = identity_from_inspect(&report).unwrap();
        assert_eq!(scene.scene, "Scene");
        assert_eq!(scene.frame, 24);
        assert_eq!(scene.objects, 3);
        assert_eq!(scene.cameras, ["Cam", "Cam2"]);
        // An empty object list is a valid scene with no cameras.
        let report = json!({
            "scene_name": "Scene", "frame_current": 1, "objects_total": 0, "objects": [],
        });
        assert!(identity_from_inspect(&report).unwrap().cameras.is_empty());
    }

    #[test]
    fn an_unreadable_identity_fails_closed() {
        let base = json!({
            "scene_name": "Scene", "frame_current": 1, "objects_total": 1,
            "objects": [{"name": "Cam", "type": "CAMERA"}],
        });
        assert!(identity_from_inspect(&base).is_ok());
        for missing in ["scene_name", "frame_current", "objects_total", "objects"] {
            let mut report = base.clone();
            report.as_object_mut().unwrap().remove(missing);
            let err = identity_from_inspect(&report).unwrap_err();
            assert!(err.contains(missing), "missing {missing}: {err}");
        }
        // A non-list object report and an object with no name are refused, not dropped.
        let mut report = base.clone();
        report["objects"] = json!({"Cam": "CAMERA"});
        assert!(identity_from_inspect(&report).is_err());
        let mut report = base;
        report["objects"] = json!([{"type": "CAMERA"}]);
        assert!(identity_from_inspect(&report).is_err());
    }

    #[test]
    fn a_manifest_without_a_digest_cannot_verify_a_restore() {
        let scene = identity("", "Scene", 1, 0);
        let err = verify_digest(&meta(json!({})), b"", &scene).unwrap_err();
        assert!(err.contains("digest"), "{err}");
    }

    #[test]
    fn digest_refuses_bytes_that_are_not_a_blend_file() {
        assert!(digest_of(b"not a blend file at all", &[]).is_err());
    }
}
