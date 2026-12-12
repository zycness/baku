//! RS-17 acceptance tests for the pure-Rust MCP stdio server.
//!
//! These tests never initialize Blender and never leave a process behind: the
//! command transport is injected, except for one in-process stream-pair framing
//! test and one lazy-client test that points at a missing socket with autostart off.
//!
//! GPU policy: no test here starts a daemon, initializes a GPU backend, or
//! renders. ImageContent tests use the pre-made 1x1 PNG fixture below. Any
//! future test that needs a real render MUST be #[ignore = "needs GPU; run
//! after training"] so the RTX 5090 stays free for model training.

use ba_mcp::client::{
    BlenderClient, ClientError, RpcClient, SessionClient, SessionClientOptions, launch_config,
    resolve_session_target,
};
use ba_mcp::tools::{DESCRIBE_TOOL, input_schema, json_types, output_schema};
use ba_mcp::{McpServer, SERVER_NAME, SERVER_VERSION, tool_count};
use ba_protocol::error::{ErrorBody, ErrorCode};
use ba_protocol::{GpuMode, Request, Response, read_frame, write_frame};
use ba_spec::job_options::{JOB_OPTION_KEYS, LONG_RUNNING_COMMANDS, accepts_job_options};
use ba_spec::validate_params;
use ba_spec::{CommandExample, CommandPlane, CommandSpec, SpecRegistry};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

fn server(client: FakeClient, specs: Vec<CommandSpec>) -> McpServer {
    McpServer::with_specs(Box::new(client), specs).unwrap()
}

fn roundtrip(server: &mut McpServer, messages: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for message in messages {
        input.push_str(&message.to_string());
        input.push('\n');
    }
    serve_text(server, &input)
}

fn serve_text(server: &mut McpServer, input: &str) -> Vec<Value> {
    let mut output = Vec::new();
    server
        .serve(Cursor::new(input.as_bytes().to_vec()), &mut output, None)
        .unwrap();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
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
fn initialize_ping_and_protocol_negotiation() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = server(fake.clone(), vec![test_spec("session.ping", false, false)]);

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

    let mut negotiated = server(
        FakeClient::ok(json!({})),
        vec![test_spec("session.ping", false, false)],
    );
    let old = roundtrip(&mut negotiated, &[initialize_message("2024-11-05")]);
    assert_eq!(old[0]["result"]["protocolVersion"], "2024-11-05");

    let mut fallback = server(
        FakeClient::ok(json!({})),
        vec![test_spec("session.ping", false, false)],
    );
    let unknown = roundtrip(&mut fallback, &[initialize_message("1999-01-01")]);
    assert_eq!(
        unknown[0]["result"]["protocolVersion"],
        ba_mcp::DEFAULT_PROTOCOL_VERSION
    );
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
    let responses = roundtrip(
        &mut mcp,
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    assert_eq!(responses.len(), 1);
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(
        tools.len(),
        specs.len() + 1,
        "one tool per command plus ba_describe"
    );
    assert_eq!(tools.last().unwrap()["name"], DESCRIBE_TOOL);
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
    let mut mcp = McpServer::try_new(Box::new(fake), SpecRegistry::load_all()).unwrap();
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let with = roundtrip(&mut mcp, std::slice::from_ref(&list));
    mcp.set_output_schema(false);
    let responses = roundtrip(
        &mut mcp,
        &[
            list,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "session_ping", "arguments": {}}}),
        ],
    );
    let with = with[0]["result"]["tools"].as_array().unwrap();
    let without = responses[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(with.len(), without.len());
    for (a, b) in with.iter().zip(without) {
        assert!(a["outputSchema"].is_object());
        assert!(b.get("outputSchema").is_none());
        let mut a = a.clone();
        a.as_object_mut().unwrap().remove("outputSchema");
        assert_eq!(&a, b);
    }
    assert_eq!(text_payload(&responses[1]), json!({"pong": true}));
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
    let mut mcp = McpServer::try_new(Box::new(current), SpecRegistry::load_all()).unwrap();
    mcp.enable_session_use(
        "main",
        Box::new(move |name| match name {
            "shots" => Box::new(parked.clone()),
            _ => Box::new(FakeClient::err(not_found())),
        }),
    );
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
        "Call ba_describe {\"command\": \"session.reset\"} for every parameter with its type and default (code mode: await tools.ba.ba_describe({command: \"session.reset\"}))."
    );

    fake.set_result(json!({"pong": true}));
    assert_eq!(
        responses[1],
        json!({"jsonrpc": "2.0", "id": 41, "result": {}})
    );
    assert_eq!(fake.calls().len(), 1);
}

/// Arguments ba-mcp rejects itself fail like the daemon's validation errors: a tool
/// error with the same structuredContent shape, and the daemon is never called.
#[test]
fn mcp_validation_errors_match_daemon_errors() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = server(fake.clone(), vec![test_spec("session.ping", false, false)]);
    let local = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "session_ping", "arguments": "wrong"}}),
        ],
    );
    assert!(fake.calls().is_empty());

    // What the daemon (ba-commands HandlerRegistry::dispatch) answers for the same call.
    let body = ErrorBody::new(
        ErrorCode::ValidationError,
        "Invalid parameters for 'session.ping': params must be a JSON object",
    )
    .with_hint("Run `ba describe session.ping` to inspect required fields and types.")
    .with_details(json!({"command": "session.ping", "errors": ["params must be a JSON object"]}));
    let remote_error = ClientError::new(body.code.as_str(), body.message.clone())
        .with_hint(body.fix_hint.clone().unwrap())
        .with_details(body.details.clone().unwrap());
    let mut remote = server(
        FakeClient::err(remote_error),
        vec![test_spec("session.ping", false, false)],
    );
    let daemon = roundtrip(
        &mut remote,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "session_ping", "arguments": {}}}),
        ],
    );
    assert_eq!(local, daemon);
    let result = &local[0]["result"];
    assert_eq!(result["isError"], true);
    assert_eq!(result["structuredContent"]["code"], "VALIDATION_ERROR");
    let keys: Vec<&String> = result["structuredContent"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(
        keys,
        [
            "code",
            "describe",
            "details",
            "fix_hint",
            "message",
            "ok",
            "retryable"
        ]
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
            json!({"jsonrpc": "2.0", "id": 55, "method": "initialize", "params": "bad"}),
            json!({"jsonrpc": "1.0", "id": 56, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 57}),
            json!({"jsonrpc": "2.0", "id": 58, "method": "ping"}),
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

#[test]
fn serve_skips_blank_lines_and_handles_eof() {
    let fake = FakeClient::ok(json!({}));
    let mut mcp = server(fake, vec![test_spec("session.ping", false, false)]);
    let input = "\n\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n";
    let responses = serve_text(&mut mcp, input);
    assert_eq!(
        responses,
        vec![json!({"jsonrpc": "2.0", "id": 1, "result": {}})]
    );

    let mut output = Vec::new();
    let handled = mcp
        .serve(Cursor::new(Vec::<u8>::new()), &mut output, None)
        .unwrap();
    assert_eq!(handled, 0);
    assert!(output.is_empty());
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
    let config = launch_config(true, env);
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
        launch_config(false, env).gpu,
        GpuMode::Auto,
        "respect_env false ignores the environment"
    );
    assert_eq!(
        launch_config(true, |_: &str| None).gpu,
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
            .contains("tools.ba.ba_describe({command: \"test.cmd\"})")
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
    let mut mcp = server(first.clone(), vec![test_spec("test.cmd", false, false)]);
    let log = made.clone();
    mcp.enable_session_use(
        "a",
        Box::new(move |name| {
            log.lock().unwrap().push(name.to_string());
            Box::new(FakeClient::ok(json!({"session_id": name})))
        }),
    );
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
