//! RS-17 acceptance tests for the pure-Rust MCP stdio server.
//!
//! These tests never initialize Blender and never leave a process behind: the
//! command transport is injected, except for one in-process stream-pair framing
//! test, one lazy-client test that points at a missing socket with autostart off,
//! and an in-process fake daemon (a local-socket listener answering ba frames)
//! for modern fixed-socket routing. Modern tests use an isolated temporary root.
//!
//! GPU policy: no test here starts a daemon, initializes a GPU backend, or
//! renders. ImageContent tests use the pre-made 1x1 PNG fixture below. Any
//! future test that needs a real render MUST be #[ignore = "needs GPU; run
//! after training"] so the RTX 5090 stays free for model training.

use ba_mcp::client::{
    BlenderClient, ClientError, RpcClient, SessionClient, SessionClientOptions, launch_config,
    resolve_session_target,
};
use ba_mcp::tools::{DESCRIBE_TOOL, TASK_TOOLS, input_schema, json_types, output_schema};
use ba_mcp::{McpServer, SERVER_NAME, SERVER_VERSION, tool_count};
use ba_protocol::error::{ErrorBody, ErrorCode};
use ba_protocol::{BaConfig, GpuMode, Request, Response, read_frame, write_frame};
use ba_spec::job_options::{JOB_OPTION_KEYS, LONG_RUNNING_COMMANDS, accepts_job_options};
use ba_spec::validate_params;
use ba_spec::{CommandExample, CommandPlane, CommandSpec, SpecRegistry};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn png_bytes() -> Vec<u8> {
    STANDARD.decode(PNG_B64).unwrap()
}

fn temp_dir(tag: &str) -> PathBuf {
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = ba_protocol::transport::test_root()
        .join(format!("ba-mcp-rs17-{tag}-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_spec(name: &str, returns_image: bool, mutating: bool) -> CommandSpec {
    CommandSpec {
        name: name.to_string(),
        category: "test".to_string(),
        summary: format!("Summary for {name}."),
        description: format!("Long description for {name}."),
        side_effects: "None in tests.".to_string(),
        cost_hint: "< 1 ms".to_string(),
        params_schema: json!({
            "type": "object",
            "properties": {"frame": {"type": "integer"}},
            "additionalProperties": false
        }),
        result_schema: json!({"type": "object"}),
        examples: vec![CommandExample {
            params: json!({}),
            note: "Test call".to_string(),
        }],
        mutating,
        scene_write: ba_spec::schema::SceneWrite::Never,
        returns_image,
        plane: CommandPlane::Scene,
    }
}

#[derive(Clone)]
struct FakeClient {
    shared: Arc<Mutex<FakeState>>,
}

struct FakeState {
    calls: Vec<(String, Value)>,
    result: Result<Value, ClientError>,
}

impl FakeClient {
    fn ok(result: Value) -> Self {
        Self {
            shared: Arc::new(Mutex::new(FakeState {
                calls: Vec::new(),
                result: Ok(result),
            })),
        }
    }

    fn err(error: ClientError) -> Self {
        Self {
            shared: Arc::new(Mutex::new(FakeState {
                calls: Vec::new(),
                result: Err(error),
            })),
        }
    }

    fn set_result(&self, result: Value) {
        self.shared.lock().unwrap().result = Ok(result);
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.shared.lock().unwrap().calls.clone()
    }
}

impl RpcClient for FakeClient {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        let mut state = self.shared.lock().unwrap();
        state.calls.push((cmd.to_string(), params));
        state.result.clone()
    }
}

const MODERN: &str = "2026-07-28";
/// A legacy server rejects a tools/call before initialize (invalid params).
const LEGACY_NOT_READY: i64 = -32602;

fn raw_server(client: FakeClient, specs: Vec<CommandSpec>) -> McpServer {
    McpServer::with_specs(Box::new(client), specs).unwrap()
}

/// A legacy server after its initialize handshake.
fn server(client: FakeClient, specs: Vec<CommandSpec>) -> McpServer {
    let mut mcp = raw_server(client, specs);
    initialize_legacy(&mut mcp);
    mcp
}

fn raw_registry(client: FakeClient) -> McpServer {
    McpServer::try_new(Box::new(client), SpecRegistry::load_all()).unwrap()
}

fn initialize_legacy(mcp: &mut McpServer) {
    let response = mcp
        .handle_message(initialize_message(ba_mcp::DEFAULT_PROTOCOL_VERSION))
        .expect("initialize is a request");
    assert!(response["result"]["serverInfo"].is_object(), "{response}");
    let _ = mcp.handle_message(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    assert!(mcp.is_initialized());
}

/// The metadata every modern (2026-07-28) request must carry.
fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientInfo": {"name": "rs17-tests", "version": "0.0.1"},
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

fn modern_request(method: &str, id: i64, params: Value) -> Value {
    let mut params = params;
    if !params.is_object() {
        params = json!({});
    }
    params["_meta"] = modern_meta();
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn modern_call(id: i64, name: &str, arguments: Value) -> Value {
    modern_request(
        "tools/call",
        id,
        json!({"name": name, "arguments": arguments}),
    )
}

fn modern_list(mcp: &mut McpServer) -> Vec<Value> {
    let response = roundtrip(mcp, &[modern_request("tools/list", 1, json!({}))]);
    assert!(response[0]["result"]["tools"].is_array(), "{}", response[0]);
    response[0]["result"]["tools"].as_array().unwrap().clone()
}

fn legacy_list(mcp: &mut McpServer) -> Vec<Value> {
    let response = roundtrip(
        mcp,
        &[json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})],
    );
    assert!(response[0]["result"]["tools"].is_array(), "{}", response[0]);
    response[0]["result"]["tools"].as_array().unwrap().clone()
}

/// Modern routing over an isolated runtime root, with no daemon started.
fn modern_routing(root: &Path) -> SessionClientOptions {
    SessionClientOptions {
        session_id: "main".to_string(),
        runtime_dir: Some(root.to_path_buf()),
        autostart: false,
        respect_env: false,
        ..SessionClientOptions::default()
    }
}

fn modern_server(
    client: FakeClient,
    specs: Vec<CommandSpec>,
    options: SessionClientOptions,
) -> McpServer {
    let mut mcp = raw_server(client, specs);
    mcp.enable_routing(options);
    mcp
}

fn modern_registry(options: SessionClientOptions) -> McpServer {
    let mut mcp = raw_registry(FakeClient::ok(json!({})));
    mcp.enable_routing(options);
    mcp
}

/// Tasks over an isolated root; the GPU slot prefix stays inside it (never ~/.baku).
fn tasks_config(root: &Path) -> BaConfig {
    BaConfig {
        gpu_slot_prefix: Some(root.join("gpu-slot")),
        ..Default::default()
    }
}

/// An in-process fake daemon speaking the ba length-prefixed wire protocol; no Blender, no GPU.
struct FakeDaemon {
    socket: PathBuf,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FakeDaemon {
    /// Answer up to `expected` requests (one connection each) with a ba frame.
    fn start(root: &Path, expected: usize) -> Self {
        let socket = root.join("fake-daemon.sock");
        let listener = ba_protocol::transport::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let log = calls.clone();
        let halted = stop.clone();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut served = 0usize;
            while served < expected && !halted.load(Ordering::Relaxed) && Instant::now() < deadline
            {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        // A routed call authenticates the fixed daemon on the
                        // very same connection before forwarding the real command.
                        for frame in 0..2 {
                            let Ok(Some(request)): Result<Option<Request>, _> =
                                read_frame(&mut stream)
                            else {
                                break;
                            };
                            if frame == 0 {
                                assert_eq!(request.cmd, "session.ping");
                            } else {
                                log.lock()
                                    .unwrap()
                                    .push((request.cmd, request.params.clone()));
                            }
                            let mut response = Response::ok(
                                request.id,
                                json!({"ok":true,"pong":true,"session_id":"hero","echo":request.params}),
                                0.0,
                            );
                            response.build = Some(env!("BA_BUILD_COMMIT").to_string());
                            write_frame(&mut stream, &response).unwrap();
                        }
                        served += 1;
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            socket,
            calls,
            stop,
            handle: Some(handle),
        }
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    fn finish(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn tool<'a>(tools: &'a [Value], name: &str) -> &'a Value {
    tools
        .iter()
        .find(|tool| tool["name"] == name)
        .unwrap_or_else(|| panic!("missing tool {name}"))
}

fn tool_names(tools: &[Value]) -> BTreeSet<String> {
    tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect()
}

fn registry_names() -> BTreeMap<String, CommandSpec> {
    SpecRegistry::load_all()
        .all()
        .into_iter()
        .map(|spec| (spec.mcp_tool_name(), spec.clone()))
        .collect()
}

fn is_creator(command: &str) -> bool {
    matches!(command, "session.open" | "session.reset")
}

fn required_has_session(schema: &Value) -> bool {
    schema["required"]
        .as_array()
        .is_some_and(|required| required.contains(&json!("session")))
}

/// Every registry command is one tool; only session.open/reset may omit the target
/// (unless strict attach), schema.* take any live worker, and no modern catalog offers
/// ba_session_use.
fn check_modern_catalog(
    tools: &[Value],
    specs: &BTreeMap<String, CommandSpec>,
    creation_takes_a_name: bool,
) {
    assert_eq!(
        tool_names(tools).len(),
        tools.len(),
        "tool names are unique"
    );
    let (mut required, mut optional) = (0usize, 0usize);
    for (mcp_name, spec) in specs {
        let tool = tool(tools, mcp_name);
        assert_eq!(tool["title"], spec.name);
        let schema = &tool["inputSchema"];
        let session = &schema["properties"]["session"];
        assert_eq!(session["type"], "string", "{mcp_name}");
        assert_eq!(schema["type"], "object", "{mcp_name}");
        let must_name = match (is_creator(&spec.name), spec.name.starts_with("schema.")) {
            (true, _) => !creation_takes_a_name,
            (false, schema_tool) => !schema_tool,
        };
        assert_eq!(
            required_has_session(schema),
            must_name,
            "{mcp_name}: session is required on every addressed tool; a creation or a schema answer may omit it"
        );
        if must_name {
            required += 1;
            if !is_creator(&spec.name) {
                assert!(
                    session.get("description").is_none(),
                    "{mcp_name}: the session description is repeated on 30 tools, which costs about 450 tokens per session"
                );
            }
        } else {
            optional += 1;
        }
        assert_eq!(
            schema["properties"].get("request_key").is_some(),
            is_creator(&spec.name),
            "{mcp_name}: only creations take a retry key"
        );
        assert_eq!(tool["annotations"]["readOnlyHint"], !spec.mutating);
        assert!(tool.get("_meta").is_none());
        let name = tool["name"].as_str().unwrap();
        assert!(
            name.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')),
            "{name}"
        );
    }
    assert_eq!(required, if creation_takes_a_name { 30 } else { 32 });
    let creations_omitted = if creation_takes_a_name { 2 } else { 0 };
    assert_eq!(
        optional,
        2 + creations_omitted,
        "only schema.search/schema.describe and the two creations may omit a session"
    );
    for local in [DESCRIBE_TOOL, "session_list"] {
        let tool = tool(tools, local);
        assert!(
            tool["inputSchema"]["properties"].get("session").is_none(),
            "{local} takes no session"
        );
    }
    assert!(
        !tool(tools, "session_list")["description"]
            .as_str()
            .unwrap()
            .contains("parked"),
        "stateless MCP parks nothing"
    );
    assert!(
        tools.iter().all(|tool| tool["name"] != "ba_session_use"),
        "ba_session_use is legacy-only"
    );
}

/// The stdout of the stdio transport: the writer moves into the pool, the test keeps a
/// handle to everything it wrote.
#[derive(Clone, Default)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl SharedWriter {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).expect("stdout is UTF-8")
    }
}

impl Write for SharedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Protocol answers in request order, without the stdio transport: hand each message to the
/// server as the reader would (notifications answer nothing).
fn roundtrip(server: &mut McpServer, messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .filter_map(|message| server.handle_message(message.clone()))
        .collect()
}

/// Framing only: the real stdio transport over raw bytes, and the frames it read.
fn serve_bytes(server: &mut McpServer, input: &[u8]) -> (Vec<Value>, usize) {
    let output = SharedWriter::default();
    let handled = ba_mcp::stdio::serve(server, Cursor::new(input.to_vec()), output.clone())
        .expect("serve over memory never fails");
    let replies = output
        .text()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("a JSON reply frame"))
        .collect();
    (replies, handled)
}

fn serve_text(server: &mut McpServer, input: &str) -> Vec<Value> {
    serve_bytes(server, input.as_bytes()).0
}

/// A tool result's structuredContent, checked against its text block: the same
/// JSON on success; on error, a `CODE: ...` line and then the same JSON.
fn text_payload(response: &Value) -> Value {
    let result = &response["result"];
    let text = result["content"][0]["text"].as_str().expect("text content");
    let structured = result["structuredContent"].clone();
    if result["isError"] == true {
        let (line, json) = text.split_once('\n').expect("two lines");
        assert!(line.starts_with(&format!("{}: ", structured["code"].as_str().unwrap())));
        assert_eq!(serde_json::from_str::<Value>(json).unwrap(), structured);
    } else {
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), structured);
    }
    structured
}

fn initialize_message(version: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": {"name": "rs17-tests", "version": "0.0.1"}
        }
    })
}

#[test]
fn modern_stdio_discovers_and_calls_without_a_handshake() {
    let root = temp_dir("modern-handshake");
    let fake = FakeDaemon::start(&root, 1);
    let options = SessionClientOptions {
        session_id: "hero".to_string(),
        runtime_dir: Some(root.clone()),
        socket_path: Some(fake.socket.clone()),
        autostart: false,
        respect_env: false,
        ..SessionClientOptions::default()
    };
    let mut mcp = modern_registry(options);
    let replies = roundtrip(
        &mut mcp,
        &[
            modern_request("server/discover", 1, json!({})),
            modern_request("tools/list", 2, json!({})),
            modern_call(3, "ba_session_use", json!({"name": "other"})),
            modern_call(4, "session_ping", json!({"session": "hero"})),
        ],
    );
    let discover = &replies[0]["result"];
    assert_eq!(discover["supportedVersions"][0], MODERN);
    assert_eq!(
        discover["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        SERVER_NAME
    );
    assert!(
        !discover["instructions"]
            .as_str()
            .unwrap()
            .contains("ba_session_use")
    );
    for reply in &replies[..2] {
        assert_eq!(reply["result"]["resultType"], "complete");
        assert_eq!(reply["result"]["cacheScope"], "private");
        assert_eq!(reply["result"]["ttlMs"], 0);
    }
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "session_ping"));
    assert!(tools.iter().any(|tool| tool["name"] == "session_list"));
    assert!(!tools.iter().any(|tool| tool["name"] == "ba_session_use"));
    // The legacy switch tool is gone from the modern catalog, so it is unknown.
    assert_eq!(replies[2]["error"]["code"], -32602);
    assert_eq!(replies[2]["error"]["data"]["code"], "UNKNOWN_COMMAND");
    assert_eq!(replies[3]["result"]["resultType"], "complete");
    let payload = text_payload(&replies[3]);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["echo"], json!({}));
    assert_eq!(
        fake.calls(),
        vec![("session.ping".to_string(), json!({}))],
        "the routing key is stripped at the envelope"
    );
    fake.finish();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn modern_request_can_skip_discovery_and_rejects_unknown_versions_before_dispatch() {
    let root = temp_dir("modern-skip");
    let mut mcp = modern_registry(modern_routing(&root));
    let ping = |version: &str| {
        let mut request = modern_request("ping", 1, json!({}));
        request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!(version);
        request
    };
    let replies = roundtrip(&mut mcp, &[ping(MODERN), ping("2099-01-01")]);
    assert_eq!(replies[0]["result"]["resultType"], "complete");
    assert_eq!(replies[1]["error"]["code"], -32022);
    assert_eq!(replies[1]["error"]["data"]["requested"], "2099-01-01");
    assert_eq!(replies[1]["error"]["data"]["supported"][0], MODERN);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn initialize_ping_and_protocol_negotiation() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = raw_server(fake.clone(), vec![test_spec("session.ping", false, false)]);

    let responses = roundtrip(
        &mut mcp,
        &[
            initialize_message("2025-11-25"),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": "ping-1", "method": "ping"}),
        ],
    );

    assert_eq!(responses.len(), 2, "notifications must not get a response");
    assert_eq!(responses[0]["jsonrpc"], "2.0");
    assert_eq!(responses[0]["id"], 1);
    let init = &responses[0]["result"];
    assert_eq!(init["protocolVersion"], "2025-11-25");
    assert!(init["capabilities"]["tools"].is_object());
    assert_eq!(init["serverInfo"]["name"], SERVER_NAME);
    assert_eq!(init["serverInfo"]["version"], SERVER_VERSION);
    assert!(init["instructions"].is_string());
    assert_eq!(
        responses[1],
        json!({"jsonrpc": "2.0", "id": "ping-1", "result": {}})
    );
    assert!(mcp.is_initialized());
    assert_eq!(mcp.protocol_version(), "2025-11-25");

    let mut negotiated = raw_server(
        FakeClient::ok(json!({})),
        vec![test_spec("session.ping", false, false)],
    );
    let old = roundtrip(&mut negotiated, &[initialize_message("2024-11-05")]);
    assert_eq!(old[0]["result"]["protocolVersion"], "2024-11-05");

    let mut fallback = raw_server(
        FakeClient::ok(json!({})),
        vec![test_spec("session.ping", false, false)],
    );
    let unknown = roundtrip(&mut fallback, &[initialize_message("1999-01-01")]);
    assert_eq!(
        unknown[0]["result"]["protocolVersion"],
        ba_mcp::DEFAULT_PROTOCOL_VERSION
    );
}

/// The modern catalog is the exhaustive command audit: every registry command is
/// one tool, named once, with only session.open/reset able to omit the target.
/// The slim list is the same catalog without outputSchemas.
#[test]
fn modern_catalog_is_exhaustive_in_full_and_slim_forms() {
    let root = temp_dir("modern-catalog");
    let registry = SpecRegistry::load_all();
    let specs = registry_names();
    assert_eq!(tool_count(), specs.len());
    for spec in registry.all() {
        assert!(
            ba_mcp::tools::classified(&spec.name),
            "unclassified registry command '{}'",
            spec.name
        );
    }

    let mut options = modern_routing(&root);
    options.autostart = true;
    let mut mcp = modern_registry(options.clone());
    let full = modern_list(&mut mcp);
    assert_eq!(
        full.len(),
        specs.len() + 2,
        "commands + ba_describe + session_list"
    );
    check_modern_catalog(&full, &specs, true);
    for tool in &full {
        let name = tool["name"].as_str().unwrap();
        if !matches!(name, DESCRIBE_TOOL | "session_list") {
            assert!(specs.contains_key(name), "unclassified tool '{name}'");
        }
    }
    assert!(full.iter().any(|tool| tool.get("outputSchema").is_some()));

    let mut slim = raw_registry(FakeClient::ok(json!({})));
    slim.set_output_schema(false);
    slim.enable_routing(options);
    let slim = modern_list(&mut slim);
    assert_eq!(tool_names(&full), tool_names(&slim));
    for entry in &slim {
        assert!(
            entry.get("outputSchema").is_none(),
            "{}: slim list has no outputSchema",
            entry["name"]
        );
        let mut full_tool = tool(&full, entry["name"].as_str().unwrap()).clone();
        full_tool.as_object_mut().unwrap().remove("outputSchema");
        assert_eq!(&full_tool, entry);
    }

    // Describe covers catalog tools, including server tools, and not legacy-only ones.
    let replies = roundtrip(
        &mut mcp,
        &[
            modern_call(10, DESCRIBE_TOOL, json!({"command": "session_list"})),
            modern_call(11, DESCRIBE_TOOL, json!({"command": "render.frame"})),
            modern_call(12, DESCRIBE_TOOL, json!({"command": "ba_session_use"})),
        ],
    );
    assert_eq!(replies[0]["result"]["isError"], false);
    assert_eq!(text_payload(&replies[0])["name"], "session_list");
    assert_eq!(text_payload(&replies[1])["name"], "render.frame");
    assert_eq!(text_payload(&replies[2])["code"], "UNKNOWN_COMMAND");

    // A local tool never takes a routing key.
    let reply = roundtrip(
        &mut mcp,
        &[modern_call(
            13,
            "session_list",
            json!({"session": "shot04"}),
        )],
    );
    assert_eq!(reply[0]["result"]["isError"], true);
    assert_eq!(text_payload(&reply[0])["code"], "VALIDATION_ERROR");
    assert!(
        text_payload(&reply[0])["message"]
            .as_str()
            .unwrap()
            .contains("no session parameter"),
        "{}",
        reply[0]
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Task tools are local (no session) and appear only when the task system is on.
#[test]
fn modern_lists_task_tools_only_when_tasks_are_enabled() {
    let root = temp_dir("modern-tasks");
    let mut mcp = modern_registry(modern_routing(&root));
    mcp.enable_tasks(root.clone(), tasks_config(&root));
    let tools = modern_list(&mut mcp);
    for name in TASK_TOOLS {
        let tool = tool(&tools, name);
        assert!(tool["inputSchema"]["properties"].get("session").is_none());
    }

    let replies = roundtrip(
        &mut mcp,
        &[
            modern_call(1, "status", json!({})),
            modern_call(
                2,
                "task",
                json!({"op": "add", "as": "tester", "title": "Ship it"}),
            ),
            modern_call(3, "status", json!({})),
        ],
    );
    let status = text_payload(&replies[0]);
    assert_eq!(status["tasks"], json!([]));
    assert_eq!(status["artifacts"], json!([]));
    assert_eq!(status["jobs"], json!([]));
    assert!(status["gpu"].is_object());
    let card = text_payload(&replies[1]);
    assert_eq!(card["id"], "t1");
    assert_eq!(card["title"], "Ship it");
    assert_eq!(card["state"], "open");
    let status = text_payload(&replies[2]);
    let tasks = status["tasks"].as_array().unwrap();
    assert!(
        tasks
            .iter()
            .any(|line| line.as_str() == Some("t1 [open] unassigned: Ship it")),
        "{tasks:?}"
    );

    // Off: not listed, and a call is an unknown command, not a silent local answer.
    let mut off = modern_registry(modern_routing(&root));
    let tools = modern_list(&mut off);
    assert!(
        tools
            .iter()
            .all(|tool| !TASK_TOOLS.contains(&tool["name"].as_str().unwrap()))
    );
    let reply = roundtrip(&mut off, &[modern_call(4, "task", json!({}))]);
    assert_eq!(reply[0]["error"]["code"], -32602);
    assert_eq!(reply[0]["error"]["data"]["code"], "UNKNOWN_COMMAND");
    let _ = std::fs::remove_dir_all(root);
}

/// Metadata is validated on every request, not only the first; malformed metadata
/// is -32602, an unsupported revision -32022, and neither dispatches a tool.
#[test]
fn modern_validates_request_metadata_on_every_request() {
    let root = temp_dir("modern-metadata");
    let base = FakeClient::ok(json!({}));
    let mut mcp = raw_registry(base.clone());
    mcp.enable_routing(modern_routing(&root));

    let valid = roundtrip(&mut mcp, &[modern_request("server/discover", 1, json!({}))]);
    assert!(valid[0]["result"].is_object(), "{}", valid[0]);

    let mut missing_meta = modern_request(
        "tools/call",
        2,
        json!({"name": "ba_describe", "arguments": {"command": "render.frame"}}),
    );
    missing_meta["params"]
        .as_object_mut()
        .unwrap()
        .remove("_meta");
    let string_meta =
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {"_meta": "x"}});
    let mut no_version = modern_request(
        "tools/call",
        4,
        json!({"name": "ba_describe", "arguments": {}}),
    );
    no_version["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/protocolVersion");
    let mut number_version = modern_request(
        "tools/call",
        5,
        json!({"name": "ba_describe", "arguments": {}}),
    );
    number_version["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!(20260728);
    let mut no_capabilities = modern_request(
        "tools/call",
        6,
        json!({"name": "ba_describe", "arguments": {}}),
    );
    no_capabilities["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/clientCapabilities");
    let mut array_capabilities = modern_request(
        "tools/call",
        7,
        json!({"name": "ba_describe", "arguments": {}}),
    );
    array_capabilities["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] = json!([]);
    let mut bad_client_info = modern_request(
        "tools/call",
        8,
        json!({"name": "ba_describe", "arguments": {}}),
    );
    bad_client_info["params"]["_meta"]["io.modelcontextprotocol/clientInfo"] = json!("rs17");
    let mut old_version = modern_request(
        "tools/call",
        9,
        json!({"name": "ba_describe", "arguments": {}}),
    );
    old_version["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2025-11-25");
    let mut future_version = modern_request(
        "tools/call",
        10,
        json!({"name": "ba_describe", "arguments": {}}),
    );
    future_version["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] =
        json!("2099-01-01");
    let valid_unknown_tool = modern_call(11, "no_such_tool", json!({}));
    let valid_describe = modern_call(12, DESCRIBE_TOOL, json!({"command": "render.frame"}));

    let replies = roundtrip(
        &mut mcp,
        &[
            missing_meta,
            string_meta,
            no_version,
            number_version,
            no_capabilities,
            array_capabilities,
            bad_client_info,
            old_version,
            future_version,
            valid_unknown_tool,
            valid_describe,
        ],
    );
    for reply in &replies[..7] {
        assert_eq!(reply["error"]["code"], -32602, "{}", reply);
    }
    assert_eq!(replies[7]["error"]["code"], -32022);
    assert_eq!(replies[7]["error"]["data"]["requested"], "2025-11-25");
    assert_eq!(replies[8]["error"]["code"], -32022);
    assert_eq!(replies[8]["error"]["data"]["requested"], "2099-01-01");
    assert_eq!(replies[8]["error"]["data"]["supported"][0], MODERN);
    // Valid metadata: dispatch continues normally.
    assert_eq!(replies[9]["error"]["code"], -32602);
    assert_eq!(replies[9]["error"]["data"]["code"], "UNKNOWN_COMMAND");
    assert_eq!(replies[10]["result"]["isError"], false);
    assert_eq!(replies[10]["result"]["resultType"], "complete");
    assert!(base.calls().is_empty());
    assert!(!root.join("sessions").exists() || !has_session_record(&root));

    // The very first request is checked too: a call before any era is selected must
    // not fall through to the legacy client.
    let fresh_base = FakeClient::ok(json!({}));
    let mut fresh = raw_registry(fresh_base.clone());
    fresh.enable_routing(modern_routing(&root));
    let replies = roundtrip(
        &mut fresh,
        &[
            json!({"jsonrpc": "2.0", "id": 20, "method": "tools/call",
                "params": {"name": "session_ping", "arguments": {"session": "hero"}}}),
            json!({"jsonrpc": "2.0", "id": 21, "method": "server/discover", "params": {}}),
        ],
    );
    for reply in &replies {
        assert_eq!(reply["error"]["code"], -32602, "{}", reply);
    }
    assert!(fresh_base.calls().is_empty());
    assert!(!has_session_record(&root));
    let _ = std::fs::remove_dir_all(root);
}

fn has_session_record(root: &Path) -> bool {
    std::fs::read_dir(root.join("sessions"))
        .map(|entries| {
            entries
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        })
        .unwrap_or(false)
}

/// Without enable_routing a modern request must not silently use a single legacy client.
#[test]
fn modern_requests_need_a_router() {
    let root = temp_dir("modern-no-router");
    let base = FakeClient::ok(json!({}));
    let mut mcp = raw_registry(base.clone());
    let replies = roundtrip(
        &mut mcp,
        &[
            modern_request("server/discover", 1, json!({})),
            modern_request("tools/list", 2, json!({})),
            modern_call(3, "session_ping", json!({"session": "hero"})),
        ],
    );
    for reply in &replies {
        assert!(
            reply["error"].is_object(),
            "a modern request without a router must be rejected: {reply}"
        );
    }
    assert!(base.calls().is_empty());
    let _ = std::fs::remove_dir_all(root);
}

/// A fixed socket serves exactly one session; the routing key is stripped at the
/// envelope, and open returns the session to every later call.
#[test]
fn modern_fixed_socket_routes_calls_and_strips_the_session_key() {
    let root = temp_dir("modern-fixed");
    let fake = FakeDaemon::start(&root, 4);
    let options = SessionClientOptions {
        session_id: "hero".to_string(),
        runtime_dir: Some(root.clone()),
        socket_path: Some(fake.socket.clone()),
        autostart: false,
        respect_env: false,
        ..SessionClientOptions::default()
    };
    let mut mcp = modern_server(FakeClient::ok(json!({})), specs(), options);
    let replies = roundtrip(
        &mut mcp,
        &[
            modern_call(1, "session_ping", json!({"session": "hero"})),
            modern_call(
                2,
                "session.open",
                json!({"session": "hero", "path": "/shots/04.blend"}),
            ),
            modern_call(3, "scene_inspect", json!({"session": "hero"})),
            modern_call(4, "session.ping", json!({"session": "hero"})),
            modern_call(5, "session_ping", json!({})),
        ],
    );
    for reply in &replies[..4] {
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        assert_eq!(reply["result"]["resultType"], "complete");
    }
    assert_eq!(text_payload(&replies[1])["session"], "hero");
    assert_eq!(replies[4]["result"]["isError"], true);
    assert_eq!(text_payload(&replies[4])["code"], "VALIDATION_ERROR");
    assert_eq!(
        fake.calls(),
        vec![
            ("session.ping".to_string(), json!({})),
            (
                "session.open".to_string(),
                json!({"path": "/shots/04.blend"})
            ),
            ("scene.inspect".to_string(), json!({})),
            ("session.ping".to_string(), json!({})),
        ]
    );
    fake.finish();
    let _ = std::fs::remove_dir_all(root);
}

fn specs() -> Vec<CommandSpec> {
    SpecRegistry::load_all()
        .all()
        .into_iter()
        .cloned()
        .collect()
}

/// Strict attach (autostart off, or a fixed socket) never creates a session and
/// requires a name on session.open/session.reset.
#[test]
fn modern_fixed_and_no_start_refuse_implicit_creation() {
    let root = temp_dir("modern-strict");
    let specs = registry_names();

    let mut mcp = modern_registry(modern_routing(&root));
    let tools = modern_list(&mut mcp);
    check_modern_catalog(&tools, &specs, false);
    let replies = roundtrip(
        &mut mcp,
        &[
            modern_call(1, "session_open", json!({})),
            modern_call(2, "session_reset", json!({})),
            modern_call(3, "session_list", json!({})),
            modern_call(4, "scene_inspect", json!({})),
            modern_call(5, "scene_inspect", json!({"session": "shot04"})),
            modern_call(6, "scene_inspect", json!({"session": "-bad"})),
            modern_call(7, "scene_inspect", json!({"session": "a".repeat(65)})),
        ],
    );
    // A strict creation with no name is restricted; a missing name on an existing
    // tool or an invalid name is a validation error.
    for reply in [&replies[0], &replies[1]] {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert_eq!(text_payload(reply)["code"], "INVALID_STATE");
        assert!(
            text_payload(reply)["message"]
                .as_str()
                .unwrap()
                .contains("Autostart is off"),
            "{reply}"
        );
    }
    for reply in [&replies[3], &replies[5], &replies[6]] {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert_eq!(text_payload(reply)["code"], "VALIDATION_ERROR");
    }
    assert_eq!(text_payload(&replies[2])["sessions"], json!([]));
    assert_eq!(replies[4]["result"]["isError"], true);
    let gone = text_payload(&replies[4]);
    assert_eq!(gone["code"], "NOT_FOUND", "{gone}");
    assert_eq!(gone["retryable"], false);
    assert!(
        gone["fix_hint"].as_str().unwrap().contains("session_list"),
        "{gone}"
    );
    assert!(!has_session_record(&root));
    assert!(!root.join("sockets").join("hero.sock").exists());

    // A fixed socket names one target, never a generated or a different one.
    let fake = FakeDaemon::start(&root, 4);
    let mut options = modern_routing(&root);
    options.session_id = "hero".to_string();
    options.socket_path = Some(fake.socket.clone());
    let mut mcp = modern_registry(options);
    let tools = modern_list(&mut mcp);
    check_modern_catalog(&tools, &specs, false);
    let replies = roundtrip(
        &mut mcp,
        &[
            modern_call(10, "session_list", json!({})),
            modern_call(11, "session_open", json!({})),
            modern_call(
                12,
                "session_open",
                json!({"session": "other","path":"/film.blend"}),
            ),
            modern_call(13, "session_ping", json!({"session": "other"})),
            modern_call(14, "session_ping", json!({"session": "hero"})),
        ],
    );
    assert_eq!(text_payload(&replies[0])["sessions"], json!(["hero"]));
    assert_eq!(text_payload(&replies[1])["code"], "INVALID_STATE");
    for reply in [&replies[2], &replies[3]] {
        assert_eq!(text_payload(reply)["code"], "INVALID_STATE", "{reply}");
        assert_eq!(text_payload(reply)["session"], "other", "{reply}");
    }
    assert_eq!(replies[4]["result"]["isError"], false, "{}", replies[4]);
    let calls = fake.calls();
    assert!(
        calls
            .iter()
            .all(|(cmd, params)| cmd == "session.ping" && *params == json!({})),
        "only identity probes and the named call reach the daemon: {calls:?}"
    );
    assert!(!calls.is_empty() && calls.len() <= 2, "{calls:?}");
    assert!(!has_session_record(&root), "attach never creates a session");
    fake.finish();
    let _ = std::fs::remove_dir_all(root);
}

/// Legacy keeps connection selection and gains the read-only logical list.
#[test]
fn legacy_catalog_has_no_routing_keys() {
    let root = temp_dir("legacy-catalog");
    let specs = registry_names();
    let mut mcp = raw_registry(FakeClient::ok(json!({})));
    mcp.enable_routing(modern_routing(&root));
    mcp.enable_session_use("main", Box::new(|_| panic!("no switch")));
    mcp.enable_tasks(root.clone(), tasks_config(&root));
    initialize_legacy(&mut mcp);
    let tools = legacy_list(&mut mcp);
    assert_eq!(
        tools.len(),
        specs.len() + 3 + TASK_TOOLS.len(),
        "commands + ba_describe + session_list + ba_session_use + task tools"
    );
    for (mcp_name, spec) in &specs {
        let tool = tool(&tools, mcp_name);
        assert_eq!(tool["title"], spec.name);
        assert!(
            tool["inputSchema"]["properties"].get("session").is_none(),
            "{mcp_name}: legacy has no routing key"
        );
    }
    assert!(tools.iter().any(|tool| tool["name"] == "ba_session_use"));
    // Legacy lists without changing its selected session.
    let list = tool(&tools, "session_list");
    let description = list["description"].as_str().unwrap();
    assert!(
        description.contains("without starting Blender"),
        "{description}"
    );
    assert!(list["inputSchema"]["properties"].get("session").is_none());
    let mut stateless = modern_registry(modern_routing(&root));
    let stateless = modern_list(&mut stateless);
    let stateless = tool(&stateless, "session_list")["description"]
        .as_str()
        .unwrap();
    assert_ne!(description, stateless, "legacy has its own session_list");

    for name in TASK_TOOLS {
        assert!(tools.iter().any(|tool| tool["name"] == name));
    }
    let _ = std::fs::remove_dir_all(root);
}

/// Legacy is stateful: a call before initialize is refused, while a plain ping, a
/// tools/list or a frame without "jsonrpc" already answer; a stray initialized
/// notification does not count, and answers keep request order.
#[test]
fn legacy_answers_ping_and_list_but_no_calls_before_initialize() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = raw_server(fake.clone(), vec![test_spec("session.ping", false, false)]);
    let pre = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "session_ping", "arguments": {}}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
            json!({"id": 4, "method": "tools/list"}),
        ],
    );
    assert!(pre[0]["result"]["tools"].is_array(), "{}", pre[0]);
    assert_eq!(pre[1]["error"]["code"], LEGACY_NOT_READY);
    assert_eq!(
        pre[2]["result"],
        json!({}),
        "ping is allowed before initialize"
    );
    assert!(
        pre[3]["result"]["tools"].is_array(),
        "a legacy frame without jsonrpc answers: {}",
        pre[3]
    );
    assert!(!mcp.is_initialized());
    assert!(fake.calls().is_empty(), "nothing mutating runs");

    let _ = mcp.handle_message(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let still = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "session_ping", "arguments": {}}}),
        ],
    );
    assert_eq!(still[0]["error"]["code"], LEGACY_NOT_READY);

    let ready = roundtrip(
        &mut mcp,
        &[
            initialize_message("2025-11-25"),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "session_ping", "arguments": {}}}),
        ],
    );
    assert_eq!(ready.len(), 3, "the notification has no response");
    assert_eq!(ready[0]["id"], 1);
    assert_eq!(ready[1]["id"], 6);
    assert_eq!(ready[2]["id"], 7);
    assert_eq!(fake.calls(), vec![("session.ping".to_string(), json!({}))]);
}

/// The stateless session guide is the stateless route's: a legacy client pays nothing for
/// text about retry keys, stateless metadata or the 2026-07-28 revision it cannot use.
#[test]
fn legacy_instructions_leave_out_the_stateless_guide() {
    let root = temp_dir("legacy-instructions");
    let replies = roundtrip(
        &mut raw_registry(FakeClient::ok(json!({}))),
        &[initialize_message(ba_mcp::DEFAULT_PROTOCOL_VERSION)],
    );
    let legacy = replies[0]["result"]["instructions"]
        .as_str()
        .expect("legacy instructions")
        .to_string();
    let lower = legacy.to_lowercase();
    for marker in ["request_key", "2026-07-28", "stateless"] {
        assert!(
            !lower.contains(marker),
            "legacy instructions mention {marker}: {legacy}"
        );
    }
    let mut modern = modern_registry(modern_routing(&root));
    let replies = roundtrip(
        &mut modern,
        &[modern_request("server/discover", 1, json!({}))],
    );
    let modern = replies[0]["result"]["instructions"].as_str().unwrap();
    assert!(
        modern.len() > legacy.len(),
        "the stateless route carries its own session guide: {modern}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// The epoch is chosen once: modern requests on a legacy server are refused, and
/// initialize cannot arrive after a server has already served modern requests.
#[test]
fn eras_do_not_mix() {
    let root = temp_dir("eras");
    let specs = registry_names();
    // A legacy server (no router) refuses modern requests in the same process.
    let mut mcp = raw_registry(FakeClient::ok(json!({"pong": true})));
    initialize_legacy(&mut mcp);
    let tools = legacy_list(&mut mcp);
    check_legacy_has_no_session(&tools, &specs);
    let replies = roundtrip(
        &mut mcp,
        &[
            modern_request("server/discover", 2, json!({})),
            modern_call(3, "session_ping", json!({"session": "hero"})),
        ],
    );
    assert!(
        replies.iter().all(|reply| reply["error"].is_object()),
        "{replies:?}"
    );

    let mut modern = modern_registry(modern_routing(&root));
    let replies = roundtrip(
        &mut modern,
        &[
            modern_request("server/discover", 1, json!({})),
            initialize_message(ba_mcp::DEFAULT_PROTOCOL_VERSION),
            modern_request("tools/list", 3, json!({})),
        ],
    );
    assert!(
        replies[1]["error"].is_object(),
        "initialize cannot follow modern: {}",
        replies[1]
    );
    assert!(replies[2]["result"]["tools"].is_array());
    let _ = std::fs::remove_dir_all(root);
}

fn check_legacy_has_no_session(tools: &[Value], specs: &BTreeMap<String, CommandSpec>) {
    for name in specs.keys() {
        assert!(
            tool(tools, name)["inputSchema"]["properties"]
                .get("session")
                .is_none(),
            "{name}: legacy has no routing key"
        );
    }
}

/// Modern JSON-RPC has no batches: reject one before any tool runs.
#[test]
fn modern_rejects_batches_before_any_side_effect() {
    let root = temp_dir("modern-batch");
    let fake = FakeDaemon::start(&root, 0);
    let options = SessionClientOptions {
        session_id: "hero".to_string(),
        runtime_dir: Some(root.clone()),
        socket_path: Some(fake.socket.clone()),
        autostart: false,
        respect_env: false,
        ..SessionClientOptions::default()
    };
    let mut mcp = modern_server(FakeClient::ok(json!({})), specs(), options);
    let batch = json!([
        modern_call(1, "session_ping", json!({"session": "hero"})),
        modern_request("tools/list", 2, json!({})),
    ]);
    let replies = roundtrip(&mut mcp, &[batch]);
    assert_eq!(replies.len(), 1);
    assert!(replies[0]["error"].is_object(), "{}", replies[0]);
    assert!(fake.calls().is_empty());
    fake.finish();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tools_list_is_generated_from_registry() {
    let registry = SpecRegistry::load_all();
    let specs: Vec<CommandSpec> = registry.all().into_iter().cloned().collect();
    assert_eq!(tool_count(), specs.len());
    let by_mcp: BTreeMap<String, CommandSpec> = specs
        .iter()
        .map(|spec| (spec.mcp_tool_name(), spec.clone()))
        .collect();

    let fake = FakeClient::ok(json!({}));
    let mut mcp = McpServer::try_new(Box::new(fake), registry).unwrap();
    mcp.enable_routing(SessionClientOptions {
        autostart: false,
        respect_env: false,
        ..Default::default()
    });
    initialize_legacy(&mut mcp);
    let responses = roundtrip(
        &mut mcp,
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    assert_eq!(responses.len(), 1);
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(
        tools.len(),
        specs.len() + 2,
        "one tool per command plus ba_describe and session_list"
    );
    assert!(tools.iter().any(|tool| tool["name"] == DESCRIBE_TOOL));
    assert!(tools.iter().any(|tool| tool["name"] == "session_list"));
    let tools = &tools[..specs.len()];
    assert!(
        !tools.is_empty(),
        "the registry always exposes session.* commands"
    );

    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "tools/list must be deterministic");
    let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "tool names must be unique");
    assert!(unique.contains("session_ping"));

    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(name.len() <= 128);
        assert!(
            name.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        );
        let spec = by_mcp.get(name).expect("tool maps back to a spec");
        assert_eq!(tool["title"], spec.name);
        assert_eq!(tool["description"], spec.summary);
        assert_eq!(tool["inputSchema"], input_schema(spec));
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["outputSchema"], output_schema(spec));
        assert_eq!(tool["annotations"]["readOnlyHint"], !spec.mutating);
        assert_eq!(tool["annotations"]["openWorldHint"], false);
        assert!(
            tool.get("_meta").is_none(),
            "long metadata lives in ba_describe"
        );
    }
}

/// `--no-output-schema` (McpServer::set_output_schema(false)) drops only the
/// outputSchemas from tools/list; tools/call results keep structuredContent.
#[test]
fn output_schema_can_be_left_out_of_tools_list() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = raw_registry(fake.clone());
    initialize_legacy(&mut mcp);
    let with = legacy_list(&mut mcp);

    let mut slim = raw_registry(fake);
    slim.set_output_schema(false);
    initialize_legacy(&mut slim);
    let responses = roundtrip(
        &mut slim,
        &[
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "session_ping", "arguments": {}}}),
        ],
    );
    let without = legacy_list(&mut slim);
    assert_eq!(with.len(), without.len());
    for (a, b) in with.iter().zip(&without) {
        assert!(a["outputSchema"].is_object());
        assert!(b.get("outputSchema").is_none());
        let mut a = a.clone();
        a.as_object_mut().unwrap().remove("outputSchema");
        assert_eq!(&a, b);
    }
    assert_eq!(text_payload(&responses[0]), json!({"pong": true}));
}

/// Every outputSchema is a plain JSON Schema 2020-12 object schema (no $ref); a
/// root `anyOf` exactly on the tools that accept the job options (all but job_*).
#[test]
fn every_output_schema_is_plain_json_schema_2020_12() {
    let mut errs = Vec::new();
    for tool in ba_mcp::tool_definitions() {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["outputSchema"];
        assert_eq!(schema["type"], "object", "{name}");
        assert!(!schema.to_string().contains("\"$ref\""), "{name}");
        check_2020_12(schema, name, &mut errs);
        let job = SpecRegistry::find_command(tool["title"].as_str().unwrap_or_default())
            .is_some_and(|spec| accepts_job_options(&spec.name));
        assert_eq!(schema.get("anyOf").is_some(), job, "{name}");
        assert!(
            schema.get("oneOf").is_none() && schema.get("allOf").is_none(),
            "{name}"
        );
    }
    assert!(errs.is_empty(), "{errs:#?}");
}

/// A background call's job acceptance (as server.rs submit_job answers) is valid
/// structuredContent for every job-accepting tool, also the ones whose inputSchema
/// does not list the job options. Real results are checked against the projection
/// in ba-commands' spec_result_schema.
#[test]
fn output_schemas_accept_the_job_acceptance_on_every_job_accepting_tool() {
    let accepted = |cmd: &str| json!({"accepted": true, "background": true, "job_id": "job-000001", "cmd": cmd, "state": "queued", "hint": "Call job.wait"});
    let registry = SpecRegistry::load_all();
    let mut checked = 0;
    for spec in registry.all() {
        let errs = validate_params(&accepted(&spec.name), &output_schema(spec));
        assert_eq!(
            errs.is_empty(),
            accepts_job_options(&spec.name),
            "{}: {errs:?}",
            spec.name
        );
        checked += 1;
    }
    assert!(checked > LONG_RUNNING_COMMANDS.len());

    // scene_inspect does not list background, but a background call through the server
    // still returns structuredContent that validates against its outputSchema.
    let fake = FakeClient::ok(accepted("scene.inspect"));
    let mut mcp = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all()).unwrap();
    initialize_legacy(&mut mcp);
    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "scene_inspect", "arguments": {"background": true}}}),
        ],
    );
    let tool = responses[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "scene_inspect")
        .unwrap()
        .clone();
    assert!(tool["inputSchema"]["properties"]["background"].is_null());
    let structured = text_payload(&responses[1]);
    assert_eq!(structured["job_id"], "job-000001");
    let errs = validate_params(&structured, &tool["outputSchema"]);
    assert!(errs.is_empty(), "{errs:?}");
    assert_eq!(
        fake.calls(),
        vec![("scene.inspect".to_string(), json!({"background": true}))]
    );
}

/// The spec's root properties, with root anyOf/oneOf branch properties folded in.
fn spec_root_properties(schema: &Value) -> BTreeMap<String, Value> {
    let mut props: BTreeMap<String, Value> = BTreeMap::new();
    let mut add = |node: &Value| {
        for (key, value) in node["properties"].as_object().into_iter().flatten() {
            props.entry(key.clone()).or_insert_with(|| value.clone());
        }
    };
    add(schema);
    for combinator in ["anyOf", "oneOf"] {
        schema[combinator]
            .as_array()
            .into_iter()
            .flatten()
            .for_each(&mut add);
    }
    props
}

fn types_cover(spec: &Value, mcp: &Value) -> bool {
    let wanted = json_types(spec);
    let offered = json_types(mcp);
    offered.is_empty()
        || wanted.iter().all(|t| {
            offered.contains(t) || (t == "integer" && offered.iter().any(|o| o == "number"))
        })
}

/// Every property of `spec` is in `mcp` with a type at least as wide, unless
/// `mcp` collapsed this repeated subschema (or tuple) to its type.
fn check_coverage(spec: &Value, mcp: &Value, path: &str, errs: &mut Vec<String>) {
    if !types_cover(spec, mcp) {
        errs.push(format!(
            "{path}: type {:?} not covered by {:?}",
            json_types(spec),
            json_types(mcp)
        ));
    }
    let collapsed = ["properties", "items", "anyOf", "additionalProperties"]
        .iter()
        .all(|key| mcp.get(key).is_none());
    if collapsed {
        return;
    }
    for (key, value) in spec["properties"].as_object().into_iter().flatten() {
        match mcp["properties"].get(key) {
            Some(found) => check_coverage(value, found, &format!("{path}.{key}"), errs),
            None => errs.push(format!("{path}.{key}: missing")),
        }
    }
    for key in ["items", "additionalProperties"] {
        if spec[key].is_object() {
            check_coverage(&spec[key], &mcp[key], &format!("{path}[{key}]"), errs);
        }
    }
    let branches = |node: &Value| -> Vec<Value> {
        ["anyOf", "oneOf"]
            .iter()
            .flat_map(|c| node[*c].as_array().cloned().unwrap_or_default())
            .collect()
    };
    let (spec_branches, mcp_branches) = (branches(spec), branches(mcp));
    if spec_branches.len() != mcp_branches.len() {
        errs.push(format!(
            "{path}: {} branches, MCP has {}",
            spec_branches.len(),
            mcp_branches.len()
        ));
    }
    for (index, (s, m)) in spec_branches.iter().zip(&mcp_branches).enumerate() {
        check_coverage(s, m, &format!("{path}|{index}"), errs);
    }
}

#[test]
fn every_spec_param_is_in_the_mcp_schema_with_a_compatible_type() {
    let mut errs = Vec::new();
    for spec in SpecRegistry::load_all().all() {
        let schema = input_schema(spec);
        let props = &schema["properties"];
        for (key, value) in spec_root_properties(&spec.params_schema) {
            if JOB_OPTION_KEYS.contains(&key.as_str()) {
                continue;
            }
            match props.get(&key) {
                Some(found) => {
                    check_coverage(&value, found, &format!("{}.{key}", spec.name), &mut errs)
                }
                None => errs.push(format!("{}.{key}: missing", spec.name)),
            }
        }
        let long = LONG_RUNNING_COMMANDS.contains(&spec.name.as_str());
        for key in ["background", "job_name"] {
            assert_eq!(props[key].is_object(), long, "{}.{key}", spec.name);
        }
    }
    assert!(errs.is_empty(), "{errs:#?}");
}

#[test]
fn mcp_schemas_accept_every_documented_example() {
    for spec in SpecRegistry::load_all().all() {
        let schema = input_schema(spec);
        for example in &spec.examples {
            let errs = validate_params(&example.params, &schema);
            assert!(
                errs.is_empty(),
                "{}: {} rejected: {errs:?}",
                spec.name,
                example.params
            );
        }
    }
}

/// A value the MCP schema allows, using every listed property.
fn sample(schema: &Value) -> Value {
    if let Some(value) = schema.get("const") {
        return value.clone();
    }
    if let Some(value) = schema["enum"].as_array().and_then(|values| values.first()) {
        return value.clone();
    }
    if let Some(first) = schema["anyOf"]
        .as_array()
        .and_then(|branches| branches.first())
    {
        return sample(first);
    }
    let kind = json_types(schema)
        .into_iter()
        .find(|t| t != "null")
        .unwrap_or_default();
    let low = |key: &str| schema[key].as_f64();
    match kind.as_str() {
        "boolean" => json!(true),
        "integer" => json!(
            low("minimum")
                .or(low("exclusiveMinimum").map(|x| x + 1.0))
                .unwrap_or(1.0) as i64
        ),
        "number" => json!(
            low("minimum")
                .or(low("exclusiveMinimum").map(|x| x + 0.5))
                .unwrap_or(1.0)
        ),
        "string" => json!("x"),
        "array" => {
            let count = schema["minItems"].as_u64().unwrap_or(1).max(1);
            Value::Array((0..count).map(|_| sample(&schema["items"])).collect())
        }
        "object" => Value::Object(
            schema["properties"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(key, value)| (key.clone(), sample(value)))
                .collect(),
        ),
        _ => json!(1),
    }
}

#[test]
fn all_param_calls_built_from_mcp_schemas_pass_daemon_validation() {
    let registry = SpecRegistry::load_all();
    for name in [
        "render.frame",
        "render.sequence",
        "bake.physics",
        "script.run",
        "camera.project",
        "scene.inspect",
    ] {
        let spec = registry.get(name).unwrap();
        let schema = input_schema(spec);
        let params = sample(&schema);
        assert_eq!(
            params.as_object().unwrap().len(),
            schema["properties"].as_object().unwrap().len()
        );
        let errs = validate_params(&params, &spec.params_schema);
        assert!(
            errs.is_empty(),
            "{name}: {params} rejected by the daemon schema: {errs:?}"
        );
    }
}

/// Checks a projected schema node against the JSON Schema 2020-12 meta-schema for
/// the keywords the projection emits, and rejects any other keyword (draft-4 tuple
/// `items`, boolean `exclusiveMinimum`, `definitions`, ...).
fn check_2020_12(node: &Value, path: &str, errs: &mut Vec<String>) {
    const TYPES: [&str; 7] = [
        "null", "boolean", "object", "array", "number", "integer", "string",
    ];
    let Some(object) = node.as_object() else {
        errs.push(format!("{path}: schema must be an object, got {node}"));
        return;
    };
    for (key, value) in object {
        let at = format!("{path}.{key}");
        let ok = match key.as_str() {
            "type" => match value {
                Value::String(t) => TYPES.contains(&t.as_str()),
                Value::Array(ts) => {
                    !ts.is_empty()
                        && ts
                            .iter()
                            .all(|t| t.as_str().is_some_and(|t| TYPES.contains(&t)))
                }
                _ => false,
            },
            "enum" => value.as_array().is_some_and(|v| !v.is_empty()),
            "required" => value
                .as_array()
                .is_some_and(|v| v.iter().all(Value::is_string)),
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => value.is_number(),
            "minItems" | "maxItems" => value.is_u64(),
            "description" => value.is_string(),
            "const" | "default" => true,
            "properties" => {
                for (name, prop) in value.as_object().into_iter().flatten() {
                    check_2020_12(prop, &format!("{at}.{name}"), errs);
                }
                value.is_object()
            }
            "items" | "additionalProperties" => {
                check_2020_12(value, &at, errs);
                true
            }
            "anyOf" => {
                for (index, branch) in value.as_array().into_iter().flatten().enumerate() {
                    check_2020_12(branch, &format!("{at}[{index}]"), errs);
                }
                value.as_array().is_some_and(|v| !v.is_empty())
            }
            _ => false,
        };
        if !ok {
            errs.push(format!("{at}: not valid JSON Schema 2020-12 here: {value}"));
        }
    }
}

#[test]
fn every_input_schema_is_plain_json_schema_2020_12() {
    let mut errs = Vec::new();
    for tool in ba_mcp::tool_definitions() {
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{}", tool["name"]);
        for combinator in ["anyOf", "oneOf", "allOf"] {
            assert!(
                schema.get(combinator).is_none(),
                "{}: root {combinator}",
                tool["name"]
            );
        }
        check_2020_12(schema, tool["name"].as_str().unwrap(), &mut errs);
    }
    assert!(errs.is_empty(), "{errs:#?}");
}

#[test]
fn ba_describe_serves_the_full_spec_without_the_daemon() {
    let fake = FakeClient::ok(json!({}));
    let mut mcp = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all()).unwrap();
    initialize_legacy(&mut mcp);
    let describe = |id: i64, command: &str| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": DESCRIBE_TOOL, "arguments": {"command": command, "full": true}}});
    let responses = roundtrip(
        &mut mcp,
        &[
            describe(1, "render.frame"),
            describe(2, "render_frame"),
            describe(3, "render.nope"),
        ],
    );
    let spec = SpecRegistry::find_command("render.frame").unwrap();
    for response in &responses[..2] {
        assert_eq!(response["result"]["isError"], false);
        let described = text_payload(response);
        assert_eq!(described["name"], "render.frame");
        assert_eq!(described["mcp_name"], "render_frame");
        assert_eq!(described["params_schema"], spec.params_schema);
        assert_eq!(described["description"], spec.description);
    }
    assert_eq!(responses[2]["result"]["isError"], true);
    let error = text_payload(&responses[2]);
    assert_eq!(error["code"], "UNKNOWN_COMMAND");
    assert!(
        error["details"]["suggestions"]
            .as_array()
            .unwrap()
            .contains(&json!("render.frame"))
    );
    assert!(
        fake.calls().is_empty(),
        "ba_describe never reaches the daemon"
    );
}

/// Without full, ba_describe answers the short form: signature, summary, one example and how
/// to get the full form, as `ba describe X --json` prints it.
#[test]
fn ba_describe_answers_the_short_form_by_default() {
    let fake = FakeClient::ok(json!({}));
    let mut mcp = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all()).unwrap();
    initialize_legacy(&mut mcp);
    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": DESCRIBE_TOOL, "arguments": {"command": "camera.fit"}}}),
        ],
    );
    assert_eq!(responses[0]["result"]["isError"], false);
    let short = text_payload(&responses[0]);
    assert_eq!(short["name"], "camera.fit");
    assert!(short["signature"].is_string());
    assert!(short.get("params_schema").is_none());
    assert_eq!(responses[0]["result"]["structuredContent"], short);
}

/// ba_describe {"errors": true} lists the error codes, typed by the tool's outputSchema.
#[test]
fn ba_describe_lists_error_codes() {
    let fake = FakeClient::ok(json!({}));
    let mut mcp = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all()).unwrap();
    initialize_legacy(&mut mcp);
    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": DESCRIBE_TOOL, "arguments": {"errors": true}}}),
        ],
    );
    assert_eq!(responses[0]["result"]["isError"], false);
    let catalog = &responses[0]["result"]["structuredContent"];
    assert_eq!(*catalog, ba_mcp::result::error_catalog());
    let codes: Vec<&str> = catalog["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"VALIDATION_ERROR") && codes.contains(&"CONNECTION_ERROR"));
    assert!(fake.calls().is_empty());
}

/// ba_describe also describes the server's own tools, and takes names with a client's "ba_"
/// prefix as agents see them in their tool list.
#[test]
fn ba_describe_serves_server_tools_and_prefixed_names() {
    let fake = FakeClient::ok(json!({}));
    let mut mcp = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all()).unwrap();
    mcp.enable_session_use("hero", Box::new(|_| Box::new(FakeClient::ok(json!({})))));
    initialize_legacy(&mut mcp);
    let describe = |id: i64, command: &str| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": DESCRIBE_TOOL, "arguments": {"command": command}}});
    let names = [
        "ba_session_use",
        "ba.session_use",
        "ba_ba_session_use",
        "ba_describe",
        "ba_render_frame",
    ];
    let messages: Vec<Value> = names
        .iter()
        .enumerate()
        .map(|(i, name)| describe(i as i64, name))
        .collect();
    let responses = roundtrip(&mut mcp, &messages);
    let schema = ba_mcp::tools::describe_output_schema();
    for (name, response) in names.iter().zip(&responses) {
        assert_eq!(response["result"]["isError"], false, "{name}: {response}");
        let described = text_payload(response);
        assert!(validate_params(&described, &schema).is_empty(), "{name}");
    }
    let session = text_payload(&responses[0]);
    assert_eq!(session["name"], "ba_session_use");
    assert_eq!(session["answered_by"], "mcp_server");
    assert_eq!(session["mutating"], true);
    assert!(session["params_schema"]["properties"]["name"].is_object());
    assert_eq!(text_payload(&responses[1]), session);
    assert_eq!(text_payload(&responses[2]), session);
    assert_eq!(text_payload(&responses[3])["mutating"], false);
    assert_eq!(text_payload(&responses[4])["name"], "render.frame");
    assert!(fake.calls().is_empty());
}

/// ba_describe also describes script.run's bulk.* functions (not tools): their full spec.
#[test]
fn ba_describe_serves_script_functions() {
    let fake = FakeClient::ok(json!({}));
    let mut mcp = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all()).unwrap();
    initialize_legacy(&mut mcp);
    let functions = ba_spec::specs::script_functions();
    let messages: Vec<Value> = functions
        .iter()
        .enumerate()
        .flat_map(|(i, spec)| {
            [false, true].map(|full| json!({"jsonrpc": "2.0", "id": i as i64 * 2 + i64::from(full), "method": "tools/call", "params": {"name": DESCRIBE_TOOL, "arguments": {"command": spec.name, "full": full}}}))
        })
        .collect();
    let responses = roundtrip(&mut mcp, &messages);
    let schema = ba_mcp::tools::describe_output_schema();
    for (spec, pair) in functions.iter().zip(responses.chunks(2)) {
        for response in pair {
            assert_eq!(
                response["result"]["isError"], false,
                "{}: {response}",
                spec.name
            );
            assert!(validate_params(&text_payload(response), &schema).is_empty());
        }
        assert!(text_payload(&pair[0])["signature"].is_string());
        assert_eq!(text_payload(&pair[1])["params_schema"], spec.params_schema);
    }
    assert!(fake.calls().is_empty());
}
/// job_status for a job of a session switched away from: NOT_FOUND names that session and the
/// switch, asking only parked sessions; other errors and unknown ids are unchanged.
#[test]
fn unknown_job_names_the_parked_session_that_has_it() {
    let not_found = || {
        ClientError::new("NOT_FOUND", "Unknown job 'job-000001'")
            .with_hint("Call job.list to see queued, running and finished jobs.")
            .with_details(json!({"job_id": "job-000001"}))
    };
    let current = FakeClient::err(not_found());
    let shots = FakeClient::ok(json!({"job_id": "job-000001", "state": "running"}));
    let parked = shots.clone();
    let mut mcp = raw_registry(current);
    mcp.enable_session_use(
        "main",
        Box::new(move |name| match name {
            "shots" => Box::new(parked.clone()),
            _ => Box::new(FakeClient::err(not_found())),
        }),
    );
    initialize_legacy(&mut mcp);
    let call = |id: u64, name: &str, arguments: Value| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let responses = roundtrip(
        &mut mcp,
        &[
            call(1, "ba_session_use", json!({"name": "shots"})),
            call(2, "ba_session_use", json!({"name": "other"})),
            call(3, "ba_session_use", json!({"name": "main"})),
            call(4, "job_wait", json!({"job_id": "job-000001"})),
            call(5, "job_status", json!({"job_id": "job-000009"})),
        ],
    );
    let error = text_payload(&responses[3]);
    assert_eq!(error["code"], "NOT_FOUND");
    assert_eq!(
        error["message"],
        "Unknown job 'job-000001' in session 'main'; job-000001 belongs to session 'shots'"
    );
    assert_eq!(
        error["fix_hint"],
        "Switch with ba_session_use {\"name\": \"shots\"}, then call job_wait again."
    );
    assert_eq!(error["details"]["sessions"], json!(["shots"]));
    assert_eq!(error["details"]["job_id"], "job-000001");
    assert_eq!(
        shots.calls(),
        vec![
            ("job.status".to_string(), json!({"job_id": "job-000001"})),
            ("job.status".to_string(), json!({"job_id": "job-000009"})),
        ]
    );
    // The fake answers every id; a real daemon would not, so only the wording is checked here.
    assert!(
        text_payload(&responses[4])["message"]
            .as_str()
            .unwrap()
            .contains("belongs to session 'shots'")
    );

    // Without session use nothing else is asked.
    let mut plain = McpServer::try_new(
        Box::new(FakeClient::err(not_found())),
        SpecRegistry::load_all(),
    )
    .unwrap();
    initialize_legacy(&mut plain);
    let responses = roundtrip(
        &mut plain,
        &[call(1, "job_status", json!({"job_id": "job-000001"}))],
    );
    assert_eq!(
        text_payload(&responses[0])["message"],
        "Unknown job 'job-000001'"
    );
}

#[test]
fn job_options_are_listed_on_long_running_tools_and_pass_through_everywhere() {
    let fake = FakeClient::ok(json!({"job_id": "job-000001", "state": "queued"}));
    let mut mcp = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all()).unwrap();
    initialize_legacy(&mut mcp);
    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "render_sequence", "arguments": {"background": true, "job_name": "seq"}}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "scene_inspect", "arguments": {"async": true, "job": {"name": "x"}}}}),
        ],
    );
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    let props = |name: &str| {
        tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"]["properties"].clone()
    };
    for key in ["background", "job_name"] {
        assert!(props("render_sequence")[key].is_object(), "{key}");
        assert!(props("scene_inspect")[key].is_null(), "{key}");
        assert!(props("job_wait")[key].is_null(), "{key}");
    }
    assert!(
        props("render_sequence")["async"].is_null(),
        "aliases stay out of tools/list"
    );
    assert_eq!(text_payload(&responses[1])["job_id"], "job-000001");
    assert_eq!(
        fake.calls(),
        vec![
            (
                "render.sequence".to_string(),
                json!({"background": true, "job_name": "seq"})
            ),
            (
                "scene.inspect".to_string(),
                json!({"async": true, "job": {"name": "x"}})
            ),
        ]
    );
}

#[test]
fn tools_call_routes_underscored_and_dotted_names() {
    let fake = FakeClient::ok(json!({"pong": true, "blender_version": "5.3.0"}));
    let mut mcp = server(fake.clone(), vec![test_spec("session.ping", false, false)]);

    let responses = roundtrip(
        &mut mcp,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {"name": "session_ping", "arguments": {}}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {"name": "session.ping"}
            }),
        ],
    );

    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["result"]["isError"], false);
    assert_eq!(responses[1]["result"]["isError"], false);
    assert_eq!(text_payload(&responses[0])["pong"], true);
    assert_eq!(text_payload(&responses[1])["blender_version"], "5.3.0");
    assert_eq!(
        fake.calls(),
        vec![
            ("session.ping".to_string(), json!({})),
            ("session.ping".to_string(), json!({})),
        ]
    );
}

#[test]
fn image_commands_attach_the_preview_not_the_written_file() {
    let dir = temp_dir("image");
    // The written file is a full-resolution EXR no model reads; the preview is what is attached.
    let exr = dir.join("frame.exr");
    std::fs::write(&exr, [0x76, 0x2f, 0x31, 0x01, 2, 0, 0, 0]).unwrap();
    let preview = dir.join("preview.png");
    std::fs::write(&preview, png_bytes()).unwrap();
    let daemon = json!({
        "path": exr.to_string_lossy(),
        "frame": 1,
        "preview": {"path": preview.to_string_lossy(), "mime": "image/png", "width": 1,
                    "height": 1, "bytes": png_bytes().len()},
        "warnings": []
    });
    let result = call_render_frame(daemon.clone());
    assert_eq!(result["isError"], false);
    let content = result["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    assert_eq!(
        STANDARD
            .decode(content[1]["data"].as_str().unwrap())
            .unwrap(),
        png_bytes()
    );
    // The text and structuredContent are the daemon's result, without base64 and without warnings.
    let text = content[0]["text"].as_str().unwrap();
    assert!(!text.contains(PNG_B64), "base64 in the text block: {text}");
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), daemon);
    assert_eq!(result["structuredContent"], daemon);

    // No preview, or a command that returns no image: no image block and nothing to warn about.
    for (result, returns_image) in [
        (json!({"path": preview.to_string_lossy()}), true),
        (daemon.clone(), false),
    ] {
        let mut mcp = server(
            FakeClient::ok(result.clone()),
            vec![test_spec("render.frame", returns_image, true)],
        );
        let response = roundtrip(
            &mut mcp,
            &[json!({
                "jsonrpc": "2.0",
                "id": 32,
                "method": "tools/call",
                "params": {"name": "render_frame", "arguments": {}}
            })],
        );
        let content = response[0]["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "no image block should be attached");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(text_payload(&response[0]), result);
    }
    let _ = std::fs::remove_dir_all(dir);
}

fn call_render_frame(result: Value) -> Value {
    let mut mcp = server(
        FakeClient::ok(result),
        vec![test_spec("render.frame", true, true)],
    );
    let response = roundtrip(
        &mut mcp,
        &[json!({
            "jsonrpc": "2.0",
            "id": 34,
            "method": "tools/call",
            "params": {"name": "render_frame", "arguments": {}}
        })],
    );
    response[0]["result"].clone()
}

/// The "No image attached" warning is for a preview that cannot be read as an image; how large
/// or in what format the written file is no longer matters.
#[test]
fn only_previews_that_cannot_be_read_are_reported() {
    let dir = temp_dir("unattached");
    let big = dir.join("big.exr");
    std::fs::write(&big, vec![0u8; 20 * 1024 * 1024]).unwrap();
    let good = dir.join("preview.jpg");
    std::fs::write(&good, [0xff, 0xd8, 0xff, 0xe0, 0, 0]).unwrap();
    let corrupt = dir.join("corrupt.png");
    std::fs::write(&corrupt, b"not an image").unwrap();
    let missing = dir.join("missing.png");

    let result = call_render_frame(json!({
        "path": big.to_string_lossy(),
        "preview": {"path": good.to_string_lossy()},
        "warnings": []
    }));
    assert_eq!(result["content"].as_array().unwrap().len(), 2);
    assert_eq!(result["content"][1]["mimeType"], "image/jpeg");
    assert_eq!(result["structuredContent"]["warnings"], json!([]));

    for (preview, warnings) in [
        (&corrupt, json!(["Blender: a render note"])),
        (&missing, Value::Null),
    ] {
        let path = preview.to_string_lossy().to_string();
        let mut daemon = json!({"path": big.to_string_lossy(), "preview": {"path": path}});
        if !warnings.is_null() {
            daemon["warnings"] = warnings.clone();
        }
        let result = call_render_frame(daemon);
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "no image block for {path}");
        let reported = result["structuredContent"]["warnings"].as_array().unwrap();
        let before = warnings.as_array().map_or(0, Vec::len);
        assert_eq!(reported.len(), before + 1, "{reported:?}");
        assert_eq!(
            reported[..before],
            warnings.as_array().map_or(&[][..], Vec::as_slice)[..]
        );
        assert!(
            reported[before].as_str().unwrap().contains(&path),
            "the warning names the file: {reported:?}"
        );
        let text: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text["warnings"], result["structuredContent"]["warnings"]);
    }
    let _ = std::fs::remove_dir_all(dir);
}
/// script.run's result lists the previews of every image its calls rendered: each is attached,
/// in order and once, as a render_frame preview is; one that cannot be read is reported.
#[test]
fn script_run_attaches_every_preview_it_lists() {
    let dir = temp_dir("script-previews");
    let png = dir.join("a.png");
    std::fs::write(&png, png_bytes()).unwrap();
    let jpg = dir.join("b.jpg");
    std::fs::write(&jpg, [0xff, 0xd8, 0xff, 0xe0, 0, 0]).unwrap();
    let missing = dir.join("gone.png");
    let spec = SpecRegistry::find_command("script.run").expect("script.run");
    let call = |result: Value| {
        let mut mcp = server(FakeClient::ok(result), vec![spec.clone()]);
        let response = roundtrip(
            &mut mcp,
            &[json!({
                "jsonrpc": "2.0",
                "id": 36,
                "method": "tools/call",
                "params": {"name": "script_run", "arguments": {"code": "return 1;"}}
            })],
        );
        response[0]["result"].clone()
    };
    let (png_s, jpg_s) = (png.to_string_lossy(), jpg.to_string_lossy());

    let result = call(json!({"summary": {}, "truncated": false, "result": "ok",
                             "previews": [jpg_s, png_s, jpg_s]}));
    let content = result["content"].as_array().unwrap();
    let mimes: Vec<_> = content.iter().map(|c| c["mimeType"].clone()).collect();
    assert_eq!(
        mimes,
        [Value::Null, json!("image/jpeg"), json!("image/png")]
    );
    assert_eq!(
        STANDARD
            .decode(content[2]["data"].as_str().unwrap())
            .unwrap(),
        png_bytes()
    );
    assert!(result["structuredContent"].get("warnings").is_none());

    let result = call(json!({"summary": {}, "truncated": false, "result": "ok"}));
    assert_eq!(
        result["content"].as_array().unwrap().len(),
        1,
        "no renders, no images"
    );

    let path = missing.to_string_lossy().to_string();
    let result = call(json!({"summary": {}, "truncated": false, "result": "ok",
                             "previews": [path, png_s]}));
    let content = result["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "the readable preview is still attached");
    assert_eq!(content[1]["mimeType"], "image/png");
    let warnings = result["structuredContent"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].as_str().unwrap().contains(&path),
        "{warnings:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}
/// A client checking calls against tools/list refuses a bmesh op entry without op, as the daemon does.
#[test]
fn bmesh_ops_entries_need_op_in_the_input_schema() {
    let spec = SpecRegistry::find_command("mesh.bmesh_ops").expect("mesh.bmesh_ops");
    let schema = input_schema(&spec);
    let call =
        |ops: Value| ba_spec::validate_params(&json!({"object": "Cube", "ops": ops}), &schema);
    assert!(call(json!([{"op": "bevel", "segments": 3}])).is_empty());
    let errors = call(json!([{"cuts": 2}]));
    assert!(
        errors
            .iter()
            .any(|error| error.contains("params.ops[0].op")),
        "{errors:?}"
    );
}

#[test]
fn tool_errors_are_iserror_with_hint_and_server_survives() {
    let error = ClientError::new("VALIDATION_ERROR", "width must be an integer")
        .with_hint("Pass an integer width such as 320.")
        .with_details(json!({"field": "width"}));
    let fake = FakeClient::err(error.clone());
    let mut mcp = server(fake.clone(), vec![test_spec("session.reset", false, true)]);

    let responses = roundtrip(
        &mut mcp,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 40,
                "method": "tools/call",
                "params": {"name": "session_reset", "arguments": {"width": "bad"}}
            }),
            json!({"jsonrpc": "2.0", "id": 41, "method": "ping"}),
        ],
    );

    let result = &responses[0]["result"];
    assert_eq!(result["isError"], true);
    assert_eq!(result["content"].as_array().unwrap().len(), 1);
    let payload = text_payload(&responses[0]);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["code"], "VALIDATION_ERROR");
    assert_eq!(payload["fix_hint"], "Pass an integer width such as 320.");
    assert_eq!(payload["details"]["field"], "width");
    assert_eq!(payload["params"], json!(["params.width"]));
    assert_eq!(payload["retryable"], false);
    assert!(result["content"][0]["text"].as_str().unwrap().starts_with(
        "VALIDATION_ERROR: width must be an integer (params: params.width) Fix: Pass an integer width such as 320.\n{"
    ));
    assert_eq!(
        payload["describe"],
        "Call ba_describe {\"command\": \"session.reset\"} for every parameter with its type and default (code mode: await tools.baku.ba_describe({command: \"session.reset\"}))."
    );

    fake.set_result(json!({"pong": true}));
    assert_eq!(
        responses[1],
        json!({"jsonrpc": "2.0", "id": 41, "result": {}})
    );
    assert_eq!(fake.calls().len(), 1);
}

/// A malformed tools/call envelope is a protocol error and reaches no daemon; a
/// server-answered tool's own schema still answers an actionable tool error.
#[test]
fn mcp_rejects_malformed_calls_before_the_daemon() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = server(fake.clone(), vec![test_spec("session.ping", false, false)]);
    let replies = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "session_ping", "arguments": "wrong"}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "", "arguments": {}}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "session_ping", "arguments": []}}),
        ],
    );
    for reply in &replies {
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    assert!(fake.calls().is_empty());

    let local = roundtrip(
        &mut mcp,
        &[json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": DESCRIBE_TOOL, "arguments": {"errors": "yes"}}})],
    );
    let result = &local[0]["result"];
    assert_eq!(result["isError"], true, "{result}");
    let structured = &result["structuredContent"];
    assert_eq!(structured["code"], "VALIDATION_ERROR");
    assert_eq!(structured["ok"], false);
    assert_eq!(structured["retryable"], false);
    assert!(
        structured["describe"]
            .as_str()
            .unwrap()
            .contains(DESCRIBE_TOOL)
    );
    assert!(
        fake.calls().is_empty(),
        "local validation never reaches the daemon"
    );
}

#[test]
fn protocol_faults_return_jsonrpc_errors() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = server(fake, vec![test_spec("session.ping", false, false)]);

    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 50, "method": "resources/list"}),
            json!({"jsonrpc": "2.0", "id": 51, "method": "tools/call", "params": {}}),
            json!({
                "jsonrpc": "2.0",
                "id": 52,
                "method": "tools/call",
                "params": {"name": "no_such_tool", "arguments": {}}
            }),
            json!({"jsonrpc": "2.0", "id": 54, "method": "tools/list", "params": {"cursor": 5}}),
            json!({"jsonrpc": "2.0", "id": 55, "method": "tools/call", "params": {"name": 5}}),
            json!({"jsonrpc": "1.0", "id": 56, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 57}),
            json!({"jsonrpc": "2.0", "id": 58, "method": "ping"}),
            json!({"id": 59, "method": "ping"}),
        ],
    );

    let codes: Vec<i64> = responses[..8]
        .iter()
        .map(|response| response["error"]["code"].as_i64().unwrap())
        .collect();
    assert_eq!(
        codes,
        vec![
            -32601, -32602, -32602, -32602, -32602, -32600, -32600, -32600
        ]
    );
    assert_eq!(responses[0]["id"], 50);
    // An unknown tool is a protocol error whose data is the tool-error object.
    let data = &responses[2]["error"]["data"];
    assert_eq!(data["code"], "UNKNOWN_COMMAND");
    assert_eq!(data["details"]["command"], "no_such_tool");
    assert_eq!(responses[5]["id"], 56);
    assert_eq!(responses[6]["id"], Value::Null);
    assert_eq!(responses[7]["id"], 57);
    assert_eq!(
        responses[8],
        json!({"jsonrpc": "2.0", "id": 58, "result": {}})
    );
    assert_eq!(
        responses[9],
        json!({"jsonrpc": "2.0", "id": 59, "result": {}}),
        "a legacy frame may omit jsonrpc"
    );

    let parsed = serve_text(&mut mcp, "{this is not json\n");
    assert_eq!(parsed[0]["error"]["code"], -32700);
    assert_eq!(parsed[0]["id"], Value::Null);

    let invalid = serve_text(&mut mcp, "42\n");
    assert_eq!(invalid[0]["error"]["code"], -32600);

    let batched = roundtrip(
        &mut mcp,
        &[json!([
            {"jsonrpc": "2.0", "id": 60, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"}
        ])],
    );
    assert_eq!(batched.len(), 1);
    assert_eq!(
        batched[0],
        json!([{"jsonrpc": "2.0", "id": 60, "result": {}}])
    );

    let empty = roundtrip(&mut mcp, &[json!([])]);
    assert_eq!(empty[0]["error"]["code"], -32600);
}

#[test]
fn nested_batch_elements_are_invalid_requests_not_batches() {
    let fake = FakeClient::ok(json!(null));
    let mut mcp = server(fake, vec![test_spec("session.ping", false, false)]);

    // JSON-RPC 2.0 §6: a batch element that is not a Request object gets its
    // own Invalid Request response object, so [[null]] is one response object
    // inside the batch array, not a nested array.
    let nested = roundtrip(&mut mcp, &[json!([[null]])]);
    assert_eq!(
        nested[0],
        json!([{
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32600,
                "message": "JSON-RPC message must be an object"
            }
        }])
    );
    assert!(nested[0].as_array().unwrap()[0].is_object());

    let nested_empty = roundtrip(&mut mcp, &[json!([[]])]);
    assert_eq!(
        nested_empty[0],
        json!([{
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32600,
                "message": "JSON-RPC message must be an object"
            }
        }])
    );

    // A nested array next to a valid request keeps the valid answer and adds
    // one Invalid Request object for the bad element.
    let mixed = roundtrip(
        &mut mcp,
        &[json!([[1, 2], {"jsonrpc": "2.0", "id": 70, "method": "ping"}])],
    );
    assert_eq!(
        mixed[0],
        json!([
            {
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": -32600,
                    "message": "JSON-RPC message must be an object"
                }
            },
            {"jsonrpc": "2.0", "id": 70, "result": {}}
        ])
    );
}

/// The stdio transport frames bytes: blank lines are no message, invalid UTF-8 is a parse
/// error, and an empty stream answers nothing.
#[test]
fn framing_skips_blank_lines_and_counts_messages() {
    let fake = FakeClient::ok(json!({}));
    let mut mcp = server(fake, vec![test_spec("session.ping", false, false)]);
    let input = "\n\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n";
    let (responses, handled) = serve_bytes(&mut mcp, input.as_bytes());
    assert_eq!(
        responses,
        vec![json!({"jsonrpc": "2.0", "id": 1, "result": {}})]
    );
    assert_eq!(handled, 1, "blank frames are not messages");

    let (invalid, handled) = serve_bytes(&mut mcp, b"\xff\n");
    assert_eq!(handled, 1);
    assert_eq!(invalid[0]["error"]["code"], -32700);
    assert_eq!(invalid[0]["id"], Value::Null);

    let output = SharedWriter::default();
    let handled = ba_mcp::stdio::serve(&mut mcp, Cursor::new(Vec::<u8>::new()), output.clone())
        .expect("serve over memory never fails");
    assert_eq!(handled, 0);
    assert_eq!(output.text(), "");
}

#[test]
fn blender_client_frames_requests_and_maps_errors() {
    let (client_stream, server_stream) = ba_protocol::transport::pair().unwrap();
    let handle = std::thread::spawn(move || {
        let mut stream = server_stream;
        let request: Request = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(request.cmd, "session.ping");
        assert_eq!(request.params, json!({}));
        assert_eq!(request.token.as_deref(), Some("tok"));
        write_frame(
            &mut stream,
            &Response::ok(request.id, json!({"pong": true}), 0.42),
        )
        .unwrap();

        let request: Request = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(request.cmd, "session.reset");
        let body = ErrorBody {
            code: ErrorCode::ValidationError,
            message: "width must be an integer".to_string(),
            fix_hint: Some("Pass an integer width.".to_string()),
            details: Some(json!({"field": "width"})),
        };
        write_frame(&mut stream, &Response::err(request.id, body, 0.1)).unwrap();
    });

    let mut client =
        BlenderClient::from_stream("fake-daemon.sock", client_stream, Some("tok".to_string()))
            .unwrap();
    assert_eq!(
        client.call("session.ping", json!({})).unwrap()["pong"],
        true
    );

    let error = client
        .call("session.reset", json!({"width": "bad"}))
        .unwrap_err();
    assert_eq!(error.code, "VALIDATION_ERROR");
    assert_eq!(error.message, "width must be an integer");
    assert_eq!(error.fix_hint.as_deref(), Some("Pass an integer width."));
    assert_eq!(error.details.as_ref().unwrap()["field"], "width");
    handle.join().unwrap();
}

#[test]
fn session_target_reads_supervisor_record() {
    let root = temp_dir("record");
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let socket = root.join("sockets").join("unit.sock");
    let record = json!({
        "session_id": "unit",
        "socket_path": socket,
        "token": "secret-token",
        "started_at": 1.0,
        "log_file": root.join("logs").join("unit.log"),
    });
    std::fs::write(sessions.join("unit.json"), record.to_string()).unwrap();

    let options = SessionClientOptions {
        session_id: "unit".to_string(),
        runtime_dir: Some(root.clone()),
        respect_env: false,
        ..SessionClientOptions::default()
    };
    // Nobody holds the session's life lock: the record is a gone daemon's, not used.
    let target = resolve_session_target(&options, &root).unwrap();
    assert_eq!(target.token, None);
    // Its daemon holds the lock: the record names the socket and token.
    let life =
        ba_supervisor::LifeLock::acquire(&ba_supervisor::life_lock_path(&root, "unit")).unwrap();
    let target = resolve_session_target(&options, &root).unwrap();
    assert_eq!(target.session_id, "unit");
    assert_eq!(target.socket_path, socket);
    assert_eq!(target.token.as_deref(), Some("secret-token"));
    life.release();

    let explicit = SessionClientOptions {
        socket_path: Some(root.join("explicit.sock")),
        token: Some("explicit-token".to_string()),
        ..options.clone()
    };
    let target = resolve_session_target(&explicit, &root).unwrap();
    assert_eq!(target.socket_path, root.join("explicit.sock"));
    assert_eq!(target.token.as_deref(), Some("explicit-token"));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn autostarted_daemon_honours_baku_gpu() {
    let env = |name: &str| (name == "BAKU_GPU").then(|| "1".to_string());
    let config = launch_config(true, env).expect("the config loads");
    assert_eq!(
        config.gpu,
        GpuMode::On,
        "ba mcp must read BAKU_GPU like the ba CLI"
    );
    let root = temp_dir("gpu-env");
    let manager = ba_supervisor::SessionManager::new(Some(root.clone()), config);
    let decision = manager.gpu_decision();
    assert!(
        decision.enabled,
        "the supervisor spawns the daemon with --gpu"
    );
    assert_eq!(decision.reason, "env BAKU_GPU=1");
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(
        launch_config(false, env).expect("the config loads").gpu,
        GpuMode::Auto,
        "respect_env false ignores the environment"
    );
    assert_eq!(
        launch_config(true, |_: &str| None)
            .expect("the config loads")
            .gpu,
        GpuMode::Auto,
        "without the environment the config default (auto) decides"
    );
}

#[test]
fn missing_socket_without_autostart_is_a_tool_error() {
    let root = temp_dir("missing");
    let options = SessionClientOptions {
        session_id: "absent".to_string(),
        runtime_dir: Some(root.clone()),
        // A short relative name: the test is the missing socket, not a path-length limit.
        socket_path: Some(PathBuf::from("absent.sock")),
        autostart: false,
        respect_env: false,
        ..SessionClientOptions::default()
    };
    let mut mcp = McpServer::with_specs(
        Box::new(SessionClient::new(options)),
        vec![test_spec("session.ping", false, false)],
    )
    .unwrap();
    initialize_legacy(&mut mcp);
    let response = roundtrip(
        &mut mcp,
        &[json!({
            "jsonrpc": "2.0",
            "id": 70,
            "method": "tools/call",
            "params": {"name": "session_ping", "arguments": {}}
        })],
    );
    assert_eq!(response[0]["result"]["isError"], true);
    let payload = text_payload(&response[0]);
    assert_eq!(payload["code"], "CONNECTION_ERROR");
    assert!(payload["fix_hint"].as_str().unwrap().contains("daemon"));
    mcp.close();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn duplicate_or_invalid_tool_names_are_rejected() {
    let a = test_spec("a.b", false, false);
    let b = test_spec("a_b", false, false);
    let error = McpServer::with_specs(Box::new(FakeClient::ok(json!({}))), vec![a, b])
        .err()
        .unwrap();
    assert!(error.contains("duplicate MCP tool name"));

    let bad = test_spec("has space", false, false);
    let error = McpServer::with_specs(Box::new(FakeClient::ok(json!({}))), vec![bad])
        .err()
        .unwrap();
    assert!(error.contains("characters outside"));
}

#[test]
fn an_untyped_param_takes_any_json_and_reaches_the_daemon_unchanged() {
    let mut spec = test_spec("test.cmd", false, true);
    spec.params_schema = json!({
        "type": "object",
        "properties": {"key": {"type": "string"}, "value": {"description": "Any JSON."}},
        "additionalProperties": false
    });
    let base = json!({"key": "log_level"});
    let value = &input_schema(&spec)["properties"]["value"];
    assert!(value.get("type").is_none(), "{value}");

    let fake = FakeClient::ok(json!({}));
    let mut mcp = server(fake.clone(), vec![spec]);
    let values = [
        json!(["lift"]),
        json!("[\"lift\"]"),
        json!("1"),
        json!(1),
        json!(null),
    ];
    let messages: Vec<Value> = values
        .iter()
        .enumerate()
        .map(|(id, value)| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": "test_cmd", "arguments": {"key": base["key"], "value": value}}
            })
        })
        .collect();
    roundtrip(&mut mcp, &messages);
    let sent: Vec<Value> = fake
        .calls()
        .into_iter()
        .map(|(_, params)| params["value"].clone())
        .collect();
    assert_eq!(sent, values);
}

/// MCP shows hints without the CLI's quoting: a daemon error's details.cli and a fix's cli line
/// are dropped, `ba describe X` becomes the ba_describe call, and a background acceptance names
/// ba_session_use instead of the CLI's --session line.
#[test]
fn mcp_drops_cli_lines_and_names_its_own_tools() {
    let error = ClientError::new("VALIDATION_ERROR", "'x' is a STRING property")
        .with_hint("Send config.set params {\"log_level\":\"debug\"}. Run `ba describe test.cmd` for more.")
        .with_details(json!({"path": "x", "cli": "ba config.set --json '{}'"}));
    let mut mcp = server(
        FakeClient::err(error),
        vec![test_spec("test.cmd", false, true)],
    );
    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "test_cmd", "arguments": {}}}),
        ],
    );
    let error = text_payload(&responses[0]);
    assert_eq!(error["details"], json!({"path": "x"}));
    let hint = error["fix_hint"].as_str().unwrap();
    assert!(
        hint.ends_with("Call ba_describe {\"command\": \"test.cmd\"} for more."),
        "{hint}"
    );
    assert!(
        error["describe"]
            .as_str()
            .unwrap()
            .contains("tools.baku.ba_describe({command: \"test.cmd\"})")
    );

    let fake = FakeClient::ok(json!({
        "ok": false,
        "issues": [{"code": "invalid_driver", "fix": {"command": "config.set", "params": {"log_level": "debug", "persist": false}, "cli": "ba config.set --json '{}'"}}]
    }));
    let mut mcp = server(fake.clone(), vec![test_spec("test.cmd", false, false)]);
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "test_cmd", "arguments": {}}});
    let result = text_payload(&roundtrip(&mut mcp, std::slice::from_ref(&call))[0]);
    assert_eq!(
        result["issues"][0]["fix"],
        json!({"command": "config.set", "params": {"log_level": "debug", "persist": false}})
    );

    fake.set_result(json!({
        "accepted": true, "background": true, "job_id": "job-000001", "session": "shots",
        "hint": "Call job.wait. Do other scene work in another session meanwhile; job calls for this job go to this session.",
        "cli": "ba --session <other> <command> works in another session meanwhile."
    }));
    let accepted = text_payload(&roundtrip(&mut mcp, &[call])[0]);
    assert!(accepted.get("cli").is_none(), "{accepted}");
    let hint = accepted["hint"].as_str().unwrap();
    assert!(
        hint.contains(
            "Use ba_session_use {\"name\": \"<other>\"} to work in another session meanwhile"
        ) && hint.contains("ba_session_use {\"name\": \"shots\"} to come back for job_wait"),
        "{hint}"
    );
}

/// A server with session use lists ba_session_use and switches clients: the one switched away
/// from is kept (its daemon and jobs keep running) and comes back on the way back.
#[test]
fn session_use_switches_and_parks_clients() {
    let first = FakeClient::ok(json!({"session_id": "a"}));
    let made: Arc<Mutex<Vec<String>>> = Arc::default();
    let mut mcp = raw_server(first.clone(), vec![test_spec("test.cmd", false, false)]);
    let log = made.clone();
    mcp.enable_session_use(
        "a",
        Box::new(move |name| {
            log.lock().unwrap().push(name.to_string());
            Box::new(FakeClient::ok(json!({"session_id": name})))
        }),
    );
    initialize_legacy(&mut mcp);
    let call = |id: u64, name: &str, arguments: Value| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            call(2, "ba_session_use", json!({"name": "b"})),
            call(3, "test_cmd", json!({})),
            call(4, "ba_session_use", json!({"name": "a"})),
            call(5, "test_cmd", json!({})),
            call(6, "ba_session_use", json!({"name": "b"})),
            call(7, "ba_session_use", json!({"name": 5})),
        ],
    );
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.last().unwrap()["name"], "ba_session_use");
    assert_eq!(
        text_payload(&responses[1]),
        json!({"session": "b", "previous": "a"})
    );
    assert_eq!(text_payload(&responses[2])["session_id"], "b");
    assert_eq!(
        text_payload(&responses[3]),
        json!({"session": "a", "previous": "b"})
    );
    assert_eq!(text_payload(&responses[4])["session_id"], "a");
    assert_eq!(first.calls().len(), 1);
    assert_eq!(
        text_payload(&responses[5]),
        json!({"session": "b", "previous": "a"})
    );
    // b's client was made once and parked while a ran.
    assert_eq!(*made.lock().unwrap(), vec!["b".to_string()]);
    assert_eq!(text_payload(&responses[6])["code"], "VALIDATION_ERROR");

    // Without session use the tool is not listed and is an unknown tool.
    let mut plain = server(
        FakeClient::ok(json!({})),
        vec![test_spec("test.cmd", false, false)],
    );
    let responses = roundtrip(&mut plain, &[call(1, "ba_session_use", json!({}))]);
    assert!(responses[0]["error"].is_object(), "{}", responses[0]);
}
