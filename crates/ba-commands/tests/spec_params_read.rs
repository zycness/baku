//! Every parameter a command's spec accepts is read by its handler: its name appears as a string
//! literal in the handler or in a function the handler reaches (by name, within ba-commands), or
//! the parameter is listed in [`HANDLED_ELSEWHERE`] with the reason. A param the spec documents
//! but no code reads is accepted and silently ignored, as asset.export's selected_only and frame
//! range once were. Source scan only, no Blender.

use ba_spec::job_options::JOB_OPTION_KEYS;
use ba_spec::{CommandSpec, SpecRegistry};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// (command, param, why the handler's code does not name it).
/// Job options (background, job_name), which every spec lists, are the daemon's.
const HANDLED_ELSEWHERE: &[(&str, &str, &str)] = &[
    (
        "session.reset",
        "clear_snapshots",
        "ba_spec::ResetSpec parses the reset for both the daemon and pending sessions",
    ),
    (
        "job.wait",
        "stream_progress",
        "ba-daemon streams the job's progress frames before the handler's result",
    ),
];

/// String literals and identifiers (called or passed by name) of one function body or
/// registered expression.
#[derive(Default)]
struct Body {
    literals: BTreeSet<String>,
    idents: BTreeSet<String>,
}

enum Token {
    Str(String),
    Ident(String),
    Punct(u8),
}

/// String literal contents, identifiers and punctuation of Rust source; comments and char
/// literals are skipped.
fn tokens(src: &str) -> Vec<Token> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == b'/' && next == Some(b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && next == Some(b'*') {
            let end = src[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
            i = end;
        } else if c == b'r' && matches!(next, Some(b'"' | b'#')) && {
            let hashes = src[i + 1..].bytes().take_while(|&h| h == b'#').count();
            b.get(i + 1 + hashes) == Some(&b'"')
        } {
            let hashes = src[i + 1..].bytes().take_while(|&h| h == b'#').count();
            let start = i + 2 + hashes;
            let close = format!("\"{}", "#".repeat(hashes));
            let end = src[start..].find(&close).map_or(b.len(), |e| start + e);
            out.push(Token::Str(src[start..end].to_string()));
            i = (end + close.len()).min(b.len());
        } else if c == b'"' {
            let mut s = String::new();
            i += 1;
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\\' {
                    if let Some(&e) = b.get(i + 1) {
                        s.push(match e {
                            b'n' => '\n',
                            b't' => '\t',
                            other => other as char,
                        });
                    }
                    i += 2;
                    continue;
                }
                let ch = src[i..].chars().next().unwrap();
                s.push(ch);
                i += ch.len_utf8();
            }
            out.push(Token::Str(s));
            i += 1;
        } else if c == b'\'' {
            // A char literal ('x', '\n', '\u{..}'); otherwise a lifetime or label.
            if next == Some(b'\\') {
                i += 2;
                while i < b.len() && b[i] != b'\'' {
                    i += 1;
                }
                i += 1;
            } else if let Some(ch) = src[i + 1..].chars().next()
                && src[i + 1 + ch.len_utf8()..].starts_with('\'')
            {
                i += 2 + ch.len_utf8();
            } else {
                i += 1;
            }
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(Token::Ident(src[start..i].to_string()));
        } else {
            if !c.is_ascii_whitespace() {
                out.push(Token::Punct(c));
            }
            i += 1;
        }
    }
    out
}

fn body(tokens: &[Token]) -> Body {
    let mut out = Body::default();
    for token in tokens {
        match token {
            Token::Str(s) => {
                out.literals.insert(s.clone());
            }
            Token::Ident(name) => {
                out.idents.insert(name.clone());
            }
            Token::Punct(_) => {}
        }
    }
    out
}

/// Index just past the token closing the bracket opened at `open`.
fn matching(tokens: &[Token], open: usize, (o, c): (u8, u8)) -> usize {
    let mut depth = 0;
    for (k, token) in tokens.iter().enumerate().skip(open) {
        match token {
            Token::Punct(p) if *p == o => depth += 1,
            Token::Punct(p) if *p == c => {
                depth -= 1;
                if depth == 0 {
                    return k + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// Adds the file's function bodies (by name) and registered expressions (by command).
fn parse(
    src: &str,
    fns: &mut BTreeMap<String, Vec<Body>>,
    registered: &mut BTreeMap<String, Body>,
) {
    // In-file unit tests: a #[cfg(test)] mod at the end.
    let tests = src
        .match_indices("#[cfg(test)]")
        .find(|(at, tag)| src[at + tag.len()..].trim_start().starts_with("mod "));
    let src = tests.map_or(src, |(at, _)| &src[..at]);
    let tokens = tokens(src);
    for k in 0..tokens.len() {
        match (&tokens[k], tokens.get(k + 1), tokens.get(k + 2)) {
            (Token::Ident(kw), Some(Token::Ident(name)), _) if kw == "fn" => {
                // The body is the first `{` after the signature; a `;` first means none
                // (outside brackets: [f64; 3] in a signature is neither).
                let mut depth = 0i32;
                let open = (k + 2..tokens.len())
                    .find(|&j| match tokens[j] {
                        Token::Punct(b'(' | b'[') => {
                            depth += 1;
                            false
                        }
                        Token::Punct(b')' | b']') => {
                            depth -= 1;
                            false
                        }
                        Token::Punct(b'{' | b';') => depth == 0,
                        _ => false,
                    })
                    .filter(|&j| matches!(tokens[j], Token::Punct(b'{')));
                if let Some(open) = open {
                    let end = matching(&tokens, open, (b'{', b'}'));
                    fns.entry(name.clone())
                        .or_default()
                        .push(body(&tokens[open..end]));
                }
            }
            // Consts and statics (key lists) are reached by name like functions.
            (Token::Ident(kw), Some(Token::Ident(name)), _) if kw == "const" || kw == "static" => {
                let end = (k + 2..tokens.len())
                    .find(|&j| matches!(tokens[j], Token::Punct(b';')))
                    .unwrap_or(tokens.len());
                fns.entry(name.clone())
                    .or_default()
                    .push(body(&tokens[k + 2..end]));
            }
            (Token::Ident(name), Some(Token::Punct(b'(')), Some(Token::Str(command)))
                if name == "register" =>
            {
                let end = matching(&tokens, k + 1, (b'(', b')'));
                registered.insert(command.clone(), body(&tokens[k + 3..end]));
            }
            _ => {}
        }
    }
}

fn scan(
    dir: &Path,
    fns: &mut BTreeMap<String, Vec<Body>>,
    registered: &mut BTreeMap<String, Body>,
) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scan(&path, fns, registered);
        } else if path.extension().is_some_and(|e| e == "rs") {
            parse(&std::fs::read_to_string(&path).unwrap(), fns, registered);
        }
    }
}

/// Every string literal of `root` and of the functions it names, transitively (same-named
/// functions are merged, which only errs towards counting a param as read).
fn reachable_literals(root: &Body, fns: &BTreeMap<String, Vec<Body>>) -> BTreeSet<String> {
    let mut literals = root.literals.clone();
    let mut seen = BTreeSet::new();
    let mut queue: Vec<&String> = root.idents.iter().collect();
    while let Some(name) = queue.pop() {
        if !seen.insert(name) {
            continue;
        }
        for b in fns.get(name).into_iter().flatten() {
            literals.extend(b.literals.iter().cloned());
            queue.extend(b.idents.iter().filter(|i| !seen.contains(i)));
        }
    }
    literals
}

/// Top-level parameter names of a params schema, root anyOf/oneOf alternatives included.
fn param_names(schema: &Value) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = schema["properties"]
        .as_object()
        .into_iter()
        .flat_map(|p| p.keys().cloned())
        .collect();
    for key in ["anyOf", "oneOf"] {
        for alt in schema[key].as_array().into_iter().flatten() {
            names.extend(param_names(alt));
        }
    }
    names
}

/// "command.param" for every param of a ba-commands handler that no reachable code names,
/// minus [`HANDLED_ELSEWHERE`]; and the commands with no ba-commands handler.
fn unread_params(specs: &[&CommandSpec]) -> (Vec<String>, Vec<String>) {
    let mut fns = BTreeMap::new();
    let mut registered = BTreeMap::new();
    scan(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut fns,
        &mut registered,
    );
    let mut unread = Vec::new();
    let mut unhandled = Vec::new();
    for spec in specs {
        let Some(root) = registered.get(&spec.name) else {
            unhandled.push(spec.name.clone());
            continue;
        };
        let literals = reachable_literals(root, &fns);
        for param in param_names(&spec.params_schema) {
            let excused = JOB_OPTION_KEYS.contains(&param.as_str())
                || HANDLED_ELSEWHERE
                    .iter()
                    .any(|(c, p, _)| *c == spec.name && *p == param);
            if !excused && !literals.contains(&param) {
                unread.push(format!("{}.{param}", spec.name));
            }
        }
    }
    (unread, unhandled)
}

#[test]
fn every_spec_param_is_read_by_its_handler() {
    let registry = SpecRegistry::load_all();
    let (unread, unhandled) = unread_params(&registry.all());
    assert!(
        unread.is_empty(),
        "spec params no handler code reads (read them, drop them from the spec, or list them in \
         HANDLED_ELSEWHERE with the reason): {unread:?}"
    );
    // Every command has its handler here except the daemon's own.
    assert!(
        unhandled
            .iter()
            .all(|c| c.starts_with("job.") || c.starts_with("pool.")),
        "{unhandled:?}"
    );
    // Allowlist entries must still name real params, so they cannot outlive what they excuse.
    for (command, param, _) in HANDLED_ELSEWHERE {
        let spec = registry.get(command).unwrap_or_else(|| panic!("{command}"));
        assert!(
            param_names(&spec.params_schema).contains(*param),
            "HANDLED_ELSEWHERE {command}.{param} is not a param any more"
        );
    }
}

/// The scan catches a param added to a spec that no handler reads.
#[test]
fn an_unread_param_is_caught() {
    let mut export = SpecRegistry::find_command("asset.export").unwrap();
    export.params_schema["properties"]["zz_ignored"] = json!({"type": "boolean"});
    let (unread, _) = unread_params(&[&export]);
    assert_eq!(unread, vec!["asset.export.zz_ignored"]);
}
