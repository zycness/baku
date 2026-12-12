//! Local-socket server: multi-client connections, auth, job control fast-path and
//! `job.wait` progress streaming (RS-15). The transport (`ba_protocol::transport`) is a
//! Unix-domain socket on Unix and Windows.
//!
//! Each connection runs on its own thread; it can only *ask* the main-thread actor
//! to execute Blender work. Control-plane commands (`CommandPlane::Control` in the
//! spec: job control, `session.ping`, `session.shutdown`, `config.get`,
//! `config.get`) are answered here from shared state, so they stay responsive
//! while a long render occupies the actor or jobs are queued. They are liveness and
//! monitoring calls, not work: they leave the idle clock alone (`session::work_finished`
//! runs when a command or job has finished), so polling them cannot keep an unused
//! session alive (see `actor`'s idle shutdown).

use crate::ServerOptions;
use crate::jobs::{JobKind, NewJob};
use ba_commands::handlers::{self, jobs as cmd_jobs};
use ba_commands::{Admitted, HandlerRegistry};
use ba_protocol::transport::{Listener, Stream};
use ba_protocol::{
    BaConfig, CommandError, ErrorCode, KEEPALIVE_INTERVAL, PROTOCOL_VERSION, Request, Response,
    keepalive, read_frame, write_frame,
};
use ba_spec::{CommandPlane, SpecRegistry};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::net::Shutdown;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Messages the main-thread actor understands.
pub(crate) enum ActorMsg {
    /// Run an admitted command on the actor thread and answer on `reply`.
    Dispatch {
        req: Request,
        admitted: Admitted,
        reply: Sender<Response>,
        /// Set when the request's client disconnects before the reply.
        gone: Arc<AtomicBool>,
    },
    /// A job was queued (or a worker woke up); re-check the queue.
    Wake,
}

/// State shared between the accept loop, connection threads and the actor.
pub(crate) struct Shared {
    pub queue: Arc<crate::jobs::JobQueue>,
    pub shutdown: AtomicBool,
    pub connections: AtomicUsize,
    /// Requests being handled on connection threads. An open but silent connection
    /// does not hold the session up; one waiting for a reply does.
    pub in_flight: AtomicUsize,
    pub streams: Mutex<BTreeMap<u64, Stream>>,
    pub next_conn: AtomicU64,
    pub session_id: String,
    /// The daemon is stopping (session.shutdown was answered on the control plane, or the
    /// actor left its loop): new work is refused with SESSION_STOPPING and never run.
    pub stop_requested: AtomicBool,
    /// The synchronous request the actor is running, if any.
    pub running: Mutex<Option<Running>>,
    pub started: Instant,
    pub blender_version: String,
    /// Whether this daemon was started with the GPU backend.
    pub gpu: bool,
    /// The actor's config, published for control-plane reads. `None` until the
    /// actor has loaded it; those reads then go through the actor.
    pub config: Mutex<Option<BaConfig>>,
}

impl Shared {
    pub fn new(
        session_id: String,
        queue: Arc<crate::jobs::JobQueue>,
        blender_version: String,
        gpu: bool,
    ) -> Self {
        // The idle window of a daemon that is never used starts at its start.
        handlers::session::mark_work();
        Self {
            queue,
            shutdown: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            streams: Mutex::new(BTreeMap::new()),
            next_conn: AtomicU64::new(0),
            session_id,
            stop_requested: AtomicBool::new(false),
            running: Mutex::new(None),
            started: Instant::now(),
            blender_version,
            gpu,
            config: Mutex::new(None),
        }
    }

    pub fn publish_config(&self, config: &BaConfig) {
        *self.config.lock().unwrap_or_else(|e| e.into_inner()) = Some(config.clone());
    }

    fn config_snapshot(&self) -> Option<BaConfig> {
        self.config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn idle_for(&self) -> Duration {
        handlers::session::idle_for()
    }

    pub fn stopping(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    /// What the daemon is working on, for session.ping: {command, ms} for a request, plus job_id
    /// and stage for a job; null when idle.
    fn running_view(&self) -> Value {
        if let Some(job) = self.queue.running_job() {
            return job;
        }
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        running.as_ref().map_or(Value::Null, |running| {
            json!({
                "command": running.command,
                "ms": running.since.elapsed().as_millis() as u64,
            })
        })
    }

    /// Mark the request whose client is gone: a render it is in stops at once, as job.cancel
    /// stops a job's (its later steps see the flag themselves).
    fn client_gone(&self, gone: &Arc<AtomicBool>) {
        gone.store(true, Ordering::SeqCst);
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let rendering = running
            .as_ref()
            .is_some_and(|running| Arc::ptr_eq(&running.gone, gone));
        crate::actor::log(&format!(
            "a client disconnected before its reply; its command is cancelled (running: {rendering})"
        ));
        if rendering {
            cmd_jobs::render_cancel_if_ready();
        }
    }
}

/// The answer to a request on another wire version than this daemon's.
fn protocol_error(client: u32) -> CommandError {
    let theirs = match client {
        0 => "none (a client from before protocol versions, ba 0.4.0 or older)".to_string(),
        version => version.to_string(),
    };
    let restart = if client > PROTOCOL_VERSION {
        "The daemon is the older one: restart the session (ba daemon restart --session NAME)."
    } else {
        "Restart your ba CLI / MCP server so it runs the same ba as this daemon."
    };
    CommandError::new(
        ErrorCode::InvalidState,
        format!(
            "ba protocol mismatch: this daemon (build {}) speaks protocol {PROTOCOL_VERSION}, the request carried protocol {theirs}; the command did not run. {restart}",
            build()
        ),
    )
    .with_hint(restart)
    .with_details(json!({
        "daemon_build": build(),
        "daemon_protocol": PROTOCOL_VERSION,
        "client_protocol": client,
    }))
}

/// A synchronous request the actor is running.
pub(crate) struct Running {
    /// Set when its client disconnected.
    pub gone: Arc<AtomicBool>,
    pub command: String,
    pub since: Instant,
}

/// The answer to a request a stopping daemon will not run.
pub(crate) fn stopping_error() -> CommandError {
    CommandError::new(
        ErrorCode::SessionStopping,
        "the session's daemon is shutting down; the command did not run",
    )
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn normalized(params: &Value) -> Value {
    if params.is_null() {
        json!({})
    } else {
        params.clone()
    }
}

/// The request's params with unambiguous strings read as their schema types
/// (`ba_spec::coerce_params`), as dispatch does for scene commands.
fn request_params(req: &Request) -> Value {
    let mut params = normalized(&req.params);
    if let Some(spec) = specs().get(&req.cmd) {
        ba_spec::coerce_params(&mut params, &spec.params_schema);
    }
    params
}

/// Add the deprecated-parameter warnings of the request to a successful result.
fn with_deprecations(mut resp: Response, warnings: &[String]) -> Response {
    if let Some(result) = resp.result.as_mut() {
        ba_spec::deprecated::attach_warnings(result, warnings);
    }
    resp
}

/// The build id stamped on every outgoing response (clients report a mismatch, never block).
pub(crate) fn build() -> &'static str {
    env!("BA_BUILD_COMMIT")
}

fn respond(id: Option<String>, result: Result<Value, CommandError>, started: Instant) -> Response {
    match result {
        Ok(value) => Response::ok(id, value, ms(started)).with_build(build()),
        Err(error) => Response::err(id, error.to_body(), ms(started)).with_build(build()),
    }
}

/// Accept connections until shutdown using blocking `accept()` (zero poll latency),
/// then join every connection thread. Shutdown wakes `accept()` via a self-connect.
pub(crate) fn accept_loop(
    listener: Listener,
    shared: Arc<Shared>,
    tx: Sender<ActorMsg>,
    opts: Arc<ServerOptions>,
) {
    let mut handles: Vec<JoinHandle<()>> = Vec::new();
    while !shared.shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if shared.shutdown.load(Ordering::SeqCst) {
                    drop(stream);
                    break;
                }
                handles.retain(|handle| !handle.is_finished());
                let shared = Arc::clone(&shared);
                let tx = tx.clone();
                let opts = Arc::clone(&opts);
                handles.push(thread::spawn(move || {
                    connection_loop(stream, shared, tx, opts)
                }));
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                if shared.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
    for handle in handles {
        let _ = handle.join();
    }
}

/// Whether the client end of `stream` hung up (a read would return end of file); a pipelined
/// next request (data waiting) is not a hangup. Both branches peek without consuming a frame.
#[cfg(unix)]
fn peer_closed(stream: &Stream) -> bool {
    use std::os::fd::AsRawFd;
    let mut byte = 0u8;
    let n = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0
}

/// Windows has no `peek` on its socket type: Winsock's `recv` with `MSG_PEEK` reports the
/// hangup (0 bytes) without taking a pipelined request. The socket is switched to non-blocking
/// for the peek, so a silent client does not stall the wait, and back afterwards.
#[cfg(windows)]
fn peer_closed(stream: &Stream) -> bool {
    use std::os::windows::io::AsRawSocket;

    use windows_sys::Win32::Networking::WinSock::{MSG_PEEK, recv};

    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut byte = 0u8;
    // SAFETY: byte is one writable byte and the socket handle is the stream's own.
    let read = unsafe { recv(stream.as_raw_socket() as usize, &mut byte, 1, MSG_PEEK) };
    let _ = stream.set_nonblocking(false);
    read == 0
}

#[cfg(not(any(unix, windows)))]
fn peer_closed(_stream: &Stream) -> bool {
    false
}

fn connection_loop(
    mut writer: Stream,
    shared: Arc<Shared>,
    tx: Sender<ActorMsg>,
    opts: Arc<ServerOptions>,
) {
    shared.connections.fetch_add(1, Ordering::SeqCst);
    let _ = writer.set_write_timeout(Some(Duration::from_secs(30)));

    let mut reader = match writer.try_clone() {
        Ok(reader) => reader,
        Err(_) => {
            shared.connections.fetch_sub(1, Ordering::SeqCst);
            return;
        }
    };
    let conn_id = shared.next_conn.fetch_add(1, Ordering::SeqCst);
    if let Ok(registry_clone) = writer.try_clone() {
        shared
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(conn_id, registry_clone);
    }

    while !shared.shutdown.load(Ordering::SeqCst) {
        let mut req: Request = match read_frame(&mut reader) {
            Ok(Some(req)) => req,
            Ok(None) => break,
            // A frame that is not a valid request envelope (malformed JSON,
            // non-object body, bad length prefix) gets PARSE_ERROR so the
            // caller sees why instead of a silent close. The stream may no
            // longer be frame-aligned, so this connection ends afterwards; the
            // daemon keeps serving other clients.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                ) =>
            {
                let error =
                    CommandError::new(ErrorCode::ParseError, format!("Invalid request: {error}"));
                let resp = Response::err(None, error.to_body(), 0.0).with_build(build());
                let _ = write_frame(&mut writer, &resp);
                break;
            }
            Err(_) => break,
        };
        // Held until this request has been answered, so the actor cannot idle-shut
        // down under a client that is waiting for a reply.
        let _in_flight = InFlight::new(&shared);
        let started = Instant::now();
        let request_id = req.id.clone();

        // A client on another wire version may misread what this daemon sends: refused unrun.
        // session.ping and session.shutdown answer any client in shapes every version reads, so
        // an older supervisor neither takes this daemon for hung (and signals it) nor kills it to
        // stop it.
        if req.protocol != PROTOCOL_VERSION
            && !matches!(req.cmd.as_str(), "session.ping" | "session.shutdown")
        {
            let resp = Response::err(request_id, protocol_error(req.protocol).to_body(), 0.0)
                .with_build(build());
            if write_frame(&mut writer, &resp).is_err() {
                break;
            }
            continue;
        }

        if let Some(expected) = opts.token.as_deref()
            && req.token.as_deref() != Some(expected)
        {
            let error = CommandError::new(ErrorCode::AuthError, "Invalid or missing session token")
                .with_hint("Pass the token the daemon was started with (--token or BAKU_TOKEN).");
            let resp =
                Response::err(request_id.clone(), error.to_body(), ms(started)).with_build(build());
            if write_frame(&mut writer, &resp).is_err() {
                break;
            }
            continue;
        }

        // Old parameter names become canonical before anything reads them; each one used is
        // reported in the warnings.
        let deprecations = match ba_spec::deprecated::canonicalize(&req.cmd, &mut req.params) {
            Ok(warnings) => warnings,
            Err(message) => {
                let error = CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Invalid parameters for '{}': {message}", req.cmd),
                )
                .with_hint(format!(
                    "Run `ba describe {}` to see the parameter names.",
                    req.cmd
                ));
                let resp = Response::err(request_id.clone(), error.to_body(), ms(started))
                    .with_build(build());
                if write_frame(&mut writer, &resp).is_err() {
                    break;
                }
                continue;
            }
        };

        if req.cmd == "job.wait" {
            if handle_job_wait(&mut writer, &req, &deprecations, started).is_err() {
                break;
            }
            continue;
        }

        if req.cmd.starts_with("job.") {
            let resp = with_deprecations(job_control(&req, started), &deprecations);
            if write_frame(&mut writer, &resp).is_err() {
                break;
            }
            continue;
        }

        let (job_options, cleaned_params) = cmd_jobs::extract_job_options(&req.params);
        if !job_options.background
            && let Some(resp) = control_plane(&shared, &tx, &req, started)
        {
            let resp = with_deprecations(resp, &deprecations);
            if write_frame(&mut writer, &resp).is_err() {
                break;
            }
            continue;
        }
        // Work for a stopping daemon is refused unrun, so a client can start a fresh one for it.
        if shared.stopping() {
            let resp = Response::err(request_id, stopping_error().to_body(), ms(started))
                .with_build(build());
            if write_frame(&mut writer, &resp).is_err() {
                break;
            }
            continue;
        }
        if job_options.background {
            let resp = submit_job(&shared, &tx, &req, &job_options, cleaned_params, started);
            let resp = with_deprecations(resp, &deprecations);
            if write_frame(&mut writer, &resp).is_err() {
                break;
            }
            continue;
        }

        let admitted = match admit(&req) {
            Ok(admitted) => admitted,
            Err(error) => {
                let resp = Response::err(request_id, error.to_body(), ms(started));
                let resp = with_deprecations(resp, &deprecations).with_build(build());
                if write_frame(&mut writer, &resp).is_err() {
                    break;
                }
                continue;
            }
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        let gone = Arc::new(AtomicBool::new(false));
        if tx
            .send(ActorMsg::Dispatch {
                req,
                admitted,
                reply: reply_tx,
                gone: Arc::clone(&gone),
            })
            .is_err()
        {
            let resp = Response::err(request_id, stopping_error().to_body(), ms(started))
                .with_build(build());
            let _ = write_frame(&mut writer, &resp);
            break;
        }
        // Watch the socket while the actor works: a client that hangs up cancels the request.
        // Keepalives tell the client the daemon is working on it, however long that takes.
        let mut spoke = Instant::now();
        let reply = loop {
            match reply_rx.recv_timeout(Duration::from_millis(100)) {
                Err(RecvTimeoutError::Timeout) => {
                    if gone.load(Ordering::SeqCst) {
                        continue;
                    }
                    if peer_closed(&reader) {
                        shared.client_gone(&gone);
                    } else if spoke.elapsed() >= KEEPALIVE_INTERVAL {
                        if write_frame(&mut writer, &keepalive()).is_err() {
                            shared.client_gone(&gone);
                        }
                        spoke = Instant::now();
                    }
                }
                other => break other.map_err(|_| ()),
            }
        };
        match reply {
            Ok(resp) => {
                let resp = with_deprecations(resp, &deprecations).with_build(build());
                if write_frame(&mut writer, &resp).is_err() {
                    break;
                }
            }
            Err(_) => {
                // The actor answers every request it takes, refusing them once it is stopping:
                // one it never answered was still queued when the actor ended.
                let error = stopping_error();
                let resp =
                    Response::err(request_id, error.to_body(), ms(started)).with_build(build());
                let _ = write_frame(&mut writer, &resp);
                break;
            }
        }
    }

    shared
        .streams
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&conn_id);
    shared.connections.fetch_sub(1, Ordering::SeqCst);
}

/// One request being handled on a connection thread (see [`Shared::in_flight`]).
struct InFlight<'a>(&'a Shared);

impl<'a> InFlight<'a> {
    fn new(shared: &'a Shared) -> Self {
        shared.in_flight.fetch_add(1, Ordering::SeqCst);
        Self(shared)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

fn specs() -> &'static SpecRegistry {
    static SPECS: OnceLock<SpecRegistry> = OnceLock::new();
    SPECS.get_or_init(SpecRegistry::load_all)
}

/// The command validation of every request that goes to the actor, done as it arrives: a request
/// that can't run is answered at once, not after the jobs and commands queued before it.
fn admit(req: &Request) -> Result<Admitted, CommandError> {
    static HANDLERS: OnceLock<HandlerRegistry> = OnceLock::new();
    HANDLERS
        .get_or_init(HandlerRegistry::new)
        .admit(&req.cmd, &req.params, specs())
}

/// Validate control-plane params against the command's spec. These commands never
/// reach `HandlerRegistry::dispatch`, so they are checked here the same way.
fn validate_job_params(cmd: &str, params: &Value) -> Result<(), CommandError> {
    let Some(spec) = specs().get(cmd) else {
        return Ok(());
    };
    ba_spec::check(cmd, params, &spec.params_schema).map_err(|invalid| {
        CommandError::new(ErrorCode::ValidationError, invalid.message)
            .with_hint(invalid.hint)
            .with_details(invalid.details)
    })
}

fn job_control(req: &Request, started: Instant) -> Response {
    let params = request_params(req);
    if let Err(error) = validate_job_params(&req.cmd, &params) {
        return Response::err(req.id.clone(), error.to_body(), ms(started)).with_build(build());
    }
    let result = match req.cmd.as_str() {
        "job.list" => cmd_jobs::list_jobs(&params),
        "job.status" => cmd_jobs::status_job(&params),
        "job.cancel" => cmd_jobs::cancel_job(&params),
        "job.wait" => cmd_jobs::wait_job(&params),
        other => Err(CommandError::new(
            ErrorCode::UnknownCommand,
            format!("Unknown job command '{}'", other),
        )
        .with_hint("Available job commands: job.list, job.status, job.wait, job.cancel.")),
    };
    respond(req.id.clone(), result, started)
}

/// Answer a control-plane command without the actor, or `None` when it has to run
/// on the actor (scene plane, `session.ping` with `init_gpu`, config not loaded yet).
fn control_plane(
    shared: &Shared,
    tx: &Sender<ActorMsg>,
    req: &Request,
    started: Instant,
) -> Option<Response> {
    if specs().get(&req.cmd)?.plane != CommandPlane::Control {
        return None;
    }
    let params = request_params(req);
    let wants_gpu = params.get("init_gpu").and_then(Value::as_bool) == Some(true);
    if req.cmd == "session.ping" && wants_gpu {
        return None;
    }
    let config = match req.cmd.as_str() {
        "config.get" => Some(shared.config_snapshot()?),
        _ => None,
    };
    if let Err(error) = validate_job_params(&req.cmd, &params) {
        return Some(
            Response::err(req.id.clone(), error.to_body(), ms(started)).with_build(build()),
        );
    }
    let result = match (req.cmd.as_str(), config) {
        ("session.ping", _) => Ok(json!({
            "pong": true,
            "session_id": shared.session_id,
            "blender_version": shared.blender_version,
            "uptime_s": (shared.started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
            "idle_seconds": handlers::session::idle_seconds(),
            "gpu": handlers::gpu::state(shared.gpu, false),
            "gpu_queue": handlers::gpu::waiting(),
            "stopping": shared.stopping(),
            "running": shared.running_view(),
            "protocol": PROTOCOL_VERSION,
        })),
        ("session.shutdown", _) => {
            // Queued jobs are cancelled when the actor exits; the running one is
            // asked to stop so the daemon does not wait for a long render.
            shared.stop_requested.store(true, Ordering::SeqCst);
            shared.queue.cancel_running();
            cmd_jobs::stop_all();
            let _ = tx.send(ActorMsg::Wake);
            Ok(json!({"bye": true, "session_id": shared.session_id, "pid": std::process::id()}))
        }
        ("config.get", Some(config)) => Ok(handlers::config::get_result(&config)),
        _ => return None,
    };
    Some(respond(req.id.clone(), result, started))
}

/// Submit a background job from any command's params.
fn submit_job(
    shared: &Shared,
    tx: &Sender<ActorMsg>,
    req: &Request,
    options: &cmd_jobs::JobOptions,
    params: Value,
    started: Instant,
) -> Response {
    let cmd = req.cmd.clone();
    let checked = match cmd.as_str() {
        // The selftest job has no handler: its spec is all there is to check.
        "daemon.selftest" => validate_job_params(&cmd, &request_params(req)).map(|()| None),
        _ => admit(req).map(Some),
    };
    let admitted = match checked {
        Ok(admitted) => admitted,
        Err(error) => {
            return Response::err(req.id.clone(), error.to_body(), ms(started)).with_build(build());
        }
    };
    let kind = match admitted {
        Some(admitted) => JobKind::Command(admitted),
        None => {
            let steps = params
                .get("steps")
                .and_then(|v| v.as_i64())
                .unwrap_or(20)
                .clamp(1, 5000) as i32;
            let step_ms = params
                .get("step_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(25)
                .min(2000);
            JobKind::SelfTest { steps, step_ms }
        }
    };
    let total_frames = match &kind {
        JobKind::SelfTest { steps, .. } => *steps,
        JobKind::Command(_) => 0,
    };
    let record = shared.queue.submit(NewJob {
        cmd: cmd.clone(),
        name: options.name.clone(),
        params,
        kind,
        session_id: shared.session_id.clone(),
        total_frames,
    });
    let wake_failed = tx.send(ActorMsg::Wake).is_err();
    if wake_failed {
        return Response::err(
            req.id.clone(),
            CommandError::new(
                ErrorCode::InternalError,
                "daemon actor is not running; job was queued but cannot start",
            )
            .with_details(json!({"job_id": record.id}))
            .to_body(),
            ms(started),
        )
        .with_build(build());
    }
    Response::ok(
        req.id.clone(),
        json!({
            "accepted": true,
            "background": true,
            "job_id": record.id,
            "cmd": record.cmd,
            "state": record.state.as_str(),
            "session": shared.session_id,
            "hint": format!("Call job.wait {{\"job_id\": \"{}\"}} when you need the result (stream_progress: true adds per-frame ProgressEvent frames); job.status only for a one-off peek. Jobs run on this session's actor: its later scene commands wait until the job is done (job.*, session.ping and config.get still answer), so do other scene work in another session meanwhile; job calls for this job go to this session.", record.id),
            // CLI-only form (ba-mcp drops it and names its own session switch).
            "cli": format!("ba --session <other> <command> works in another session meanwhile; ba --session {} job.wait --job_id {} waits for this job.", shared.session_id, record.id),
        }),
        ms(started),
    )
    .with_build(build())
}

/// `job.wait`: optionally stream ProgressEvent frames, then the final response.
fn handle_job_wait(
    stream: &mut Stream,
    req: &Request,
    deprecations: &[String],
    started: Instant,
) -> io::Result<()> {
    let params = request_params(req);
    if let Err(error) = validate_job_params(&req.cmd, &params) {
        return write_frame(
            stream,
            &Response::err(req.id.clone(), error.to_body(), ms(started)).with_build(build()),
        );
    }
    let job_id = match cmd_jobs::job_id_param(&params) {
        Ok(job_id) => job_id,
        Err(error) => {
            return write_frame(
                stream,
                &Response::err(req.id.clone(), error.to_body(), ms(started)).with_build(build()),
            );
        }
    };
    // Without timeout_ms it waits until the job ends; the keepalives below tell the client the
    // daemon is alive meanwhile, and a client that leaves ends the wait (the write fails).
    let deadline =
        cmd_jobs::wait_timeout_from_params(&params).and_then(|t| Instant::now().checked_add(t));
    let stream_progress = params
        .get("stream_progress")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let Some(backend) = cmd_jobs::backend() else {
        let error = CommandError::new(ErrorCode::NotFound, "No job backend is running")
            .with_hint("Jobs only exist inside ba-daemon.");
        return write_frame(
            stream,
            &Response::err(req.id.clone(), error.to_body(), ms(started)).with_build(build()),
        );
    };
    if let Err(error) = backend.status(&job_id) {
        return write_frame(
            stream,
            &Response::err(req.id.clone(), error.to_body(), ms(started)).with_build(build()),
        );
    }
    let subscribed = if stream_progress {
        backend.subscribe(&job_id)
    } else {
        None
    };
    let Some((backlog, rx)) = subscribed else {
        // Waited in keepalive-sized slices, so the client hears from the daemon meanwhile.
        let result = loop {
            let left = deadline.map_or(KEEPALIVE_INTERVAL, |d| {
                d.saturating_duration_since(Instant::now())
            });
            let result = backend.wait(&job_id, left.min(KEEPALIVE_INTERVAL));
            let waiting = deadline.is_none_or(|d| Instant::now() < d);
            if !(waiting && matches!(&result, Ok(view) if view["timed_out"] == true)) {
                break result;
            }
            write_frame(stream, &keepalive())?;
        };
        let resp = with_deprecations(respond(req.id.clone(), result, started), deprecations);
        return write_frame(stream, &resp);
    };
    for event in backlog {
        write_frame(stream, &event)?;
    }
    let mut timed_out = false;
    let mut spoke = Instant::now();
    loop {
        let state = backend.status(&job_id).ok().and_then(|view| {
            view.get("state")
                .and_then(|s| s.as_str())
                .map(str::to_string)
        });
        if state
            .as_deref()
            .map(cmd_jobs::is_terminal_state)
            .unwrap_or(true)
        {
            break;
        }
        let now = Instant::now();
        if deadline.is_some_and(|d| now >= d) {
            timed_out = true;
            break;
        }
        match rx.recv_timeout(deadline.map_or(Duration::from_millis(100), |d| {
            d.saturating_duration_since(now)
                .min(Duration::from_millis(100))
        })) {
            Ok(event) => {
                write_frame(stream, &event)?;
                spoke = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {
                if spoke.elapsed() >= KEEPALIVE_INTERVAL {
                    write_frame(stream, &keepalive())?;
                    spoke = Instant::now();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    while let Ok(event) = rx.try_recv() {
        write_frame(stream, &event)?;
    }
    let mut view = backend
        .status(&job_id)
        .unwrap_or_else(|_| json!({"job_id": job_id.clone()}));
    if let Some(object) = view.as_object_mut() {
        object.insert("timed_out".to_string(), json!(timed_out));
        if timed_out {
            object.insert(
                "hint".to_string(),
                json!(
                    "Job still running; call job.wait again (job.status only for a one-off peek)."
                ),
            );
        }
    }
    let resp = Response::ok(req.id.clone(), view, ms(started)).with_build(build());
    write_frame(stream, &with_deprecations(resp, deprecations))
}

/// Shut every client stream for reading so reader threads unblock during shutdown.
pub(crate) fn shutdown_streams(shared: &Shared) {
    let streams = shared.streams.lock().unwrap_or_else(|e| e.into_inner());
    for stream in streams.values() {
        // Reads only: a reply being written still reaches its client.
        let _ = stream.shutdown(Shutdown::Read);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ba_protocol::{Request, write_frame};
    use serde_json::json;
    use std::thread;
    use std::time::{Duration, Instant};

    /// A client that closed is seen as gone (the connection thread cancels its request); one
    /// with a pipelined request waiting is not. Covers the Unix `recv` and the Windows
    /// `MSG_PEEK` branch of `peer_closed`.
    #[test]
    fn peer_closed_sees_a_hangup_and_not_a_waiting_frame() {
        let (open, waiting) = ba_protocol::transport::pair().unwrap();
        assert!(!peer_closed(&waiting), "an open peer has not hung up");
        drop(open);

        let (closed, hung_up) = ba_protocol::transport::pair().unwrap();
        drop(closed);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !peer_closed(&hung_up) {
            assert!(
                Instant::now() < deadline,
                "peer_closed never saw the hangup"
            );
            thread::sleep(Duration::from_millis(10));
        }

        let (mut pipelined, next) = ba_protocol::transport::pair().unwrap();
        write_frame(&mut pipelined, &Request::new("session.ping", json!({}))).unwrap();
        assert!(!peer_closed(&next), "a waiting frame is not a hangup");
        // Data before end of file is still a frame, not a closed client.
        drop(pipelined);
        thread::sleep(Duration::from_millis(50));
        assert!(!peer_closed(&next), "buffered data is not a hangup");
    }
}
