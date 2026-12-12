//! Every RNA path and ba command that shipped text names exists. The texts are read from their
//! sources, so new text is checked without a list to keep: the fix_hints where the Rust source
//! defines them, every spec's prose (summary, description, side effects, cost, example notes and
//! each schema description, script functions included) through ba-spec, the guide as `ba guide` prints it, the hints
//! scene.validate builds at run time, and every string literal of the JavaScript each run carries
//! (script::js_sources: the builtin modules and the program's first line).
//!
//! A reference is a dotted name: `C.`/`D.`/`bpy.context.`/`bpy.data.` paths, `scene.` paths,
//! `view_layer.` paths and paths on a datablock the text names (`material.`, `ob.`, `object.`,
//! `mesh.`, `world.`, `light.`, `image.`) resolve through script.run on a fresh scene, one
//! attribute at a time; a name followed by `(` must be a function. `ns.verb` with a command
//! namespace is a registered command (`ba.ns.verb` too), or else a path on the scene;
//! `config.<key>` is a config key; `bpy.ops.<id>` (and a two-part name that is no path) an
//! operator. Any other name whose root is a global of the script runtime (`ba`, `fs`, `bpy`,
//! `JSON`, ...) resolves on it the same way; `Class.member` names an instance member (on the
//! prototype), as `Matrix.inverted` does. A hint's `Set {...} on the scene` names scene
//! paths. Skipped, as prose this cannot resolve: names on roots that are no runtime global
//! (local variables in examples, result fields such as `stats.mean_luma`), file names,
//! `{placeholders}` and `${...}` (values), paths below a pointer that is unset on a fresh
//! scene, and hints passed as a bare variable whose text is not bound to a hint name. EXEMPT
//! lists the references that are meant not to exist, each in the text it is in; an entry that
//! matches nothing fails.

#![cfg(feature = "script")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

// ------------------------------------------------------------------ Rust source: hint strings

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Punct(char),
}

/// Rust tokens with their line: identifiers, string literals (decoded) and punctuation; comments,
/// numbers, char literals and lifetimes are dropped.
fn lex(src: &str) -> Vec<(Tok, usize)> {
    let c: Vec<char> = src.chars().collect();
    let (mut i, mut line, mut out) = (0, 1, Vec::new());
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
            i += 1;
        } else if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && at(i + 1) == '/' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && at(i + 1) == '*' {
            let mut depth = 0;
            loop {
                if i >= c.len() {
                    break;
                }
                if c[i] == '/' && at(i + 1) == '*' {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && at(i + 1) == '/' {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if c[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
        } else if (ch == 'r' && (at(i + 1) == '"' || at(i + 1) == '#'))
            || (ch == 'b' && at(i + 1) == 'r' && (at(i + 2) == '"' || at(i + 2) == '#'))
        {
            let start_line = line;
            let mut j = i + if ch == 'b' { 2 } else { 1 };
            let mut hashes = 0;
            while at(j) == '#' {
                hashes += 1;
                j += 1;
            }
            if at(j) != '"' {
                // An identifier such as `r` or `br`.
                out.push((Tok::Ident(ch.to_string()), line));
                i += 1;
                continue;
            }
            j += 1;
            let mut text = String::new();
            loop {
                if j >= c.len() {
                    break;
                }
                if c[j] == '"' && (0..hashes).all(|k| at(j + 1 + k) == '#') {
                    j += 1 + hashes;
                    break;
                }
                if c[j] == '\n' {
                    line += 1;
                }
                text.push(c[j]);
                j += 1;
            }
            out.push((Tok::Str(text), start_line));
            i = j;
        } else if ch == '"' || (ch == 'b' && at(i + 1) == '"') {
            let start_line = line;
            let mut j = i + if ch == 'b' { 2 } else { 1 };
            let mut text = String::new();
            while j < c.len() && c[j] != '"' {
                if c[j] == '\\' {
                    let e = at(j + 1);
                    match e {
                        'n' => text.push('\n'),
                        't' => text.push('\t'),
                        'r' => text.push('\r'),
                        '0' => text.push('\0'),
                        '\n' => {
                            line += 1;
                            j += 2;
                            while j < c.len() && c[j].is_whitespace() {
                                if c[j] == '\n' {
                                    line += 1;
                                }
                                j += 1;
                            }
                            continue;
                        }
                        'u' => {
                            while j < c.len() && c[j] != '}' {
                                j += 1;
                            }
                            text.push('?');
                            j += 1;
                            continue;
                        }
                        'x' => {
                            text.push('?');
                            j += 4;
                            continue;
                        }
                        other => text.push(other),
                    }
                    j += 2;
                } else {
                    if c[j] == '\n' {
                        line += 1;
                    }
                    text.push(c[j]);
                    j += 1;
                }
            }
            out.push((Tok::Str(text), start_line));
            i = j + 1;
        } else if ch == '\'' {
            // A char literal ('x', '\n', '\'', '\u{..}'), else a lifetime.
            if at(i + 1) == '\\' {
                let mut j = i + 2;
                while j < c.len() && c[j] != '\'' {
                    j += 1;
                }
                i = j + 1;
            } else if at(i + 2) == '\'' {
                i += 3;
            } else {
                i += 1;
                while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') {
                    i += 1;
                }
            }
        } else if ch.is_alphabetic() || ch == '_' {
            let mut j = i;
            while j < c.len() && (c[j].is_alphanumeric() || c[j] == '_') {
                j += 1;
            }
            out.push((Tok::Ident(c[i..j].iter().collect()), line));
            i = j;
        } else if ch.is_ascii_digit() {
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '.') {
                if c[i] == '.' && !at(i + 1).is_ascii_digit() {
                    break;
                }
                i += 1;
            }
        } else {
            out.push((Tok::Punct(ch), line));
            i += 1;
        }
    }
    out
}

/// The tokens outside `#[cfg(test)] mod .. { }`: test code is not shipped text.
fn without_tests(toks: Vec<(Tok, usize)>) -> Vec<(Tok, usize)> {
    let pattern = [
        Tok::Punct('#'),
        Tok::Punct('['),
        Tok::Ident("cfg".into()),
        Tok::Punct('('),
        Tok::Ident("test".into()),
        Tok::Punct(')'),
        Tok::Punct(']'),
    ];
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let is_test = toks.len() >= i + pattern.len()
            && toks[i..i + pattern.len()]
                .iter()
                .zip(&pattern)
                .all(|(t, p)| &t.0 == p);
        if is_test {
            // Skip the attribute and the item it gates, to its closing brace or semicolon.
            let mut j = i + pattern.len();
            let mut depth = 0;
            while j < toks.len() {
                match toks[j].0 {
                    Tok::Punct('{') => depth += 1,
                    Tok::Punct('}') => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Tok::Punct(';') if depth == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            i = j + 1;
        } else {
            out.push(toks[i].clone());
            i += 1;
        }
    }
    out
}

/// Names whose value is hint text: variables, fields, JSON keys, consts (`..._HINT`) and the
/// parameters of hint-taking functions.
fn is_hint_name(name: &str) -> bool {
    matches!(name, "hint" | "fix_hint" | "fix")
        || name.ends_with("_HINT")
        || name.ends_with("_hint")
}

fn is_open(t: &Tok) -> bool {
    matches!(t, Tok::Punct('(' | '[' | '{'))
}
fn is_close(t: &Tok) -> bool {
    matches!(t, Tok::Punct(')' | ']' | '}'))
}

/// The expression starting at `from`: up to a `,` or `;` at its own depth, or the closer of the
/// bracket it sits in.
fn expr_end(toks: &[(Tok, usize)], from: usize) -> usize {
    let mut depth = 0i32;
    let mut i = from;
    while i < toks.len() {
        let t = &toks[i].0;
        if is_open(t) {
            depth += 1;
        } else if is_close(t) {
            if depth == 0 {
                return i;
            }
            depth -= 1;
        } else if depth == 0 && matches!(t, Tok::Punct(',' | ';')) {
            return i;
        }
        i += 1;
    }
    i
}

/// `fn name(..)` in these tokens: which argument (0-based, `self` not counted) of each
/// function is hint text (None: the function takes no hint).
fn hint_params(toks: &[(Tok, usize)]) -> BTreeMap<String, Option<usize>> {
    let mut map = BTreeMap::new();
    {
        for w in 0..toks.len().saturating_sub(2) {
            let (Tok::Ident(kw), Tok::Ident(name)) = (&toks[w].0, &toks[w + 1].0) else {
                continue;
            };
            if kw != "fn" {
                continue;
            }
            // Skip generics to the parameter list.
            let mut i = w + 2;
            if toks[i].0 == Tok::Punct('<') {
                let mut depth = 0;
                while i < toks.len() {
                    match toks[i].0 {
                        Tok::Punct('<') => depth += 1,
                        Tok::Punct('>') => {
                            depth -= 1;
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            if toks.get(i).map(|t| &t.0) != Some(&Tok::Punct('(')) {
                continue;
            }
            map.entry(name.clone()).or_insert(None);
            let mut index = 0;
            let mut p = i + 1;
            loop {
                let end = expr_end(toks, p);
                let param = &toks[p..end];
                let is_self = param.iter().any(|t| t.0 == Tok::Ident("self".into()));
                if let [(Tok::Ident(pname), _), (Tok::Punct(':'), _), ..] = param
                    && is_hint_name(pname)
                {
                    map.insert(name.clone(), Some(index));
                }
                if !is_self && !param.is_empty() {
                    index += 1;
                }
                if end >= toks.len() || toks[end].0 != Tok::Punct(',') {
                    break;
                }
                p = end + 1;
            }
        }
    }
    map
}

/// One hint's source text, or a hint passed as a bare variable (no text here).
struct Hint {
    at: String,
    text: Option<String>,
    var: Option<String>,
}

/// Every hint expression of one file: its string literals (a `format!` template's placeholders
/// are values), or the variable it names.
/// `params`: the hint argument of each function, those this file defines first.
fn file_hints(
    path: &Path,
    toks: &[(Tok, usize)],
    params: &BTreeMap<String, Option<usize>>,
) -> Vec<Hint> {
    let mut exprs: Vec<(usize, usize)> = Vec::new();
    let ident = |i: usize| match toks.get(i).map(|t| &t.0) {
        Some(Tok::Ident(s)) => Some(s.as_str()),
        _ => None,
    };
    let punct = |i: usize, p: char| toks.get(i).map(|t| &t.0) == Some(&Tok::Punct(p));
    let string = |i: usize| match toks.get(i).map(|t| &t.0) {
        Some(Tok::Str(s)) => Some(s.as_str()),
        _ => None,
    };
    for i in 0..toks.len() {
        // A call of a hint-taking function: its hint argument.
        if let Some(name) = ident(i)
            && let Some(&Some(index)) = params.get(name)
            && punct(i + 1, '(')
            && ident(i.wrapping_sub(1)) != Some("fn")
        {
            let mut p = i + 2;
            for _ in 0..index {
                let end = expr_end(toks, p);
                if !punct(end, ',') {
                    p = usize::MAX;
                    break;
                }
                p = end + 1;
            }
            if p != usize::MAX {
                exprs.push((p, expr_end(toks, p)));
            }
        }
        // let hint = ..; hint: ..; hint = ..; "fix_hint": ..; ["fix_hint"] = ..; const X_HINT: T = ..;
        let named = ident(i).or_else(|| string(i)).filter(|n| is_hint_name(n));
        if let Some(_name) = named {
            if ident(i.wrapping_sub(1)) == Some("fn") {
                continue;
            }
            let is_const = matches!(ident(i.wrapping_sub(1)), Some("const" | "static"));
            if is_const {
                let mut j = i + 1;
                while j < toks.len() && !punct(j, '=') && !punct(j, ';') {
                    j += 1;
                }
                if punct(j, '=') {
                    exprs.push((j + 1, expr_end(toks, j + 1)));
                }
            } else if (punct(i + 1, ':') && !punct(i + 2, ':'))
                || (punct(i + 1, '=') && !punct(i + 2, '='))
            {
                exprs.push((i + 2, expr_end(toks, i + 2)));
            } else if punct(i + 1, ']') && punct(i + 2, '=') && !punct(i + 3, '=') {
                exprs.push((i + 3, expr_end(toks, i + 3)));
            }
        }
        // .with_field("fix_hint", ..)
        if ident(i) == Some("with_field")
            && punct(i + 1, '(')
            && string(i + 2).is_some_and(is_hint_name)
        {
            exprs.push((i + 4, expr_end(toks, i + 4)));
        }
        // fn fix_hint(..) { body }
        if ident(i) == Some("fn") && ident(i + 1).is_some_and(|n| n == "fix_hint") {
            let mut j = i + 2;
            while j < toks.len() && !punct(j, '{') {
                j += 1;
            }
            let mut depth = 0;
            let start = j;
            while j < toks.len() {
                if is_open(&toks[j].0) {
                    depth += 1;
                } else if is_close(&toks[j].0) {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                j += 1;
            }
            exprs.push((start, j));
        }
    }
    let rel = path.to_string_lossy().into_owned();
    let mut hints = Vec::new();
    for (start, end) in exprs {
        let end = end.min(toks.len());
        if start >= end {
            continue;
        }
        let line = toks[start].1;
        let at = format!("{rel}:{line}");
        let strings: Vec<&str> = toks[start..end]
            .iter()
            .filter_map(|t| match &t.0 {
                Tok::Str(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        if strings.is_empty() {
            if let [(Tok::Ident(var), _)] = &toks[start..end] {
                // A hint passed as a variable: the text bound to it in this file.
                let bound: Vec<String> = binding(toks, var)
                    .map(|(s, e)| {
                        toks[s..e]
                            .iter()
                            .filter_map(|t| match &t.0 {
                                Tok::Str(s) => Some(placeholders(s)),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if bound.is_empty() {
                    hints.push(Hint {
                        at: at.clone(),
                        text: None,
                        var: Some(var.clone()),
                    });
                }
                for text in bound {
                    hints.push(Hint {
                        at: at.clone(),
                        text: Some(text),
                        var: None,
                    });
                }
            }
            continue;
        }
        for s in strings {
            hints.push(Hint {
                at: at.clone(),
                text: Some(placeholders(s)),
                var: None,
            });
        }
    }
    hints
}

/// The expression bound to `var` by `let [mut] var = ..` or `const|static var: T = ..`.
fn binding(toks: &[(Tok, usize)], var: &str) -> Option<(usize, usize)> {
    for i in 1..toks.len() {
        if toks[i].0 != Tok::Ident(var.into()) {
            continue;
        }
        let before = match &toks[i - 1].0 {
            Tok::Ident(k) => k.as_str(),
            _ => continue,
        };
        if !matches!(before, "let" | "mut" | "const" | "static") {
            continue;
        }
        let mut j = i + 1;
        while j < toks.len() && !matches!(toks[j].0, Tok::Punct('=' | ';')) {
            j += 1;
        }
        if j < toks.len() && toks[j].0 == Tok::Punct('=') {
            return Some((j + 1, expr_end(toks, j + 1)));
        }
    }
    None
}

/// `{name}`, `{0}`, `{}` and `{x:?}` are values; `{{`/`}}` are braces.
fn placeholders(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] == '{' && c.get(i + 1) == Some(&'{') {
            out.push('{');
            i += 2;
        } else if c[i] == '}' && c.get(i + 1) == Some(&'}') {
            out.push('}');
            i += 2;
        } else if c[i] == '{'
            && c.get(i + 1)
                .is_some_and(|n| *n == '}' || *n == ':' || n.is_alphanumeric() || *n == '_')
        {
            let close = c[i..].iter().position(|ch| *ch == '}');
            match close {
                Some(len) if !c[i..i + len].contains(&'"') && !c[i..i + len].contains(&' ') => {
                    out.push_str("<value>");
                    i += len + 1;
                }
                _ => {
                    out.push(c[i]);
                    i += 1;
                }
            }
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

/// References meant not to exist: the text they are in (its origin as the failure names it, or
/// that origin's prefix up to a space: `guide` is every guide line), the reference exactly as the
/// text writes it, and why.
const EXEMPT: &[(&str, &str, &str)] = &[
    (
        "guide",
        "ob.typo",
        "the guide's deliberate misspelling example (refused-assignment line)",
    ),
    (
        "guide",
        "bpy.ops.x.y",
        "the guide's placeholder operator in the spelling-examples line",
    ),
    (
        "spec schema.search description",
        "bpy.types",
        "Blender's API namespace the schema index covers; ba's bpy has no types",
    ),
    (
        "spec schema.search result/properties/items/items/properties/id",
        "bpy.types",
        "Blender's API namespace the schema index covers; ba's bpy has no types",
    ),
];

/// The EXEMPT entry (its index) that covers `name` in the text from `origin`.
fn exemption(origin: &str, name: &str) -> Option<usize> {
    EXEMPT.iter().position(|(source, reference, _)| {
        *reference == name
            && (origin == *source
                || origin
                    .strip_prefix(source)
                    .is_some_and(|rest| rest.starts_with(' ')))
    })
}

/// The string literals of JavaScript source ('..', "..", `..` with `${..}` as a value), with
/// comments and regular-expression literals skipped.
fn js_strings(src: &str) -> Vec<String> {
    let c: Vec<char> = src.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let mut out = Vec::new();
    let mut prev = ';';
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '/' && at(i + 1) == '/' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && at(i + 1) == '*' {
            i += 2;
            while i < c.len() && !(c[i] == '*' && at(i + 1) == '/') {
                i += 1;
            }
            i += 2;
        } else if ch == '/' && "(,=:[!&|?{};+-*%<>~^".contains(prev) {
            // A regular-expression literal.
            i += 1;
            let mut class = false;
            while i < c.len() && (class || c[i] != '/') {
                match c[i] {
                    '\\' => i += 1,
                    '[' => class = true,
                    ']' => class = false,
                    _ => {}
                }
                i += 1;
            }
            i += 1;
            prev = 'x';
        } else if ch == '\'' || ch == '"' || ch == '`' {
            let mut text = String::new();
            i += 1;
            while i < c.len() && c[i] != ch {
                if c[i] == '\\' {
                    text.push(at(i + 1));
                    i += 2;
                } else if ch == '`' && c[i] == '$' && at(i + 1) == '{' {
                    let mut depth = 0;
                    while i < c.len() {
                        match c[i] {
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
                    text.push_str("<value>");
                    i += 1;
                } else {
                    text.push(c[i]);
                    i += 1;
                }
            }
            out.push(text);
            i += 1;
            prev = 'x';
        } else {
            if !ch.is_whitespace() {
                prev = ch;
            }
            i += 1;
        }
    }
    out
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

// ------------------------------------------------------------------ references in text

/// A dotted name in text, and whether a call follows it.
fn dotted_names(text: &str) -> Vec<(String, bool)> {
    let c: Vec<char> = text.chars().collect();
    let word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let starts = (c[i].is_ascii_alphabetic() || c[i] == '_')
            && (i == 0 || !(word(c[i - 1]) || "./\\$-~@#:'`<".contains(c[i - 1])));
        if !starts {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut segs = 1;
        loop {
            while j < c.len() && word(c[j]) {
                j += 1;
            }
            if j + 1 < c.len() && c[j] == '.' && (c[j + 1].is_ascii_alphabetic() || c[j + 1] == '_')
            {
                j += 1;
                segs += 1;
            } else {
                break;
            }
        }
        let next = c.get(j).copied().unwrap_or(' ');
        if segs > 1
            && !"/-\\@".contains(next)
            && !(next == '.' && c.get(j + 1).is_some_and(|n| n.is_ascii_digit()))
        {
            out.push((c[i..j].iter().collect(), next == '('));
        }
        i = j.max(i + 1);
    }
    out
}

const FILE_EXTENSIONS: &[&str] = &[
    "json", "blend", "blend1", "png", "jpg", "jpeg", "exr", "mp4", "mov", "mkv", "wav", "flac",
    "mp3", "aac", "ogg", "py", "js", "mjs", "md", "txt", "toml", "log", "lock", "sock", "gz",
    "zip", "tar", "so", "dylib", "dll", "exe", "hdr", "tif", "tiff", "webp", "svg", "csv", "yaml",
    "yml", "html", "glsl", "rs", "sh", "cats",
];

/// What a dotted name must be.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Want {
    Command(String),
    /// A config key (`config.<key>`).
    ConfigKey(String),
    /// An operator id (`bpy.ops.<id>`), looked up with schema.describe.
    Operator(String),
    /// A path on a global of the script runtime, when that global exists.
    Global {
        root: String,
        attrs: Vec<String>,
        call: bool,
    },
    /// A JS root expression and the attributes after it; the last must be callable when `call`.
    Path {
        root: String,
        attrs: Vec<String>,
        call: bool,
        or_command: Option<String>,
    },
}

/// The probe datablocks' roots: a datablock type the text names, by the word it uses.
fn typed_root(word: &str) -> Option<&'static str> {
    Some(match word {
        "material" | "mat" => "__probe.material",
        "ob" | "obj" | "object" => "__probe.object",
        "mesh" | "me" => "__probe.mesh",
        "world" => "__probe.world",
        "light" => "__probe.light",
        "image" => "__probe.image",
        "view_layer" => "C.view_layer",
        _ => return None,
    })
}

fn classify(
    name: &str,
    call: bool,
    commands: &BTreeSet<String>,
    namespaces: &BTreeSet<String>,
) -> Option<Want> {
    let segs: Vec<String> = name.split('.').map(str::to_string).collect();
    if FILE_EXTENSIONS.contains(&segs.last().unwrap().to_ascii_lowercase().as_str()) {
        return None;
    }
    let path = |root: &str, attrs: &[String], or_command: Option<String>| {
        Some(Want::Path {
            root: root.into(),
            attrs: attrs.to_vec(),
            call,
            or_command,
        })
    };
    match segs[0].as_str() {
        "C" => path("C", &segs[1..], None),
        "D" => path("D", &segs[1..], None),
        "bpy" if segs.get(1).is_some_and(|s| s == "context") => path("C", &segs[2..], None),
        "bpy" if segs.get(1).is_some_and(|s| s == "data") => path("D", &segs[2..], None),
        "ba" if segs.len() == 3 && namespaces.contains(&segs[1]) => {
            Some(Want::Command(segs[1..].join(".")))
        }
        "bpy" if segs.len() == 4 && segs[1] == "ops" => Some(Want::Operator(segs[2..].join("."))),
        "config" if segs.len() == 2 && !commands.contains(name) => {
            Some(Want::ConfigKey(segs[1].clone()))
        }
        ns if namespaces.contains(ns) => {
            let command = (segs.len() == 2).then(|| name.to_string());
            if let Some(c) = command.as_ref().filter(|c| commands.contains(*c)) {
                return Some(Want::Command(c.clone()));
            }
            match (ns, typed_root(ns)) {
                ("scene", _) => path("C.scene", &segs[1..], command),
                (_, Some(root)) => path(root, &segs[1..], command),
                _ => path("C.scene", &segs, command),
            }
        }
        "scene" => path("C.scene", &segs[1..], None),
        word => match typed_root(word) {
            Some(root) => path(root, &segs[1..], None),
            None => Some(Want::Global {
                root: word.to_string(),
                attrs: segs[1..].to_vec(),
                call,
            }),
        },
    }
}

/// `Set {"a.b": v, ..} on the scene`: the keys are scene paths.
fn scene_sets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("Set {") {
        let after = &rest[at + 4..];
        if let Some(end) = after.find("} on the scene") {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&after[..=end]) {
                out.extend(map.keys().map(|k| format!("scene.{k}")));
            }
            rest = &after[end..];
        } else {
            break;
        }
    }
    out
}

// ------------------------------------------------------------------ the test

struct Text {
    origin: String,
    text: String,
}

fn spec_texts(specs: &[ba_spec::CommandSpec]) -> Vec<Text> {
    fn schema(origin: &str, value: &Value, out: &mut Vec<Text>) {
        match value {
            Value::Object(map) => {
                for (key, v) in map {
                    if key == "description"
                        && let Value::String(s) = v
                    {
                        out.push(Text {
                            origin: origin.to_string(),
                            text: s.clone(),
                        });
                    } else {
                        schema(&format!("{origin}/{key}"), v, out);
                    }
                }
            }
            Value::Array(items) => {
                for (i, v) in items.iter().enumerate() {
                    schema(&format!("{origin}/{i}"), v, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for spec in specs {
        let name = &spec.name;
        for (field, text) in [
            ("summary", &spec.summary),
            ("description", &spec.description),
            ("side_effects", &spec.side_effects),
            ("cost_hint", &spec.cost_hint),
        ] {
            out.push(Text {
                origin: format!("spec {name} {field}"),
                text: text.clone(),
            });
        }
        for (i, example) in spec.examples.iter().enumerate() {
            out.push(Text {
                origin: format!("spec {name} examples/{i}"),
                text: example.note.clone(),
            });
        }
        schema(
            &format!("spec {name} params"),
            &spec.params_schema,
            &mut out,
        );
        schema(
            &format!("spec {name} result"),
            &spec.result_schema,
            &mut out,
        );
    }
    out
}

#[test]
fn shipped_text_names_paths_and_commands_that_exist() {
    // The test dispatches commands: keep any config write off the user's config.
    let dir = std::env::temp_dir().join(format!("ba_text_references_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    ba_commands::handlers::config::set_config_path_override(Some(dir.join("config.json")));
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-text-references");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };

    // Commands and the script functions (bulk.*) describe shows like them.
    let functions = ba_spec::specs::script_functions();
    let commands: BTreeSet<String> = specs
        .names()
        .into_iter()
        .chain(functions.iter().map(|f| f.name.clone()))
        .chain(["session.list".to_string()]) // supervisor-only CLI command
        .collect();
    let config_keys: BTreeSet<String> = ba_spec::guide::config_keys(&specs).into_iter().collect();
    let namespaces: BTreeSet<String> = commands
        .iter()
        .filter_map(|c| c.split_once('.').map(|(ns, _)| ns.to_string()))
        .collect();

    // Texts: hints from the source, the specs, the guide.
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(&crates).unwrap().flatten() {
        rust_files(&entry.path().join("src"), &mut paths);
    }
    paths.sort();
    let files: Vec<(PathBuf, Vec<(Tok, usize)>)> = paths
        .iter()
        .map(|p| {
            (
                p.clone(),
                without_tests(lex(&std::fs::read_to_string(p).unwrap())),
            )
        })
        .collect();
    let mut global = BTreeMap::new();
    for (_, toks) in &files {
        for (name, index) in hint_params(toks) {
            if index.is_some() {
                global.insert(name, index);
            }
        }
    }
    let mut texts = Vec::new();
    let mut variables = BTreeSet::new();
    for (path, toks) in &files {
        let rel = path.strip_prefix(&crates).unwrap_or(path);
        let mut params = global.clone();
        params.extend(hint_params(toks));
        for hint in file_hints(rel, toks, &params) {
            match (hint.text, hint.var) {
                (Some(text), _) => texts.push(Text {
                    origin: format!("hint {}", hint.at),
                    text,
                }),
                (None, Some(var))
                    if !is_hint_name(&var)
                        && (var.starts_with(|c: char| c.is_lowercase())
                            || var.chars().all(|c| c.is_uppercase() || c == '_')) =>
                {
                    variables.insert(format!("{} ({var})", hint.at));
                }
                _ => {}
            }
        }
    }
    let hint_count = texts.len();
    for (module, source) in ba_commands::handlers::script::js_sources() {
        for s in js_strings(&source) {
            texts.push(Text {
                origin: format!("js {module}"),
                text: s,
            });
        }
    }
    let all: Vec<ba_spec::CommandSpec> =
        specs.all().into_iter().cloned().chain(functions).collect();
    texts.extend(spec_texts(&all));
    for (n, line) in ba_spec::guide::guide().lines().enumerate() {
        texts.push(Text {
            origin: format!("guide line {}", n + 1),
            text: line.to_string(),
        });
    }
    // The hints scene.validate builds at run time: the compositor's.
    ok(
        "script.run",
        json!({"code": r#"const group = D.node_groups.new("Comp", "CompositorNodeTree");
group.nodes.new("CompositorNodeRLayers");
C.scene.compositing_node_group = null;
return true;"#}),
    );
    let unbound = ok("scene.validate", json!({}))["issues"].clone();
    ok(
        "script.run",
        json!({"code": r#"C.scene.compositing_node_group = D.node_groups.get("Comp");
C.scene.render.use_compositing = false;
return true;"#}),
    );
    let disabled = ok("scene.validate", json!({}))["issues"].clone();
    for issue in unbound
        .as_array()
        .unwrap()
        .iter()
        .chain(disabled.as_array().unwrap())
    {
        if let Some(hint) = issue["fix_hint"].as_str() {
            texts.push(Text {
                origin: format!("scene.validate {} hint", issue["code"]),
                text: hint.to_string(),
            });
        }
    }
    ok("session.reset", json!({}));

    // References, each with the texts that name it.
    let mut wants: BTreeMap<Want, Vec<(String, String, String)>> = BTreeMap::new();
    let mut skipped = BTreeSet::new();
    for t in &texts {
        let mut names = dotted_names(&t.text);
        names.extend(scene_sets(&t.text).into_iter().map(|n| (n, false)));
        for (name, call) in names {
            match classify(&name, call, &commands, &namespaces) {
                Some(want) => {
                    wants
                        .entry(want)
                        .or_default()
                        .push((t.origin.clone(), name, t.text.clone()))
                }
                None => {
                    skipped.insert(name);
                }
            }
        }
    }

    // Resolve the paths through the live RNA, one attribute at a time.
    let paths: Vec<&Want> = wants
        .keys()
        .filter(|w| matches!(w, Want::Path { .. } | Want::Global { .. }))
        .collect();
    let mut program = String::from(
        "const __probe = {material: D.materials.new('__probe'), \
         object: D.objects.new('__probe', D.meshes.new('__probe_ob')), mesh: D.meshes.new('__probe'), \
         world: D.worlds.new('__probe'), light: D.lights.new('__probe', 'POINT'), \
         image: D.images.new('__probe', 4, 4)};\n\
         __probe.object.animation_data_create(); __probe.object.animation_data.action = D.actions.new('__probe');\n\
         const r = [];\n",
    );
    for want in &paths {
        let (root, attrs, call, global) = match want {
            Want::Path {
                root, attrs, call, ..
            } => (root, attrs, call, false),
            Want::Global { root, attrs, call } => (root, attrs, call, true),
            _ => unreachable!(),
        };
        let mut body = if global {
            format!("if (typeof {root} === 'undefined') return 'no global'; let __v = {root};")
        } else {
            format!("let __v = {root};")
        };
        for a in attrs {
            body.push_str(&format!(
                " if (__v === null) return 'unset'; \
                 if (__v.{a} === undefined && typeof __v === 'function' && __v.prototype && '{a}' in __v.prototype) return ''; \
                 __v = __v.{a}; if (__v === undefined) return 'no {a}';"
            ));
        }
        if *call {
            body.push_str(" if (typeof __v !== 'function') return 'not callable';");
        }
        body.push_str(" return '';");
        program.push_str(&format!(
            "try {{ r.push((() => {{ {body} }})()); }} catch (e) {{ r.push('threw ' + String(e)); }}\n"
        ));
    }
    program.push_str("return r;");
    let results = ok("script.run", json!({"code": program}))["result"].clone();
    let results = results.as_array().expect("one result per path");

    let mut failures = Vec::new();
    let mut unset = Vec::new();
    let exempted = std::cell::RefCell::new(BTreeSet::new());
    let report = |want: &Want, why: &str, failures: &mut Vec<String>| {
        for (origin, name, text) in &wants[want] {
            if let Some(entry) = exemption(origin, name) {
                exempted.borrow_mut().insert(entry);
                continue;
            }
            failures.push(format!("{origin}: `{name}` {why}\n    in: {}", text.trim()));
        }
    };
    let mut not_global = 0;
    for (want, result) in paths.iter().zip(results) {
        let or_command = match want {
            Want::Path { or_command, .. } => or_command.clone(),
            _ => None,
        };
        match result.as_str().unwrap_or("?") {
            "" => {}
            "no global" => not_global += 1,
            "unset" => unset.push(wants[*want][0].1.clone()),
            // A two-part name that is no path may be an operator id (asset.catalog_new).
            _ if wants[*want][0].1.matches('.').count() == 1
                && handlers
                    .dispatch(
                        "schema.describe",
                        &json!({"id": wants[*want][0].1, "kind": "operator"}),
                        &eng,
                        &mut state,
                        &mut cfg,
                        &specs,
                    )
                    .is_ok() => {}
            why => {
                let why = match &or_command {
                    Some(c) => format!("is no command ({c}) and no scene path ({why})"),
                    None => format!("does not resolve ({why})"),
                };
                report(want, &why, &mut failures);
            }
        }
    }
    for want in wants.keys() {
        match want {
            Want::Command(c) if !commands.contains(c) => {
                report(want, "is no registered command", &mut failures)
            }
            Want::ConfigKey(k) if !config_keys.contains(k) => {
                report(want, "is no config key", &mut failures)
            }
            Want::Operator(id)
                if handlers
                    .dispatch(
                        "schema.describe",
                        &json!({"id": id, "kind": "operator"}),
                        &eng,
                        &mut state,
                        &mut cfg,
                        &specs,
                    )
                    .is_err() =>
            {
                report(want, "is no operator", &mut failures)
            }
            _ => {}
        }
    }
    eprintln!(
        "checked {} texts ({hint_count} hint strings), {} references; skipped {} names on other roots, \
         {} below an unset pointer ({unset:?}); hints passed as variables not bound to hint names: {variables:?}",
        texts.len(),
        wants.len(),
        skipped.len(),
        unset.len()
    );
    for (entry, (source, exempt, why)) in EXEMPT.iter().enumerate() {
        if !exempted.borrow().contains(&entry) {
            failures.push(format!(
                "EXEMPT `{exempt}` in {source} ({why}) matches no unresolved reference: remove it"
            ));
        }
    }
    eprintln!("skipped: {skipped:?}; {not_global} names on roots that are no runtime global");
    assert!(
        failures.is_empty(),
        "{} unresolved references:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
