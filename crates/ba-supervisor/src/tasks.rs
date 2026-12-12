//! Tasks and artifacts shared by agents (config `tasks`): one append-only event log per runtime
//! root, `<root>/tasks/log.jsonl`, written under the flock of `log.lock`, and one blocking wait.
//!
//! - A task keeps its origin, the user's words, verbatim: no verb changes it, and a task's card
//!   shows its own origin and every parent's. Roles (`as`, `to`) are free strings.
//! - An artifact version records the versions of its inputs when it is put. It is stale when one
//!   of them has a newer version, or is stale itself: computed when read, never stored.
//! - [`Store::wait`] blocks until an event wakes the role, by exactly five rules ([`wakes`]), and
//!   returns those events with the cards of their tasks. `seen/<role>` holds the last event it
//!   returned, so a role picks up where it left off (a fresh agent included).
//!
//! Nothing here starts work, rebuilds what is stale or sends a message: needs only wake.

use ba_protocol::{CommandError, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How often a blocking wait looks at the log (one `stat`), as `job.wait` slices its wait.
pub const WAIT_SLICE: Duration = Duration::from_millis(200);

/// Task states; `review` is only a state.
pub const STATES: [&str; 6] = ["open", "doing", "blocked", "review", "done", "cancelled"];

/// How many of a task's latest notes its card shows.
const CARD_NOTES: usize = 8;

/// One line of the log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts: f64,
    pub by: String,
    #[serde(flatten)]
    pub what: What,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum What {
    Add {
        task: u64,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        needs: Vec<u64>,
    },
    Set {
        task: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        needs: Option<Vec<u64>>,
    },
    Note {
        task: u64,
        text: String,
    },
    Put {
        name: String,
        version: u64,
        path: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        inputs: Vec<(String, u64)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<u64>,
    },
    /// A background job ended (appended by its daemon).
    Job {
        session: String,
        job_id: String,
        state: String,
    },
}

#[derive(Debug, Clone)]
struct Task {
    id: u64,
    title: String,
    origin: Option<String>,
    by: String,
    parent: Option<u64>,
    to: Option<String>,
    state: String,
    needs: Vec<u64>,
    notes: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct Artifact {
    version: u64,
    path: String,
    inputs: Vec<(String, u64)>,
    by: String,
    task: Option<u64>,
}

/// The log replayed.
#[derive(Debug, Default)]
struct State {
    tasks: BTreeMap<u64, Task>,
    artifacts: BTreeMap<String, Vec<Artifact>>,
}

impl State {
    fn done(&self, id: u64) -> bool {
        self.tasks.get(&id).is_some_and(|t| t.state == "done")
    }

    /// Who `event` wakes, by the five rules, given the state just before it ([`apply`] after).
    /// Rule 4 (a job named by the waiter ended) depends on the waiter, not the state.
    fn wakes(&self, event: &Event) -> Vec<String> {
        let by = event.by.as_str();
        let mut out: Vec<String> = Vec::new();
        let mut wake = |role: &str| {
            if role != by && !out.iter().any(|r| r == role) {
                out.push(role.to_string());
            }
        };
        match &event.what {
            // 1. Work assigned to me.
            What::Add { to: Some(to), .. } => wake(to),
            What::Set {
                task, to, state, ..
            } => {
                let Some(t) = self.tasks.get(task) else {
                    return out;
                };
                if let Some(to) = to
                    && t.to.as_deref() != Some(to)
                {
                    wake(to);
                }
                if let Some(state) = state
                    && *state != t.state
                {
                    // 5. A task I created is done, blocked or in review.
                    if matches!(state.as_str(), "done" | "blocked" | "review") {
                        wake(&t.by);
                    }
                    // 3. All the needs of my task are done: this was the last one.
                    if state == "done" {
                        for other in self.tasks.values() {
                            if let Some(owner) = &other.to
                                && other.needs.contains(task)
                                && other.needs.iter().all(|n| n == task || self.done(*n))
                            {
                                wake(owner);
                            }
                        }
                    }
                }
            }
            // 2. A note from someone else on my task.
            What::Note { task, .. } => {
                if let Some(to) = self.tasks.get(task).and_then(|t| t.to.clone()) {
                    wake(&to);
                }
            }
            _ => {}
        }
        out
    }

    fn apply(&mut self, event: &Event) {
        match &event.what {
            What::Add {
                task,
                title,
                origin,
                parent,
                to,
                needs,
            } => {
                self.tasks.insert(
                    *task,
                    Task {
                        id: *task,
                        title: title.clone(),
                        origin: origin.clone(),
                        by: event.by.clone(),
                        parent: *parent,
                        to: to.clone(),
                        state: "open".into(),
                        needs: needs.clone(),
                        notes: Vec::new(),
                    },
                );
            }
            What::Set {
                task,
                to,
                state,
                needs,
            } => {
                if let Some(t) = self.tasks.get_mut(task) {
                    if let Some(to) = to {
                        t.to = Some(to.clone());
                    }
                    if let Some(state) = state {
                        t.state = state.clone();
                    }
                    if let Some(needs) = needs {
                        t.needs = needs.clone();
                    }
                }
            }
            What::Note { task, text } => {
                if let Some(t) = self.tasks.get_mut(task) {
                    t.notes.push((event.by.clone(), text.clone()));
                }
            }
            What::Put {
                name,
                version,
                path,
                inputs,
                task,
            } => self
                .artifacts
                .entry(name.clone())
                .or_default()
                .push(Artifact {
                    version: *version,
                    path: path.clone(),
                    inputs: inputs.clone(),
                    by: event.by.clone(),
                    task: *task,
                }),
            What::Job { .. } => {}
        }
    }

    fn latest(&self, name: &str) -> Option<&Artifact> {
        self.artifacts.get(name).and_then(|v| v.last())
    }

    /// Whether `name` version `version` is stale: an input has a newer version, or is stale.
    fn stale(&self, name: &str, version: u64) -> bool {
        let mut seen = Vec::new();
        self.stale_in(name, version, &mut seen)
    }

    fn stale_in(&self, name: &str, version: u64, seen: &mut Vec<(String, u64)>) -> bool {
        if seen.iter().any(|(n, v)| n == name && *v == version) {
            return false;
        }
        seen.push((name.to_string(), version));
        let Some(art) = self
            .artifacts
            .get(name)
            .and_then(|v| v.iter().find(|a| a.version == version))
        else {
            return false;
        };
        art.inputs.iter().any(|(input, used)| {
            self.latest(input).is_some_and(|l| l.version > *used)
                || self.stale_in(input, *used, seen)
        })
    }

    fn task(&self, id: u64) -> Result<&Task, CommandError> {
        self.tasks.get(&id).ok_or_else(|| {
            CommandError::new(ErrorCode::NotFound, format!("no task t{id}"))
                .with_hint("ba status lists the open tasks.")
        })
    }

    /// The card a wait returns: the task, its origins (own first, then each parent's), needs,
    /// subtasks, its latest artifacts and its last notes.
    fn card(&self, id: u64) -> Value {
        let Some(t) = self.tasks.get(&id) else {
            return json!({"id": format!("t{id}")});
        };
        let mut origins = Vec::new();
        let mut cursor = Some(t);
        while let Some(c) = cursor {
            if let Some(origin) = &c.origin {
                origins.push(json!({"task": format!("t{}", c.id), "by": c.by, "origin": origin}));
            }
            cursor = c.parent.and_then(|p| self.tasks.get(&p));
        }
        let needs: Vec<Value> = t
            .needs
            .iter()
            .map(|n| {
                json!(format!(
                    "t{n} {}",
                    self.tasks.get(n).map_or("?", |x| x.state.as_str())
                ))
            })
            .collect();
        let subtasks: Vec<Value> = self
            .tasks
            .values()
            .filter(|s| s.parent == Some(id))
            .map(|s| json!(line(s)))
            .collect();
        let artifacts: Vec<Value> = self
            .artifacts
            .iter()
            .filter_map(|(name, versions)| {
                let a = versions.last()?;
                (a.task == Some(id)).then(|| json!(self.artifact_line(name, a)))
            })
            .collect();
        let notes: Vec<Value> = t
            .notes
            .iter()
            .rev()
            .take(CARD_NOTES)
            .rev()
            .map(|(by, text)| json!(format!("{by}: {text}")))
            .collect();
        let mut card = json!({
            "id": format!("t{id}"),
            "title": t.title,
            "state": t.state,
            "to": t.to,
            "by": t.by,
            "origins": origins,
        });
        let object = card.as_object_mut().unwrap();
        if let Some(parent) = t.parent {
            object.insert("parent".into(), json!(format!("t{parent}")));
        }
        for (key, list) in [
            ("needs", needs),
            ("subtasks", subtasks),
            ("artifacts", artifacts),
            ("notes", notes),
        ] {
            if !list.is_empty() {
                object.insert(key.into(), Value::Array(list));
            }
        }
        card
    }

    fn artifact_line(&self, name: &str, a: &Artifact) -> String {
        let stale = if self.stale(name, a.version) {
            " STALE"
        } else {
            ""
        };
        format!("{name} v{}{stale} {} (by {})", a.version, a.path, a.by)
    }
}

/// `status`: open tasks, latest artifacts (STALE marked), what each live session runs, and the
/// GPU slots and queue of `config`'s prefix. Sessions are read as `ba daemon list` reads them.
pub fn status(runtime_root: &Path, config: &ba_protocol::BaConfig) -> Result<Value, CommandError> {
    let mut out = Store::new(runtime_root).status()?;
    let manager = crate::SessionManager::try_new(Some(runtime_root.to_path_buf()), config.clone())
        .map_err(|e| CommandError::new(ErrorCode::InternalError, e.to_string()))?;
    let jobs: Vec<Value> = manager
        .list_sessions()
        .into_iter()
        .filter_map(|s| {
            let work = s.work?;
            let command = work["command"].as_str().unwrap_or("?");
            Some(json!(match work["job_id"].as_str() {
                Some(job) => format!(
                    "{}:{job} {command} ({})",
                    s.session_id,
                    work["stage"].as_str().unwrap_or("running")
                ),
                None => format!(
                    "{} {command} ({} s)",
                    s.session_id,
                    work["ms"].as_u64().unwrap_or(0) / 1000
                ),
            }))
        })
        .collect();
    let prefix = crate::gpu_slot_prefix(config);
    let slots: Vec<Value> = crate::gpu_slot::slot_states(&prefix, config.gpu_slots)
        .into_iter()
        .map(|slot| {
            json!(match (slot.taken, slot.holder) {
                (false, _) => format!("slot {}: free", slot.index),
                (true, Some(h)) => format!(
                    "slot {}: {} (held {} s)",
                    slot.index,
                    h.session.unwrap_or_else(|| format!("pid {}", h.pid)),
                    h.held_s.unwrap_or(0)
                ),
                (true, None) => format!("slot {}: taken", slot.index),
            })
        })
        .collect();
    let queued = std::fs::read_dir(crate::gpu_slot::queue_dir(&prefix))
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".ticket"))
                .count()
        })
        .unwrap_or(0);
    let object = out.as_object_mut().unwrap();
    object.insert("jobs".into(), Value::Array(jobs));
    object.insert("gpu".into(), json!({"slots": slots, "queued": queued}));
    Ok(out)
}

/// One task as a status line: `t3 [doing] ink: title (needs t1 done, t2 open)`.
fn line(t: &Task) -> String {
    let mut out = format!(
        "t{} [{}] {}: {}",
        t.id,
        t.state,
        t.to.as_deref().unwrap_or("unassigned"),
        t.title
    );
    if let Some(parent) = t.parent {
        out.push_str(&format!(" (in t{parent})"));
    }
    out
}

/// What an event says, for a wait's result.
fn event_view(event: &Event) -> Value {
    let mut view = serde_json::to_value(event).unwrap_or(Value::Null);
    if let Some(object) = view.as_object_mut() {
        object.remove("ts");
        for key in ["task", "parent"] {
            if let Some(id) = object.get(key).and_then(Value::as_u64) {
                object.insert(key.into(), json!(format!("t{id}")));
            }
        }
        if let Some(needs) = object.get("needs").and_then(Value::as_array) {
            let needs: Vec<Value> = needs
                .iter()
                .filter_map(Value::as_u64)
                .map(|n| json!(format!("t{n}")))
                .collect();
            object.insert("needs".into(), Value::Array(needs));
        }
    }
    view
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn invalid(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message)
}

fn io_error(what: &str, path: &Path, error: io::Error) -> CommandError {
    CommandError::new(
        ErrorCode::InternalError,
        format!("{what} {}: {error}", path.display()),
    )
}

/// `t3` or `3` as a task id.
pub fn task_id(raw: &str) -> Result<u64, CommandError> {
    raw.trim().trim_start_matches('t').parse().map_err(|_| {
        invalid(format!("'{raw}' is not a task id")).with_hint("Task ids look like t3.")
    })
}

fn str_param<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, CommandError> {
    str_param(args, key).ok_or_else(|| invalid(format!("params.{key}: missing required parameter")))
}

fn task_param(args: &Value, key: &str) -> Result<Option<u64>, CommandError> {
    str_param(args, key).map(task_id).transpose()
}

fn list_param(args: &Value, key: &str) -> Result<Option<Vec<String>>, CommandError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid(format!("params.{key}: expected strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(Value::String(s)) => Ok(Some(vec![s.clone()])),
        Some(_) => Err(invalid(format!("params.{key}: expected a list of strings"))),
    }
}

/// `<root>/tasks`.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(runtime_root: &Path) -> Self {
        Self {
            dir: runtime_root.join("tasks"),
        }
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join("log.jsonl")
    }

    fn seen_path(&self, role: &str) -> PathBuf {
        // A role is any string: kept as a file name by its hex bytes.
        let name: String = role.bytes().map(|b| format!("{b:02x}")).collect();
        self.dir.join("seen").join(name)
    }

    /// The log's lock, held while an event is appended (or a cursor moved).
    fn lock(&self) -> Result<File, CommandError> {
        std::fs::create_dir_all(&self.dir).map_err(|e| io_error("cannot create", &self.dir, e))?;
        let path = self.dir.join("log.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| io_error("cannot open", &path, e))?;
        #[cfg(unix)]
        loop {
            use std::os::fd::AsRawFd;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(io_error("cannot lock", &path, error));
            }
        }
        #[cfg(not(unix))]
        file.lock().map_err(|e| io_error("cannot lock", &path, e))?;
        Ok(file)
    }

    /// Every event in the log (a line cut short by a crash is skipped).
    fn events(&self) -> Result<Vec<Event>, CommandError> {
        let path = self.log_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(io_error("cannot read", &path, e)),
        };
        Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect())
    }

    fn state(&self) -> Result<(State, Vec<Event>), CommandError> {
        let events = self.events()?;
        let mut state = State::default();
        for event in &events {
            state.apply(event);
        }
        Ok((state, events))
    }

    /// Append one event (its `seq` is the next), under the lock; returns it.
    fn append(
        &self,
        by: &str,
        build: impl FnOnce(&State, u64) -> Result<What, CommandError>,
    ) -> Result<(Event, State), CommandError> {
        let _lock = self.lock()?;
        let (mut state, events) = self.state()?;
        let seq = events.last().map_or(1, |e| e.seq + 1);
        let what = build(&state, seq)?;
        let event = Event {
            seq,
            ts: now(),
            by: by.to_string(),
            what,
        };
        let mut line = serde_json::to_string(&event)
            .map_err(|e| CommandError::new(ErrorCode::InternalError, e.to_string()))?;
        line.push('\n');
        let path = self.log_path();
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .map_err(|e| io_error("cannot write", &path, e))?;
        state.apply(&event);
        Ok((event, state))
    }

    /// `task` with `op` add, set or note.
    pub fn task(&self, args: &Value) -> Result<Value, CommandError> {
        let by = required(args, "as")?;
        let op = required(args, "op")?;
        let needs = list_param(args, "needs")?
            .map(|list| {
                list.iter()
                    .map(|n| task_id(n))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let check_needs = |state: &State, needs: &Option<Vec<u64>>, own: u64| {
            for n in needs.iter().flatten() {
                state.task(*n)?;
                if *n == own {
                    return Err(invalid(format!("t{own} cannot need itself")));
                }
            }
            Ok(())
        };
        match op {
            "add" => {
                let title = required(args, "title")?.to_string();
                let origin = args
                    .get("origin")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let parent = task_param(args, "parent")?;
                let to = str_param(args, "to").map(str::to_string);
                let (event, state) = self.append(by, |state, _| {
                    if let Some(parent) = parent {
                        state.task(parent)?;
                    }
                    let id = state.tasks.keys().last().map_or(1, |l| l + 1);
                    check_needs(state, &needs, id)?;
                    Ok(What::Add {
                        task: id,
                        title,
                        origin,
                        parent,
                        to,
                        needs: needs.clone().unwrap_or_default(),
                    })
                })?;
                let What::Add { task, .. } = event.what else {
                    unreachable!()
                };
                Ok(state.card(task))
            }
            "set" => {
                let id = task_id(required(args, "id")?)?;
                let to = str_param(args, "to").map(str::to_string);
                let state_name = str_param(args, "state").map(str::to_string);
                if let Some(s) = &state_name
                    && !STATES.contains(&s.as_str())
                {
                    return Err(invalid(format!(
                        "params.state: '{s}' is not one of {}",
                        STATES.join(", ")
                    )));
                }
                if to.is_none() && state_name.is_none() && needs.is_none() {
                    return Err(invalid("task set needs to, state or needs"));
                }
                let (_, state) = self.append(by, |state, _| {
                    state.task(id)?;
                    check_needs(state, &needs, id)?;
                    Ok(What::Set {
                        task: id,
                        to,
                        state: state_name,
                        needs,
                    })
                })?;
                Ok(state.card(id))
            }
            "note" => {
                let id = task_id(required(args, "id")?)?;
                let text = required(args, "text")?.to_string();
                let (_, state) = self.append(by, |state, _| {
                    state.task(id)?;
                    Ok(What::Note { task: id, text })
                })?;
                Ok(state.card(id))
            }
            other => Err(invalid(format!(
                "params.op: '{other}' is not one of add, set, note"
            ))),
        }
    }

    /// `put`: `path` as the next version of `name`, from the latest versions of `from`.
    pub fn put(&self, args: &Value) -> Result<Value, CommandError> {
        let by = required(args, "as")?;
        let name = required(args, "name")?.to_string();
        let raw = required(args, "path")?;
        let path = std::fs::canonicalize(raw).map_err(|e| {
            invalid(format!("params.path: {raw}: {e}"))
                .with_hint("Put a file or folder that exists.")
        })?;
        let from = list_param(args, "from")?.unwrap_or_default();
        let task = task_param(args, "task")?;
        let (event, state) = self.append(by, |state, _| {
            if let Some(task) = task {
                state.task(task)?;
            }
            let inputs = from
                .iter()
                .map(|input| {
                    state
                        .latest(input)
                        .map(|a| (input.clone(), a.version))
                        .ok_or_else(|| {
                            invalid(format!("params.from: no artifact '{input}'"))
                                .with_hint("Put an input before what is built from it; ba status lists the artifacts.")
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(What::Put {
                version: state.latest(&name).map_or(1, |a| a.version + 1),
                name: name.clone(),
                path: crate::paths::display_path(&path),
                inputs,
                task,
            })
        })?;
        let What::Put {
            version, inputs, ..
        } = &event.what
        else {
            unreachable!()
        };
        let inputs: Vec<Value> = inputs
            .iter()
            .map(|(n, v)| json!(format!("{n} v{v}")))
            .collect();
        Ok(json!({
            "artifact": format!("{name} v{version}"),
            "inputs": inputs,
            "stale": state.stale(&name, *version),
        }))
    }

    /// Tasks and artifacts for `status` (the caller adds jobs and the GPU).
    pub fn status(&self) -> Result<Value, CommandError> {
        let (state, _) = self.state()?;
        let tasks: Vec<Value> = state
            .tasks
            .values()
            .filter(|t| !matches!(t.state.as_str(), "done" | "cancelled"))
            .map(|t| {
                let mut l = line(t);
                if !t.needs.is_empty() {
                    let needs: Vec<String> = t
                        .needs
                        .iter()
                        .map(|n| {
                            format!(
                                "t{n} {}",
                                state.tasks.get(n).map_or("?", |x| x.state.as_str())
                            )
                        })
                        .collect();
                    l.push_str(&format!(" needs {}", needs.join(", ")));
                }
                json!(l)
            })
            .collect();
        let artifacts: Vec<Value> = state
            .artifacts
            .iter()
            .filter_map(|(name, v)| v.last().map(|a| json!(state.artifact_line(name, a))))
            .collect();
        Ok(json!({"tasks": tasks, "artifacts": artifacts}))
    }

    /// The events after `after` that wake `role`, plus a job event for `job` anywhere in the log.
    fn pending(
        &self,
        role: &str,
        job: Option<&str>,
        after: u64,
    ) -> Result<(Vec<Event>, State, u64), CommandError> {
        let events = self.events()?;
        let mut state = State::default();
        let mut woke = Vec::new();
        for event in &events {
            let job_match = match (&event.what, job) {
                (
                    What::Job {
                        session, job_id, ..
                    },
                    Some(want),
                ) => *want == format!("{session}:{job_id}"),
                _ => false,
            };
            if job_match || (event.seq > after && state.wakes(event).iter().any(|r| r == role)) {
                woke.push(event.clone());
            }
            state.apply(event);
        }
        let last = events.last().map_or(after, |e| e.seq.max(after));
        Ok((woke, state, last))
    }

    fn seen(&self, role: &str) -> u64 {
        std::fs::read_to_string(self.seen_path(role))
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(0)
    }

    fn log_len(&self) -> u64 {
        std::fs::metadata(self.log_path()).map_or(0, |m| m.len())
    }

    /// `wait`: block until an event wakes `as` (or `job` ends), then return those events and
    /// their tasks' cards. `tick` runs every [`WAIT_SLICE`] while it blocks (MCP progress).
    pub fn wait(&self, args: &Value, tick: &mut dyn FnMut()) -> Result<Value, CommandError> {
        let role = required(args, "as")?.to_string();
        let job = str_param(args, "job").map(str::to_string);
        if let Some(job) = &job
            && !job.contains(':')
        {
            return Err(
                invalid(format!("params.job: '{job}' is not session:job_id"))
                    .with_hint("Name a job as <session>:<job_id>, e.g. shots:job-000003."),
            );
        }
        let deadline = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
        let mut len = u64::MAX;
        loop {
            let now_len = self.log_len();
            if now_len != len {
                len = now_len;
                let after = self.seen(&role);
                let (woke, state, last) = self.pending(&role, job.as_deref(), after)?;
                if !woke.is_empty() {
                    self.mark_seen(&role, last)?;
                    let mut cards: Vec<u64> = Vec::new();
                    for event in &woke {
                        if let What::Add { task, .. }
                        | What::Set { task, .. }
                        | What::Note { task, .. } = &event.what
                            && !cards.contains(task)
                        {
                            cards.push(*task);
                        }
                    }
                    return Ok(json!({
                        "events": woke.iter().map(event_view).collect::<Vec<_>>(),
                        "tasks": cards.iter().map(|id| state.card(*id)).collect::<Vec<_>>(),
                        "timed_out": false,
                    }));
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(json!({"events": [], "tasks": [], "timed_out": true}));
            }
            tick();
            std::thread::sleep(WAIT_SLICE);
        }
    }

    fn mark_seen(&self, role: &str, seq: u64) -> Result<(), CommandError> {
        let _lock = self.lock()?;
        let path = self.seen_path(role);
        if self.seen(role) >= seq {
            return Ok(());
        }
        std::fs::create_dir_all(path.parent().unwrap())
            .and_then(|_| std::fs::write(&path, seq.to_string()))
            .map_err(|e| io_error("cannot write", &path, e))
    }

    /// A background job of `session` ended in `state` (its daemon calls this).
    pub fn job_ended(&self, session: &str, job_id: &str, state: &str) -> Result<(), CommandError> {
        self.append(&format!("session:{session}"), |_, _| {
            Ok(What::Job {
                session: session.to_string(),
                job_id: job_id.to_string(),
                state: state.to_string(),
            })
        })
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn store(tag: &str) -> (Store, Tmp) {
        let dir = std::env::temp_dir().join(format!("baku-tasks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (Store::new(&dir), Tmp(dir))
    }

    fn task(s: &Store, args: Value) -> Value {
        s.task(&args).unwrap_or_else(|e| panic!("{args}: {e:?}"))
    }

    /// What wakes `role` now (without blocking): the kinds of the events, in order.
    fn woken(s: &Store, role: &str) -> Vec<String> {
        woken_for(s, role, None)
    }

    fn woken_for(s: &Store, role: &str, job: Option<&str>) -> Vec<String> {
        let mut args = json!({"as": role, "timeout_ms": 0});
        if let Some(job) = job {
            args["job"] = json!(job);
        }
        let out = s.wait(&args, &mut || {}).unwrap();
        out["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn rule_1_work_assigned_to_me_and_nothing_i_did_myself() {
        let (s, _t) = store("r1");
        task(
            &s,
            json!({"as": "ink", "op": "add", "title": "mine", "to": "ink"}),
        );
        assert!(
            woken(&s, "ink").is_empty(),
            "assigning to yourself wakes nobody"
        );
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "cards", "to": "ink"}),
        );
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "unassigned"}),
        );
        assert_eq!(woken(&s, "ink"), ["add"]);
        assert!(woken(&s, "clay").is_empty(), "work for someone else");
        task(
            &s,
            json!({"as": "director", "op": "set", "id": "t3", "to": "clay"}),
        );
        assert_eq!(woken(&s, "clay"), ["set"], "reassigned to clay");
        task(
            &s,
            json!({"as": "director", "op": "set", "id": "t3", "to": "clay", "state": "doing"}),
        );
        assert!(
            woken(&s, "clay").is_empty(),
            "already assigned; a state change is bookkeeping"
        );
    }

    #[test]
    fn rule_2_a_note_from_someone_else_on_my_task() {
        let (s, _t) = store("r2");
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "cards", "to": "ink"}),
        );
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "unassigned"}),
        );
        woken(&s, "ink");
        task(
            &s,
            json!({"as": "ink", "op": "note", "id": "t1", "text": "started"}),
        );
        assert!(woken(&s, "ink").is_empty(), "your own note");
        assert!(
            woken(&s, "director").is_empty(),
            "a note does not wake the creator"
        );
        task(
            &s,
            json!({"as": "director", "op": "note", "id": "t2", "text": "anyone?"}),
        );
        assert!(
            woken(&s, "ink").is_empty(),
            "a note on a task that is not yours"
        );
        task(
            &s,
            json!({"as": "director", "op": "note", "id": "t1", "text": "warmer"}),
        );
        assert_eq!(woken(&s, "ink"), ["note"]);
    }

    #[test]
    fn rule_3_all_my_needs_done_when_the_last_one_is() {
        let (s, _t) = store("r3");
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "plan", "to": "blender"}),
        );
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "lantern", "to": "clay"}),
        );
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "S4", "to": "edit", "needs": ["t1", "t2"]}),
        );
        woken(&s, "edit");
        task(
            &s,
            json!({"as": "blender", "op": "set", "id": "t1", "state": "done"}),
        );
        assert!(woken(&s, "edit").is_empty(), "one of two needs done");
        task(
            &s,
            json!({"as": "clay", "op": "set", "id": "t2", "state": "doing"}),
        );
        assert!(woken(&s, "edit").is_empty(), "a need in progress");
        task(
            &s,
            json!({"as": "clay", "op": "set", "id": "t2", "state": "done"}),
        );
        assert_eq!(woken(&s, "edit"), ["set"], "the last need is done");
        task(
            &s,
            json!({"as": "director", "op": "set", "id": "t3", "needs": ["t1"]}),
        );
        assert!(woken(&s, "edit").is_empty(), "editing needs is bookkeeping");
    }

    #[test]
    fn rule_4_only_the_job_named_by_the_waiter() {
        let (s, _t) = store("r4");
        s.job_ended("shots", "job-000002", "succeeded").unwrap();
        assert!(woken(&s, "blender").is_empty(), "a job nobody named");
        assert!(
            woken_for(&s, "blender", Some("shots:job-000001")).is_empty(),
            "another job of the session"
        );
        s.job_ended("shots", "job-000001", "failed").unwrap();
        assert_eq!(woken_for(&s, "blender", Some("shots:job-000001")), ["job"]);
    }

    #[test]
    fn rule_5_the_creator_hears_done_blocked_and_review_only() {
        let (s, _t) = store("r5");
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "mix", "to": "sound"}),
        );
        for state in ["doing", "open", "cancelled"] {
            task(
                &s,
                json!({"as": "sound", "op": "set", "id": "t1", "state": state}),
            );
            assert!(woken(&s, "director").is_empty(), "{state} wakes nobody");
        }
        let path = std::env::temp_dir();
        s.put(&json!({"as": "sound", "name": "mix", "path": path, "task": "t1"}))
            .unwrap();
        assert!(woken(&s, "director").is_empty(), "an artifact wakes nobody");
        for state in ["blocked", "review", "done"] {
            task(
                &s,
                json!({"as": "sound", "op": "set", "id": "t1", "state": state}),
            );
            assert_eq!(woken(&s, "director"), ["set"], "{state}");
        }
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "own", "to": "director"}),
        );
        task(
            &s,
            json!({"as": "director", "op": "set", "id": "t2", "state": "done"}),
        );
        assert!(woken(&s, "director").is_empty(), "finishing your own task");
    }

    #[test]
    fn a_wait_returns_each_event_once_with_full_cards_and_parent_origins() {
        let (s, _t) = store("cards");
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "intro", "origin": "blender opening instead of the ink title cards, with the music"}),
        );
        task(
            &s,
            json!({"as": "director", "op": "add", "title": "cards", "parent": "t1", "to": "ink", "origin": "title inside the viewport"}),
        );
        let out = s.wait(&json!({"as": "ink"}), &mut || {}).unwrap();
        let card = &out["tasks"][0];
        assert_eq!(card["id"], "t2");
        assert_eq!(card["origins"][0]["origin"], "title inside the viewport");
        assert_eq!(
            card["origins"][1]["origin"],
            "blender opening instead of the ink title cards, with the music",
            "{card}"
        );
        assert!(woken(&s, "ink").is_empty(), "already returned");
        assert_eq!(
            s.wait(&json!({"as": "ink", "timeout_ms": 0}), &mut || {})
                .unwrap()["timed_out"],
            true
        );
    }

    #[test]
    fn a_wait_blocks_until_it_is_woken() {
        let (s, t) = store("block");
        let dir = t.0.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(WAIT_SLICE * 3);
            Store::new(&dir)
                .task(&json!({"as": "director", "op": "add", "title": "x", "to": "ink"}))
                .unwrap();
        });
        let mut ticks = 0;
        let out = s.wait(&json!({"as": "ink"}), &mut || ticks += 1).unwrap();
        writer.join().unwrap();
        assert_eq!(out["events"][0]["kind"], "add");
        assert!(ticks > 0, "it waited");
    }

    #[test]
    fn stale_is_computed_on_read_and_transitive() {
        let (s, _t) = store("stale");
        let p = std::env::temp_dir();
        let put = |name: &str, from: &[&str]| {
            s.put(&json!({"as": "x", "name": name, "path": p, "from": from}))
                .unwrap()
        };
        put("lantern", &[]);
        put("s2", &["lantern"]);
        put("master", &["s2"]);
        assert_eq!(put("lantern", &[])["artifact"], "lantern v2");
        let status = s.status().unwrap().to_string();
        assert!(status.contains("s2 v1 STALE"), "{status}");
        assert!(status.contains("master v1 STALE"), "{status}");
        assert!(!status.contains("lantern v2 STALE"), "{status}");
        put("s2", &["lantern"]);
        let status = s.status().unwrap().to_string();
        assert!(!status.contains("s2 v2 STALE"), "{status}");
        assert!(status.contains("master v1 STALE"), "{status}");
        assert!(
            s.put(&json!({"as": "x", "name": "y", "path": p, "from": ["nothing"]}))
                .is_err()
        );
    }

    #[test]
    fn writes_need_a_role_and_existing_tasks() {
        let (s, _t) = store("errors");
        assert!(s.task(&json!({"op": "add", "title": "x"})).is_err());
        assert!(
            s.task(&json!({"as": "a", "op": "set", "id": "t9", "state": "done"}))
                .is_err()
        );
        assert!(
            s.task(&json!({"as": "a", "op": "add", "title": "x", "needs": ["t1"]}))
                .is_err()
        );
        task(&s, json!({"as": "a", "op": "add", "title": "x"}));
        assert!(
            s.task(&json!({"as": "a", "op": "set", "id": "t1", "state": "finished"}))
                .is_err()
        );
    }
}
