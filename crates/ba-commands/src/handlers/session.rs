use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use ba_spec::ResetSpec;
use blender_sys::{BA_ERR_NOT_FOUND, ShimError};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// Milliseconds on [`clock`] when this session last finished work for a client.
static LAST_WORK_MS: AtomicU64 = AtomicU64::new(0);

/// Threads running work for a client right now (the actor's command or job). A
/// client asking meanwhile is told the session is not idle: a render that has been
/// running for minutes is not an idle session holding the GPU.
static WORKING: Mutex<Vec<ThreadId>> = Mutex::new(Vec::new());

fn clock() -> &'static Instant {
    static CLOCK: OnceLock<Instant> = OnceLock::new();
    CLOCK.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    clock().elapsed().as_millis() as u64
}

/// Note that the session last finished work for a client: a command ran on the actor
/// or a job finished. The daemon's idle shutdown and `idle_seconds` measure from here.
///
/// Liveness and monitoring calls are deliberately not work: `session.ping`,
/// `config.get` and `job.*` are answered on the control plane and
/// never reach this, so polling `ba daemon status` / `ba daemon list` neither keeps
/// an unused session (and its VRAM) alive nor reports it as freshly used.
pub fn mark_work() {
    LAST_WORK_MS.store(now_ms(), Ordering::SeqCst);
}

/// Work started on this thread: a command or a job. `idle_seconds` reads 0 for as
/// long as it runs, and after it finishes the idle window starts at that moment.
pub fn work_started() {
    WORKING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(std::thread::current().id());
}

/// The work `work_started` announced on this thread finished.
pub fn work_finished() {
    mark_work();
    let me = std::thread::current().id();
    let mut working = WORKING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(index) = working.iter().position(|id| *id == me) {
        working.remove(index);
    }
}

fn busy_elsewhere() -> bool {
    let me = std::thread::current().id();
    WORKING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|id| *id != me)
}

/// Whether a command or job is running on a thread other than the caller's.
pub fn working() -> bool {
    busy_elsewhere()
}

/// How long this session has been idle: no command and no job since then, and 0 while
/// one is running (the thread running it reports the gap before it, so `session.info`
/// still answers how long it had been unused).
pub fn idle_for() -> Duration {
    if busy_elsewhere() {
        return Duration::ZERO;
    }
    Duration::from_millis(now_ms().saturating_sub(LAST_WORK_MS.load(Ordering::SeqCst)))
}

/// The network filesystem the daemon's runtime folder is on, when it is one (set at start).
static RUNTIME_FS: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Record the network filesystem the runtime folder is on (None: a local one), for session.info.
pub fn set_runtime_fs(fs: Option<String>) {
    let _ = RUNTIME_FS.set(fs);
}

/// [`idle_for`] in seconds, rounded like `uptime_s`.
pub fn idle_seconds() -> f64 {
    (idle_for().as_secs_f64() * 1000.0).round() / 1000.0
}

/// The hint on a refused operator.
pub const OP_REFUSED_HINT: &str = "Blender's own operators work, except those that can run code or Python files, enable add-ons, change preferences or start programs: for those, use Baku's commands, D and C.";

pub fn map_shim_err(e: ShimError) -> CommandError {
    if e.code == blender_sys::BA_ERR_OP_REFUSED {
        return CommandError::new(ErrorCode::ValidationError, e.message).with_hint(OP_REFUSED_HINT);
    }
    let code = match e.code {
        BA_ERR_NOT_FOUND => ErrorCode::NotFound,
        2 => ErrorCode::ValidationError,
        4 => ErrorCode::InvalidState,
        6 => ErrorCode::DriverUnsafe,
        _ => ErrorCode::BlenderError,
    };
    CommandError::new(code, e.message)
}

fn handle_ping(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let init_gpu = params
        .get("init_gpu")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if init_gpu {
        if !ctx.engine.gpu_enabled() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "init_gpu needs the GPU, but this daemon was started without GPU init (gpu = false)",
            )
            .with_hint(crate::handlers::render::GPU_OPT_IN_HINT));
        }
        let raw = ctx.engine.gpu_info_json().map_err(|e| {
            crate::handlers::gpu::remember_init_error(e.message.clone());
            map_shim_err(e)
        })?;
        crate::handlers::gpu::remember_info(&serde_json::from_str(&raw).unwrap_or(json!({})));
    }
    let gpu = crate::handlers::gpu::state(ctx.engine.gpu_enabled(), false);
    Ok(json!({
        "pong": true,
        "session_id": ctx.state.session_id,
        "blender_version": ctx.engine.version(),
        "uptime_s": (ctx.state.started_at.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        "idle_seconds": idle_seconds(),
        "gpu": gpu,
        "stopping": crate::handlers::jobs::stopping(),
        "protocol": ba_protocol::PROTOCOL_VERSION,
    }))
}

fn handle_info(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    // bpy.data.filepath is the only place the session's file lives: nothing caches a copy that
    // could drift from it (a snapshot or rollback opens a copy and puts the session's back).
    let filepath = ctx.engine.file_path();
    let mut info = json!({
        "session_id": ctx.state.session_id,
        "pid": std::process::id(),
        "blender_version": ctx.engine.version(),
        "uptime_s": (ctx.state.started_at.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        "idle_seconds": idle_seconds(),
        "gpu": crate::handlers::gpu::state(ctx.engine.gpu_enabled(), false),
        "command_count": ctx.state.command_count,
        "registered_commands": ctx.registered_commands.len(),
        "commands": ctx.registered_commands,
        "dirty": ctx.state.dirty,
        "filepath": filepath,
        "current_snapshot": ctx.state.current_snapshot,
        "snapshots_count": ctx.state.snapshots.len(),
        "snapshots": crate::handlers::snapshot::snapshot_rows(ctx.state),
        "build": build_info(),
    });
    if let Some(file) = saved_file_state(&filepath) {
        info["file"] = file;
    }
    // Reported, never blocking: session liveness is a flock in the runtime folder, which a
    // network filesystem only emulates.
    if let Some(Some(fs)) = RUNTIME_FS.get() {
        info["runtime_fs"] = json!(fs);
    }
    if params.get("digest").and_then(Value::as_bool) == Some(true) {
        info["digest"] = scene_digest(ctx)?;
    }
    Ok(info)
}

/// Size and modification time of the .blend this session has open, read with one stat and
/// without touching the scene: an agent compares them with what it saw to tell whether
/// anything (another session, another tool) saved over the file since it last read it.
/// None when the session has no file or the path is gone.
fn saved_file_state(path: &str) -> Option<Value> {
    if path.is_empty() {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some(json!({"size": meta.len(), "mtime": (mtime * 1e6).round() / 1e6}))
}

/// The contact-sheet tile cache's content digest of the scene (crate::blend_digest): one
/// hash for the scene and one per camera digested on its own, as 16 hex digits.
fn scene_digest(ctx: &CommandContext<'_>) -> Result<Value, CommandError> {
    let cameras: Vec<String> = crate::handlers::scene::scene_view(ctx.engine)?
        .of_type("CAMERA")
        .into_iter()
        .map(|camera| camera.name.clone())
        .collect();
    let digest = crate::shots::scene_digest(ctx.engine, &ctx.state.scratch_dir, &cameras)
        .map_err(|message| CommandError::new(ErrorCode::BlenderError, message))?;
    let cameras: serde_json::Map<String, Value> = digest
        .cameras
        .iter()
        .filter(|(_, camera)| camera.isolated)
        .map(|(name, camera)| (name.clone(), json!(format!("{:016x}", camera.local))))
        .collect();
    Ok(json!({"scene": format!("{:016x}", digest.global), "cameras": cameras}))
}

/// Daemon version/commit/date and the loaded lib with the hash of the patch it was built from, which
/// the lib itself reports.
fn build_info() -> Value {
    let (version, commit, date) = crate::BUILD
        .get()
        .copied()
        .unwrap_or(("unknown", "unknown", "unknown"));
    let lib = blender_sys::loaded_lib_path();
    let lib_patch = blender_sys::lib_patch().map(|hash| hash.chars().take(12).collect::<String>());
    json!({
        "version": version,
        "commit": commit,
        "date": date,
        "lib": lib.to_string_lossy(),
        "lib_patch": lib_patch,
    })
}

fn handle_reset(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    // The same ResetSpec the pending-reset path describes, so a reset reply does not
    // depend on whether a daemon produced it.
    let reset = ResetSpec::from_params(params);
    ctx.engine
        .file_reset(reset.width, reset.height, reset.samples, reset.fps)
        .map_err(map_shim_err)?;
    if reset.clear_snapshots {
        ctx.state.clear_snapshots();
    }
    ctx.state.dirty = false;
    Ok(reset.result())
}

fn handle_open(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    // Already home-expanded by HandlerRegistry::dispatch.
    let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let objects = ctx
        .engine
        .file_open(Path::new(path))
        .map_err(map_shim_err)?;
    ctx.state.dirty = false;
    Ok(json!({"path": path, "object_count": objects}))
}

fn handle_save(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    // Already home-expanded by HandlerRegistry::dispatch.
    let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let copy = params
        .get("copy")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let compress = params
        .get("compress")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Some(parent) = Path::new(path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let bytes = ctx
        .engine
        .file_save(Path::new(path), copy, compress)
        .map_err(map_shim_err)?;
    if !copy {
        ctx.state.dirty = false;
    }
    let mut result = json!({"path": path, "bytes": bytes});
    if let Some(problems) = crate::handlers::scene::problems(reopen_loss_issues(ctx), None) {
        result["problems"] = problems;
    }
    Ok(result)
}

/// One kind of reopen loss the shim's "reopen_losses" reports, as its save warning.
struct LossKind {
    key: &'static str,
    code: &'static str,
    what: &'static str,
    /// The fix hint, given the first item listed.
    fix: fn(&Value) -> String,
    describe: fn(&Value) -> String,
}

/// An item as `Type 'name'`, plus its `field` when given.
fn loss_named(item: &Value, field: &str) -> String {
    let named = format!(
        "{} '{}'",
        item["type"].as_str().unwrap_or(""),
        item["name"].as_str().unwrap_or("")
    );
    match item.get(field).and_then(Value::as_str) {
        Some(value) if field == "copy_of" => format!("{named} (copy of '{value}')"),
        Some(value) => format!("{named} {value}"),
        None => named,
    }
}

const LOSS_KINDS: [LossKind; 4] = [
    LossKind {
        key: "override_copies",
        code: "override_copy_dropped",
        what: "copies of library-override data are dropped on reopen and their users get the \
               original override back",
        fix: |_| "make_local() the copy right after copy(), before assigning it".into(),
        describe: |item| loss_named(item, "copy_of"),
    },
    LossKind {
        key: "override_properties",
        code: "override_property_dropped",
        what: "custom properties of library overrides revert on reopen (not overridable, or not \
               in the library)",
        fix: |_| {
            "mark an existing one overridable before saving: \
             id.property_overridable_library_set('[\"name\"]', true); a new one is kept only on \
             local data (make_local()) or in the library"
                .into()
        },
        describe: |item| loss_named(item, "property"),
    },
    LossKind {
        key: "override_stale_operations",
        code: "override_stale_rule",
        what: "edits of library overrides revert on reopen, overruled by the override rule the \
               override was created with",
        fix: |item| {
            let quoted = |key: &str| Value::from(item[key].as_str().unwrap_or("")).to_string();
            format!(
                "Before saving, remove each rule listed, as for the first: const props = \
                 D.{}.get({}).override_library.properties; props.remove([...props].find((p) => \
                 p.rna_path === {})); the save then records the edit afresh.",
                item["collection"].as_str().unwrap_or(""),
                quoted("name"),
                quoted("property")
            )
        },
        describe: |item| loss_named(item, "property"),
    },
    LossKind {
        key: "missing_libraries",
        code: "missing_library",
        what: "linked libraries point to missing files, so their data is missing on reopen",
        fix: |_| "set Library.filepath to the file's location".into(),
        describe: |item| {
            format!(
                "'{}' ({})",
                item["name"].as_str().unwrap_or(""),
                item["filepath"].as_str().unwrap_or("")
            )
        },
    },
];

/// What reopening the file just written will not bring back (the shim's "reopen_losses"): one
/// warning per kind with its count and a few names, none when nothing is lost.
fn reopen_loss_issues(ctx: &CommandContext<'_>) -> Vec<Value> {
    let Some(losses) = ctx
        .engine
        .library_json("reopen_losses", &json!({"limit": 3}).to_string())
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    else {
        return Vec::new();
    };
    let mut issues = Vec::new();
    for kind in &LOSS_KINDS {
        let Some(loss) = losses.get(kind.key) else {
            continue;
        };
        let total = loss["total"].as_u64().unwrap_or(0);
        let items = loss["items"].as_array().cloned().unwrap_or_default();
        let mut listed: Vec<String> = items.iter().map(kind.describe).collect();
        if total > items.len() as u64 {
            listed.push(format!("{} more", total - items.len() as u64));
        }
        issues.push(json!({
            "severity": "warning",
            "code": kind.code,
            "object": items.first().and_then(|item| item["name"].as_str()),
            "count": total,
            "message": format!("{total} {}: {}", kind.what, listed.join(", ")),
            "fix_hint": items.first().map(kind.fix),
        }));
    }
    issues
}
fn handle_shutdown(ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    ctx.state.shutdown_requested = true;
    Ok(json!({"bye": true, "session_id": ctx.state.session_id, "pid": std::process::id()}))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("session.ping", handle_ping);
    reg.register("session.info", handle_info);
    reg.register("session.reset", handle_reset);
    reg.register("session.open", handle_open);
    reg.register("session.save", handle_save);
    reg.register("session.shutdown", handle_shutdown);
}
