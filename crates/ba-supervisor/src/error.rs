//! Error type for session supervision, daemon spawning and worker pools (RS-14).

use crate::boot::Stage;
use ba_protocol::error::ErrorBody;
use ba_protocol::{CommandError, ErrorCode};
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

pub type Result<T> = std::result::Result<T, SupervisorError>;

/// Errors produced by the supervisor. Every variant carries enough context for
/// an agent to fix the problem without reading the daemon log first.
#[derive(Debug)]
pub enum SupervisorError {
    /// Session name failed the portable identifier rules.
    InvalidSessionId { session_id: String },
    /// Filesystem / socket I/O failure with the operation that failed.
    Io { context: String, source: io::Error },
    /// The daemon answered with a ba_protocol error body.
    Remote(ErrorBody),
    /// No ba-daemon executable could be located.
    DaemonNotFound { searched: Vec<String> },
    /// The daemon exited before it ever answered session.ping, in boot stage `stage`.
    DaemonExited {
        pid: u32,
        stage: Stage,
        status: String,
        log_file: PathBuf,
        log_tail: String,
    },
    /// The booting daemon made no progress for `stalled` in `stage` and was stopped.
    BootStalled {
        pid: u32,
        stage: Stage,
        stalled: Duration,
        log_file: PathBuf,
        log_tail: String,
    },
    /// The session registry disappeared between two operations.
    NotRegistered { session_id: String },
    /// The session's daemon holds its lock (it runs) but cannot be reached or ended.
    Unreachable {
        session_id: String,
        pid: Option<u32>,
        reason: String,
    },
    /// Recovery after a mid-command connection loss also failed.
    RecoveryFailed { command: String, original: String },
    /// Invalid argument supplied by the caller.
    InvalidArgument(String),
    /// A worker thread panicked (or another unexpected internal state).
    Internal(String),
}

impl SupervisorError {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    /// True when the error means the socket connection itself broke, so a
    /// crash-recovery respawn is worthwhile. Protocol-level errors (a daemon
    /// that answered ok:false) are not retried.
    pub fn is_connection_error(&self) -> bool {
        matches!(self, Self::Io { .. })
    }

    /// Short, actionable hint mirroring CommandError::fix_hint.
    pub fn hint(&self) -> &'static str {
        match self {
            Self::InvalidSessionId { .. } => {
                "Use 1-64 characters from [A-Za-z0-9._-], starting with a letter or digit."
            }
            Self::Io { .. } => "Check that the runtime directory exists and is writable.",
            Self::Remote(_) => "The daemon rejected the command; inspect the error details.",
            Self::DaemonNotFound { .. } => {
                "Build the workspace (cargo build -p ba-daemon) or set BAKU_DAEMON_BIN to the ba-daemon binary."
            }
            Self::DaemonExited { .. } => {
                "Read the daemon's log tail for why it exited at that stage (a missing libbaku.so, a Blender or GPU init failure)."
            }
            Self::BootStalled { .. } => {
                "The daemon was stuck at that stage (blocked on disk or a GPU driver): read its log tail, check the machine (kernel log for the GPU), then retry."
            }
            Self::NotRegistered { .. } => {
                "Retry; the session state file was removed while starting."
            }
            Self::RecoveryFailed { .. } => {
                "The daemon crashed twice. Check the session log before retrying the command."
            }
            Self::Unreachable { .. } => {
                "Retry shortly (a daemon re-binds a removed socket file), or end it with 'ba daemon stop --session <name> --kill'."
            }
            Self::InvalidArgument(_) => "Fix the argument value and retry.",
            Self::Internal(_) => "Retry; if it persists, report the supervisor log line.",
        }
    }

    /// Structured details for a failed boot: the daemon's pid, its stage and its log.
    pub fn details(&self) -> Option<Value> {
        match self {
            Self::DaemonExited {
                pid,
                stage,
                log_file,
                ..
            }
            | Self::BootStalled {
                pid,
                stage,
                log_file,
                ..
            } => Some(json!({
                "pid": pid,
                "stage": stage.as_str(),
                "log_file": log_file.display().to_string(),
            })),
            _ => None,
        }
    }

    /// A ba_protocol error body, when this is a remote command failure.
    pub fn error_body(&self) -> Option<&ErrorBody> {
        match self {
            Self::Remote(body) => Some(body),
            _ => None,
        }
    }

    /// Convert to the wire-level error body used by job/pool handlers.
    pub fn to_body(&self) -> ErrorBody {
        if let Self::Remote(body) = self {
            return body.clone();
        }
        let code = match self {
            Self::InvalidSessionId { .. } | Self::InvalidArgument(_) => ErrorCode::ValidationError,
            Self::DaemonNotFound { .. } | Self::NotRegistered { .. } => ErrorCode::NotFound,
            Self::DaemonExited { .. }
            | Self::BootStalled { .. }
            | Self::RecoveryFailed { .. }
            | Self::Unreachable { .. } => ErrorCode::InvalidState,
            Self::Io { .. } | Self::Internal(_) | Self::Remote(_) => ErrorCode::InternalError,
        };
        let error = CommandError::new(code, self.to_string()).with_hint(self.hint());
        match self.details() {
            Some(details) => error.with_details(details),
            None => error,
        }
        .to_body()
    }
}

impl std::fmt::Display for SupervisorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSessionId { session_id } => {
                write!(f, "invalid session id {session_id:?}")
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Remote(body) => write!(f, "[{:?}] {}", body.code, body.message),
            Self::DaemonNotFound { searched } => write!(
                f,
                "could not locate the ba-daemon executable (searched: {})",
                if searched.is_empty() {
                    "nothing".to_string()
                } else {
                    searched.join(", ")
                }
            ),
            Self::DaemonExited {
                pid,
                stage,
                status,
                log_tail,
                ..
            } => write!(
                f,
                "ba-daemon (pid {pid}) exited during boot stage {stage} ({status}){}",
                tail_suffix(log_tail)
            ),
            Self::BootStalled {
                pid,
                stage,
                stalled,
                log_tail,
                ..
            } => write!(
                f,
                "ba-daemon (pid {pid}) made no progress for {:.1}s in boot stage {stage} and was stopped{}",
                stalled.as_secs_f64(),
                tail_suffix(log_tail)
            ),
            Self::NotRegistered { session_id } => {
                write!(f, "session {session_id:?} was not registered after start")
            }
            Self::RecoveryFailed { command, original } => write!(
                f,
                "daemon crashed again while recovering command {command:?} (original: {original})"
            ),
            Self::Unreachable {
                session_id,
                pid,
                reason,
            } => write!(
                f,
                "session {session_id:?} is running (pid {}) but unreachable: {reason}",
                pid.map(|p| p.to_string())
                    .unwrap_or_else(|| "unknown".into()),
            ),
            Self::InvalidArgument(msg) => f.write_str(msg),
            Self::Internal(msg) => f.write_str(msg),
        }
    }
}

fn tail_suffix(log_tail: &str) -> String {
    if log_tail.trim().is_empty() {
        "; it has written nothing to its log".to_string()
    } else {
        format!("; its log: {log_tail}")
    }
}

impl std::error::Error for SupervisorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<ErrorBody> for SupervisorError {
    fn from(body: ErrorBody) -> Self {
        Self::Remote(body)
    }
}
