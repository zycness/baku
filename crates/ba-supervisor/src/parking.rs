//! The daemon's life lock is the only restore claim. An atomic manifest
//! makes a checksummed generation visible. It stays current until the new
//! worker has loaded and verified the document, then is consumed before READY.
//! Only commits collect old payloads: TTL applies to all documents, while
//! quota pressure alone cannot discard protected edits.
use crate::durable::{self, FNV_OFFSET, FNV_PRIME, now_secs};
use crate::paths::{ensure_private_dir, validate_session_id};
use crate::process::FileLock;
use ba_protocol::BaConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MANIFEST_FORMAT: u32 = 1;
const MANIFEST_FILE: &str = "manifest.json";
const GENERATION_FILE: &str = ".generation";
const STATE_PARKED: &str = "parked";
/// A manifest is metadata, never a payload: cap what we are willing to parse.
const MANIFEST_MAX_BYTES: u64 = 1 << 20;
const MAX_CHECKPOINT_FILES: usize = 4096;
const MAX_REL_DEPTH: usize = 8;
const IO_CHUNK: usize = 64 * 1024;

type Res<T> = std::result::Result<T, String>;

static NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileEntry {
    path: String,
    size: u64,
    checksum: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    format: u32,
    id: String,
    generation: u64,
    created_at: u64,
    updated_at: u64,
    state: String,
    /// Sole unsaved/dirty copy: protected from early quota collection until TTL.
    protected: bool,
    /// Always `checkpoints/<generation>`; anything else fails verification.
    checkpoint: String,
    files: Vec<FileEntry>,
    total_bytes: u64,
    /// Small summary only; jobs and snapshot indexes are in state.json.
    metadata: Value,
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    max_bytes: u64,
    ttl_secs: u64,
}

#[derive(Debug, Clone)]
struct Entry {
    id: String,
    manifest: Manifest,
}

/// Visible disk use of parked storage, as [`usage`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub max_bytes: u64,
    pub parked: usize,
}

/// Publish a new exact checkpoint; quota may retire older saved documents.
/// Uncommitted edits are protected until the configured retention deadline.
pub fn commit(
    root: &Path,
    id: &str,
    config: &BaConfig,
    protected: bool,
    write: impl FnOnce(&Path) -> Result<Value, String>,
) -> Result<(), String> {
    commit_with(root, id, limits(config), protected, write)
}

fn commit_with(
    root: &Path,
    id: &str,
    limits: Limits,
    protected: bool,
    write: impl FnOnce(&Path) -> Result<Value, String>,
) -> Result<(), String> {
    let root = root_path(root);
    if crate::runtime_fs_network(&root).is_some() {
        return Err("SESSION_CAPACITY: checkpoints require local storage".into());
    }
    validate_session_id(id).map_err(|e| e.to_string())?;
    let logical = ensure_layout(&root)?;
    let dir = logical.join(id);
    private_dir(&dir)?;
    let _lock = session_lock(&root, id)?;
    cleanup_staging(&dir)?;
    if limits.max_bytes == 0 {
        return Err(format!(
            "SESSION_CAPACITY: parking is disabled (max_parked_bytes = 0); nothing was written for '{id}'"
        ));
    }

    // The generation advances on every commit and survives close/discard.
    let current = read_manifest_opt(&dir)?;
    let counter = read_generation(&dir)?;
    let generation = current
        .as_ref()
        .map(|m| m.generation)
        .unwrap_or(0)
        .max(counter)
        .saturating_add(1);

    let staging = dir.join(format!(".staging-{}-{}", std::process::id(), nonce()));
    private_dir(&staging)?;
    let target = dir.join("checkpoints").join(generation.to_string());
    let publish = (|| {
        let metadata = write(&staging)?;
        let files = scan_tree(&staging, true)?;
        if files.is_empty() {
            return Err(format!(
                "INVALID_STATE: park of '{id}' produced no checkpoint files"
            ));
        }
        let total_bytes = files.iter().map(|f| f.size).sum();
        sync(&staging)?;
        let now = now_secs();
        let manifest = Manifest {
            format: MANIFEST_FORMAT,
            id: id.into(),
            generation,
            created_at: current.as_ref().map_or(now, |m| m.created_at),
            updated_at: now,
            state: STATE_PARKED.into(),
            protected: protected || metadata_protected(&metadata),
            checkpoint: format!("checkpoints/{generation}"),
            files,
            total_bytes,
            metadata,
        };
        let bytes = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MANIFEST_MAX_BYTES {
            return Err("SESSION_CAPACITY: parked manifest is too large".into());
        }
        let _budget = budget_lock(&root)?;
        gc_locked(&root, &limits, id, total_bytes)?;
        let checkpoints = dir.join("checkpoints");
        private_dir(&checkpoints)?;
        remove_tree(&target)?;
        ba_protocol::platform::replace_file(&staging, &target)
            .map_err(|e| format!("publish {}: {e}", target.display()))?;
        sync(&checkpoints)?;
        durable::write_atomic(
            &dir.join(GENERATION_FILE),
            generation.to_string().as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        // No fallible operation may reopen admission after the rename:
        // a subsequent crash would recover the now-stale parked scene.
        durable::publish(&dir.join(MANIFEST_FILE), &bytes).map_err(|e| e.to_string())?;
        report_cleanup(id, sync(&dir));
        report_cleanup(id, cleanup_other_checkpoints(&dir, generation));
        Ok(())
    })();
    if let Err(error) = publish {
        remove_tree(&staging).map_err(|e| format!("{error}; {e}"))?;
        remove_tree(&target).map_err(|e| format!("{error}; {e}"))?;
        return Err(error);
    }
    Ok(())
}

fn report_cleanup(id: &str, result: Res<()>) {
    if let Err(e) = result {
        eprintln!("[baku] warning: checkpoint transition for '{id}' committed; cleanup: {e}");
    }
}

fn sync(path: &Path) -> Res<()> {
    durable::sync_dir(path).map_err(|e| format!("sync {}: {e}", path.display()))
}

fn remove_tree(path: &Path) -> Res<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove {}: {e}", path.display())),
    }
}

/// Fast routing predicate. The daemon verifies the entire payload under its
/// exclusive life lock before accepting a command.
pub fn is_parked(root: &Path, id: &str) -> Result<bool, String> {
    let dir = session_dir(root, id)?;
    let Some(manifest) = read_manifest_opt(&dir)? else {
        return Ok(false);
    };
    check_manifest(&dir, id, &manifest)?;
    Ok(manifest.state == STATE_PARKED)
}

/// An eviction is not an unused name. Do not implicitly create a new
/// document when a caller tries to resume it. A manifest takes precedence
/// if eviction stopped between writing the reason and retiring the scene.
pub fn expiry(root: &Path, id: &str) -> Res<Option<String>> {
    let dir = session_dir(root, id)?;
    let Some(bytes) = read_bounded(&dir.join("expired.json"))? else {
        return Ok(None);
    };
    if read_entry(&dir, id)?.is_some() {
        return Ok(None);
    }
    let record: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("INVALID_STATE: corrupt expiry record for '{id}': {e}"))?;
    let reason = record["reason"]
        .as_str()
        .ok_or("INVALID_STATE: missing expiry reason")?;
    Ok(Some(format!(
        "Session '{id}' was evicted ({reason}). Use session_open or session_reset to start a new scene."
    )))
}

/// Called only for an explicit named create under the document lock.
pub fn acknowledge_expiry(root: &Path, id: &str) -> Res<()> {
    durable::remove_file(&session_dir(root, id)?.join("expired.json")).map_err(|e| e.to_string())
}

/// Consult the small commit record before launching a process. A CPU
/// document never inherits the requesting client's auto-selected GPU.
pub fn worker_gpu(root: &Path, id: &str) -> Res<Option<bool>> {
    let dir = session_dir(root, id)?;
    let Some(manifest) = read_manifest_opt(&dir)? else {
        if let Some(reason) = expiry(root, id)? {
            return Err(format!("NOT_FOUND: {reason}"));
        }
        return Ok(None);
    };
    check_manifest(&dir, id, &manifest)?;
    manifest.metadata["gpu_capable"]
        .as_bool()
        .map(Some)
        .ok_or_else(|| format!("SESSION_RESTORE_FAILED: '{id}' has no recorded worker class"))
}

/// The large result and snapshot indexes live in the checksummed payload,
/// so they count against the storage budget, not the manifest size limit.
pub fn document(root: &Path, id: &str) -> Result<Option<(PathBuf, Value)>, String> {
    let Some((dir, _)) = parked(root, id)? else {
        return Ok(None);
    };
    let path = dir.join("state.json");
    let file = open_no_follow(&path, false).map_err(|e| format!("SESSION_RESTORE_FAILED: {e}"))?;
    let meta = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|e| format!("SESSION_RESTORE_FAILED: {e}"))?;
    Ok(Some((dir, meta)))
}

/// Offline queries trust only the bytes they consume. Hash the same
/// buffer we parse, under the generation lock, then release it before
/// streaming events. The daemon still verifies every file before restore.
fn job_document(root: &Path, id: &str) -> Res<(PathBuf, Value)> {
    let dir = session_dir(root, id)?;
    let _lock = session_lock(&root_path(root), id)?;
    let manifest = read_entry(&dir, id)?.ok_or("NOT_FOUND: session is no longer parked")?;
    let expected = manifest
        .files
        .iter()
        .find(|f| f.path == "state.json")
        .ok_or_else(|| integrity(id, "missing state.json"))?;
    let checkpoint = checkpoint_dir(&dir, id, &manifest)?;
    let mut file =
        open_no_follow(&checkpoint.join("state.json"), false).map_err(|e| integrity(id, e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| integrity(id, e))?;
    if bytes.len() as u64 != expected.size
        || format!("{:016x}", durable::fnv(&bytes)) != expected.checksum
    {
        return Err(integrity(id, "state.json does not match its manifest"));
    }
    let meta = serde_json::from_slice(&bytes).map_err(|e| integrity(id, e))?;
    Ok((checkpoint, meta))
}

fn preview_paths(row: &mut Value, mut visit: impl FnMut(&mut Value) -> Res<()>) -> Res<()> {
    if let Some(path) = row.pointer_mut("/result/preview/path") {
        visit(path)?
    }
    if let Some(paths) = row
        .pointer_mut("/result/previews")
        .and_then(Value::as_array_mut)
    {
        for path in paths {
            visit(path)?;
        }
    }
    Ok(())
}

/// Only scratch files produced by render's two-hash preview cache are
/// relocatable. Caller-owned output paths must retain their meaning.
pub fn preview_cache(name: &std::ffi::OsStr) -> bool {
    let Some((stem, ext)) = name.to_str().and_then(|s| s.rsplit_once('.')) else {
        return false;
    };
    matches!(ext, "png" | "jpg" | "jpeg" | "webp")
        && stem
            .strip_prefix("preview-")
            .and_then(|s| s.split_once('-'))
            .is_some_and(|(a, b)| {
                [a, b]
                    .iter()
                    .all(|p| p.len() == 16 && p.bytes().all(|b| b.is_ascii_hexdigit()))
            })
}

/// The generation number isn't known to the writer. Store scratch previews
/// by basename in both the queue records and the offline views.
pub fn stage_previews(history: &mut Value, scratch: &Path, dir: &Path) -> Res<()> {
    let previews = dir.join("previews");
    for key in ["jobs", "views"] {
        for row in history[key].as_array_mut().ok_or("missing job history")? {
            preview_paths(row, |path| {
                let Some(src) = path.as_str().map(Path::new) else {
                    return Ok(());
                };
                let Some(name) = src
                    .file_name()
                    .filter(|name| src.parent() == Some(scratch) && preview_cache(name))
                else {
                    return Ok(());
                };
                // A later render to the same output may already have retired
                // this result's cache entry. Never substitute another image.
                let meta = match fs::symlink_metadata(src) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                    other => other.map_err(|e| e.to_string())?,
                };
                if !meta.is_file() {
                    return Err(format!("invalid preview {}", src.display()));
                }
                let target = previews.join(name);
                if !target.exists() {
                    private_dir(&previews)?;
                    fs::copy(src, &target)
                        .map_err(|e| format!("stage preview {}: {e}", src.display()))?;
                }
                *path = serde_json::json!(Path::new("previews").join(name));
                Ok(())
            })?;
        }
    }
    Ok(())
}

/// Resolve a terminal job's staged paths against its committed generation
/// or materialize them in the new owner's scratch before consuming it.
pub fn resolve_previews(row: &mut Value, dir: &Path, scratch: Option<&Path>) -> Res<()> {
    preview_paths(row, |path| {
        let Some(relative) = path.as_str().map(Path::new) else {
            return Ok(());
        };
        let Some(name) = relative
            .file_name()
            .filter(|name| relative.parent() == Some(Path::new("previews")) && preview_cache(name))
        else {
            return Ok(());
        };
        let src = dir.join(relative);
        let output = if let Some(scratch) = scratch {
            let target = scratch.join(name);
            fs::copy(&src, &target)
                .map_err(|e| format!("restore preview {}: {e}", src.display()))?;
            target
        } else {
            src
        };
        *path = serde_json::json!(output);
        Ok(())
    })
}

/// Read precomputed terminal job views without starting a Blender process.
pub fn job_streaming(
    root: &Path,
    id: &str,
    command: &str,
    args: &Value,
    progress: &mut dyn FnMut(Value),
) -> Res<Value> {
    let (checkpoint, mut meta) = job_document(root, id)?;
    if command == "job.wait"
        && args["stream_progress"] == true
        && let Some(row) = meta["job_history"]["jobs"]
            .as_array()
            .and_then(|jobs| jobs.iter().find(|r| r["id"] == args["job_id"]))
        && let Some(events) = row["events"].as_array()
    {
        // job.wait writes typed f32 progress directly to the wire.
        // serde_json::Value widens it to f64 when building a checkpoint;
        // restore the typed wire encoding before delivering offline events.
        let malformed = |e| format!("SESSION_RESTORE_FAILED: invalid job history: {e}");
        for event in events {
            let typed: ba_protocol::ProgressEvent =
                serde_json::from_value(event.clone()).map_err(malformed)?;
            let wire = serde_json::to_vec(&typed).map_err(malformed)?;
            progress(serde_json::from_slice(&wire).map_err(malformed)?)
        }
    }
    let rows = meta["job_history"]["views"]
        .as_array_mut()
        .ok_or("SESSION_RESTORE_FAILED: missing job views")?;
    if command == "job.list" {
        let mut jobs = Vec::new();
        let mut matched = 0;
        let limit = args["limit"].as_u64().unwrap_or(50);
        let wanted = |state: &Value| state == "all" || state == "any" || state.is_null();
        for row in rows.iter().rev() {
            if args["cmd"].is_string() && args["cmd"] != row["cmd"] {
                continue;
            }
            let filter = &args["state"];
            if !wanted(filter)
                && *filter != row["state"]
                && !filter
                    .as_array()
                    .is_some_and(|states| states.is_empty() || states.contains(&row["state"]))
            {
                continue;
            }
            matched += 1;
            if jobs.len() as u64 >= limit {
                continue;
            }
            let mut job = row.clone();
            if let Some(obj) = job.as_object_mut() {
                for key in ["params", "result", "error"] {
                    obj.remove(key);
                }
            }
            jobs.push(job)
        }
        return Ok(
            serde_json::json!({"jobs":jobs,"count":jobs.len(),"matched":matched,"total":rows.len(),"queued":0,"running":0,"backend":"ba-daemon"}),
        );
    }
    let Some(row) = rows.iter_mut().find(|row| row["job_id"] == args["job_id"]) else {
        return Err(format!(
            "NOT_FOUND: job not retained in session '{id}'. Use job_list."
        ));
    };
    if command == "job.wait" {
        row["timed_out"] = Value::Bool(false)
    }
    resolve_previews(row, &checkpoint, None)?;
    Ok(row.take())
}

/// A short-lived park handoff, held by the exiting owner before closing
/// admission until its socket is retired. There is no persistent restore claim.
pub fn transition(root: &Path, id: &str) -> Res<FileLock> {
    validate_session_id(id).map_err(|e| e.to_string())?;
    FileLock::acquire(&locks_dir(root)?.join(format!("{id}.handoff"))).map_err(|e| e.to_string())
}

/// A refusal at the admission gate is the only safe redirect of a
/// delivered request. Never use this for a disconnect or ordinary error.
pub fn refused(details: Option<&Value>) -> bool {
    details.is_some_and(|d| d["reason"] == "PARKING" && d["retryable"] == true)
}

/// Join the old owner's commit or abort before resolving the target.
/// A missing checkpoint can mean the same worker reopened admission, a
/// peer already restored it, or a close won. Never bootstrap a blank scene.
pub fn after_park(root: &Path, id: &str) -> Res<bool> {
    let _handoff = transition(root, id)?;
    let parked = is_parked(root, id)?;
    if !parked && !crate::probe(&crate::life_lock_path(root, id)).is_alive() {
        return Err(format!("NOT_FOUND: '{id}' closed during parking"));
    }
    Ok(parked)
}

/// The committed checkpoint directory and the metadata exactly as the parker returned it, or
/// `None` when `id` is absent, resumed or closed. Each file is hashed once: a crash, truncation or tampering is reported as
/// `SESSION_RESTORE_FAILED` instead of handing back an unverified scene.
pub fn parked(root: &Path, id: &str) -> Result<Option<(PathBuf, Value)>, String> {
    let dir = session_dir(root, id)?;
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot inspect {}: {e}", dir.display())),
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(format!(
                "INVALID_STATE: {} is not a parked session directory",
                dir.display()
            ));
        }
        Ok(_) => {}
    }
    let root = root_path(root);
    let _lock = session_lock(&root, id)?;
    let Some(manifest) = read_manifest_opt(&dir)? else {
        return Ok(None);
    };
    check_manifest(&dir, id, &manifest)?;
    let checkpoint = verify_checkpoint(&dir, id, &manifest)?;
    Ok(Some((checkpoint, manifest.metadata)))
}

/// The child can be killed while waiting for a permit, but never after
/// consuming the only copy. Serialize this decision with resumed(). If
/// consumption won, finish registering the worker instead of killing it.
pub(crate) fn cancel_wake(root: &Path, id: &str, child: &mut std::process::Child) -> bool {
    let Ok(Some(_guard)) = try_session_lock(root, id) else {
        return false;
    };
    is_parked(root, id) == Ok(true) && crate::boot::terminate(child)
}

/// Called by the worker that holds the life lock, after a verified load.
/// Until this point any crash leaves the original checkpoint retryable.
pub fn resumed(root: &Path, id: &str) -> Res<()> {
    close(root, id)
}

/// Explicit close, or consumption by a restored live worker.
pub fn close(root: &Path, id: &str) -> Result<(), String> {
    let dir = session_dir(root, id)?;
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot inspect {}: {e}", dir.display())),
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(format!(
                "INVALID_STATE: {} is not a session directory",
                dir.display()
            ));
        }
        Ok(_) => {}
    }
    let root = root_path(root);
    let _lock = session_lock(&root, id)?;
    let owner = crate::probe(&crate::life_lock_path(&root, id));
    if owner.is_alive() && owner.pid() != Some(std::process::id()) {
        return Err(format!(
            "SESSION_BUSY: '{id}' is changing workers; retry close after the transition"
        ));
    }
    // The manifest goes first: once it is gone the checkpoint is not current, and any payload
    // left by a crash is an orphan that the next collection removes.
    if let Err(e) = fs::remove_file(dir.join(MANIFEST_FILE))
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(format!("cannot close parked session '{id}': {e}"));
    }
    report_cleanup(id, sync(&dir));
    report_cleanup(id, cleanup_staging(&dir));
    report_cleanup(id, remove_tree(&dir.join("checkpoints")));
    Ok(())
}

#[cfg(test)]
fn list(root: &Path) -> Res<Vec<String>> {
    Ok(inventory(root)?.parked)
}

/// Disk use of parked storage against the configured budget.
pub fn usage(root: &Path, config: &BaConfig) -> Result<Usage, String> {
    let limits = limits(config);
    let entries = scan_entries(root)?;
    Ok(Usage {
        bytes: entries
            .iter()
            .fold(0u64, |sum, e| sum.saturating_add(e.manifest.total_bytes)),
        max_bytes: limits.max_bytes,
        parked: entries
            .iter()
            .filter(|e| e.manifest.state == STATE_PARKED)
            .count(),
    })
}

// -- limits ------------------------------------------------------------------

/// Host policy from the config: `max_parked_bytes` 0 disables parking (a commit is rejected),
/// `parked_ttl_secs` 0 never expires (the byte budget still applies).
fn limits(config: &BaConfig) -> Limits {
    Limits {
        max_bytes: config.max_parked_bytes,
        ttl_secs: config.parked_ttl_secs,
    }
}

fn metadata_protected(metadata: &Value) -> bool {
    let flag = |name: &str| metadata.get(name).and_then(Value::as_bool) == Some(true);
    let pinned = metadata
        .get("pins")
        .map(|pins| match pins {
            Value::Array(items) => !items.is_empty(),
            Value::String(items) => !items.is_empty(),
            _ => false,
        })
        .unwrap_or(false);
    let unsaved_file = metadata
        .get("file")
        .map(|file| match file {
            Value::Null => true,
            Value::String(path) => path.is_empty(),
            _ => false,
        })
        .unwrap_or(false);
    let unsaved_state = matches!(
        metadata.get("state").and_then(Value::as_str),
        Some("unsaved" | "recovery_required")
    );
    flag("dirty") || flag("unsaved") || flag("pinned") || pinned || unsaved_file || unsaved_state
}

// -- storage layout ----------------------------------------------------------

fn root_path(root: &Path) -> PathBuf {
    std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf())
}

fn logical_root(root: &Path) -> PathBuf {
    root_path(root).join("sessions").join("logical")
}

fn session_dir(root: &Path, id: &str) -> Res<PathBuf> {
    validate_session_id(id).map_err(|e| e.to_string())?;
    Ok(logical_root(root).join(id))
}

fn ensure_layout(root: &Path) -> Res<PathBuf> {
    private_dir(&root.join("sessions"))?;
    let logical = root.join("sessions").join("logical");
    private_dir(&logical)?;
    Ok(logical)
}

fn private_dir(path: &Path) -> Res<()> {
    ensure_private_dir(path)
        .map_err(|e| format!("cannot create private directory {}: {e}", path.display()))
}

/// Whether `meta` belongs to this user. Windows ACLs inherit from the per-user runtime folder,
/// and std exposes no owner uid to compare.
fn user_owns(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == crate::paths::effective_uid()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn is_owner_private(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// Open the file itself, never the target of a symlink or Windows reparse point.
fn open_no_follow(path: &Path, write: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    if write {
        options.write(true);
    }
    crate::process::open_no_follow(&mut options, path)
}

// -- locks -------------------------------------------------------------------

fn locks_dir(root: &Path) -> Res<PathBuf> {
    let dir = root.join("locks").join("parking");
    private_dir(&dir)?;
    Ok(dir)
}

fn session_lock(root: &Path, id: &str) -> Res<FileLock> {
    let path = locks_dir(root)?.join(format!("{id}.lock"));
    FileLock::acquire(&path).map_err(|e| format!("{e} (acquiring parking lock {})", path.display()))
}

/// Commits take session then budget. Collection under the budget lock only tries
/// session locks without blocking, so no cycle exists.
fn budget_lock(root: &Path) -> Res<FileLock> {
    let path = locks_dir(root)?.join(".budget.lock");
    FileLock::acquire(&path)
        .map_err(|e| format!("{e} (acquiring parking budget lock {})", path.display()))
}

// -- manifest and generation -------------------------------------------------

fn read_manifest_opt(dir: &Path) -> Res<Option<Manifest>> {
    let path = dir.join(MANIFEST_FILE);
    let Some(bytes) = read_bounded(&path)? else {
        return Ok(None);
    };
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "INVALID_STATE: parked manifest {} is corrupt: {e}",
            path.display()
        )
    })?;
    Ok(Some(manifest))
}

fn check_manifest(dir: &Path, id: &str, manifest: &Manifest) -> Res<()> {
    if manifest.format != MANIFEST_FORMAT {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' uses manifest format {} (supported: {MANIFEST_FORMAT})",
            manifest.format
        ));
    }
    if manifest.id != id {
        return Err(format!(
            "INVALID_STATE: parked manifest of '{id}' names '{}'",
            manifest.id
        ));
    }
    if manifest.files.is_empty()
        || manifest.files.len() > MAX_CHECKPOINT_FILES
        || manifest
            .files
            .iter()
            .try_fold(0u64, |n, f| n.checked_add(f.size))
            != Some(manifest.total_bytes)
    {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' has an invalid file index"
        ));
    }
    if manifest.checkpoint != format!("checkpoints/{}", manifest.generation) {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' has an unexpected checkpoint reference"
        ));
    }
    if manifest.state != STATE_PARKED {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' is in state '{}'",
            manifest.state
        ));
    }
    if !dir.join(&manifest.checkpoint).starts_with(dir) {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' checkpoint escapes its directory"
        ));
    }
    Ok(())
}

fn read_generation(dir: &Path) -> Res<u64> {
    let path = dir.join(GENERATION_FILE);
    let Some(bytes) = read_bounded(&path)? else {
        return Ok(0);
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| format!("INVALID_STATE: {} is not UTF-8: {e}", path.display()))?;
    text.trim()
        .parse::<u64>()
        .map_err(|e| format!("INVALID_STATE: {} is corrupt: {e}", path.display()))
}

fn read_bounded(path: &Path) -> Res<Option<Vec<u8>>> {
    let mut file = match open_no_follow(path, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "INVALID_STATE: {} is not a regular file",
            path.display()
        ));
    }
    if !user_owns(&meta) || !is_owner_private(&meta) {
        return Err(format!(
            "INVALID_STATE: {} is not owner-private",
            path.display()
        ));
    }
    if meta.len() > MANIFEST_MAX_BYTES {
        return Err(format!(
            "INVALID_STATE: {} is larger than the metadata limit",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    Read::by_ref(&mut file)
        .take(MANIFEST_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if bytes.len() as u64 > MANIFEST_MAX_BYTES {
        return Err(format!(
            "INVALID_STATE: {} grew past the metadata limit while reading",
            path.display()
        ));
    }
    Ok(Some(bytes))
}

fn nonce() -> u64 {
    NONCE.fetch_add(1, Ordering::Relaxed)
}

// -- checkpoint payload ------------------------------------------------------

fn scan_tree(dir: &Path, fix: bool) -> Res<Vec<FileEntry>> {
    let mut files = Vec::new();
    walk_tree(dir, "", 0, fix, &mut files)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn walk_tree(
    dir: &Path,
    prefix: &str,
    depth: usize,
    fix: bool,
    out: &mut Vec<FileEntry>,
) -> Res<()> {
    if depth > MAX_REL_DEPTH {
        return Err(format!(
            "INVALID_STATE: checkpoint {} nests deeper than {MAX_REL_DEPTH} directories",
            dir.display()
        ));
    }
    let mut entries = fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .collect::<io::Result<Vec<_>>>()
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry
            .file_name()
            .to_str()
            .ok_or_else(|| {
                format!(
                    "INVALID_STATE: checkpoint {} has a non-UTF-8 file name",
                    dir.display()
                )
            })?
            .to_string();
        check_component(&name)?;
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
        let kind = meta.file_type();
        if kind.is_symlink() {
            return Err(format!(
                "INVALID_STATE: checkpoint {} contains the symlink {rel}",
                dir.display()
            ));
        } else if kind.is_dir() {
            if fix {
                set_mode(&path, 0o700)?;
            }
            walk_tree(&path, &rel, depth + 1, fix, out)?;
            if fix {
                sync(&path)?;
            }
        } else if kind.is_file() {
            if !user_owns(&meta) {
                return Err(format!(
                    "INVALID_STATE: checkpoint file {} is not owned by this user",
                    path.display()
                ));
            }
            if fix {
                set_mode(&path, 0o600)?;
            }
            let (size, checksum) = hash_file(&path, fix)?;
            out.push(FileEntry {
                path: rel,
                size,
                checksum,
            });
            if out.len() > MAX_CHECKPOINT_FILES {
                return Err(format!(
                    "INVALID_STATE: checkpoint has more than {MAX_CHECKPOINT_FILES} files"
                ));
            }
        } else {
            return Err(format!(
                "INVALID_STATE: checkpoint {} contains the special file {rel}",
                dir.display()
            ));
        }
    }
    Ok(())
}

fn check_component(name: &str) -> Res<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(format!(
            "INVALID_STATE: checkpoint has an unsafe file name {name:?}"
        ));
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Res<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("cannot make {} owner-private: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn hash_file(path: &Path, sync: bool) -> Res<(u64, String)> {
    let mut file =
        open_no_follow(path, sync).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut hash = FNV_OFFSET;
    let mut size: u64 = 0;
    let mut buffer = [0u8; IO_CHUNK];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        for byte in &buffer[..read] {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        size += read as u64;
    }
    if sync {
        file.sync_all()
            .map_err(|e| format!("cannot fsync {}: {e}", path.display()))?;
    }
    Ok((size, format!("{hash:016x}")))
}

fn checkpoint_dir(dir: &Path, id: &str, manifest: &Manifest) -> Res<PathBuf> {
    let checkpoint = dir.join(format!("checkpoints/{}", manifest.generation));
    let meta = fs::symlink_metadata(&checkpoint).map_err(|e| {
        integrity(
            id,
            format!("checkpoint {} is unavailable: {e}", checkpoint.display()),
        )
    })?;
    if !meta.file_type().is_dir() {
        return Err(integrity(
            id,
            format!("checkpoint {} is not a directory", checkpoint.display()),
        ));
    }
    Ok(checkpoint)
}

fn verify_checkpoint(dir: &Path, id: &str, manifest: &Manifest) -> Res<PathBuf> {
    let checkpoint = checkpoint_dir(dir, id, manifest)?;
    let files = scan_tree(&checkpoint, false).map_err(|e| {
        integrity(
            id,
            format!("checkpoint {} cannot be read: {e}", checkpoint.display()),
        )
    })?;
    if files.len() != manifest.files.len() {
        return Err(integrity(
            id,
            format!(
                "checkpoint has {} files, manifest lists {}",
                files.len(),
                manifest.files.len()
            ),
        ));
    }
    let mut total = 0u64;
    for (got, want) in files.iter().zip(manifest.files.iter()) {
        total = total.saturating_add(got.size);
        if got.path != want.path || got.size != want.size || got.checksum != want.checksum {
            return Err(integrity(
                id,
                format!(
                    "checkpoint file '{}' does not match its manifest",
                    want.path
                ),
            ));
        }
    }
    if total != manifest.total_bytes {
        return Err(integrity(
            id,
            format!(
                "checkpoint holds {total} bytes, manifest records {}",
                manifest.total_bytes
            ),
        ));
    }
    Ok(checkpoint)
}

fn integrity(id: &str, detail: impl std::fmt::Display) -> String {
    format!("SESSION_RESTORE_FAILED: parked session '{id}' failed integrity check: {detail}")
}

// -- Accounting and collection

fn scan_entries(root: &Path) -> Res<Vec<Entry>> {
    scan_entries_with(root, &mut Vec::new())
}

/// One pass over committed sessions. A session whose manifest cannot be read
/// or validated is quarantined: reported, and never repaired or collected, so
/// it cannot block unrelated sessions.
fn scan_entries_with(root: &Path, quarantined: &mut Vec<(String, String)>) -> Res<Vec<Entry>> {
    let logical = logical_root(root);
    let entries = match fs::read_dir(&logical) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot scan {}: {e}", logical.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot scan {}: {e}", logical.display()))?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if validate_session_id(id).is_err() {
            continue;
        }
        let dir = entry.path();
        if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            continue;
        }
        match read_entry(&dir, id) {
            Ok(Some(manifest)) => out.push(Entry {
                id: id.to_string(),
                manifest,
            }),
            Ok(None) => {}
            Err(e) => quarantined.push((id.to_string(), e)),
        }
    }
    Ok(out)
}

/// Committed parked ids and the quarantined sessions (id, reason), from one
/// scan. Quarantined sessions are left untouched.
pub(crate) struct Inventory {
    pub parked: Vec<String>,
    pub quarantined: Vec<(String, String)>,
}

pub(crate) fn inventory(root: &Path) -> Res<Inventory> {
    let mut quarantined = Vec::new();
    let mut parked: Vec<_> = scan_entries_with(root, &mut quarantined)?
        .into_iter()
        .map(|e| e.id)
        .collect();
    parked.sort();
    quarantined.sort();
    Ok(Inventory {
        parked,
        quarantined,
    })
}

/// The validated manifest of one session directory; None if it has none.
fn read_entry(dir: &Path, id: &str) -> Res<Option<Manifest>> {
    let Some(manifest) = read_manifest_opt(dir)? else {
        return Ok(None);
    };
    check_manifest(dir, id, &manifest)?;
    Ok(Some(manifest))
}

fn gc_locked(root: &Path, limits: &Limits, incoming: &str, need: u64) -> Res<()> {
    cleanup_orphans(root)?;
    let mut entries = scan_entries(root)?;
    entries.retain(|e| e.id != incoming);
    entries.sort_by_key(|e| (e.manifest.updated_at, e.id.clone()));
    let now = now_secs();
    if limits.max_bytes > 0 && need > limits.max_bytes {
        return Err(format!(
            "SESSION_CAPACITY: checkpoint needs {need} bytes, larger than the entire parking budget of {}",
            limits.max_bytes
        ));
    }
    let mut used = entries
        .iter()
        .fold(0u64, |sum, e| sum.saturating_add(e.manifest.total_bytes));
    let mut evicted = Vec::new();
    // Apply expiry before displacing any unexpired session for space.
    for reason in ["retention expired", "storage limit"] {
        for entry in &entries {
            let m = &entry.manifest;
            if reason == "retention expired" {
                if limits.ttl_secs == 0 || now < m.updated_at.saturating_add(limits.ttl_secs) {
                    continue;
                }
            } else {
                if limits.max_bytes == 0 || used.saturating_add(need) <= limits.max_bytes {
                    break;
                }
                if m.protected || evicted.contains(&entry.id) {
                    continue;
                }
            }
            if evict(root, entry, reason)? {
                used = used.saturating_sub(m.total_bytes);
                evicted.push(entry.id.clone());
            }
        }
    }
    if limits.max_bytes > 0 && used.saturating_add(need) > limits.max_bytes {
        return Err(format!(
            "SESSION_CAPACITY: parking budget {} bytes, {used} used, {need} needed. Save and close a protected session or increase max_parked_bytes.",
            limits.max_bytes
        ));
    }
    Ok(())
}

fn try_session_lock(root: &Path, id: &str) -> Res<Option<FileLock>> {
    FileLock::try_acquire(&locks_dir(root)?.join(format!("{id}.lock"))).map_err(|e| e.to_string())
}

/// Collection holds budget and must never wait on a particular owner.
fn cleanup_orphans(root: &Path) -> Res<()> {
    let logical = logical_root(root);
    for entry in fs::read_dir(&logical).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else { continue };
        if validate_session_id(id).is_err()
            || !entry.file_type().map_err(|e| e.to_string())?.is_dir()
        {
            continue;
        }
        let Some(_lock) = try_session_lock(root, id)? else {
            continue;
        };
        let dir = entry.path();
        let manifest = match read_entry(&dir, id) {
            Ok(manifest) => manifest,
            // Quarantine: a broken manifest is never repaired or collected.
            Err(_) => continue,
        };
        // An orphan cleanup failure is local, just as it is immediately
        // after publish. Retry on a later sweep without blocking other ids.
        report_cleanup(id, cleanup_staging(&dir));
        report_cleanup(
            id,
            match manifest {
                Some(m) => cleanup_other_checkpoints(&dir, m.generation),
                None => remove_tree(&dir.join("checkpoints")),
            },
        );
    }
    Ok(())
}

fn evict(root: &Path, entry: &Entry, reason: &str) -> Res<bool> {
    let id = &entry.id;
    let Some(_logical) =
        FileLock::try_acquire(&crate::logical::lock_path(root, id)?).map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    let Some(_lock) = try_session_lock(root, id)? else {
        return Ok(false);
    };
    let dir = session_dir(root, id)?;
    // A manifest that broke after the scan is quarantined, never collected.
    let Ok(Some(manifest)) = read_manifest_opt(&dir) else {
        return Ok(false);
    };
    if manifest.generation != entry.manifest.generation
        || check_manifest(&dir, id, &manifest).is_err()
        || crate::probe(&crate::life_lock_path(root, id)).is_alive()
    {
        return Ok(false);
    }
    let tombstone =
        serde_json::json!({"reason":reason,"generation":manifest.generation,"at":now_secs()});
    durable::write_atomic(&dir.join("expired.json"), tombstone.to_string().as_bytes())
        .map_err(|e| e.to_string())?;
    crate::receipt::close_locked(root, id)?;
    durable::remove_file(&dir.join(MANIFEST_FILE)).map_err(|e| format!("evict {id}: {e}"))?;
    remove_tree(&dir.join("checkpoints"))?;
    sync(&dir)?;
    Ok(true)
}

fn cleanup_staging(dir: &Path) -> Res<()> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".staging-") {
            remove_tree(&entry.path())?;
        } else if name.starts_with(".ba-write-") {
            durable::remove_file(&entry.path()).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn cleanup_other_checkpoints(dir: &Path, keep_generation: u64) -> Res<()> {
    let checkpoints = dir.join("checkpoints");
    let keep = keep_generation.to_string();
    for entry in fs::read_dir(&checkpoints).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_name() != keep.as_str() {
            remove_tree(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::thread;

    fn temp_root() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ba-parking-{}-{}", std::process::id(), nonce()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn limits(max_bytes: u64, ttl_secs: u64) -> Limits {
        Limits {
            max_bytes,
            ttl_secs,
        }
    }

    fn scene(dir: &Path, bytes: &[u8]) -> Result<Value, String> {
        fs::write(dir.join("scene.blend"), bytes).unwrap();
        Ok(
            json!({"file": "/tmp/shot.blend", "dirty": false, "jobs": [{"id": "j1", "state": "completed"}]}),
        )
    }

    fn commit_scene(root: &Path, id: &str, limits: Limits, protected: bool, bytes: &[u8]) {
        commit_with(root, id, limits, protected, |dir| scene(dir, bytes)).unwrap();
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn session(root: &Path, id: &str) -> PathBuf {
        root.join("sessions/logical").join(id)
    }

    fn age_manifest(root: &Path, id: &str, age_secs: u64) {
        let path = session(root, id).join("manifest.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["updated_at"] = json!(now_secs().saturating_sub(age_secs));
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn manifest(root: &Path, id: &str) -> Value {
        let path = session(root, id).join("manifest.json");
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap()
    }

    #[test]
    fn commit_round_trips_payload_and_metadata() {
        let root = temp_root();
        commit(&root, "shot04", &BaConfig::default(), false, |dir| {
            fs::write(dir.join("scene.blend"), b"scene").unwrap();
            fs::write(dir.join("sidecar.bin"), b"px").unwrap();
            Ok(json!({
                "file": "",
                "pins": ["dirty-pixels"],
                "jobs": [{"id": "j9", "state": "completed", "result": {"path": "/tmp/o.png"}}]
            }))
        })
        .unwrap();

        let (checkpoint, metadata) = parked(&root, "shot04").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/1"), "{checkpoint:?}");
        assert_eq!(metadata["jobs"][0]["id"], "j9");
        assert_eq!(metadata["jobs"][0]["result"]["path"], "/tmp/o.png");
        assert_eq!(fs::read(checkpoint.join("scene.blend")).unwrap(), b"scene");
        assert_eq!(fs::read(checkpoint.join("sidecar.bin")).unwrap(), b"px");
        assert_eq!(list(&root).unwrap(), vec!["shot04".to_string()]);

        #[cfg(unix)]
        let dir = session(&root, "shot04");
        #[cfg(unix)]
        {
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join("manifest.json")), 0o600);
            assert_eq!(mode(&checkpoint.join("scene.blend")), 0o600);
        }
        assert!(manifest(&root, "shot04")["protected"].as_bool().unwrap());
        assert_eq!(usage(&root, &BaConfig::default()).unwrap().bytes, 7);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn commit_replaces_generation_and_drops_old_payload() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"one");
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"two");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/2"), "{checkpoint:?}");
        assert!(!session(&root, "a").join("checkpoints/1").exists());
        assert_eq!(fs::read(checkpoint.join("scene.blend")).unwrap(), b"two");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resume_releases_the_entire_storage_budget() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"one");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        resumed(&root, "a").unwrap();
        assert!(parked(&root, "a").unwrap().is_none());
        assert!(list(&root).unwrap().is_empty());
        assert!(!checkpoint.exists());
        assert!(!session(&root, "a").join(MANIFEST_FILE).exists());
        assert_eq!(usage(&root, &BaConfig::default()).unwrap().bytes, 0);

        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"two");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/2"), "{checkpoint:?}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn close_forgets_checkpoint_and_generation_advances() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"one");
        close(&root, "a").unwrap();
        assert!(parked(&root, "a").unwrap().is_none());
        assert!(list(&root).unwrap().is_empty());
        assert!(!session(&root, "a").join("manifest.json").exists());
        assert!(!session(&root, "a").join("checkpoints").exists());

        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"two");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/2"), "{checkpoint:?}");
        close(&root, "a").unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn budget_collects_oldest_unprotected_first() {
        let root = temp_root();
        commit_scene(&root, "old", limits(7, 0), false, b"aaaa");
        commit_scene(&root, "new", limits(7, 0), false, b"bbbb");
        assert!(parked(&root, "old").unwrap().is_none());
        assert!(parked(&root, "new").unwrap().is_some());
        assert_eq!(list(&root).unwrap(), vec!["new".to_string()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn zero_budget_disables_parking() {
        let root = temp_root();
        let err = commit_with(&root, "a", limits(0, 0), false, |dir| scene(dir, b"x")).unwrap_err();
        assert!(err.contains("disabled"), "{err}");
        assert!(parked(&root, "a").unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn quota_alone_cannot_discard_unsaved_work() {
        let root = temp_root();
        commit_scene(&root, "dirty", limits(7, 0), true, b"aaaa");
        let err =
            commit_with(&root, "new", limits(7, 0), false, |dir| scene(dir, b"bbbb")).unwrap_err();
        assert!(err.contains("SESSION_CAPACITY"), "{err}");
        assert!(parked(&root, "dirty").unwrap().is_some());
        assert_eq!(list(&root).unwrap(), vec!["dirty".to_string()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn metadata_dirty_forces_protection() {
        let root = temp_root();
        commit_with(&root, "a", limits(u64::MAX, 0), false, |dir| {
            fs::write(dir.join("scene.blend"), b"x").unwrap();
            Ok(json!({"file": "/tmp/a.blend", "dirty": true}))
        })
        .unwrap();
        assert!(manifest(&root, "a")["protected"].as_bool().unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expiry_releases_protected_space_and_records_why() {
        let root = temp_root();
        commit_scene(&root, "expired", limits(u64::MAX, 10), false, b"aaaa");
        age_manifest(&root, "expired", 100);
        commit_scene(&root, "keep", limits(u64::MAX, 10), true, b"bbbb");
        age_manifest(&root, "keep", 100);
        commit_scene(&root, "fresh", limits(u64::MAX, 10), false, b"cccc");
        assert!(parked(&root, "expired").unwrap().is_none());
        assert!(parked(&root, "keep").unwrap().is_none());
        let why = fs::read_to_string(session(&root, "keep").join("expired.json")).unwrap();
        assert!(why.contains("retention expired"));
        let manager = crate::SessionManager::new(Some(root.clone()), BaConfig::default());
        let failed = manager
            .ensure_running("keep")
            .expect_err("expired session started blank");
        assert!(failed.to_string().contains("retention expired"), "{failed}");
        assert!(expiry(&root, "keep").unwrap().is_some());
        acknowledge_expiry(&root, "keep").unwrap();
        assert_eq!(worker_gpu(&root, "keep").unwrap(), None);
        assert!(parked(&root, "fresh").unwrap().is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_checkpoint_fails_closed() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"abcd");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        fs::write(checkpoint.join("scene.blend"), b"abce").unwrap();
        let err = parked(&root, "a").unwrap_err();
        assert!(err.contains("SESSION_RESTORE_FAILED"), "{err}");
        assert_eq!(list(&root).unwrap(), vec!["a".to_string()]);
        close(&root, "a").unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_checkpoint_fails_closed() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"abcd");
        fs::remove_dir_all(session(&root, "a").join("checkpoints")).unwrap();
        let err = parked(&root, "a").unwrap_err();
        assert!(err.contains("SESSION_RESTORE_FAILED"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn listing_never_deletes_an_expired_checkpoint() {
        let root = temp_root();
        commit_scene(&root, "shot", limits(8, 1), true, b"abcd");
        age_manifest(&root, "shot", 100000);
        assert_eq!(
            crate::logical::list(&root).unwrap()["sessions"],
            json!(["shot"])
        );
        assert!(parked(&root, "shot").unwrap().is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_receipt_invalidation_retains_the_parked_scene() {
        let root = temp_root();
        commit_scene(&root, "shot", limits(8, 1), true, b"abcd");
        age_manifest(&root, "shot", 100);
        fs::create_dir_all(root.join("receipts/closed-shot")).unwrap();
        let err =
            commit_with(&root, "next", limits(8, 1), false, |dir| scene(dir, b"x")).unwrap_err();
        assert!(err.contains("closed-shot"), "{err}");
        assert!(parked(&root, "shot").unwrap().is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_and_symlinked_payloads_are_rejected() {
        let root = temp_root();
        let err = commit_with(&root, "empty", limits(u64::MAX, 0), false, |_dir| {
            Ok(json!({}))
        })
        .unwrap_err();
        assert!(err.contains("no checkpoint files"), "{err}");
        assert!(parked(&root, "empty").unwrap().is_none());

        #[cfg(unix)]
        {
            let err = commit_with(&root, "linked", limits(u64::MAX, 0), false, |dir| {
                std::os::unix::fs::symlink("/etc/hostname", dir.join("scene.blend")).unwrap();
                Ok(json!({"file": "/tmp/x.blend"}))
            })
            .unwrap_err();
            assert!(err.contains("symlink"), "{err}");
            assert!(parked(&root, "linked").unwrap().is_none());
            let leftovers = fs::read_dir(session(&root, "linked"))
                .unwrap()
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .map(|name| name.starts_with(".staging-"))
                        .unwrap_or(false)
                })
                .count();
            assert_eq!(leftovers, 0);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_commits_get_distinct_generations() {
        let root = temp_root();
        let mut workers = Vec::new();
        for _ in 0..6 {
            let root = root.clone();
            workers.push(thread::spawn(move || {
                commit_with(&root, "race", limits(u64::MAX, 0), false, |dir| {
                    fs::write(dir.join("scene.blend"), vec![b'x'; 32]).unwrap();
                    Ok(json!({"file": "/tmp/race.blend", "dirty": false}))
                })
            }));
        }
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
        let (checkpoint, _) = parked(&root, "race").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/6"), "{checkpoint:?}");
        assert_eq!(manifest(&root, "race")["generation"], 6);
        assert_eq!(
            fs::read_dir(session(&root, "race").join("checkpoints"))
                .unwrap()
                .count(),
            1
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn list_is_sorted() {
        let root = temp_root();
        commit_scene(&root, "b", limits(u64::MAX, 0), false, b"b");
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"a");
        assert_eq!(list(&root).unwrap(), vec!["a".to_string(), "b".to_string()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parked_job_lock_preserves_busy_and_cancel_codes() {
        use crate::process::WaitBudget;
        use std::sync::atomic::AtomicBool;
        let root = temp_root();
        let _held = session_lock(&root, "shot").unwrap();
        for (cancelled, expected) in [(false, "SERVER_BUSY: "), (true, "JOB_CANCELLED: ")] {
            let err = WaitBudget::new(0)
                .run(AtomicBool::new(cancelled).into(), || {
                    job_document(&root, "shot")
                })
                .unwrap_err();
            assert!(err.starts_with(expected), "{err}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cleanup_failure_after_publish_cannot_reopen_the_old_owner() {
        let root = temp_root();
        let dir = session(&root, "shot");
        commit_scene(&root, "shot", limits(1024, 0), true, b"old");
        // A file where the cleaner expects an old directory. The commit
        // holds this session's lock, so GC skips it until after publication.
        let obstruction = dir.join("checkpoints/stray");
        fs::write(&obstruction, b"not a directory").unwrap();
        let outcome = commit_with(&root, "shot", limits(1024, 0), true, |d| {
            scene(d, b"edited")
        });
        assert!(obstruction.exists(), "cleanup did not hit the obstruction");
        let (payload, _) = parked(&root, "shot").unwrap().unwrap();
        assert_eq!(fs::read(payload.join("scene.blend")).unwrap(), b"edited");
        outcome.expect("actor would resume serving after the manifest committed");
        commit_scene(&root, "unrelated", limits(1024, 0), true, b"other");
        // Similarly a successful wake must not be discarded after unlink.
        fs::write(dir.join(".staging-invalid"), b"not a directory").unwrap();
        resumed(&root, "shot").unwrap();
        assert!(!is_parked(&root, "shot").unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn offline_job_reads_only_verified_state_but_wake_checks_every_file() {
        let root = temp_root();
        commit_with(&root, "shot", limits(4096, 0), true, |dir| {
            let state = json!({"job_history":{"views":[{"job_id":"j1","state":"succeeded"}]}});
            fs::write(dir.join("state.json"), state.to_string()).unwrap();
            scene(dir, b"edited")
        })
        .unwrap();
        let payload = session(&root, "shot").join("checkpoints/1");
        fs::remove_file(payload.join("scene.blend")).unwrap();
        let wait = || {
            job_streaming(
                &root,
                "shot",
                "job.wait",
                &json!({"job_id":"j1"}),
                &mut |_| {},
            )
        };
        assert_eq!(wait().unwrap()["state"], "succeeded");
        assert!(document(&root, "shot").is_err());
        let state = payload.join("state.json");
        let data = fs::read_to_string(&state)
            .unwrap()
            .replace("succeeded", "cancelled");
        fs::write(state, data).unwrap();
        assert!(wait().unwrap_err().contains("state.json"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_manifest_is_quarantined_without_blocking_others() {
        let root = temp_root();
        commit_scene(&root, "good", limits(u64::MAX, 0), false, b"abcd");
        commit_scene(&root, "bad", limits(u64::MAX, 0), false, b"efgh");
        let manifest_path = session(&root, "bad").join(MANIFEST_FILE);
        let checkpoint = session(&root, "bad").join("checkpoints/1");
        fs::write(&manifest_path, b"{not json").unwrap();

        assert_eq!(list(&root).unwrap(), vec!["good".to_string()]);
        let usage = usage(&root, &BaConfig::default()).unwrap();
        assert_eq!((usage.bytes, usage.parked), (4, 1));
        let listed = crate::logical::list(&root).unwrap();
        assert_eq!(listed["sessions"], json!(["good"]));
        assert_eq!(listed["quarantined"][0]["session"], "bad");
        assert!(
            listed["quarantined"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("corrupt")
        );
        assert!(parked(&root, "bad").unwrap_err().contains("corrupt"));
        let broken = inventory(&root).unwrap().quarantined;
        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].0, "bad");
        assert!(broken[0].1.contains("corrupt"), "{broken:?}");
        assert_eq!(inventory(&root).unwrap().parked, vec!["good".to_string()]);

        // Collection and later commits skip the broken session, and leave it alone.
        commit_scene(&root, "later", limits(u64::MAX, 0), false, b"ijkl");
        assert_eq!(
            list(&root).unwrap(),
            vec!["good".to_string(), "later".to_string()]
        );
        assert_eq!(fs::read(&manifest_path).unwrap(), b"{not json");
        assert!(checkpoint.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn manifest_naming_another_session_is_quarantined() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"aaaa");
        commit_scene(&root, "b", limits(u64::MAX, 0), false, b"bbbb");
        let path = session(&root, "b").join(MANIFEST_FILE);
        let mut value = manifest(&root, "b");
        value["id"] = json!("a");
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        assert_eq!(list(&root).unwrap(), vec!["a".to_string()]);
        let Inventory {
            parked: ids,
            quarantined: broken,
        } = inventory(&root).unwrap();
        assert_eq!(ids, vec!["a".to_string()]);
        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].0, "b");
        assert!(broken[0].1.contains("names"), "{broken:?}");
        assert_eq!(manifest(&root, "b")["id"], "a");
        assert!(session(&root, "b").join("checkpoints/1").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
