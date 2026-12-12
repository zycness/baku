//! Daemon transport for the MCP server.
//!
//! The MCP layer is deliberately thin: every tool call becomes one
//! length-prefixed JSON request on the session's local socket. Like the Python
//! M1 oracle, it attaches to an existing session when one is registered and can
//! lazily start one otherwise.

use ba_protocol::error::ErrorBody;
use ba_protocol::transport::{self, Stream};
use ba_protocol::{BaConfig, ErrorCode, Request, Response, silence_limit, write_frame};
use ba_supervisor::SessionManager;
use serde_json::{Value, json};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

pub const CODE_CONNECTION_ERROR: &str = "CONNECTION_ERROR";
pub const CODE_TIMEOUT: &str = "TIMEOUT";
pub const CODE_DAEMON_ERROR: &str = "DAEMON_ERROR";
pub const CODE_PROTOCOL_ERROR: &str = "PROTOCOL_ERROR";

/// A command execution failure surfaced to the MCP client as a tool error.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientError {
    pub code: String,
    pub message: String,
    pub fix_hint: Option<String>,
    pub details: Option<Value>,
}

impl ClientError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            fix_hint: None,
            details: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.fix_hint = Some(hint.into());
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    fn connection(message: impl Into<String>) -> Self {
        Self::new(CODE_CONNECTION_ERROR, message)
            .with_hint("Start a session with 'ba daemon start' or pass BAKU_SOCKET.")
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for ClientError {}

/// Anything that can execute a Baku command. Tests inject fakes; the
/// process uses SessionClient.
pub trait RpcClient {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError>;

    /// Like [`RpcClient::call`], handing each ProgressEvent the daemon streams
    /// before the response (job.wait stream_progress) to `progress`, and each of its
    /// keepalives (`{"keepalive": true}`: still working).
    fn call_streaming(
        &mut self,
        cmd: &str,
        params: Value,
        progress: &mut dyn FnMut(Value),
    ) -> Result<Value, ClientError> {
        let _ = progress;
        self.call(cmd, params)
    }

    /// Release owned resources (for example an auto-started daemon).
    fn close(&mut self) {}

    /// Whether a call reaches a running daemon without connecting or starting one.
    fn is_open(&self) -> bool {
        true
    }

    /// The build the daemon that answered reported; `None` from a daemon older than the
    /// protocol's `build` field. Clients treat `None` and any other build as stale.
    fn daemon_build(&mut self) -> Option<String> {
        // A client that does not speak to a real daemon (tests, in-process fakes) is the
        // current build, so no notice is invented.
        Some(env!("BA_BUILD_COMMIT").to_string())
    }
}

/// A connection to one daemon socket using the ba-protocol framing.
pub struct BlenderClient {
    socket: PathBuf,
    stream: Stream,
    token: Option<String>,
    next_id: u64,
    /// Build of the daemon that answered the last call (`None` when it predates the field).
    build: Option<String>,
}

impl BlenderClient {
    pub fn connect(socket: impl Into<PathBuf>, token: Option<String>) -> Result<Self, ClientError> {
        let socket = socket.into();
        let stream = transport::connect(&socket).map_err(|e| {
            ClientError::connection(format!(
                "cannot connect to daemon socket {}: {e}",
                socket.display()
            ))
        })?;
        Self::from_stream(socket, stream, token)
    }

    pub fn from_stream(
        socket: impl Into<PathBuf>,
        stream: Stream,
        token: Option<String>,
    ) -> Result<Self, ClientError> {
        // A working daemon sends keepalives: only silence this long means it stopped.
        let silence = silence_limit();
        stream.set_read_timeout(Some(silence)).map_err(|e| {
            ClientError::new(
                CODE_CONNECTION_ERROR,
                format!("cannot set read timeout: {e}"),
            )
        })?;
        stream.set_write_timeout(Some(silence)).map_err(|e| {
            ClientError::new(
                CODE_CONNECTION_ERROR,
                format!("cannot set write timeout: {e}"),
            )
        })?;
        Ok(Self {
            socket: socket.into(),
            stream,
            token,
            next_id: 0,
            build: None,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Build of the daemon that answered the last call.
    pub fn daemon_build(&self) -> Option<String> {
        self.build.clone()
    }

    pub fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        self.call_streaming(cmd, params, &mut |_| {})
    }

    /// Send one request; frames without "ok" before the response (ProgressEvents and
    /// keepalives) go to `progress`.
    pub fn call_streaming(
        &mut self,
        cmd: &str,
        params: Value,
        progress: &mut dyn FnMut(Value),
    ) -> Result<Value, ClientError> {
        self.next_id += 1;
        let id = format!("mcp-{}", self.next_id);
        let request = Request {
            id: Some(id),
            cmd: cmd.to_string(),
            params,
            token: self.token.clone(),
            protocol: ba_protocol::PROTOCOL_VERSION,
        };
        write_frame(&mut self.stream, &request)
            .map_err(|e| ClientError::connection(format!("cannot write request to daemon: {e}")))?;

        let progress = std::cell::RefCell::new(progress);
        let response = Response::read_heard(
            &mut self.stream,
            &mut |event| (progress.borrow_mut())(event),
            &mut || (progress.borrow_mut())(ba_protocol::keepalive()),
        )
        .map_err(|e| match e.kind() {
            io::ErrorKind::InvalidData => {
                ClientError::new(CODE_PROTOCOL_ERROR, format!("invalid daemon response: {e}"))
            }
            _ => io_error_to_client(e),
        })?
        .ok_or_else(|| ClientError::connection("daemon closed the socket before responding"))?;

        self.build = response.build.clone();
        if response.ok {
            Ok(response.result.unwrap_or(Value::Null))
        } else if let Some(error) = response.error {
            Err(error_body_to_client(error))
        } else {
            Err(ClientError::new(
                CODE_PROTOCOL_ERROR,
                "daemon returned ok=false without an error body",
            ))
        }
    }
}

fn io_error_to_client(error: io::Error) -> ClientError {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        ClientError::connection(format!(
            "the daemon stopped responding: nothing for {} s, not even a keepalive",
            silence_limit().as_secs()
        ))
        .with_hint("It is hung or gone; the command may or may not have run. The next call replaces the daemon; check the scene before repeating a change.")
        .with_details(json!({"silent_ms": silence_limit().as_millis() as u64}))
    } else {
        ClientError::connection(format!("lost connection to daemon: {error}"))
    }
}

fn error_code_name(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::AuthError => "AUTH_ERROR",
        ErrorCode::ParseError => "PARSE_ERROR",
        ErrorCode::UnknownCommand => "UNKNOWN_COMMAND",
        ErrorCode::ValidationError => "VALIDATION_ERROR",
        ErrorCode::NotFound => "NOT_FOUND",
        ErrorCode::InvalidState => "INVALID_STATE",
        ErrorCode::DriverUnsafe => "DRIVER_UNSAFE",
        ErrorCode::BlenderError => "BLENDER_ERROR",
        ErrorCode::JobCancelled => "JOB_CANCELLED",
        ErrorCode::Timeout => "TIMEOUT",
        ErrorCode::SessionStopping => "SESSION_STOPPING",
        ErrorCode::ScriptError => "SCRIPT_ERROR",
        ErrorCode::InternalError => "INTERNAL_ERROR",
    }
}

fn error_body_to_client(error: ErrorBody) -> ClientError {
    let mut out = ClientError::new(error_code_name(error.code), error.message);
    out.fix_hint = error.fix_hint;
    out.details = error.details;
    out
}

/// Where a session lives and how to authenticate to it.
#[derive(Debug, Clone)]
pub struct SessionTarget {
    pub session_id: String,
    pub socket_path: PathBuf,
    pub token: Option<String>,
}

/// Options for the lazy session client.
#[derive(Debug, Clone)]
pub struct SessionClientOptions {
    pub session_id: String,
    pub runtime_dir: Option<PathBuf>,
    pub socket_path: Option<PathBuf>,
    pub token: Option<String>,
    /// Start (or recover) the session through the supervisor when no live socket is found;
    /// never with an explicit socket.
    pub autostart: bool,
    /// Read BAKU_SOCKET / BAKU_TOKEN from the environment.
    pub respect_env: bool,
    /// Optional explicit ba-daemon binary (otherwise discovered).
    pub daemon_bin: Option<PathBuf>,
    /// Optional explicit ba CLI binary used for 'ba daemon start'.
    pub cli_bin: Option<PathBuf>,
}

impl Default for SessionClientOptions {
    fn default() -> Self {
        Self {
            session_id: "default".to_string(),
            runtime_dir: None,
            socket_path: None,
            token: None,
            autostart: true,
            respect_env: true,
            daemon_bin: None,
            cli_bin: None,
        }
    }
}

/// Lazy, reconnecting daemon client used by the stdio MCP server.
pub struct SessionClient {
    options: SessionClientOptions,
    runtime_root: PathBuf,
    conn: Option<BlenderClient>,
    started_by_us: bool,
    /// Build the daemon reported last (`None` before the first answer or from an old daemon).
    build: Option<String>,
}

impl SessionClient {
    pub fn new(options: SessionClientOptions) -> Self {
        let manager = SessionManager::new(options.runtime_dir.clone(), BaConfig::default());
        Self {
            options,
            runtime_root: manager.runtime_root,
            conn: None,
            started_by_us: false,
            build: None,
        }
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    /// Whether a daemon connection is open (the next call sends without connecting).
    pub fn is_connected(&self) -> bool {
        self.conn.is_some()
    }

    /// Whether this client started the daemon it is connected to.
    pub fn started_daemon(&self) -> bool {
        self.started_by_us
    }

    /// Refuse a session whose daemon speaks another wire protocol (one from before keepalives
    /// would look hung during any long command), before anything is sent. An explicit socket
    /// names no session record to read it from.
    fn check_protocol(&self) -> Result<(), ClientError> {
        if self.explicit_socket() {
            return Ok(());
        }
        let manager = SessionManager::new(Some(self.runtime_root.clone()), BaConfig::default());
        let ours = ba_protocol::PROTOCOL_VERSION;
        let session = &self.options.session_id;
        match manager.protocol_of(session) {
            Some(theirs) if theirs != ours => {
                let restart = if theirs < ours {
                    format!(
                        "Restart the session's daemon: save, then ba daemon restart --session {session} (that ends what it runs)."
                    )
                } else {
                    "Restart this MCP server so it runs the same ba as the daemon.".to_string()
                };
                let described = match theirs {
                    0 => "none (ba 0.4.0 or older)".to_string(),
                    version => version.to_string(),
                };
                Err(ClientError::new(
                    ErrorCode::InvalidState.as_str(),
                    format!("ba protocol mismatch: session '{session}' runs a daemon on protocol {described}, this ba speaks protocol {ours}; nothing was sent. {restart}"),
                )
                .with_hint(restart)
                .with_details(json!({"session": session, "daemon_protocol": theirs, "client_protocol": ours})))
            }
            _ => Ok(()),
        }
    }

    fn connect(&mut self) -> Result<(), ClientError> {
        let target = resolve_session_target(&self.options, &self.runtime_root)?;
        check_socket_path(&target.socket_path)?;
        let autostart = self.options.autostart && !self.explicit_socket();

        if target.socket_path.exists() {
            match BlenderClient::connect(target.socket_path.clone(), target.token.clone()) {
                Ok(conn) => {
                    self.conn = Some(conn);
                    return Ok(());
                }
                Err(error) => {
                    if !autostart {
                        return Err(error.with_hint(format!(
                            "Socket {} exists but refused the connection; start 'ba daemon start --session {}'.",
                            target.socket_path.display(),
                            self.options.session_id
                        )));
                    }
                }
            }
        } else if !autostart {
            return Err(ClientError::connection(format!(
                "no daemon socket at {}",
                target.socket_path.display()
            ))
            .with_details(json!({
                "session_id": self.options.session_id,
                "socket_path": target.socket_path,
            })));
        }

        self.start_daemon()
    }

    /// An explicit socket names one daemon; the supervisor never starts one there.
    fn explicit_socket(&self) -> bool {
        self.options.socket_path.is_some()
            || (self.options.respect_env && std::env::var_os("BAKU_SOCKET").is_some())
    }

    /// Start or recover the session through the supervisor, the one way ba starts a daemon.
    fn start_daemon(&mut self) -> Result<(), ClientError> {
        let config = launch_config(self.options.respect_env, |name| std::env::var(name).ok());
        let mut mgr = SessionManager::new(Some(self.runtime_root.clone()), config);
        if let Some(ref daemon_bin) = self.options.daemon_bin {
            mgr.set_daemon_program(daemon_bin.clone());
        }
        let client = mgr
            .ensure_running(&self.options.session_id)
            .map_err(|error| {
                let mut details = json!({"session_id": self.options.session_id});
                if let (Some(map), Some(Value::Object(boot))) =
                    (details.as_object_mut(), error.details())
                {
                    map.extend(boot);
                }
                ClientError::new(CODE_DAEMON_ERROR, error.to_string())
                    .with_hint(error.hint())
                    .with_details(details)
            })?;
        let conn = BlenderClient::connect(
            client.socket_path().to_path_buf(),
            Some(client.token().to_string()),
        )?;
        self.conn = Some(conn);
        self.started_by_us = true;
        Ok(())
    }
}

impl RpcClient for SessionClient {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        self.call_streaming(cmd, params, &mut |_| {})
    }

    fn is_open(&self) -> bool {
        self.is_connected()
    }

    fn daemon_build(&mut self) -> Option<String> {
        self.build.clone()
    }

    fn call_streaming(
        &mut self,
        cmd: &str,
        params: Value,
        progress: &mut dyn FnMut(Value),
    ) -> Result<Value, ClientError> {
        // This client keeps its connection open between calls, so the daemon it
        // belongs to may have exited meanwhile (idle shutdown releases its VRAM and
        // removes the socket). Reconnect before sending rather than after a failed
        // request, so nothing can run twice.
        if self
            .conn
            .as_ref()
            .is_some_and(|conn| !conn.socket_path().exists())
        {
            self.conn = None;
        }
        if self.conn.is_none() {
            self.connect()?;
        }
        if !matches!(cmd, "session.ping" | "session.shutdown") {
            self.check_protocol()?;
        }
        let mut result = match self.conn.as_mut() {
            Some(conn) => conn.call_streaming(cmd, params.clone(), progress),
            None => Err(ClientError::connection("daemon connection is not open")),
        };
        // A daemon shutting down refused it unrun: send it to the fresh one the supervisor starts
        // once the old one has exited.
        if let Err(error) = &result
            && error.code == ErrorCode::SessionStopping.as_str()
            && self.options.autostart
            && !self.explicit_socket()
        {
            self.conn = None;
            self.start_daemon()?;
            if let Some(conn) = self.conn.as_mut() {
                result = conn.call_streaming(cmd, params, progress);
            }
        }
        if let Some(build) = self.conn.as_ref().and_then(BlenderClient::daemon_build) {
            self.build = Some(build);
        }
        if let Err(error) = &result
            && (error.code == CODE_CONNECTION_ERROR || error.code == CODE_TIMEOUT)
        {
            self.conn = None;
        }
        if cmd == "session.shutdown" {
            self.conn = None;
            let manager = SessionManager::new(Some(self.runtime_root.clone()), BaConfig::default());
            return result.map(|mut value| {
                manager.await_shutdown_exit(&mut value, &self.options.session_id);
                value
            });
        }
        result
    }

    fn close(&mut self) {
        if self.started_by_us
            && let Some(conn) = self.conn.as_mut()
        {
            let _ = conn.call("session.shutdown", json!({}));
        }
        self.conn = None;
        self.started_by_us = false;
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        self.close();
    }
}

/// Config for an auto-started daemon: like the ba CLI, BAKU_GPU and the
/// other BAKU_* overrides apply when the environment is respected.
pub fn launch_config<F>(respect_env: bool, get: F) -> BaConfig
where
    F: FnMut(&str) -> Option<String>,
{
    let mut config = BaConfig::default();
    if respect_env {
        let _ = config.apply_env_overrides_with(get);
    }
    config
}

/// Compute the runtime root exactly like ba-supervisor does.
pub fn runtime_root(runtime_dir: Option<PathBuf>) -> PathBuf {
    SessionManager::new(runtime_dir, BaConfig::default()).runtime_root
}

/// Resolve the socket and token for a session.
///
/// Precedence: explicit socket, BAKU_SOCKET, the supervisor session record of a daemon
/// that holds its life lock, then the supervisor's socket path for the session.
pub fn resolve_session_target(
    options: &SessionClientOptions,
    runtime_root: &Path,
) -> Result<SessionTarget, ClientError> {
    validate_session_id(&options.session_id)?;

    let env_socket = if options.respect_env {
        std::env::var_os("BAKU_SOCKET").map(PathBuf::from)
    } else {
        None
    };
    let env_token = if options.respect_env {
        std::env::var_os("BAKU_TOKEN").map(|value| value.to_string_lossy().into_owned())
    } else {
        None
    };

    if let Some(socket) = options.socket_path.clone().or(env_socket) {
        return Ok(SessionTarget {
            session_id: options.session_id.clone(),
            socket_path: socket,
            token: options.token.clone().or(env_token),
        });
    }

    let manager = SessionManager::new(Some(runtime_root.to_path_buf()), BaConfig::default());
    if let Some(record) = manager.read_record(&options.session_id)
        && manager
            .liveness(&options.session_id)
            .is_ok_and(|liveness| liveness.is_alive())
    {
        return Ok(SessionTarget {
            session_id: options.session_id.clone(),
            socket_path: record.socket_path,
            token: options.token.clone().or(Some(record.token)).or(env_token),
        });
    }

    Ok(SessionTarget {
        session_id: options.session_id.clone(),
        socket_path: ba_supervisor::socket_path_for(runtime_root, &options.session_id),
        token: options.token.clone().or(env_token),
    })
}

pub fn validate_session_id(session_id: &str) -> Result<(), ClientError> {
    let valid_len = !session_id.is_empty() && session_id.len() <= 64;
    let valid_chars = session_id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    if valid_len && valid_chars {
        Ok(())
    } else {
        Err(ClientError::new(
            "VALIDATION_ERROR",
            format!("invalid session id '{session_id}'"),
        )
        .with_hint("Session ids are 1-64 characters of [A-Za-z0-9._-]."))
    }
}

fn check_socket_path(path: &Path) -> Result<(), ClientError> {
    // Only the AF_UNIX transports have a path length limit; the check gives the caller a
    // fix-oriented error before the platform's own terse one.
    let max = transport::MAX_ENDPOINT_PATH_BYTES;
    let len = path.as_os_str().as_encoded_bytes().len();
    if len > max {
        return Err(ClientError::connection(format!(
            "socket path is {len} bytes (the AF_UNIX limit is {max}): {}",
            path.display()
        ))
        .with_hint("Use a shorter runtime dir or pass BAKU_SOCKET to a short path."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn af_unix_socket_paths_stay_under_the_limit() {
        let max = transport::MAX_ENDPOINT_PATH_BYTES;
        assert!(check_socket_path(Path::new(&"a".repeat(max))).is_ok());
        let too_long = "a".repeat(max + 1);
        let error = check_socket_path(Path::new(&too_long)).unwrap_err();
        assert!(
            error.message.contains(&format!("{} bytes", max + 1)),
            "{error}"
        );
    }
}
