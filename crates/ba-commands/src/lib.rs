//! In-process Rust command handlers for Baku.
//! Every handler executes on Blender main thread with direct FFI access to BlenderEngine.

pub mod blend_digest;
pub mod checkpoint;
pub mod compact;
pub mod eligibility;
pub mod eval;
pub mod handlers;
pub mod shots;
pub mod state;

use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::{SpecRegistry, check, coerce_params};
use blender_sys::BlenderEngine;
use serde_json::Value;
use std::collections::BTreeMap;

pub use state::SessionState;

/// The daemon binary's build identity (version, git commit, build date), set once at startup;
/// session.info reports it ("unknown" when unset, e.g. in-process tests).
pub static BUILD: std::sync::OnceLock<(&'static str, &'static str, &'static str)> =
    std::sync::OnceLock::new();

pub struct CommandContext<'a> {
    pub engine: &'a BlenderEngine,
    pub state: &'a mut SessionState,
    pub config: &'a mut BaConfig,
    pub registry: &'a SpecRegistry,
    pub registered_commands: &'a [String],
}

pub type HandlerFn = fn(&mut CommandContext<'_>, &Value) -> Result<Value, CommandError>;

pub struct HandlerRegistry {
    handlers: BTreeMap<String, HandlerFn>,
    names: Vec<String>,
}

/// A request [`HandlerRegistry::admit`] accepted: its command has a handler and its params, read
/// as the spec's types, match the spec. Only `admit` makes one, so whatever runs one
/// ([`HandlerRegistry::run`]) needs no validation of its own.
#[derive(Debug, Clone)]
pub struct Admitted {
    cmd: String,
    /// Coerced to the spec's types, job-submission keys removed.
    params: Value,
}

impl Admitted {
    pub fn cmd(&self) -> &str {
        &self.cmd
    }

    pub fn params(&self) -> &Value {
        &self.params
    }
}

impl HandlerRegistry {
    pub fn new() -> Self {
        let mut reg = Self {
            handlers: BTreeMap::new(),
            names: Vec::new(),
        };
        handlers::register_all(&mut reg);
        reg
    }

    pub fn register(&mut self, name: &str, f: HandlerFn) {
        self.handlers.insert(name.to_string(), f);
        self.names = self.handlers.keys().cloned().collect();
    }

    pub fn names(&self) -> Vec<String> {
        self.names.clone()
    }

    /// [`admit`](Self::admit), then [`run`](Self::run).
    pub fn dispatch(
        &self,
        cmd: &str,
        params: &Value,
        engine: &BlenderEngine,
        state: &mut SessionState,
        config: &mut BaConfig,
        specs: &SpecRegistry,
    ) -> Result<Value, CommandError> {
        let admitted = self.admit(cmd, params, specs)?;
        self.run(&admitted, engine, state, config, specs)
    }

    /// Everything that decides whether a request can run without the engine: the command is
    /// known and has a handler, and its params match the spec. The daemon calls it as a request
    /// arrives, before queueing it, so a bad request is answered at once whatever the queue holds.
    pub fn admit(
        &self,
        cmd: &str,
        params: &Value,
        specs: &SpecRegistry,
    ) -> Result<Admitted, CommandError> {
        let spec = specs.get(cmd).ok_or_else(|| {
            CommandError::new(
                ErrorCode::UnknownCommand,
                format!("Unknown command '{}'", cmd),
            )
            .with_hint("Run `ba commands` or `ba search <term>` to list available commands.")
        })?;
        if !self.handlers.contains_key(cmd) {
            return Err(CommandError::new(
                ErrorCode::UnknownCommand,
                format!("Handler not registered for '{}'", cmd),
            ));
        }

        let mut clean_params = if params.is_null() {
            serde_json::json!({})
        } else {
            params.clone()
        };
        coerce_params(&mut clean_params, &spec.params_schema);
        if let Err(invalid) = check(cmd, &clean_params, &spec.params_schema) {
            return Err(
                CommandError::new(ErrorCode::ValidationError, invalid.message)
                    .with_hint(invalid.hint)
                    .with_details(invalid.details),
            );
        }
        // Job-submission keys are the daemon's; the handler sees only its own params.
        let (_, params) = handlers::jobs::extract_job_options(&clean_params);
        Ok(Admitted {
            cmd: cmd.to_string(),
            params,
        })
    }

    /// Runs an admitted request on the engine: path expansion, the pending-evaluation flush
    /// (every command but the ones that pass it), then the handler.
    pub fn run(
        &self,
        admitted: &Admitted,
        engine: &BlenderEngine,
        state: &mut SessionState,
        config: &mut BaConfig,
        specs: &SpecRegistry,
    ) -> Result<Value, CommandError> {
        let cmd = admitted.cmd();
        let spec = specs.get(cmd).expect("admitted commands have a spec");
        let handler = self.handlers[cmd];
        let mut clean_params = admitted.params.clone();
        // A leading `~` or `//` is resolved here, once, for every command that takes a path.
        expand_path_params(cmd, &mut clean_params, &engine.file_path())?;

        if !eval::passes(cmd) {
            eval::flush(engine, state)?;
        }
        let gpu = handlers::gpu::settings(config, engine.gpu_enabled());
        let prev_dirty = state.dirty;
        // script.run marks the session dirty itself when the program writes (prepare before the
        // first change, rna::end for the binding's writes, bulk.mesh_upload and bulk.vertex_groups):
        // a program that only reads leaves the flag as it found it.
        let manages_dirty = cmd == "script.run";
        if spec.writes_scene(&clean_params) && !manages_dirty {
            state.dirty = true;
        }
        let mut ctx = CommandContext {
            engine,
            state,
            config,
            registry: specs,
            registered_commands: &self.names,
        };
        match handlers::gpu::run_command(gpu, || handler(&mut ctx, &clean_params)) {
            Ok(mut val) => {
                ctx.state.command_count += 1;
                if ba_spec::accepts_detail(spec) && !compact::wants_detail(&clean_params) {
                    compact::compact(cmd, &clean_params, &mut val);
                }
                Ok(val)
            }
            Err(e) => {
                ctx.state.dirty = prev_dirty;
                Err(e)
            }
        }
    }
}

impl Default for HandlerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Every command parameter that names a filesystem path: the one list `~` expansion walks,
/// so no handler expands a path of its own.
///
/// `config.set` entries use a dot for its `values` map (its flat form uses the bare name).
/// `render.contact_sheet`'s `images` is a string, an array of strings or an array of
/// `{path, frame}` rows; `script.run`'s `module_paths` and `config.set`'s
/// `script_module_paths` are arrays of directories. All are expanded item by item.
///
/// Script `fs` paths are deliberately absent: `script_fs` keeps them confined to the run's
/// root and module paths, where `~` is just a file name.
pub const PATH_PARAMS: &[(&str, &str)] = &[
    ("asset.catalog", "path"),
    ("asset.export", "path"),
    ("asset.library", "path"),
    ("asset.load", "path"),
    ("camera.fit", "reference"),
    ("camera.fit", "render"),
    ("config.set", "cache_dir"),
    ("config.set", "gpu_slot_prefix"),
    ("config.set", "script_module_paths"),
    ("render.contact_sheet", "images"),
    ("render.contact_sheet", "path"),
    ("render.frame", "path"),
    ("render.sequence", "audio"),
    ("render.sequence", "encode_mp4"),
    ("render.sequence", "out_dir"),
    ("script.run", "module_paths"),
    ("script.run", "path"),
    ("script.run", "root"),
    ("session.open", "path"),
    ("session.save", "path"),
];

/// Expand one path the way Blender reads it: a leading `~` or `~/` against the home directory,
/// then a leading `//` against the open (or saved) .blend file's directory, lexically normalized.
/// `~user/...` and a `~` anywhere else are left as written.
pub fn expand_path(raw: &str, blend_file: &str) -> Result<String, CommandError> {
    let mut path = raw.to_string();
    if (path == "~" || path.starts_with("~/") || (cfg!(windows) && path.starts_with("~\\")))
        && let Some(text) = ba_protocol::platform::expand_home(&path).to_str()
    {
        path = text.to_string();
    }
    if let Some(rest) = path.strip_prefix("//") {
        if blend_file.is_empty() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!(
                    "Cannot resolve Blender-relative path '{raw}': no .blend file is open or saved yet"
                ),
            ));
        }
        // Blender's "//" is the .blend's directory; BLI_path_abs normalizes it the same way.
        let parent = std::path::Path::new(blend_file)
            .parent()
            .unwrap_or_else(|| std::path::Path::new(""));
        let joined = normalize_path(&parent.join(rest));
        path = joined.to_string_lossy().into_owned();
    }
    Ok(path)
}

/// Resolve `.` and `..` lexically, as Blender does for a `//` path: no filesystem access, so a
/// symlink is never followed. `..` at a root (or after another `..`) stays put.
fn normalize_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                let last = out.components().next_back();
                match last {
                    Some(Component::Normal(_)) => {
                        out.pop();
                    }
                    Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                    _ => out.push(".."),
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Expand a leading `~` (and, when `blend_file` is given, `//`) in a string value.
fn expand_string_in_place(value: &mut Value, blend_file: Option<&str>) -> Result<(), CommandError> {
    let Some(raw) = value.as_str() else {
        return Ok(());
    };
    let home = raw == "~" || raw.starts_with("~/") || (cfg!(windows) && raw.starts_with("~\\"));
    let relative = raw.starts_with("//") && blend_file.is_some();
    if !home && !relative {
        return Ok(());
    }
    let expanded = expand_path(raw, blend_file.unwrap_or_default())?;
    *value = Value::String(expanded);
    Ok(())
}

/// Expand a path parameter: a string, an array of strings and (for images) an array of
/// `{path, frame}` rows, each item on its own.
fn expand_value_in_place(value: &mut Value, blend_file: Option<&str>) -> Result<(), CommandError> {
    match value {
        Value::String(_) => expand_string_in_place(value, blend_file),
        Value::Array(items) => {
            for item in items.iter_mut() {
                match item {
                    Value::String(_) => expand_string_in_place(item, blend_file)?,
                    Value::Object(_) => {
                        if let Some(path) = item.get_mut("path") {
                            expand_string_in_place(path, blend_file)?;
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Expand the `~` (and `//`, except for `config.set`'s machine-global paths) of every path
/// parameter of `cmd` (see [`PATH_PARAMS`]). Called by [`HandlerRegistry::dispatch`] before the
/// handler, and by the daemon's control-plane `config.set`, which the actor runs without going
/// through dispatch.
pub fn expand_path_params(
    cmd: &str,
    params: &mut Value,
    blend_file: &str,
) -> Result<(), CommandError> {
    let Some(map) = params.as_object_mut() else {
        return Ok(());
    };
    // config holds machine-wide paths, not paths inside the open .blend: "//" stays as written.
    let blend = (cmd != "config.set").then_some(blend_file);
    for (name, key) in PATH_PARAMS {
        if *name == cmd
            && let Some(value) = map.get_mut(*key)
        {
            expand_value_in_place(value, blend)?;
        }
    }
    Ok(())
}
