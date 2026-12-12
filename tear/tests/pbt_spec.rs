//! P-SPEC: the ba-spec validator and registry (tear/PROPERTIES.md).
//!
//! Params come from each registered command's own schema (tests/support): valid params must be
//! accepted, and one mutation of them must be rejected with an error naming the mutated path.

mod support;

use ba_protocol::transport::{self, Stream};
use ba_protocol::{Request, read_frame, write_frame};
use ba_spec::specs;
use ba_spec::{CommandSpec, SpecRegistry, validate_params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use support::{
    ANNOTATIONS, SUPPORTED_KEYWORDS, Step, any_json, apply, conforms, error_path, keywords,
    mutation_of, valid, valid_and_mutation,
};
use tear_pbt::prelude::*;

fn registry() -> &'static SpecRegistry {
    static REGISTRY: OnceLock<SpecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(SpecRegistry::load_all)
}

fn commands() -> Arc<Vec<CommandSpec>> {
    Arc::new(registry().all().into_iter().cloned().collect())
}

/// A registered command (by index, so it shrinks toward the first) and a value drawn from it.
/// BA_TEAR_COMMAND=a.b,c.d restricts the draw to those commands (to replay or focus one finding;
/// a replay token is only meaningful with the same restriction).
fn per_command<T: Clone + 'static>(
    make: impl Fn(&CommandSpec) -> Gen<T> + Send + Sync + 'static,
) -> Gen<(String, T)> {
    per_command_of(None, make)
}

/// [per_command] over the named commands only.
fn per_command_of<T: Clone + 'static>(
    names: Option<&[&str]>,
    make: impl Fn(&CommandSpec) -> Gen<T> + Send + Sync + 'static,
) -> Gen<(String, T)> {
    let mut specs: Vec<CommandSpec> = commands().as_ref().clone();
    if let Some(names) = names {
        specs.retain(|s| names.contains(&s.name.as_str()));
        assert_eq!(
            specs.len(),
            names.len(),
            "unregistered command in {names:?}"
        );
    }
    if let Ok(only) = std::env::var("BA_TEAR_COMMAND") {
        let only: Vec<&str> = only.split(',').map(str::trim).collect();
        specs.retain(|s| only.contains(&s.name.as_str()));
        assert!(
            !specs.is_empty(),
            "BA_TEAR_COMMAND={only:?} names no registered command"
        );
    }
    let specs = Arc::new(specs);
    let make = Arc::new(make);
    r#gen::usize_range(0..=specs.len() - 1).flat_map(move |i| {
        let name = specs[i].name.clone();
        make(&specs[i]).map(move |v| (name.clone(), v))
    })
}

fn schema(name: &str) -> &'static Value {
    &registry()
        .get(name)
        .expect("registered command")
        .params_schema
}

#[test]
fn spec_keywords_are_known_to_the_generator() {
    let mut unknown = BTreeSet::new();
    for spec in registry().all() {
        let mut found = Vec::new();
        keywords(&spec.params_schema, &spec.name, &mut found);
        for (keyword, path) in found {
            if !SUPPORTED_KEYWORDS.contains(&keyword.as_str())
                && !ANNOTATIONS.contains(&keyword.as_str())
            {
                unknown.insert(format!("{keyword} at {path}"));
            }
        }
    }
    assert!(
        unknown.is_empty(),
        "schema keywords tests/support does not generate or mutate: {unknown:#?}"
    );
}

/// P-SPEC-1: every registered command's documented examples validate against its own schema.
#[test]
fn p_spec_1_examples_validate() {
    let mut failures = Vec::new();
    for spec in registry().all() {
        for (i, example) in spec.examples.iter().enumerate() {
            let errs = validate_params(&example.params, &spec.params_schema);
            if !errs.is_empty() {
                failures.push(format!("{} example {i}: {errs:?}", spec.name));
            }
            if !conforms(&example.params, &spec.params_schema) {
                failures.push(format!(
                    "{} example {i} does not conform to its schema: {}",
                    spec.name, example.params
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// P-SPEC-2: params generated from each registered command's schema are accepted.
#[tear_pbt::test]
fn p_spec_2_generated_params_accepted() {
    property(
        per_command(|s| valid(&s.params_schema)),
        |cx, (name, params)| {
            cx.collect(name.split('.').next().unwrap_or_default());
            let errs = validate_params(&params, schema(&name));
            prop_assert!(
                errs.is_empty(),
                "{name}: valid params {params} rejected: {errs:?}"
            );
        },
    )
    .runs(3000)
    .check();
}

/// P-SPEC-3: one mutation of valid params is rejected, with an error naming the mutated path.
#[tear_pbt::test]
fn p_spec_3_mutation_rejected_at_its_path() {
    property(
        per_command(|s| valid_and_mutation(&s.params_schema)),
        |cx, (name, (params, mutation))| {
            let Some(mutation) = mutation else {
                assume!(false);
                return;
            };
            let schema = schema(&name);
            let bad = apply(&params, &mutation);
            // A mutation inside anyOf may land in another branch; only true violations count.
            assume!(!conforms(&bad, schema));
            cx.collect(mutation.kind);
            let errs = validate_params(&bad, schema);
            prop_assert!(
                errs.iter()
                    .any(|e| error_path(e) == Some(mutation.expected_path.as_str())),
                "{name}: {} mutation should be rejected at {}; params {bad} gave {errs:?}",
                mutation.kind,
                mutation.expected_path
            );
        },
    )
    .runs(3000)
    .check();
}

/// Every location (object key or array index path) in value.
fn locations(value: &Value, here: &mut Vec<Step>, out: &mut Vec<Vec<Step>>) {
    out.push(here.clone());
    match value {
        Value::Object(obj) => {
            for (k, v) in obj {
                here.push(Step::Key(k.clone()));
                locations(v, here, out);
                here.pop();
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                here.push(Step::Index(i));
                locations(v, here, out);
                here.pop();
            }
        }
        _ => {}
    }
}

fn replace_at(value: &Value, at: &[Step], with: Value) -> Value {
    let mut out = value.clone();
    let mut node = &mut out;
    for step in at {
        node = match step {
            Step::Key(k) => node.get_mut(k.as_str()).expect("location exists"),
            Step::Index(i) => node.get_mut(*i).expect("location exists"),
        };
    }
    *node = with;
    out
}

/// Params near a schema: arbitrary JSON, valid params, one mutation, or a subtree of valid params
/// replaced by arbitrary JSON (to reach deep paths with junk).
fn near(schema: &Value) -> Gen<Value> {
    let s = schema.clone();
    let subtree = valid(schema).flat_map(|v| {
        let mut locs = Vec::new();
        locations(&v, &mut Vec::new(), &mut locs);
        let last = locs.len() - 1;
        r#gen::tuple((r#gen::usize_range(0..=last), any_json()))
            .map(move |(i, junk)| replace_at(&v, &locs[i], junk))
    });
    r#gen::one_of([
        any_json(),
        valid(schema),
        valid_and_mutation(schema).map(|(v, m)| match m {
            Some(m) => apply(&v, &m),
            None => v,
        }),
        subtree,
    ])
    .map(move |v| {
        let _ = &s;
        v
    })
}

/// P-SPEC-4: validate_params never panics on arbitrary JSON against any registered schema, and
/// answers as documented: one message per problem, each prefixed with the JSON path.
#[tear_pbt::test]
fn p_spec_4_never_panics() {
    property(
        per_command(|s| near(&s.params_schema)),
        |cx, (name, params)| {
            let schema = schema(&name);
            let errs = validate_params(&params, schema);
            cx.collect(if errs.is_empty() {
                "accepted"
            } else {
                "rejected"
            });
            if !params.is_object() {
                prop_assert_eq!(errs, vec!["params must be a JSON object".to_string()]);
                return;
            }
            for e in &errs {
                prop_assert!(
                    error_path(e).is_some_and(|p| p == "params"
                        || p.starts_with("params.")
                        || p.starts_with("params[")),
                    "{name}: message without a params path: {e:?}"
                );
            }
            prop_assert_eq!(&errs, &validate_params(&params, schema));
        },
    )
    .runs(3000)
    .check();
}

fn is_dot_namespaced(name: &str) -> bool {
    let parts: Vec<&str> = name.split('.').collect();
    parts.len() >= 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

/// P-SPEC-5: registry invariants.
#[test]
fn p_spec_5_registry_invariants() {
    let reg = registry();
    let all = reg.all();
    // load_all keys a map by name, so a duplicate would silently drop a spec.
    let listed = specs::all_specs();
    let mut seen = BTreeSet::new();
    for s in &listed {
        assert!(
            seen.insert(s.name.clone()),
            "duplicate command name {}",
            s.name
        );
    }
    assert_eq!(
        listed.len(),
        all.len(),
        "all_specs and the registry disagree"
    );
    assert_eq!(
        reg.names(),
        all.iter().map(|s| s.name.clone()).collect::<Vec<_>>()
    );

    let mut mcp_names = BTreeSet::new();
    for s in &all {
        assert!(
            is_dot_namespaced(&s.name),
            "{} is not dot-namespaced",
            s.name
        );
        let json = |s: &CommandSpec| serde_json::to_value(s).unwrap();
        let got = reg.get(&s.name).expect("get finds every listed command");
        assert_eq!(json(got), json(s));
        let found = SpecRegistry::find_command(&s.name)
            .unwrap_or_else(|| panic!("find_command misses {}", s.name));
        assert_eq!(
            json(&found),
            json(s),
            "find_command disagrees for {}",
            s.name
        );

        let mcp = s.mcp_tool_name();
        assert_eq!(mcp, s.name.replace('.', "_"));
        assert!(
            !mcp.is_empty()
                && mcp.len() <= 128
                && mcp
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "invalid MCP name {mcp}"
        );
        assert!(mcp_names.insert(mcp.clone()), "duplicate MCP name {mcp}");
        assert_eq!(
            reg.get_by_mcp_name(&mcp).map(|x| x.name.clone()),
            Some(s.name.clone())
        );

        for query in [s.name.clone(), s.name.to_uppercase()] {
            assert!(
                reg.search(&query).iter().any(|x| x.name == s.name),
                "search({query}) misses {}",
                s.name
            );
        }
    }

    let grouped = reg.by_category();
    let mut partition: Vec<String> = Vec::new();
    for (category, members) in &grouped {
        assert!(!members.is_empty());
        for m in members {
            assert_eq!(&m.category, category);
            partition.push(m.name.clone());
        }
    }
    partition.sort();
    assert_eq!(partition, reg.names(), "by_category does not partition all");
}

/// P-SPEC-5 (lookups): for any name, get and find_command agree; for any string, get_by_mcp_name
/// finds exactly the command whose MCP name it is.
#[tear_pbt::test]
fn p_spec_5_lookups_agree() {
    let names: Vec<String> = registry().names();
    let near_name = r#gen::tuple((
        r#gen::constant_from(names.clone()),
        r#gen::string().max_len(4),
        r#gen::bool(),
    ))
    .map(|(name, suffix, upper)| {
        let n = format!("{name}{suffix}");
        if upper { n.to_uppercase() } else { n }
    });
    let any_name = r#gen::one_of([
        r#gen::constant_from(names),
        near_name,
        r#gen::string().max_len(20),
    ]);
    property(any_name, |_cx, name| {
        let reg = registry();
        let by_get = reg.get(&name).map(|s| serde_json::to_value(s).unwrap());
        let by_find = SpecRegistry::find_command(&name).map(|s| serde_json::to_value(s).unwrap());
        prop_assert_eq!(by_get, by_find);
        let by_mcp = reg.get_by_mcp_name(&name).map(|s| s.name.clone());
        let expected = reg
            .all()
            .into_iter()
            .find(|s| s.mcp_tool_name() == name)
            .map(|s| s.name.clone());
        prop_assert_eq!(by_mcp, expected);
    })
    .check();
}

/// One GPU-free ba-daemon served in this test process (Blender initialised on its own thread),
/// with its socket and config file in a private temp dir; nothing else talks to it.
struct Daemon {
    stream: Mutex<(Stream, u64)>,
    dir: std::path::PathBuf,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Stops the test's daemon when the test ends, also when the property panics: session.shutdown
/// makes it release its snapshots dir, then the temp dir is removed.
struct DaemonStop;

impl Drop for DaemonStop {
    fn drop(&mut self) {
        Daemon::stop();
    }
}

impl Daemon {
    fn get() -> &'static Daemon {
        static DAEMON: OnceLock<Daemon> = OnceLock::new();
        DAEMON.get_or_init(|| {
            let dir = ba_protocol::transport::test_root()
                .join(format!("teartest-pbtspec-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("daemon temp dir");
            let socket = dir.join("daemon.sock");
            let opts = ba_daemon::ServerOptions {
                socket_path: socket.clone(),

                runtime_root: socket.parent().unwrap().to_path_buf(),
                session_id: "teartest-pbtspec".into(),
                gpu: false,
                idle_shutdown: Some(Duration::from_secs(600)),
                config_path: Some(dir.join("config.json")),
                ..ba_daemon::ServerOptions::default()
            };
            let thread = std::thread::spawn(move || {
                if let Err(e) = ba_daemon::serve_session_with(opts) {
                    eprintln!("teartest-pbtspec daemon: {e}");
                }
            });
            let deadline = Instant::now() + Duration::from_secs(120);
            let stream = loop {
                match transport::connect(&socket) {
                    Ok(s) => break s,
                    Err(e) if Instant::now() < deadline => {
                        let _ = e;
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => panic!("daemon never listened on {}: {e}", socket.display()),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .expect("read timeout");
            Daemon {
                stream: Mutex::new((stream, 0)),
                dir,
                thread: Mutex::new(Some(thread)),
            }
        })
    }

    /// Shuts the daemon down (if it was started) and waits for it, so its own cleanup runs.
    fn stop() {
        let daemon = Daemon::get();
        let _ = daemon.call("session.shutdown", json!({}));
        let handle = daemon
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        let _ = std::fs::remove_dir_all(&daemon.dir);
    }

    /// One request; progress frames (if any) are skipped, the Response is returned as JSON.
    fn call(&self, cmd: &str, params: Value) -> Value {
        let mut guard = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        let (stream, next) = &mut *guard;
        *next += 1;
        let request = Request {
            id: Some(format!("teartest-{next}")),
            cmd: cmd.to_string(),
            params,
            token: None,
            protocol: ba_protocol::PROTOCOL_VERSION,
        };
        write_frame(stream, &request).expect("write request");
        loop {
            let frame: Value = read_frame(stream)
                .expect("read frame")
                .expect("daemon closed the connection");
            if frame.get("ok").is_some() {
                return frame;
            }
        }
    }
}

/// Commands the daemon answers without HandlerRegistry::dispatch (which validates every request):
/// job.* on the connection thread (crates/ba-daemon/src/server.rs) and the config.* control
/// handlers (crates/ba-daemon/src/actor.rs).
const DAEMON_DIRECT: &[&str] = &[
    "job.list",
    "job.status",
    "job.wait",
    "job.cancel",
    "config.get",
    "config.set",
];

/// config keys that could touch the GPU or the daemon's lifetime if a request with them were
/// (wrongly) applied. Dropped from generated config.set params before mutating them.
const UNSAFE_CONFIG_KEYS: &[&str] = &[
    "gpu",
    "cycles_device",
    "default_engine",
    "idle_shutdown_secs",
];

fn safe_params(name: &str, mut params: Value) -> Value {
    if name != "config.set" {
        return params;
    }
    if let Some(obj) = params.as_object_mut() {
        for key in UNSAFE_CONFIG_KEYS {
            obj.remove(*key);
        }
    }
    params
}

/// The daemon side of P-SPEC-3: the daemon validates every request with the same validator, so
/// params the command's schema rejects come back as VALIDATION_ERROR on every request path
/// (ba describe --errors: VALIDATION_ERROR = the params failed the command's schema).
#[tear_pbt::test]
fn p_spec_daemon_rejects_invalid_params_on_every_path() {
    let _stop = DaemonStop;
    let g = per_command_of(Some(DAEMON_DIRECT), |s| {
        let name = s.name.clone();
        let schema = s.params_schema.clone();
        let base = valid(&s.params_schema)
            .map(move |v| safe_params(&name, v))
            .filter_with_tries(64, move |v| conforms(v, &schema));
        mutation_of(base, &s.params_schema)
    });
    property(g, |cx, (name, (params, mutation))| {
        let Some(mutation) = mutation else {
            assume!(false);
            return;
        };
        let schema = schema(&name);
        let bad = apply(&params, &mutation);
        assume!(!conforms(&bad, schema));
        prop_assert!(!validate_params(&bad, schema).is_empty() || mutation.kind == "pattern");
        cx.collect(&name);
        let response = Daemon::get().call(&name, bad.clone());
        prop_assert!(
            response["ok"] == Value::Bool(false)
                && response["error"]["code"] == "VALIDATION_ERROR",
            "{name}: daemon should reject {bad} ({} mutation at {}) with VALIDATION_ERROR, answered {response}",
            mutation.kind,
            mutation.expected_path
        );
    })
    .runs(400)
    .check();
}
