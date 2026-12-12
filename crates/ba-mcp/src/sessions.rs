//! Stateless MCP addresses logical documents, never the stdio connection.
use crate::client::{
    Cancellation, ClientError, RpcClient, SessionClient, SessionClientOptions, fixed_identity,
    is_fixed_socket,
};
use crate::tools::{ToolPolicy, check_session_name, policy};
use ba_spec::{CommandSpec, ResetSpec, SpecRegistry};
use ba_supervisor::{logical, receipt, resolve_runtime_root};
use serde_json::{Value, json};
use std::path::Path;

pub const LIST: &str = "session_list";
pub const GUIDE: &str = r#"No current session. Start with session_reset({session:"film7-shot04"}) or session_open({session:"film7-shot04",path:"/film/04.blend"}). Both create that name or discard its current scene; omit session for a new id. An unnamed foreground reset starts Blender on first use and expires after 10 minutes unused. Pass the returned session to every Blender tool. For parallel edits, create each scene, then script_run once per session. Example: script_run({session,code:"C.scene.frame_set(24); return C.scene.frame_current"}). Inner ba calls inherit the session. Reconnect with session_list({}) and the same id, never open/reset. Use absolute paths. Keep {session,job_id} for job_wait. Reuse request_key only for retries of the same open/reset within 24 h. Save before session_shutdown."#;
pub const ATTACH_GUIDE: &str = "Attach only. Call session_list({}) and pass a running session to each Blender tool. Schema tools can use any running worker. session_open and session_reset replace the current scene; never use them to reconnect. Inside script_run, ba calls inherit its session.";

pub fn list_definition(modern: bool) -> Value {
    let description = if modern {
        "List session ids in this runtime. Reconnect by id, not open/reset."
    } else {
        "List running, pending and parked session ids in this runtime without starting Blender."
    };
    json!({
        "name": LIST,
        "description":description,
        "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
        "outputSchema":{"type":"object","properties":{"sessions":{"type":"array","items":{"type":"string"}},"entries":{"type":"array","items":{"type":"object"}}},"required":["sessions"]},
        "annotations":{"readOnlyHint":true,"openWorldHint":false}
    })
}

pub(crate) fn state(message: String) -> ClientError {
    match message.split_once(": ") {
        Some((code, text))
            if matches!(
                code,
                "SERVER_BUSY"
                    | "JOB_CANCELLED"
                    | "INVALID_STATE"
                    | "OUTCOME_UNKNOWN"
                    | "SESSION_RESTORE_FAILED"
                    | "SESSION_CAPACITY"
                    | "VALIDATION_ERROR"
                    | "NOT_FOUND"
            ) =>
        {
            ClientError::new(code, text)
        }
        _ => ClientError::new("INVALID_STATE", message),
    }
}

pub fn list(options: &SessionClientOptions) -> Result<Value, ClientError> {
    if is_fixed_socket(options) {
        return Ok(json!({"sessions":[fixed_identity(options)?]}));
    }
    let root = resolve_runtime_root(options.runtime_dir.as_deref());
    let mut result = logical::list(&root).map_err(state)?;
    if !options.autostart
        && let Some(entries) = result["entries"].as_array_mut()
    {
        entries.retain(|row| row["state"] == "running");
        result["sessions"] =
            Value::Array(entries.iter().map(|row| row["session"].clone()).collect());
    }
    Ok(result)
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Reply {
    pub value: Value,
    pub session: String,
    pub build: Option<String>,
}

impl Reply {
    fn local(session: String, value: Value) -> Self {
        Self {
            session,
            value,
            build: Some(env!("BA_BUILD_COMMIT").into()),
        }
    }
}

/// CLI bridge. A named CLI invocation shares operation keys and pending state with MCP.
pub fn logical_call(
    options: SessionClientOptions,
    command: &str,
    mut args: Value,
    key: Option<&str>,
) -> Result<Value, ClientError> {
    let registry = SpecRegistry::load_all();
    let spec = registry
        .get(command)
        .ok_or_else(|| ClientError::new("UNKNOWN_COMMAND", command))?;
    args["session"] = json!(options.session_id);
    if let Some(key) = key {
        args["request_key"] = json!(key)
    }
    call(
        &options,
        spec,
        args,
        &Value::Null,
        Cancellation::default(),
        &mut |_| {},
    )
    .map(|r| r.value)
}

fn invalid(msg: impl Into<String>) -> ClientError {
    ClientError::new("VALIDATION_ERROR", msg)
}

pub(crate) fn call(
    base: &SessionClientOptions,
    spec: &CommandSpec,
    mut args: Value,
    meta: &Value,
    cancel: Cancellation,
    progress: &mut dyn FnMut(Value),
) -> Result<Reply, ClientError> {
    let command = spec.name.as_str();
    let creator = policy(command) == ToolPolicy::CreateOrReplace;
    let fixed = is_fixed_socket(base);
    let strict = fixed || !base.autostart;
    let object = args
        .as_object_mut()
        .ok_or_else(|| invalid("Expected arguments object"))?;
    let name = match object.remove("session") {
        Some(Value::String(name)) => {
            check_session_name(&name)?;
            Some(name)
        }
        Some(_) => {
            return Err(invalid(
                "session must be a string matching [A-Za-z0-9][A-Za-z0-9._-]{0,63}",
            ));
        }
        None if policy(command) == ToolPolicy::AnyLive => {
            let id = if fixed {
                fixed_identity(base)?
            } else {
                let root = resolve_runtime_root(base.runtime_dir.as_deref());
                logical::running(&root).map_err(state)?.into_iter().next().ok_or_else(||
                    ClientError::new("NOT_FOUND","Schema lookup needs a running Blender. Use session_list or start one with session_open or a named session_reset."))?
            };
            Some(id)
        }
        None if !creator => return Err(invalid(format!(
            "{} needs session. Pass the id from session_open/session_reset or call session_list.",
            spec.mcp_tool_name()
        ))
        .with_hint(
            "Call session_list to reconnect. Use session_open or session_reset only to start over.",
        )),
        None if strict => {
            return Err(ClientError::new(
                "INVALID_STATE",
                "Autostart is off; supply a running session from session_list.",
            ));
        }
        None => None,
    };
    let key = if creator {
        let key = object.remove("request_key");
        let op = meta.get("baku.dev/operationId");
        if let (Some(a), Some(b)) = (&key, op)
            && a != b
        {
            return Err(invalid("request_key must match baku.dev/operationId"));
        }
        key.as_ref()
            .or(op)
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("request_key must be a string"))
            })
            .transpose()?
    } else {
        None
    };
    // Validate on a copy before allocating. Forward the original so the daemon can
    // still return its normal deprecation notices.
    let mut canonical = args.clone();
    ba_spec::deprecated::canonicalize(command, &mut canonical).map_err(invalid)?;
    ba_spec::coerce_params(&mut canonical, &spec.params_schema);
    ba_spec::check(command, &canonical, &spec.params_schema)
        .map_err(|e| invalid(e.message).with_hint(e.hint).with_details(e.details))?;
    let root = resolve_runtime_root(base.runtime_dir.as_deref());
    let mut pending = if let Some(key) = key {
        match receipt::begin(&root, &key, command, name.as_deref(), &canonical).map_err(state)? {
            receipt::Receipt::Replay(value) => {
                return serde_json::from_value(value).map_err(|e| state(e.to_string()))?;
            }
            receipt::Receipt::Fresh(pending) => Some(pending),
        }
    } else {
        None
    };
    let anonymous = name.is_none();
    let lazy = anonymous && command == "session.reset" && canonical["background"] != true;
    let session = match name {
        Some(name) => name,
        None => logical::reserve(&root, lazy.then_some(&canonical)).map_err(state)?,
    };
    // Lock order is key -> generated-name reservation -> document. Never
    // enter the allocator while holding a document lock: GC locks documents.
    let named_start = creator
        && !strict
        && !anonymous
        && !logical::reserve_name(&root, &session).map_err(state)?;
    let _guard = if !fixed
        && (creator
            || (!command.starts_with("job.")
                && ba_supervisor::parking::is_parked(&root, &session).map_err(state)?)
            || command == "session.shutdown"
            || (!command.starts_with("job.")
                && logical::pending(&root, &session).map_err(state)?.is_some()))
    {
        Some(logical::lock(&root, &session).map_err(state)?)
    } else {
        None
    };
    if cancel.cancelled() {
        if lazy {
            logical::clear(&root, &session).map_err(state)?;
        }
        return Err(ClientError::new(
            "JOB_CANCELLED",
            "Cancelled before dispatch",
        ));
    }
    let result = if lazy {
        let mut value = ResetSpec::from_params(&canonical).result();
        value["state"] = json!("pending");
        value["session"] = json!(session);
        value["expires_at"] = json!(logical::expiry(&root, &session).map_err(state)?);
        if let Some(op) = pending.as_mut() {
            op.sending(&session).map_err(state)?
        }
        Ok(Reply::local(session, value))
    } else {
        let mut options = base.clone();
        options.session_id = session;
        options.autostart = !strict;
        let route = Route {
            root: &root,
            options,
            anonymous,
            named_start,
            cancel,
        };
        route.run(command, args, progress, pending.as_mut())
    };
    if let Some(op) = pending {
        if result.as_ref().is_err_and(|error| !error.may_have_run()) {
            op.discard().map_err(state)?;
            return result;
        }
        let value = serde_json::to_value(&result).map_err(|e| state(e.to_string()))?;
        op.complete(&value).map_err(|e| {
            ClientError::new("OUTCOME_UNKNOWN", e)
                .with_hint("Check session_list and job_list. Do not repeat the mutation.")
        })?;
    }
    result
}

struct Route<'a> {
    root: &'a Path,
    options: SessionClientOptions,
    anonymous: bool,
    named_start: bool,
    cancel: Cancellation,
}

impl Route<'_> {
    fn run(
        mut self,
        command: &str,
        args: Value,
        progress: &mut dyn FnMut(Value),
        receipt: Option<&mut receipt::Pending>,
    ) -> Result<Reply, ClientError> {
        let session = self.options.session_id.clone();
        let fixed = is_fixed_socket(&self.options);
        let creator = policy(command) == ToolPolicy::CreateOrReplace;
        let allow_wake = self.options.autostart && !fixed;
        let restricted = creator && !self.options.autostart;
        let parked =
            !fixed && ba_supervisor::parking::is_parked(self.root, &session).map_err(state)?;
        if !fixed
            && !parked
            && let Some(reason) =
                ba_supervisor::parking::expiry(self.root, &session).map_err(state)?
        {
            if !self.named_start {
                return Err(ClientError::new("NOT_FOUND", reason));
            }
            ba_supervisor::parking::acknowledge_expiry(self.root, &session).map_err(state)?;
        }
        if parked && !command.starts_with("job.") {
            // The manifest can be committed while the previous owner is
            // still shutting down. Do not attach to its retiring socket.
            drop(ba_supervisor::parking::transition(self.root, &session).map_err(state)?);
        }
        if parked && command.starts_with("job.") {
            let value = ba_supervisor::parking::job_streaming(
                self.root, &session, command, &args, progress,
            )
            .map_err(state)?;
            return Ok(Reply::local(session, value));
        }
        if parked && command == "session.shutdown" {
            ba_supervisor::parking::close(self.root, &session).map_err(state)?;
            receipt::close_locked(self.root, &session).map_err(state)?;
            return Ok(Reply::local(
                session.clone(),
                json!({"bye":true,"session_id":session,"exited":true}),
            ));
        }
        let pending = if !fixed {
            logical::pending(self.root, &session).map_err(state)?
        } else {
            None
        };
        if pending.is_some() && command == "session.shutdown" {
            logical::clear(self.root, &session).map_err(state)?;
            receipt::close_locked(self.root, &session).map_err(state)?;
            return Ok(Reply::local(
                session.clone(),
                json!({"bye":true,"session_id":session,"exited":true}),
            ));
        }
        if pending.is_some() && !self.options.autostart {
            return Err(state(
                "Autostart is off; supply a running session from session_list.".into(),
            ));
        }
        // Only a creator or first materialization can bootstrap. Retired generated
        // handles never become a new scene, including when supplied to a creator.
        self.options.autostart &= parked || pending.is_some() || self.anonymous || self.named_start;
        let mut client = SessionClient::new(self.options);
        client.allow_wake(allow_wake);
        if parked {
            client.require_checkpoint();
        }
        client.set_cancellation(self.cancel.clone());
        client.set_unclaimed(self.anonymous);
        if let Some(reset) = pending {
            if command.starts_with("job.") {
                return Err(ClientError::new(
                    "NOT_FOUND",
                    format!("Pending session '{session}' has no jobs."),
                ));
            }
            client.call("session.reset", reset)?;
            logical::clear(self.root, &session).map_err(state)?;
            client.detach();
        }
        // Reserve the operation immediately before sending; a failed
        // connection, admission or startup must not poison a retry.
        if let Some(op) = receipt {
            client.prepare_creator()?;
            // Connection, identity and boot can all outlive the request.
            // Do not create a possible-delivery record for a known cancellation.
            if self.cancel.cancelled() {
                return Err(ClientError::new(
                    "JOB_CANCELLED",
                    "Cancelled before dispatch",
                ));
            }
            op.sending(&session).map_err(state)?;
        }
        let mut value=client.call_streaming(command,args,progress).map_err(|error| {
            if error.code=="NOT_FOUND" && error.details.as_ref().is_some_and(|d| d.get("socket_path").is_some()) {
                if restricted {return state("Autostart is off; supply a running session from session_list.".into())}
                ClientError::new("NOT_FOUND",format!("Session '{session}' is not live or parked. Call session_list to reconnect; use session_open or session_reset only to start over."))
                    .with_hint("Call session_list. To create a new scene, use session_open or session_reset.")
                    .with_details(json!({"session":session}))
            } else {error}
        })?;
        client.detach();
        if creator {
            value["session"] = json!(session)
        }
        if self.anonymous {
            value["unclaimed_idle_secs"] = json!(90)
        }
        if command == "session.shutdown" && !fixed {
            receipt::close_locked(self.root, &session).map_err(state)?;
        }
        Ok(Reply {
            value,
            session,
            build: client.daemon_build(),
        })
    }
}
