//! Thin CLI adapter over the single shared `ba_supervisor::SessionManager`.
//!
//! All session state files, locks, socket path shortening, detached `ba-daemon`
//! spawning, stale cleanup, and crash recovery live exclusively in `ba-supervisor`.

use crate::args::Globals;
use crate::error::CliError;
use ba_protocol::{BaConfig, ErrorCode};
use ba_supervisor::{SessionManager, SessionStatus, StopOutcome, SupervisorError};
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
    let mgr = paths.manager();
    let (client, recovery) = mgr.ensure_running_ex(name).map_err(map_sup_err)?;
    Ok(Session {
        session_id: name.to_string(),
        socket_path: client.socket_path().to_path_buf(),
        token: Some(client.token().to_string()),
        pid: mgr.liveness(name).ok().and_then(|l| l.pid()),
        recovery,
    })
}

pub fn ensure_session(paths: &Paths, name: &str, allow_start: bool) -> Result<Session, CliError> {
    let mgr = paths.manager();
    if let Some(fast) = fast_record_session(&mgr, name) {
        return Ok(fast);
    }
    if allow_start {
        return ensure_session_slow(paths, name);
    }
    let st = mgr.status(name).map_err(map_sup_err)?;
    if !st.running {
        return Err(CliError::connection(format!(
            "session '{name}' is not running (and --no-start was passed)"
        ))
        .with_hint(format!(
            "Start it first with: ba --session {name} daemon start"
        )));
    }
    let rec = mgr.read_record(name);
    Ok(Session {
        session_id: name.to_string(),
        socket_path: st.socket_path,
        token: rec.map(|r| r.token),
        pid: st.pid,
        recovery: None,
    })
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

pub fn stop_session(paths: &Paths, name: &str, how: StopWait) -> Result<Value, CliError> {
    let mgr = paths.manager();
    let outcome = mgr.stop_with(name, how.kill).map_err(map_sup_err)?;
    Ok(stop_json(name, &outcome, how))
}

pub fn stop_default_or_hint(paths: &Paths, how: StopWait) -> Result<Value, CliError> {
    let mgr = paths.manager();
    let outcome = mgr.stop_with("default", how.kill).map_err(map_sup_err)?;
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

pub fn resolve_for_call(globals: &Globals) -> Result<Session, CliError> {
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
    let mut sess = ensure_session(&paths, &name, !globals.no_start)?;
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
}
