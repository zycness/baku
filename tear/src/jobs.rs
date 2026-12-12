//! The `jobs` test (tear/PROPERTIES.md **M-JOB-1..4**, GPU-free): background jobs on one direct
//! daemon driven by three clients plus an observer connection.
//!
//! Jobs are submitted the documented way (`{"background": true, "job_name": …}`,
//! crates/ba-daemon/src/lib.rs) on GPU-free commands: `daemon.selftest` (steps × step_ms,
//! a progress event per step, honours cancel between steps), `script.run` busy for a few ms,
//! `script.run` adding the job's own custom property to the holder empty `J0` (a scene edit
//! whose effect commutes with every other job's), and `script.run` that writes its own property
//! to `J0` and then edits a missing object (a job that fails with SCRIPT_ERROR, its atomic run
//! rolled back). Steps also poll `job.status` / `job.list` (with the documented `state`
//! filter), `job.wait` (with and without `stream_progress`), `job.cancel` queued and running
//! jobs, make synchronous scene edits on the empties `A`, `B`, `C` through `script.run`
//! (bpy-identical: a create of a taken name gets Blender's `.001` suffix, an edit of a missing
//! object throws SCRIPT_ERROR and rolls back), and send invalid requests.
//!
//! - **M-JOB-1** every observed state of a job (submit reply, job.status, job.list, job.cancel,
//!   job.wait, the post-step job.list) moves along `queued → running → {succeeded, failed,
//!   cancelled}` or `queued → cancelled` (polling may skip `running`); a terminal state never
//!   changes; at quiet (the Drain action and Finish) every job is terminal. A job's progress
//!   events (job.wait with stream_progress replays them all) follow the same path: `queued`,
//!   then either `cancelled`, or `running`, work stages and one terminal stage, which is the
//!   job's final state. Among jobs seen queued together (one job.list snapshot) the earlier
//!   submission starts first
//!   (`started_at`; the actor runs one job at a time, so start order is execution order).
//!   job.list filters return only jobs in the asked states.
//! - **M-JOB-2** a cancel that finds the job queued ends it `cancelled` without it ever running
//!   (a cancelled property job leaves no property on `J0`); a cancel that finds a selftest
//!   running with a cancellation point left ends it `cancelled`; every detailed view of a
//!   cancelled job carries JOB_CANCELLED; jobs nobody cancelled still end with their natural
//!   outcome (selftest, sleep and property jobs succeed, the missing-object job fails with
//!   SCRIPT_ERROR), and `J0`'s properties are exactly those of the property jobs that succeeded
//!   (a failed job's own property was rolled back).
//! - **M-JOB-3** progress and frames_done never go down, across polls and across a job's events;
//!   a succeeded job reports progress 1; a succeeded selftest of N steps published one `step`
//!   event per step (frames_done 1..=N, progress k/N to JobScope's 1e-4 resolution, total N).
//! - **M-JOB-4** concurrent steps (up to 3 actions, each on its own client, on real threads):
//!   every reply answers its request id and names the object or job it was asked about, the
//!   replies and the scene afterwards (scene.inspect and the bpy probe) equal some serial order
//!   of the step's scene edits (every permutation is modelled), and an invalid request on one
//!   client gets its documented error without disturbing the others' calls.
//!
//! - The documented drain (job.list's description, actor.rs): a synchronous request sent while
//!   jobs are queued runs only after all of them. Checked by `SyncProbe` and when a step's
//!   scene read precedes a poll that finds every job done (`M-JOB-1@drain`, `M-JOB-2@scene`).
//! - The control plane (spec `plane: Control`) answers while a job runs:
//!   `ControlWhileRunning` sees a long selftest running, then session.ping, job.status and
//!   job.cancel must come back while it still runs (`M-JOB-1@control`). The check is structural
//!   (no time bound); the selftest is 3 s long so the few calls fit in it even on a loaded host.
//!
//! The world state tear records holds only what the actions and submit replies determine (job
//! ids, specs, names, the scene); everything a poll happened to see lives in skipped
//! fields, so `--twice` compares like with like.
//!
//! Nondeterminism: concurrent steps run on real threads and jobs run in real time, so the
//! interleaving (which serial order happened, whether a cancel finds a job queued or running,
//! whether a job.wait times out) differs between runs and a replay token may not reproduce a
//! race. Every check holds for any interleaving; the model follows what the replies say happened.
//!
//! job.wait is driven with `timeout_ms` 30000 and 0 and with no timeout
//! (the 600 s default): every reply carries a boolean `timed_out`, true exactly when the job isn't
//! terminal; a wait with the default never times out on this test's short jobs; `timeout_ms` 0 and 200 on a
//! 20×100 ms selftest return at once with `timed_out` true. (That the default is 600 s rather than
//! some shorter one isn't checked: it would need a job over a minute long.) job.cancel replies
//! `{job_id, cancelled, status}`: `cancelled` is true exactly when the job was queued or running.

use crate::harness::{AppTest, Choice, Client, Ctx, Daemon, DaemonOpts, Reply, probe, test};
use crate::model::{self, Obj, Scene, Source};
use ba_protocol::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tear_host::{ErasedTest, Failure, GenDesc, TestInfo, g};

pub fn tests() -> Vec<Box<dyn ErasedTest>> {
    vec![test(Jobs)]
}

const OBJS: [&str; 3] = ["A", "B", "C"];
const HOLDER: &str = "J0";
const CLIENTS: usize = 3;
const STATES: [&str; 5] = ["queued", "running", "succeeded", "failed", "cancelled"];
/// The planted bug: named submissions send another job_name than the model expects.
const PLANT: &str = "job_name_swapped";
/// job.list's documented default limit.
const LIST_DEFAULT_LIMIT: usize = 50;
/// The limit the observer's job.list asks for (above any trial's job count).
const LIST_ALL: usize = 1000;
/// ControlWhileRunning's selftest: long enough that a few control calls fit well inside it.
const LONG_STEPS: i64 = 60;
const LONG_STEP_MS: i64 = 50;
/// job.wait budget for the Drain action and Finish: far above any trial's queued work.
const DRAIN_WAIT_MS: u64 = 60_000;
/// job.status polls CancelRunning makes at most before it cancels anyway.
const CANCEL_POLLS: usize = 200_000;

/// A background job's command.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Spec {
    /// daemon.selftest: `steps` sleeps of `step_ms`, a progress event after each.
    SelfTest { steps: i64, step_ms: i64 },
    /// script.run busy for `ms`.
    Sleep { ms: i64 },
    /// script.run adding the job's own custom property to J0.
    Prop { value: i64 },
    /// script.run writing the job's own property to J0, then editing a missing object: fails
    /// with SCRIPT_ERROR and rolls the write back.
    Fail,
}

/// A synchronous scene edit on one of the empties A, B, C.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum Edit {
    Create {
        obj: String,
    },
    /// Location in halves of a metre.
    Move {
        obj: String,
        loc: [i64; 3],
    },
    SetProp {
        obj: String,
        key: String,
        value: i64,
    },
    Delete {
        obj: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Filter {
    /// "state".
    key: String,
    /// One state or a list of states.
    value: Value,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum Op {
    Submit {
        client: usize,
        spec: Spec,
        named: bool,
    },
    /// A 6×40 ms selftest, then the given jobs right behind it (so they queue together).
    Burst {
        client: usize,
        jobs: Vec<Spec>,
    },
    Status {
        job: usize,
    },
    List {
        filter: Option<Filter>,
    },
    Cancel {
        client: usize,
        job: usize,
    },
    Wait {
        client: usize,
        job: usize,
        stream: bool,
        /// 0: timeout_ms 30000, 1: timeout_ms 0, 2: no timeout (default 600 s).
        mode: i64,
    },
    Edit {
        client: usize,
        edit: Edit,
    },
    Invalid {
        client: usize,
        kind: usize,
    },
    /// Waits for every job, then judges outcomes, order, events and the scene at quiet.
    Drain,
    /// job.wait with timeout_ms 0 and 200 on a selftest that can't finish within them.
    WaitTimeoutS {
        client: usize,
    },
    /// The documented drain: while a synchronous request keeps the actor busy, submit a property
    /// job (job.status: queued), then send a synchronous probe of J0 from another client; the
    /// probe must run after the job, so it sees the property.
    SyncProbe,
    /// The control plane answers while a job runs: submit a long selftest, wait until
    /// job.status says running, then session.ping, job.status and job.cancel must answer while
    /// it still runs (job.status still running after the ping; the cancel finds it running).
    ControlWhileRunning {
        client: usize,
    },
    /// Submits a selftest, polls job.status until it has done `at` steps, then cancels it.
    CancelRunning {
        client: usize,
        steps: i64,
        step_ms: i64,
        at: i64,
    },
}

#[derive(Serialize, Clone, Debug)]
pub struct CancelObs {
    /// The status the job.cancel reply reported.
    state: String,
    /// frames_done from a job.status right after the cancel: at least the cancel's own.
    frames_done: i64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Job {
    id: String,
    /// The numeric part of the id: the daemon's submission sequence.
    seq: u64,
    spec: Spec,
    name: String,
    /// Prop jobs: the property they add to J0.
    key: Option<String>,
    // Everything below depends on real time (what a poll happened to see, wall-clock start
    // times), so it stays out of tear's world state, which must replay identically.
    /// Distinct consecutive observed states.
    #[serde(skip)]
    seen: Vec<String>,
    /// The first cancel's reply.
    #[serde(skip)]
    cancel: Option<CancelObs>,
    #[serde(skip)]
    progress: f64,
    #[serde(skip)]
    frames_done: i64,
    /// Wall-clock start time, only ever compared with other jobs' (start order).
    #[serde(skip)]
    started_at: Option<f64>,
    #[serde(skip)]
    error_code: Option<String>,
    #[serde(skip)]
    events_checked: bool,
    #[serde(skip)]
    judged: bool,
}

impl Job {
    fn last(&self) -> &str {
        self.seen.last().map(String::as_str).unwrap_or("queued")
    }
}

#[derive(Serialize, Default)]
pub struct Model {
    /// The daemon incarnation in every submission's id (new ids only).
    #[serde(skip)]
    incarnation: Option<String>,
    /// The empties A, B, C and J0 (J0's job properties follow from the jobs, not from here).
    scene: Scene,
    jobs: Vec<Job>,
    /// Jobs seen queued together in one unfiltered job.list (indices into jobs).
    #[serde(skip)]
    snapshots: Vec<Vec<usize>>,
    /// The scene may differ from what was last compared.
    #[serde(skip)]
    dirty: bool,
    /// During a concurrent step: the views its actions saw, applied once all replies are in
    /// (their order is unknown, see [`see`]).
    #[serde(skip)]
    deferred: Option<Vec<(usize, Value)>>,
}

pub struct App {
    d: Daemon,
    obs: Client,
    clients: Vec<Client>,
}

struct Jobs;

fn is_terminal(s: &str) -> bool {
    matches!(s, "succeeded" | "failed" | "cancelled")
}

fn order(s: &str) -> u8 {
    match s {
        "queued" => 0,
        "running" => 1,
        _ => 2,
    }
}

fn fail(name: impl Into<String>, msg: impl Into<String>) -> Failure {
    Failure::assert(name, msg)
}

/// A job index, mostly one of the newest three (the ones still likely queued or running).
fn job_gen(n: usize) -> GenDesc {
    let n = n.max(1) as i64;
    g::frequency([(3, g::int((n - 3).max(0), n - 1)), (1, g::int(0, n - 1))])
}

fn client_gen() -> GenDesc {
    g::int(0, CLIENTS as i64 - 1)
}

fn spec_gen() -> GenDesc {
    g::frequency([
        (
            3,
            g::object([(
                "SelfTest",
                g::object([("steps", g::int(1, 6)), ("step_ms", g::int(5, 60))]),
            )]),
        ),
        (
            2,
            g::object([("Sleep", g::object([("ms", g::int(10, 150))]))]),
        ),
        (
            2,
            g::object([("Prop", g::object([("value", g::int(0, 9))]))]),
        ),
        (1, g::constant("Fail")),
    ])
}

fn edit_gen() -> GenDesc {
    let obj = || g::element(OBJS);
    g::one_of([
        g::object([("Create", g::object([("obj", obj())]))]),
        g::object([(
            "Move",
            g::object([
                ("obj", obj()),
                (
                    "loc",
                    g::tuple([g::int(-4, 4), g::int(-4, 4), g::int(-4, 4)]),
                ),
            ]),
        )]),
        g::object([(
            "SetProp",
            g::object([
                ("obj", obj()),
                ("key", g::element(["a", "b"])),
                ("value", g::int(-5, 5)),
            ]),
        )]),
        g::object([("Delete", g::object([("obj", obj())]))]),
    ])
}

fn op(name: &str, fields: Vec<(&str, GenDesc)>) -> GenDesc {
    g::object([(name, g::object(fields))])
}

/// What one action sends, worked out from the model before any client thread runs.
#[derive(Clone, Debug)]
enum Plan {
    Submit(Vec<SubmitPlan>),
    Status {
        job: usize,
        id: String,
    },
    List {
        filter: Option<Filter>,
    },
    Cancel {
        job: usize,
        id: String,
    },
    Wait {
        job: usize,
        id: String,
        stream: bool,
        mode: i64,
    },
    Edit(Edit),
    Invalid(usize),
    Drain,
    WaitTimeoutS(SubmitPlan),
    CancelRunning(SubmitPlan, i64),
    SyncProbe(SubmitPlan),
    ControlWhileRunning(SubmitPlan),
    Nothing,
}

#[derive(Clone, Debug)]
struct SubmitPlan {
    spec: Spec,
    /// The job_name sent (the planted bug sends another one than the model expects).
    sent: String,
    name: String,
    named: bool,
    key: Option<String>,
}

impl SubmitPlan {
    fn request(&self) -> (String, Value) {
        let mut params = match &self.spec {
            Spec::SelfTest { steps, step_ms } => json!({"steps": steps, "step_ms": step_ms}),
            Spec::Sleep { ms } => {
                json!({"code": format!("const t0 = Date.now();\nwhile (Date.now() - t0 < {ms}) {{}}\nreturn true;"), "timeout_ms": 120_000})
            }
            Spec::Prop { value } => {
                let key = self.key.clone().unwrap_or_default();
                json!({"code": format!("D.objects.get({HOLDER:?})[{key:?}] = {value}")})
            }
            Spec::Fail => {
                let key = self.key.clone().unwrap_or_default();
                json!({"code": format!("D.objects.get({HOLDER:?})[{key:?}] = 1\nD.objects.get('Missing')['x'] = 1")})
            }
        };
        params["background"] = json!(true);
        if self.named {
            params["job_name"] = json!(self.sent);
        }
        (self.cmd().to_string(), params)
    }

    fn cmd(&self) -> &'static str {
        match self.spec {
            Spec::SelfTest { .. } => "daemon.selftest",
            Spec::Sleep { .. } | Spec::Prop { .. } | Spec::Fail => "script.run",
        }
    }
}

/// The edit as a `script.run` program returning the name of the object it touched.
fn edit_request(e: &Edit) -> (String, Value) {
    let code = match e {
        Edit::Create { obj } => format!(
            "const ob = D.objects.new({obj:?}, null)\nC.scene.collection.objects.link(ob)\nreturn ob.name"
        ),
        Edit::Move { obj, loc } => {
            let l = loc.map(|v| v as f64 / 2.0);
            format!(
                "const ob = D.objects.get({obj:?})\nob.location = [{}, {}, {}]\nreturn ob.name",
                l[0], l[1], l[2]
            )
        }
        Edit::SetProp { obj, key, value } => {
            format!("const ob = D.objects.get({obj:?})\nob[{key:?}] = {value}\nreturn ob.name")
        }
        Edit::Delete { obj } => format!(
            "const ob = D.objects.get({obj:?})\nconst name = ob.name\nD.objects.remove(ob)\nreturn name"
        ),
    };
    ("script.run".into(), json!({ "code": code }))
}

/// The name Blender gives a new object asking for `name`: `name` when free, else the first
/// free `name.001`, `name.002`, ...
fn free_name(sc: &Scene, name: &str) -> String {
    let mut candidate = name.to_string();
    let mut n = 1;
    while sc.objects.contains_key(&candidate) {
        candidate = format!("{name}.{n:03}");
        n += 1;
    }
    candidate
}

fn edit_obj(e: &Edit) -> &str {
    match e {
        Edit::Create { obj }
        | Edit::Move { obj, .. }
        | Edit::SetProp { obj, .. }
        | Edit::Delete { obj } => obj,
    }
}

/// The documented outcome of an edit on `sc`: the new scene and the name the reply returns, or
/// the error code.
fn predict(sc: &Scene, e: &Edit) -> Result<(Scene, String), ErrorCode> {
    let mut sc = sc.clone();
    let obj = edit_obj(e).to_string();
    let exists = sc.objects.contains_key(&obj);
    match e {
        Edit::Create { .. } => {
            let name = free_name(&sc, &obj);
            sc.objects.insert(name.clone(), Obj::new("EMPTY", None));
            return Ok((sc, name));
        }
        _ if !exists => return Err(ErrorCode::ScriptError),
        Edit::Move { loc, .. } => {
            sc.objects.get_mut(&obj).expect("exists").location = loc.map(|v| v as f64 / 2.0);
        }
        Edit::SetProp { key, value, .. } => {
            sc.objects
                .get_mut(&obj)
                .expect("exists")
                .custom_props
                .insert(key.clone(), json!(value));
        }
        Edit::Delete { .. } => {
            sc.objects.remove(&obj);
        }
    }
    Ok((sc, obj))
}

/// Whether `r` is the reply `pred` says the edit gets (and names the edit's object).
fn edit_reply_ok(pred: &Result<(Scene, String), ErrorCode>, r: &Reply) -> bool {
    match pred {
        Ok((_, name)) => r.is_ok() && r.result["result"] == json!(name),
        Err(code) => r.code() == Some(*code),
    }
}

/// One invalid request and the code it must get.
fn invalid_request(kind: usize) -> (String, Value, ErrorCode) {
    match kind % 5 {
        0 => (
            "script.run".into(),
            json!({"code": 5}),
            ErrorCode::ValidationError,
        ),
        1 => (
            "object.frobnicate".into(),
            json!({}),
            ErrorCode::UnknownCommand,
        ),
        2 => (
            "job.status".into(),
            json!({"job_id": "job-999999"}),
            ErrorCode::NotFound,
        ),
        3 => ("job.cancel".into(), json!({}), ErrorCode::ValidationError),
        _ => (
            "job.list".into(),
            json!({"state": "nope"}),
            ErrorCode::ValidationError,
        ),
    }
}

/// What one action got back.
#[derive(Default)]
struct Out {
    replies: Vec<Reply>,
    /// ProgressEvent frames before the reply (job.wait with stream_progress).
    events: Vec<Value>,
}

fn call(c: &mut Client, cmd: &str, params: Value) -> Result<Reply, Failure> {
    c.call(cmd, params).map_err(|e| {
        if e.name.as_deref() == Some("reply-shape@id") {
            fail("M-JOB-4@id", e.message.clone())
        } else {
            e
        }
    })
}

/// Runs a plan's requests on one client. Pure I/O, no model: it can run on its own thread.
fn execute(c: &mut Client, plan: &Plan) -> Result<Out, Failure> {
    let mut out = Out::default();
    match plan {
        Plan::Submit(subs) => {
            for s in subs {
                let (cmd, params) = s.request();
                out.replies.push(call(c, &cmd, params)?);
            }
        }
        Plan::Status { id, .. } => out
            .replies
            .push(call(c, "job.status", json!({"job_id": id}))?),
        Plan::List { filter } => {
            // No limit: the documented default (50) applies.
            let params = match filter {
                Some(f) => json!({f.key.clone(): f.value}),
                None => json!({}),
            };
            out.replies.push(call(c, "job.list", params)?);
        }
        Plan::Cancel { id, .. } => {
            out.replies
                .push(call(c, "job.cancel", json!({"job_id": id}))?);
            out.replies
                .push(call(c, "job.status", json!({"job_id": id}))?);
        }
        Plan::Wait {
            id, stream, mode, ..
        } => {
            c.progress.clear();
            let mut params = json!({"job_id": id, "stream_progress": stream});
            match mode {
                0 => params["timeout_ms"] = json!(30_000),
                1 => params["timeout_ms"] = json!(0),
                _ => {}
            }
            out.replies.push(call(c, "job.wait", params)?);
            out.events = std::mem::take(&mut c.progress);
        }
        Plan::Edit(e) => {
            let (cmd, params) = edit_request(e);
            out.replies.push(call(c, &cmd, params)?);
        }
        Plan::Invalid(kind) => {
            let (cmd, params, _) = invalid_request(*kind);
            out.replies.push(call(c, &cmd, params)?);
        }
        Plan::WaitTimeoutS(s) => {
            let (cmd, params) = s.request();
            let r = call(c, &cmd, params)?;
            let id = r.result["job_id"].clone();
            out.replies.push(r);
            if id.is_string() {
                for t in [0, 200] {
                    out.replies
                        .push(call(c, "job.wait", json!({"job_id": id, "timeout_ms": t}))?);
                }
            }
        }
        Plan::CancelRunning(s, at) => {
            let (cmd, params) = s.request();
            let r = call(c, &cmd, params)?;
            let id = r.result["job_id"].clone();
            out.replies.push(r);
            if !id.is_string() {
                return Ok(out);
            }
            // Bounded busy poll (job.status never waits for the actor); the cancel goes out
            // when the job has done `at` steps, ended, or the polls run out.
            let mut last = call(c, "job.status", json!({ "job_id": id }))?;
            for _ in 0..CANCEL_POLLS {
                let v = &last.result;
                let st = v["state"].as_str().unwrap_or_default();
                if is_terminal(st) || (st == "running" && v["frames_done"].as_i64() >= Some(*at)) {
                    break;
                }
                last = call(c, "job.status", json!({ "job_id": id }))?;
            }
            out.replies.push(last);
            out.replies
                .push(call(c, "job.cancel", json!({ "job_id": id }))?);
            out.replies
                .push(call(c, "job.status", json!({ "job_id": id }))?);
        }
        Plan::ControlWhileRunning(s) => {
            let (cmd, params) = s.request();
            let r = call(c, &cmd, params)?;
            let id = r.result["job_id"].clone();
            out.replies.push(r);
            if !id.is_string() {
                return Ok(out);
            }
            let mut last = call(c, "job.status", json!({ "job_id": id }))?;
            for _ in 0..CANCEL_POLLS {
                let st = last.result["state"].as_str().unwrap_or_default();
                if st != "queued" {
                    break;
                }
                last = call(c, "job.status", json!({ "job_id": id }))?;
            }
            out.replies.push(last);
            out.replies.push(call(c, "session.ping", json!({}))?);
            out.replies
                .push(call(c, "job.status", json!({ "job_id": id }))?);
            out.replies
                .push(call(c, "job.cancel", json!({ "job_id": id }))?);
            out.replies
                .push(call(c, "job.status", json!({ "job_id": id }))?);
        }
        Plan::Drain | Plan::SyncProbe(_) | Plan::Nothing => {}
    }
    Ok(out)
}

fn f64_of(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

/// Records one view of job `idx` (job.status / job.list / job.cancel / job.wait) and checks
/// M-JOB-1 (transitions, name), M-JOB-2 (a queued cancel never runs, JOB_CANCELLED)
/// and M-JOB-3 (monotone progress, complete when succeeded) on it.
fn observe(m: &mut Model, idx: usize, view: &Value) -> Result<(), Failure> {
    let job = &mut m.jobs[idx];
    if view["job_id"] != json!(job.id) {
        return Err(Failure::mismatch(
            "M-JOB-4@job_id",
            json!(job.id),
            view["job_id"].clone(),
        ));
    }
    let state = view["state"].as_str().unwrap_or_default().to_string();
    if !STATES.contains(&state.as_str()) {
        return Err(fail(
            "M-JOB-1@state",
            format!("unknown job state in {view}"),
        ));
    }
    let last = job.last().to_string();
    if last != state {
        if is_terminal(&last) || order(&state) < order(&last) {
            // job.cancel's status is observed as a state too, so a job a cancel found queued
            // and later seen in another state fails here.
            let id = if job.cancel.as_ref().is_some_and(|c| c.state == "cancelled") {
                "M-JOB-2@queued-cancel"
            } else {
                "M-JOB-1@transition"
            };
            return Err(fail(
                id,
                format!(
                    "{}: observed {last} then {state} (seen {:?})",
                    job.id, job.seen
                ),
            ));
        }
        job.seen.push(state.clone());
    }
    if view.get("name").is_none() {
        // A state-only view (job.cancel's status).
        return Ok(());
    }
    if view["name"] != json!(job.name) {
        return Err(Failure::mismatch(
            "M-JOB-1@name",
            json!(job.name),
            view["name"].clone(),
        ));
    }
    let progress = f64_of(&view["progress"]);
    let frames = view["frames_done"].as_i64().unwrap_or(-1);
    if progress + 1e-9 < job.progress || frames < job.frames_done {
        return Err(fail(
            "M-JOB-3@progress",
            format!(
                "{}: progress/frames_done went from {}/{} to {progress}/{frames}",
                job.id, job.progress, job.frames_done
            ),
        ));
    }
    job.progress = progress;
    job.frames_done = frames;
    if state == "succeeded" {
        if (progress - 1.0).abs() > 1e-9 {
            return Err(fail(
                "M-JOB-3@complete",
                format!("{}: succeeded at progress {progress}", job.id),
            ));
        }
        if let Spec::SelfTest { steps, .. } = job.spec
            && (frames != steps || view["total_frames"] != json!(steps))
        {
            return Err(fail(
                "M-JOB-3@complete",
                format!(
                    "{}: succeeded selftest of {steps} steps reports {view}",
                    job.id
                ),
            ));
        }
    }
    if matches!(state.as_str(), "succeeded" | "failed") && view["started_at"].is_null() {
        return Err(fail(
            "M-JOB-1@started_at",
            format!("{}: {state} without started_at", job.id),
        ));
    }
    if order(&state) >= 1 && !view["started_at"].is_null() {
        job.started_at = view["started_at"].as_f64();
    }
    if let Some(err) = view.get("error") {
        let code = err["code"].as_str().map(str::to_string);
        if state == "cancelled" && code.as_deref() != Some("JOB_CANCELLED") {
            return Err(fail(
                "M-JOB-2@error",
                format!("{}: cancelled with error {err}", job.id),
            ));
        }
        if is_terminal(&state) {
            job.error_code = code;
        }
    }
    Ok(())
}

/// [`observe`], or during a concurrent step, keeps the view for [`flush`]: views from one step's
/// concurrent calls have no known real-time order.
fn see(m: &mut Model, idx: usize, view: &Value) -> Result<(), Failure> {
    match &mut m.deferred {
        Some(buf) => {
            buf.push((idx, view.clone()));
            Ok(())
        }
        None => observe(m, idx, view),
    }
}

/// Observes a concurrent step's views in an order consistent with the state path (queued,
/// running, terminal, then by progress): if any real order of them is valid, this one is.
fn flush(m: &mut Model) -> Result<(), Failure> {
    let mut views = m.deferred.take().unwrap_or_default();
    let key = |v: &Value| {
        (
            order(v["state"].as_str().unwrap_or_default()),
            v["progress"].as_f64().unwrap_or(0.0),
            v["frames_done"].as_i64().unwrap_or(-1),
        )
    };
    views.sort_by(|a, b| {
        let (x, y) = (key(&a.1), key(&b.1));
        x.0.cmp(&y.0).then(x.1.total_cmp(&y.1)).then(x.2.cmp(&y.2))
    });
    for (idx, v) in views {
        observe(m, idx, &v)?;
    }
    Ok(())
}

/// A job.cancel reply `{job_id, cancelled, status}` and the job.status right after it.
/// `cancelled` is true exactly when the job was queued (status now `cancelled`) or running
/// (status `running`, cancellation requested); a terminal job keeps its status with
/// `cancelled` false (M-JOB-2). The first cancel decides the outcomes [`allowed`] accepts.
fn apply_cancel(m: &mut Model, job: usize, reply: &Reply, after: &Reply) -> Result<Value, Failure> {
    let r = reply.clone().expect_ok("M-JOB-2")?;
    let id = m.jobs[job].id.clone();
    if r["job_id"] != json!(id) {
        return Err(Failure::mismatch(
            "M-JOB-4@job_id",
            json!(id),
            r["job_id"].clone(),
        ));
    }
    let status = r["state"].as_str().unwrap_or_default().to_string();
    let Some(cancelled) = r["cancelled"].as_bool() else {
        return Err(fail("M-JOB-2@cancel", format!("no cancelled flag: {r}")));
    };
    let consistent = match status.as_str() {
        "running" => cancelled,
        "succeeded" | "failed" => !cancelled,
        "cancelled" => true,
        _ => false,
    };
    let seen = &m.jobs[job].seen;
    // Newly cancelling a job the model already saw end, or finding queued (status cancelled)
    // a job already seen running, contradicts an earlier observation.
    let contradicts = cancelled
        && (is_terminal(m.jobs[job].last())
            || (status == "cancelled" && seen.iter().any(|s| s != "queued")));
    if !consistent || contradicts {
        return Err(fail(
            "M-JOB-2@cancel",
            format!("job.cancel answered {r} for a job seen {seen:?}"),
        ));
    }
    let after = after.clone().expect_ok("M-JOB-1")?;
    let j = &mut m.jobs[job];
    if j.cancel.is_none() {
        j.cancel = Some(CancelObs {
            state: status.clone(),
            frames_done: after["frames_done"].as_i64().unwrap_or(i64::MAX),
        });
    }
    see(m, job, &json!({"job_id": id, "state": status}))?;
    see(m, job, &after)?;
    Ok(json!({ "status": status, "cancelled": cancelled }))
}

fn job_index(m: &Model, id: &str) -> Option<usize> {
    m.jobs.iter().position(|j| j.id == id)
}

/// Observes every job in a job.list result; an unfiltered list also counts right and records
/// who was queued together, and the observer's list (`complete`, nothing in flight) shows
/// every job.
fn observe_list(
    m: &mut Model,
    r: &Value,
    unfiltered: bool,
    complete: bool,
    limit: usize,
) -> Result<(), Failure> {
    let jobs = r["jobs"].as_array().cloned().unwrap_or_default();
    let matched = r["matched"].as_u64().unwrap_or(u64::MAX) as usize;
    if r["count"] != json!(jobs.len()) || jobs.len() != matched.min(limit) {
        return Err(fail(
            "M-JOB-1@list.count",
            format!(
                "count {} / matched {} for {} jobs (limit {limit})",
                r["count"],
                r["matched"],
                jobs.len()
            ),
        ));
    }
    let truncated = jobs.len() < matched;
    let mut queued = Vec::new();
    for v in &jobs {
        let Some(idx) = v["job_id"].as_str().and_then(|id| job_index(m, id)) else {
            return Err(fail(
                "M-JOB-1@list.unknown",
                format!("job.list shows a job nobody submitted: {v}"),
            ));
        };
        see(m, idx, v)?;
        if v["state"] == "queued" {
            queued.push(idx);
        }
    }
    if unfiltered && !truncated {
        let running = jobs.iter().filter(|v| v["state"] == "running").count();
        if r["queued"] != json!(queued.len()) || r["running"] != json!(running) {
            return Err(fail(
                "M-JOB-1@list.count",
                format!(
                    "queued/running {}/{} for a list showing {}/{running}",
                    r["queued"],
                    r["running"],
                    queued.len()
                ),
            ));
        }
        if complete && jobs.len() != m.jobs.len() {
            return Err(fail(
                "M-JOB-1@list.missing",
                format!("job.list shows {} of {} jobs", jobs.len(), m.jobs.len()),
            ));
        }
        if queued.len() >= 2 {
            m.snapshots.push(queued);
        }
    }
    Ok(())
}

/// M-JOB-1 and M-JOB-3 on a job's event history (a prefix while the job isn't terminal).
fn check_events(job: &Job, events: &[Value], final_state: &str) -> Result<(), Failure> {
    let ev: Vec<&Value> = events
        .iter()
        .filter(|e| e["job_id"] == json!(job.id))
        .collect();
    let stages: Vec<&str> = ev
        .iter()
        .map(|e| e["stage"].as_str().unwrap_or_default())
        .collect();
    let bad = |what: &str| {
        fail(
            "M-JOB-1@events",
            format!(
                "{} ({:?}, final {final_state}): {what}: {stages:?}",
                job.id, job.spec
            ),
        )
    };
    if stages.first() != Some(&"queued") {
        return Err(bad("the first event isn't queued"));
    }
    let terminal_at = stages.iter().position(|s| is_terminal(s));
    let running_at = stages.iter().position(|s| *s == "running");
    if stages.iter().filter(|s| **s == "queued").count() != 1
        || stages.iter().filter(|s| **s == "running").count() > 1
        || stages.iter().filter(|s| is_terminal(s)).count() > 1
    {
        return Err(bad("a lifecycle stage repeats"));
    }
    if running_at.is_some_and(|r| r != 1) {
        return Err(bad("running doesn't follow queued"));
    }
    match terminal_at {
        Some(t) => {
            if t != stages.len() - 1 {
                return Err(bad("events after the terminal stage"));
            }
            if is_terminal(final_state) && stages[t] != final_state {
                return Err(bad("the terminal stage isn't the job's state"));
            }
            if running_at.is_none() && (stages[t] != "cancelled" || t != 1) {
                return Err(bad("a job ended without running"));
            }
        }
        None if is_terminal(final_state) => return Err(bad("no terminal stage")),
        None => {
            if running_at.is_none() && stages.len() > 1 {
                return Err(bad("work stages before running"));
            }
        }
    }
    let mut prev = (0.0, 0);
    for e in &ev {
        let cur = (
            f64_of(&e["progress"]),
            e["frames_done"].as_i64().unwrap_or(-1),
        );
        if cur.0 + 1e-9 < prev.0 || cur.1 < prev.1 {
            return Err(fail(
                "M-JOB-3@events",
                format!(
                    "{}: progress went from {prev:?} to {cur:?} in {ev:?}",
                    job.id
                ),
            ));
        }
        prev = cur;
    }
    if final_state == "succeeded" && terminal_at.is_some() {
        let last = ev.last().expect("a terminal event");
        if (f64_of(&last["progress"]) - 1.0).abs() > 1e-9 {
            return Err(fail(
                "M-JOB-3@complete",
                format!("{}: final event {last}", job.id),
            ));
        }
        if let Spec::SelfTest { steps, .. } = job.spec {
            let work: Vec<&&Value> = ev.iter().filter(|e| e["stage"] == "step").collect();
            let complete = work.len() == steps as usize
                && work.iter().enumerate().all(|(k, e)| {
                    let k = k as i64 + 1;
                    e["frames_done"] == json!(k)
                        && e["total_frames"] == json!(steps)
                        // JobScope keeps progress in 1e-4 units, truncated.
                        && (f64_of(&e["progress"]) - k as f64 / steps as f64).abs() < 1.0001e-4
                });
            if !complete {
                return Err(fail(
                    "M-JOB-3@complete",
                    format!("{}: selftest of {steps} steps published {work:?}", job.id),
                ));
            }
        }
    }
    Ok(())
}

/// The final states M-JOB-2 allows a job, given its first cancel's reply (if any).
fn allowed(job: &Job) -> Vec<&'static str> {
    let natural = match job.spec {
        Spec::Fail => "failed",
        _ => "succeeded",
    };
    match &job.cancel {
        None => vec![natural],
        Some(c) => match c.state.as_str() {
            "cancelled" => vec!["cancelled"],
            "running" => match job.spec {
                // The selftest checks for a cancel before each step: frames_done k means step
                // k+1 is sleeping, and a check before step k+2 is still to come.
                Spec::SelfTest { steps, .. } if c.frames_done <= steps - 2 => vec!["cancelled"],
                // A command that fails with a cancel requested ends cancelled (actor run_job).
                Spec::Fail => vec!["cancelled"],
                // No cancellation point left, or none at all (script.run, object.set): a cancel
                // that loses the race leaves the honest natural outcome (actor run_job).
                _ => vec!["cancelled", natural],
            },
            "succeeded" => vec!["succeeded"],
            _ => vec!["failed"],
        },
    }
}

/// The scene as scene.inspect + scene.object_inspect and as the bpy probe report it.
fn read_scene(c: &mut Client) -> Result<(Value, Value), Failure> {
    let inspect = c
        .call("scene.inspect", json!({"detail": true}))?
        .expect_ok("scene-read")?;
    let mut details = BTreeMap::new();
    for row in inspect["objects"].as_array().into_iter().flatten() {
        let name = row["name"].as_str().unwrap_or_default().to_string();
        let d = c
            .call("scene.object_inspect", json!({ "name": name }))?
            .expect_ok("scene-read")?;
        details.insert(name, d);
    }
    let p = probe::probe(c)?;
    Ok((
        model::inspect_view(&inspect, &details),
        model::probe_view(&p),
    ))
}

fn strip_holder_props(v: &mut Value) {
    if let Some(o) = v["objects"][HOLDER].as_object_mut() {
        o.remove("custom_props");
        o.remove("custom_props_deep");
    }
}

/// Compares `sc` with J0 holding `holder` (or ignoring J0's properties when None) with both
/// oracles. The error is (identity, message).
fn compare_scene(
    sc: &Scene,
    holder: Option<&BTreeMap<String, Value>>,
    seen: &(Value, Value),
) -> Result<(), (String, String)> {
    let mut sc = sc.clone();
    if let (Some(p), Some(o)) = (holder, sc.objects.get_mut(HOLDER)) {
        o.custom_props = p.clone();
    }
    for (src, observed, label) in [
        (Source::Inspect, &seen.0, "inspect"),
        (Source::Probe, &seen.1, "probe"),
    ] {
        let mut e = sc.view(src);
        let mut o = observed.clone();
        if holder.is_none() {
            strip_holder_props(&mut e);
            strip_holder_props(&mut o);
        }
        model::align_rotations(&e, &mut o);
        if let Err(mm) = model::compare(&e, &o) {
            let id = if mm.object.as_deref() == Some(HOLDER) && mm.field.contains("custom_props") {
                "M-JOB-2@scene".to_string()
            } else {
                format!("M-JOB-4@{label}.{}", mm.field)
            };
            return Err((id, mm.message()));
        }
    }
    Ok(())
}

/// J0's properties at quiet: those of the property jobs that succeeded.
fn holder_props(m: &Model) -> BTreeMap<String, Value> {
    m.jobs
        .iter()
        .filter(|j| j.last() == "succeeded")
        .filter_map(|j| match (&j.spec, &j.key) {
            (Spec::Prop { value }, Some(k)) => Some((k.clone(), json!(value))),
            _ => None,
        })
        .collect()
}

fn permutations(n: usize) -> Vec<Vec<usize>> {
    if n == 0 {
        return vec![Vec::new()];
    }
    let mut out = Vec::new();
    for p in permutations(n - 1) {
        for i in 0..=p.len() {
            let mut q = p.clone();
            q.insert(i, n - 1);
            out.push(q);
        }
    }
    out
}

fn client_of(op: &Op) -> usize {
    match op {
        Op::Submit { client, .. }
        | Op::Burst { client, .. }
        | Op::Cancel { client, .. }
        | Op::Wait { client, .. }
        | Op::Edit { client, .. }
        | Op::Invalid { client, .. }
        | Op::WaitTimeoutS { client }
        | Op::CancelRunning { client, .. }
        | Op::ControlWhileRunning { client } => *client % CLIENTS,
        Op::Status { .. } | Op::List { .. } | Op::Drain | Op::SyncProbe => 0,
    }
}

impl Jobs {
    /// `pending` counts the jobs earlier actions of the same step will submit.
    fn plan(&self, op: &Op, pending: &mut usize, ctx: &Ctx<Model>) -> Plan {
        let m = &ctx.state;
        let resolve = |job: usize| -> Option<(usize, String)> {
            if m.jobs.is_empty() {
                None
            } else {
                let i = job % m.jobs.len();
                Some((i, m.jobs[i].id.clone()))
            }
        };
        let mut submit = |spec: &Spec, named: bool| {
            let n = m.jobs.len() + *pending;
            *pending += 1;
            let mut s = SubmitPlan {
                spec: spec.clone(),
                sent: if ctx.bug(PLANT) {
                    format!("tear-{n}-swapped")
                } else {
                    format!("tear-{n}")
                },
                name: format!("tear-{n}"),
                named,
                key: matches!(spec, Spec::Prop { .. } | Spec::Fail).then(|| format!("p{n}")),
            };
            if !named {
                s.name = s.cmd().to_string();
            }
            s
        };
        match op {
            Op::Submit { spec, named, .. } => Plan::Submit(vec![submit(spec, *named)]),
            Op::Burst { jobs, .. } => {
                let blocker = Spec::SelfTest {
                    steps: 6,
                    step_ms: 40,
                };
                let mut subs = vec![submit(&blocker, false)];
                for s in jobs {
                    subs.push(submit(s, true));
                }
                Plan::Submit(subs)
            }
            Op::WaitTimeoutS { .. } => {
                let long = Spec::SelfTest {
                    steps: 20,
                    step_ms: 100,
                };
                Plan::WaitTimeoutS(submit(&long, false))
            }
            Op::CancelRunning {
                steps, step_ms, at, ..
            } => {
                let spec = Spec::SelfTest {
                    steps: *steps,
                    step_ms: *step_ms,
                };
                Plan::CancelRunning(submit(&spec, false), *at)
            }
            Op::ControlWhileRunning { .. } => {
                let spec = Spec::SelfTest {
                    steps: LONG_STEPS,
                    step_ms: LONG_STEP_MS,
                };
                Plan::ControlWhileRunning(submit(&spec, false))
            }
            Op::SyncProbe => Plan::SyncProbe(submit(&Spec::Prop { value: 1 }, true)),
            Op::Status { job } => match resolve(*job) {
                Some((job, id)) => Plan::Status { job, id },
                None => Plan::Nothing,
            },
            Op::Cancel { job, .. } => match resolve(*job) {
                Some((job, id)) => Plan::Cancel { job, id },
                None => Plan::Nothing,
            },
            Op::Wait {
                job, stream, mode, ..
            } => match resolve(*job) {
                Some((job, id)) => Plan::Wait {
                    job,
                    id,
                    stream: *stream,
                    mode: *mode,
                },
                None => Plan::Nothing,
            },
            Op::List { filter } => Plan::List {
                filter: filter.clone(),
            },
            Op::Edit { edit, .. } => Plan::Edit(edit.clone()),
            Op::Invalid { kind, .. } => Plan::Invalid(*kind),
            Op::Drain => Plan::Drain,
        }
    }

    fn record_submit(&self, m: &mut Model, s: &SubmitPlan, r: &Reply) -> Result<usize, Failure> {
        if !r.is_ok() {
            return Err(fail(
                "M-JOB-1@submit",
                format!("{} submit failed: {:?}", s.cmd(), r.error),
            ));
        }
        let id = r.result["job_id"].as_str().unwrap_or_default().to_string();
        if r.result["state"] != "queued"
            || id.is_empty()
            || job_index(m, &id).is_some()
            || r.result["cmd"] != s.cmd()
        {
            return Err(fail(
                "M-JOB-1@submit",
                format!("submit reply {} ({} known jobs)", r.result, m.jobs.len()),
            ));
        }
        // New ids are job-<incarnation>-<sequence>: unique to the daemon process and never
        // reused by a later one. Within one daemon the sequence (submission order) increases.
        let Some(rest) = id.strip_prefix("job-") else {
            return Err(fail("M-JOB-1@submit", format!("job id {id}")));
        };
        let parts: Vec<&str> = rest.split('-').collect();
        let [incarnation, sequence] = parts.as_slice() else {
            return Err(fail(
                "M-JOB-1@submit",
                format!("job id {id} is not job-<incarnation>-<sequence>"),
            ));
        };
        let (incarnation, sequence) = (*incarnation, *sequence);
        if incarnation.is_empty()
            || incarnation.len() > 32
            || !incarnation.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(fail(
                "M-JOB-1@submit",
                format!("job id {id} has an invalid incarnation"),
            ));
        }
        let seq = sequence
            .parse::<u64>()
            .map_err(|_| fail("M-JOB-1@submit", format!("job id {id} has no sequence")))?;
        match &m.incarnation {
            Some(known) if known.as_str() != incarnation => {
                return Err(fail(
                    "M-JOB-1@submit",
                    format!("job id {id} changed incarnation {known}"),
                ));
            }
            None => m.incarnation = Some(incarnation.to_string()),
            _ => {}
        }
        // Concurrency permits out-of-order replies. Sequence numbers must
        // be unique; the FIFO check below compares actual start times.
        if seq == 0 || m.jobs.iter().any(|job| job.seq == seq) {
            return Err(fail(
                "M-JOB-1@submit",
                format!("duplicate or zero sequence in {id}"),
            ));
        }
        m.jobs.push(Job {
            id,
            seq,
            spec: s.spec.clone(),
            name: s.name.clone(),
            key: s.key.clone(),
            seen: vec!["queued".into()],
            cancel: None,
            progress: 0.0,
            frames_done: 0,
            started_at: None,
            error_code: None,
            events_checked: false,
            judged: false,
        });
        Ok(m.jobs.len() - 1)
    }

    /// Applies one action's replies to the model and returns its reply summary. Edits are
    /// judged here only when `edits` is set (a concurrent step judges its edits together).
    fn apply(
        &self,
        app: &mut App,
        plan: &Plan,
        out: Out,
        edits: bool,
        ctx: &mut Ctx<Model>,
    ) -> Result<Value, Failure> {
        let m = &mut ctx.state;
        match plan {
            Plan::Submit(subs) => {
                let mut ids = Vec::new();
                for (s, r) in subs.iter().zip(&out.replies) {
                    let i = self.record_submit(m, s, r)?;
                    ids.push(m.jobs[i].id.clone());
                }
                Ok(json!({ "submitted": ids }))
            }
            Plan::Status { job, .. } => {
                let r = out.replies[0].clone().expect_ok("M-JOB-1")?;
                see(m, *job, &r)?;
                Ok(json!({"state": r["state"]}))
            }
            Plan::List { filter } => {
                let r = out.replies[0].clone().expect_ok("M-JOB-1")?;
                observe_list(m, &r, filter.is_none(), false, LIST_DEFAULT_LIMIT)?;
                if let Some(f) = filter {
                    let wanted: Vec<String> = match &f.value {
                        Value::Array(a) => a
                            .iter()
                            .filter_map(|s| s.as_str().map(str::to_string))
                            .collect(),
                        v => v.as_str().map(str::to_string).into_iter().collect(),
                    };
                    let stray: Vec<&Value> = r["jobs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|v| !wanted.iter().any(|w| v["state"] == json!(w)))
                        .collect();
                    if !stray.is_empty() {
                        return Err(fail(
                            "M-JOB-1@list.filter",
                            format!("job.list {} {} returned {stray:?}", f.key, f.value),
                        ));
                    }
                }
                Ok(json!({"count": r["count"]}))
            }
            Plan::Cancel { job, .. } => apply_cancel(m, *job, &out.replies[0], &out.replies[1]),
            Plan::CancelRunning(s, _) => {
                let i = self.record_submit(m, s, &out.replies[0])?;
                if out.replies.len() < 4 {
                    return Ok(Value::Null);
                }
                let r = out.replies[1].clone().expect_ok("M-JOB-1")?;
                see(m, i, &r)?;
                apply_cancel(m, i, &out.replies[2], &out.replies[3])
            }
            Plan::Wait {
                job, stream, mode, ..
            } => {
                let r = out.replies[0].clone().expect_ok("M-JOB-1")?;
                let state = r["state"].as_str().unwrap_or_default().to_string();
                let timed_out = r["timed_out"].as_bool();
                // timed_out is always there, true exactly when the job isn't terminal; with the
                // 600 s default a wait on this test's short jobs never times out.
                if timed_out != Some(!is_terminal(&state))
                    || (*mode == 2 && timed_out != Some(false))
                {
                    return Err(fail(
                        "M-JOB-1@wait",
                        format!(
                            "job.wait (mode {mode}) returned {state} with timed_out {:?}",
                            r.get("timed_out")
                        ),
                    ));
                }
                see(m, *job, &r)?;
                if *stream {
                    check_events(&m.jobs[*job], &out.events, &state)?;
                    if is_terminal(&state) {
                        m.jobs[*job].events_checked = true;
                    }
                }
                Ok(json!({"state": state, "events": out.events.len()}))
            }
            Plan::Edit(e) => {
                let r = out.replies[0].clone();
                if edits {
                    self.apply_edits(app, &[(e.clone(), r.clone())], ctx)?;
                }
                Ok(json!({"ok": r.is_ok(), "code": r.code()}))
            }
            Plan::Invalid(kind) => {
                let (_, _, code) = invalid_request(*kind);
                out.replies[0].clone().expect_err("M-JOB-4@invalid", code)?;
                Ok(json!({ "code": code }))
            }
            Plan::WaitTimeoutS(s) => {
                let i = self.record_submit(m, s, &out.replies[0])?;
                let mut states = Vec::new();
                // A 20×100 ms selftest can't end within timeout_ms 0 or 200: both return at once,
                // not terminal, with timed_out true.
                for (t, reply) in ["0", "200"].iter().zip(&out.replies[1..]) {
                    let r = reply.clone().expect_ok("M-JOB-1")?;
                    see(m, i, &r)?;
                    let state = r["state"].as_str().unwrap_or_default().to_string();
                    if r["timed_out"] != json!(true) || is_terminal(&state) {
                        return Err(fail(
                            "M-JOB-1@wait.timeout_s",
                            format!(
                                "job.wait timeout_ms {t} returned state {state}, timed_out {}",
                                r["timed_out"]
                            ),
                        ));
                    }
                    states.push(state);
                }
                Ok(json!({ "states": states }))
            }
            Plan::Drain => {
                self.drain(app, m)?;
                Ok(json!("drained"))
            }
            Plan::SyncProbe(s) => self.sync_probe(app, m, s),
            Plan::ControlWhileRunning(s) => {
                let i = self.record_submit(m, s, &out.replies[0])?;
                if out.replies.len() < 6 {
                    return Ok(Value::Null);
                }
                let before = out.replies[1].clone().expect_ok("M-JOB-1")?;
                see(m, i, &before)?;
                if before["state"] != "running" {
                    // Never seen running (other work ahead the whole time): no verdict on the
                    // control plane, but the replies are still observed.
                    let after = out.replies[3].clone().expect_ok("M-JOB-1")?;
                    see(m, i, &after)?;
                    apply_cancel(m, i, &out.replies[4], &out.replies[5])?;
                    return Ok(json!({ "verdict": false }));
                }
                let ping = out.replies[2].clone().expect_ok("M-JOB-1@control")?;
                if ping["pong"] != json!(true) {
                    return Err(fail(
                        "M-JOB-1@control",
                        format!("session.ping answered {ping}"),
                    ));
                }
                let after = out.replies[3].clone().expect_ok("M-JOB-1")?;
                see(m, i, &after)?;
                let cancel = out.replies[4].clone().expect_ok("M-JOB-2")?;
                // Seen running before the ping; a ping (or cancel) that waited for the job
                // would come back after it ended, and the next view would be terminal.
                if after["state"] != "running" || cancel["state"] != "running" {
                    return Err(fail(
                        "M-JOB-1@control",
                        format!(
                            "{}: a {LONG_STEPS}×{LONG_STEP_MS} ms selftest seen running, then after session.ping job.status says {} and job.cancel says {}",
                            m.jobs[i].id, after["state"], cancel["state"]
                        ),
                    ));
                }
                apply_cancel(m, i, &out.replies[4], &out.replies[5])?;
                Ok(json!({ "verdict": true }))
            }
            Plan::Nothing => Ok(Value::Null),
        }
    }

    /// Judges a step's scene edits: some serial order of them must explain every reply and the
    /// scene both oracles show; the model takes that order's scene.
    fn apply_edits(
        &self,
        app: &mut App,
        edits: &[(Edit, Reply)],
        ctx: &mut Ctx<Model>,
    ) -> Result<(), Failure> {
        let m = &mut ctx.state;
        let mut candidates: Vec<(Vec<usize>, Scene)> = Vec::new();
        for perm in permutations(edits.len()) {
            let mut sc = m.scene.clone();
            let mut ok = true;
            for &i in &perm {
                let (e, r) = &edits[i];
                let pred = predict(&sc, e);
                if !edit_reply_ok(&pred, r) {
                    ok = false;
                    break;
                }
                if let Ok((next, _)) = pred {
                    sc = next;
                }
            }
            if ok {
                candidates.push((perm, sc));
            }
        }
        if candidates.is_empty() {
            let got: Vec<Value> = edits
                .iter()
                .map(|(e, r)| {
                    json!({"edit": e, "ok": r.is_ok(), "code": r.code(), "result": r.result})
                })
                .collect();
            let id = if edits.len() == 1 {
                "M-JOB-4@reply"
            } else {
                "M-JOB-4@serial-replies"
            };
            return Err(fail(
                id,
                format!("no serial order of the edits explains the replies {got:?}"),
            ));
        }
        m.dirty = true;
        if edits.len() == 1 {
            m.scene = candidates.pop().expect("one candidate").1;
            return Ok(());
        }
        // Several edits: read the scene now and keep the serial order it shows.
        let seen = read_scene(&mut app.obs)?;
        let quiet = self.poll(app, m)?;
        let holder = quiet.then(|| holder_props(m));
        let mut first_err = None;
        for (perm, sc) in &candidates {
            match compare_scene(sc, holder.as_ref(), &seen) {
                Ok(()) => {
                    m.scene = sc.clone();
                    m.dirty = !quiet;
                    return Ok(());
                }
                Err(e) => {
                    first_err.get_or_insert((perm.clone(), e));
                }
            }
        }
        let (perm, (id, msg)) = first_err.expect("a candidate");
        let id = if id.starts_with("M-JOB-2") {
            id
        } else {
            format!("M-JOB-4@serial.{}", id.trim_start_matches("M-JOB-4@"))
        };
        Err(fail(
            id,
            format!(
                "no serial order of {} edits matches the scene; order {perm:?}: {msg}",
                edits.len()
            ),
        ))
    }

    /// [`Op::SyncProbe`]. A failure needs job.status to show the job queued before the probe
    /// was sent and the probe not to see its property; the busy request's length only decides
    /// how often the check has a chance (the probe has to reach the actor while it's busy).
    fn sync_probe(&self, app: &mut App, m: &mut Model, s: &SubmitPlan) -> Result<Value, Failure> {
        let mut busy = app.d.client()?;
        let mut prober = app.d.client()?;
        let key = s.key.clone().unwrap_or_default();
        let (i, state, saw) = std::thread::scope(|sc| -> Result<_, Failure> {
            let h = sc.spawn(move || {
                busy.call(
                    "script.run",
                    json!({"code": "const t0 = Date.now();\nwhile (Date.now() - t0 < 300) {}\nreturn true;", "timeout_ms": 120_000}),
                )
            });
            // Give the busy request a head start to reach the actor (timing only affects
            // whether the check gets a chance, never its verdict).
            std::thread::sleep(std::time::Duration::from_millis(50));
            let (cmd, params) = s.request();
            let r = app.obs.call(&cmd, params)?;
            let i = self.record_submit(m, s, &r)?;
            let st = app
                .obs
                .call("job.status", json!({ "job_id": m.jobs[i].id }))?
                .expect_ok("M-JOB-1")?;
            observe(m, i, &st)?;
            let state = st["state"].as_str().unwrap_or_default().to_string();
            let code = format!("return D.objects.get({HOLDER:?}).keys().includes({key:?});");
            let pr = prober
                .call("script.run", json!({ "code": code, "timeout_ms": 120_000 }))?
                .expect_ok("probe")?;
            h.join()
                .map_err(|_| fail("round", "the busy client thread panicked"))??
                .expect_ok("M-JOB-4")?;
            Ok((i, state, pr["result"].as_bool()))
        })?;
        let id = m.jobs[i].id.clone();
        let r = app
            .obs
            .call(
                "job.wait",
                json!({ "job_id": id, "timeout_ms": DRAIN_WAIT_MS }),
            )?
            .expect_ok("M-JOB-1")?;
        observe(m, i, &r)?;
        if saw != Some(true) {
            if state == "queued" {
                return Err(fail(
                    "M-JOB-1@drain",
                    format!(
                        "{id} was queued when a synchronous probe was sent, yet the probe ran before it (didn't see {key})"
                    ),
                ));
            }
            // Seen running or done before the probe was sent: the probe runs after it.
            return Err(fail(
                "M-JOB-2@scene",
                format!("{id} was {state} before a synchronous probe that didn't see {key}"),
            ));
        }
        m.dirty = true;
        Ok(json!({ "state_before_probe": state }))
    }

    /// One unfiltered job.list on the observer; true when every job is terminal.
    fn poll(&self, app: &mut App, m: &mut Model) -> Result<bool, Failure> {
        let r = app
            .obs
            .call("job.list", json!({ "limit": LIST_ALL }))?
            .expect_ok("M-JOB-1")?;
        observe_list(m, &r, true, true, LIST_ALL)?;
        Ok(m.jobs.iter().all(|j| is_terminal(j.last())))
    }

    /// After every step: observe every job; at quiet, judge.
    fn settle(&self, app: &mut App, m: &mut Model) -> Result<(), Failure> {
        if self.poll(app, m)? {
            self.judge(app, m)?;
        }
        Ok(())
    }

    /// At quiet: outcomes (M-JOB-2), start order (M-JOB-1), every job's events (M-JOB-1/3) and
    /// the scene with J0's job properties (M-JOB-2, M-JOB-4).
    fn judge(&self, app: &mut App, m: &mut Model) -> Result<(), Failure> {
        for idx in 0..m.jobs.len() {
            let j = &m.jobs[idx];
            if !is_terminal(j.last()) {
                return Err(fail(
                    "M-JOB-1@terminal",
                    format!("{} is {} at quiet", j.id, j.last()),
                ));
            }
            if j.judged {
                continue;
            }
            if !j.events_checked {
                let id = j.id.clone();
                app.obs.progress.clear();
                let r = app
                    .obs
                    .call("job.wait", json!({"job_id": id, "stream_progress": true}))?
                    .expect_ok("M-JOB-1")?;
                let events = std::mem::take(&mut app.obs.progress);
                observe(m, idx, &r)?;
                let final_state = m.jobs[idx].last().to_string();
                check_events(&m.jobs[idx], &events, &final_state)?;
                m.jobs[idx].events_checked = true;
            }
            let j = &m.jobs[idx];
            let ok = allowed(j);
            if !ok.contains(&j.last()) {
                return Err(fail(
                    "M-JOB-2@outcome",
                    format!(
                        "{} ({:?}, cancel {:?}) ended {}, allowed {ok:?}",
                        j.id,
                        j.spec,
                        j.cancel,
                        j.last()
                    ),
                ));
            }
            if j.last() == "failed" && j.error_code.as_deref() != Some("SCRIPT_ERROR") {
                return Err(fail(
                    "M-JOB-2@outcome",
                    format!(
                        "{} failed with {:?}, expected SCRIPT_ERROR",
                        j.id, j.error_code
                    ),
                ));
            }
            let j = &mut m.jobs[idx];
            j.judged = true;
            if j.key.is_some() {
                m.dirty = true;
            }
        }
        for snap in std::mem::take(&mut m.snapshots) {
            for &x in &snap {
                for &y in &snap {
                    let (a, b) = (&m.jobs[x], &m.jobs[y]);
                    if let (true, Some(sa), Some(sb)) = (a.seq < b.seq, a.started_at, b.started_at)
                        && sa > sb
                    {
                        return Err(fail(
                            "M-JOB-1@fifo-order",
                            format!(
                                "{} and {} were queued together in that order but the second started first ({sb} < {sa})",
                                a.id, b.id
                            ),
                        ));
                    }
                }
            }
        }
        if m.dirty {
            let seen = read_scene(&mut app.obs)?;
            compare_scene(&m.scene, Some(&holder_props(m)), &seen)
                .map_err(|(id, msg)| fail(id, msg))?;
            m.dirty = false;
        }
        Ok(())
    }

    /// Waits for every job to end, then judges at quiet.
    fn drain(&self, app: &mut App, m: &mut Model) -> Result<(), Failure> {
        for idx in 0..m.jobs.len() {
            if is_terminal(m.jobs[idx].last()) {
                continue;
            }
            let id = m.jobs[idx].id.clone();
            let r = app
                .obs
                .call(
                    "job.wait",
                    json!({"job_id": id, "timeout_ms": DRAIN_WAIT_MS}),
                )?
                .expect_ok("M-JOB-1")?;
            observe(m, idx, &r)?;
        }
        if !self.poll(app, m)? {
            let open: Vec<String> = m
                .jobs
                .iter()
                .filter(|j| !is_terminal(j.last()))
                .map(|j| format!("{} {}", j.id, j.last()))
                .collect();
            return Err(fail(
                "M-JOB-1@terminal",
                format!("jobs still open after waiting: {open:?}"),
            ));
        }
        self.judge(app, m)
    }
}

impl AppTest for Jobs {
    type App = App;
    type Action = Op;
    type Reply = Value;
    type State = Model;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "jobs".into(),
            description: Some(
                "Background jobs and concurrent clients on one GPU-free daemon (M-JOB-1..4)".into(),
            ),
            max_steps: Some(30),
            bug: Some(PLANT.into()),
            concurrency: Some(3),
            ..Default::default()
        }
    }

    fn open(&self, ctx: &mut Ctx<Model>) -> Result<App, Failure> {
        let d = Daemon::start(&ctx.host, DaemonOpts::direct("jobs"))?;
        let mut obs = d.client()?;
        let clients = (0..CLIENTS)
            .map(|_| d.client())
            .collect::<Result<Vec<_>, _>>()?;
        obs.ok("session.reset", json!({}))?;
        obs.ok(
            "script.run",
            json!({"code": format!("C.scene.collection.objects.link(D.objects.new({HOLDER:?}, null))")}),
        )?;
        let inspect = obs.ok("scene.inspect", json!({"detail": true}))?;
        let m = &mut ctx.state;
        m.scene
            .objects
            .insert(HOLDER.into(), Obj::new("EMPTY", None));
        m.scene.materials = inspect["materials"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        let mut app = App { d, obs, clients };
        let seen = read_scene(&mut app.obs)?;
        compare_scene(&ctx.state.scene, Some(&BTreeMap::new()), &seen)
            .map_err(|(id, msg)| fail(id, msg))?;
        Ok(app)
    }

    fn choices(&self, _app: &App, ctx: &Ctx<Model>) -> Vec<Choice<Op>> {
        let n = ctx.state.jobs.len();
        let mut out = vec![
            Choice::generated(
                "submit",
                op(
                    "Submit",
                    vec![
                        ("client", client_gen()),
                        ("spec", spec_gen()),
                        ("named", g::boolean()),
                    ],
                ),
            )
            .weight(24),
            Choice::generated(
                "burst",
                op(
                    "Burst",
                    vec![
                        ("client", client_gen()),
                        ("jobs", g::array(spec_gen()).min_len(2).max_len(4)),
                    ],
                ),
            )
            .weight(12),
            Choice::generated(
                "edit",
                op("Edit", vec![("client", client_gen()), ("edit", edit_gen())]),
            )
            .weight(20),
            Choice::generated(
                "list",
                op(
                    "List",
                    vec![(
                        "filter",
                        g::option(g::object([
                            ("key", g::element(["state"])),
                            (
                                "value",
                                g::one_of([
                                    g::element(STATES),
                                    g::array(g::element(STATES)).min_len(1).max_len(2),
                                ]),
                            ),
                        ])),
                    )],
                ),
            )
            .weight(8),
            Choice::generated(
                "invalid",
                op(
                    "Invalid",
                    vec![("client", client_gen()), ("kind", g::int(0, 4))],
                ),
            )
            .weight(8),
            Choice::exact(Op::Drain).weight(3),
            Choice::generated(
                "cancel_running",
                op(
                    "CancelRunning",
                    vec![
                        ("client", client_gen()),
                        ("steps", g::int(3, 8)),
                        ("step_ms", g::int(20, 60)),
                        ("at", g::int(0, 6)),
                    ],
                ),
            )
            .weight(6),
        ];
        out.push(Choice::exact(Op::SyncProbe));
        out.push(Choice::generated(
            "control_while_running",
            op("ControlWhileRunning", vec![("client", client_gen())]),
        ));
        // Each one queues 2 s of selftest: keep it rare.
        out.push(
            Choice::generated(
                "wait_timeout_s",
                op("WaitTimeoutS", vec![("client", client_gen())]),
            )
            .weight(2),
        );
        if n > 0 {
            out.extend([
                Choice::generated("status", op("Status", vec![("job", job_gen(n))])).weight(12),
                Choice::generated(
                    "cancel",
                    op(
                        "Cancel",
                        vec![("client", client_gen()), ("job", job_gen(n))],
                    ),
                )
                .weight(16),
                Choice::generated(
                    "wait",
                    op(
                        "Wait",
                        vec![
                            ("client", client_gen()),
                            ("job", job_gen(n)),
                            ("stream", g::boolean()),
                            ("mode", g::int(0, 2)),
                        ],
                    ),
                )
                .weight(12),
            ]);
        }
        out
    }

    fn act(&self, app: &mut App, action: Op, ctx: &mut Ctx<Model>) -> Result<Value, Failure> {
        let plan = self.plan(&action, &mut 0, ctx);
        let out = execute(&mut app.clients[client_of(&action)], &plan)?;
        let r = self.apply(app, &plan, out, true, ctx)?;
        self.settle(app, &mut ctx.state)?;
        Ok(r)
    }

    /// The step's i-th action runs on client i (whatever client it names), each on its own
    /// thread; the step's edits are judged together.
    fn round(
        &self,
        app: &mut App,
        actions: Vec<Op>,
        ctx: &mut Ctx<Model>,
    ) -> Result<Vec<Value>, Failure> {
        if actions.len() > CLIENTS {
            return Err(fail(
                "round",
                format!("{} actions for {CLIENTS} clients", actions.len()),
            ));
        }
        let mut pending = 0;
        let plans: Vec<Plan> = actions
            .iter()
            .map(|a| self.plan(a, &mut pending, ctx))
            .collect();
        let outs: Vec<Result<Out, Failure>> = std::thread::scope(|s| {
            let handles: Vec<_> = app
                .clients
                .iter_mut()
                .zip(&plans)
                .map(|(c, p)| s.spawn(move || execute(c, p)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(fail("round", "a client thread panicked")))
                })
                .collect()
        });
        let mut outs: Vec<Option<Out>> = outs
            .into_iter()
            .map(|o| o.map(Some))
            .collect::<Result<_, _>>()?;
        // Submissions first, so every job another action of the step saw is known; Drain
        // (which judges the scene) after the step's edits are in the model.
        let mut idx: Vec<usize> = (0..plans.len()).collect();
        idx.sort_by_key(|&i| match plans[i] {
            Plan::Submit(_)
            | Plan::WaitTimeoutS(_)
            | Plan::CancelRunning(..)
            | Plan::ControlWhileRunning(_) => 0,
            Plan::Drain | Plan::SyncProbe(_) => 2,
            _ => 1,
        });
        let mut replies = vec![Value::Null; plans.len()];
        let mut edits = Vec::new();
        ctx.state.deferred = Some(Vec::new());
        for &i in &idx {
            let out = outs[i].take().expect("one reply set per action");
            match &plans[i] {
                Plan::Drain | Plan::SyncProbe(_) => continue,
                Plan::Edit(e) => edits.push((e.clone(), out.replies[0].clone())),
                _ => {}
            }
            replies[i] = self.apply(app, &plans[i], out, false, ctx)?;
        }
        flush(&mut ctx.state)?;
        if !edits.is_empty() {
            self.apply_edits(app, &edits, ctx)?;
        }
        for &i in &idx {
            if matches!(plans[i], Plan::Drain | Plan::SyncProbe(_)) {
                replies[i] = self.apply(app, &plans[i], Out::default(), false, ctx)?;
            }
        }
        self.settle(app, &mut ctx.state)?;
        Ok(replies)
    }

    fn daemons<'a>(&self, app: &'a mut App) -> Vec<&'a mut Daemon> {
        vec![&mut app.d]
    }

    fn finish(&self, app: &mut App, ctx: &mut Ctx<Model>) -> Result<(), Failure> {
        self.drain(app, &mut ctx.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permutations_cover_every_order() {
        let p = permutations(3);
        assert_eq!(p.len(), 6);
        let set: std::collections::BTreeSet<_> = p.into_iter().collect();
        assert_eq!(set.len(), 6);
    }
}
