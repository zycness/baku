//! Main-thread actor: the only thread allowed to touch Blender (RS-15).
//!
//! Blender may be initialised and used from exactly one OS thread, so the daemon
//! initialises it on its main thread and this loop is the only caller of command
//! handlers. Client threads deliver `ActorMsg::Dispatch` and wait for a reply.
//!
//! Jobs: the actor drains the queue, running each queued job (in submission
//! order) to completion with a `JobScope` installed. The scope fans progress events
//! out to `job.wait` subscribers and lets cancel requests interrupt a render.
//! Before each synchronous (scene-plane) request the queue is drained, so the
//! request runs after every job queued before it, even when that job's `Wake` is
//! still behind it in the channel. Control-plane commands never get here; the
//! connection threads answer them (see `server.rs`).
//!
//! Idle: `idle_shutdown_secs` after the last work (a command on this thread or a
//! job), with no request in flight and no job queued or running, the loop returns,
//! the engine is dropped (`ba_shutdown`) and VRAM is released; the socket file is
//! removed by `serve_session_with`. Liveness and monitoring calls answered on the
//! control plane (`session.ping`, `config.get`, `job.*`) are not
//! work and an open but silent connection is not either, so neither `ba daemon
//! status`/`ba daemon list` polling nor a connected-but-unused client keeps a
//! session (and its VRAM) alive.

use crate::ServerOptions;
use crate::jobs::{JobKind, JobOutcome, JobQueue, JobRecord};
use crate::server::{ActorMsg, Shared};
use ba_commands::handlers::{self, jobs as cmd_jobs};
use ba_commands::{Admitted, CommandContext, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode, Request, Response};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

struct Actor {
    engine: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    config: BaConfig,
    /// The live config generation `config` reflects (handlers::config::live_config).
    config_generation: u64,
    queue: Arc<JobQueue>,
    opts: ServerOptions,
    /// Registered while this daemon keeps GPU render data from an earlier render, so that under
    /// VRAM pressure the daemon idle longest gives its data back first.
    render_data: Option<ba_supervisor::gpu_slot::IdleHolder>,
    /// When VRAM pressure was last read (at most once per `gpu_slot::VRAM_POLL`).
    pressure_read: Instant,
}

static LOG_QUIET: AtomicBool = AtomicBool::new(false);

pub(crate) fn log(label: &str) {
    if !LOG_QUIET.load(Ordering::Relaxed) {
        eprintln!("[ba-daemon] {}", label);
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

impl Actor {
    /// Take up a changed config file: every running daemon uses the file as it is now, under
    /// the keys this session set without persist.
    fn refresh_config(&mut self, shared: &Shared) {
        let Some((generation, next)) = handlers::config::live_config() else {
            return;
        };
        if generation == self.config_generation {
            return;
        }
        self.config_generation = generation;
        if next.cycles_device != self.config.cycles_device
            && self.engine.gpu_enabled()
            && let Err(error) =
                handlers::render::activate_cycles_device(&self.engine, &next.cycles_device)
        {
            log(&format!(
                "config: Cycles device '{}' rejected ({}); keeping '{}'",
                next.cycles_device, error.message, self.config.cycles_device
            ));
        }
        LOG_QUIET.store(next.log_level == "error", Ordering::Relaxed);
        log(&format!(
            "config: {} changed; applied",
            handlers::config::config_path().display()
        ));
        self.config = next;
        shared.publish_config(&self.config);
    }

    fn idle_limit(&self) -> Duration {
        match self.opts.idle_shutdown {
            Some(limit) => limit,
            None => Duration::from_secs(self.config.idle_shutdown_secs),
        }
    }

    /// Idle: no request in flight on any connection (a `script.run` counts from its arrival to
    /// its reply, every render and wait inside it included), no job queued or running, and no
    /// thread at work.
    fn is_idle(&self, shared: &Shared) -> bool {
        shared.in_flight.load(Ordering::SeqCst) == 0
            && self.queue.pending() == 0
            && self.queue.running() == 0
            && !handlers::session::working()
    }

    fn should_idle_shutdown(&self, shared: &Shared) -> bool {
        let limit = self.idle_limit();
        !limit.is_zero() && self.is_idle(shared) && shared.idle_for() >= limit
    }

    /// A session started eagerly for a caller that has not used it (`BAKU_UNCLAIMED`) is not
    /// kept: the lease promises to start work at once, not to warm a worker nobody asked for.
    /// Any real operation claims it (`Shared::claim`), so an unclaimed session that expires here
    /// never had one; no job is ever expired, since a queued or running job keeps the daemon
    /// through [`Self::is_idle`]. A caller that leaves does not end a session either (EOF only
    /// closes its connection): that ownership decision is the client's.
    fn unclaimed_exit(&self, shared: &Shared) -> Option<&'static str> {
        if Instant::now() < shared.unclaimed()?
            || !self.is_idle(shared)
            || shared.idle_for() < shared.lease?
        {
            return None;
        }
        Some("unclaimed: its start lease ended before its first operation")
    }

    /// Give back the GPU render data earlier renders left (the next render here rebuilds it) when
    /// a render elsewhere waits for VRAM it would free: only while idle ([`Self::is_idle`], so
    /// never inside a command, between the renders of one script), only by the daemon idle longest,
    /// and with no time limit of its own. Without pressure nothing is given back, so renders that
    /// come back to back keep their data.
    fn release_under_pressure(&mut self, shared: &Shared) {
        if !handlers::gpu::holds_render_data() {
            self.render_data = None;
            return;
        }
        if !self.is_idle(shared) {
            return;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let last_work_ms = now_ms.saturating_sub(shared.idle_for().as_millis() as u64);
        match &self.render_data {
            Some(holder) => holder.set_last_work(last_work_ms),
            None => {
                let prefix = ba_supervisor::gpu_slot_prefix(&self.config);
                match ba_supervisor::gpu_slot::IdleHolder::register(&prefix, last_work_ms) {
                    Ok(holder) => self.render_data = Some(holder),
                    Err(error) => {
                        log(&format!(
                            "cannot register as keeping GPU render data: {error}"
                        ));
                        return;
                    }
                }
            }
        }
        if self.pressure_read.elapsed() < ba_supervisor::gpu_slot::VRAM_POLL {
            return;
        }
        self.pressure_read = Instant::now();
        let Some(missing) = handlers::gpu::vram_pressure(&self.config) else {
            return;
        };
        let longest = self
            .render_data
            .as_ref()
            .is_some_and(|holder| holder.longest_idle().unwrap_or(false));
        if !longest {
            return;
        }
        let before = handlers::gpu::process_vram_mib();
        let started = Instant::now();
        match self.engine.gpu_release() {
            Ok(()) => {
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                let freed = before
                    .zip(handlers::gpu::process_vram_mib())
                    .map(|(before, after)| before.saturating_sub(after));
                handlers::gpu::note_release(freed, ms, missing);
                self.render_data = None;
                log(&format!(
                    "released GPU render data: a render elsewhere waits for {missing} MiB of VRAM; freed {} MiB in {ms:.0} ms (the next render here rebuilds it)",
                    freed.map_or_else(|| "unmeasured".to_string(), |mib| mib.to_string()),
                ));
            }
            Err(error) => log(&format!("could not release GPU render data: {error}")),
        }
    }

    /// `admitted` was validated as the request arrived (`server::admit`); nothing here checks it
    /// again.
    fn dispatch(&mut self, req: &Request, admitted: &Admitted) -> Response {
        let started = Instant::now();
        let result = if handlers::config::is_control(admitted.cmd()) {
            // Config commands may consult scene state: evaluate what is pending first.
            if let Err(error) = ba_commands::eval::flush(&self.engine, &mut self.state) {
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                return Response::err(req.id.clone(), error.to_body(), elapsed);
            }
            let names = self.handlers.names();
            let gpu = handlers::gpu::settings(&self.config, self.engine.gpu_enabled());
            let mut ctx = CommandContext {
                engine: &self.engine,
                state: &mut self.state,
                config: &mut self.config,
                registry: &self.specs,
                registered_commands: &names,
            };
            handlers::gpu::run_command(gpu, || {
                handlers::config::control(admitted, &mut ctx).unwrap_or_else(|| {
                    Err(CommandError::new(
                        ErrorCode::InternalError,
                        format!("No control handler for '{}'", req.cmd),
                    ))
                })
            })
        } else {
            self.handlers.run(
                admitted,
                &self.engine,
                &mut self.state,
                &mut self.config,
                &self.specs,
            )
        };
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        match result {
            Ok(value) => Response::ok(req.id.clone(), value, elapsed),
            Err(error) => Response::err(req.id.clone(), error.to_body(), elapsed),
        }
    }

    fn execute_kind(&mut self, job: &JobRecord) -> Result<Value, CommandError> {
        match &job.kind {
            JobKind::Command(admitted) => self.handlers.run(
                admitted,
                &self.engine,
                &mut self.state,
                &mut self.config,
                &self.specs,
            ),
            JobKind::SelfTest { steps, step_ms } => self.selftest(*steps, *step_ms),
        }
    }

    /// GPU-free job used by diagnostics/tests to exercise progress and cancel.
    fn selftest(&mut self, steps: i32, step_ms: u64) -> Result<Value, CommandError> {
        let total = steps.max(1);
        let step_sleep = Duration::from_millis(step_ms.min(2000));
        let started = Instant::now();
        for step in 1..=total {
            if cmd_jobs::is_cancelled() {
                return Err(CommandError::new(
                    ErrorCode::JobCancelled,
                    "daemon.selftest cancelled",
                ));
            }
            std::thread::sleep(step_sleep);
            if let Some(scope) = cmd_jobs::current_scope() {
                scope.record_progress(step, total, step as f32 / total as f32, "step");
            }
        }
        Ok(json!({
            "steps": total,
            "step_ms": step_ms,
            "elapsed_ms": round3(started.elapsed().as_secs_f64() * 1000.0),
            "gpu": false,
        }))
    }

    fn run_job(&mut self, job: JobRecord) {
        let job_id = job.id.clone();
        let cancel = self
            .queue
            .cancel_flag(&job_id)
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let queue = Arc::clone(&self.queue);
        let scope = Arc::new(
            cmd_jobs::JobScope::new(job_id.clone(), Arc::clone(&cancel), move |event| {
                queue.progress_event(event)
            })
            .with_total_frames(job.total_frames),
        );
        log(&format!("job {} started: {}", job_id, job.cmd));
        let started = Instant::now();
        handlers::session::work_started();
        let outcome = cmd_jobs::with_job_scope(Arc::clone(&scope), || self.execute_kind(&job));
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        let cancelled = cancel.load(Ordering::Relaxed) || self.queue.is_cancel_requested(&job_id);
        // A cancel that loses the race against a command that already finished is
        // reported honestly: the work succeeded, and cancel_requested stays true
        // on the record. Cancelled renders/scripts return an error instead.
        let outcome = match outcome {
            Ok(value) => JobOutcome::Succeeded(value),
            Err(error) => {
                if cancelled || error.code == ErrorCode::JobCancelled {
                    JobOutcome::Cancelled(error.message)
                } else {
                    JobOutcome::Failed(error.to_body())
                }
            }
        };
        let label = match &outcome {
            JobOutcome::Succeeded(_) => "succeeded",
            JobOutcome::Failed(_) => "failed",
            JobOutcome::Cancelled(_) => "cancelled",
        };
        self.queue.finish(&job_id, outcome);
        // The job is work until here: a client asking meanwhile saw 0, and the idle
        // window restarts when it finished (see `handlers::session::work_started`).
        handlers::session::work_finished();
        log(&format!("job {} {} in {:.1} ms", job_id, label, elapsed));
    }
}

/// The answer to a request the actor will not run because the daemon is stopping.
fn refused(req: &Request) -> Response {
    Response::err(
        req.id.clone(),
        crate::server::stopping_error().to_body(),
        0.0,
    )
    .with_build(crate::server::build())
}

fn stopping(actor: &Actor, shared: &Shared) -> bool {
    actor.state.shutdown_requested
        || shared.stop_requested.load(Ordering::SeqCst)
        || shared.shutdown.load(Ordering::SeqCst)
}

/// Run queued jobs back to back until the queue is empty or shutdown is requested.
fn drain_jobs(actor: &mut Actor, shared: &Shared) {
    while !stopping(actor, shared) {
        let Some(job) = actor.queue.take_next() else {
            break;
        };
        actor.refresh_config(shared);
        actor.run_job(job);
        shared.publish_config(&actor.config);
    }
}

fn handle_msg(actor: &mut Actor, shared: &Shared, msg: ActorMsg) {
    match msg {
        ActorMsg::Dispatch {
            req,
            admitted,
            reply,
            gone,
            scene_replace,
        } => {
            actor.refresh_config(shared);
            // It has started: a job submitted from here is queued after it (server::submit_job
            // refuses jobs while it waits in the channel).
            if scene_replace {
                shared.end_scene_replace();
            }
            // Jobs queued before this request was accepted run first (documented order),
            // even when their Wake is still behind other messages in the channel. A
            // scene-replacing open/reset is the exception: it was admitted while no job was
            // queued, so every job queued since belongs after it, never before it.
            if !scene_replace {
                drain_jobs(actor, shared);
            }
            // A stopping daemon runs nothing more; the client starts a fresh one for it.
            if stopping(actor, shared) {
                let _ = reply.send(refused(&req));
                return;
            }
            *shared.running.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(crate::server::Running {
                    gone: Arc::clone(&gone),
                    command: req.cmd.clone(),
                    since: Instant::now(),
                });
            // A command is work from here to its answer: `idle_seconds` reads 0 meanwhile
            // and the idle window starts when it ends.
            handlers::session::work_started();
            let resp = if gone.load(Ordering::SeqCst) {
                let error = CommandError::new(
                    ErrorCode::JobCancelled,
                    "Cancelled before it ran: the client disconnected",
                );
                Response::err(req.id.clone(), error.to_body(), 0.0)
            } else {
                cmd_jobs::with_request_cancel(gone, || actor.dispatch(&req, &admitted))
            };
            handlers::session::work_finished();
            *shared.running.lock().unwrap_or_else(|e| e.into_inner()) = None;
            shared.publish_config(&actor.config);
            let _ = reply.send(resp);
        }
        ActorMsg::Wake => {}
    }
}

/// The session's config, read once at start (with the --log-level override), and Cycles'
/// compute device resolved from it, so scene.cycles.device decides every Cycles render from the
/// first call. It takes no GPU slot. Runs before the socket is bound: every answer, the control
/// plane's session.ping included, then reports the resolved device.
pub(crate) fn start(
    engine: &BlenderEngine,
    opts: &ServerOptions,
) -> (BaConfig, handlers::config::ConfigStatus) {
    // --log-level is this session's own setting, kept over config file changes.
    let mut overrides = std::collections::BTreeMap::new();
    if let Some(level) = &opts.log_level
        && let Ok(value) = serde_json::to_value(level)
    {
        overrides.insert("log_level".to_string(), value);
    }
    let (config, status) = handlers::config::live_start(overrides);
    LOG_QUIET.store(config.log_level == "error", Ordering::Relaxed);
    for line in handlers::config::status_warnings(&status) {
        log(&line);
    }
    handlers::render::init_cycles_device(engine, &config);
    (config, status)
}

/// Run the actor loop until shutdown, idle timeout or channel close.
pub(crate) fn run(
    engine: BlenderEngine,
    opts: ServerOptions,
    (config, status): (BaConfig, handlers::config::ConfigStatus),
    state: SessionState,
    shared: Arc<Shared>,
    rx: Receiver<ActorMsg>,
    permit: Option<&ba_supervisor::Permit>,
) -> Result<Option<ba_supervisor::FileLock>, String> {
    cmd_jobs::set_engine_ready(true);

    let mut actor = Actor {
        engine,
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state,
        config,
        config_generation: 0,
        queue: Arc::clone(&shared.queue),
        opts: opts.clone(),
        render_data: None,
        pressure_read: Instant::now(),
    };
    log(&format!(
        "session '{}' ready (gpu={}, idle_shutdown={:?}, config={})",
        opts.session_id,
        opts.gpu,
        actor.idle_limit(),
        status.path.display()
    ));
    shared.publish_config(&actor.config);

    let mut handoff = None;
    let mut idle_epoch = None;
    if let Some(permit) = permit
        && shared.unclaimed().is_none()
    {
        permit.idle(true);
        idle_epoch = Some(0);
    }
    let mut pinned = None;
    let mut pressure_at = Instant::now();
    let mut pressure_seen = false;
    let reason: &str = loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(msg) => {
                // Don't advertise an actor as a victim while a long job owns
                // this thread. Admission checks remain authoritative.
                if let Some(permit) = permit
                    && idle_epoch.take().is_some()
                {
                    permit.idle(false)
                }
                handle_msg(&mut actor, &shared, msg)
            }
            Err(RecvTimeoutError::Timeout) => actor.refresh_config(&shared),
            Err(RecvTimeoutError::Disconnected) => break "all clients closed",
        }
        while let Ok(msg) = rx.try_recv() {
            handle_msg(&mut actor, &shared, msg);
        }
        if actor.state.shutdown_requested || shared.stop_requested.load(Ordering::SeqCst) {
            break "session.shutdown";
        }
        if shared.shutdown.load(Ordering::SeqCst) {
            break "server shutdown";
        }

        if actor.queue.pending() > 0
            && let Some(permit) = permit
            && idle_epoch.take().is_some()
        {
            permit.idle(false);
        }
        drain_jobs(&mut actor, &shared);
        if actor.state.shutdown_requested || shared.stop_requested.load(Ordering::SeqCst) {
            break "session.shutdown";
        }
        actor.release_under_pressure(&shared);
        if let Some(reason) = actor.unclaimed_exit(&shared) {
            break reason;
        }
        let expire = actor.should_idle_shutdown(&shared);
        if let Some(permit) = permit {
            let epoch = shared.work_sequence();
            let eligible =
                actor.is_idle(&shared) && pinned != Some(epoch) && shared.unclaimed().is_none();
            let idle = eligible.then_some(epoch);
            if idle != idle_epoch {
                permit.idle(eligible);
                idle_epoch = idle;
            }
            let mut pressure = false;
            if eligible && opts.gpu && pressure_at.elapsed() >= ba_supervisor::gpu_slot::VRAM_POLL {
                pressure_at = Instant::now();
                let short = !handlers::gpu::holds_render_data()
                    && handlers::gpu::vram_pressure(&actor.config).is_some();
                pressure =
                    short && pressure_seen && permit.oldest_idle(actor.config.max_gpu_sessions);
                pressure_seen = short;
            } else if !eligible {
                pressure_seen = false;
            }
            if expire && !eligible && shared.begin_idle_exit() {
                // A previous pressure park may have pinned this worker. Its
                // configured idle deadline is still authoritative.
                break "idle timeout";
            }
            if eligible && (expire || permit.requested() || pressure) {
                let transition = match ba_supervisor::parking::transition(
                    &opts.runtime_root,
                    &opts.session_id,
                ) {
                    Ok(lock) => lock,
                    Err(e) => {
                        log(&format!("parking refused: {e}"));
                        pinned = Some(epoch);
                        permit.decline();
                        if expire && shared.begin_idle_exit() {
                            break "idle timeout";
                        }
                        continue;
                    }
                };
                if !shared.begin_park() {
                    continue;
                }

                if shared.work_sequence() != epoch || stopping(&actor, &shared) {
                    shared.abort_park();
                    continue;
                }
                let result = ba_supervisor::parking::commit(
                    &opts.runtime_root,
                    &opts.session_id,
                    &actor.config,
                    actor.state.dirty || !actor.state.snapshots.is_empty(),
                    |dir| {
                        let mut history = actor.queue.checkpoint()?;
                        ba_supervisor::parking::stage_previews(
                            &mut history,
                            &actor.state.scratch_dir,
                            dir,
                        )?;
                        // Returned scratch paths would expire on exit; leave their
                        // owner resident until a durable equivalent exists.
                        for entry in std::fs::read_dir(&actor.state.scratch_dir)
                            .map_err(|e| e.to_string())?
                        {
                            let entry = entry.map_err(|e| e.to_string())?;
                            if entry.path().is_file()
                                && !entry.file_name().to_string_lossy().starts_with('.')
                                && !ba_supervisor::parking::preview_cache(&entry.file_name())
                                && !actor
                                    .state
                                    .snapshots
                                    .values()
                                    .any(|s| s.path == entry.path())
                            {
                                return Err(
                                    "live session scratch output cannot be relocated".into()
                                );
                            }
                        }
                        let mut meta =
                            ba_commands::checkpoint::save(dir, &actor.engine, &mut actor.state)?;
                        meta["overrides"] = json!(handlers::config::session_overrides());
                        meta["job_history"] = history;
                        let file = std::fs::File::create(dir.join("state.json"))
                            .map_err(|e| e.to_string())?;
                        serde_json::to_writer(file, &meta).map_err(|e| e.to_string())?;
                        Ok(
                            json!({"file":meta["file"],"dirty":meta["dirty"],"gpu_capable":meta["gpu_capable"]}),
                        )
                    },
                );
                match result {
                    Ok(()) => {
                        // A shutdown acknowledged during checkpointing ends
                        // this document instead of leaving a parked copy.
                        if shared.stop_requested.load(Ordering::SeqCst) {
                            ba_supervisor::parking::close(&opts.runtime_root, &opts.session_id)?;
                        }
                        handoff = Some(transition);
                        break if expire {
                            "parked on idle timeout"
                        } else {
                            "parked"
                        };
                    }
                    Err(reason) => {
                        log(&format!("parking refused: {reason}"));
                        if expire {
                            shared.stop_requested.store(true, Ordering::SeqCst);
                            break "idle timeout";
                        }
                        pinned = Some(epoch);
                        permit.decline();
                        shared.abort_park();
                    }
                }
            }
        } else if expire {
            break "idle timeout";
        }
    };
    // Whatever comes in from here on is refused unrun, and so is every request still queued.
    shared.stop_requested.store(true, Ordering::SeqCst);
    while let Ok(msg) = rx.try_recv() {
        if let ActorMsg::Dispatch { req, reply, .. } = msg {
            let _ = reply.send(refused(&req));
        }
    }
    while let Some(job) = actor.queue.take_next() {
        actor.queue.finish(
            &job.id,
            JobOutcome::Cancelled("Daemon shut down before the job could run".to_string()),
        );
    }
    // Stop honouring cross-thread cancel before the engine is dropped below.
    cmd_jobs::set_engine_ready(false);
    log(&format!(
        "shutting down ({}) - dropping Blender to release VRAM",
        reason
    ));
    Ok(handoff)
}
