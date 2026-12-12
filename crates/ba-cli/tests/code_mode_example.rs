//! The code-mode example scripts stay in step with the tools and keep running.
//!
//! tests/fixtures/code-mode-shots.js drives ba through MCP tools (`tools.ba.<tool>(...)`)
//! and tests/fixtures/code-mode-shots-shell.js the same loop through the harness shell
//! (`ba("<cmd>", {...})` per command, `["<cmd>", {...}]` rows for one `ba script` call). Every call
//! must name a registered command and pass only its parameter names (canonical ones:
//! deprecated names are not in the specs), with every required one present. The live tests
//! run both through tests/fixtures/run-code-mode.mjs, which hands a script results and errors
//! the way OpenCode code mode does (`tools.ba` over `ba mcp` stdio, or a `tools.shell` that
//! runs bash), in an auto-started GPU-free daemon (Cycles on the CPU, tiny frames); they are
//! skipped when neither node nor bun is on PATH. The live runs are Unix-only (their harness
//! shell is bash); the static checks below run on every platform.

use ba_mcp::tools::DESCRIBE_TOOL;
use ba_spec::SpecRegistry;
use ba_spec::job_options::{JOB_OPTION_KEYS, accepts_job_options};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;

const EXAMPLE: &str = "crates/ba-cli/tests/fixtures/code-mode-shots.js";
const SHELL_EXAMPLE: &str = "crates/ba-cli/tests/fixtures/code-mode-shots-shell.js";
#[cfg(unix)]
const RUNNER: &str = "crates/ba-cli/tests/fixtures/run-code-mode.mjs";

fn repo_file(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("read {}: {e}", full.display()))
}

/// One `tools.ba.<tool>(...)` call: the tool, and the top-level keys of its argument
/// when that is an object literal (None for any other argument). `spread` is true
/// when the literal spreads another object, so required keys cannot be checked.
#[derive(Debug)]
struct Call {
    tool: String,
    keys: Option<Vec<String>>,
    spread: bool,
}

fn tool_calls(source: &str) -> Vec<Call> {
    let mut calls = Vec::new();
    let mut rest = source;
    while let Some(at) = rest.find("tools.ba.") {
        rest = &rest[at + "tools.ba.".len()..];
        let name_len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let tool = rest[..name_len].to_string();
        let after = rest[name_len..].trim_start();
        assert!(after.starts_with('('), "tools.ba.{tool} is not called");
        let argument = after[1..].trim_start();
        let (keys, spread) = if argument.starts_with('{') {
            let (keys, spread) = object_keys(argument);
            (Some(keys), spread)
        } else {
            (None, false)
        };
        calls.push(Call { tool, keys, spread });
    }
    calls
}

/// The shell example's calls: `ba("<cmd>", {...})` and the `["<cmd>", {...}]` rows of a
/// `ba script` run, with the command's MCP tool name.
fn shell_calls(source: &str, registry: &SpecRegistry) -> Vec<Call> {
    let mut calls = Vec::new();
    for opener in ["ba(\"", "[\""] {
        let mut rest = source;
        while let Some(at) = rest.find(opener) {
            rest = &rest[at + opener.len()..];
            let Some(end) = rest.find('"') else { break };
            let command = &rest[..end];
            let after = rest[end + 1..].trim_start();
            if !command.contains('.') || !after.starts_with(',') {
                continue;
            }
            let spec = registry
                .get(command)
                .unwrap_or_else(|| panic!("{SHELL_EXAMPLE}: {command} is no command"));
            let argument = after[1..].trim_start();
            let (keys, spread) = if argument.starts_with('{') {
                let (keys, spread) = object_keys(argument);
                (Some(keys), spread)
            } else {
                (None, false)
            };
            calls.push(Call {
                tool: spec.mcp_tool_name(),
                keys,
                spread,
            });
        }
    }
    calls
}

/// Top-level keys of the object literal `text` starts with: `key: value`,
/// `"key": value` and shorthand `key`, skipping strings, template literals and
/// nested brackets. Returns whether it has a `...spread`.
fn object_keys(text: &str) -> (Vec<String>, bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut keys = Vec::new();
    let mut spread = false;
    let mut depth = 0usize;
    let mut expect_key = true;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '"' | '\'' | '`' => {
                let start = i;
                i = skip_string(&chars, i);
                if depth == 1 && expect_key && c != '`' {
                    keys.push(chars[start + 1..i - 1].iter().collect());
                    expect_key = false;
                }
                continue;
            }
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            ',' if depth == 1 => expect_key = true,
            ':' if depth == 1 => expect_key = false,
            '.' if depth == 1 && expect_key && chars[i..].starts_with(&['.', '.', '.']) => {
                spread = true;
                expect_key = false;
                i += 3;
                continue;
            }
            c if depth == 1 && expect_key && (c.is_ascii_alphabetic() || c == '_' || c == '$') => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$')
                {
                    i += 1;
                }
                keys.push(chars[start..i].iter().collect());
                expect_key = false;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    (keys, spread)
}

/// Index just past the string literal opening at `start` (template literals skip
/// their `${...}` parts by brace depth).
fn skip_string(chars: &[char], start: usize) -> usize {
    let quote = chars[start];
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '$' if quote == '`' && chars.get(i + 1) == Some(&'{') => {
                let mut depth = 0;
                while i < chars.len() {
                    match chars[i] {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            c if c == quote => return i + 1,
            _ => {}
        }
        i += 1;
    }
    panic!("unterminated string literal");
}

/// Parameter names a schema accepts at the top level, alternatives included.
fn schema_properties(schema: &Value, out: &mut BTreeSet<String>) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        out.extend(properties.keys().cloned());
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        for alternative in schema
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            schema_properties(alternative, out);
        }
    }
}

fn check_calls(calls: &[Call], origin: &str, registry: &SpecRegistry) -> usize {
    for call in calls {
        if call.tool == DESCRIBE_TOOL {
            assert_eq!(
                call.keys.as_deref(),
                Some(&["command".to_string()][..]),
                "{origin}: {call:?}"
            );
            continue;
        }
        let spec = registry
            .all()
            .into_iter()
            .find(|spec| spec.mcp_tool_name() == call.tool)
            .unwrap_or_else(|| panic!("{origin}: tools.ba.{} is no MCP tool", call.tool));
        let Some(keys) = &call.keys else { continue };
        let mut allowed = BTreeSet::new();
        schema_properties(&spec.params_schema, &mut allowed);
        if accepts_job_options(&spec.name) {
            allowed.extend(JOB_OPTION_KEYS.iter().map(|key| key.to_string()));
        }
        for key in keys {
            assert!(
                allowed.contains(key),
                "{origin}: tools.ba.{} has no parameter '{key}' (accepts {allowed:?})",
                call.tool
            );
        }
        if !call.spread {
            for required in spec.params_schema["required"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let required = required.as_str().unwrap();
                assert!(
                    keys.iter().any(|key| key == required),
                    "{origin}: tools.ba.{} misses required '{required}'",
                    call.tool
                );
            }
        }
    }
    calls.len()
}

#[test]
fn example_calls_match_the_tools() {
    let registry = SpecRegistry::load_all();
    let example = repo_file(EXAMPLE);
    let calls = check_calls(&tool_calls(&example), EXAMPLE, &registry);
    assert!(calls >= 15, "parsed only {calls} calls in {EXAMPLE}");
    let shell = repo_file(SHELL_EXAMPLE);
    let calls = check_calls(&shell_calls(&shell, &registry), SHELL_EXAMPLE, &registry);
    assert!(calls >= 15, "parsed only {calls} calls in {SHELL_EXAMPLE}");
}

#[test]
fn key_parser_reads_literals() {
    let calls = tool_calls(
        r#"await tools.ba.camera_fit({ camera: shot.camera, objects: ["a", "b"], "fill": f({x: 1}), apply })
        await tools.ba.job_wait({ job_id, label: `${a.b}, c: d`, ...rest })
        await tools.ba[name](args); await tools.ba.scene_inspect(args)"#,
    );
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].tool, "camera_fit");
    assert_eq!(
        calls[0].keys.as_ref().unwrap(),
        &["camera", "objects", "fill", "apply"]
    );
    assert!(!calls[0].spread);
    assert_eq!(calls[1].keys.as_ref().unwrap(), &["job_id", "label"]);
    assert!(calls[1].spread);
    assert!(calls[2].keys.is_none());
}

/// The daemon and the CLI run with a cleared environment, so they need the library search
/// path the test was started with: without it the spawned `ba-daemon` resolves
/// `libbaku.so` through the rpath baked in at build time (the installed library),
/// which may predate this checkout's shim (no `ba_rna_*` symbols the new binding calls, so
/// every `D.<collection>` comes back undefined). A lane run exports its own library here.
#[cfg(unix)]
fn forward_lib_env(command: &mut Command) {
    for key in ["LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "BAKU_LIB_DIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

#[cfg(unix)]
fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    names.iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

/// Runs `script` with the runner (`shell`: tools.shell only, else over `ba mcp`) in a
/// fresh runtime dir and session, and returns its result.
#[cfg(unix)]
fn run_example(script: &str, shell: bool, label: &str) -> Option<Value> {
    let Some(js) = find_on_path(&["node", "bun"]) else {
        eprintln!("skipped: neither node nor bun is on PATH");
        return None;
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // One session per test: the shell tests run in parallel and must not share a scene.
    let tag = format!("{label}-{}", std::process::id());
    // /tmp: socket paths must fit in 100 bytes (macOS's $TMPDIR alone is 53).
    let runtime = std::path::Path::new("/tmp").join(format!("ba-code-mode-example-{tag}"));
    let _ = std::fs::remove_dir_all(&runtime);
    std::fs::create_dir_all(&runtime).unwrap();
    let session = format!("code-mode-example-{tag}");
    let ba = env!("CARGO_BIN_EXE_ba");
    let ba_dir = Path::new(ba).parent().unwrap();
    let path = format!(
        "{}:{}:/usr/bin:/bin",
        js.parent().unwrap().display(),
        ba_dir.display()
    );
    let mut command = Command::new(&js);
    command.current_dir(&root).arg(RUNNER);
    if shell {
        command.args(["--shell", script]);
    } else {
        command.args([script, "--session", &session]);
    }
    command
        .env_clear()
        .env("PATH", &path)
        .env("BA", ba)
        .env("BAKU_SESSION", &session)
        .env("HOME", &runtime)
        .env("BAKU_CONFIG", runtime.join("config.json"))
        .env("BAKU_GPU", "0")
        .env("BAKU_RUNTIME_DIR", &runtime);
    // After env_clear: it drops what is set before it.
    forward_lib_env(&mut command);
    let output = command.output().unwrap();
    let mut stop = Command::new(ba);
    stop.args(["daemon", "stop", "--session", &session])
        .env_clear()
        .env("PATH", &path)
        .env("HOME", &runtime)
        .env("BAKU_CONFIG", runtime.join("config.json"))
        .env("BAKU_GPU", "0")
        .env("BAKU_RUNTIME_DIR", &runtime);
    // After env_clear: it drops what is set before it.
    forward_lib_env(&mut stop);
    let _ = stop.output();
    let _ = std::fs::remove_dir_all(&runtime);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    Some(serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("{stdout}")))
}

#[cfg(unix)]
fn check_result(result: &Value) {
    assert_eq!(
        result["shots"],
        serde_json::json!(["sh010 CamWide 1-12", "sh020 CamClose 13-24"])
    );
    let missing = result["health"]["no_material"]["items"].as_array().unwrap();
    assert!(missing.iter().any(|name| name == "Hero"), "{result}");
    let framing = result["framing"].as_array().unwrap();
    assert_eq!(framing[0]["fixed"], false, "{result}");
    assert_eq!(framing[1]["fixed"], true, "{result}");
    assert_eq!(framing[1]["before"][1]["in_frame"], false, "{result}");
    for shot in framing {
        for row in shot["after"].as_array().unwrap() {
            assert_eq!(row["in_frame"], true, "{result}");
            assert_eq!(row["cropped"], serde_json::json!([]), "{result}");
        }
    }
    assert_eq!(result["contact_sheet"]["tiles_rendered"], 4, "{result}");
    let sheet = PathBuf::from(result["contact_sheet"]["path"].as_str().unwrap());
    assert!(sheet.is_file(), "{result}");
    assert_eq!(result["sequence"]["state"], "succeeded", "{result}");
    assert_eq!(result["sequence"]["frames"], 6, "{result}");
    let _ = std::fs::remove_dir_all(sheet.parent().unwrap());
}

#[test]
#[cfg(unix)]
fn example_runs_through_ba_mcp() {
    if let Some(result) = run_example(EXAMPLE, false, "mcp") {
        check_result(&result);
    }
}

#[test]
#[cfg(unix)]
fn example_runs_through_the_shell() {
    if let Some(result) = run_example(SHELL_EXAMPLE, true, "shell") {
        check_result(&result);
    }
}

/// The shell route's error path: a failing command throws with the CLI's error fields, and
/// a script run names the call that failed.
#[test]
#[cfg(unix)]
fn shell_helpers_throw_the_cli_error() {
    let helpers: String = repo_file(SHELL_EXAMPLE)
        .split("\nconst subject")
        .next()
        .unwrap()
        .to_string();
    let probe = std::env::temp_dir().join(format!("ba-shell-helpers-{}.js", std::process::id()));
    std::fs::write(
        &probe,
        format!(
            "{helpers}\nconst out = {{}}\ntry {{ await ba(\"render.frame\", {{ samples: 0 }}) }} catch (e) {{ out.single = {{ code: e.code, retryable: e.retryable, params: e.params, hint: !!e.fix_hint, message: e.message }} }}\ntry {{ await baMany([[\"session.ping\", {{}}], [\"scene.inspct\", {{}}], [\"session.ping\", {{}}]]) }} catch (e) {{ out.many = {{ code: e.code, message: e.message }} }}\nreturn out\n"
        ),
    )
    .unwrap();
    let result = run_example(probe.to_str().unwrap(), true, "helpers");
    let _ = std::fs::remove_file(&probe);
    let Some(result) = result else { return };
    assert_eq!(result["single"]["code"], "VALIDATION_ERROR", "{result}");
    assert_eq!(result["single"]["retryable"], false, "{result}");
    assert_eq!(
        result["single"]["params"],
        serde_json::json!(["params.samples"]),
        "{result}"
    );
    assert_eq!(result["single"]["hint"], true, "{result}");
    assert!(
        result["single"]["message"]
            .as_str()
            .unwrap()
            .starts_with("VALIDATION_ERROR: ")
    );
    assert_eq!(result["many"]["code"], "SCRIPT_ERROR", "{result}");
    assert!(
        result["many"]["message"]
            .as_str()
            .unwrap()
            .contains("scene.inspct"),
        "{result}"
    );
}
