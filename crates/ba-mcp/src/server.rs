//! Pure-Rust stdio MCP JSON-RPC 2.0 server.

use crate::client::{Cancellation, ClientError, RpcClient, SessionClientOptions};
use crate::jsonrpc::{
    INVALID_REQUEST, METHOD_NOT_FOUND, ProtocolError, error_response, response_id, result_response,
    valid_request_id,
};
use crate::result::{
    attach_daemon_stale_notice, error_catalog, error_value, format_tool_result, tool_error_result,
    tool_text,
};
use crate::sessions;
use crate::tools::{
    DESCRIBE_TOOL, MAX_TOOL_NAME_LEN, SESSION_TOOL, TASK_TOOLS, ToolIndex, check_session_name,
    describe_value, server_tool_describe, session_tool_definition, task_tool_definitions,
};
use ba_protocol::ErrorCode;
use ba_spec::{CommandSpec, SpecRegistry};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const SERVER_NAME: &str = "baku";
pub const SERVER_VERSION: &str = env!("BA_BUILD_VERSION");

const UNSUPPORTED_VERSION: i64 = -32022;
const STATELESS_VERSION: &str = "2026-07-28";

fn supported_versions() -> Vec<&'static str> {
    std::iter::once(STATELESS_VERSION)
        .chain(SUPPORTED_PROTOCOL_VERSIONS.iter().rev().copied())
        .collect()
}

/// Latest revision negotiated through the legacy initialize handshake.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// What is MCP-specific; [`instructions`] adds the guide's every-route part (`ba guide` without
/// its CLI section).
pub const MCP_INSTRUCTIONS: &str = r#"Baku: titles are commands. In code mode use await tools.baku.<tool>(args) with your configured prefix. ba_describe {"command":"render.frame"} gives types and examples (full:true for details); {"errors":true} lists errors. Results: structuredContent plus JSON text and any images. Errors: isError, code then JSON; code mode throws the text. Use typed JSON. For jobs pass background:true and optional job_name."#;

/// The server's `instructions`: [`MCP_INSTRUCTIONS`], then the guide's every-route part.
pub fn instructions() -> String {
    format!(
        "{MCP_INSTRUCTIONS}\n\n{}",
        ba_spec::guide::core().trim_end()
    )
}

/// Receives `notifications/progress` messages while a tools/call runs.
pub type ProgressSink = Box<dyn FnMut(Value) + Send>;

/// Makes the client for a session name when [`SESSION_TOOL`] switches to it.
pub type ClientFactory = Box<dyn FnMut(&str) -> Box<dyn RpcClient> + Send>;

/// [`SESSION_TOOL`] answered by the server itself (stdio: one binding per process).
struct SessionUse {
    current: String,
    factory: ClientFactory,
    /// Clients of the sessions switched away from, kept so their daemons and jobs keep running.
    parked: HashMap<String, Box<dyn RpcClient>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Era {
    Unselected,
    Legacy,
    Modern,
}

pub struct McpServer {
    client: Option<Box<dyn RpcClient>>,
    tools: Arc<ToolIndex>,
    registry: Arc<ToolIndex>,
    era: Era,
    cancel: Cancellation,
    protocol_version: String,
    instructions: String,
    progress: Option<ProgressSink>,
    output_schema: bool,
    sessions: Option<SessionUse>,
    pub(crate) routing: Option<SessionClientOptions>,
    /// The task system's runtime root and config, while config `tasks` is on ([`TASK_TOOLS`]).
    tasks: Option<(std::path::PathBuf, ba_protocol::BaConfig)>,
}

impl McpServer {
    /// Build a server over the global ba-spec registry.
    pub fn new(client: Box<dyn RpcClient>) -> Self {
        Self::try_new(client, SpecRegistry::load_all())
            .expect("ba-spec registry contains duplicate or invalid MCP tool names")
    }

    pub fn try_new(client: Box<dyn RpcClient>, registry: SpecRegistry) -> Result<Self, String> {
        let tools = ToolIndex::from_registry(&registry)?;
        Ok(Self::with_index(client, tools))
    }

    pub fn with_specs(client: Box<dyn RpcClient>, specs: Vec<CommandSpec>) -> Result<Self, String> {
        let tools = ToolIndex::from_specs(&specs)?;
        Ok(Self::with_index(client, tools))
    }

    fn with_index(client: Box<dyn RpcClient>, tools: ToolIndex) -> Self {
        let tools = Arc::new(tools);
        Self {
            client: Some(client),
            registry: tools.clone(),
            tools,
            era: Era::Unselected,
            cancel: Cancellation::default(),
            protocol_version: DEFAULT_PROTOCOL_VERSION.to_string(),
            instructions: instructions(),
            progress: None,
            output_schema: true,
            sessions: None,
            routing: None,
            tasks: None,
        }
    }

    /// List and answer [`TASK_TOOLS`] over the task store of `runtime_root` (config `tasks`).
    pub fn enable_tasks(
        &mut self,
        runtime_root: std::path::PathBuf,
        config: ba_protocol::BaConfig,
    ) {
        self.tasks = Some((runtime_root, config));
    }

    /// List and answer [`SESSION_TOOL`]: the client drives session `current`; switching parks it
    /// and drives the named session's client (from `factory` on first use) instead.
    pub fn enable_session_use(&mut self, current: &str, factory: ClientFactory) {
        self.sessions = Some(SessionUse {
            current: current.to_string(),
            factory,
            parked: HashMap::new(),
        });
    }

    /// Route daemon progress of tools/call requests that carry
    /// `_meta.progressToken` to `sink` as `notifications/progress`. Transports
    /// without a sink (stdio) drop progress and answer with the final result.
    pub fn set_progress_sink(&mut self, sink: Option<ProgressSink>) {
        self.progress = sink;
    }

    pub fn set_instructions(&mut self, instructions: impl Into<String>) {
        self.instructions = instructions.into();
    }

    /// List each tool's outputSchema in tools/list (the default). Off for direct-MCP
    /// clients that send every tool definition to the model on each step; results
    /// still carry structuredContent and the same JSON as text.
    pub fn set_output_schema(&mut self, enabled: bool) {
        self.output_schema = enabled;
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    pub fn tool_index(&self) -> &ToolIndex {
        &self.tools
    }

    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    pub fn is_initialized(&self) -> bool {
        self.era != Era::Unselected
    }

    pub fn enable_routing(&mut self, options: SessionClientOptions) {
        self.routing = Some(options);
    }

    /// Each pooled call owns its client, progress stream and cancellation. The two
    /// immutable catalogs are shared; there is no shared mutable "current" session.
    pub(crate) fn fork(&self, cancel: Cancellation) -> Self {
        let options = self.routing.clone().expect("modern routing");
        Self {
            client: None,
            registry: self.registry.clone(),
            tools: self.tools.clone(),
            era: Era::Modern,
            cancel,
            protocol_version: self.protocol_version.clone(),
            instructions: self.instructions.clone(),
            progress: None,
            output_schema: self.output_schema,
            sessions: None,
            routing: Some(options),
            tasks: self.tasks.clone(),
        }
    }

    pub fn close(&mut self) {
        if let Some(client) = &mut self.client {
            client.close();
        }
        if let Some(sessions) = self.sessions.as_mut() {
            sessions
                .parked
                .values_mut()
                .for_each(|client| client.close());
        }
    }

    /// Handle one decoded JSON-RPC message. Returns None for notifications.
    pub fn handle_message(&mut self, message: Value) -> Option<Value> {
        if let Err(response) = self.prepare(&message) {
            return Some(response);
        }
        match message {
            Value::Array(items) => {
                if items.is_empty() {
                    return Some(error_response(
                        Value::Null,
                        &ProtocolError::new(INVALID_REQUEST, "empty JSON-RPC batch"),
                    ));
                }
                // JSON-RPC 2.0 §6: batch elements are single requests, never
                // batches, so a nested array is just an invalid element and
                // gets its own Invalid Request response object.
                let mut responses = Vec::new();
                for item in items {
                    if let Some(response) = self.handle_single(item) {
                        responses.push(response);
                    }
                }
                if responses.is_empty() {
                    None
                } else {
                    Some(Value::Array(responses))
                }
            }
            other => self.handle_single(other),
        }
    }

    /// Handle one non-batch JSON-RPC message.
    fn handle_single(&mut self, message: Value) -> Option<Value> {
        match message {
            Value::Object(object) => self.handle_object(object),
            _ => Some(error_response(
                Value::Null,
                &ProtocolError::new(INVALID_REQUEST, "JSON-RPC message must be an object"),
            )),
        }
    }

    fn handle_object(&mut self, object: Map<String, Value>) -> Option<Value> {
        let id = match object.get("id") {
            None => None,
            Some(value) if valid_request_id(value) => Some(value.clone()),
            Some(_) => {
                return Some(error_response(
                    Value::Null,
                    &ProtocolError::new(
                        INVALID_REQUEST,
                        "JSON-RPC 'id' must be a string or number",
                    ),
                ));
            }
        };
        let error_id = response_id(&object);

        if object.get("jsonrpc").is_some_and(|v| v != "2.0")
            || (self.stateless() && !object.contains_key("jsonrpc"))
        {
            return Some(error_response(
                error_id,
                &ProtocolError::new(INVALID_REQUEST, "Unsupported JSON-RPC version"),
            ));
        }

        let method = match object.get("method") {
            Some(Value::String(method)) if !method.is_empty() => method.clone(),
            _ => {
                return Some(error_response(
                    error_id,
                    &ProtocolError::new(INVALID_REQUEST, "Missing or invalid 'method'"),
                ));
            }
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);

        let id = id?;

        match self.dispatch(&method, params) {
            Ok(result) => Some(result_response(id, result)),
            Err(error) => Some(error_response(id, &error)),
        }
    }

    /// Select the wire era on the reader, before any request can be admitted.
    /// A malformed request must neither select a mode nor start a worker.
    pub(crate) fn prepare(&mut self, message: &Value) -> Result<bool, Value> {
        let invalid = |msg: &str| ProtocolError::new(INVALID_REQUEST, msg);
        let Some(object) = message.as_object() else {
            if self.stateless()
                || message.as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        item.pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
                            .is_some()
                            || item["method"] == "server/discover"
                    })
                })
            {
                return Err(error_response(
                    Value::Null,
                    &invalid("Expected a single JSON-RPC request"),
                ));
            }
            return Ok(false);
        };
        let Some(id) = object.get("id") else {
            return Ok(self.stateless());
        };
        if !valid_request_id(id) {
            return Err(error_response(
                Value::Null,
                &invalid("Expected a string or integer request ID"),
            ));
        }
        let err = |e: ProtocolError| error_response(id.clone(), &e);
        let method = message["method"].as_str().unwrap_or_default();
        let modern = self.stateless()
            || method == "server/discover"
            || message["params"]["_meta"]
                .get("io.modelcontextprotocol/protocolVersion")
                .is_some();
        if (modern || object.contains_key("jsonrpc")) && message["jsonrpc"] != "2.0"
            || method.is_empty()
        {
            return Err(err(invalid(
                "Expected jsonrpc: '2.0' and a nonempty method",
            )));
        }
        let params = &message["params"];
        let meta = &params["_meta"];
        let version = meta.get("io.modelcontextprotocol/protocolVersion");
        if meta
            .get("progressToken")
            .is_some_and(|token| !valid_request_id(token))
        {
            return Err(err(ProtocolError::invalid_params(
                "Expected a string or integer progressToken",
            )));
        }
        if method == "initialize" {
            return if self.stateless() || version.is_some() {
                Err(err(invalid("initialize is only for legacy MCP")))
            } else {
                Ok(false)
            };
        }
        if !self.stateless() && version.is_none() && method != "server/discover" {
            if self.era == Era::Legacy || matches!(method, "ping" | "tools/list") {
                return Ok(false);
            }
            return Err(err(ProtocolError::invalid_params(
                "Supply protocolVersion and clientCapabilities in _meta on every stateless request, or initialize legacy MCP first",
            )));
        }
        if self.era == Era::Legacy {
            return Err(err(invalid("Already initialized for legacy MCP")));
        }
        let Some(version) = version.and_then(Value::as_str) else {
            return Err(err(ProtocolError::invalid_params(
                "Expected _meta['io.modelcontextprotocol/protocolVersion'] string",
            )));
        };
        if version != STATELESS_VERSION {
            return Err(err(ProtocolError::new(
                UNSUPPORTED_VERSION,
                "Unsupported protocol version",
            )
            .with_data(
                json!({"requested":version,"supported":supported_versions()}),
            )));
        }
        if !meta["io.modelcontextprotocol/clientCapabilities"].is_object()
            || meta
                .get("io.modelcontextprotocol/clientInfo")
                .is_some_and(|v| !v["name"].is_string() || !v["version"].is_string())
        {
            return Err(err(ProtocolError::invalid_params(
                "Expected _meta clientCapabilities object and optional clientInfo with name and version",
            )));
        }
        if method == "tools/call"
            && (!params["name"]
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.len() <= MAX_TOOL_NAME_LEN)
                || params.get("arguments").is_some_and(|a| !a.is_object()))
        {
            return Err(err(ProtocolError::invalid_params(
                "Expected a tool name and optional arguments object",
            )));
        }
        if self.era == Era::Unselected {
            let Some(options) = &self.routing else {
                return Err(err(invalid("Stateless MCP requires a session router")));
            };
            let strict = !options.autostart || crate::client::is_fixed_socket(options);
            self.tools = Arc::new(self.registry.addressed(strict));
            let guide = if strict {
                sessions::ATTACH_GUIDE
            } else {
                sessions::GUIDE
            };
            self.instructions = format!("{guide}\n\n{}", self.instructions);
            self.era = Era::Modern;
            self.protocol_version = STATELESS_VERSION.into();
        }
        Ok(true)
    }

    fn dispatch(&mut self, method: &str, params: Value) -> Result<Value, ProtocolError> {
        if !self.stateless() {
            if self.era == Era::Unselected
                && !matches!(method, "initialize" | "ping" | "tools/list")
            {
                return Err(ProtocolError::invalid_params("Initialize legacy MCP first"));
            }
            return self.dispatch_method(method, params);
        }
        let mut result = match method {
            "server/discover" => json!({
                "supportedVersions": supported_versions(),
                "capabilities": {"tools": {}},
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION}},
                "instructions": self.instructions,
            }),
            "initialize" => {
                return Err(ProtocolError::new(
                    INVALID_REQUEST,
                    "Already serving stateless MCP",
                ));
            }
            _ => self.dispatch_method(method, params)?,
        };
        result["resultType"] = json!("complete");
        if matches!(method, "server/discover" | "tools/list") {
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
        Ok(result)
    }

    fn stateless(&self) -> bool {
        self.era == Era::Modern
    }

    fn dispatch_method(&mut self, method: &str, params: Value) -> Result<Value, ProtocolError> {
        match method {
            "initialize" => self.initialize(params),
            "ping" => Ok(json!({})),
            "tools/list" => self.list_tools(params),
            "tools/call" => self.call_tool(params),
            _ => Err(ProtocolError::new(
                METHOD_NOT_FOUND,
                format!("Method not found: {method}"),
            )),
        }
    }

    fn initialize(&mut self, params: Value) -> Result<Value, ProtocolError> {
        let object = optional_object(params, "initialize params")?;
        let requested = match object.get("protocolVersion") {
            None | Some(Value::Null) => None,
            Some(Value::String(version)) => Some(version.as_str()),
            Some(_) => {
                return Err(ProtocolError::invalid_params(
                    "'protocolVersion' must be a string",
                ));
            }
        };
        let version = requested
            .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
            .unwrap_or(DEFAULT_PROTOCOL_VERSION)
            .to_string();
        self.protocol_version = version.clone();
        self.era = Era::Legacy;
        let mut instructions = self.instructions.clone();
        if let Some(sessions) = &self.sessions {
            let current = &sessions.current;
            instructions.push_str(&format!(
                r#" Session: '{current}'. Switch with {SESSION_TOOL} {{"name":"film7-shot04"}}."#
            ));
        }
        Ok(json!({
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            "instructions": instructions,
        }))
    }

    fn list_tools(&mut self, params: Value) -> Result<Value, ProtocolError> {
        let object = optional_object(params, "tools/list params")?;
        if let Some(cursor) = object.get("cursor")
            && !cursor.is_null()
            && !cursor.is_string()
        {
            return Err(ProtocolError::invalid_params("'cursor' must be a string"));
        }
        let mut tools = self.tools.definitions();
        if !self.stateless() && self.sessions.is_some() {
            tools.push(session_tool_definition());
        }
        if self.routing.is_some() {
            tools.push(sessions::list_definition(self.stateless()));
        }
        if self.tasks.is_some() {
            tools.extend(task_tool_definitions());
        }
        if !self.output_schema {
            for tool in &mut tools {
                if let Some(tool) = tool.as_object_mut() {
                    tool.remove("outputSchema");
                }
            }
        }
        Ok(json!({"tools": tools}))
    }

    /// The session this server drives, for build-mismatch notices.
    fn current_session(&self) -> &str {
        self.sessions
            .as_ref()
            .map_or("<unknown>", |sessions| sessions.current.as_str())
    }

    fn call_tool(&mut self, params: Value) -> Result<Value, ProtocolError> {
        let object = match params {
            Value::Object(object) => object,
            _ => {
                return Err(ProtocolError::invalid_params(
                    "'params' must be an object with 'name' and optional 'arguments'",
                ));
            }
        };

        let name = match object.get("name") {
            Some(Value::String(name)) if !name.is_empty() => name.as_str(),
            Some(Value::String(_)) => {
                return Err(ProtocolError::invalid_params("'name' must not be empty"));
            }
            _ => {
                return Err(ProtocolError::invalid_params(
                    "'name' must be a non-empty string",
                ));
            }
        };
        if name.len() > MAX_TOOL_NAME_LEN {
            return Err(ProtocolError::invalid_params(format!(
                "tool name is longer than {MAX_TOOL_NAME_LEN} bytes"
            )));
        }

        let args = object.get("arguments");
        if let Some(arguments) = args
            && !arguments.is_object()
        {
            return Err(ProtocolError::invalid_params("Expected arguments object"));
        }
        if let Some(definition) = self.local_definition(name) {
            let mut schema = definition["params_schema"].clone();
            schema["additionalProperties"] = json!(false);
            if let Some(args) = args
                && args.get("session").is_some()
            {
                let hint = if name == "wait" {
                    "Use job:\"shot04:<job_id>\" for an event, or job_wait for the result."
                } else {
                    "Omit session."
                };
                return Ok(tool_error_result(
                    &ClientError::new(
                        "VALIDATION_ERROR",
                        format!("{name} has no session parameter. {hint}"),
                    ),
                    Some(name),
                ));
            }
            if let Err(e) = ba_spec::check(name, args.unwrap_or(&json!({})), &schema) {
                return Ok(tool_error_result(
                    &ClientError::new("VALIDATION_ERROR", e.message)
                        .with_hint(e.hint)
                        .with_details(e.details),
                    Some(name),
                ));
            }
        }
        if name == sessions::LIST
            && let Some(options) = &self.routing
        {
            return Ok(match sessions::list(options) {
                Ok(value) => tool_text(&value),
                Err(error) => tool_error_result(&error, Some(name)),
            });
        }
        if name == DESCRIBE_TOOL {
            return Ok(self.describe(object.get("arguments")));
        }
        if name == SESSION_TOOL && !self.stateless() && self.sessions.is_some() {
            return Ok(self.use_session(object.get("arguments")));
        }
        if self.tasks.is_some() && TASK_TOOLS.contains(&name) {
            let token = object
                .get("_meta")
                .and_then(|meta| meta.get("progressToken"))
                .filter(|token| valid_request_id(token))
                .cloned();
            return Ok(self.call_task(name, object.get("arguments"), token));
        }
        let entry = self.tools.resolve(name).ok_or_else(|| {
            let error = self.unknown_command(name);
            ProtocolError::invalid_params(format!("Unknown tool: {name}"))
                .with_data(error_value(&error, None))
        })?;
        let spec = entry.spec.clone();
        let command = spec.name.clone();

        let arguments = args.cloned().unwrap_or_else(|| json!({}));
        if self.stateless() {
            let original = &self.registry.resolve(name).expect("same registry").spec;
            let options = self.routing.as_ref().expect("modern router");
            let token = object["_meta"].get("progressToken");
            let mut progress = progress_forwarder(token, self.progress.as_mut());
            let target = arguments["session"].as_str().map(str::to_owned);
            let outcome = sessions::call(
                options,
                original,
                arguments,
                &object["_meta"],
                self.cancel.clone(),
                &mut progress,
            );
            return Ok(match outcome {
                Ok(reply) => {
                    let mut tool =
                        crate::result::modern_result(original, &reply.value, &reply.session);
                    attach_daemon_stale_notice(
                        &mut tool,
                        reply.build.as_deref(),
                        env!("BA_BUILD_COMMIT"),
                        &reply.session,
                    );
                    tool
                }
                Err(error) => match target.as_deref() {
                    Some(session) => crate::result::modern_error(&error, &command, session),
                    None => tool_error_result(&error, Some(&command)),
                },
            });
        }
        let client = self.client.as_mut().expect("legacy client");
        let job_id = arguments
            .get("job_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let token = object
            .get("_meta")
            .and_then(|meta| meta.get("progressToken"));
        let outcome = client.call_streaming(
            &command,
            arguments,
            &mut progress_forwarder(token, self.progress.as_mut()),
        );
        match outcome {
            Ok(result) => {
                let build = client.daemon_build();
                let session = self.current_session();
                let mut tool = format_tool_result(&spec, &result, !self.stateless());
                attach_daemon_stale_notice(
                    &mut tool,
                    build.as_deref(),
                    env!("BA_BUILD_COMMIT"),
                    session,
                );
                Ok(tool)
            }
            Err(error) => {
                let error = self.job_elsewhere(&spec.name, job_id, error);
                Ok(tool_error_result(&error, Some(&spec.name)))
            }
        }
    }

    /// A job.* NOT_FOUND for a job id that a session switched away from knows: name that
    /// session and how to switch to it. Job ids are per session, so several may know it; only
    /// sessions whose daemon is still connected are asked (none is started for this).
    fn job_elsewhere(
        &mut self,
        command: &str,
        job_id: Option<String>,
        error: ClientError,
    ) -> ClientError {
        let (Some(job_id), Some(sessions)) = (job_id, self.sessions.as_mut()) else {
            return error;
        };
        if error.code != ErrorCode::NotFound.as_str() || !command.starts_with("job.") {
            return error;
        }
        let mut owners: Vec<String> = sessions
            .parked
            .iter_mut()
            .filter_map(|(name, client)| {
                let known = client.is_open()
                    && client.call("job.status", json!({"job_id": job_id})).is_ok();
                known.then(|| name.clone())
            })
            .collect();
        owners.sort();
        let Some(first) = owners.first() else {
            return error;
        };
        let mut details = error.details.clone().unwrap_or_else(|| json!({}));
        details["session"] = json!(sessions.current);
        details["sessions"] = json!(owners);
        ClientError::new(
            error.code.clone(),
            format!(
                "{} in session '{}'; {job_id} belongs to session {}",
                error.message,
                sessions.current,
                owners
                    .iter()
                    .map(|name| format!("'{name}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
        .with_hint(format!(
            "Switch with {SESSION_TOOL} {{\"name\": \"{first}\"}}, then call {} again.",
            command.replace('.', "_")
        ))
        .with_details(details)
    }

    /// One of [`TASK_TOOLS`]. A blocking wait with a progressToken notifies at once and then every
    /// [`PROGRESS_EVERY`], as a daemon command's keepalives do.
    fn call_task(&mut self, name: &str, arguments: Option<&Value>, token: Option<Value>) -> Value {
        let Some((root, config)) = &self.tasks else {
            return tool_error_result(&self.unknown_command(name), None);
        };
        let args = arguments.cloned().unwrap_or_else(|| json!({}));
        let store = ba_supervisor::tasks::Store::new(root);
        let outcome = match name {
            "task" => store.task(&args),
            "put" => store.put(&args),
            "wait" => {
                let mut sequence = 0u64;
                let mut last: Option<Instant> = None;
                let mut sink = self.progress.as_mut().zip(token);
                store.wait_cancellable(
                    &args,
                    &mut || {
                        let Some((sink, token)) = sink.as_mut() else {
                            return;
                        };
                        if last.is_some_and(|at| at.elapsed() < PROGRESS_EVERY) {
                            return;
                        }
                        last = Some(Instant::now());
                        sequence += 1;
                        sink(progress_notification(
                            token,
                            sequence,
                            &ba_protocol::keepalive(),
                        ));
                    },
                    &|| self.cancel.cancelled(),
                )
            }
            _ => ba_supervisor::tasks::status(root, config),
        };
        match outcome {
            Ok(value) => {
                let text = serde_json::to_string(&value).unwrap_or_else(|_| "null".into());
                json!({"content": [{"type": "text", "text": text}], "structuredContent": value, "isError": false})
            }
            Err(error) => {
                let mut client = ClientError::new(error.code.as_str(), error.message);
                client.fix_hint = error.fix_hint;
                client.details = error.details;
                tool_error_result(&client, Some(name))
            }
        }
    }

    /// [`SESSION_TOOL`]: report or switch the session this server drives.
    fn use_session(&mut self, arguments: Option<&Value>) -> Value {
        let Some(sessions) = self.sessions.as_mut() else {
            return tool_error_result(&self.unknown_command(SESSION_TOOL), None);
        };
        let selected = arguments
            .and_then(|args| args.get("name"))
            .and_then(Value::as_str);
        if let Some(options) = self
            .routing
            .as_ref()
            .filter(|o| crate::client::is_fixed_socket(o))
        {
            return match crate::client::fixed_identity(options) {
                Ok(actual) if selected.is_none_or(|name| name == actual) => {
                    tool_text(&json!({"session":actual}))
                }
                Ok(actual) => tool_error_result(
                    &ClientError::new(
                        "INVALID_STATE",
                        format!(
                            "Fixed socket serves '{actual}', not '{}'.",
                            selected.unwrap_or_default()
                        ),
                    ),
                    None,
                ),
                Err(e) => tool_error_result(&e, None),
            };
        }
        let Some(name) = selected else {
            return tool_text(&json!({"session":sessions.current}));
        };
        if let Err(error) = check_session_name(name) {
            return tool_error_result(&error, None);
        }
        let previous = sessions.current.clone();
        if name != previous {
            let next = match sessions.parked.remove(name) {
                Some(client) => client,
                None => (sessions.factory)(name),
            };
            let parked = self.client.replace(next).expect("legacy client");
            sessions.parked.insert(previous.clone(), parked);
            sessions.current = name.to_string();
        }
        tool_text(&json!({"session": name, "previous": previous}))
    }

    fn local_definition(&self, name: &str) -> Option<Value> {
        match name {
            SESSION_TOOL if self.stateless() || self.sessions.is_none() => None,
            sessions::LIST if self.routing.is_none() => None,
            _ if self.tasks.is_some() && TASK_TOOLS.contains(&name) => {
                crate::tools::task_tool_describe(name)
            }
            _ => server_tool_describe(name, self.stateless()),
        }
    }

    /// Answer [`DESCRIBE_TOOL`] from the registry, without the daemon.
    fn describe(&self, arguments: Option<&Value>) -> Value {
        if arguments.and_then(|arguments| arguments.get("errors")) == Some(&Value::Bool(true)) {
            return tool_text(&error_catalog());
        }
        let command = arguments
            .and_then(|arguments| arguments.get("command"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let full =
            arguments.and_then(|arguments| arguments.get("full")) == Some(&Value::Bool(true));
        let more = |name: &str| {
            format!("More: {DESCRIBE_TOOL} {{\"command\": \"{name}\", \"full\": true}}")
        };
        // Command (x.y) or tool (x_y) names, the server's own tools, script.run's functions
        // (bulk.*), and names with a client's "ba_" server prefix (ba_scene_inspect).
        let lookup = |name: &str| {
            self.tools
                .resolve(name)
                .map(|entry| {
                    if full {
                        describe_value(&entry.spec)
                    } else {
                        ba_spec::describe::short_value(&entry.spec, &more(&entry.spec.name))
                    }
                })
                .or_else(|| {
                    let tool = name.replace('.', "_");
                    self.local_definition(&tool)
                })
                .or_else(|| {
                    let spec = ba_spec::specs::script_functions()
                        .into_iter()
                        .find(|spec| spec.name == name)?;
                    Some(if full {
                        serde_json::to_value(&spec).unwrap_or(Value::Null)
                    } else {
                        ba_spec::describe::short_value(&spec, &more(&spec.name))
                    })
                })
        };
        match lookup(command).or_else(|| command.strip_prefix("ba_").and_then(lookup)) {
            Some(value) => tool_text(&value),
            None => tool_error_result(&self.unknown_command(command), None),
        }
    }

    /// UNKNOWN_COMMAND for a name no tool resolves, with same-prefix suggestions.
    fn unknown_command(&self, command: &str) -> ClientError {
        let prefix = command.split(['.', '_']).next().unwrap_or_default();
        let suggestions: Vec<&str> = self
            .tools
            .entries()
            .iter()
            .filter(|entry| !prefix.is_empty() && entry.spec.name.starts_with(prefix))
            .map(|entry| entry.spec.name.as_str())
            .collect();
        ClientError::new(
            ErrorCode::UnknownCommand.as_str(),
            format!("Unknown command '{command}'"),
        )
        .with_hint(
            "Pass a command or tool name from tools/list, e.g. {\"command\": \"render.frame\"}.",
        )
        .with_details(json!({"command": command, "suggestions": suggestions}))
    }
}

fn progress_forwarder<'a>(
    token: Option<&'a Value>,
    mut sink: Option<&'a mut ProgressSink>,
) -> impl FnMut(Value) + 'a {
    let mut sequence = 0u64;
    let mut last: Option<Instant> = None;
    move |frame| {
        let (Some(token), Some(sink)) = (token, sink.as_mut()) else {
            return;
        };
        if frame.get("keepalive").is_some() && last.is_some_and(|t| t.elapsed() < PROGRESS_EVERY) {
            return;
        }
        last = Some(Instant::now());
        sequence += 1;
        sink(progress_notification(token, sequence, &frame));
    }
}

/// How often a tools/call with a progressToken reports that the daemon still works, when it
/// sends no ProgressEvents (a job.wait, a long render): half the shortest window a client resets
/// on progress, the MCP TypeScript SDK's default request timeout of 60 s (with
/// resetTimeoutOnProgress). Claude Code's stdio idle limit is 30 min; OpenCode and the Python SDK
/// do not reset on progress (12 h and no limit by default).
pub const PROGRESS_EVERY: Duration = Duration::from_secs(30);

/// `progress` is the notification's sequence number, which the spec requires to
/// increase; the daemon's ProgressEvent travels verbatim as `message`, a keepalive as
/// "still running".
fn progress_notification(token: &Value, sequence: u64, event: &Value) -> Value {
    let message = if event.get("keepalive").is_some() {
        "still running".to_string()
    } else {
        serde_json::to_string(event).unwrap_or_default()
    };
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "progressToken": token,
            "progress": sequence,
            "message": message,
        },
    })
}

fn optional_object(params: Value, label: &str) -> Result<Map<String, Value>, ProtocolError> {
    match params {
        Value::Null => Ok(Map::new()),
        Value::Object(object) => Ok(object),
        _ => Err(ProtocolError::invalid_params(format!(
            "{label} must be an object"
        ))),
    }
}
