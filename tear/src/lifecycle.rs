//! `lifecycle` (GPU-free): M-LIFE-1..4 from tear/PROPERTIES.md, on a supervised session and the
//! real `ba` CLI pointed at the trial's runtime dir.
//!
//! The main session is started through `ba_supervisor::SessionManager` with idle shutdown off.
//! Actions edit its scene (raw socket or `ba`), save snapshots (through the supervisor, which
//! tracks them, or through `ba`), SIGKILL the daemon by its exact PID and let the supervisor (or
//! the next `ba` command) bring it back, stop it every documented way (`session.shutdown` over the
//! socket or `ba`, `ba daemon stop --session`, `SessionManager::stop`, `ba daemon restart`) and
//! start it again (the next `ba` command, `ba daemon start`, `SessionManager::call`). Idle
//! shutdown runs on throwaway supervised daemons started with a short `--idle-shutdown`.
//!
//! The model is the scene a freshly booted daemon has (recorded at open through the bpy probe,
//! `scene.inspect` and `session.info`: every daemon boots the same factory scene) plus the objects
//! the trial created ([`crate::model::Scene`]), and the last snapshot saved since the session's
//! last stop.
//!
//! - **M-LIFE-1** after SIGKILL and the recovery by the next command (`SessionManager::call` or
//!   `ba`, both report `_recovered` and `_recovery.restored_snapshot`) the scene is the last
//!   snapshot's (saved through either front door), or the fresh scene when none was saved since
//!   the last stop. A mutating `ba` command sent right after the SIGKILL either succeeds on the
//!   recovered session or, when the dying daemon dropped it, fails with `CONNECTION_ERROR` and
//!   `details.retried: false` without running; the next command then recovers.
//! - **M-LIFE-2** a daemon with `--idle-shutdown N` stays up while a job is queued or running and
//!   while a request is in flight; it exits within a generous bound once no work is left, even
//!   while a client holds an idle connection open and even while `ba daemon status` polls it
//!   (neither is work, so monitoring cannot keep a session and its VRAM alive), and its socket is
//!   gone. It is never gone before N seconds of quiet, and `idle_seconds` grows with that quiet.
//! - **M-LIFE-3** after a stop the daemon process has exited and the session's socket, lock and
//!   every `<scratch>/<session>-*` snapshot dir are gone, the record too when the
//!   supervisor stopped it, and `ba daemon status` / `ba daemon list` report it not running.
//!   (`session.shutdown` documents the snapshots and socket; the record belongs to the supervisor,
//!   so after a socket-level shutdown the check is that the registry reports it not running.)
//! - **M-LIFE-4** the next command (or `ba daemon start`) starts a fresh session: a new PID that
//!   answers, the fresh scene, no snapshots, no file, not dirty, and `ba daemon status/list`
//!   report it running with the life lock holder's PID.
//! - **M-LIFE-5** after every step, a daemon of the session runs exactly when the model says it
//!   is up, and running means its life lock is held (`ba_supervisor::probe`).
//! - **M-LIFE-6** nothing is replaced or deleted under a held lock: the daemon the trial knows still
//!   holds it, and the last snapshot it saved is still there. A daemon whose lock file was removed
//!   exits without deleting anything, and the next command recovers as after a crash (M-LIFE-1);
//!   after its whole runtime folder (snapshots included) was removed, the next command starts a
//!   fresh session.
//! - **M-LIFE-7** a socket file removed under a live daemon is bound again by that daemon.
//!
//! Timing: idle checks wait explicit durations of N plus a margin and only assert the documented
//! direction ("still up while a client/job holds it", "gone eventually"); the one lower-bound
//! check ("not gone before N seconds of quiet") only judges when the host measured less than N
//! seconds since the last request, so a stalled host can't fail it.

use crate::harness::daemon::{SIGKILL, bin_tool, endpoint_present, process_alive};
use crate::harness::probe::probe;
use crate::harness::{AppTest, Choice, Client, Ctx, Daemon, DaemonOpts, test};
use crate::model::{self, MeshCounts, Obj, Scene, Source};
use ba_supervisor::probe as probe_lock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tear_host::{ErasedTest, Failure, TestInfo, g};

/// Names the trial gives its objects (never the factory scene's).
const NAMES: [&str; 3] = ["LcA", "LcB", "LcC"];
/// The factory scene's collection; the trial's objects are linked there.
const COLLECTION: &str = "Collection";
/// `--idle-shutdown` for the idle daemons, in seconds.
const IDLE_SECS: u64 = 3;
/// How long a process may take to exit after a stop or an idle timeout (generous: loaded host).
const EXIT_GRACE: Duration = Duration::from_secs(60);

pub fn tests() -> Vec<Box<dyn ErasedTest>> {
    vec![test(Lifecycle)]
}

struct Lifecycle;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum StopHow {
    /// `session.shutdown` over the raw socket.
    Shutdown,
    /// `ba session.shutdown`.
    CliShutdown,
    /// `ba daemon stop --session <name>`.
    CliStop,
    /// `SessionManager::stop`.
    Manager,
    /// `ba daemon restart --session <name>` (a stop then a start).
    CliRestart,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum StartHow {
    /// Any `ba` command auto-starts the session (`ba scene.inspect`).
    CliCommand,
    /// `ba daemon start --session <name>`.
    CliDaemonStart,
    /// `SessionManager::call` (auto-start through the supervisor).
    Supervisor,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum IdleMode {
    /// An open but silent client connection does not hold the daemon.
    Client,
    /// `ba daemon status` polling (its `session.ping` probe) does not hold it either.
    Monitor,
    /// A running background job holds the daemon.
    Job,
    /// Nothing holds it.
    Quiet,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Op {
    Create {
        name: String,
        cube: bool,
        loc: [i64; 3],
        cli: bool,
    },
    Move {
        name: String,
        loc: [i64; 3],
    },
    Delete {
        name: String,
    },
    /// snapshot.save through the supervisor or `ba` (cli).
    Save {
        cli: bool,
    },
    /// SIGKILL the daemon, then recover through the supervisor or the next `ba` command, once
    /// the kernel released its life lock (every thread of the killed process is gone), or
    /// (hurry) right away, while the dying daemon may still hold its lock and listener.
    Crash {
        cli: bool,
        hurry: bool,
    },
    /// SIGKILL the daemon and, without waiting, `ba script.run` creating an empty (a mutating
    /// command the dying daemon may accept and drop). busy: first park the actor in a 5 s script.run, start `ba`,
    /// and kill about a second later, so the daemon has most likely read the request but not run
    /// it (the documented CONNECTION_ERROR, details.retried=false path).
    CrashMutate {
        name: String,
        loc: [i64; 3],
        busy: bool,
    },
    Stop {
        how: StopHow,
    },
    Start {
        how: StartHow,
    },
    Idle {
        mode: IdleMode,
    },
    /// Remove one of the live session's files from under its daemon.
    RemoveFile {
        what: Removed,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Removed {
    /// The session's socket file. Unix only: a Windows AF_UNIX socket file is held open by the
    /// system while bound, so it cannot be removed from under the daemon (M-LIFE-7 is a Unix
    /// property).
    Socket,
    /// The session's life lock file.
    Lock,
    /// The whole runtime folder, its scratch folder (snapshots) included.
    Root,
}

#[cfg(unix)]
const REMOVABLE: [&str; 3] = ["Socket", "Lock", "Root"];
/// Windows cannot remove a bound AF_UNIX socket file and so cannot remove a runtime folder that
/// contains one while its daemon runs; only the life lock file can be removed under it.
#[cfg(not(unix))]
const REMOVABLE: [&str; 1] = ["Lock"];

#[derive(Clone, Debug, Serialize)]
pub struct Snap {
    pub scene: Scene,
    pub path: String,
    /// The daemon that saved it.
    pub pid: u32,
}

#[derive(Debug, Default, Serialize)]
pub struct Model {
    /// The trial's objects on top of the fresh scene.
    pub scene: Scene,
    pub last_snapshot: Option<Snap>,
    pub up: bool,
}

/// An idle daemon whose idle shutdown is still to come when its Idle step ends.
///
/// Idle(Job) proves a job holds a daemon past its idle limit N: the job must still run when it is
/// checked, N + 1 s after it was submitted, so it runs longer than that, and the idle shutdown
/// comes N s after it ends. Waiting for that too would make one act last at least boot + 2N + 1 s
/// (about 9.3 s with N = 3 on an idle host) against tear's 10 s per-call budget, so the act ends
/// after the hold check. Every later act starts by checking, without waiting, the pending daemons
/// that have shut down meanwhile (M-LIFE-2@fire, @socket, @status); Finish waits for the rest, up
/// to the same deadline.
struct PendingIdle {
    d: Daemon,
    pid: u32,
    note: &'static str,
    deadline: Instant,
}

/// The fresh daemon's scene and info, recorded at open.
struct Base {
    probe: Value,
    inspect: Value,
    info: Value,
}

pub struct App {
    d: Daemon,
    up: bool,
    base: Base,
    /// Idle daemons that already exited; Finish stops and leak-checks them.
    retired: Vec<Daemon>,
    /// Idle daemons a job held: their idle shutdown is checked at Finish (see [`PendingIdle`]).
    pending_idle: Vec<PendingIdle>,
    idle_count: u32,
    seed: u64,
    /// PIDs the trial SIGKILLed (for the leak report).
    killed: Vec<u32>,
}

fn loc(l: [i64; 3]) -> [f64; 3] {
    [l[0] as f64 / 10.0, l[1] as f64 / 10.0, l[2] as f64 / 10.0]
}

fn harness_fail(msg: impl Into<String>) -> Failure {
    Failure::assert("harness", msg)
}

/// Runs the real `ba` with the trial's runtime dir, config and XDG dirs; returns the exit code and
/// the JSON it printed (stdout, or stderr when stdout is empty).
fn ba(d: &Daemon, args: &[&str]) -> Result<(i32, Value), Failure> {
    let out = ba_command(d, args)?
        .output()
        .map_err(|e| harness_fail(format!("run ba: {e}")))?;
    Ok(ba_result(&out))
}

fn ba_result(out: &std::process::Output) -> (i32, Value) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let text = if stdout.trim().is_empty() {
        String::from_utf8_lossy(&out.stderr).to_string()
    } else {
        stdout.to_string()
    };
    let v = serde_json::from_str(text.trim()).unwrap_or(Value::String(text));
    (out.status.code().unwrap_or(-1), v)
}

fn ba_command(d: &Daemon, args: &[&str]) -> Result<Command, Failure> {
    let bin = bin_tool("ba")?;
    let dir = d.dir();
    let xdg = dir.join("xdg");
    let rt = dir.join("rt");
    let mut cmd = Command::new(&bin);
    cmd.arg("--runtime-dir")
        .arg(&rt)
        .arg("--session")
        .arg(d.session())
        .args(args)
        .env("BAKU_RUNTIME_DIR", &rt)
        .env("BAKU_CONFIG", dir.join("config.json"))
        .env("BAKU_DAEMON_BIN", bin_tool("ba-daemon")?)
        .env("BAKU_GPU", "0")
        .env("BAKU_IDLE_SHUTDOWN_SECS", "0")
        .env("BAKU_CACHE_DIR", xdg.join("cache"))
        .env("XDG_CONFIG_HOME", xdg.join("config"))
        .env("XDG_DATA_HOME", xdg.join("data"))
        .env("XDG_STATE_HOME", xdg.join("state"))
        .env("XDG_RUNTIME_DIR", xdg.join("run"))
        .env("XDG_CACHE_HOME", xdg.join("cache"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    cmd.env("BAKU_STATE_DIR", xdg.join("state"))
        .env("APPDATA", xdg.join("config"))
        .env("LOCALAPPDATA", xdg.join("state"));
    Ok(cmd)
}

/// `ba ...` that must exit 0; `prop@ba <first arg>` otherwise.
fn ba_ok(d: &Daemon, prop: &str, args: &[&str]) -> Result<Value, Failure> {
    let (code, v) = ba(d, args)?;
    if code != 0 {
        let log = std::fs::read_to_string(d.log_path()).unwrap_or_default();
        let tail: String = log
            .chars()
            .rev()
            .take(1500)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(Failure::assert(
            format!("{prop}@ba {}", args.first().copied().unwrap_or("")),
            format!(
                "ba {} exited {code}: {v}; session log tail: {tail}",
                args.join(" ")
            ),
        ));
    }
    Ok(v)
}

fn sup_call(d: &Daemon, prop: &str, cmd: &str, params: Value) -> Result<Value, Failure> {
    let m = d
        .manager()
        .ok_or_else(|| harness_fail("the main daemon isn't supervised"))?;
    m.call(d.session(), cmd, params).map_err(|e| {
        Failure::assert(
            format!("{prop}@{cmd}"),
            format!("SessionManager::call: {e}"),
        )
    })
}

/// True when someone holds a lock on the file at `path`.
fn lock_held(path: &Path) -> bool {
    probe_lock(path).is_alive()
}

/// Every `<scratch>/<session>-<pid>` snapshot dir of the daemon's session.
fn scratch_dirs(d: &Daemon) -> Vec<PathBuf> {
    let prefix = format!("{}-", d.session());
    std::fs::read_dir(d.scratch())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.strip_prefix(&prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|e| e.path())
        .collect()
}

/// The scene as the probe and as scene.inspect + scene.object_inspect see it.
fn observe(c: &mut Client) -> Result<(Value, Value), Failure> {
    let p = model::probe_view(&probe(c)?);
    let insp = c.ok("scene.inspect", json!({"detail": true}))?;
    let mut details = BTreeMap::new();
    for row in insp["objects"].as_array().into_iter().flatten() {
        let name = row["name"].as_str().unwrap_or_default().to_string();
        let d = c.ok("scene.object_inspect", json!({ "name": name }))?;
        details.insert(name, d);
    }
    Ok((p, model::inspect_view(&insp, &details)))
}

/// The fresh scene's view with the model's objects added.
fn expected(base: &Value, scene: &Scene, src: Source) -> Value {
    let mut v = base.clone();
    let m = scene.view(src);
    if let (Some(o), Some(add)) = (v["objects"].as_object_mut(), m["objects"].as_object()) {
        for (k, x) in add {
            o.insert(k.clone(), x.clone());
        }
    }
    v
}

/// The live scene equals the fresh scene plus `scene`, through both oracles; `prop@<field>`.
/// A scene restored from a snapshot keeps the fresh scene's zero-user data-blocks ("Dots Stroke").
fn compare_scene(prop: &str, base: &Base, scene: &Scene, c: &mut Client) -> Result<(), Failure> {
    let (p, i) = observe(c)?;
    for (src, mut obs, b) in [
        (Source::Probe, p, &base.probe),
        (Source::Inspect, i, &base.inspect),
    ] {
        let exp = expected(b, scene, src);
        model::align_rotations(&exp, &mut obs);
        if let Err(m) = model::compare(&exp, &obs) {
            return Err(Failure::assert(
                format!("{prop}@{}", m.field),
                format!("{} ({src:?} view)", m.message()),
            ));
        }
    }
    Ok(())
}

/// The session.info fields a fresh session must share with the one recorded at open.
const FRESH_INFO: [&str; 4] = ["filepath", "dirty", "snapshots_count", "current_snapshot"];

/// Waits until `pid` no longer holds `d`'s life lock (the daemon it was is fully gone).
fn wait_gone(d: &Daemon, pid: u32, extra: Duration) -> bool {
    wait_gone_until(d, pid, Instant::now() + EXIT_GRACE + extra)
}

/// [`wait_gone`] up to `deadline`.
fn wait_gone_until(d: &Daemon, pid: u32, deadline: Instant) -> bool {
    loop {
        if d.holder() != Some(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits until `pid` no longer holds `d`'s life lock, running `each` between polls (what the
/// trial keeps doing meanwhile). Returns how long it took, or `None` while it still holds it.
fn wait_gone_while(
    d: &Daemon,
    pid: u32,
    bound: Duration,
    mut each: impl FnMut(&Daemon) -> Result<(), Failure>,
) -> Result<Option<Duration>, Failure> {
    let started = Instant::now();
    while started.elapsed() < bound {
        each(d)?;
        if d.holder() != Some(pid) {
            return Ok(Some(started.elapsed()));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(None)
}

/// `script.run` params creating `name` (an empty, or a cube mesh of its own) at `l` in
/// [`COLLECTION`].
fn create_params(name: &str, cube: bool, l: [i64; 3]) -> Value {
    let data = if cube {
        format!(
            "const me = D.meshes.new({name:?})\n\
             me.from_pydata([[-1,-1,-1],[1,-1,-1],[1,1,-1],[-1,1,-1],[-1,-1,1],[1,-1,1],[1,1,1],[-1,1,1]], [], \
             [[0,1,2,3],[4,7,6,5],[0,4,5,1],[1,5,6,2],[2,6,7,3],[3,7,4,0]])\n"
        )
    } else {
        "const me = null\n".to_string()
    };
    let [x, y, z] = loc(l);
    json!({"code": format!(
        "{data}const ob = D.objects.new({name:?}, me)\n\
         D.collections.get({COLLECTION:?}).objects.link(ob)\n\
         ob.location = [{x}, {y}, {z}]\n\
         return ob.name"
    )})
}

/// Adds what [`create_params`]'s script made to the model.
fn model_create(s: &mut Scene, name: &str, cube: bool, l: [i64; 3]) {
    let mut o = if cube {
        let data = s.new_data(Some(MeshCounts {
            v: 8,
            e: 12,
            f: 6,
            l: 24,
        }));
        Obj::new("MESH", Some(data))
    } else {
        Obj::new("EMPTY", None)
    };
    o.location = loc(l);
    o.collections = [COLLECTION.to_string()].into();
    s.objects.insert(name.to_string(), o);
}

/// The first result after a crash reports the recovery and the model's last snapshot (or none).
fn check_recovery(r: &Value, ctx: &Ctx<Model>) -> Result<(), Failure> {
    if r["_recovered"] != json!(true) {
        return Err(Failure::assert(
            "M-LIFE-1@recovered",
            format!("the first result after the crash didn't report a recovery: {r}"),
        ));
    }
    let want = ctx.state.last_snapshot.as_ref().map(|s| s.path.as_str());
    let rec = &r["_recovery"];
    if rec["restored_snapshot"].as_str() != want || !rec["restore_error"].is_null() {
        return Err(Failure::mismatch("M-LIFE-1@restored_snapshot", want, rec));
    }
    Ok(())
}

/// A recovery leaves the last snapshot's scene, or the fresh one.
fn restore_model(ctx: &mut Ctx<Model>) {
    let st = &mut ctx.state;
    st.scene = st
        .last_snapshot
        .as_ref()
        .map(|s| s.scene.clone())
        .unwrap_or_default();
}

impl App {
    fn client(&mut self) -> Result<Client, Failure> {
        self.d.refresh();
        self.d.client()
    }

    /// `ba daemon status` for the main session.
    fn status(&self, prop: &str) -> Result<Value, Failure> {
        ba_ok(&self.d, prop, &["daemon", "status"])
    }

    /// The main session's row in `ba daemon list`.
    fn listed(&self, prop: &str) -> Result<Option<Value>, Failure> {
        let v = ba_ok(&self.d, prop, &["daemon", "list"])?;
        Ok(v["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["session_id"].as_str() == Some(self.d.session()))
            .cloned())
    }

    /// M-LIFE-3 after a stop of the daemon that had `pid`: exited, socket, scratch dirs, lock gone;
    /// the record gone when the supervisor stopped it; the registry says not running.
    fn check_stopped(&mut self, pid: u32, record_too: bool) -> Result<(), Failure> {
        if !wait_gone(&self.d, pid, Duration::ZERO) {
            return Err(Failure::assert(
                "M-LIFE-3@process",
                format!("pid {pid} still holds the session {EXIT_GRACE:?} after the stop"),
            ));
        }
        let m = self.d.manager().expect("supervised");
        let session = self.d.session().to_string();
        let socket = m
            .socket_path(&session)
            .map_err(|e| harness_fail(e.to_string()))?;
        if endpoint_present(&socket) {
            return Err(Failure::assert(
                "M-LIFE-3@socket",
                format!("{} survives the stop", socket.display()),
            ));
        }
        let dirs = scratch_dirs(&self.d);
        if !dirs.is_empty() {
            return Err(Failure::assert(
                "M-LIFE-3@shm",
                format!(
                    "snapshot dirs survive the stop: {dirs:?} (pids so far {:?})",
                    self.d.pids()
                ),
            ));
        }
        let lock = m
            .lock_path(&session)
            .map_err(|e| harness_fail(e.to_string()))?;
        if lock_held(&lock) || lock_held(self.d.life_lock()) {
            return Err(Failure::assert(
                "M-LIFE-3@lock",
                format!("{} is still locked", lock.display()),
            ));
        }
        let record = m
            .record_path(&session)
            .map_err(|e| harness_fail(e.to_string()))?;
        if record_too && record.exists() {
            return Err(Failure::assert(
                "M-LIFE-3@record",
                format!("{} survives the stop", record.display()),
            ));
        }
        let st = self.status("M-LIFE-3")?;
        if st["running"] != json!(false) || st["status"] == json!("running") {
            return Err(Failure::assert(
                "M-LIFE-3@status",
                format!("ba daemon status after the stop: {st}"),
            ));
        }
        if let Some(row) = self.listed("M-LIFE-3")?
            && row["running"] != json!(false)
        {
            return Err(Failure::assert(
                "M-LIFE-3@list",
                format!("ba daemon list after the stop: {row}"),
            ));
        }
        Ok(())
    }

    /// M-LIFE-4 once a new daemon should be up: a new PID that answers, the registry agrees, and
    /// the session is fresh.
    fn check_fresh(&mut self, old_pids: &[u32], ctx: &Ctx<Model>) -> Result<(), Failure> {
        self.d.refresh();
        let pid = self.d.pid();
        if old_pids.contains(&pid) || self.d.holder() != Some(pid) {
            return Err(Failure::assert(
                "M-LIFE-4@pid",
                format!("expected a new live daemon, record says pid {pid} (old {old_pids:?})"),
            ));
        }
        self.d.ping().map_err(|e| Failure {
            name: Some("M-LIFE-4@ping".into()),
            ..e
        })?;
        let st = self.status("M-LIFE-4")?;
        if st["running"] != json!(true)
            || st["healthy"] != json!(true)
            || st["pid"].as_u64() != Some(u64::from(pid))
        {
            return Err(Failure::assert(
                "M-LIFE-4@status",
                format!("ba daemon status: {st} (record pid {pid})"),
            ));
        }
        match self.listed("M-LIFE-4")? {
            Some(row) if row["running"] == json!(true) => {}
            other => {
                return Err(Failure::assert(
                    "M-LIFE-4@list",
                    format!("ba daemon list row: {other:?}"),
                ));
            }
        }
        let mut c = self.client()?;
        if ctx.bug("life4-leak-state") {
            // Planted: the "new" session still carries an object (state leaking across a stop).
            c.ok("script.run", create_params("LcLeak", false, [0; 3]))?;
        }
        let info = c.ok("session.info", json!({}))?;
        for k in FRESH_INFO {
            if info[k] != self.base.info[k] {
                return Err(Failure::mismatch(
                    format!("M-LIFE-4@info.{k}"),
                    &self.base.info[k],
                    &info[k],
                ));
            }
        }
        compare_scene("M-LIFE-4", &self.base, &Scene::default(), &mut c)?;
        Ok(())
    }
}

impl Lifecycle {
    fn create(
        &self,
        app: &mut App,
        name: &str,
        cube: bool,
        l: [i64; 3],
        cli: bool,
        ctx: &mut Ctx<Model>,
    ) -> Result<Value, Failure> {
        let params = create_params(name, cube, l);
        let r = if cli {
            ba_ok(
                &app.d,
                "unexpected-error",
                &["script.run", "--json", &params.to_string()],
            )?
        } else {
            app.client()?.ok("script.run", params)?
        };
        model_create(&mut ctx.state.scene, name, cube, l);
        Ok(r)
    }

    /// SIGKILLs the main daemon by its exact PID; returns the PID.
    fn kill(&self, app: &mut App) -> Result<u32, Failure> {
        app.d.refresh();
        let old = app.d.pid();
        if !app.d.signal(SIGKILL) {
            return Err(harness_fail(format!("couldn't SIGKILL pid {old}")));
        }
        app.killed.push(old);
        Ok(old)
    }

    fn crash(
        &self,
        app: &mut App,
        cli: bool,
        hurry: bool,
        ctx: &mut Ctx<Model>,
    ) -> Result<Value, Failure> {
        let old = self.kill(app)?;
        if !hurry && !wait_gone(&app.d, old, Duration::ZERO) {
            return Err(harness_fail(format!("pid {old} survives SIGKILL")));
        }
        let reply = if cli {
            ba_ok(&app.d, "M-LIFE-1", &["session.info"])?
        } else {
            sup_call(&app.d, "M-LIFE-1", "session.info", json!({}))?
        };
        check_recovery(&reply, ctx)?;
        restore_model(ctx);
        self.after_recovery(app, old, ctx)?;
        Ok(reply)
    }

    fn crash_mutate(
        &self,
        app: &mut App,
        name: &str,
        l: [i64; 3],
        busy: bool,
        ctx: &mut Ctx<Model>,
    ) -> Result<Value, Failure> {
        let params = create_params(name, false, l).to_string();
        let args = ["script.run", "--json", params.as_str()];
        let (old, (code, v)) = if busy {
            let mut c = app.client()?;
            let sleeper = std::thread::spawn(move || {
                // Its connection dies with the daemon; the error is expected.
                let _ = c.call(
                    "script.run",
                    json!({"code": "const t0 = Date.now();\nwhile (Date.now() - t0 < 5000) {}\nreturn true;", "timeout_ms": 120_000}),
                );
            });
            std::thread::sleep(Duration::from_millis(300));
            let child = ba_command(&app.d, &args)?
                .spawn()
                .map_err(|e| harness_fail(format!("run ba: {e}")))?;
            std::thread::sleep(Duration::from_secs(1));
            let old = self.kill(app)?;
            let out = child
                .wait_with_output()
                .map_err(|e| harness_fail(format!("wait for ba: {e}")))?;
            let _ = sleeper.join();
            (old, ba_result(&out))
        } else {
            let old = self.kill(app)?;
            (old, ba(&app.d, &args)?)
        };
        let reply = if code == 0 {
            // It ran on the recovered session.
            check_recovery(&v, ctx)?;
            restore_model(ctx);
            model_create(&mut ctx.state.scene, name, false, l);
            v
        } else {
            // The dying daemon dropped it: not retried, not run; the next command recovers.
            let e = &v["error"];
            if e["code"] != json!("CONNECTION_ERROR") || e["details"]["retried"] != json!(false) {
                return Err(Failure::assert(
                    "M-LIFE-1@retry",
                    format!(
                        "ba script.run right after the SIGKILL exited {code}: {v} (documented: \
                         a result on the recovered session, or CONNECTION_ERROR with \
                         details.retried=false)"
                    ),
                ));
            }
            let r = ba_ok(&app.d, "M-LIFE-1", &["session.info"])?;
            check_recovery(&r, ctx)?;
            if ctx.bug("life1-retry-mutation") {
                // Planted: a client that blindly re-sends the dropped mutation.
                ba(&app.d, &args)?;
            }
            restore_model(ctx);
            json!({ "dropped": v, "recovery": r["_recovery"] })
        };
        self.after_recovery(app, old, ctx)?;
        Ok(reply)
    }

    /// After a recovery: a new daemon runs and its scene is the model's (set by the caller).
    fn after_recovery(&self, app: &mut App, old: u32, ctx: &mut Ctx<Model>) -> Result<(), Failure> {
        app.d.refresh();
        if app.d.pid() == old || app.d.holder() != Some(app.d.pid()) {
            return Err(Failure::assert(
                "M-LIFE-1@pid",
                format!(
                    "no new daemon after the crash (record pid {}, old {old})",
                    app.d.pid()
                ),
            ));
        }
        let mut c = app.client()?;
        if ctx.bug("life1-no-restore") {
            // Planted: recovery that forgets the snapshot.
            c.ok("session.reset", json!({}))?;
        }
        compare_scene("M-LIFE-1", &app.base, &ctx.state.scene, &mut c)
    }

    fn stop(&self, app: &mut App, how: StopHow, ctx: &mut Ctx<Model>) -> Result<Value, Failure> {
        app.d.refresh();
        let pid = app.d.pid();
        let pids = app.d.pids().to_vec();
        if ctx.bug("life5-forget-live") {
            // Planted: a "stop" that decides the daemon is gone without asking its lock and
            // forgets it (removes its record and socket) while it still runs.
            let m = app.d.manager().expect("supervised");
            let _ = std::fs::remove_file(app.d.socket());
            if let Ok(record) = m.record_path(app.d.session()) {
                let _ = std::fs::remove_file(record);
            }
            app.up = false;
            ctx.state.up = false;
            ctx.state.scene = Scene::default();
            ctx.state.last_snapshot = None;
            return Ok(json!("forgotten"));
        }
        let planted = ctx.bug("life3-kill-stop");
        let reply = if planted {
            // Planted: a "stop" that kills without cleaning anything.
            app.d.signal(SIGKILL);
            json!("killed")
        } else {
            match how {
                StopHow::Shutdown => {
                    let mut c = app.client()?;
                    c.call("session.shutdown", json!({}))?
                        .expect_ok("M-LIFE-3")?
                }
                StopHow::CliShutdown => ba_ok(&app.d, "M-LIFE-3", &["session.shutdown"])?,
                StopHow::CliStop => {
                    let v = ba_ok(&app.d, "M-LIFE-3", &["daemon", "stop"])?;
                    if v["stopped"] != json!(true) {
                        return Err(Failure::assert(
                            "M-LIFE-3@stopped",
                            format!("ba daemon stop: {v}"),
                        ));
                    }
                    v
                }
                StopHow::Manager => {
                    let m = app.d.manager().expect("supervised");
                    let stopped = m.stop(app.d.session()).map_err(|e| {
                        Failure::assert("M-LIFE-3@stop", format!("SessionManager::stop: {e}"))
                    })?;
                    json!({ "stopped": stopped })
                }
                StopHow::CliRestart => ba_ok(&app.d, "M-LIFE-3", &["daemon", "restart"])?,
            }
        };
        ctx.state.scene = Scene::default();
        ctx.state.last_snapshot = None;
        if !planted
            && matches!(how, StopHow::Shutdown | StopHow::CliShutdown)
            && (reply["bye"] != json!(true)
                || reply["session_id"].as_str() != Some(app.d.session()))
        {
            return Err(Failure::assert(
                "M-LIFE-3@bye",
                format!("session.shutdown answered {reply}"),
            ));
        }
        if !planted && matches!(how, StopHow::CliRestart) {
            // The old daemon is gone and its snapshots with it; a fresh one runs.
            if !wait_gone(&app.d, pid, Duration::ZERO) {
                return Err(Failure::assert(
                    "M-LIFE-3@process",
                    format!("pid {pid} still holds the session after ba daemon restart"),
                ));
            }
            app.d.refresh();
            let live = format!("{}-{}", app.d.session(), app.d.pid());
            let stale: Vec<PathBuf> = scratch_dirs(&app.d)
                .into_iter()
                .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy() != live))
                .collect();
            if !stale.is_empty() {
                return Err(Failure::assert(
                    "M-LIFE-3@shm",
                    format!("snapshot dirs survive the restart: {stale:?}"),
                ));
            }
            self.after_start(app, &pids, ctx)?;
            return Ok(reply);
        }
        app.up = false;
        ctx.state.up = false;
        let supervisor_stop = planted || matches!(how, StopHow::CliStop | StopHow::Manager);
        app.check_stopped(pid, supervisor_stop)?;
        Ok(reply)
    }

    /// Removes one of the live session's files from under its daemon (M-LIFE-6, M-LIFE-7).
    fn remove_file(
        &self,
        app: &mut App,
        what: Removed,
        ctx: &mut Ctx<Model>,
    ) -> Result<Value, Failure> {
        app.d.refresh();
        let old = app.d.pid();
        let io = |e: std::io::Error| harness_fail(format!("remove: {e}"));
        // Windows holds a bound AF_UNIX socket file open, so it cannot be removed from under the
        // daemon: the generator never picks Socket there, and a replay that does cannot run the
        // Unix property.
        #[cfg(not(unix))]
        if let Removed::Socket = what {
            return Err(harness_fail(
                "M-LIFE-7 removes the daemon's socket file; Windows keeps a bound AF_UNIX socket file open",
            ));
        }
        #[cfg(unix)]
        if let Removed::Socket = what {
            let socket = app.d.socket().to_path_buf();
            std::fs::remove_file(&socket).map_err(io)?;
            let deadline = Instant::now() + EXIT_GRACE;
            while !endpoint_present(&socket) {
                if Instant::now() >= deadline {
                    return Err(Failure::assert(
                        "M-LIFE-7@socket",
                        format!(
                            "{} isn't bound again {EXIT_GRACE:?} later",
                            socket.display()
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let info = ba_ok(&app.d, "M-LIFE-7", &["session.info"])?;
            if info["pid"] != json!(old) || info.get("_recovered").is_some() {
                return Err(Failure::assert(
                    "M-LIFE-7@pid",
                    format!(
                        "another daemon answers after the socket was removed: {info} (was {old})"
                    ),
                ));
            }
            return Ok(info);
        }
        // A Windows runtime folder holds a bound AF_UNIX socket file, which cannot be removed
        // while the daemon lives.
        #[cfg(not(unix))]
        if let Removed::Root = what {
            return Err(harness_fail(
                "M-LIFE-6 removes the runtime folder under a live daemon; Windows keeps its bound AF_UNIX socket file open",
            ));
        }
        match what {
            Removed::Lock => std::fs::remove_file(app.d.life_lock()).map_err(io)?,
            _ => std::fs::remove_dir_all(app.d.runtime_root()).map_err(io)?,
        }
        // The daemon exits on its own (it is this host's child: the supervisor reaps it).
        let deadline = Instant::now() + EXIT_GRACE;
        while process_alive(old) {
            if Instant::now() >= deadline {
                return Err(Failure::assert(
                    "M-LIFE-6@exit",
                    format!("pid {old} still runs {EXIT_GRACE:?} after its {what:?} was removed"),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Removed::Root = what {
            // The scratch folder (the snapshots) went with the runtime folder.
            ctx.state.last_snapshot = None;
        } else if let Some(snap) = &ctx.state.last_snapshot
            && snap.pid == old
            && !Path::new(&snap.path).is_file()
        {
            return Err(Failure::assert(
                "M-LIFE-6@snapshot",
                format!("{} was deleted by the daemon that lost its lock", snap.path),
            ));
        }
        let reply = ba_ok(&app.d, "M-LIFE-1", &["session.info"])?;
        if let Removed::Root = what {
            // The record and the snapshots went with the folder: a fresh start, nothing to
            // recover.
            if reply.get("_recovered").is_some() {
                return Err(Failure::assert(
                    "M-LIFE-6@root",
                    format!("a recovery with nothing to recover: {reply}"),
                ));
            }
        } else {
            check_recovery(&reply, ctx)?;
        }
        restore_model(ctx);
        self.after_recovery(app, old, ctx)?;
        Ok(reply)
    }

    fn after_start(
        &self,
        app: &mut App,
        old_pids: &[u32],
        ctx: &mut Ctx<Model>,
    ) -> Result<(), Failure> {
        app.up = true;
        ctx.state.up = true;
        ctx.state.scene = Scene::default();
        ctx.state.last_snapshot = None;
        app.check_fresh(old_pids, ctx)
    }

    fn start(&self, app: &mut App, how: StartHow, ctx: &mut Ctx<Model>) -> Result<Value, Failure> {
        let old = app.d.pids().to_vec();
        let reply = match how {
            StartHow::CliCommand => ba_ok(&app.d, "M-LIFE-4", &["scene.inspect"])?,
            StartHow::CliDaemonStart => ba_ok(&app.d, "M-LIFE-4", &["daemon", "start"])?,
            StartHow::Supervisor => sup_call(&app.d, "M-LIFE-4", "session.ping", json!({}))?,
        };
        self.after_start(app, &old, ctx)?;
        Ok(reply)
    }

    fn idle(&self, app: &mut App, mode: IdleMode, ctx: &mut Ctx<Model>) -> Result<Value, Failure> {
        app.idle_count += 1;
        let name = format!(
            "lcidle{}-{:x}-{}",
            std::process::id(),
            app.seed & 0xffff_ffff,
            app.idle_count
        );
        let mut d = Daemon::start(
            &ctx.host,
            DaemonOpts::supervised(&name).idle_shutdown(IDLE_SECS),
        )?;
        let n = Duration::from_secs(IDLE_SECS);
        let pid = d.pid();
        let up = |d: &Daemon| d.holder() == Some(pid) && endpoint_present(d.socket());
        let mut c = d.client()?;
        // A command, not a ping: the idle window restarts on work, so the lower-bound
        // checks below need a request that counts as one.
        c.ok("session.info", json!({}))?;
        let last = Instant::now();
        let note = match mode {
            // An idle connection and a liveness probe are not work: the daemon must
            // shut down under both, or a connected client and a monitoring agent keep
            // every session (and its VRAM) alive. Planted: a trial that keeps working
            // while it claims to be quiet, so the daemon legitimately stays up.
            IdleMode::Client | IdleMode::Monitor => {
                let busy = ctx.bug("life2-busy-while-idle");
                let monitor = matches!(mode, IdleMode::Monitor);
                let mut idle_seen: Vec<f64> = Vec::new();
                // The plant keeps the daemon up for good, so wait only as long as the
                // host's per-act budget allows and report the property, not a timeout.
                let bound = if busy {
                    n + Duration::from_secs(2)
                } else {
                    n + Duration::from_secs(IDLE_SECS + 3)
                };
                let gone = wait_gone_while(&d, pid, bound, |d| {
                    if busy {
                        c.ok("session.info", json!({}))?;
                    }
                    if monitor {
                        let st = ba_ok(d, "M-LIFE-2@monitor", &["daemon", "status"])?;
                        if let Some(idle) = st["idle_seconds"].as_f64() {
                            idle_seen.push(idle);
                        }
                    }
                    Ok(())
                })?;
                if gone.is_none() {
                    return Err(Failure::assert(
                        "M-LIFE-2@fire",
                        format!(
                            "no idle shutdown {bound:?} after the daemon went quiet ({IDLE_SECS}s idle limit, {})",
                            if monitor {
                                "ba daemon status polled it"
                            } else {
                                "a client held an idle connection"
                            }
                        ),
                    ));
                }
                if let Some(gone) = gone
                    && gone < n
                {
                    return Err(Failure::assert(
                        "M-LIFE-2@early",
                        format!(
                            "the daemon was gone {gone:?} after the last request ({IDLE_SECS}s \
                             idle limit)"
                        ),
                    ));
                }
                if monitor {
                    let grew = idle_seen.first().zip(idle_seen.last());
                    match grew {
                        Some((first, last)) if last > first => {}
                        _ => {
                            return Err(Failure::assert(
                                "M-LIFE-2@idle_seconds",
                                format!(
                                    "ba daemon status must report idle_seconds growing while the \
                                     session is only polled, saw {idle_seen:?}"
                                ),
                            ));
                        }
                    }
                }
                drop(c);
                if monitor {
                    "monitor polled it"
                } else {
                    "client connection open"
                }
            }
            IdleMode::Job => {
                let steps = (IDLE_SECS + 3) * 4;
                c.ok(
                    "daemon.selftest",
                    json!({"background": true, "steps": steps, "step_ms": 250}),
                )?;
                drop(c);
                std::thread::sleep(n + Duration::from_secs(1));
                if !up(&d) {
                    return Err(Failure::assert(
                        "M-LIFE-2@job",
                        format!(
                            "the daemon shut down while a job ran ({IDLE_SECS}s idle limit, \
                             job {}s)",
                            IDLE_SECS + 3
                        ),
                    ));
                }
                let deadline = Instant::now() + EXIT_GRACE + n + Duration::from_secs(IDLE_SECS + 3);
                app.pending_idle.push(PendingIdle {
                    d,
                    pid,
                    note: "job held it",
                    deadline,
                });
                return Ok(json!({ "idle": "job held it" }));
            }
            IdleMode::Quiet => {
                drop(c);
                let alive = up(&d);
                if !alive && last.elapsed() < n {
                    return Err(Failure::assert(
                        "M-LIFE-2@early",
                        format!(
                            "the daemon was gone {:?} after the last request ({IDLE_SECS}s idle \
                             limit)",
                            last.elapsed()
                        ),
                    ));
                }
                "quiet"
            }
        };
        let deadline = Instant::now() + EXIT_GRACE + n + Duration::from_secs(IDLE_SECS + 3);
        idle_shutdown_fired(&d, pid, note, deadline)?;
        d.refresh();
        app.retired.push(d);
        Ok(json!({ "idle": note }))
    }
}

/// M-LIFE-2 once the daemon that had `pid` is quiet: its idle shutdown fires by `deadline`, its
/// socket is gone and `ba daemon status` reports it not running.
fn idle_shutdown_fired(d: &Daemon, pid: u32, note: &str, deadline: Instant) -> Result<(), Failure> {
    if !wait_gone_until(d, pid, deadline) {
        return Err(Failure::assert(
            "M-LIFE-2@fire",
            format!("no idle shutdown {EXIT_GRACE:?}+ after the daemon went quiet ({note})"),
        ));
    }
    if endpoint_present(d.socket()) {
        return Err(Failure::assert(
            "M-LIFE-2@socket",
            format!("{} survives the idle shutdown", d.socket().display()),
        ));
    }
    let (code, st) = ba(d, &["daemon", "status"])?;
    if code != 0 || st["running"] != json!(false) {
        return Err(Failure::assert(
            "M-LIFE-2@status",
            format!("ba daemon status after idle shutdown exited {code}: {st}"),
        ));
    }
    Ok(())
}

/// Checks the pending idle daemons (see [`PendingIdle`]) that have shut down, and those whose
/// deadline has passed; with `wait`, waits for every one up to its deadline.
fn settle_pending_idle(app: &mut App, wait: bool) -> Result<(), Failure> {
    for p in std::mem::take(&mut app.pending_idle) {
        let due = wait || p.d.holder() != Some(p.pid) || Instant::now() >= p.deadline;
        if !due {
            app.pending_idle.push(p);
            continue;
        }
        idle_shutdown_fired(&p.d, p.pid, p.note, p.deadline)?;
        let mut d = p.d;
        d.refresh();
        app.retired.push(d);
    }
    Ok(())
}

impl AppTest for Lifecycle {
    type App = App;
    type Action = Op;
    type Reply = Value;
    type State = Model;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "lifecycle".into(),
            description: Some(
                "M-LIFE-1..7: crash recovery restores the last snapshot, idle shutdown, stop \
                 cleanup, fresh auto-start, alive iff the life lock is held, nothing deleted \
                 under a held lock, removed files (supervised daemons + the ba CLI)"
                    .into(),
            ),
            max_steps: Some(24),
            bug: Some("life1-no-restore".into()),
            ..Default::default()
        }
    }

    fn open(&self, ctx: &mut Ctx<Model>) -> Result<App, Failure> {
        // Unique per host process and seed.
        let name = format!("life{}-{:x}", std::process::id(), ctx.seed & 0xffff_ffff);
        let d = Daemon::start(&ctx.host, DaemonOpts::supervised(&name))?;
        let mut c = d.client()?;
        // session.info first: script.run (the probe) marks the scene dirty.
        let info = c.ok("session.info", json!({}))?;
        let (probe, inspect) = observe(&mut c)?;
        for n in NAMES {
            if probe["objects"].get(n).is_some() {
                return Err(harness_fail(format!("the fresh scene already has {n}")));
            }
        }
        ctx.state.up = true;
        Ok(App {
            d,
            up: true,
            base: Base {
                probe,
                inspect,
                info,
            },
            retired: Vec::new(),
            pending_idle: Vec::new(),
            idle_count: 0,
            seed: ctx.seed,
            killed: Vec::new(),
        })
    }

    fn choices(&self, app: &App, ctx: &Ctx<Model>) -> Vec<Choice<Op>> {
        let mut out = Vec::new();
        let xyz = || g::tuple([g::int(-20, 20), g::int(-20, 20), g::int(-20, 20)]);
        out.push(Choice::generated(
            "idle",
            g::object([(
                "Idle",
                g::object([("mode", g::element(["Client", "Monitor", "Job", "Quiet"]))]),
            )]),
        ));
        if !app.up {
            out.push(
                Choice::generated(
                    "start",
                    g::object([(
                        "Start",
                        g::object([(
                            "how",
                            g::element(["CliCommand", "CliDaemonStart", "Supervisor"]),
                        )]),
                    )]),
                )
                .weight(6),
            );
            return out;
        }
        let (have, free): (Vec<&str>, Vec<&str>) = NAMES
            .iter()
            .partition(|n| ctx.state.scene.objects.contains_key(**n));
        if !free.is_empty() {
            out.push(
                Choice::generated(
                    "create",
                    g::object([(
                        "Create",
                        g::object([
                            ("name", g::element(free.clone())),
                            ("cube", g::boolean()),
                            ("loc", xyz()),
                            ("cli", g::boolean()),
                        ]),
                    )]),
                )
                .weight(4),
            );
        }
        if !have.is_empty() {
            out.push(
                Choice::generated(
                    "move",
                    g::object([(
                        "Move",
                        g::object([("name", g::element(have.clone())), ("loc", xyz())]),
                    )]),
                )
                .weight(3),
            );
            out.push(Choice::generated(
                "delete",
                g::object([("Delete", g::object([("name", g::element(have))]))]),
            ));
        }
        out.push(Choice::exact(Op::Save { cli: false }).weight(3));
        out.push(Choice::exact(Op::Save { cli: true }));
        out.push(
            Choice::exact(Op::Crash {
                cli: false,
                hurry: false,
            })
            .weight(2),
        );
        for (cli, hurry) in [(false, true), (true, false), (true, true)] {
            out.push(Choice::exact(Op::Crash { cli, hurry }));
        }
        if !free.is_empty() {
            out.push(
                Choice::generated(
                    "crash_mutate",
                    g::object([(
                        "CrashMutate",
                        g::object([
                            ("name", g::element(free)),
                            ("loc", xyz()),
                            ("busy", g::boolean()),
                        ]),
                    )]),
                )
                .weight(2),
            );
        }
        out.push(Choice::generated(
            "remove_file",
            g::object([(
                "RemoveFile",
                g::object([("what", g::element(REMOVABLE.to_vec()))]),
            )]),
        ));
        out.push(
            Choice::generated(
                "stop",
                g::object([(
                    "Stop",
                    g::object([(
                        "how",
                        g::element([
                            "Shutdown",
                            "CliShutdown",
                            "CliStop",
                            "Manager",
                            "CliRestart",
                        ]),
                    )]),
                )]),
            )
            .weight(2),
        );
        out
    }

    fn act(&self, app: &mut App, op: Op, ctx: &mut Ctx<Model>) -> Result<Value, Failure> {
        settle_pending_idle(app, false)?;
        match op {
            Op::Create {
                name,
                cube,
                loc: l,
                cli,
            } => self.create(app, &name, cube, l, cli, ctx),
            Op::Move { name, loc: l } => {
                let [x, y, z] = loc(l);
                let code = format!("D.objects.get({name:?}).location = [{x}, {y}, {z}]");
                let r = app.client()?.ok("script.run", json!({ "code": code }))?;
                if let Some(o) = ctx.state.scene.objects.get_mut(&name) {
                    o.location = loc(l);
                }
                Ok(r)
            }
            Op::Delete { name } => {
                let code = format!("D.objects.remove(D.objects.get({name:?}))");
                let r = app.client()?.ok("script.run", json!({ "code": code }))?;
                ctx.state.scene.delete(std::slice::from_ref(&name));
                ctx.state.scene.gc_datas();
                Ok(r)
            }
            Op::Save { cli } => {
                let r = if cli {
                    ba_ok(&app.d, "unexpected-error", &["snapshot.save"])?
                } else {
                    sup_call(&app.d, "unexpected-error", "snapshot.save", json!({}))?
                };
                let path = r["path"].as_str().unwrap_or_default().to_string();
                if ctx.bug("life6-clean-held") {
                    // Planted: a cleanup that ignores the lock and deletes a live daemon's
                    // snapshot dir.
                    if let Some(dir) = Path::new(&path).parent() {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                }
                app.d.refresh();
                ctx.state.last_snapshot = Some(Snap {
                    scene: ctx.state.scene.clone(),
                    path,
                    pid: app.d.pid(),
                });
                Ok(r)
            }
            Op::Crash { cli, hurry } => self.crash(app, cli, hurry, ctx),
            Op::CrashMutate { name, loc: l, busy } => self.crash_mutate(app, &name, l, busy, ctx),
            Op::Stop { how } => self.stop(app, how, ctx),
            Op::Start { how } => self.start(app, how, ctx),
            Op::Idle { mode } => self.idle(app, mode, ctx),
            Op::RemoveFile { what } => self.remove_file(app, what, ctx),
        }
    }

    fn check(&self, app: &App, ctx: &Ctx<Model>) -> Result<(), Failure> {
        let holder = app.d.holder();
        if app.up != holder.is_some() {
            return Err(Failure::assert(
                "M-LIFE-5",
                format!(
                    "the model says the session is {}, its life lock holder is {holder:?}",
                    if app.up { "up" } else { "down" }
                ),
            ));
        }
        if !app.up {
            return Ok(());
        }
        if holder != Some(app.d.pid()) {
            return Err(Failure::assert(
                "M-LIFE-6@holder",
                format!(
                    "the session is held by {holder:?}, the trial's daemon is {}",
                    app.d.pid()
                ),
            ));
        }
        if let Some(snap) = &ctx.state.last_snapshot
            && snap.pid == app.d.pid()
            && !Path::new(&snap.path).is_file()
        {
            return Err(Failure::assert(
                "M-LIFE-6@snapshot",
                format!("{} of the live daemon {} is gone", snap.path, snap.pid),
            ));
        }
        let mut c = app.d.client()?;
        compare_scene("lifecycle-model", &app.base, &ctx.state.scene, &mut c)
    }

    fn daemons<'a>(&self, app: &'a mut App) -> Vec<&'a mut Daemon> {
        if app.up { vec![&mut app.d] } else { Vec::new() }
    }

    /// Stops the main session even when it's already down (after a socket-level session.shutdown
    /// the record is the supervisor's to clean) and checks M-ALL-3.
    fn finish(&self, app: &mut App, _ctx: &mut Ctx<Model>) -> Result<(), Failure> {
        settle_pending_idle(app, true)?;
        for d in &mut app.retired {
            d.finish()?;
        }
        app.d.refresh();
        app.up = false;
        let m = app.d.manager().expect("supervised");
        m.stop(app.d.session())
            .map_err(|e| Failure::assert("M-ALL-3@stop", format!("SessionManager::stop: {e}")))?;
        ba_supervisor::wait_gone(app.d.life_lock(), Instant::now() + EXIT_GRACE);
        app.d.check_leaks().map_err(|mut e| {
            // Say who still holds the session: a daemon the trial killed (still exiting) or
            // another one.
            if let Some(pid) = app.d.holder() {
                e.message.push_str(&format!(
                    "; the session is held by pid {pid}, killed by the trial: {}",
                    app.killed.contains(&pid)
                ));
            }
            e
        })
    }
}
