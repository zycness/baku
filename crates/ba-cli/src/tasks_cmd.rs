//! `ba task add|set|note`, `ba put`, `ba wait` and `ba status` (config `tasks`): flags to the
//! params of `ba_supervisor::tasks`, which the MCP tools task, put, wait and status share.

use crate::error::CliError;
use crate::output as out;
use ba_cli::args::Globals;
use ba_protocol::{BaConfig, CommandError};
use ba_supervisor::tasks::{self, Store};
use serde_json::{Map, Value, json};

const USAGE: &str = "Usage:
  ba task add \"<title>\" --as ROLE [--origin TEXT | --origin-file FILE] [--parent tN] [--to ROLE] [--needs tN...]
  ba task set tN --as ROLE [--to ROLE] [--state open|doing|blocked|review|done|cancelled] [--needs tN...]
  ba task note tN --as ROLE \"<text>\"
  ba put NAME PATH --as ROLE [--from NAME...] [--task tN]
  ba wait --as ROLE [--job SESSION:JOB_ID] [--timeout_ms N]
  ba status";

/// The words this module answers, when config `tasks` is on.
pub fn is_tasks_word(word: &str) -> bool {
    matches!(word, "task" | "put" | "wait" | "status")
}

/// Whether the task system is on (config `tasks`, env BAKU_TASKS), read only for its own words.
pub fn enabled() -> Result<bool, CliError> {
    BaConfig::load()
        .map(|config| config.tasks)
        .map_err(|e| CliError::validation(e.to_string()))
}

fn command_error(error: CommandError) -> CliError {
    let mut cli = CliError::new(error.code.as_str(), error.message);
    if let Some(hint) = error.fix_hint {
        cli = cli.with_hint(hint);
    }
    if let Some(details) = error.details {
        cli = cli.with_details(details);
    }
    cli
}

/// `tokens` as positionals plus flags; `--needs`/`--from` take every value up to the next flag.
fn split(tokens: &[String], flags: &[&str]) -> Result<(Vec<String>, Map<String, Value>), CliError> {
    let mut positionals = Vec::new();
    let mut params = Map::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        let Some(flag) = token.strip_prefix("--") else {
            positionals.push(token.clone());
            i += 1;
            continue;
        };
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (flag, None),
        };
        if !flags.contains(&name) {
            return Err(CliError::parse(format!("unknown flag '--{name}'")).with_hint(USAGE));
        }
        if matches!(name, "needs" | "from") {
            let mut values: Vec<Value> = inline.into_iter().map(Value::String).collect();
            i += 1;
            while i < tokens.len() && !tokens[i].starts_with("--") {
                values.push(json!(tokens[i]));
                i += 1;
            }
            params.insert(name.to_string(), Value::Array(values));
            continue;
        }
        let value = match inline {
            Some(value) => value,
            None => {
                i += 1;
                tokens.get(i).cloned().ok_or_else(|| {
                    CliError::parse(format!("--{name} needs a value")).with_hint(USAGE)
                })?
            }
        };
        let value = match name {
            "timeout_ms" => json!(value.parse::<u64>().map_err(|_| CliError::validation(
                format!("--timeout_ms takes a whole number, not '{value}'")
            ))?),
            "origin-file" => {
                // cmd.exe does not expand ~; the CLI does so every platform reads it alike.
                let file = ba_protocol::platform::expand_home(&value);
                let text = std::fs::read_to_string(&file).map_err(|e| {
                    CliError::validation(format!("--origin-file {}: {e}", file.display()))
                })?;
                params.insert("origin".into(), json!(text));
                i += 1;
                continue;
            }
            _ => json!(value),
        };
        params.insert(name.to_string(), value);
        i += 1;
    }
    Ok((positionals, params))
}

fn positional(positionals: &[String], index: usize, what: &str) -> Result<Value, CliError> {
    positionals
        .get(index)
        .map(|p| json!(p))
        .ok_or_else(|| CliError::parse(format!("missing {what}")).with_hint(USAGE))
}

fn too_many(positionals: &[String], expected: usize) -> Result<(), CliError> {
    match positionals.get(expected) {
        Some(extra) => {
            Err(CliError::parse(format!("unexpected argument '{extra}'")).with_hint(USAGE))
        }
        None => Ok(()),
    }
}

fn run_inner(globals: &Globals, word: &str, tokens: &[String]) -> Result<Value, CliError> {
    if tokens.iter().any(|t| t == "--help" || t == "-h") {
        return Ok(json!({"usage": USAGE}));
    }
    let root = ba_supervisor::resolve_runtime_root(globals.runtime_dir.as_deref());
    let store = Store::new(&root);
    match word {
        "task" => {
            let (op, rest) = tokens.split_first().ok_or_else(|| {
                CliError::parse("ba task needs add, set or note").with_hint(USAGE)
            })?;
            let (positionals, mut params) = match op.as_str() {
                "add" => split(
                    rest,
                    &["as", "origin", "origin-file", "parent", "to", "needs"],
                )?,
                "set" => split(rest, &["as", "to", "state", "needs"])?,
                "note" => split(rest, &["as"])?,
                other => {
                    return Err(
                        CliError::parse(format!("unknown task verb '{other}'")).with_hint(USAGE)
                    );
                }
            };
            params.insert("op".into(), json!(op));
            match op.as_str() {
                "add" => {
                    params.insert("title".into(), positional(&positionals, 0, "the title")?);
                    too_many(&positionals, 1)?;
                }
                "set" => {
                    params.insert("id".into(), positional(&positionals, 0, "the task id")?);
                    too_many(&positionals, 1)?;
                }
                _ => {
                    params.insert("id".into(), positional(&positionals, 0, "the task id")?);
                    params.insert(
                        "text".into(),
                        positional(&positionals, 1, "the note's text")?,
                    );
                    too_many(&positionals, 2)?;
                }
            }
            store.task(&Value::Object(params)).map_err(command_error)
        }
        "put" => {
            let (positionals, mut params) = split(tokens, &["as", "from", "task"])?;
            params.insert(
                "name".into(),
                positional(&positionals, 0, "the artifact name")?,
            );
            // `put` canonicalizes the path in the supervisor; expand ~ first because cmd.exe
            // does not, and keep the rest relative to the caller's directory as on Unix.
            let path = positional(&positionals, 1, "the path")?;
            let path = path.as_str().unwrap_or_default();
            params.insert(
                "path".into(),
                json!(
                    ba_protocol::platform::expand_home(path)
                        .display()
                        .to_string()
                ),
            );
            too_many(&positionals, 2)?;
            store.put(&Value::Object(params)).map_err(command_error)
        }
        "wait" => {
            let (positionals, params) = split(tokens, &["as", "job", "timeout_ms"])?;
            too_many(&positionals, 0)?;
            store
                .wait(&Value::Object(params), &mut || {})
                .map_err(command_error)
        }
        _ => {
            let (positionals, _) = split(tokens, &[])?;
            too_many(&positionals, 0)?;
            let config = BaConfig::load().map_err(|e| CliError::validation(e.to_string()))?;
            tasks::status(&root, &config).map_err(command_error)
        }
    }
}

/// Run `ba <word> ...` and return the exit status.
pub fn run(globals: &Globals, word: &str, tokens: &[String]) -> i32 {
    match run_inner(globals, word, tokens) {
        Ok(value) => {
            out::print_json(&value, globals.pretty);
            0
        }
        Err(error) => {
            out::print_error(&error, globals.pretty);
            error.exit
        }
    }
}
