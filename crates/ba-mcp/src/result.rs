//! MCP tools/call results, shared by every transport.
//!
//! A successful call returns the daemon's result as `structuredContent` (it
//! validates against the tool's outputSchema, see [`crate::tools::output_schema`])
//! and the same JSON as text, plus an image block per preview for commands that render: a picture is
//! only ever an image block, never base64 in the text ([`take_images`]). A
//! failed call returns `isError: true` with the error as `structuredContent`
//! ([`error_value`]) and as text: a line that leads with the stable code, then the
//! error JSON on a second line. A daemon built from another commit adds one
//! `daemon_stale:` line after the text, never to `structuredContent`.
//!
//! The text stays complete because clients differ in what they pass on: OpenCode's
//! direct MCP tools show the model only the text blocks, and its code mode hands a
//! script `structuredContent` on success but only the text, as the thrown Error's
//! message, on error.
//!
//! The modern (stateless) wrappers [`modern_result`] and [`modern_error`] name
//! the target session and spell job hints as the `job_wait` tool; legacy output
//! is unchanged.

use crate::client::{
    CODE_CONNECTION_ERROR, CODE_DAEMON_ERROR, CODE_PROTOCOL_ERROR, CODE_TIMEOUT, ClientError,
};
use crate::image::take_images;
use crate::tools::{DESCRIBE_TOOL, SESSION_TOOL};
use ba_protocol::ErrorCode;
use ba_spec::CommandSpec;
use serde_json::{Map, Value, json};

/// Byte budget of the error message in an error's first text line (the JSON on
/// the second line has all of it).
const MAX_ERROR_LINE_MESSAGE: usize = 600;

/// A successful tool result: `structuredContent` is the daemon result itself.
pub fn tool_result(spec: &CommandSpec, result: &Value) -> Value {
    format_tool_result(spec, result, true)
}

/// A successful modern (stateless) tool result: [`tool_result`] with a job
/// acceptance's hint addressed to `session` and spelled as the `job_wait` tool.
/// Every other result, images included, is exactly [`tool_result`]'s.
pub fn modern_result(spec: &CommandSpec, result: &Value, session: &str) -> Value {
    if spec.name == "scene.validate" && result["background"] != true {
        let mut addressed = result.clone();
        if let Some(issues) = addressed.get_mut("issues").and_then(Value::as_array_mut) {
            for issue in issues {
                if let Some(params) = issue
                    .pointer_mut("/fix/params")
                    .and_then(Value::as_object_mut)
                {
                    params.insert("session".into(), json!(session));
                }
            }
        }
        return format_tool_result(spec, &addressed, false);
    }
    if result["background"] != true {
        return format_tool_result(spec, result, false);
    }
    format_tool_result(spec, &modern_acceptance(result, session), false)
}

/// A background job's acceptance as modern MCP shows it: the target session and a
/// one-line `job_wait {"session":…, "job_id":…}` hint, which a pooled client needs
/// because no switched-to session stands in for the routing key; it stays brief
/// because every background reply pays for it.
fn modern_acceptance(accepted: &Value, session: &str) -> Value {
    let mut accepted = accepted.clone();
    let Some(object) = accepted.as_object_mut() else {
        return accepted;
    };
    let target = object
        .get("session")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(session)
        .to_string();
    let job = object
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("<job_id>")
        .to_string();
    object.insert(
        "hint".to_string(),
        json!(format!(
            "Call job_wait {{\"session\": \"{target}\", \"job_id\": \"{job}\"}} (stream_progress: true for per-frame progress); that session's scene calls queue behind the job."
        )),
    );
    object.insert("session".to_string(), json!(target));
    object.insert("job_wait".into(), json!({"session":target,"job_id":job}));
    accepted
}

pub(crate) fn format_tool_result(
    spec: &CommandSpec,
    result: &Value,
    session_switch: bool,
) -> Value {
    let mut structured = match result {
        Value::Object(_) => result.clone(),
        // Result schemas are objects; keep a stray scalar visible all the same.
        other => json!({"result": other}),
    };
    if structured["background"] == true {
        mcp_job_accepted(&mut structured, session_switch);
    }
    if session_switch || spec.name == "scene.validate" {
        drop_cli_lines(&mut structured);
    }
    // job.wait wraps the command's result. Attach that result's images
    // just as for a foreground render, never on each status poll.
    let waited = spec.name == "job.wait" && structured["state"] == "succeeded";
    let images = if spec.returns_image || waited {
        let (images, warnings) = take_images(if waited {
            &structured["result"]
        } else {
            &structured
        });
        for warning in warnings {
            add_warning(&mut structured, warning);
        }
        images
    } else {
        Vec::new()
    };
    let text = serde_json::to_string(&structured).unwrap_or_else(|_| "null".to_string());
    let mut content = vec![json!({"type": "text", "text": text})];
    content.extend(images);
    json!({"content": content, "structuredContent": structured, "isError": false})
}

/// Appends a note to the result's `warnings` list, which every image command's result has.
fn add_warning(result: &mut Value, warning: String) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    match object
        .entry("warnings")
        .or_insert_with(|| Value::Array(Vec::new()))
    {
        Value::Array(warnings) => warnings.push(Value::String(warning)),
        other => *other = json!([warning]),
    }
}

/// The `daemon_stale` object when the daemon that answered is not this CLI's build.
///
/// `None` for a daemon that predates the protocol's `build` field counts as stale, as does any
/// other commit; a matching build returns `None` so normal output is unchanged.
pub fn daemon_stale(daemon: Option<&str>, cli: &str, session: &str) -> Option<Value> {
    if daemon == Some(cli) {
        return None;
    }
    Some(json!({
        "daemon": daemon.unwrap_or("unknown"),
        "cli": cli,
        "hint": format!(
            "Session '{session}' runs daemon build {}, this client is build {cli}; restart the older one: the daemon (save, then ba daemon restart --session {session}) or this ba CLI / MCP server.",
            daemon.unwrap_or("unknown")
        ),
    }))
}

/// [`daemon_stale`] as a one-line notice for text output.
pub fn daemon_stale_line(daemon: Option<&str>, cli: &str, session: &str) -> Option<String> {
    daemon_stale(daemon, cli, session).map(|notice| {
        format!(
            "daemon_stale: {}",
            notice["hint"].as_str().unwrap_or_default()
        )
    })
}

/// Inserts `daemon_stale` into a JSON object result; a scalar result is left alone. The exit
/// status is never changed: a stale daemon is reported, not treated as a failure.
pub fn attach_daemon_stale(value: &mut Value, daemon: Option<&str>, cli: &str, session: &str) {
    let Some(notice) = daemon_stale(daemon, cli, session) else {
        return;
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("daemon_stale".to_string(), notice);
    }
}

/// Appends the non-blocking daemon build notice to a tool result's text block; the
/// `structuredContent` is untouched, so strict output schemas still validate.
pub fn attach_daemon_stale_notice(
    tool: &mut Value,
    daemon: Option<&str>,
    cli: &str,
    session: &str,
) {
    let Some(line) = daemon_stale_line(daemon, cli, session) else {
        return;
    };
    if let Some(Value::String(text)) = tool
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .and_then(|content| content.first_mut())
        .and_then(|block| block.get_mut("text"))
    {
        text.push('\n');
        text.push_str(&line);
    }
}

/// Removes the CLI-only `cli` line of every ready-to-send `{command, params, cli}` object (a
/// scene.validate issue's fix): over MCP the params object is the call.
fn drop_cli_lines(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if object.contains_key("command") && object.contains_key("params") {
                object.remove("cli");
            }
            object.values_mut().for_each(drop_cli_lines);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_cli_lines),
        _ => {}
    }
}

/// A server-answered tool's result, in the same shape as [`tool_result`].
pub(crate) fn tool_text(value: &Value) -> Value {
    json!({"content": [{"type": "text", "text": value.to_string()}], "structuredContent": value, "isError": false})
}

/// A background job's acceptance as MCP shows it: the daemon's CLI-only `cli` line gives way to
/// the [`SESSION_TOOL`] switch, the way to keep working while the job holds this session.
fn mcp_job_accepted(accepted: &mut Value, session_switch: bool) {
    let Some(object) = accepted.as_object_mut() else {
        return;
    };
    object.remove("cli");
    if !session_switch {
        return;
    }
    let session = object
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or("<this session>");
    let switch = format!(
        " Use {SESSION_TOOL} {{\"name\": \"<other>\"}} to work in another session meanwhile \
         (started on first use), and {SESSION_TOOL} {{\"name\": \"{session}\"}} to come back for \
         job_wait."
    );
    if let Some(Value::String(hint)) = object.get_mut("hint") {
        hint.push_str(&switch);
    }
}

/// A failed tool call. `command` is the called command; a validation error then
/// names [`DESCRIBE_TOOL`] for the parameter types and defaults the compact inputSchema leaves out.
pub fn tool_error_result(error: &ClientError, command: Option<&str>) -> Value {
    error_result(error_value(error, command))
}

/// [`tool_error_result`]'s envelope around an error object already built.
fn error_result(structured: Value) -> Value {
    let text = format!("{}\n{structured}", error_line(&structured));
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": structured,
        "isError": true,
    })
}

/// A failed modern (stateless) tool call: [`tool_error_result`] with the target
/// `session` in the error and hints that fit MCP (no `ba_session_use`, no daemon
/// autostart; job hints use the `job_wait` tool).
pub fn modern_error(error: &ClientError, command: &str, session: &str) -> Value {
    let mut structured = error_value(error, Some(command));
    if let Some(object) = structured.as_object_mut() {
        let hint = object
            .get("fix_hint")
            .and_then(Value::as_str)
            .map(|hint| modern_hint(hint, command, session));
        if let Some(hint) = hint {
            object.insert("fix_hint".to_string(), json!(hint));
        }
        object.insert("session".to_string(), json!(session));
    }
    error_result(structured)
}

/// A daemon or client hint as a modern response shows it: the legacy session
/// switch and daemon autostart give way to calls that carry the session.
fn modern_hint(hint: &str, command: &str, session: &str) -> String {
    if hint.contains("ba_session_use") {
        return format!(
            "Job ids belong to one session. Call session_list for live sessions, then call {} again with the owning \"session\".",
            command.replace('.', "_")
        );
    }
    if hint.contains("next call auto-starts") {
        return format!(
            "Session '{session}' is not reachable. Call session_list for live sessions; session_open with \"session\": \"{session}\" and a path creates or replaces it."
        );
    }
    if hint.contains("ba daemon start") {
        return format!(
            "Call session_list for live sessions; session_open with \"session\": \"{session}\" and a path creates or replaces it."
        );
    }
    hint.to_string()
}

/// The error object every tool error carries, whether ba-mcp or the daemon raised
/// it: `{ok: false, code, message, retryable, fix_hint?, params?, details?,
/// describe?}`. `params` lists the failing parameter paths (`params.frame`,
/// `params.objects[0]`) when the error names them.
pub fn error_value(error: &ClientError, command: Option<&str>) -> Value {
    let mut out = Map::new();
    out.insert("ok".into(), json!(false));
    out.insert("code".into(), json!(error.code));
    out.insert("message".into(), json!(error.message));
    out.insert("retryable".into(), json!(retryable(&error.code)));
    if let Some(hint) = &error.fix_hint {
        out.insert("fix_hint".into(), json!(mcp_hint(hint, command)));
    }
    let params = param_paths(error.details.as_ref());
    if !params.is_empty() {
        out.insert("params".into(), json!(params));
    }
    if let Some(details) = &error.details {
        let mut details = details.clone();
        // The CLI line (shell-quoted --json) is for the ba CLI only.
        details.as_object_mut().map(|details| details.remove("cli"));
        out.insert("details".into(), details);
    }
    if let Some(command) = command
        && error.code == ErrorCode::ValidationError.as_str()
    {
        out.insert(
            "describe".into(),
            json!(format!(
                "Call {DESCRIBE_TOOL} {{\"command\": \"{command}\"}} for every parameter with its type and default (code mode: await tools.baku.{DESCRIBE_TOOL}({{command: \"{command}\"}}))."
            )),
        );
    }
    Value::Object(out)
}

/// A daemon hint as MCP shows it: each `ba describe <command>` (quoted with backticks or quotes,
/// as the daemon and handlers write it) becomes the [`DESCRIBE_TOOL`] call, with `command` for a
/// `<command>` placeholder.
fn mcp_hint(hint: &str, command: Option<&str>) -> String {
    const CLI: &str = "ba describe";
    let mut out = String::with_capacity(hint.len());
    let mut rest = hint;
    while let Some(at) = rest.find(CLI) {
        let quote = rest[..at]
            .chars()
            .next_back()
            .filter(|c| matches!(c, '`' | '\'' | '"'));
        let Some(quote) = quote else {
            out.push_str(&rest[..at + CLI.len()]);
            rest = &rest[at + CLI.len()..];
            continue;
        };
        let after = &rest[at + CLI.len()..];
        let Some(close) = after.find(quote) else {
            break;
        };
        let target = match after[..close].trim() {
            "" | "<command>" => command.unwrap_or("<command>"),
            name => name,
        };
        let lead = rest[..at - quote.len_utf8()]
            .strip_suffix("Run ")
            .map(|lead| format!("{lead}Call "))
            .unwrap_or_else(|| rest[..at - quote.len_utf8()].to_string());
        out.push_str(&lead);
        out.push_str(&format!("{DESCRIBE_TOOL} {{\"command\": \"{target}\"}}"));
        rest = &after[close + quote.len_utf8()..];
    }
    out.push_str(rest);
    out
}

/// The daemon's VALIDATION_ERROR for `errors` from `ba_spec::validate_params`
/// (same message, hint and details), for arguments ba-mcp rejects itself.
pub fn validation_error(command: &str, errors: &[String]) -> ClientError {
    ClientError::new(
        ErrorCode::ValidationError.as_str(),
        format!("Invalid parameters for '{command}': {}", errors.join("; ")),
    )
    .with_hint(format!(
        "Run `ba describe {command}` to inspect required fields and types."
    ))
    .with_details(json!({"command": command, "errors": errors}))
}

/// `CODE: message (params: a, b) Fix: hint` on one line.
fn error_line(error: &Value) -> String {
    let text = |key: &str| error.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut line = format!(
        "{}: {}",
        text("code"),
        truncate(text("message"), MAX_ERROR_LINE_MESSAGE)
    );
    if let Some(params) = error.get("params").and_then(Value::as_array) {
        let names: Vec<&str> = params.iter().filter_map(Value::as_str).collect();
        line.push_str(&format!(" (params: {})", names.join(", ")));
    }
    if let Some(hint) = error.get("fix_hint").and_then(Value::as_str) {
        line.push_str(" Fix: ");
        line.push_str(hint);
    }
    line.replace('\n', " ")
}

/// Every error code an agent can see, daemon and MCP client codes alike: `{code, meaning,
/// fix, retryable}` each (`ba describe --errors`, `ba_describe {"errors": true}`). Errors
/// carry a `fix_hint` more specific than `fix`.
pub fn error_catalog() -> Value {
    let mut codes: Vec<Value> = ErrorCode::ALL
        .iter()
        .map(|code| {
            json!({
                "code": code.as_str(),
                "meaning": code.meaning(),
                "fix": code.fix_hint(),
                "retryable": code.is_retryable(),
                "exit": exit_code(code.as_str()),
            })
        })
        .collect();
    for (code, meaning, fix) in [
        (
            CODE_CONNECTION_ERROR,
            "The client cannot reach the session's daemon, or the daemon closed the connection.",
            "Check session_list for the original session. A mutating call whose connection dropped may have run: inspect the scene before retrying.",
        ),
        (
            CODE_DAEMON_ERROR,
            "MCP: the session daemon could not be started.",
            "Read the message and the daemon log; check the Blender library path and config.",
        ),
        (
            "SERVER_BUSY",
            "The pooled startup or lock wait budget is full.",
            "Retry after another startup or wait completes.",
        ),
        (
            "SESSION_CAPACITY",
            "All GPU resident slots are occupied or the checkpoint budget is exhausted.",
            "Finish a job or save and close a session you own before trying again.",
        ),
        (
            "SESSION_RESTORE_FAILED",
            "The parked scene could not be restored safely.",
            "Check the build and checkpoint files. The checkpoint is retained on restore failure.",
        ),
        (
            "OUTCOME_UNKNOWN",
            "The request may have run but its result could not be confirmed.",
            "Check session_info or job_list. Do not repeat a mutation blindly.",
        ),
        (
            CODE_PROTOCOL_ERROR,
            "MCP: the daemon answered with a malformed response.",
            "Report it with the command; client and daemon versions may differ.",
        ),
    ] {
        codes.push(
            json!({"code": code, "meaning": meaning, "fix": fix, "retryable": retryable(code), "exit": exit_code(code)}),
        );
    }
    json!({
        "errors": codes,
        "exit_codes": ba_protocol::error::EXIT_CODES
            .iter()
            .map(|(code, meaning)| (code.to_string(), json!(meaning)))
            .collect::<serde_json::Map<String, Value>>(),
    })
}

/// The ba CLI's exit status for an error code (`ba describe --errors`): the daemon's codes
/// map themselves ([`ErrorCode::exit_code`]); of the client's own, SESSION_LIMIT is a state
/// and the rest (connection, daemon start, protocol, client timeout) are failures.
pub fn exit_code(code: &str) -> i32 {
    match serde_json::from_value::<ErrorCode>(json!(code)) {
        Ok(code) => code.exit_code(),
        Err(_) if code == "SESSION_LIMIT" => EXIT_STATE,
        Err(_) => EXIT_FAILURE,
    }
}

pub use ba_protocol::error::{
    EXIT_CHECK_FAILED, EXIT_FAILURE, EXIT_NOT_FOUND, EXIT_STATE, EXIT_USAGE,
};

/// Whether the same call may succeed when retried unchanged: the daemon's codes
/// say so themselves; of the MCP client's own codes, a timeout or a lost
/// connection may (the session restarts).
pub fn retryable(code: &str) -> bool {
    match serde_json::from_value::<ErrorCode>(json!(code)) {
        Ok(code) => code.is_retryable(),
        Err(_) => code == CODE_TIMEOUT || code == CODE_CONNECTION_ERROR || code == "SERVER_BUSY",
    }
}

/// Failing parameter paths: the `params...` prefix of each validator message in
/// `details.errors`, then `details.param` / `details.params` / `details.field` when
/// a handler names them (`details.parameter` for the CLI's unknown-flag errors).
pub fn param_paths(details: Option<&Value>) -> Vec<String> {
    let Some(details) = details else {
        return Vec::new();
    };
    let mut paths: Vec<String> = Vec::new();
    let mut add = |path: String| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    for message in details
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if let Some((path, _)) = message.split_once(": ")
            && (path == "params" || path.starts_with("params.") || path.starts_with("params["))
        {
            add(path.to_string());
        }
    }
    for key in ["param", "params", "field", "parameter"] {
        match details.get(key) {
            Some(Value::String(name)) => add(param_path(name)),
            Some(Value::Array(names)) => names
                .iter()
                .filter_map(Value::as_str)
                .for_each(|name| add(param_path(name))),
            _ => {}
        }
    }
    paths
}

fn param_path(name: &str) -> String {
    if name == "params" || name.starts_with("params.") || name.starts_with("params[") {
        name.to_string()
    } else {
        format!("params.{name}")
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_errors_name_the_failing_params() {
        let error = ClientError::new("VALIDATION_ERROR", "Invalid parameters for 'object.create': params.name: missing required parameter")
            .with_hint("Run `ba describe object.create`.")
            .with_details(json!({"command": "object.create", "errors": ["params.name: missing required parameter", "params.size: expected type number, got string"]}));
        let value = error_value(&error, Some("object.create"));
        assert_eq!(value["params"], json!(["params.name", "params.size"]));
        assert_eq!(value["retryable"], false);
        assert!(value["describe"].as_str().unwrap().contains("ba_describe"));
        let line = error_line(&value);
        assert!(line.starts_with("VALIDATION_ERROR: Invalid parameters"));
        assert!(line.contains(
            "(params: params.name, params.size) Fix: Call ba_describe {\"command\": \"object.create\"}."
        ));
    }

    #[test]
    fn hints_name_ba_describe_instead_of_the_cli() {
        let hint = |text: &str| mcp_hint(text, Some("scene.object_inspect"));
        assert_eq!(
            hint("Run 'ba describe <command>' to inspect fields."),
            "Call ba_describe {\"command\": \"scene.object_inspect\"} to inspect fields."
        );
        assert_eq!(
            hint("Check the array length in `ba describe` for this command."),
            "Check the array length in ba_describe {\"command\": \"scene.object_inspect\"} for this command."
        );
        assert_eq!(
            hint("see \"ba describe config.set\"; then retry"),
            "see ba_describe {\"command\": \"config.set\"}; then retry"
        );
        // Unquoted or unterminated mentions stay as they are.
        assert_eq!(hint("ba describe is the CLI"), "ba describe is the CLI");
        assert_eq!(hint("Run `ba describe x"), "Run `ba describe x");
    }

    #[test]
    fn retryable_follows_the_code() {
        assert!(retryable("TIMEOUT"));
        assert!(retryable("BLENDER_ERROR"));
        assert!(retryable("CONNECTION_ERROR"));
        assert!(!retryable("NOT_FOUND"));
        assert!(!retryable("PROTOCOL_ERROR"));
    }

    fn spec(name: &str, returns_image: bool) -> CommandSpec {
        CommandSpec {
            name: name.to_string(),
            category: "test".to_string(),
            summary: String::new(),
            description: String::new(),
            side_effects: String::new(),
            cost_hint: String::new(),
            params_schema: json!({"type": "object"}),
            result_schema: json!({"type": "object"}),
            examples: Vec::new(),
            mutating: false,
            scene_write: ba_spec::schema::SceneWrite::Never,
            returns_image,
            plane: ba_spec::CommandPlane::Scene,
        }
    }

    /// A tool result's structuredContent, checked against its first text block.
    fn payload(tool: &Value) -> Value {
        let text = tool["content"][0]["text"].as_str().expect("text content");
        let structured = tool["structuredContent"].clone();
        assert_eq!(
            serde_json::from_str::<Value>(text.lines().last().unwrap()).unwrap(),
            structured
        );
        structured
    }

    fn acceptance(cmd: &str) -> Value {
        json!({
            "accepted": true, "background": true, "job_id": "job-000001",
            "cmd": cmd, "state": "queued", "session": "shots",
            "hint": "Call job.wait {\"job_id\": \"job-000001\"} for the result.",
            "cli": "ba --session shots job.wait --job_id job-000001",
        })
    }

    #[test]
    fn modern_acceptance_hints_the_session_and_job_wait() {
        let spec = spec("render.frame", false);
        let result = modern_result(&spec, &acceptance("render.frame"), "shots");
        let structured = payload(&result);
        assert_eq!(structured["accepted"], true);
        assert_eq!(structured["session"], "shots");
        assert!(structured.get("cli").is_none());
        // The hint carries the arguments a script can copy straight into the call; it is
        // kept short because every background reply is paid for by every session.
        assert_eq!(
            structured["job_wait"],
            json!({"session": "shots", "job_id": "job-000001"})
        );
        let hint = structured["hint"].as_str().unwrap();
        assert_eq!(
            hint,
            "Call job_wait {\"session\": \"shots\", \"job_id\": \"job-000001\"} \
             (stream_progress: true for per-frame progress); that session's scene calls queue \
             behind the job."
        );
        assert!(!hint.contains("ba_session_use"), "{hint}");
        assert_eq!(result["content"].as_array().unwrap().len(), 1);

        // Legacy keeps its switched-session hint and drops only the CLI line.
        let legacy = tool_result(&spec, &acceptance("render.frame"));
        assert!(legacy["structuredContent"].get("cli").is_none());
        assert!(
            legacy["structuredContent"]["hint"]
                .as_str()
                .unwrap()
                .contains("ba_session_use")
        );
    }

    #[test]
    fn modern_acceptance_supplies_a_missing_session() {
        let result = modern_result(
            &spec("scene.inspect", false),
            &json!({"background": true, "job_id": "job-2", "hint": "Call job.wait"}),
            "shot04",
        );
        let structured = payload(&result);
        assert_eq!(structured["session"], "shot04");
        assert!(
            structured["hint"]
                .as_str()
                .unwrap()
                .contains("job_wait {\"session\": \"shot04\", \"job_id\": \"job-2\"}")
        );
    }

    #[test]
    fn modern_errors_name_the_session_and_modern_tools() {
        let error = ClientError::new("VALIDATION_ERROR", "Invalid parameters")
            .with_hint("Run `ba describe render.frame` for types.")
            .with_details(json!({"command": "render.frame", "cli": "ba render.frame"}));
        let result = modern_error(&error, "render.frame", "shot04");
        assert_eq!(result["isError"], true);
        let structured = payload(&result);
        assert_eq!(structured["session"], "shot04");
        assert_eq!(structured["code"], "VALIDATION_ERROR");
        assert_eq!(structured["details"], json!({"command": "render.frame"}));
        let hint = structured["fix_hint"].as_str().unwrap();
        assert_eq!(
            hint,
            "Call ba_describe {\"command\": \"render.frame\"} for types."
        );
        assert!(
            structured["describe"]
                .as_str()
                .unwrap()
                .contains("ba_describe {\"command\": \"render.frame\"}")
        );

        // The legacy error is unchanged: no target, same keys.
        let legacy = tool_error_result(&error, Some("render.frame"));
        assert!(legacy["structuredContent"].get("session").is_none());
        assert_eq!(legacy["structuredContent"]["fix_hint"], hint);
    }

    #[test]
    fn modern_errors_replace_legacy_session_and_autostart_hints() {
        let error = ClientError::new("NOT_FOUND", "Unknown job").with_hint(
            "Switch with ba_session_use {\"name\": \"shots\"}, then call job_wait again.",
        );
        let structured = payload(&modern_error(&error, "job.wait", "main"));
        let hint = structured["fix_hint"].as_str().unwrap();
        assert!(!hint.contains("ba_session_use"), "{hint}");
        assert!(
            hint.contains("session_list") && hint.contains("job_wait"),
            "{hint}"
        );

        let error = ClientError::new("CONNECTION_ERROR", "no daemon socket")
            .with_hint("Start the session (ba daemon start); the next call auto-starts it.");
        let structured = payload(&modern_error(&error, "session.ping", "shot04"));
        let hint = structured["fix_hint"].as_str().unwrap();
        assert!(!hint.contains("auto-starts") && !hint.contains("ba daemon start"));
        assert!(
            hint.contains("session_list") && hint.contains("'shot04'"),
            "{hint}"
        );
    }

    #[test]
    fn modern_results_keep_images_and_user_data() {
        let path = std::env::temp_dir().join(format!(
            "ba-mcp-modern-result-{}-{:?}.png",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, b"\x89PNG\r\n\x1a\npixels").unwrap();
        let result = modern_result(
            &spec("render.frame", true),
            &json!({"custom": {"keep": 1}, "preview": {"path": path.display().to_string()}}),
            "shot04",
        );
        let structured = payload(&result);
        assert_eq!(structured["custom"], json!({"keep": 1}));
        assert!(structured.get("warnings").is_none());
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["mimeType"], "image/png");
        std::fs::remove_file(path).ok();
    }
}
