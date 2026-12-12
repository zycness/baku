//! P-MCP: the MCP tool surface (tear/PROPERTIES.md).
//!
//! The server runs over a fake RpcClient that answers like the daemon's HandlerRegistry::dispatch:
//! schema-invalid arguments fail with VALIDATION_ERROR, anything else succeeds. Expected JSON-RPC
//! outcomes come from a small model of JSON-RPC 2.0 and crates/ba-mcp/src/{jsonrpc,server}.rs.
//!
//! P-MCP-3 is the stateless era: after era selection a direct request needs valid _meta
//! (protocol version and client capabilities); a valid initialize still selects legacy, which
//! keeps metadata-free calls and never mixes eras, and a bare ping before initialize is a legal
//! legacy probe.

mod support;

use ba_mcp::client::{ClientError, RpcClient};
use ba_mcp::jsonrpc::{
    INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, ProtocolError, valid_request_id,
};
use ba_mcp::tools::{DESCRIBE_TOOL, MAX_TOOL_NAME_LEN, input_schema, validate_tool_name};
use ba_mcp::{McpServer, SERVER_NAME, SessionClientOptions, ToolIndex};
use ba_spec::{SpecRegistry, validate_params};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock};
use support::{any_json, apply, valid, valid_and_mutation};
use tear_pbt::prelude::*;

fn registry() -> &'static SpecRegistry {
    static REGISTRY: OnceLock<SpecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(SpecRegistry::load_all)
}

fn index() -> &'static ToolIndex {
    static INDEX: OnceLock<ToolIndex> = OnceLock::new();
    INDEX.get_or_init(|| ToolIndex::from_registry(registry()).expect("valid tool index"))
}

fn fake_result() -> Value {
    json!({"fake": true, "n": 1})
}

/// Answers like HandlerRegistry::dispatch (crates/ba-commands/src/lib.rs) and records each call.
#[derive(Clone, Default)]
struct FakeDaemon {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

impl RpcClient for FakeDaemon {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        self.calls
            .lock()
            .unwrap()
            .push((cmd.to_string(), params.clone()));
        let spec = registry()
            .get(cmd)
            .expect("server forwards registered commands only");
        let errs = validate_params(&params, &spec.params_schema);
        if errs.is_empty() {
            return Ok(fake_result());
        }
        Err(ClientError::new(
            "VALIDATION_ERROR",
            format!("Invalid parameters for '{}': {}", cmd, errs.join("; ")),
        )
        .with_hint(format!(
            "Run `ba describe {cmd}` to inspect required fields and types."
        ))
        .with_details(json!({"command": cmd, "errors": errs})))
    }
}

fn server() -> (McpServer, FakeDaemon) {
    let fake = FakeDaemon::default();
    let server = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all())
        .expect("server builds");
    (server, fake)
}

/// P-MCP-1: tools and commands are in bijection (dots become underscores) besides the
/// server-answered ba_describe, every name valid, and each tool carries its command's MCP
/// projection of the schema and maps back to it.
#[test]
fn p_mcp_1_tools_commands_bijection() {
    let reg = registry();
    let mut defs = ba_mcp::tool_definitions();
    assert_eq!(defs.pop().expect("ba_describe")["name"], DESCRIBE_TOOL);
    assert_eq!(defs.len(), reg.all().len());
    assert_eq!(ba_mcp::tool_count(), reg.all().len());
    let (server, _) = server();
    assert_eq!(server.tool_count(), reg.all().len());

    let mut tool_names = BTreeSet::new();
    let mut commands = BTreeSet::new();
    for def in &defs {
        let name = def["name"].as_str().expect("tool name").to_string();
        validate_tool_name(&name).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "{name}: tool names should not keep dots"
        );
        let command = def["title"].as_str().expect("title = command").to_string();
        assert_eq!(name, command.replace('.', "_"));
        let spec = reg.get(&command).expect("tool maps back to a command");
        assert_eq!(def["inputSchema"], input_schema(spec), "{name} inputSchema");
        for lookup in [&name, &command] {
            let entry = index().resolve(lookup).expect("resolve finds the tool");
            assert_eq!(entry.spec.name, command);
            assert_eq!(entry.mcp_name, name);
        }
        assert!(tool_names.insert(name), "duplicate tool name");
        assert!(commands.insert(command), "two tools for one command");
    }
    assert_eq!(commands, reg.names().into_iter().collect());
}

fn reference_tool_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn name_like() -> Gen<String> {
    let mut names: Vec<String> = registry().names();
    names.extend(registry().all().iter().map(|s| s.mcp_tool_name()));
    let known = r#gen::constant_from(names);
    r#gen::one_of([
        known.clone(),
        r#gen::tuple((known, r#gen::string().max_len(3))).map(|(n, suffix)| format!("{n}{suffix}")),
        r#gen::string().max_len(16),
        r#gen::alphanumeric().min_len(120).max_len(140),
    ])
}

/// P-MCP-1 (lookups): resolve finds exactly the MCP and dotted command names, and
/// validate_tool_name accepts exactly 1..=128 bytes of [A-Za-z0-9_.-].
#[tear_pbt::test]
fn p_mcp_1_resolve_and_name_rules() {
    property(name_like(), |_cx, name| {
        let expected = registry()
            .all()
            .into_iter()
            .find(|s| s.name == name || s.mcp_tool_name() == name)
            .map(|s| s.name.clone());
        prop_assert_eq!(
            index().resolve(&name).map(|e| e.spec.name.clone()),
            expected
        );
        prop_assert_eq!(
            validate_tool_name(&name).is_ok(),
            reference_tool_name_ok(&name)
        );
    })
    .check();
}

const METHODS: &[&str] = &[
    "initialize",
    "notifications/initialized",
    "notifications/cancelled",
    "ping",
    "server/discover",
    "tools/list",
    "tools/call",
];

const MODERN_VERSION: &str = "2026-07-28";
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";

fn object_of(entries: Vec<(&str, Option<Value>)>) -> Value {
    let mut obj = Map::new();
    for (key, value) in entries {
        if let Some(value) = value {
            obj.insert(key.into(), value);
        }
    }
    Value::Object(obj)
}

/// Valid modern metadata (with or without optional clientInfo), or exactly one defect:
/// missing/typed/unsupported version, missing/typed capabilities, or a typed clientInfo.
fn modern_meta() -> Gen<Value> {
    let valid = r#gen::bool().map(|with_info| {
        let mut meta = object_of(vec![
            (META_VERSION, Some(json!(MODERN_VERSION))),
            (META_CAPABILITIES, Some(json!({}))),
        ]);
        if with_info {
            meta[META_CLIENT_INFO] = json!({"name": "tear", "version": "0"});
        }
        meta
    });
    let defect = r#gen::constant_from(vec![
        Value::Null,
        json!({}),
        object_of(vec![(META_VERSION, Some(json!(MODERN_VERSION)))]),
        object_of(vec![(META_CAPABILITIES, Some(json!({})))]),
        object_of(vec![
            (META_VERSION, Some(json!(7))),
            (META_CAPABILITIES, Some(json!({}))),
        ]),
        object_of(vec![
            (META_VERSION, Some(json!("2099-01-01"))),
            (META_CAPABILITIES, Some(json!({}))),
        ]),
        object_of(vec![
            (META_VERSION, Some(json!(MODERN_VERSION))),
            (META_CAPABILITIES, Some(json!([]))),
        ]),
        object_of(vec![
            (META_VERSION, Some(json!(MODERN_VERSION))),
            (META_CAPABILITIES, Some(json!({}))),
            (META_CLIENT_INFO, Some(json!(7))),
        ]),
    ]);
    r#gen::frequency([(4, valid), (2, defect)])
}

/// tools/call params: a known tool with valid, mutated or junk arguments and optional modern
/// metadata.
fn tools_call_params() -> Gen<Value> {
    let specs: Arc<Vec<ba_spec::CommandSpec>> =
        Arc::new(registry().all().into_iter().cloned().collect());
    let known = r#gen::usize_range(0..=specs.len() - 1).flat_map(move |i| {
        let spec = specs[i].clone();
        let name = r#gen::constant_from(vec![spec.mcp_tool_name(), spec.name.clone()]);
        let args = r#gen::one_of([
            valid(&spec.params_schema),
            valid_and_mutation(&spec.params_schema).map(|(v, m)| match m {
                Some(m) => apply(&v, &m),
                None => v,
            }),
            any_json(),
        ]);
        r#gen::tuple((name, r#gen::option(args), r#gen::option(modern_meta()))).map(
            |(name, args, meta)| {
                let mut params = object_of(vec![
                    ("name", Some(Value::String(name))),
                    ("arguments", args),
                ]);
                if let Some(meta) = meta {
                    params["_meta"] = meta;
                }
                params
            },
        )
    });
    let odd = r#gen::tuple((
        r#gen::option(r#gen::one_of([
            name_like().map(Value::String),
            r#gen::constant(json!("")),
            any_json(),
        ])),
        r#gen::option(any_json()),
    ))
    .map(|(name, args)| object_of(vec![("name", name), ("arguments", args)]));
    r#gen::frequency([(3, known), (1, odd)])
}

/// A JSON-RPC message, often malformed: each member present or not, right or wrong type. Batches
/// carry no metadata (they stay legacy / JSON-RPC envelope cases); a single direct message may
/// carry modern metadata, valid or defective.
fn rpc_object(with_metadata: bool) -> Gen<Value> {
    let jsonrpc = r#gen::option(r#gen::frequency([
        (4, r#gen::constant(json!("2.0"))),
        (1, r#gen::constant(json!("1.0"))),
        (1, any_json()),
    ]));
    let id = r#gen::option(r#gen::frequency([
        (3, r#gen::i64_range(-5..=1000).map(Value::from)),
        (2, r#gen::string().max_len(6).map(Value::String)),
        (1, r#gen::constant(Value::Null)),
        (1, any_json()),
    ]));
    let method = r#gen::option(r#gen::frequency([
        (6, r#gen::constant_from(METHODS.to_vec()).map(|m| json!(m))),
        (1, r#gen::string().max_len(12).map(Value::String)),
        (1, r#gen::constant(json!(""))),
        (1, any_json()),
    ]));
    let params = r#gen::option(r#gen::frequency([
        (3, tools_call_params()),
        (1, r#gen::constant(json!({"protocolVersion": "2025-06-18"}))),
        (1, r#gen::constant(json!({"cursor": null}))),
        (2, any_json()),
    ]));
    let metadata = if with_metadata {
        r#gen::option(modern_meta())
    } else {
        r#gen::constant(None)
    };
    r#gen::tuple((jsonrpc, id, method, params, metadata)).map(
        |(jsonrpc, id, method, params, metadata)| {
            // A legacy initialize never carries stateless metadata: the era is chosen by the
            // handshake itself, so the property does not depend on an implementation's
            // treatment of that contradictory combination.
            let metadata = if method.as_ref() == Some(&json!("initialize")) {
                None
            } else {
                metadata
            };
            let params = match (params, metadata) {
                (params, None) => params,
                (Some(Value::Object(mut object)), Some(meta)) => {
                    object.insert("_meta".into(), meta);
                    Some(Value::Object(object))
                }
                (Some(Value::Null), Some(meta)) | (None, Some(meta)) => {
                    Some(object_of(vec![("_meta", Some(meta))]))
                }
                // Metadata cannot ride a non-object params; the request is malformed on purpose.
                (params, Some(_)) => params,
            };
            object_of(vec![
                ("jsonrpc", jsonrpc),
                ("id", id),
                ("method", method),
                ("params", params),
            ])
        },
    )
}

fn rpc_message() -> Gen<Value> {
    r#gen::frequency([
        (6, rpc_object(true)),
        (
            2,
            r#gen::vec(
                r#gen::frequency([(4, rpc_object(false)), (1, any_json())]),
                0..=4,
            )
            .map(Value::Array),
        ),
        (1, any_json()),
    ])
}

/// A line for `answer_line`: a message, a truncated message, padding, or arbitrary text.
fn line() -> Gen<String> {
    let message = rpc_message().map(|m| serde_json::to_string(&m).unwrap());
    let truncated = r#gen::tuple((message.clone(), r#gen::usize_range(0..=200))).map(|(s, cut)| {
        let cut = s.char_indices().map(|(i, _)| i).nth(cut).unwrap_or(s.len());
        s[..cut].to_string()
    });
    r#gen::frequency([
        (6, message.clone()),
        (
            1,
            r#gen::tuple((message, r#gen::constant_from(vec![" ", "\t", "\r", "  \n"])))
                .map(|(s, pad)| format!("{pad}{s}{pad}")),
        ),
        (2, truncated),
        (1, r#gen::string().max_len(40)),
        (
            1,
            r#gen::constant_from(vec!["", "   ", "{", "[]", "null", "[[]]"]).map(String::from),
        ),
    ])
}

/// What the server should answer for one message.
#[derive(Debug, Clone, PartialEq)]
enum Expect {
    /// A result for this id; for tools/call, the command and arguments it forwards.
    Ok {
        id: Value,
        call: Option<(String, Value)>,
        /// The method of a stateless (2026-07-28) success.
        modern: Option<&'static str>,
    },
    Err {
        id: Value,
        code: i64,
    },
}

impl Expect {
    fn ok(id: Value, call: Option<(String, Value)>) -> Self {
        Self::Ok {
            id,
            call,
            modern: None,
        }
    }

    fn modern(id: Value, call: Option<(String, Value)>, method: &'static str) -> Self {
        Self::Ok {
            id,
            call,
            modern: Some(method),
        }
    }

    fn err(id: Value, code: i64) -> Self {
        Self::Err { id, code }
    }
}

fn response_id(obj: &Map<String, Value>) -> Value {
    match obj.get("id") {
        Some(v @ (Value::String(_) | Value::Number(_))) => v.clone(),
        _ => Value::Null,
    }
}

/// The era a stdio server is in. A valid initialize selects legacy; a valid metadata-carrying
/// request selects modern. A malformed modern request never changes it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Era {
    Fresh,
    Legacy,
    Modern,
}

/// Whether params carries a protocolVersion member (even null): prepare treats its presence as
/// a stateless request, whatever its type.
fn has_protocol_version(params: &Value) -> bool {
    params
        .get("_meta")
        .and_then(|meta| meta.get(META_VERSION))
        .is_some()
}

/// Whether params._meta is valid modern request metadata, absent, or the error it earns.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Meta {
    Valid,
    Error(i64),
}

fn meta_state(params: &Value) -> Meta {
    let Some(meta) = params.get("_meta").and_then(Value::as_object) else {
        return Meta::Error(INVALID_PARAMS);
    };
    let Some(version) = meta.get(META_VERSION) else {
        return Meta::Error(INVALID_PARAMS);
    };
    let Some(version) = version.as_str() else {
        return Meta::Error(INVALID_PARAMS);
    };
    if version != MODERN_VERSION {
        return Meta::Error(-32022);
    }
    if !meta.get(META_CAPABILITIES).is_some_and(Value::is_object) {
        return Meta::Error(INVALID_PARAMS);
    }
    if let Some(info) = meta.get(META_CLIENT_INFO)
        && (!info["name"].is_string() || !info["version"].is_string())
    {
        return Meta::Error(INVALID_PARAMS);
    }
    if meta
        .get("progressToken")
        .is_some_and(|token| !valid_request_id(token))
    {
        return Meta::Error(INVALID_PARAMS);
    }
    Meta::Valid
}

/// JSON-RPC 2.0 plus server.rs's checks, in its order. None: no response (a notification).
/// Every request, modern or legacy, is checked before any tool is dispatched.
fn model_object(obj: &Map<String, Value>, era: &mut Era) -> Option<Expect> {
    let id = match obj.get("id") {
        None => None,
        Some(v) if valid_request_id(v) => Some(v.clone()),
        Some(_) => return Some(Expect::err(Value::Null, INVALID_REQUEST)),
    };
    let rid = response_id(obj);
    // A legacy frame may leave "jsonrpc" out; a version that is there must be 2.0.
    if obj
        .get("jsonrpc")
        .is_some_and(|version| version != &json!("2.0"))
    {
        return Some(Expect::err(rid, INVALID_REQUEST));
    }
    let method = match obj.get("method") {
        Some(Value::String(m)) if !m.is_empty() => m.as_str(),
        _ => return Some(Expect::err(rid, INVALID_REQUEST)),
    };
    let id = id?;
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    let err = |id: &Value, code| Some(Expect::err(id.clone(), code));
    let optional_object = |p: &Value| p.is_null() || p.is_object();
    let string_or_null =
        |v: Option<&Value>| matches!(v, None | Some(Value::Null | Value::String(_)));
    if let Some(token) = params
        .get("_meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("progressToken"))
        && !valid_request_id(token)
    {
        return err(&id, INVALID_PARAMS);
    }
    if method == "initialize" {
        if *era == Era::Modern || has_protocol_version(&params) {
            return err(&id, INVALID_REQUEST);
        }
        if !optional_object(&params) || !string_or_null(params.get("protocolVersion")) {
            return err(&id, INVALID_PARAMS);
        }
        *era = Era::Legacy;
        return Some(Expect::ok(id, None));
    }
    // A legacy-selected connection never switches to the stateless catalog, and a stray
    // notifications/initialized is not an era change.
    let modern = if *era == Era::Legacy {
        if has_protocol_version(&params) || method == "server/discover" {
            return err(&id, INVALID_REQUEST);
        }
        false
    } else if *era == Era::Fresh && !has_protocol_version(&params) && method == "ping" {
        // A fresh connection may answer ping before initialize (a legacy probe); it does not
        // select an era. Everything else needs stateless metadata before it is dispatched.
        false
    } else {
        match meta_state(&params) {
            Meta::Valid => {
                *era = Era::Modern;
                true
            }
            Meta::Error(code) => return err(&id, code),
        }
    };
    let done = |call: Option<(String, Value)>, name: &'static str| {
        if modern {
            Some(Expect::modern(id.clone(), call, name))
        } else {
            Some(Expect::ok(id.clone(), call))
        }
    };
    match method {
        "server/discover" => done(None, "server/discover"),
        "ping" => done(None, "ping"),
        "tools/list" => {
            if !optional_object(&params) || !string_or_null(params.get("cursor")) {
                return err(&id, INVALID_PARAMS);
            }
            done(None, "tools/list")
        }
        "tools/call" => {
            let Some(p) = params.as_object() else {
                return err(&id, INVALID_PARAMS);
            };
            let name = match p.get("name") {
                Some(Value::String(n)) if !n.is_empty() && n.len() <= MAX_TOOL_NAME_LEN => n,
                _ => return err(&id, INVALID_PARAMS),
            };
            let Some(spec) = registry()
                .all()
                .into_iter()
                .find(|s| &s.name == name || &s.mcp_tool_name() == name)
            else {
                return err(&id, INVALID_PARAMS);
            };
            let args = match p.get("arguments") {
                None => json!({}),
                Some(a @ Value::Object(_)) => a.clone(),
                Some(_) => return err(&id, INVALID_PARAMS),
            };
            done(Some((spec.name.clone(), args)), "tools/call")
        }
        _ => err(&id, METHOD_NOT_FOUND),
    }
}

/// A batch element must be a request object (JSON-RPC 2.0 section 6).
fn model_single(v: &Value, era: &mut Era) -> Option<Expect> {
    match v {
        Value::Object(obj) => model_object(obj, era),
        _ => Some(Expect::err(Value::Null, INVALID_REQUEST)),
    }
}

/// One line as the stdio reader frames it: blank is no message, bad JSON a parse error,
/// anything else the decoded message. (The transport adds only the byte framing.)
fn answer_line(server: &mut McpServer, line: &str) -> Option<Value> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(line) {
        Ok(message) => server.handle_message(message),
        Err(error) => Some(ba_mcp::jsonrpc::error_response(
            Value::Null,
            &ProtocolError::new(PARSE_ERROR, format!("Parse error: {error}")),
        )),
    }
}

#[derive(Debug)]
enum Answer {
    None,
    One(Expect),
    Batch(Vec<Expect>),
}

fn model_line(line: &str) -> Answer {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Answer::None;
    }
    let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
        return Answer::One(Expect::err(Value::Null, PARSE_ERROR));
    };
    // P-MCP-2 drives a legacy-initialized server (the arbitrary-line surface); the fresh
    // stateless rules are P-MCP-3's directed cases.
    let mut era = Era::Legacy;
    match &message {
        Value::Array(items) if items.is_empty() => {
            Answer::One(Expect::err(Value::Null, INVALID_REQUEST))
        }
        // A batch may not mix eras: prepare refuses the whole line when any element selects
        // stateless discovery or carries a protocolVersion.
        Value::Array(items)
            if items.iter().any(|item| {
                item["method"] == json!("server/discover")
                    || item
                        .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
                        .is_some()
            }) =>
        {
            Answer::One(Expect::err(Value::Null, INVALID_REQUEST))
        }
        Value::Array(items) => {
            let answers: Vec<Expect> = items
                .iter()
                .filter_map(|item| model_single(item, &mut era))
                .collect();
            if answers.is_empty() {
                Answer::None
            } else {
                Answer::Batch(answers)
            }
        }
        other => model_single(other, &mut era).map_or(Answer::None, Answer::One),
    }
}

/// Checks one response against its expectation; returns the forwarded call it implies, if any.
fn check_response(response: &Value, expect: &Expect) -> Result<Option<(String, Value)>, String> {
    let obj = response
        .as_object()
        .ok_or(format!("response is not an object: {response}"))?;
    if obj.get("jsonrpc") != Some(&json!("2.0")) {
        return Err(format!("response without jsonrpc 2.0: {response}"));
    }
    if obj.contains_key("result") == obj.contains_key("error") {
        return Err(format!(
            "response needs exactly one of result/error: {response}"
        ));
    }
    match expect {
        Expect::Err { id, code } => {
            if obj.get("id") != Some(id) {
                return Err(format!("expected id {id}: {response}"));
            }
            let error = obj
                .get("error")
                .ok_or(format!("expected error {code}: {response}"))?;
            if error["code"] != json!(code) || !error["message"].is_string() {
                return Err(format!("expected error code {code}: {response}"));
            }
            Ok(None)
        }
        Expect::Ok { id, call, modern } => {
            if obj.get("id") != Some(id) {
                return Err(format!("expected id {id}: {response}"));
            }
            let result = obj
                .get("result")
                .ok_or(format!("expected a result: {response}"))?;
            if let Some(method) = modern {
                if result["resultType"] != json!("complete") {
                    return Err(format!(
                        "{method}: stateless result without resultType complete: {response}"
                    ));
                }
                if matches!(*method, "server/discover" | "tools/list")
                    && (result["ttlMs"] != json!(0) || result["cacheScope"] != json!("private"))
                {
                    return Err(format!(
                        "{method}: stateless result needs ttlMs 0 and cacheScope private: {response}"
                    ));
                }
            }
            if let Some((cmd, args)) = call {
                check_tool_result(cmd, args, result)?;
            }
            Ok(call.clone())
        }
    }
}

/// A tools/call result: structuredContent is the daemon's result and the text block the same
/// JSON; for a failed command isError: true, structuredContent is the error object result.rs
/// builds ({ok:false, code, message, retryable, fix_hint, params, details, ...}) and the text a
/// `CODE: ...` line followed by that object as JSON.
fn check_tool_result(cmd: &str, args: &Value, result: &Value) -> Result<(), String> {
    let schema = &registry().get(cmd).expect("registered").params_schema;
    let errs = validate_params(args, schema);
    if result["content"][0]["type"] != json!("text") {
        return Err(format!("{cmd}: first content block is not text: {result}"));
    }
    let text = result["content"][0]["text"]
        .as_str()
        .ok_or(format!("{cmd}: tool result without a text block: {result}"))?;
    let payload = result["structuredContent"].clone();
    let json_text = if result["isError"] == json!(true) {
        let (line, json) = text
            .split_once('\n')
            .ok_or(format!("{cmd}: error text without a JSON line: {text}"))?;
        if !line.starts_with(&format!("{}: ", payload["code"].as_str().unwrap_or("?"))) {
            return Err(format!(
                "{cmd}: error line does not lead with the code: {line}"
            ));
        }
        json
    } else {
        text
    };
    let parsed: Value = serde_json::from_str(json_text)
        .map_err(|e| format!("{cmd}: text is not JSON ({e}): {text}"))?;
    if parsed != payload {
        return Err(format!(
            "{cmd}: text and structuredContent differ: {result}"
        ));
    }
    if errs.is_empty() {
        if result["isError"] != json!(false) || payload != fake_result() {
            return Err(format!("{cmd}: expected the command's result: {result}"));
        }
        return Ok(());
    }
    let shape_ok = result["isError"] == json!(true)
        && payload["ok"] == json!(false)
        && payload["code"] == json!("VALIDATION_ERROR")
        && payload["retryable"] == json!(false)
        && payload["message"].is_string()
        && payload["details"]["errors"] == json!(errs)
        && payload["fix_hint"].is_string();
    if !shape_ok {
        return Err(format!(
            "{cmd}: invalid arguments {args} should give the validation error payload, got {result}"
        ));
    }
    let message = payload["message"].as_str().unwrap_or_default();
    if !errs.iter().all(|e| message.contains(e.as_str())) {
        return Err(format!(
            "{cmd}: message does not name every error {errs:?}: {message}"
        ));
    }
    Ok(())
}

fn outcome_label(expect: &Expect) -> &'static str {
    match expect {
        Expect::Ok { call: Some(_), .. } => "tools/call forwarded",
        Expect::Ok { .. } => "result",
        Expect::Err {
            code: PARSE_ERROR, ..
        } => "parse error",
        Expect::Err {
            code: INVALID_REQUEST,
            ..
        } => "invalid request",
        Expect::Err {
            code: METHOD_NOT_FOUND,
            ..
        } => "method not found",
        Expect::Err {
            code: INVALID_PARAMS,
            ..
        } => "invalid params",
        Expect::Err { .. } => "other error",
    }
}

/// P-MCP-3: a stateless (2026-07-28) request carries its protocol version and client
/// capabilities in _meta every time; a missing or malformed metadata object is INVALID_PARAMS,
/// an unsupported version is -32022, and both are refused before any tool is dispatched.
/// Legacy initialize still negotiates without metadata, keeps its metadata-free calls, and a
/// malformed modern request never changes the era.
#[test]
fn p_mcp_3_modern_metadata_is_checked_before_dispatch() {
    let meta = || {
        object_of(vec![
            (META_VERSION, Some(json!(MODERN_VERSION))),
            (META_CAPABILITIES, Some(json!({}))),
        ])
    };
    let with_meta = |mut params: Value, meta: Value| {
        params["_meta"] = meta;
        params
    };
    let discover = |server: &mut McpServer, params: Value| {
        server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": params
            }))
            .expect("discover answers")
    };
    let ping = |server: &mut McpServer, params: Value| {
        server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 2, "method": "ping", "params": params
            }))
            .expect("ping answers")
    };
    let call = |server: &mut McpServer, params: Value| {
        server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": params
            }))
            .expect("tools/call answers")
    };

    // Missing and malformed metadata is a protocol error before dispatch.
    let (mut server, fake) = self::server();
    server.enable_routing(SessionClientOptions::default());
    for params in [
        json!({}),
        with_meta(json!({}), json!({})),
        with_meta(
            json!({}),
            json!({"io.modelcontextprotocol/protocolVersion": MODERN_VERSION}),
        ),
        with_meta(
            json!({}),
            json!({"io.modelcontextprotocol/clientCapabilities": {}}),
        ),
        with_meta(
            json!({}),
            json!({"io.modelcontextprotocol/protocolVersion": 7, "io.modelcontextprotocol/clientCapabilities": {}}),
        ),
        with_meta(
            json!({}),
            json!({"io.modelcontextprotocol/protocolVersion": MODERN_VERSION, "io.modelcontextprotocol/clientCapabilities": []}),
        ),
        with_meta(
            json!({}),
            json!({"io.modelcontextprotocol/protocolVersion": MODERN_VERSION, "io.modelcontextprotocol/clientCapabilities": {}, "io.modelcontextprotocol/clientInfo": 1}),
        ),
    ] {
        let reply = discover(&mut server, params);
        assert_eq!(
            reply["error"]["code"],
            json!(INVALID_PARAMS),
            "bad metadata accepted: {reply}"
        );
    }
    assert!(
        fake.calls.lock().unwrap().is_empty(),
        "metadata error dispatched"
    );
    let unsupported = discover(
        &mut server,
        with_meta(
            json!({}),
            json!({"io.modelcontextprotocol/protocolVersion": "2099-01-01", "io.modelcontextprotocol/clientCapabilities": {}}),
        ),
    );
    assert_eq!(unsupported["error"]["code"], json!(-32022), "{unsupported}");
    assert_eq!(
        unsupported["error"]["data"]["supported"][0],
        json!(MODERN_VERSION)
    );

    // Valid discovery selects the stateless era; every later request still needs metadata.
    let reply = discover(&mut server, with_meta(json!({}), meta()));
    let result = &reply["result"];
    assert_eq!(result["resultType"], json!("complete"));
    assert_eq!(result["ttlMs"], json!(0));
    assert_eq!(result["cacheScope"], json!("private"));
    assert_eq!(result["supportedVersions"][0], json!(MODERN_VERSION));
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        json!(SERVER_NAME)
    );
    let no_meta = ping(&mut server, json!({}));
    assert_eq!(no_meta["error"]["code"], json!(INVALID_PARAMS), "{no_meta}");
    let valid = ping(&mut server, with_meta(json!({}), meta()));
    assert_eq!(valid["result"]["resultType"], json!("complete"), "{valid}");
    let bad_version = ping(
        &mut server,
        with_meta(
            json!({}),
            json!({"io.modelcontextprotocol/protocolVersion": "2000-01-01", "io.modelcontextprotocol/clientCapabilities": {}}),
        ),
    );
    assert_eq!(bad_version["error"]["code"], json!(-32022), "{bad_version}");

    // A tools/call with metadata is dispatched; without it, nothing is. Modern routing needs
    // an explicit session, so a session_ping without one is a tool error, not a forwarded call.
    let no_meta = call(
        &mut server,
        json!({"name": "session_ping", "arguments": {}}),
    );
    assert_eq!(no_meta["error"]["code"], json!(INVALID_PARAMS), "{no_meta}");
    assert!(
        fake.calls.lock().unwrap().is_empty(),
        "unkeyed call dispatched"
    );
    let routed = call(
        &mut server,
        with_meta(json!({"name": "session_ping", "arguments": {}}), meta()),
    );
    assert_eq!(routed["result"]["isError"], json!(true), "{routed}");
    assert!(
        fake.calls.lock().unwrap().is_empty(),
        "modern routing bypassed"
    );

    // A bare ping before initialize is a legacy probe, not a stateless request.
    let (mut server, fake) = self::server();
    let bare = ping(&mut server, json!({}));
    assert_eq!(bare["result"], json!({}), "{bare}");
    assert!(fake.calls.lock().unwrap().is_empty());

    // Legacy initialize negotiates without metadata and keeps metadata-free calls; a malformed
    // modern request first does not change the era, and a valid one cannot switch a legacy
    // connection.
    let (mut server, fake) = self::server();
    let bad = discover(&mut server, json!({}));
    assert_eq!(bad["error"]["code"], json!(INVALID_PARAMS));
    let init = server
        .handle_message(json!({
            "jsonrpc": "2.0", "id": 4, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {}}
        }))
        .expect("initialize answers");
    assert_eq!(init["result"]["protocolVersion"], json!("2025-11-25"));
    let legacy_ping = ping(&mut server, json!({}));
    assert_eq!(legacy_ping["result"], json!({}));
    let mixed = discover(&mut server, with_meta(json!({}), meta()));
    assert!(
        mixed.get("error").is_some(),
        "legacy connection switched eras: {mixed}"
    );
    assert!(fake.calls.lock().unwrap().is_empty());
}

/// P-MCP-2: a framed line never panics, answers every line as JSON-RPC 2.0 says (parse error,
/// invalid request, method not found, invalid params, or a result), echoes ids, and forwards
/// exactly the well-formed tools/call requests to the daemon; schema-invalid arguments come back
/// as a tool error with the validation payload. The server is legacy-initialized, so this model
/// also checks that a stateless request never switches or mixes eras.
#[tear_pbt::test]
fn p_mcp_2_a_line_answers_as_jsonrpc() {
    // One legacy-initialized server for every case (answers depend on no state that a line
    // changes); only the recorded calls are reset.
    let (mut server, fake) = self::server();
    let init = server
        .handle_message(json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {}}
        }))
        .expect("initialize answers");
    assert_eq!(init["result"]["protocolVersion"], json!("2025-11-25"));
    property(line(), move |cx, line| {
        fake.calls.lock().unwrap().clear();
        let answer = answer_line(&mut server, &line);
        let mut expected_calls = Vec::new();
        match (&model_line(&line), &answer) {
            (Answer::None, None) => cx.collect("no response"),
            (Answer::One(expect), Some(response)) => {
                cx.collect(outcome_label(expect));
                let call = check_response(response, expect);
                prop_assert!(call.is_ok(), "line {line:?}: {}", call.unwrap_err());
                expected_calls.extend(call.unwrap());
            }
            (Answer::Batch(expects), Some(Value::Array(responses))) => {
                cx.collect("batch");
                prop_assert!(
                    responses.len() == expects.len(),
                    "line {line:?}: batch answered {answer:?}, expected {expects:?}"
                );
                for (response, expect) in responses.iter().zip(expects) {
                    let call = check_response(response, expect);
                    prop_assert!(call.is_ok(), "line {line:?}: {}", call.unwrap_err());
                    expected_calls.extend(call.unwrap());
                }
            }
            (model, got) => {
                prop_assert!(
                    false,
                    "line {line:?}: expected {model:?}, server answered {got:?}"
                );
            }
        }
        prop_assert_eq!(fake.calls.lock().unwrap().clone(), expected_calls);
    })
    .runs(2000)
    .check();
}

/// The transport's stdout: the writer moves into the pool, the test keeps a handle to the bytes.
#[derive(Clone, Default)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl SharedWriter {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).expect("stdout is UTF-8")
    }
}

impl std::io::Write for SharedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// P-MCP-2 (stream): the stdio transport never panics on arbitrary bytes, reads every non-blank
/// frame, and writes only JSON frames, at most one per message it read.
#[tear_pbt::test]
fn p_mcp_2_transport_frames_arbitrary_bytes() {
    let chunk = r#gen::frequency([
        (3, line().map(String::into_bytes)),
        (1, r#gen::bytes().max_len(24)),
    ]);
    let (mut server, _) = server();
    property(r#gen::vec(chunk, 0..=6), move |_cx, chunks| {
        let mut input = Vec::new();
        for c in &chunks {
            input.extend_from_slice(c);
            input.push(b'\n');
        }
        let output = SharedWriter::default();
        let handled = ba_mcp::stdio::serve(
            &mut server,
            std::io::Cursor::new(input.clone()),
            output.clone(),
        )
        .expect("serve over memory never fails");
        prop_assert!(handled <= input.iter().filter(|b| **b == b'\n').count());
        let text = output.text();
        let out_lines: Vec<&str> = text.lines().collect();
        prop_assert!(out_lines.len() <= handled);
        for l in out_lines {
            let v: Result<Value, _> = serde_json::from_str(l);
            prop_assert!(v.is_ok(), "output line is not JSON: {l:?}");
        }
    })
    .check();
}
