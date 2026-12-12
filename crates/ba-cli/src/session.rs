//! Thin CLI adapter over the single shared `ba_supervisor::SessionManager`.
//!
//! All session state files, locks, socket path shortening, detached `ba-daemon`
//! spawning, stale cleanup, and crash recovery live exclusively in `ba-supervisor`.

use crate::args::Globals;
use crate::error::CliError;
use ba_mcp::{ClientError, SessionClientOptions};
use ba_protocol::{BaConfig, ErrorCode};
use ba_supervisor::{
    SessionManager, SessionStatus, StopOutcome, SupervisorError, logical, receipt,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// How `ba daemon stop` ends a daemon: it waits while the daemon winds down (as after
/// session.shutdown), then with `kill` SIGTERM/SIGKILL on Unix (terminate on Windows).
#[derive(Debug, Clone, Copy)]
pub struct StopWait {
    pub kill: bool,
}

pub struct Paths {
    pub root: Option<PathBuf>,
}

impl Paths {
    pub fn resolve(explicit: Option<&Path>) -> Self {
        Self {
            root: explicit.map(Path::to_path_buf),
        }
    }

    /// The runtime root the logical view (live and pending sessions) belongs to.
    pub fn runtime_root(&self) -> PathBuf {
        ba_supervisor::resolve_runtime_root(self.root.as_deref())
    }

    pub fn manager(&self) -> SessionManager {
        let mut cfg = BaConfig::load_file(BaConfig::config_path()).unwrap_or_default();
        let _ = cfg.apply_env_overrides();
        SessionManager::new(self.root.clone(), cfg)
    }
}

pub struct Session {
    pub session_id: String,
    pub socket_path: PathBuf,
    pub token: Option<String>,
    pub pid: Option<u32>,
    /// Set when the slow path replaced a crashed/stale daemon (`_recovery` in output).
    pub recovery: Option<Value>,
}

/// How a command may reach a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// The CLI's first-use convenience: an ordinary name may start.
    Auto,
    /// `--no-start`: only a session that is already live.
    Disabled,
    /// `job.*` and `session.shutdown` never start a session; a missing one is NOT_FOUND.
    AttachOnly(AttachReason),
}

/// Why a command may not start a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachReason {
    Jobs,
    Shutdown,
}

/// Whether `command` acts on a session's jobs (they never start one).
fn is_job(command: &str) -> bool {
    command.starts_with("job.")
}

impl Start {
    /// `--session` selection: job.* and shutdown are attach-only, `--no-start` never spawns,
    /// and every other command keeps the CLI's first-use start.
    pub fn for_command(command: &str, no_start: bool) -> Self {
        if command == "session.shutdown" {
            Self::AttachOnly(AttachReason::Shutdown)
        } else if is_job(command) {
            Self::AttachOnly(AttachReason::Jobs)
        } else if no_start {
            Self::Disabled
        } else {
            Self::Auto
        }
    }

    pub fn can_start(self) -> bool {
        matches!(self, Self::Auto)
    }

    pub fn attach_reason(self) -> Option<AttachReason> {
        match self {
            Self::AttachOnly(reason) => Some(reason),
            _ => None,
        }
    }
}

/// The runtime root a bare `ba` uses (BAKU_RUNTIME_DIR or --runtime-dir, else ~/.baku).
pub fn runtime_root(globals: &Globals) -> PathBuf {
    Paths::resolve(globals.runtime_dir.as_deref()).runtime_root()
}

/// Refuse a session whose daemon speaks another wire protocol (one from before keepalives would
/// look hung during any long command), before anything is sent. A daemon that does not answer
/// is left to the call's own recovery.
pub fn check_protocol(globals: &Globals, session: &Session) -> Result<(), CliError> {
    let paths = Paths::resolve(globals.runtime_dir.as_deref());
    let ours = ba_protocol::PROTOCOL_VERSION;
    let Some(theirs) = paths.manager().protocol_of(&session.session_id) else {
        return Ok(());
    };
    if theirs == ours {
        return Ok(());
    }
    let name = &session.session_id;
    let restart = if theirs < ours {
        format!(
            "Restart the session's daemon: save, then ba daemon restart --session {name} (that ends what it runs)."
        )
    } else {
        "Restart this ba CLI / MCP server so it runs the same ba as the daemon.".to_string()
    };
    let described = match theirs {
        0 => "none (ba 0.4.0 or older)".to_string(),
        version => version.to_string(),
    };
    Err(CliError::new(
        "INVALID_STATE",
        format!(
            "ba protocol mismatch: session '{name}' runs a daemon (pid {}) on protocol {described}, this ba speaks protocol {ours}; nothing was sent. {restart}",
            session.pid.map_or("unknown".to_string(), |pid| pid.to_string())
        ),
    )
    .with_hint(restart)
    .with_details(serde_json::json!({
        "session": name,
        "pid": session.pid,
        "daemon_protocol": theirs,
        "client_protocol": ours,
    })))
}

fn map_sup_err(err: SupervisorError) -> CliError {
    let hint = err.hint();
    match err {
        SupervisorError::InvalidSessionId { session_id } => {
            CliError::parse(format!("invalid session id '{session_id}'")).with_hint(hint)
        }
        SupervisorError::Remote(body) => {
            let mut out = CliError::new("DAEMON_ERROR", body.message);
            if let Some(h) = body.fix_hint {
                out = out.with_hint(h);
            }
            if let Some(d) = body.details {
                out = out.with_details(d);
            }
            out
        }
        other => {
            let out = CliError::connection(other.to_string()).with_hint(hint);
            match other.details() {
                Some(details) => out.with_details(details),
                None => out,
            }
        }
    }
}

fn status_json(st: &SessionStatus) -> Value {
    let mut out = json!({
        "session_id": st.session_id,
        "running": st.running,
        "healthy": st.healthy,
        "stale": st.stale,
        "status": st.status.as_str(),
        "pid": st.pid,
        "socket_path": st.socket_path.display().to_string(),
        "socket_exists": st.socket_exists,
        "log_file": st.log_file.display().to_string(),
        "started_at": st.started_at,
        "blender_version": st.blender_version,
        "uptime_s": st.uptime_s,
        "idle_seconds": st.idle_seconds,
        "gpu": st.gpu,
    });
    if let Some(fs) = &st.runtime_fs {
        out["runtime_fs"] = json!(fs);
    }
    out
}

/// Fast-path lookup from the session record on disk without a pre-flight socket ping: the
/// session's daemon holds its life lock. The caller falls back to `ensure_session_slow` only if
/// connecting fails or the connection drops before the first reply.
fn fast_record_session(mgr: &SessionManager, name: &str) -> Option<Session> {
    let rec = mgr.read_record(name)?;
    let pid = mgr.liveness(name).ok()?.pid()?;
    let sock = rec.socket_path;
    if !sock.exists() {
        return None;
    }
    Some(Session {
        session_id: name.to_string(),
        socket_path: sock,
        token: Some(rec.token),
        pid: Some(pid),
        recovery: None,
    })
}

pub fn ensure_session_slow(paths: &Paths, name: &str) -> Result<Session, CliError> {
    // A generated id names one document, never a name a new worker may take over: with no
    // live lock (closed, crashed or never started) it is stale and stays attach-only. A worker
    // still starting holds its lock, so attaching to it is fine.
    let mgr = paths.manager();
    let starting = mgr.liveness(name).is_ok_and(|liveness| liveness.is_alive());
    if !starting && logical::reserve_name(&paths.runtime_root(), name).map_err(logical_error)? {
        return Err(generated_error(name));
    }
    let (client, recovery) = mgr.ensure_running_ex(name).map_err(map_sup_err)?;
    let session = Session {
        session_id: name.to_string(),
        socket_path: client.socket_path().to_path_buf(),
        token: Some(client.token().to_string()),
        pid: mgr.liveness(name).ok().and_then(|l| l.pid()),
        recovery,
    };
    // The lock was already held: this call attached to a caller's live or booting worker
    // rather than starting one, so that caller's exit must not close it.
    if starting && let Some(token) = session.token.as_deref() {
        // Nothing was sent yet: adoption is what keeps another caller's exit from closing
        // this attached worker, so its failure is the caller's to see (and retry).
        mgr.mark_adopted(name, token).map_err(map_sup_err)?;
    }
    Ok(session)
}

pub fn ensure_session(paths: &Paths, name: &str, start: Start) -> Result<Session, CliError> {
    if let Err(error) = ba_supervisor::validate_session_id(name) {
        return Err(map_sup_err(error));
    }
    let mgr = paths.manager();
    if let Some(fast) = fast_record_session(&mgr, name) {
        // This call merely attached to a live worker another caller may have started: record
        // its generation as adopted, so that caller's exit does not close it. A session about
        // to be stopped needs no adoption.
        if !matches!(start, Start::AttachOnly(AttachReason::Shutdown))
            && let Some(token) = fast.token.as_deref()
        {
            mgr.mark_adopted(name, token).map_err(map_sup_err)?;
        }
        return Ok(fast);
    }
    // Not live. A pending reset and a generated id each reserve one document, not a name a
    // start may take over; only an ordinary name may start here.
    let root = paths.runtime_root();
    if has_pending(&root, name)? {
        return Err(pending_error(name));
    }
    // A generated id that no worker holds is stale: never reuse it. One whose worker is still
    // starting is not, and the slow path may attach to it.
    let starting = mgr.liveness(name).is_ok_and(|liveness| liveness.is_alive());
    if !starting && is_generated(&root, name)? {
        return Err(generated_error(name));
    }
    match start {
        Start::Auto => ensure_session_slow(paths, name),
        Start::Disabled => Err(CliError::connection(format!(
            "session '{name}' is not running (and --no-start was passed)"
        ))
        .with_hint(format!(
            "Start it first with: ba --session {name} daemon start"
        ))
        .with_details(json!({"session": name}))),
        Start::AttachOnly(reason) => Err(attach_error(name, reason)),
    }
}

/// `stopped: true` only once the daemon has exited; a daemon still running when the wait ends
/// is reported as `state: "stopping"` with why, its pid and what ends it.
fn stop_json(name: &str, outcome: &StopOutcome, how: StopWait) -> Value {
    let mut out = json!({
        "session_id": name,
        "stopped": outcome.stopped,
    });
    if outcome.was_running {
        out["elapsed_ms"] = ((outcome.elapsed.as_secs_f64() * 10_000.0).round() / 10.0).into();
    }
    if outcome.was_running && !outcome.stopped {
        out["state"] = "stopping".into();
        out["pid"] = outcome.pid.into();
        out["not_exited"] = ba_supervisor::not_exited(
            name,
            outcome.pid,
            &ba_supervisor::ExitWait {
                exited: false,
                reason: outcome.reason.clone(),
                running: outcome.running.clone(),
            },
        );
        out["hint"] = if how.kill && cfg!(windows) {
            format!("Session '{name}' did not exit even when told to stop; check its pid.")
        } else if how.kill {
            format!("Session '{name}' did not exit even when signalled; check its pid.")
        } else if cfg!(windows) {
            format!("Session '{name}' has not exited: run 'ba daemon stop --session {name} --kill' to force its processes to exit.")
        } else {
            format!("Session '{name}' has not exited: run 'ba daemon stop --session {name} --kill' to SIGTERM, then SIGKILL its processes.")
        }
        .into();
    }
    out
}

/// Explicit close tombstones the session's operation keys, so a retried open/reset key can
/// never replay a scene from the generation that ended. The receipt store locks internally,
/// so this is called without a session lock held.
pub fn tombstone(paths: &Paths, name: &str) -> Result<(), CliError> {
    receipt::close(&paths.runtime_root(), name).map_err(|error| {
        CliError::internal(format!(
            "session '{name}' is closed, but its operation keys could not be tombstoned: {error}"
        ))
        .with_hint("A retried session.open/session.reset request_key may replay a scene from the closed session; use a new request_key.")
        .with_details(json!({"session": name}))
    })
}

pub fn stop_session(paths: &Paths, name: &str, how: StopWait) -> Result<Value, CliError> {
    let mgr = paths.manager();
    let outcome = mgr.stop_with(name, how.kill).map_err(map_sup_err)?;
    tombstone(paths, name)?;
    Ok(stop_json(name, &outcome, how))
}

pub fn stop_default_or_hint(paths: &Paths, how: StopWait) -> Result<Value, CliError> {
    let mgr = paths.manager();
    let outcome = mgr.stop_with("default", how.kill).map_err(map_sup_err)?;
    tombstone(paths, "default")?;
    if outcome.was_running {
        return Ok(stop_json("default", &outcome, how));
    }
    let running: Vec<String> = mgr
        .list_sessions()
        .into_iter()
        .filter(|st| st.running)
        .map(|st| st.session_id)
        .collect();
    if running.is_empty() {
        return Ok(json!({
            "session_id": "default",
            "stopped": false,
            "running_sessions": [],
        }));
    }
    let list_str = running.join(", ");
    Ok(json!({
        "session_id": "default",
        "stopped": false,
        "running_sessions": running,
        "hint": format!(
            "Session 'default' is not running, but other sessions are active: [{list_str}]. Stop one with 'ba daemon stop --session <name>' or stop all with 'ba daemon stop --all'."
        ),
    }))
}

pub fn stop_all_sessions(paths: &Paths, how: StopWait) -> Result<Value, CliError> {
    let mgr = paths.manager();
    let mut results = Vec::new();
    let mut stopped_count = 0usize;
    for rec in mgr.list_records() {
        let outcome = mgr
            .stop_with(&rec.session_id, how.kill)
            .map_err(map_sup_err)?;
        tombstone(paths, &rec.session_id)?;
        if outcome.stopped {
            stopped_count += 1;
        }
        results.push(stop_json(&rec.session_id, &outcome, how));
    }
    Ok(json!({
        "all": true,
        "stopped_count": stopped_count,
        "sessions": results,
    }))
}

pub fn session_status(paths: &Paths, name: &str) -> Result<Value, CliError> {
    let mgr = paths.manager();
    let st = mgr.status(name).map_err(map_sup_err)?;
    Ok(status_json(&st))
}

pub fn list_sessions(paths: &Paths) -> Value {
    let mgr = paths.manager();
    let sessions: Vec<Value> = mgr.list_sessions().iter().map(status_json).collect();
    json!({
        "count": sessions.len(),
        "sessions": sessions,
    })
}

/// `path` as the filesystem names it, or absolute when it cannot be resolved (a socket that is
/// gone). Windows drive letters and separators are normalised by `std::path::absolute`.
fn comparable_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Whether two spellings name the same socket. Windows file names compare without case.
fn same_path(a: &Path, b: &Path) -> bool {
    let (a, b) = (comparable_path(a), comparable_path(b));
    #[cfg(windows)]
    {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

pub fn token_for_socket(paths: &Paths, socket: &Path) -> Option<String> {
    let mgr = paths.manager();
    for rec in mgr.list_records() {
        if same_path(&rec.socket_path, socket) {
            return Some(rec.token);
        }
    }
    None
}

fn has_pending(root: &Path, name: &str) -> Result<bool, CliError> {
    logical::pending(root, name)
        .map(|pending| pending.is_some())
        .map_err(logical_error)
}

fn is_generated(root: &Path, name: &str) -> Result<bool, CliError> {
    logical::generated(root, name).map_err(logical_error)
}

/// Whether `name` is a generated handle: one document that is never created or restarted.
pub fn generated_name(paths: &Paths, name: &str) -> Result<bool, CliError> {
    if ba_supervisor::validate_session_id(name).is_err() {
        return Ok(false);
    }
    is_generated(&paths.runtime_root(), name)
}

fn logical_error(error: String) -> CliError {
    // The supervisor's logical layer answers `CODE: message` for its own refusals.
    if let Some((code, message)) = error.split_once(": ")
        && let Ok(code) = serde_json::from_value::<ba_protocol::ErrorCode>(json!(code))
    {
        return CliError::new(code.as_str(), message.to_string());
    }
    CliError::internal(format!("session registry: {error}"))
        .with_hint("Check that the runtime root (BAKU_RUNTIME_DIR or ~/.baku) is writable.")
}

fn client_error(error: ClientError) -> CliError {
    let mut out = CliError::new(code_of(&error.code), error.message);
    if let Some(hint) = error.fix_hint {
        out = out.with_hint(hint);
    }
    if let Some(details) = error.details {
        out = out.with_details(details);
    }
    out
}

/// The CLI error type carries `&'static str` codes, so an MCP client error's code is mapped
/// to its static spelling here (busy, outcome-unknown and the rest included).
fn code_of(code: &str) -> &'static str {
    match code {
        "VALIDATION_ERROR" => "VALIDATION_ERROR",
        "NOT_FOUND" => "NOT_FOUND",
        "INVALID_STATE" => "INVALID_STATE",
        "PARSE_ERROR" => "PARSE_ERROR",
        "UNKNOWN_COMMAND" => "UNKNOWN_COMMAND",
        "AUTH_ERROR" => "AUTH_ERROR",
        "TIMEOUT" => "TIMEOUT",
        "CONNECTION_ERROR" => "CONNECTION_ERROR",
        "DAEMON_ERROR" => "DAEMON_ERROR",
        "PROTOCOL_ERROR" => "PROTOCOL_ERROR",
        "IO_ERROR" => "IO_ERROR",
        "INTERNAL_ERROR" => "INTERNAL_ERROR",
        "SCRIPT_ERROR" => "SCRIPT_ERROR",
        "DRIVER_UNSAFE" => "DRIVER_UNSAFE",
        "BLENDER_ERROR" => "BLENDER_ERROR",
        "JOB_CANCELLED" => "JOB_CANCELLED",
        "SESSION_STOPPING" => "SESSION_STOPPING",
        "SESSION_BUSY" => "SESSION_BUSY",
        "SESSION_CAPACITY" => "SESSION_CAPACITY",
        "SESSION_RESTORE_FAILED" => "SESSION_RESTORE_FAILED",
        "OUTCOME_UNKNOWN" => "OUTCOME_UNKNOWN",
        _ => "DAEMON_ERROR",
    }
}

pub fn generated_error(name: &str) -> CliError {
    CliError::not_found(format!(
        "session '{name}' is not live: a generated id is attach-only and never starts a new scene"
    ))
    .with_hint("Run ba session.list for the ids that exist, or open/reset a name of your own (e.g. ba --session film7-shot04 session.reset).")
    .with_details(json!({"session": name}))
    .with_retryable(false)
}

fn pending_error(name: &str) -> CliError {
    CliError::not_found(format!(
        "session '{name}' is a pending reset: no worker has started for it yet"
    ))
    .with_hint("Its first scene or script call materializes it; session.shutdown drops it without starting one.")
    .with_details(json!({"session": name, "state": "pending"}))
    .with_retryable(false)
}

pub fn attach_error(name: &str, reason: AttachReason) -> CliError {
    let error = match reason {
        AttachReason::Shutdown => CliError::not_found(format!(
            "session '{name}' is not running, so there is nothing to stop"
        ))
        .with_hint("session.shutdown never starts a session; 'ba --session <name> daemon start' does, only if you mean to create a new scene.")
        .with_details(json!({"session": name, "stopped": false})),
        AttachReason::Jobs => CliError::not_found(format!(
            "session '{name}' is not live; job.* calls never start a session"
        ))
        .with_hint("Run ba session.list; a job's result lives with the session that ran it.")
        .with_details(json!({"session": name})),
    };
    error.with_retryable(false)
}

/// One keyed creation, or a command on a session that is still a pending reset, goes through
/// the shared logical call, so CLI and MCP materialize, close and replay alike. Everything
/// else keeps the CLI's direct daemon flow.
pub fn logical_dispatch(
    globals: &Globals,
    command: &str,
    params: &Value,
) -> Result<Option<Value>, CliError> {
    let creating = ba_mcp::tools::policy(command) == ba_mcp::tools::ToolPolicy::CreateOrReplace;
    if globals.request_key.is_some() && !creating {
        return Err(CliError::validation(format!(
            "--request-key applies to session.open and session.reset, not {command}"
        ))
        .with_hint(
            "Pass one stable --request-key per logical attempt; other commands need none.",
        ));
    }
    let key = globals.request_key.as_deref();
    if globals.socket.is_some() {
        // A fixed socket has no logical registry (no pending, no generated ids), but a keyed
        // creation still shares the operation receipt path; everything else stays direct.
        return match key {
            Some(key) => {
                call_logical(globals, &globals.session_name(), command, params, Some(key)).map(Some)
            }
            None => Ok(None),
        };
    }
    let name = globals.session_name();
    if ba_supervisor::validate_session_id(&name).is_err() {
        return Ok(None); // the direct path reports the invalid id, as before
    }
    if let Some(key) = key {
        return call_logical(globals, &name, command, params, Some(key)).map(Some);
    }
    // A pending reset materializes on its first worker call; session.shutdown drops one
    // without starting anything. job.* never starts a session, so it stays on the direct path.
    let root = runtime_root(globals);
    if (!is_job(command) && has_pending(&root, &name)?)
        || ba_supervisor::parking::is_parked(&root, &name).map_err(logical_error)?
        || ba_supervisor::parking::expiry(&root, &name)
            .map_err(logical_error)?
            .is_some()
    {
        return call_logical(globals, &name, command, params, None).map(Some);
    }
    Ok(None)
}

pub(crate) fn call_logical(
    globals: &Globals,
    name: &str,
    command: &str,
    params: &Value,
    key: Option<&str>,
) -> Result<Value, CliError> {
    let options = SessionClientOptions {
        session_id: name.to_string(),
        runtime_dir: globals.runtime_dir.clone(),
        socket_path: globals.socket.clone(),
        token: globals.token.clone(),
        autostart: !globals.no_start,
        respect_env: std::env::var_os("BAKU_SOCKET").is_none(),
        ..Default::default()
    };
    ba_mcp::logical_call(options, command, params.clone(), key).map_err(client_error)
}

/// `ba session.list`: this runtime root's logical view (running, starting and pending),
/// without starting or pinging any session. `ba daemon list` stays the physical view.
pub fn list_logical(globals: &Globals) -> Result<Value, CliError> {
    if let Some(socket) = &globals.socket {
        let options = SessionClientOptions {
            socket_path: Some(socket.clone()),
            token: globals.token.clone(),
            respect_env: false,
            runtime_dir: globals.runtime_dir.clone(),
            ..Default::default()
        };
        let name = ba_mcp::client::fixed_identity(&options).map_err(client_error)?;
        return Ok(json!({"sessions":[name],"entries":[{"session":name,"state":"running"}]}));
    }
    logical::list(&runtime_root(globals)).map_err(logical_error)
}

pub fn resolve_for_call(globals: &Globals, start: Start) -> Result<Session, CliError> {
    let paths = Paths::resolve(globals.runtime_dir.as_deref());
    if let Some(socket) = &globals.socket {
        let token = globals
            .token
            .clone()
            .or_else(|| std::env::var("BAKU_TOKEN").ok().filter(|v| !v.is_empty()))
            .or_else(|| token_for_socket(&paths, socket));
        return Ok(Session {
            session_id: globals.session_name(),
            socket_path: socket.clone(),
            token,
            pid: None,
            recovery: None,
        });
    }
    let name = globals.session_name();
    let mut sess = ensure_session(&paths, &name, start)?;
    if let Some(tok) = &globals.token {
        sess.token = Some(tok.clone());
    }
    let _ = ErrorCode::ValidationError;
    Ok(sess)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_socket_spellings_match() {
        assert!(same_path(Path::new("a.sock"), Path::new("a.sock")));
        assert!(!same_path(Path::new("a.sock"), Path::new("b.sock")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_socket_spellings_ignore_case_and_separators() {
        assert!(same_path(
            Path::new(r"C:\Users\A\baku\s.sock"),
            Path::new("c:/users/a/baku/s.sock")
        ));
    }

    #[test]
    fn job_and_shutdown_are_attach_only() {
        assert_eq!(
            Start::for_command("job.list", false),
            Start::AttachOnly(AttachReason::Jobs)
        );
        assert_eq!(
            Start::for_command("session.shutdown", false),
            Start::AttachOnly(AttachReason::Shutdown)
        );
        assert_eq!(Start::for_command("scene.inspect", false), Start::Auto);
        assert_eq!(Start::for_command("scene.inspect", true), Start::Disabled);
        assert!(!Start::for_command("job.wait", false).can_start());
        assert_eq!(
            Start::for_command("session.shutdown", true).attach_reason(),
            Some(AttachReason::Shutdown)
        );
    }
}
