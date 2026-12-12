//! Thin blocking local-socket client over the length-prefixed JSON framing.

use crate::error::CliError;
use ba_protocol::transport::{self, Stream};
use ba_protocol::{Request, Response, silence_limit, write_frame};
use serde_json::Value;
use std::io;
use std::path::Path;
use std::time::Duration;

pub struct Client {
    stream: Stream,
}

impl Client {
    pub fn connect(path: &Path) -> Result<Self, CliError> {
        let stream = transport::connect(path).map_err(|error| {
            CliError::connection(format!(
                "cannot connect to daemon socket {}: {error}",
                path.display()
            ))
            .with_hint(
                "Start it with \"ba daemon start\" (or drop --socket so the CLI auto-starts one).",
            )
            .with_details(serde_json::json!({ "socket": path.display().to_string() }))
        })?;
        Ok(Self { stream })
    }

    pub fn call(&mut self, request: &Request) -> Result<Response, CliError> {
        self.exchange(request).map_err(CallError::into_error)
    }

    /// Like call, but tells apart a request that never reached the daemon from one whose
    /// connection dropped, or whose daemon went silent, before any reply.
    pub fn exchange(&mut self, request: &Request) -> Result<Response, CallError> {
        self.exchange_within(request, silence_limit())
    }

    /// [`Self::exchange`], taking the daemon for stopped after `silence` without a frame.
    fn exchange_within(
        &mut self,
        request: &Request,
        silence: Duration,
    ) -> Result<Response, CallError> {
        let _ = self.stream.set_read_timeout(Some(silence));
        let _ = self.stream.set_write_timeout(Some(silence));
        if let Err(error) = write_frame(&mut self.stream, request) {
            return Err(match error.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                    CallError::Silent(silent(silence, false))
                }
                _ => CallError::Unsent(io_error(error)),
            });
        }
        let mut reader = Heard {
            stream: &mut self.stream,
            any: false,
        };
        let read = Response::read(&mut reader, &mut |_| {});
        let heard = reader.any;
        match read {
            Ok(Some(response)) => Ok(response),
            Ok(None) => Err(CallError::NoReply(
                CliError::connection("daemon closed the socket before responding")
                    .with_hint("It probably crashed; retry, or run \"ba daemon restart\"."),
            )),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                Err(CallError::NoReply(io_error(error)))
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Err(CallError::Silent(silent(silence, heard)))
            }
            Err(error) => Err(CallError::Failed(io_error(error))),
        }
    }
}

/// The reply stream, noting whether the daemon sent anything (a keepalive counts).
struct Heard<'a> {
    stream: &'a mut Stream,
    any: bool,
}

impl io::Read for Heard<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stream.read(buf)?;
        self.any |= n > 0;
        Ok(n)
    }
}

/// Why a request on a connection failed.
pub enum CallError {
    /// Writing the request failed: the daemon never read a whole frame, so it
    /// never ran the command.
    Unsent(CliError),
    /// The request was written but the connection was reset or closed before any
    /// reply: the daemon may or may not have run it.
    NoReply(CliError),
    /// The daemon sent nothing for [`silence_limit`], not even a keepalive: it stopped (hung,
    /// killed, or the socket is half-dead). The command may or may not have run.
    Silent(CliError),
    /// Anything else (malformed replies).
    Failed(CliError),
}

impl CallError {
    pub fn into_error(self) -> CliError {
        match self {
            Self::Unsent(error)
            | Self::NoReply(error)
            | Self::Silent(error)
            | Self::Failed(error) => error,
        }
    }
}

/// The daemon sent no frame for `silence`; `heard`: it had sent keepalives on this request.
fn silent(silence: Duration, heard: bool) -> CliError {
    let when = if heard {
        "after sending keepalives"
    } else {
        "without a keepalive"
    };
    CliError::connection(format!(
        "the daemon stopped responding: nothing for {} s {when}",
        silence.as_secs()
    ))
    .with_details(serde_json::json!({ "silent_ms": silence.as_millis() as u64 }))
}

fn io_error(error: io::Error) -> CliError {
    CliError::connection(format!("socket I/O error: {error}"))
}

/// True when something is listening on the socket right now.
#[allow(dead_code)]
pub fn probe(path: &Path) -> bool {
    transport::connect(path).is_ok()
}

/// One short-lived health probe. Returns true only for an ok response.
#[allow(dead_code)]
pub fn ping_once(socket: &Path, token: Option<&str>, timeout: Duration) -> bool {
    let Ok(stream) = transport::connect(socket) else {
        return false;
    };
    let mut client = Client { stream };
    let request = Request {
        id: Some("probe".to_string()),
        cmd: "session.ping".to_string(),
        params: Value::Object(serde_json::Map::new()),
        token: token.map(|value| value.to_string()),
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    matches!(client.exchange_within(&request, timeout), Ok(response) if response.ok)
}

/// Connect, send one request, read one response, disconnect.
#[allow(dead_code)]
pub fn call_once(
    socket: &Path,
    token: Option<&str>,
    cmd: &str,
    params: Value,
) -> Result<Response, CliError> {
    let mut client = Client::connect(socket)?;
    let request = Request {
        id: Some("cli".to_string()),
        cmd: cmd.to_string(),
        params,
        token: token.map(|value| value.to_string()),
        protocol: ba_protocol::PROTOCOL_VERSION,
    };
    client.call(&request)
}
