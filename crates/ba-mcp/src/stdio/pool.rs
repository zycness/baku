//! Bounded concurrent execution for the modern stdio era.
//!
//! [`super::serve`] reads frames and answers what needs no daemon; each modern request
//! runs on its own forked [`McpServer`] in one of three fixed worker lanes, and one
//! writer thread owns stdout so every frame (progress included) is written whole and
//! never interleaved.
//!
//! A fork moves to its worker, so [`McpServer`] (and the boxed `RpcClient` in it) must
//! be `Send`. Nothing here shares a server between threads: a worker drops its fork,
//! and with it that client, when the request ends.
//!
//! Which lane a request takes is derived from the registry and [`policy`]: only a
//! control command that acts on an existing session (and the local answers) may run
//! beside scene work; anything that can start, wake or stop a session joins that
//! session's work FIFO.

use crate::client::Cancellation;
use crate::jsonrpc::{INTERNAL_ERROR, INVALID_REQUEST, ProtocolError, error_response};
use crate::server::{McpServer, ProgressSink};
use crate::tools::{ToolIndex, ToolPolicy, policy};
use ba_spec::schema::CommandPlane;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Frames longer than this are refused without buffering them (the same limit as
/// `server::MAX_MESSAGE_BYTES`).
pub(crate) const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Keep eight workers available for live sessions even when all
/// startup waits are occupied. One work call at a time per session.
const START_WAITS: usize = 8;
const WORK_SLOTS: usize = 8 + START_WAITS;
/// Control answers (list, status, cancel, describe, task/put): reserved so they never
/// queue behind a scene call.
const QUICK_SLOTS: usize = 4;
/// Blocking waits, each of which can sit for as long as its job runs.
const WAIT_SLOTS: usize = 32;
/// Admitted but not yet started requests; overload is explicit, not starvation.
const MAX_QUEUED: usize = 256;
/// One session cannot fill the work queue.
const MAX_QUEUED_PER_SESSION: usize = 64;
/// Frames handed to the writer before producers wait for it.
const WRITE_QUEUE: usize = 32;
/// Queued work and wait bytes admitted beyond the running calls.
const WORK_QUEUE_BYTES: usize = 2 * MAX_FRAME_BYTES;
/// Quick jobs keep their own, larger backlog so status never fails on work pressure.
const QUICK_QUEUE_BYTES: usize = 3 * MAX_FRAME_BYTES;
/// How long EOF lets admitted work finish before it is cancelled.
pub(super) const EOF_GRACE: Duration = Duration::from_millis(500);
/// How long shutdown waits for the writer to flush what it was handed.
const WRITER_GRACE: Duration = Duration::from_secs(1);
/// Implementation-defined server error code for "retry when some work finished".
const SERVER_BUSY: i64 = -32000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Work,
    Quick,
    Wait,
}

impl Lane {
    fn index(self) -> usize {
        match self {
            Lane::Work => 0,
            Lane::Quick => 1,
            Lane::Wait => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Lane::Work => "work",
            Lane::Quick => "quick",
            Lane::Wait => "wait",
        }
    }
}

/// Which lane a modern request takes, and (work only) the session whose FIFO it joins;
/// `""` is a sessionless call, which gets a key of its own at admission.
///
/// Quick is the local answers plus every registry command that is control-plane and
/// only acts on an existing session: those never initiate, wake or reorder a session.
/// A ping may start or rehydrate one and a shutdown must follow its queued work, so
/// both are work; a wait blocks, so it has its own lane.
fn classify(tools: &ToolIndex, message: &Value) -> (Lane, String) {
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if method != "tools/call" {
        return (Lane::Quick, String::new());
    }
    let params = message.get("params");
    let name = params
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = params.and_then(|params| params.get("arguments"));
    let session = arguments
        .and_then(|arguments| arguments.get("session"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name = tools
        .resolve(name)
        .map_or(name, |entry| entry.spec.name.as_str());
    if name == "job.wait" || name == "wait" {
        (Lane::Wait, String::new())
    } else if policy(name) == ToolPolicy::Local || quick_command(tools, name) {
        (Lane::Quick, String::new())
    } else {
        (Lane::Work, session)
    }
}

/// A registry control command that runs beside scene work: it neither creates nor
/// rehydrates a session, and it never changes the scene.
fn quick_command(tools: &ToolIndex, name: &str) -> bool {
    name.starts_with("job.")
        && policy(name) == ToolPolicy::Existing
        && tools
            .resolve(name)
            .is_some_and(|entry| entry.spec.plane == CommandPlane::Control)
}

/// One frame for the stdout writer.
enum Msg {
    Frame(Value),
    Ordered(Value, SyncSender<()>),
    Close,
}

/// The response for a request this pool refuses.
fn busy(id: Value, reason: &str) -> Value {
    error_response(
        id,
        &ProtocolError::new(SERVER_BUSY, format!("server busy: {reason}"))
            .with_data(json!({"retryable": true})),
    )
}

/// An admitted request's cancellation, shared by the reader and its worker.
struct Flight {
    seq: u64,
    progress: Option<Value>,
    cancel: Cancellation,
}

/// How a job answers: its forked server in the pool, a fake in the tests.
type Run = Box<dyn FnMut(Value) -> Option<Value> + Send>;

struct Job {
    bytes: usize,
    seq: u64,
    key: String,
    lane: Lane,
    /// Session whose per-session FIFO the work joins; unique for a sessionless call.
    session: String,
    message: Value,
    run: Run,
}

#[derive(Default)]
struct Inner {
    /// Work, quick and wait queues in admission order.
    queues: [VecDeque<Job>; 3],
    /// Work sessions currently served: at most one job of a session at a time.
    running: HashMap<String, usize>,
    /// Request id key to its in-flight admission, for duplicate detection.
    inflight: HashMap<String, Flight>,
    queued: usize,
    sending: usize,
    bytes: usize,
    queued_by_session: HashMap<String, usize>,
    closed: bool,
    seq: u64,
}

#[derive(Default)]
struct Shared {
    inner: Mutex<Inner>,
    ready: Condvar,
}

/// The lane workers, the writer and the admission state of one stdio connection.
pub struct Pool {
    shared: Arc<Shared>,
    out: SyncSender<Msg>,
    done: Arc<(Mutex<bool>, Condvar)>,
    error: Arc<Mutex<Option<io::Error>>>,
    started: std::sync::Once,
    waits: ba_supervisor::process::WaitBudget,
}

impl Pool {
    #[cfg(test)]
    fn start(output: impl Write + Send + 'static) -> Self {
        Self::with_disconnect(output, || {})
    }
    pub(super) fn with_disconnect(
        output: impl Write + Send + 'static,
        wake: impl FnOnce() + Send + 'static,
    ) -> Self {
        let (out, frames) = mpsc::sync_channel(WRITE_QUEUE);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let error = Arc::new(Mutex::new(None));
        spawn_writer(output, frames, done.clone(), error.clone(), wake);
        Self {
            shared: Arc::new(Shared::default()),
            out,
            done,
            error,
            started: std::sync::Once::new(),
            waits: ba_supervisor::process::WaitBudget::new(START_WAITS),
        }
    }

    // Legacy connections never need any of the modern lane threads.
    fn start_workers(&self) {
        let shared = &self.shared;
        let out = &self.out;
        for (lane, slots) in [
            (Lane::Work, WORK_SLOTS),
            (Lane::Quick, QUICK_SLOTS),
            (Lane::Wait, WAIT_SLOTS),
        ] {
            for slot in 0..slots {
                let shared = shared.clone();
                let out = out.clone();
                thread::Builder::new()
                    .name(format!("mcp-{}-{slot}", lane.name()))
                    .spawn(move || worker(shared, lane, out))
                    .expect("spawn an MCP worker");
            }
        }
    }

    /// The reader's sink for a legacy call's `notifications/progress` frames.
    pub fn progress_sink(&self) -> ProgressSink {
        self.sink(None)
    }

    /// A sink for one admitted request; it stops once the request is cancelled, so no
    /// frame follows its terminal one.
    fn sink(&self, cancelled: Option<Cancellation>) -> ProgressSink {
        let out = self.out.clone();
        Box::new(move |notification| {
            let live = cancelled
                .as_ref()
                .is_none_or(|cancelled| !cancelled.cancelled());
            if live {
                let _ = out.send(Msg::Frame(notification));
            }
        })
    }

    pub(super) fn check(&self) -> io::Result<()> {
        match self.error.lock().unwrap().take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// An ordered response is a barrier. Never run the next legacy
    /// command until this frame has actually reached stdout.
    pub fn write(&self, frame: Value) -> io::Result<()> {
        let (ack, done) = mpsc::sync_channel(1);
        if self.out.send(Msg::Ordered(frame, ack)).is_err() || done.recv().is_err() {
            self.check()?;
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }

    /// Admit one validated modern request as a forked, request-local server.
    ///
    /// `Err` is the response frame when the id is already in flight or the bounded
    /// queues are full. Only the reader thread calls this, so admission order is
    /// frame order.
    pub fn admit(&self, server: &McpServer, message: Value, bytes: usize) -> Result<(), Value> {
        let (lane, session) = classify(server.tool_index(), &message);
        let cancel = Cancellation::default();
        let mut fork = server.fork(cancel.clone());
        fork.set_progress_sink(Some(self.sink(Some(cancel.clone()))));
        let waits = self.waits.clone();
        let flag = cancel.flag.clone();
        let run: Run =
            Box::new(move |message| waits.run(flag.clone(), || fork.handle_message(message)));
        self.admit_with(message, bytes, lane, session, cancel, run)
    }

    /// The admission checks and enqueue, shared with the tests' fake runs.
    fn admit_with(
        &self,
        message: Value,
        bytes: usize,
        lane: Lane,
        session: String,
        cancel: Cancellation,
        run: Run,
    ) -> Result<(), Value> {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        self.started.call_once(|| self.start_workers());
        let key = id.to_string();
        let progress = message.pointer("/params/_meta/progressToken").cloned();
        let mut inner = self.shared.inner.lock().unwrap();
        if inner.inflight.contains_key(&key) {
            return Err(error_response(
                id,
                &ProtocolError::new(
                    INVALID_REQUEST,
                    "duplicate request id: that id is still in flight",
                )
                .with_data(json!({"retryable": false})),
            ));
        }
        if progress.is_some() && inner.inflight.values().any(|f| f.progress == progress) {
            return Err(error_response(
                id,
                &ProtocolError::invalid_params("Duplicate progressToken in flight"),
            ));
        }
        // Keep space for a task/put or cancellation even under work-lane pressure.
        let reserve = if lane == Lane::Quick { 0 } else { QUICK_SLOTS };
        let budget = if lane == Lane::Quick {
            QUICK_QUEUE_BYTES
        } else {
            WORK_QUEUE_BYTES
        };
        if inner.queued + reserve >= MAX_QUEUED || inner.bytes + bytes > budget {
            return Err(busy(
                id,
                "too many requests are pending; retry when some finish",
            ));
        }
        if lane == Lane::Work
            && !session.is_empty()
            && inner
                .queued_by_session
                .get(&session)
                .is_some_and(|queued| *queued >= MAX_QUEUED_PER_SESSION)
        {
            return Err(busy(
                id,
                &format!("too many requests are pending for session '{session}'"),
            ));
        }
        inner.seq += 1;
        let seq = inner.seq;
        // Sessionless calls each get their own FIFO key, so they run side by side.
        let session = if session.is_empty() {
            format!("\0{seq}")
        } else {
            session
        };
        inner.queued += 1;
        inner.bytes += bytes;
        if lane == Lane::Work {
            *inner.queued_by_session.entry(session.clone()).or_default() += 1;
        }
        inner.inflight.insert(
            key.clone(),
            Flight {
                progress,
                seq,
                cancel,
            },
        );
        inner.queues[lane.index()].push_back(Job {
            bytes,
            seq,
            key,
            lane,
            session,
            message,
            run,
        });
        drop(inner);
        self.shared.ready.notify_all();
        Ok(())
    }

    /// Stop the in-flight or queued request `id` (a `notifications/cancelled`).
    ///
    /// A queued job is dropped before it starts; a running one has its worker socket
    /// closed and its late response dropped. The id is free again at once.
    pub fn cancel(&self, id: &Value) -> bool {
        let key = serde_json::to_string(id).unwrap_or_default();
        let (flight, queued) = {
            let mut inner = self.shared.inner.lock().unwrap();
            let Some(flight) = inner.inflight.remove(&key) else {
                return false;
            };
            let mut queued = None;
            for index in 0..inner.queues.len() {
                let position = inner.queues[index]
                    .iter()
                    .position(|job| job.seq == flight.seq);
                if let Some(position) = position {
                    let job = inner.queues[index].remove(position).unwrap();
                    unqueue(&mut inner, &job);
                    queued = Some(job);
                    break;
                }
            }
            (flight, queued)
        };
        // Dropped outside the lock: a queued fork's client is never connected.
        drop(queued);
        flight.cancel.cancel();
        self.shared.ready.notify_all();
        true
    }

    /// Let work admitted before EOF finish, up to `timeout`, so a client that closed
    /// stdin after its last request still gets it; a blocked wait is cancelled after.
    pub fn drain(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.inner.lock().unwrap();
        while inner.queued > 0 || inner.sending > 0 || !inner.inflight.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let (guard, _) = self
                .shared
                .ready
                .wait_timeout(inner, deadline - now)
                .unwrap();
            inner = guard;
        }
    }

    /// Cancel everything still admitted, stop the lanes and flush the writer.
    pub(super) fn shutdown(&mut self) {
        if self.shared.inner.lock().unwrap().closed {
            return;
        }
        let (flights, jobs) = {
            let mut inner = self.shared.inner.lock().unwrap();
            inner.closed = true;
            let flights: Vec<Flight> = inner.inflight.drain().map(|(_, flight)| flight).collect();
            let mut jobs = Vec::new();
            for queue in &mut inner.queues {
                jobs.extend(queue.drain(..));
            }
            inner.queued = 0;
            inner.queued_by_session.clear();
            (flights, jobs)
        };
        for flight in flights {
            flight.cancel.cancel();
        }
        // Outside the lock: dropping a fork closes its daemon client.
        drop(jobs);
        self.shared.ready.notify_all();
        // Reap a cancelled boot and let the owner release its key before
        // process exit. The writer may be gone, so keep this bounded.
        drop(
            self.shared
                .ready
                .wait_timeout_while(self.shared.inner.lock().unwrap(), WRITER_GRACE, |inner| {
                    !inner.running.is_empty()
                })
                .unwrap(),
        );
        // Never wait for a writer the client stopped reading from.
        let _ = self.out.try_send(Msg::Close);
        let (lock, ready) = &*self.done;
        let mut done = lock.lock().unwrap();
        let deadline = Instant::now() + WRITER_GRACE;
        while !*done {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = ready.wait_timeout(done, deadline - now).unwrap();
            done = guard;
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Run jobs of one lane until the pool closes.
fn worker(shared: Arc<Shared>, lane: Lane, out: SyncSender<Msg>) {
    loop {
        let Some(mut job) = next_job(&shared, lane) else {
            return;
        };
        let id = job.message.get("id").cloned().unwrap_or(Value::Null);
        let message = std::mem::take(&mut job.message);
        // A failing request must not take its lane (and the session's FIFO) down with it.
        let response = catch_unwind(AssertUnwindSafe(|| (job.run)(message))).unwrap_or_else(|_| {
            Some(error_response(
                id,
                &ProtocolError::new(INTERNAL_ERROR, "the server failed to handle this request"),
            ))
        });
        // Retire the ID before the writer can make its response visible:
        // the peer may immediately reuse it. EOF still waits for the send.
        let live = complete(&shared, &job);
        if live && let Some(response) = response {
            let _ = out.send(Msg::Frame(response));
        }
        shared.inner.lock().unwrap().sending -= 1;
        shared.ready.notify_all();
    }
}

/// The next startable job of `lane`, waiting for one; `None` once the pool closes.
fn next_job(shared: &Shared, lane: Lane) -> Option<Job> {
    let mut inner = shared.inner.lock().unwrap();
    loop {
        if let Some(job) = startable(&mut inner, lane) {
            return Some(job);
        }
        if inner.closed {
            return None;
        }
        inner = shared.ready.wait(inner).unwrap();
    }
}

/// Oldest job of `lane` whose session is free.
fn startable(inner: &mut Inner, lane: Lane) -> Option<Job> {
    let index = lane.index();
    let mut position = 0;
    while position < inner.queues[index].len() {
        // A session's earlier call runs first: never start its next one beside it.
        if lane == Lane::Work
            && inner
                .running
                .contains_key(&inner.queues[index][position].session)
        {
            position += 1;
            continue;
        }
        let job = inner.queues[index].remove(position).unwrap();
        unqueue(inner, &job);
        if lane == Lane::Work {
            *inner.running.entry(job.session.clone()).or_default() += 1;
        }
        return Some(job);
    }
    None
}

/// Account for a job that left its queue without running.
fn unqueue(inner: &mut Inner, job: &Job) {
    inner.queued = inner.queued.saturating_sub(1);
    inner.bytes -= job.bytes;
    if job.lane == Lane::Work
        && let Some(queued) = inner.queued_by_session.get_mut(&job.session)
    {
        *queued = queued.saturating_sub(1);
        if *queued == 0 {
            inner.queued_by_session.remove(&job.session);
        }
    }
}

/// Release a job's id and session slot, waking the next request of that session.
fn complete(shared: &Shared, job: &Job) -> bool {
    let mut inner = shared.inner.lock().unwrap();
    let ours = inner
        .inflight
        .get(&job.key)
        .is_some_and(|flight| flight.seq == job.seq);
    if ours {
        inner.inflight.remove(&job.key);
    }
    if job.lane == Lane::Work
        && let Some(running) = inner.running.get_mut(&job.session)
    {
        *running -= 1;
        if *running == 0 {
            inner.running.remove(&job.session);
        }
    }
    inner.sending += 1;
    ours
}

/// One writer for progress and replies. On failure disconnect all
/// producers and interrupt admission even when stdin has no next frame.
fn spawn_writer(
    mut output: impl Write + Send + 'static,
    frames: Receiver<Msg>,
    done: Arc<(Mutex<bool>, Condvar)>,
    error: Arc<Mutex<Option<io::Error>>>,
    wake: impl FnOnce() + Send + 'static,
) {
    thread::Builder::new()
        .name("mcp-stdout".into())
        .spawn(move || {
            for message in frames {
                let (frame, ack) = match message {
                    Msg::Close => break,
                    Msg::Frame(frame) => (frame, None),
                    Msg::Ordered(frame, ack) => (frame, Some(ack)),
                };
                if let Err(e) = write_frame(&mut output, &frame) {
                    *error.lock().unwrap() = Some(e);
                    wake();
                    break;
                }
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
            *done.0.lock().unwrap() = true;
            done.1.notify_all();
        })
        .expect("spawn the MCP stdout writer");
}

fn write_frame(output: &mut impl Write, frame: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(frame).unwrap_or_else(|error| {
        serde_json::to_vec(&error_response(
            Value::Null,
            &ProtocolError::new(
                INTERNAL_ERROR,
                format!("cannot serialize response: {error}"),
            ),
        ))
        .unwrap_or_default()
    });
    bytes.push(b'\n');
    output.write_all(&bytes)?;
    output.flush()
}

/// One frame read from the input.
pub(crate) enum Frame {
    /// A complete frame of this many bytes at the start of the buffer.
    Data(usize),
    Overlong,
    Eof,
}

/// Read one newline-terminated frame, buffering at most [`MAX_FRAME_BYTES`] of it;
/// a longer frame is consumed to its newline and reported as [`Frame::Overlong`].
pub(crate) fn read_frame(input: &mut impl BufRead, buffer: &mut Vec<u8>) -> io::Result<Frame> {
    buffer.clear();
    let mut overlong = false;
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Ok(if overlong {
                Frame::Overlong
            } else if buffer.is_empty() {
                Frame::Eof
            } else {
                Frame::Data(buffer.len())
            });
        }
        match available.iter().position(|byte| *byte == b'\n') {
            Some(position) => {
                if !overlong {
                    if buffer.len() + position > MAX_FRAME_BYTES {
                        overlong = true;
                    } else {
                        buffer.extend_from_slice(&available[..position]);
                    }
                }
                input.consume(position + 1);
                return Ok(if overlong {
                    Frame::Overlong
                } else {
                    Frame::Data(buffer.len())
                });
            }
            None => {
                let length = available.len();
                if buffer.len() + length > MAX_FRAME_BYTES {
                    overlong = true;
                } else {
                    buffer.extend_from_slice(available);
                }
                input.consume(length);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsonrpc::INVALID_PARAMS;
    use ba_spec::SpecRegistry;
    use serde_json::json;

    #[derive(Clone, Default)]
    struct Sink {
        bytes: Arc<Mutex<Vec<u8>>>,
        written: Arc<Condvar>,
    }

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.lock().unwrap().extend_from_slice(buf);
            self.written.notify_all();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Sink {
        /// Wait until at least `count` frames were written, then return them all.
        fn wait(&self, count: usize) -> Vec<Value> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut bytes = self.bytes.lock().unwrap();
            while frames(&bytes).len() < count {
                let now = Instant::now();
                assert!(now < deadline, "writer stalled at {:?}", frames(&bytes));
                bytes = self.written.wait_timeout(bytes, deadline - now).unwrap().0;
            }
            frames(&bytes)
        }
    }

    fn frames(bytes: &[u8]) -> Vec<Value> {
        std::str::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Jobs announce they started, then block until the test opens the gate.
    #[derive(Default)]
    struct Gate {
        state: Mutex<(usize, bool)>,
        opened: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn start(&self) {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            self.opened.notify_all();
            while !state.1 {
                state = self.opened.wait(state).unwrap();
            }
        }

        fn wait_started(&self, count: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut state = self.state.lock().unwrap();
            while state.0 < count {
                let now = Instant::now();
                assert!(now < deadline, "only {} of {count} jobs started", state.0);
                state = self.opened.wait_timeout(state, deadline - now).unwrap().0;
            }
        }

        fn open(&self) {
            self.state.lock().unwrap().1 = true;
            self.opened.notify_all();
        }
    }

    fn call(id: i64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": "x", "arguments": {}}})
    }

    fn response(id: i64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    }

    fn answered(id: i64) -> Run {
        Box::new(move |_| Some(response(id)))
    }

    fn blocked(gate: Arc<Gate>, id: i64) -> Run {
        Box::new(move |_| {
            gate.start();
            Some(response(id))
        })
    }

    fn submit(
        pool: &Pool,
        message: Value,
        bytes: usize,
        lane: Lane,
        session: Option<&str>,
        run: Run,
    ) -> Result<(), Value> {
        pool.admit_with(
            message,
            bytes,
            lane,
            session.unwrap_or_default().to_string(),
            Cancellation::default(),
            run,
        )
    }

    /// Occupy every work slot with a blocked job on its own session.
    fn hold_work(pool: &Pool, gate: &Arc<Gate>) {
        for index in 0..WORK_SLOTS {
            let session = format!("hold-{index}");
            submit(
                pool,
                call(100 + index as i64),
                1,
                Lane::Work,
                Some(session.as_str()),
                blocked(gate.clone(), 100 + index as i64),
            )
            .unwrap();
        }
        gate.wait_started(WORK_SLOTS);
    }

    fn code(value: &Value) -> Option<i64> {
        value["error"]["code"].as_i64()
    }

    #[test]
    fn classifies_quick_wait_and_initiators() {
        let tools = ToolIndex::from_registry(&SpecRegistry::load_all()).unwrap();
        let invoke = |name: &str, arguments: Value| json!({"method": "tools/call", "params": {"name": name, "arguments": arguments}});
        assert_eq!(
            classify(&tools, &json!({"method": "tools/list"})).0,
            Lane::Quick
        );
        assert_eq!(
            classify(&tools, &invoke("job_wait", json!({}))).0,
            Lane::Wait
        );
        assert_eq!(
            classify(&tools, &invoke("job_status", json!({"session": "s"}))).0,
            Lane::Quick
        );
        assert_eq!(
            classify(&tools, &invoke("config_get", json!({"session": "s"}))).0,
            Lane::Work
        );
        assert_eq!(
            classify(&tools, &invoke("session_list", json!({}))).0,
            Lane::Quick
        );
        assert_eq!(
            classify(&tools, &invoke("session_ping", json!({"session": "s"}))).0,
            Lane::Work
        );
        assert_eq!(
            classify(&tools, &invoke("session_shutdown", json!({"session": "s"}))).0,
            Lane::Work
        );
        assert_eq!(classify(&tools, &invoke("session_open", json!({}))).1, "");
        assert_eq!(
            classify(&tools, &invoke("scene_inspect", json!({"session": "s"}))),
            (Lane::Work, "s".to_string())
        );
    }

    #[test]
    fn refuses_duplicate_ids_and_tokens_then_reuses_retired() {
        let sink = Sink::default();
        let pool = Pool::start(sink.clone());
        let gate = Gate::new();
        let first = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                           "params": {"name": "x", "arguments": {}, "_meta": {"progressToken": "p"}}});
        submit(
            &pool,
            first,
            1,
            Lane::Work,
            Some("s"),
            blocked(gate.clone(), 1),
        )
        .unwrap();
        gate.wait_started(1);
        let duplicate = submit(&pool, call(1), 1, Lane::Work, Some("s"), answered(1));
        assert_eq!(code(&duplicate.unwrap_err()), Some(INVALID_REQUEST));
        let token = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                           "params": {"name": "x", "arguments": {}, "_meta": {"progressToken": "p"}}});
        let duplicate = submit(&pool, token, 1, Lane::Work, Some("s"), answered(2));
        assert_eq!(code(&duplicate.unwrap_err()), Some(INVALID_PARAMS));
        gate.open();
        sink.wait(1);
        // The id is retired before its response is visible: it may be reused at once.
        submit(&pool, call(1), 1, Lane::Work, Some("s"), answered(1)).unwrap();
        let frames = sink.wait(2);
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame["id"].clone())
                .collect::<Vec<_>>(),
            vec![json!(1), json!(1)]
        );
    }

    #[test]
    fn bounds_global_queue_bytes_and_reserves_quick() {
        let sink = Sink::default();
        let pool = Pool::start(sink.clone());
        let gate = Gate::new();
        hold_work(&pool, &gate);
        let large = submit(
            &pool,
            call(0),
            WORK_QUEUE_BYTES + 1,
            Lane::Work,
            Some("big"),
            answered(0),
        );
        assert_eq!(code(&large.unwrap_err()), Some(SERVER_BUSY));
        for index in 0..MAX_QUEUED - QUICK_SLOTS {
            let session = format!("q{index}");
            submit(
                &pool,
                call(1000 + index as i64),
                1,
                Lane::Work,
                Some(session.as_str()),
                answered(1000 + index as i64),
            )
            .unwrap();
        }
        let full = submit(&pool, call(9), 1, Lane::Work, Some("full"), answered(9));
        assert_eq!(code(&full.unwrap_err()), Some(SERVER_BUSY));
        submit(&pool, call(10), 1, Lane::Quick, None, answered(10)).unwrap();
        assert_eq!(sink.wait(1)[0]["id"], json!(10));
        gate.open();
    }

    #[test]
    fn bounds_one_sessions_queue() {
        let sink = Sink::default();
        let pool = Pool::start(sink.clone());
        let gate = Gate::new();
        hold_work(&pool, &gate);
        for index in 0..MAX_QUEUED_PER_SESSION {
            submit(
                &pool,
                call(1000 + index as i64),
                1,
                Lane::Work,
                Some("s"),
                answered(1000 + index as i64),
            )
            .unwrap();
        }
        let full = submit(&pool, call(9), 1, Lane::Work, Some("s"), answered(9));
        assert_eq!(code(&full.unwrap_err()), Some(SERVER_BUSY));
        submit(&pool, call(10), 1, Lane::Work, Some("other"), answered(10)).unwrap();
        gate.open();
    }

    #[test]
    fn a_sessions_work_keeps_admission_order() {
        let sink = Sink::default();
        let pool = Pool::start(sink.clone());
        let gate = Gate::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        submit(
            &pool,
            call(1),
            1,
            Lane::Work,
            Some("s"),
            blocked(gate.clone(), 1),
        )
        .unwrap();
        gate.wait_started(1);
        let save: Run = {
            let log = log.clone();
            Box::new(move |_| {
                log.lock().unwrap().push("save");
                Some(response(2))
            })
        };
        let shutdown: Run = {
            let log = log.clone();
            Box::new(move |_| {
                log.lock().unwrap().push("shutdown");
                Some(response(3))
            })
        };
        submit(&pool, call(2), 1, Lane::Work, Some("s"), save).unwrap();
        submit(&pool, call(3), 1, Lane::Work, Some("s"), shutdown).unwrap();
        gate.open();
        sink.wait(3);
        assert_eq!(*log.lock().unwrap(), ["save", "shutdown"]);
    }

    #[test]
    fn sessionless_calls_run_side_by_side() {
        let sink = Sink::default();
        let pool = Pool::start(sink.clone());
        let gate = Gate::new();
        submit(
            &pool,
            call(1),
            1,
            Lane::Work,
            None,
            blocked(gate.clone(), 1),
        )
        .unwrap();
        submit(
            &pool,
            call(2),
            1,
            Lane::Work,
            None,
            blocked(gate.clone(), 2),
        )
        .unwrap();
        gate.wait_started(2);
        gate.open();
        sink.wait(2);
    }

    #[test]
    fn cancels_a_queued_job_and_frees_its_id() {
        let sink = Sink::default();
        let pool = Pool::start(sink.clone());
        let gate = Gate::new();
        hold_work(&pool, &gate);
        let ran = Arc::new(Mutex::new(false));
        let run: Run = {
            let ran = ran.clone();
            Box::new(move |_| {
                *ran.lock().unwrap() = true;
                Some(response(9))
            })
        };
        submit(&pool, call(9), 1, Lane::Work, Some("later"), run).unwrap();
        assert!(pool.cancel(&json!(9)));
        assert!(!*ran.lock().unwrap());
        submit(&pool, call(9), 1, Lane::Work, Some("later"), answered(9)).unwrap();
        gate.open();
        sink.wait(WORK_SLOTS + 1);
    }

    #[test]
    fn quick_answers_while_work_is_blocked() {
        let sink = Sink::default();
        let pool = Pool::start(sink.clone());
        let gate = Gate::new();
        submit(
            &pool,
            call(1),
            1,
            Lane::Work,
            Some("s"),
            blocked(gate.clone(), 1),
        )
        .unwrap();
        gate.wait_started(1);
        submit(&pool, call(2), 1, Lane::Quick, None, answered(2)).unwrap();
        assert_eq!(sink.wait(1)[0]["id"], json!(2));
        gate.open();
        sink.wait(2);
    }
}
