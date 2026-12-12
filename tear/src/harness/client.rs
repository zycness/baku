//! [`Client`]: a raw socket client over ba-protocol framing with request ids. Every error reply
//! is checked for **M-ALL-2** (known code, non-empty message and wire fix hint, VALIDATION_ERROR
//! names the offending path, never INTERNAL_ERROR) before the caller sees it; a broken connection
//! is **M-ALL-1** (the daemon died or hung up).

use ba_protocol::transport::{self, Stream};
use ba_protocol::{ErrorBody, ErrorCode, Request, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tear_host::Failure;

/// Default read timeout for one reply; a hang past it is an M-ALL-1 failure.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Client {
    stream: Stream,
    token: Option<String>,
    next_id: u64,
    /// ProgressEvent frames seen before replies (job.wait with stream_progress), in order.
    pub progress: Vec<Value>,
}

/// One reply, with the request it answers.
#[derive(Debug, Clone)]
pub struct Reply {
    pub cmd: String,
    pub params: Value,
    pub id: String,
    /// The `result` of an ok reply (Null for an error).
    pub result: Value,
    /// The error of a failed reply, already checked for M-ALL-2.
    pub error: Option<ErrorBody>,
    /// The reply frame as it came off the wire.
    pub raw: Value,
}

/// A script.run reply's return value, whole: its `result`, or the JSON file `result_file` names
/// when the value was past the inline limit.
pub fn script_value(reply: &Value) -> Result<Value, Failure> {
    let Some(path) = reply.get("result_file").and_then(Value::as_str) else {
        return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
    };
    let text = std::fs::read_to_string(path)
        .map_err(|e| Failure::assert("reply-shape@result_file", format!("{path}: {e}")))?;
    serde_json::from_str(&text)
        .map_err(|e| Failure::assert("reply-shape@result_file", format!("{path}: {e}")))
}

impl Reply {
    pub fn is_ok(&self) -> bool {
        self.error.is_none()
    }

    pub fn code(&self) -> Option<ErrorCode> {
        self.error.as_ref().map(|e| e.code)
    }

    /// The result, or a failure `{prop}@{cmd}` carrying the error when the call failed.
    pub fn expect_ok(self, prop: &str) -> Result<Value, Failure> {
        match self.error {
            None => Ok(self.result),
            Some(e) => Err(Failure::assert(
                format!("{prop}@{}", self.cmd),
                format!(
                    "{} failed with {}: {} (params {})",
                    self.cmd, e.code, e.message, self.params
                ),
            )),
        }
    }

    /// The result, or `unexpected-error@{cmd}`.
    pub fn ok(self) -> Result<Value, Failure> {
        self.expect_ok("unexpected-error")
    }

    /// The error, which must carry `code`; otherwise a mismatch `{prop}@{cmd}`.
    pub fn expect_err(self, prop: &str, code: ErrorCode) -> Result<ErrorBody, Failure> {
        match self.error {
            Some(e) if e.code == code => Ok(e),
            Some(e) => Err(Failure::mismatch(
                format!("{prop}@{}", self.cmd),
                code.as_str(),
                format!("{}: {}", e.code, e.message),
            )),
            None => Err(Failure::mismatch(
                format!("{prop}@{}", self.cmd),
                code.as_str(),
                format!("ok: {}", self.result),
            )),
        }
    }
}

impl Client {
    /// Connects to a daemon socket; `token` is sent with every request when set.
    pub fn connect(socket: &Path, token: Option<String>) -> Result<Self, Failure> {
        let stream = transport::connect(socket).map_err(|e| {
            Failure::assert(
                "M-ALL-1@connect",
                format!("connect {}: {e}", socket.display()),
            )
        })?;
        stream
            .set_read_timeout(Some(DEFAULT_TIMEOUT))
            .map_err(|e| Failure::assert("M-ALL-1@connect", e.to_string()))?;
        Ok(Self {
            stream,
            token,
            next_id: 0,
            progress: Vec::new(),
        })
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        let _ = self.stream.set_read_timeout(Some(timeout));
    }

    /// Sends one request and reads its reply (skipping progress frames). Transport errors are
    /// M-ALL-1, a reply to another id or of the wrong shape is `reply-shape`, and an error reply
    /// that breaks M-ALL-2 fails here; any other error comes back in the Reply.
    pub fn call(&mut self, cmd: &str, params: Value) -> Result<Reply, Failure> {
        self.next_id += 1;
        let id = format!("t{}", self.next_id);
        let mut req = Request::new(cmd, params.clone()).with_id(id.clone());
        req.token = self.token.clone();
        write_frame(&mut self.stream, &req)
            .map_err(|e| Failure::assert("M-ALL-1@send", format!("{cmd}: {e}")))?;
        loop {
            let frame: Option<Value> = read_frame(&mut self.stream)
                .map_err(|e| Failure::assert("M-ALL-1@reply", format!("{cmd}: {e}")))?;
            let Some(frame) = frame else {
                return Err(Failure::assert(
                    "M-ALL-1@reply",
                    format!("{cmd}: the daemon closed the connection without replying"),
                ));
            };
            let Some(ok) = frame.get("ok") else {
                if frame.get("keepalive").is_none() {
                    self.progress.push(frame);
                }
                continue;
            };
            if frame.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                return Err(Failure::mismatch(
                    "reply-shape@id",
                    json!(id),
                    frame.get("id").cloned().unwrap_or(Value::Null),
                ));
            }
            return match ok.as_bool() {
                Some(true) => {
                    let result = frame.get("result").cloned().ok_or_else(|| {
                        Failure::assert(
                            "reply-shape@result",
                            format!("{cmd}: ok reply without result: {frame}"),
                        )
                    })?;
                    Ok(Reply {
                        cmd: cmd.into(),
                        params,
                        id,
                        result,
                        error: None,
                        raw: frame,
                    })
                }
                Some(false) => {
                    let err = frame.get("error").ok_or_else(|| {
                        Failure::assert(
                            "M-ALL-2@error",
                            format!("{cmd}: failed reply without error: {frame}"),
                        )
                    })?;
                    let body = check_error(cmd, &params, err)?;
                    Ok(Reply {
                        cmd: cmd.into(),
                        params,
                        id,
                        result: Value::Null,
                        error: Some(body),
                        raw: frame,
                    })
                }
                None => Err(Failure::assert(
                    "reply-shape@ok",
                    format!("{cmd}: 'ok' isn't a boolean: {frame}"),
                )),
            };
        }
    }

    /// `call(..)?.ok()`.
    pub fn ok(&mut self, cmd: &str, params: Value) -> Result<Value, Failure> {
        self.call(cmd, params)?.ok()
    }

    /// `call(..)?.expect_err(prop, code)`.
    pub fn err(
        &mut self,
        prop: &str,
        cmd: &str,
        params: Value,
        code: ErrorCode,
    ) -> Result<ErrorBody, Failure> {
        self.call(cmd, params)?.expect_err(prop, code)
    }
}

/// M-ALL-2 on one wire error object: a known ErrorCode, a non-empty message, a non-empty
/// fix_hint on the wire (the daemon always fills in the code's default, see
/// `CommandError::to_body`), never INTERNAL_ERROR, and a VALIDATION_ERROR names the offending
/// path (`params.<key>` or one of the request's own keys).
pub fn check_error(cmd: &str, params: &Value, err: &Value) -> Result<ErrorBody, Failure> {
    let code_raw = err.get("code").cloned().unwrap_or(Value::Null);
    let code: ErrorCode = serde_json::from_value(code_raw.clone()).map_err(|_| {
        Failure::assert(
            "M-ALL-2@code",
            format!("{cmd}: unknown error code {code_raw} in {err}"),
        )
    })?;
    let message = err.get("message").and_then(Value::as_str).unwrap_or("");
    if message.trim().is_empty() {
        return Err(Failure::assert(
            "M-ALL-2@message",
            format!("{cmd}: empty message in {err}"),
        ));
    }
    let hint = err.get("fix_hint").and_then(Value::as_str).unwrap_or("");
    if hint.trim().is_empty() {
        return Err(Failure::assert(
            "M-ALL-2@fix_hint",
            format!("{cmd}: no fix_hint on the wire in {err}"),
        ));
    }
    if code == ErrorCode::InternalError {
        return Err(Failure::assert(
            "M-ALL-2@internal",
            format!("{cmd}: INTERNAL_ERROR: {message} (params {params})"),
        ));
    }
    if code == ErrorCode::ValidationError {
        let text = format!(
            "{message} {}",
            err.get("details").cloned().unwrap_or(Value::Null)
        );
        let names_key = params
            .as_object()
            .is_some_and(|o| o.keys().any(|k| text.contains(k.as_str())));
        if !text.contains("params") && !names_key {
            return Err(Failure::assert(
                "M-ALL-2@path",
                format!("{cmd}: VALIDATION_ERROR names no path: {err} (params {params})"),
            ));
        }
    }
    let body: ErrorBody = serde_json::from_value(err.clone())
        .map_err(|e| Failure::assert("M-ALL-2@shape", format!("{cmd}: {e}: {err}")))?;
    let _ = body.effective_fix_hint();
    Ok(body)
}
