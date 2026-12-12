//! `config.get` / `config.set`: inspect and persist BaConfig (RS-15).
//!
//! One config truth: every running daemon uses the config file as it is now. A daemon re-reads
//! it when it changes (checked before each command and while idle or queued for the GPU), so a
//! `persist: true` change from any session reaches every running daemon. `config.set` without
//! `persist` sets the keys for this session only: they stay over later file changes until the
//! session ends. The file (one agent's settings must not change the machine config for
//! everyone unless it persists them):
//!
//!   $BAKU_CONFIG
//!   $XDG_CONFIG_HOME/baku/config.json
//!   ~/.config/baku/config.json   (the default on Linux and other Unix)
//!   %APPDATA%\baku\config.json   (Windows)
//!
//! Only the keys a call changes are written: they are merged into the file's current
//! content (other keys, unknown ones included, stay as they are), so a daemon whose live
//! config came from defaults, the environment or another file never overwrites the
//! machine's settings. The file is replaced atomically with mode 0600. Environment
//! overrides (`BAKU_*`) win over the file and are listed by `config.get`.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::platform::OwnerOnly;
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// Every key accepted by `config.set`.
pub const KEYS: &[&str] = &[
    "gpu",
    "default_engine",
    "cycles_device",
    "cache_dir",
    "default_timeout_ms",
    "idle_shutdown_secs",
    "log_level",
    "shader_cache_size",
    "gpu_slots",
    "gpu_min_free_mib",
    "gpu_slot_prefix",
    "gpu_slots_for_cpu_renders",
    "gpu_priority",
    "script_max_source_bytes",
    "script_module_paths",
    "tasks",
];

/// Host policy keys: machine-wide limits read only from the host config file. `config.set`
/// rejects them (persistent or not), so no session can raise a shared limit; they are not
/// session overrides and no environment variable sets them.
pub const HOST_KEYS: &[&str] = ba_protocol::config::HOST_POLICY_KEYS;

/// Environment variable -> config key overrides, applied on top of the file.
pub const ENV_KEYS: &[(&str, &str)] = &[
    ("BAKU_GPU", "gpu"),
    ("BAKU_DEFAULT_ENGINE", "default_engine"),
    ("BAKU_CYCLES_DEVICE", "cycles_device"),
    ("BAKU_CACHE_DIR", "cache_dir"),
    ("BAKU_DEFAULT_TIMEOUT_MS", "default_timeout_ms"),
    ("BAKU_IDLE_SHUTDOWN_SECS", "idle_shutdown_secs"),
    ("BAKU_LOG_LEVEL", "log_level"),
    ("BAKU_SHADER_CACHE_SIZE", "shader_cache_size"),
    ("BAKU_GPU_SLOTS", "gpu_slots"),
    ("BAKU_GPU_MIN_FREE_MIB", "gpu_min_free_mib"),
    ("BAKU_GPU_SLOT_PREFIX", "gpu_slot_prefix"),
    (
        "BAKU_GPU_SLOTS_FOR_CPU_RENDERS",
        "gpu_slots_for_cpu_renders",
    ),
    ("BAKU_SCRIPT_MAX_SOURCE_BYTES", "script_max_source_bytes"),
    ("BAKU_SCRIPT_MODULE_PATHS", "script_module_paths"),
    ("BAKU_TASKS", "tasks"),
];

static PATH_OVERRIDE: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Point config loading/saving at `path` instead of the user default (used by
/// `ba-daemon --config` and by tests; `None` restores the default lookup).
pub fn set_config_path_override(path: Option<PathBuf>) {
    *PATH_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = path;
}

/// Config file currently in use: the override, else [`BaConfig::config_path`] (BAKU_CONFIG,
/// then the platform's user config directory), so every part of Baku reads one file.
pub fn config_path() -> PathBuf {
    if let Some(path) = PATH_OVERRIDE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return path;
    }
    BaConfig::config_path()
}

/// Where the effective config came from.
#[derive(Debug, Clone)]
pub struct ConfigStatus {
    pub path: PathBuf,
    pub exists: bool,
    pub parse_error: Option<String>,
    /// Keys in the file that are not config keys (removed or misspelt): ignored, the rest of the
    /// file applies.
    pub unknown_keys: Vec<String>,
    pub env_overrides: BTreeMap<String, String>,
    /// Config parsed from the file before applying environment overrides.
    pub file_config: Option<BaConfig>,
}

/// Load the config file, then apply `BAKU_*` environment overrides.
///
/// A missing file is normal (defaults). A malformed file is reported in the
/// status but never fails daemon startup: a broken config must not brick a
/// session the agent could otherwise fix with `config.set`.
pub fn load_config() -> (BaConfig, ConfigStatus) {
    load_config_from(config_path())
}

/// Load the config file at `path` (bypassing the process-global path lookup),
/// then apply `BAKU_*` environment overrides.
///
/// Handlers and the daemon use [`load_config`]; tests and callers that already
/// know which file to read use this, so they never share the global override.
pub fn load_config_from(path: PathBuf) -> (BaConfig, ConfigStatus) {
    let mut cfg = BaConfig::default();
    let mut exists = false;
    let mut parse_error = None;
    let mut unknown_keys = Vec::new();
    match fs::read_to_string(&path) {
        Ok(text) => {
            exists = true;
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
                unknown_keys = map
                    .keys()
                    .filter(|key| {
                        !KEYS.contains(&key.as_str()) && !HOST_KEYS.contains(&key.as_str())
                    })
                    .cloned()
                    .collect();
            }
            if !text.trim().is_empty() {
                match serde_json::from_str::<BaConfig>(&text) {
                    // Host policy is fail-closed: an unacceptable value is reported and its
                    // defaults (3 residents, 4 GiB, 24 h) apply, never an unrestricted one.
                    Ok(mut parsed) => match parsed.validate_host_policy() {
                        Ok(()) => cfg = parsed,
                        Err(reason) => {
                            parse_error =
                                Some(format!("host policy: {reason}; host policy defaults apply"));
                            parsed.reset_host_policy();
                            cfg = parsed;
                        }
                    },
                    Err(e) => parse_error = Some(e.to_string()),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => parse_error = Some(e.to_string()),
    }
    expand_config_paths(&mut cfg);
    let file_config = exists.then(|| cfg.clone());
    let env_overrides = apply_env_overrides(&mut cfg, |key| std::env::var(key).ok());
    (
        cfg,
        ConfigStatus {
            path,
            exists,
            parse_error,
            unknown_keys,
            env_overrides,
            file_config,
        },
    )
}

/// Apply `BAKU_*` overrides, returning the whole env names that were
/// recognised and applied.
pub fn apply_env_overrides(
    cfg: &mut BaConfig,
    lookup: impl Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut applied = BTreeMap::new();
    for (env_name, key) in ENV_KEYS {
        let Some(raw) = lookup(env_name) else {
            continue;
        };
        let Some(value) = parse_env_value(key, &raw) else {
            continue;
        };
        if apply_update(cfg, key, &value).is_ok() {
            if *key == "gpu" {
                cfg.gpu_env = Some(format!("{env_name}={}", raw.trim()));
            }
            applied.insert((*env_name).to_string(), raw);
        }
    }
    // Environment paths (~/cache, ~/gpu-slot, ~/modules) expand like command params.
    expand_config_paths(cfg);
    applied
}

/// Home-expand the path-valued keys of a config loaded from a file or the environment, the
/// way [`crate::expand_path_params`] does for command parameters.
fn expand_config_paths(cfg: &mut BaConfig) {
    if let Some(dir) = &mut cfg.cache_dir {
        *dir = ba_protocol::platform::expand_home(&dir.to_string_lossy());
    }
    if let Some(prefix) = &mut cfg.gpu_slot_prefix {
        *prefix = ba_protocol::platform::expand_home(&prefix.to_string_lossy());
    }
    for dir in &mut cfg.script_module_paths {
        *dir = ba_protocol::platform::expand_home(&dir.to_string_lossy());
    }
}

fn parse_env_value(key: &str, raw: &str) -> Option<Value> {
    match key {
        "script_module_paths" => Some(json!(
            std::env::split_paths(raw)
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        )),
        "default_timeout_ms"
        | "idle_shutdown_secs"
        | "shader_cache_size"
        | "gpu_slots"
        | "gpu_min_free_mib"
        | "script_max_source_bytes" => raw.trim().parse::<u64>().ok().map(|n| json!(n)),
        "gpu" => ba_protocol::GpuMode::parse(raw).map(ba_protocol::GpuMode::to_json),
        "gpu_slots_for_cpu_renders" | "tasks" => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(json!(true)),
            "0" | "false" | "no" | "off" => Some(json!(false)),
            _ => None,
        },
        "cache_dir" | "gpu_slot_prefix" => {
            if raw.trim().is_empty() {
                Some(Value::Null)
            } else {
                Some(json!(raw))
            }
        }
        _ => Some(json!(raw)),
    }
}

fn invalid(key: &str, reason: impl Into<String>) -> CommandError {
    CommandError::new(
        ErrorCode::ValidationError,
        format!("Invalid value for config.{}: {}", key, reason.into()),
    )
    .with_hint(format!(
        "config.set accepts {}; see 'ba describe config.set'.",
        KEYS.join(", ")
    ))
}

fn as_string(key: &str, value: &Value) -> Result<String, CommandError> {
    value
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| invalid(key, "expected a string"))
}

fn as_number(key: &str, value: &Value, min: u64, max: u64) -> Result<u64, CommandError> {
    let n = value
        .as_u64()
        .ok_or_else(|| invalid(key, "expected a non-negative integer"))?;
    if n < min || n > max {
        return Err(invalid(key, format!("expected {}..={}", min, max)));
    }
    Ok(n)
}

fn as_boolean(key: &str, value: &Value) -> Result<bool, CommandError> {
    value
        .as_bool()
        .ok_or_else(|| invalid(key, "expected a boolean"))
}

fn as_choice(key: &str, value: &Value, choices: &[&str]) -> Result<String, CommandError> {
    let raw = as_string(key, value)?;
    if let Some(choice) = choices.iter().find(|c| c.eq_ignore_ascii_case(&raw)) {
        return Ok((*choice).to_string());
    }
    Err(invalid(
        key,
        format!("expected one of {} (got '{}')", choices.join(", "), raw),
    ))
}

/// Validate and apply a single config key to `cfg` in memory.
pub fn apply_update(cfg: &mut BaConfig, key: &str, value: &Value) -> Result<(), CommandError> {
    match key {
        "gpu" => {
            cfg.gpu = ba_protocol::GpuMode::from_json(value)
                .ok_or_else(|| invalid(key, "expected \"auto\", true or false"))?
        }
        "default_engine" => {
            cfg.default_engine = as_choice(
                key,
                value,
                &["BLENDER_EEVEE", "CYCLES", "BLENDER_WORKBENCH"],
            )?
        }
        "cycles_device" => cfg.cycles_device = as_choice(key, value, ba_protocol::CYCLES_DEVICES)?,
        "script_module_paths" => {
            let list = value
                .as_array()
                .ok_or_else(|| invalid(key, "expected an array of directory paths"))?;
            // Paths arrive home-expanded (dispatch for config.set, expand_config_paths
            // for the file and environment).
            cfg.script_module_paths = list
                .iter()
                .map(|p| as_string(key, p).map(PathBuf::from))
                .collect::<Result<_, _>>()?;
        }
        "cache_dir" => {
            if value.is_null() {
                cfg.cache_dir = None;
            } else {
                cfg.cache_dir = Some(PathBuf::from(as_string(key, value)?));
            }
        }
        "default_timeout_ms" => cfg.default_timeout_ms = as_number(key, value, 1, 86_400_000)?,
        "idle_shutdown_secs" => cfg.idle_shutdown_secs = as_number(key, value, 0, 604_800)?,
        "log_level" => {
            cfg.log_level = as_choice(key, value, &["trace", "debug", "info", "warn", "error"])?
        }
        "shader_cache_size" => {
            cfg.shader_cache_size = as_number(
                key,
                value,
                0,
                ba_protocol::config::SHADER_CACHE_SIZE_CEILING,
            )?
        }
        "gpu_slots" => cfg.gpu_slots = as_number(key, value, 0, 64)? as usize,
        "gpu_min_free_mib" => cfg.gpu_min_free_mib = as_number(key, value, 0, 1_048_576)?,
        "gpu_slot_prefix" => {
            if value.is_null() {
                cfg.gpu_slot_prefix = None;
            } else {
                cfg.gpu_slot_prefix = Some(PathBuf::from(as_string(key, value)?));
            }
        }
        "gpu_slots_for_cpu_renders" => cfg.gpu_slots_for_cpu_renders = as_boolean(key, value)?,
        "tasks" => cfg.tasks = as_boolean(key, value)?,
        "gpu_priority" => {
            let map = value.as_object().ok_or_else(|| {
                invalid(
                    key,
                    "expected an object of session name or prefix* to priority",
                )
            })?;
            cfg.gpu_priority = map
                .iter()
                .map(|(pattern, priority)| {
                    let n = priority
                        .as_i64()
                        .filter(|n| (-100..=100).contains(n))
                        .ok_or_else(|| {
                            invalid(
                                key,
                                format!("'{pattern}': expected an integer in -100..=100"),
                            )
                        })?;
                    Ok((pattern.clone(), n as i32))
                })
                .collect::<Result<_, CommandError>>()?;
        }
        "script_max_source_bytes" => {
            cfg.script_max_source_bytes = as_number(
                key,
                value,
                1,
                ba_protocol::config::SCRIPT_MAX_SOURCE_BYTES_CEILING,
            )?
        }
        other => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("Unknown config key '{}'", other),
            )
            .with_hint(format!("Valid keys: {}", KEYS.join(", ")))
            .with_details(json!({ "valid_keys": KEYS })));
        }
    }
    Ok(())
}

/// Collect the requested updates from `config.set` params: every config key is a parameter of
/// its own (`{"gpu_slots": 4, "log_level": "debug"}`), next to `persist` and `apply_engine`.
pub fn parse_updates(params: &Value) -> Result<BTreeMap<String, Value>, CommandError> {
    let mut updates = BTreeMap::new();
    for (key, value) in params.as_object().into_iter().flatten() {
        if !matches!(key.as_str(), "persist" | "apply_engine") {
            updates.insert(key.clone(), value.clone());
        }
    }
    for key in updates.keys() {
        if HOST_KEYS.contains(&key.as_str()) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("config.{} is host policy and read-only to sessions", key),
            )
            .with_hint(
                "Set max_gpu_sessions, max_parked_bytes and parked_ttl_secs in the host config file (config.json) on the machine that owns the GPU; a session cannot raise a machine-wide limit. persist does not change that.",
            ));
        }
        if !KEYS.contains(&key.as_str()) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("Unknown config key '{}'", key),
            )
            .with_hint(format!("Valid keys: {}", KEYS.join(", ")))
            .with_details(json!({ "valid_keys": KEYS })));
        }
    }
    Ok(updates)
}

/// Write `cfg` to `path` through the durable atomic write, replacing the whole file.
/// Daemons persist through [`persist_config`], which merges only changed keys.
pub fn persist_config_to(path: &Path, cfg: &BaConfig) -> Result<u64, String> {
    let mut text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    text.push('\n');
    write_config(path, &text)
}

/// Merge the live values of the `set` keys into the config file at `path` and drop the
/// `remove` keys, leaving every other key in the file (unknown ones included) as it was.
///
/// The read-modify-write runs under an exclusive lock on a sibling `.<name>.lock` file, so
/// daemons persisting different keys at the same time never lose each other's writes. A file
/// that is not a JSON object is left untouched and reported.
pub fn persist_keys_to(
    path: &Path,
    cfg: &BaConfig,
    set: &[&str],
    remove: &[&str],
) -> Result<u64, String> {
    ensure_parent(path)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .owner_only()
        .open(sibling(path, "lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    let mut file = match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => serde_json::Map::new(),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => map,
            Ok(_) | Err(_) => {
                return Err(format!(
                    "{} is not a JSON object; fix or remove it",
                    path.display()
                ));
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if set.is_empty() {
                return Ok(0);
            }
            serde_json::Map::new()
        }
        Err(e) => return Err(e.to_string()),
    };
    let live = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    for key in set {
        if let Some(value) = live.get(*key) {
            file.insert((*key).to_string(), value.clone());
        }
    }
    for key in remove {
        file.remove(*key);
    }
    let mut text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    text.push('\n');
    write_config(path, &text)
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        #[cfg(unix)]
        let created = !parent.exists();
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        if created {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// `.<file name>.<suffix>` next to `path`.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    path.with_file_name(format!(".{}.{}", file_name, suffix))
}

/// Replace `path` with `text` through the supervisor's durable atomic write: a same-directory
/// temp file created 0600, fsynced, renamed over the target and the directory fsynced.
fn write_config(path: &Path, text: &str) -> Result<u64, String> {
    ensure_parent(path)?;
    ba_supervisor::durable::write_atomic(path, text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(text.len() as u64)
}

/// Persist the `set` keys' live values to the active config path and drop the `remove` keys
/// (see [`persist_keys_to`]).
pub fn persist_config(
    cfg: &BaConfig,
    set: &[&str],
    remove: &[&str],
) -> Result<(PathBuf, u64), String> {
    let path = config_path();
    let bytes = persist_keys_to(&path, cfg, set, remove)?;
    Ok((path, bytes))
}

#[allow(dead_code)]
fn reset_keys(cfg: &mut BaConfig, keys: Option<&[String]>) -> Result<(), CommandError> {
    let Some(keys) = keys else {
        *cfg = BaConfig::default();
        return Ok(());
    };
    for key in keys {
        if !KEYS.contains(&key.as_str()) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("Unknown config key '{}'", key),
            )
            .with_hint(format!("Valid keys: {}", KEYS.join(", "))));
        }
    }
    let defaults = serde_json::to_value(BaConfig::default())
        .map_err(|e| CommandError::new(ErrorCode::InternalError, e.to_string()))?;
    let mut current = serde_json::to_value(&*cfg)
        .map_err(|e| CommandError::new(ErrorCode::InternalError, e.to_string()))?;
    if let (Some(current_obj), Some(default_obj)) = (current.as_object_mut(), defaults.as_object())
    {
        for key in keys {
            if let Some(value) = default_obj.get(key) {
                current_obj.insert(key.clone(), value.clone());
            }
        }
    }
    *cfg = serde_json::from_value(current)
        .map_err(|e| CommandError::new(ErrorCode::InternalError, e.to_string()))?;
    Ok(())
}

fn persist_outcome(
    cfg: &BaConfig,
    persist: bool,
    set: &[&str],
    remove: &[&str],
) -> (bool, Option<PathBuf>, Option<u64>, Option<String>) {
    if !persist {
        return (false, None, None, None);
    }
    match persist_config(cfg, set, remove) {
        Ok((path, bytes)) => (true, Some(path), Some(bytes), None),
        Err(err) => (false, None, None, Some(err)),
    }
}

/// What identifies one version of the config file: missing, or its modification time, size and
/// inode.
type Stamp = Option<(std::time::SystemTime, u64, u64)>;

fn stamp(path: &Path) -> Stamp {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len(), file_id(&meta)))
}

/// What tells a file apart from another with the same size and time: its inode (Unix), its file
/// index (Windows, where a replaced file is a new one).
#[cfg(unix)]
fn file_id(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(meta)
}

/// What tells a file apart from another with the same size and time: its creation time (Windows,
/// where a replaced file is a new one, as the temporary file was created later).
#[cfg(windows)]
fn file_id(meta: &fs::Metadata) -> u64 {
    std::os::windows::fs::MetadataExt::creation_time(meta)
}

#[cfg(not(any(unix, windows)))]
fn file_id(_meta: &fs::Metadata) -> u64 {
    0
}

/// A daemon's live config: the file (and environment) as of its last change, under the keys
/// this session set without persist.
struct Live {
    stamp: Stamp,
    overrides: BTreeMap<String, Value>,
    config: BaConfig,
    generation: u64,
}

static LIVE: std::sync::Mutex<Option<Live>> = std::sync::Mutex::new(None);

/// Overrides restored before live config started (before the actor): [`live_start`] applies
/// them, explicit start overrides winning.
static PENDING_OVERRIDES: std::sync::Mutex<Option<BTreeMap<String, Value>>> =
    std::sync::Mutex::new(None);

/// What a daemon logs about a loaded config file: an unreadable file (defaults apply) or keys it
/// ignores.
pub fn status_warnings(status: &ConfigStatus) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(error) = &status.parse_error {
        lines.push(format!(
            "config {} is not valid ({error}); using defaults",
            status.path.display()
        ));
    }
    if !status.unknown_keys.is_empty() {
        lines.push(format!(
            "config {} has keys that are not config keys, ignored (the rest applies): {}; remove them",
            status.path.display(),
            status.unknown_keys.join(", ")
        ));
    }
    lines
}

fn compose(overrides: &BTreeMap<String, Value>) -> (BaConfig, ConfigStatus) {
    let (mut config, status) = load_config();
    for (key, value) in overrides {
        let _ = apply_update(&mut config, key, value);
    }
    (config, status)
}

/// Start live config for this process (ba-daemon): from now on [`live_config`] follows the
/// file. `overrides` are session-only keys from the start (`--log-level`).
pub fn live_start(overrides: BTreeMap<String, Value>) -> (BaConfig, ConfigStatus) {
    let path = config_path();
    let file = stamp(&path);
    let mut overrides = overrides;
    if let Some(pending) = PENDING_OVERRIDES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        for (key, value) in pending {
            overrides.entry(key).or_insert(value);
        }
    }
    // Host policy can never arrive as a session-only override.
    overrides.retain(|key, _| !HOST_KEYS.contains(&key.as_str()));
    let (config, status) = compose(&overrides);
    *LIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Live {
        stamp: file,
        overrides,
        config: config.clone(),
        generation: 0,
    });
    (config, status)
}

/// The live config and its generation (bumped whenever the file changed), re-read when the file
/// changed since the last call; None outside a daemon (no [`live_start`]).
pub fn live_config() -> Option<(u64, BaConfig)> {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let live = guard.as_mut()?;
    let now = stamp(&config_path());
    if now != live.stamp {
        live.stamp = now;
        let (config, status) = compose(&live.overrides);
        for line in status_warnings(&status) {
            eprintln!("[ba-daemon] {line}");
        }
        live.config = config;
        live.generation += 1;
    }
    Some((live.generation, live.config.clone()))
}

/// config.set's keys in live config: session-only without persist, the file's once persisted.
fn live_set(updates: &BTreeMap<String, Value>, persisted: bool, config: &BaConfig) {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(live) = guard.as_mut() else {
        return;
    };
    for (key, value) in updates {
        if HOST_KEYS.contains(&key.as_str()) {
            continue;
        }
        if persisted {
            live.overrides.remove(key);
        } else {
            live.overrides.insert(key.clone(), value.clone());
        }
    }
    live.config = config.clone();
    // A persisted write changed the file: take its stamp now, so it is not re-read as news.
    live.stamp = stamp(&config_path());
}

/// The session-only overrides this daemon holds (config.set without persist), for a caller
/// that saves them before rebuilding live config for the actor and restores them afterwards.
pub fn session_overrides() -> BTreeMap<String, Value> {
    let guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(live) => live.overrides.clone(),
        None => PENDING_OVERRIDES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default(),
    }
}

/// Put back the overrides saved by [`session_overrides`]: before the actor they are applied by
/// the next [`live_start`]; after it the live config is recomposed at once (the current host
/// file applies again underneath). Host policy keys are never restored as session overrides;
/// an unknown or invalid session key is an error. Parked-worker restore calls this before actor
/// startup so the session keeps its own settings.
pub fn restore_session_overrides(mut overrides: BTreeMap<String, Value>) -> Result<(), String> {
    overrides.retain(|key, _| !HOST_KEYS.contains(&key.as_str()));
    for (key, value) in &overrides {
        if !KEYS.contains(&key.as_str()) {
            return Err(format!("not a session config key: {key}"));
        }
        apply_update(&mut BaConfig::default(), key, value).map_err(|e| e.message)?;
    }
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(live) = guard.as_mut() else {
        *PENDING_OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()) = Some(overrides);
        return Ok(());
    };
    let (config, status) = compose(&overrides);
    for line in status_warnings(&status) {
        eprintln!("[ba-daemon] {line}");
    }
    live.overrides = overrides;
    live.config = config;
    live.stamp = stamp(&config_path());
    live.generation += 1;
    Ok(())
}

fn handle_get(ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    Ok(get_result(ctx.config))
}

/// config.get's result for the session's in-memory config. The daemon also calls it
/// off the actor (control plane), so it must not touch Blender.
pub fn get_result(config: &BaConfig) -> Value {
    let (_, status) = load_config();
    json!({
        "config": config,
        "defaults": BaConfig::default(),
        "effective": config,
        "path": status.path,
        "exists": status.exists,
        "parse_error": status.parse_error,
        "unknown_keys": status.unknown_keys,
        "env_overrides": status.env_overrides,
        "file_config": status.file_config.as_ref().map(|c| json!(c)).unwrap_or(Value::Null),
        "keys": KEYS,
        "host_keys": HOST_KEYS,
        "hint": "Change values with config.set; idle_shutdown_secs = 0 disables idle shutdown.",
    })
}

fn handle_set(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let updates = parse_updates(params)?;
    if updates.is_empty() {
        return Err(
            CommandError::new(ErrorCode::ValidationError, "config.set received no keys").with_hint(
                format!(
                    "Pass each key as a parameter, e.g. {{\"gpu_slots\": 4}}; keys: {}",
                    KEYS.join(", ")
                ),
            ),
        );
    }
    let persist = params.get("persist").and_then(Value::as_bool) == Some(true);
    let apply_engine = params
        .get("apply_engine")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let mut next = ctx.config.clone();
    for (key, value) in &updates {
        apply_update(&mut next, key, value)?;
    }
    // A GPU-free session stays on the CPU: a GPU device is only stored as the preference for
    // GPU sessions (querying CUDA/OptiX devices would already open the GPU).
    let gpu_device_in_gpu_free = !ctx.engine.gpu_enabled() && next.cycles_device != "CPU";
    if apply_engine && !gpu_device_in_gpu_free && next.cycles_device != ctx.config.cycles_device {
        super::render::activate_cycles_device(ctx.engine, &next.cycles_device).map_err(|e| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!(
                    "Cycles device '{}' was rejected: {}",
                    next.cycles_device, e.message
                ),
            )
            .with_hint("Use AUTO or CPU when this machine has no GPU for that backend, or pass apply_engine: false to store the preference without touching this session.")
        })?;
    }
    *ctx.config = next;
    let set: Vec<&str> = updates.keys().map(String::as_str).collect();
    let (persisted, path, bytes, persist_error) = persist_outcome(ctx.config, persist, &set, &[]);
    live_set(&updates, persisted, ctx.config);
    Ok(json!({
        "config": ctx.config,
        "updated": updates.keys().collect::<Vec<_>>(),
        "persisted": persisted,
        "path": path,
        "bytes": bytes,
        "persist_error": persist_error,
    }))
}

/// True for the commands this module owns.
pub fn is_control(cmd: &str) -> bool {
    matches!(cmd, "config.get" | "config.set")
}

/// Daemon-side entry point for an admitted config command: runs the handler without
/// `HandlerRegistry::run`.
pub fn control(
    admitted: &crate::Admitted,
    ctx: &mut CommandContext<'_>,
) -> Option<Result<Value, CommandError>> {
    let cmd = admitted.cmd();
    if !is_control(cmd) {
        return None;
    }
    // The actor runs config commands without HandlerRegistry::run, so a path value
    // (~/cache, ~/gpu-slot, ~/modules) expands here exactly as it does there.
    let mut params = admitted.params().clone();
    crate::expand_path_params(cmd, &mut params, "")
        .expect("config paths never resolve against a .blend");
    Some(match cmd {
        "config.get" => handle_get(ctx, &params),
        "config.set" => handle_set(ctx, &params),
        _ => unreachable!(),
    })
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("config.get", handle_get);
    reg.register("config.set", handle_set);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ba-rs15-config-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Test-only RAII handle for the process-global config path override.
    ///
    /// Only a test that deliberately exercises the global needs this; every
    /// other config test passes its path to `load_config_from` and stays off
    /// the shared state entirely. Drop restores the previous value (also when
    /// the test panics).
    struct ConfigPathOverride {
        previous: Option<PathBuf>,
        // Serializes tests that use the one process-global override.
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    static PATH_OVERRIDE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl ConfigPathOverride {
        fn set(path: Option<PathBuf>) -> Self {
            let guard = PATH_OVERRIDE_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let previous = PATH_OVERRIDE
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            set_config_path_override(path);
            Self {
                previous,
                _guard: guard,
            }
        }
    }

    impl Drop for ConfigPathOverride {
        fn drop(&mut self) {
            set_config_path_override(self.previous.take());
        }
    }

    #[test]
    fn explicit_path_load_ignores_global_override() {
        let dir = temp_dir("explicit");
        let explicit = dir.join("explicit.json");
        let decoy = dir.join("decoy.json");
        let explicit_cfg = BaConfig {
            gpu_slots: 3,
            ..BaConfig::default()
        };
        let decoy_cfg = BaConfig {
            gpu_slots: 9,
            ..BaConfig::default()
        };
        persist_config_to(&explicit, &explicit_cfg).unwrap();
        persist_config_to(&decoy, &decoy_cfg).unwrap();

        let _global = ConfigPathOverride::set(Some(decoy.clone()));
        assert_eq!(config_path(), decoy);

        let (cfg, status) = load_config_from(explicit.clone());
        assert_eq!(status.path, explicit);
        assert_eq!(
            cfg.gpu_slots, 3,
            "explicit path must win over the process-global override"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_keys_are_named_and_the_rest_of_the_file_applies() {
        let dir = temp_dir("unknown");
        let path = dir.join("config.json");
        fs::write(
            &path,
            r#"{"gpu_min_free_mib": 4000, "gpu_slots": 6, "gpu_wait_timeout_ms": 900000}"#,
        )
        .unwrap();
        let (cfg, status) = load_config_from(path);
        assert_eq!((cfg.gpu_slots, cfg.gpu_min_free_mib), (6, 4000));
        assert!(status.parse_error.is_none(), "{status:?}");
        assert_eq!(status.unknown_keys, vec!["gpu_wait_timeout_ms".to_string()]);
        let warnings = status_warnings(&status);
        assert!(
            warnings.iter().any(|w| w.contains("gpu_wait_timeout_ms")),
            "{warnings:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_and_load_roundtrip() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("config.json");

        let mut cfg = BaConfig::default();
        apply_update(&mut cfg, "gpu_slots", &json!(7)).unwrap();
        apply_update(&mut cfg, "default_engine", &json!("cycles")).unwrap();
        assert_eq!(cfg.gpu_slots, 7);
        assert_eq!(cfg.default_engine, "CYCLES");

        let bytes = persist_config_to(&path, &cfg).unwrap();
        assert!(bytes > 10);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "config file must not be group/world readable");
        }

        let (loaded, status) = load_config_from(path.clone());
        assert!(status.exists);
        assert_eq!(status.path, path);
        assert_eq!(loaded.gpu_slots, 7);
        assert_eq!(loaded.default_engine, "CYCLES");
        assert!(status.parse_error.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_keys_merges_into_the_file_and_never_loses_concurrent_writes() {
        let dir = temp_dir("merge");
        let path = dir.join("config.json");
        fs::write(&path, r#"{"gpu_min_free_mib": 4000, "future_key": [1]}"#).unwrap();
        // The live config disagrees with the file on gpu_min_free_mib; only named keys are written.
        let cfg = BaConfig {
            gpu_min_free_mib: 0,
            gpu_slots: 2,
            idle_shutdown_secs: 3,
            ..BaConfig::default()
        };
        persist_keys_to(&path, &cfg, &["gpu_slots"], &[]).unwrap();
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            on_disk,
            json!({"gpu_min_free_mib": 4000, "future_key": [1], "gpu_slots": 2})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let writers: Vec<_> = ["idle_shutdown_secs", "gpu_slots", "log_level"]
            .into_iter()
            .map(|key| {
                let (path, cfg) = (path.clone(), cfg.clone());
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        persist_keys_to(&path, &cfg, &[key], &[]).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for key in [
            "gpu_min_free_mib",
            "future_key",
            "gpu_slots",
            "idle_shutdown_secs",
        ] {
            assert!(on_disk.get(key).is_some(), "{key} lost: {on_disk}");
        }
        assert_eq!(on_disk["gpu_slots"], 2);
        assert_eq!(on_disk["idle_shutdown_secs"], 3);
        assert_eq!(on_disk["log_level"], json!(cfg.log_level));

        persist_keys_to(&path, &cfg, &[], &["gpu_slots", "idle_shutdown_secs"]).unwrap();
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(on_disk.get("gpu_slots").is_none() && on_disk.get("idle_shutdown_secs").is_none());
        assert_eq!(on_disk["gpu_min_free_mib"], 4000);

        // A file that is not a JSON object is reported, never replaced.
        fs::write(&path, b"{not json").unwrap();
        assert!(persist_keys_to(&path, &cfg, &["gpu_slots"], &[]).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_file_falls_back_to_defaults() {
        let dir = temp_dir("malformed");
        let path = dir.join("config.json");
        fs::write(&path, b"{not json").unwrap();
        let (cfg, status) = load_config_from(path.clone());
        assert_eq!(status.path, path);
        assert_eq!(cfg.gpu_slots, BaConfig::default().gpu_slots);
        assert!(status.exists);
        assert!(status.parse_error.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A config file or environment value may write a path as ~/..., like a command parameter
    /// (the command's own expansion happens once, in HandlerRegistry::dispatch).
    #[test]
    fn config_file_and_environment_paths_expand_home() {
        let Some(home) = ba_protocol::platform::home_dir() else {
            return;
        };
        let dir = temp_dir("expand-home");
        let path = dir.join("config.json");
        fs::write(
            &path,
            r#"{"cache_dir": "~/ba-cache", "gpu_slot_prefix": "~/ba-slot", "script_module_paths": ["~/ba-mods", "/tmp"]}"#,
        )
        .unwrap();
        let (cfg, _) = load_config_from(path.clone());
        assert_eq!(cfg.cache_dir, Some(home.join("ba-cache")));
        assert_eq!(cfg.gpu_slot_prefix, Some(home.join("ba-slot")));
        assert_eq!(
            cfg.script_module_paths,
            vec![home.join("ba-mods"), PathBuf::from("/tmp")]
        );
        // ~user/... and a ~ inside a path stay as written.
        fs::write(
            &path,
            r#"{"cache_dir": "~other/cache", "gpu_slot_prefix": "/tmp/~/slot"}"#,
        )
        .unwrap();
        let (cfg, _) = load_config_from(path.clone());
        assert_eq!(cfg.cache_dir, Some(PathBuf::from("~other/cache")));
        assert_eq!(cfg.gpu_slot_prefix, Some(PathBuf::from("/tmp/~/slot")));

        let mut cfg = BaConfig::default();
        apply_env_overrides(&mut cfg, |key| match key {
            "BAKU_CACHE_DIR" => Some("~/ba-env-cache".to_string()),
            "BAKU_SCRIPT_MODULE_PATHS" => Some("~/ba-env-mods".to_string()),
            _ => None,
        });
        assert_eq!(cfg.cache_dir, Some(home.join("ba-env-cache")));
        assert_eq!(cfg.script_module_paths, vec![home.join("ba-env-mods")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_overrides_apply_and_are_reported() {
        let mut cfg = BaConfig::default();
        let applied = apply_env_overrides(&mut cfg, |key| match key {
            "BAKU_GPU_SLOTS" => Some("9".to_string()),
            "BAKU_IDLE_SHUTDOWN_SECS" => Some("0".to_string()),
            "BAKU_SCRIPT_MAX_SOURCE_BYTES" => Some("1024".to_string()),
            "BAKU_LOG_LEVEL" => Some("debug".to_string()),
            _ => None,
        });
        assert_eq!(cfg.gpu_slots, 9);
        assert_eq!(cfg.idle_shutdown_secs, 0);
        assert_eq!(cfg.script_max_source_bytes, 1024);
        assert_eq!(cfg.log_level, "debug");
        assert_eq!(applied["BAKU_GPU_SLOTS"], "9");
        assert_eq!(applied.len(), 4);
    }

    #[test]
    fn updates_are_the_config_keys_passed_as_parameters() {
        let updates = parse_updates(&json!({
            "log_level": "debug", "idle_shutdown_secs": 512, "persist": false, "apply_engine": true
        }))
        .unwrap();
        assert_eq!(updates["log_level"], json!("debug"));
        assert_eq!(updates["idle_shutdown_secs"], json!(512));
        assert_eq!(updates.len(), 2);

        // One way per thing: no nested map, no key/value pair.
        assert!(parse_updates(&json!({"values": {"gpu_slots": 3}})).is_err());
        assert!(parse_updates(&json!({"config": {"gpu_slots": 3}})).is_err());
        assert!(parse_updates(&json!({"key": "gpu_slots", "value": 3})).is_err());
        assert!(parse_updates(&json!({"nonsense": 1})).is_err());
    }

    #[test]
    fn apply_update_validates_ranges_and_enums() {
        let mut cfg = BaConfig::default();
        apply_update(&mut cfg, "gpu_slots", &json!(4)).unwrap();
        assert_eq!(cfg.gpu_slots, 4);
        assert!(apply_update(&mut cfg, "gpu_slots", &json!(65)).is_err());
        assert!(apply_update(&mut cfg, "gpu_slots", &json!(-1)).is_err());
        assert!(apply_update(&mut cfg, "default_engine", &json!("vulkan")).is_err());
        apply_update(&mut cfg, "default_engine", &json!("blender_workbench")).unwrap();
        assert_eq!(cfg.default_engine, "BLENDER_WORKBENCH");
        assert!(apply_update(&mut cfg, "log_level", &json!("loud")).is_err());
        // The documented range is 0..=604800 seconds (7 days).
        apply_update(&mut cfg, "idle_shutdown_secs", &json!(604_800)).unwrap();
        assert_eq!(cfg.idle_shutdown_secs, 604_800);
        assert!(apply_update(&mut cfg, "idle_shutdown_secs", &json!(604_801)).is_err());
        apply_update(&mut cfg, "cache_dir", &json!(null)).unwrap();
        assert!(cfg.cache_dir.is_none());
        apply_update(&mut cfg, "cache_dir", &json!("/tmp/cache")).unwrap();
        assert_eq!(cfg.cache_dir.as_deref(), Some(Path::new("/tmp/cache")));
        assert!(apply_update(&mut cfg, "unknown", &json!(1)).is_err());
        apply_update(&mut cfg, "gpu", &json!(false)).unwrap();
        assert_eq!(cfg.gpu, ba_protocol::GpuMode::Off);
        apply_update(&mut cfg, "gpu", &json!("auto")).unwrap();
        assert_eq!(cfg.gpu, ba_protocol::GpuMode::Auto);
        assert!(apply_update(&mut cfg, "gpu", &json!("sometimes")).is_err());
    }

    #[test]
    fn reset_keys_restores_selected_defaults() {
        let mut cfg = BaConfig {
            gpu_slots: 12,
            log_level: "debug".into(),
            ..BaConfig::default()
        };
        reset_keys(&mut cfg, Some(&["gpu_slots".to_string()])).unwrap();
        assert_eq!(cfg.gpu_slots, BaConfig::default().gpu_slots);
        assert_eq!(cfg.log_level, "debug");
        reset_keys(&mut cfg, None).unwrap();
        assert_eq!(cfg.log_level, BaConfig::default().log_level);
        assert!(reset_keys(&mut cfg, Some(&["bogus".to_string()])).is_err());
    }

    #[test]
    fn control_names_are_exact() {
        assert!(is_control("config.get"));
        assert!(is_control("config.set"));
        assert!(!is_control("config"));
        assert!(!is_control("job.list"));
    }

    #[test]
    fn persist_reset_empty_file_parent_perms_and_mixed_updates() {
        let mixed = parse_updates(&json!({
            "gpu_slots": 3,
            "log_level": "debug",
        }))
        .unwrap();
        assert_eq!(mixed.get("gpu_slots"), Some(&json!(3)));
        assert_eq!(mixed.get("log_level"), Some(&json!("debug")));

        let dir = std::env::temp_dir().join(format!("ba-cfg-edge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = dir.join("config.json");

        // Removing keys from a non-existent file does not create a file.
        let bytes = persist_keys_to(&path, &BaConfig::default(), &[], &["log_level"]).unwrap();
        assert_eq!(bytes, 0);
        assert!(!path.exists());

        // Whitespace-only file is treated as an empty JSON object by both load and persist.
        fs::write(&path, "  \n").unwrap();
        let (_, status) = load_config_from(path.clone());
        assert!(status.parse_error.is_none(), "{status:?}");
        let cfg = BaConfig {
            gpu_slots: 4,
            ..BaConfig::default()
        };
        persist_keys_to(&path, &cfg, &["gpu_slots"], &[]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o755,
                "existing parent dir permissions must not be narrowed"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_policy_defaults_come_from_the_file_only() {
        let cfg = BaConfig::default();
        assert_eq!(cfg.max_gpu_sessions, 3);
        assert_eq!(cfg.max_parked_bytes, 4 << 30);
        assert_eq!(cfg.parked_ttl_secs, 86_400);

        let dir = temp_dir("host-policy");
        let path = dir.join("config.json");
        fs::write(
            &path,
            r#"{"max_gpu_sessions": 5, "max_parked_bytes": 2147483648, "parked_ttl_secs": 3600}"#,
        )
        .unwrap();
        let (cfg, status) = load_config_from(path.clone());
        assert!(status.parse_error.is_none(), "{status:?}");
        assert!(status.unknown_keys.is_empty(), "{status:?}");
        assert_eq!(
            (
                cfg.max_gpu_sessions,
                cfg.max_parked_bytes,
                cfg.parked_ttl_secs
            ),
            (5, 2 << 30, 3_600)
        );

        // No session override, with or without persist: config.set rejects the key.
        let err = parse_updates(&json!({"max_gpu_sessions": 9})).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError);
        assert!(err.message.contains("host policy"), "{}", err.message);
        assert!(
            err.fix_hint
                .unwrap_or_default()
                .contains("host config file")
        );
        assert!(parse_updates(&json!({"max_parked_bytes": 1})).is_err());
        assert!(parse_updates(&json!({"parked_ttl_secs": 1, "persist": true})).is_err());

        // Fail closed: 0 residents is invalid, so host policy defaults and the rest applies.
        fs::write(&path, r#"{"max_gpu_sessions": 0, "gpu_slots": 5}"#).unwrap();
        let (cfg, status) = load_config_from(path.clone());
        assert_eq!(cfg.max_gpu_sessions, 3);
        assert_eq!(cfg.gpu_slots, 5);
        assert!(
            status
                .parse_error
                .as_deref()
                .unwrap_or_default()
                .contains("max_gpu_sessions"),
            "{status:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_overrides_are_saved_restored_and_never_host_policy() {
        // LIVE is process-global. Exercise daemon startup in an isolated
        // process so parallel GPU admission tests keep their own settings.
        if std::env::var_os("BAKU_OVERRIDE_TEST").is_none() {
            assert!(std::process::Command::new(std::env::current_exe().unwrap())
                .env("BAKU_OVERRIDE_TEST","1").args(["--exact","handlers::config::tests::session_overrides_are_saved_restored_and_never_host_policy"]).status().unwrap().success());
            return;
        }
        let dir = temp_dir("live-overrides");
        let _global = ConfigPathOverride::set(Some(dir.join("config.json")));

        let mut seeded = BTreeMap::new();
        seeded.insert("log_level".to_string(), json!("debug"));
        seeded.insert("max_gpu_sessions".to_string(), json!(9));
        let (cfg, _) = live_start(seeded);
        assert_eq!(cfg.log_level, "debug");
        assert_eq!(
            cfg.max_gpu_sessions, 3,
            "host policy ignores a session override"
        );

        let saved = session_overrides();
        assert_eq!(
            saved.len(),
            1,
            "host keys are not session overrides: {saved:?}"
        );
        assert_eq!(saved["log_level"], json!("debug"));
        restore_session_overrides(saved).unwrap();
        assert_eq!(live_config().unwrap().1.log_level, "debug");

        // A saved map from an older build cannot smuggle host policy back in.
        restore_session_overrides(BTreeMap::from([("max_gpu_sessions".to_string(), json!(9))]))
            .unwrap();
        assert!(session_overrides().is_empty());
        assert_eq!(live_config().unwrap().1.max_gpu_sessions, 3);
        assert!(
            restore_session_overrides(BTreeMap::from([("bogus".to_string(), json!(1))])).is_err()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
