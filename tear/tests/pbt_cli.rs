//! P-CLI: argument parsing of the `ba` CLI (crates/ba-cli), properties P-CLI-1..4 of
//! tear/PROPERTIES.md.
//!
//! Every expectation comes from a reference written here from the documented grammar, never from
//! the parser itself:
//! - global flags: `ba --help` and the `args.rs` module docs (any position before `--`, values
//!   after `--json`/`--params`/`--file`/`-f` are verbatim, a repeated flag with another value is
//!   a PARSE_ERROR);
//! - typed flags: the `params.rs` module docs (a bare boolean flag means true, dotted keys nest,
//!   `--json`/`--params` take an object, `-` for stdin or `@file`, flags override it, every
//!   problem is a local VALIDATION_ERROR);
//! - the schemas: the JSON Schema subset listed in ba-spec's `validate_params` docs, read with
//!   standard JSON Schema semantics (sibling keywords of `anyOf` still apply).
//!
//! `--json -` is read through `coerce_params_with_stdin`, the seam `coerce_params` hands the
//! process's stdin to. Numbers compare by value: the CLI turns `--factor 2` into the float 2.0 and
//! `--json '{"factor": 2}'` into the integer 2, and JSON does not tell them apart.

use ba_cli::args::{self, Invocation, Parsed};
use ba_cli::error::CliError;
use ba_cli::params::coerce_params_with_stdin;
use ba_spec::{CommandSpec, SpecRegistry};
use serde_json::{Map, Value, json};
use std::fmt::Debug;
use std::io::Read;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use tear_pbt::prelude::*;
use tear_pbt::{ChoiceSource, DrawAbort};

static SPECS: LazyLock<Vec<CommandSpec>> = LazyLock::new(|| {
    let mut specs: Vec<CommandSpec> = SpecRegistry::load_all()
        .all()
        .into_iter()
        .cloned()
        .collect();
    specs.sort_by(|a, b| a.name.cmp(&b.name));
    specs
});

fn spec_named(name: &str) -> &'static CommandSpec {
    SPECS
        .iter()
        .find(|spec| spec.name == name)
        .expect("registered command")
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

type Draw<T> = Result<T, DrawAbort>;

fn below(src: &mut ChoiceSource, n: usize) -> Draw<usize> {
    if n <= 1 {
        Ok(0)
    } else {
        r#gen::usize_range(0..=n - 1).draw(src)
    }
}

/// True one time in `n`; shrinks to false.
fn one_in(src: &mut ChoiceSource, n: usize) -> Draw<bool> {
    Ok(below(src, n)? == n - 1)
}

fn pick<'a, T>(src: &mut ChoiceSource, items: &'a [T]) -> Draw<&'a T> {
    Ok(&items[below(src, items.len())?])
}

fn int_in(src: &mut ChoiceSource, lo: i64, hi: i64) -> Draw<i64> {
    if lo >= hi {
        Ok(lo)
    } else {
        r#gen::i64_range(lo..=hi).draw(src)
    }
}

const WORDS: &[&str] = &[
    "Hero",
    "a",
    "",
    " ",
    "with space",
    "Cube.001",
    "--dash",
    "-p",
    "-",
    "null",
    "true",
    "5",
    "üñí 字",
    "{\"a\":1}",
    "[1]",
    " padded ",
    "a=b",
    "x.y",
    "@file",
    "\t",
];

fn text(src: &mut ChoiceSource) -> Draw<String> {
    if one_in(src, 3)? {
        r#gen::string().max_len(8).draw(src)
    } else {
        Ok(pick(src, WORDS)?.to_string())
    }
}

fn word(src: &mut ChoiceSource) -> Draw<String> {
    r#gen::alphanumeric().min_len(1).max_len(6).draw(src)
}

/// Raw flag values that probe the coercion rules.
const RAWS: &[&str] = &[
    "",
    " ",
    "abc",
    "1.5",
    "4",
    "-3",
    "+7",
    "007",
    " 12 ",
    "1e3",
    "1E-2",
    "0x10",
    "true",
    "TRUE",
    " yes",
    "Off",
    "on",
    "2",
    "null",
    " null ",
    "NULL",
    "[]",
    "[1, 2, 3]",
    "[0.5,\"a\"]",
    "{}",
    "{\"a\": 1}",
    "\"q\"",
    "inf",
    "-infinity",
    "NaN",
    "-0",
    "1e400",
    "1e-400",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775809",
    ".5",
    "5.",
    "-.5e1",
    "1_000",
    "--x",
    "-",
    "ü",
    "[1,",
    "a=b",
    "1 2",
];

const BOOL_WORDS: &[&str] = &[
    "true", "false", "1", "0", "yes", "no", "on", "off", "TRUE", "No", " on ",
];

/// One case per registered command, so every command is exercised in every case.
fn every_command<T: Clone + Debug + 'static>(
    f: fn(&mut ChoiceSource, &'static CommandSpec) -> Draw<T>,
) -> Gen<Vec<T>> {
    Gen::from_fn(move |src| SPECS.iter().map(|spec| f(src, spec)).collect())
}

struct FakeStdin {
    data: std::io::Cursor<Vec<u8>>,
    reads: usize,
}

impl FakeStdin {
    fn new(data: Option<&[u8]>) -> Self {
        Self {
            data: std::io::Cursor::new(data.unwrap_or_default().to_vec()),
            reads: 0,
        }
    }
}

impl Read for FakeStdin {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reads += 1;
        self.data.read(buf)
    }
}

static FILES: AtomicU64 = AtomicU64::new(0);

/// A JSON file for `@file`, removed on drop.
struct TempFile(PathBuf);

impl TempFile {
    fn new(text: &str) -> Self {
        let dir = ba_protocol::transport::test_root()
            .join(format!("ba-tear-pbt-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join(format!("{}.json", FILES.fetch_add(1, Ordering::SeqCst)));
        std::fs::write(&path, text).expect("write params file");
        Self(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// ---------------------------------------------------------------------------------------------
// Reference: JSON values and the schema subset
// ---------------------------------------------------------------------------------------------

fn num_eq(x: &serde_json::Number, y: &serde_json::Number) -> bool {
    let int = |n: &serde_json::Number| n.as_i64().map(i128::from).or(n.as_u64().map(i128::from));
    let float_int =
        |f: f64| (f.is_finite() && f.fract() == 0.0 && f.abs() < 1e36).then_some(f as i128);
    match (int(x), int(y)) {
        (Some(a), Some(b)) => a == b,
        (Some(a), None) => float_int(y.as_f64().unwrap_or(f64::NAN)) == Some(a),
        (None, Some(b)) => float_int(x.as_f64().unwrap_or(f64::NAN)) == Some(b),
        (None, None) => x.as_f64() == y.as_f64(),
    }
}

/// JSON equality: numbers by value, objects by key set.
fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => num_eq(x, y),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_eq(v, w)))
        }
        _ => a == b,
    }
}

fn type_names(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(name)) => vec![name.as_str()],
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// The type a typed flag's text is read as: the first declared type other than null.
fn flag_type(schema: &Value) -> Option<&str> {
    type_names(schema).into_iter().find(|name| *name != "null")
}

fn branches(schema: &Value) -> Vec<&Value> {
    ["anyOf", "oneOf"]
        .iter()
        .filter_map(|key| schema.get(*key).and_then(Value::as_array))
        .flatten()
        .collect()
}

fn nullable(schema: &Value) -> bool {
    type_names(schema).contains(&"null") || branches(schema).into_iter().any(nullable)
}

fn closed(schema: &Value) -> bool {
    schema.get("additionalProperties") == Some(&Value::Bool(false))
}

fn properties(schema: &Value) -> Option<&Map<String, Value>> {
    schema.get("properties").and_then(Value::as_object)
}

fn type_matches(value: &Value, name: &str) -> bool {
    match name {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => match value {
            Value::Number(n) => {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            _ => false,
        },
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

/// Does `value` satisfy `schema`, for the keywords the registry's schema dialect supports.
fn ref_valid(value: &Value, schema: &Value) -> bool {
    let Some(o) = schema.as_object() else {
        return true;
    };
    let all = |key: &str| o.get(key).and_then(Value::as_array);
    if let Some(bs) = all("anyOf")
        && !bs.iter().any(|b| ref_valid(value, b))
    {
        return false;
    }
    if let Some(bs) = all("oneOf")
        && bs.iter().filter(|b| ref_valid(value, b)).count() != 1
    {
        return false;
    }
    if let Some(bs) = all("allOf")
        && !bs.iter().all(|b| ref_valid(value, b))
    {
        return false;
    }
    let types = type_names(schema);
    if !types.is_empty() && !types.iter().any(|t| type_matches(value, t)) {
        return false;
    }
    if let Some(options) = all("enum")
        && !options.iter().any(|option| json_eq(option, value))
    {
        return false;
    }
    if let Some(c) = o.get("const")
        && !json_eq(c, value)
    {
        return false;
    }
    let num = |key: &str| o.get(key).and_then(Value::as_f64);
    let count = |key: &str| o.get(key).and_then(Value::as_u64);
    match value {
        Value::Number(n) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if num("minimum").is_some_and(|m| x < m)
                || num("maximum").is_some_and(|m| x > m)
                || num("exclusiveMinimum").is_some_and(|m| x <= m)
                || num("exclusiveMaximum").is_some_and(|m| x >= m)
            {
                return false;
            }
        }
        Value::String(s) => {
            let len = s.chars().count() as u64;
            if count("minLength").is_some_and(|m| len < m)
                || count("maxLength").is_some_and(|m| len > m)
            {
                return false;
            }
            // An unanchored search, as in JSON Schema; a pattern that does not compile rejects.
            if let Some(pattern) = o.get("pattern").and_then(Value::as_str)
                && !regex_lite::Regex::new(pattern).is_ok_and(|re| re.is_match(s))
            {
                return false;
            }
        }
        Value::Array(items) => {
            let len = items.len() as u64;
            if count("minItems").is_some_and(|m| len < m)
                || count("maxItems").is_some_and(|m| len > m)
            {
                return false;
            }
            if o.get("uniqueItems") == Some(&Value::Bool(true)) {
                for (i, a) in items.iter().enumerate() {
                    if items[..i].iter().any(|b| json_eq(a, b)) {
                        return false;
                    }
                }
            }
            let items_ok = match o.get("items") {
                Some(Value::Array(tuple)) => {
                    items.iter().zip(tuple).all(|(item, s)| ref_valid(item, s))
                }
                Some(item_schema) => items.iter().all(|item| ref_valid(item, item_schema)),
                None => true,
            };
            if !items_ok {
                return false;
            }
        }
        Value::Object(map) => {
            let len = map.len() as u64;
            if count("minProperties").is_some_and(|m| len < m)
                || count("maxProperties").is_some_and(|m| len > m)
            {
                return false;
            }
            if let Some(required) = all("required")
                && !required
                    .iter()
                    .filter_map(Value::as_str)
                    .all(|name| map.contains_key(name))
            {
                return false;
            }
            let props = properties(schema);
            for (key, child) in map {
                let child_ok = match props.and_then(|p| p.get(key)) {
                    Some(child_schema) => ref_valid(child, child_schema),
                    None => match o.get("additionalProperties") {
                        Some(Value::Bool(false)) => false,
                        Some(extra @ Value::Object(_)) => ref_valid(child, extra),
                        _ => true,
                    },
                };
                if !child_ok {
                    return false;
                }
            }
        }
        _ => {}
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Reference: typed flags
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Slot<'a> {
    /// A declared property with this schema.
    Known(&'a Value),
    /// An undeclared key where additional properties are allowed: JSON, else the raw string.
    Open,
    /// An undeclared key where additional properties are not allowed.
    Unknown,
}

fn child_slot<'a>(schema: &'a Value, segment: &str) -> Slot<'a> {
    let mut layers = vec![schema];
    layers.extend(branches(schema));
    for layer in layers {
        if let Some(found) = properties(layer).and_then(|p| p.get(segment)) {
            return Slot::Known(found);
        }
    }
    if !segment.is_empty()
        && segment.bytes().all(|b| b.is_ascii_digit())
        && let Some(items) = schema.get("items").filter(|items| items.is_object())
    {
        return Slot::Known(items);
    }
    let objectish =
        properties(schema).is_some() || matches!(flag_type(schema), Some("object") | None);
    if objectish && !closed(schema) {
        Slot::Open
    } else {
        Slot::Unknown
    }
}

/// What a dotted flag name refers to in a command's params schema.
fn ref_slot<'a>(root: &'a Value, path: &str) -> Slot<'a> {
    let mut current = root;
    for segment in path.split('.') {
        match child_slot(current, segment) {
            Slot::Known(schema) => current = schema,
            other => return other,
        }
    }
    Slot::Known(current)
}

fn is_bool_slot(slot: &Slot) -> bool {
    matches!(slot, Slot::Known(schema) if flag_type(schema) == Some("boolean"))
}

fn ref_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// An optionally signed run of ASCII digits that fits an i64, surrounding whitespace ignored.
fn ref_int(raw: &str) -> Option<i64> {
    let t = raw.trim();
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse::<i128>().ok().and_then(|v| i64::try_from(v).ok())
}

/// A finite decimal number: sign, digits with an optional fraction, optional exponent.
fn ref_float(raw: &str) -> Option<f64> {
    let t = raw.trim();
    let b = t.as_bytes();
    let mut i = 0;
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let mut mantissa = digits(&mut i);
    if i < b.len() && b[i] == b'.' {
        i += 1;
        mantissa += digits(&mut i);
    }
    if mantissa == 0 {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    let value: f64 = t.parse().ok()?;
    value.is_finite().then_some(value)
}

/// Whether a schema (or one of its anyOf/oneOf branches) declares the property `name`.
fn declares(schema: &Value, name: &str) -> bool {
    properties(schema).is_some_and(|p| p.contains_key(name))
        || branches(schema).into_iter().any(|b| declares(b, name))
}

/// The flags that give the whole params object: `--json`, and `--params` unless the command
/// declares a parameter named `params`, whose typed flag `--params` then is.
fn sources(spec: &CommandSpec) -> &'static [&'static str] {
    if declares(&spec.params_schema, "params") {
        &["--json"]
    } else {
        &["--json", "--params"]
    }
}

fn json_or_string(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

/// The value a typed flag's text becomes, or None when the text is not a value of the slot.
fn ref_coerce(raw: &str, slot: &Slot) -> Option<Value> {
    let schema = match slot {
        Slot::Unknown => return None,
        Slot::Open => return Some(json_or_string(raw)),
        Slot::Known(schema) => *schema,
    };
    if raw.trim() == "null" && nullable(schema) {
        return Some(Value::Null);
    }
    let types: Vec<&str> = type_names(schema)
        .into_iter()
        .filter(|name| *name != "null")
        .collect();
    if types.is_empty() {
        return Some(json_or_string(raw));
    }
    // A union type tries its types in declared order; the first that reads the text wins.
    types.into_iter().find_map(|name| read_as(raw, name))
}

fn read_as(raw: &str, name: &str) -> Option<Value> {
    Some(match name {
        "boolean" => Value::Bool(ref_bool(raw)?),
        "integer" => Value::from(ref_int(raw)?),
        "number" => Value::from(ref_float(raw)?),
        "string" => Value::String(raw.to_string()),
        "array" => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_array)?,
        "object" => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)?,
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Form {
    /// `--name=value`
    Eq,
    /// `--name value`
    Space,
    /// `--name` alone
    Bare,
}

#[derive(Clone, Debug)]
struct FlagUse {
    path: String,
    raw: String,
    form: Form,
}

impl FlagUse {
    fn tokens(&self) -> Vec<String> {
        match self.form {
            Form::Eq => vec![format!("--{}={}", self.path, self.raw)],
            Form::Space => vec![format!("--{}", self.path), self.raw.clone()],
            Form::Bare => vec![format!("--{}", self.path)],
        }
    }
}

fn ref_set(root: &mut Value, path: &[&str], value: Value) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return false;
    };
    let Value::Object(map) = root else {
        return false;
    };
    if rest.is_empty() {
        map.insert(first.to_string(), value);
        return true;
    }
    let entry = map.entry(first.to_string()).or_insert_with(|| json!({}));
    ref_set(entry, rest, value)
}

/// The params `--json base` followed by `flags` mean, or None when they are an error.
fn ref_params(
    schema: &Value,
    base: Option<&Map<String, Value>>,
    flags: &[FlagUse],
) -> Option<Value> {
    let mut root = Value::Object(base.cloned().unwrap_or_default());
    for flag in flags {
        let slot = ref_slot(schema, &flag.path);
        let value = match flag.form {
            Form::Bare if is_bool_slot(&slot) => Value::Bool(true),
            Form::Bare => return None,
            Form::Space if !is_bool_slot(&slot) && flag.raw.starts_with("--") => return None,
            _ => ref_coerce(&flag.raw, &slot)?,
        };
        let path: Vec<&str> = flag.path.split('.').collect();
        if !ref_set(&mut root, &path, value) {
            return None;
        }
    }
    ref_valid(&root, schema).then_some(root)
}

/// Text a typed flag needs to produce `value` in `slot`, when there is one: the value's natural
/// text or its JSON, whichever the reference reads back as the value.
fn render_raw(value: &Value, slot: &Slot) -> Option<String> {
    let natural = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(u)) => u.to_string(),
            (None, None) => format!("{}", n.as_f64()?),
        },
        other => other.to_string(),
    };
    [natural, value.to_string()]
        .into_iter()
        .find(|raw| ref_coerce(raw, slot).is_some_and(|read| json_eq(&read, value)))
}

/// Whether `--name raw` (two tokens) reaches the command as written: argv parsing takes `-p`
/// and `--...` as flags, and `ba` shows the command's help for a `-h` token.
fn space_ok(raw: &str, slot: &Slot) -> bool {
    !raw.starts_with("--")
        && raw != "-p"
        && raw != "-h"
        && (!is_bool_slot(slot) || ref_bool(raw).is_some())
}

// ---------------------------------------------------------------------------------------------
// Generating schema values
// ---------------------------------------------------------------------------------------------

/// The schema with one of its anyOf/oneOf branches merged in.
fn choose_branch(src: &mut ChoiceSource, schema: &Value) -> Draw<Value> {
    let options: Vec<Value> = branches(schema).into_iter().cloned().collect();
    let mut base = schema.clone();
    if let Some(o) = base.as_object_mut() {
        o.remove("anyOf");
        o.remove("oneOf");
    }
    if options.is_empty() {
        return Ok(base);
    }
    let chosen = pick(src, &options)?.clone();
    let branch = choose_branch(src, &chosen)?;
    if let (Some(base_map), Some(branch_map)) = (base.as_object_mut(), branch.as_object()) {
        for (key, value) in branch_map {
            match (key.as_str(), base_map.get_mut(key)) {
                ("properties", Some(Value::Object(existing))) => {
                    for (k, v) in value.as_object().into_iter().flatten() {
                        existing.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                ("required", Some(Value::Array(existing))) => {
                    for name in value.as_array().into_iter().flatten() {
                        if !existing.contains(name) {
                            existing.push(name.clone());
                        }
                    }
                }
                (_, Some(_)) => {}
                (_, None) => {
                    base_map.insert(key.clone(), value.clone());
                }
            }
        }
    }
    Ok(base)
}

fn bound(schema: &Value, key: &str) -> Option<f64> {
    schema.get(key).and_then(Value::as_f64)
}

fn gen_int(src: &mut ChoiceSource, schema: &Value) -> Draw<i64> {
    let lo = bound(schema, "minimum")
        .map(|m| m.ceil())
        .or(bound(schema, "exclusiveMinimum").map(|m| m.floor() + 1.0));
    let hi = bound(schema, "maximum")
        .map(|m| m.floor())
        .or(bound(schema, "exclusiveMaximum").map(|m| m.ceil() - 1.0));
    let clamp = |f: f64| f.clamp(-1e15, 1e15) as i64;
    let (lo, hi) = match (lo, hi) {
        (Some(lo), Some(hi)) => (clamp(lo), clamp(hi)),
        (Some(lo), None) => (clamp(lo), clamp(lo) + 300),
        (None, Some(hi)) => (clamp(hi) - 300, clamp(hi)),
        (None, None) if one_in(src, 8)? => (-(1 << 40), 1 << 40),
        (None, None) => (-100, 1000),
    };
    int_in(src, lo, hi)
}

fn gen_num(src: &mut ChoiceSource, schema: &Value) -> Draw<f64> {
    let ex_lo = bound(schema, "exclusiveMinimum");
    let ex_hi = bound(schema, "exclusiveMaximum");
    let lo = bound(schema, "minimum")
        .or(ex_lo)
        .unwrap_or(-1000.0)
        .max(-1e12);
    let hi = bound(schema, "maximum")
        .or(ex_hi)
        .unwrap_or(lo.max(0.0) + 1000.0)
        .min(1e12);
    let x = match below(src, 3)? {
        0 => int_in(src, lo.ceil() as i64, hi.floor() as i64)? as f64,
        1 => lo + (hi - lo) * int_in(src, 0, 1000)? as f64 / 1000.0,
        _ => lo + (hi - lo) * int_in(src, 0, 1 << 30)? as f64 / (1u64 << 30) as f64,
    };
    if ex_lo == Some(x) || ex_hi == Some(x) {
        Ok((lo + hi) / 2.0)
    } else {
        Ok(x)
    }
}

/// Strings to try against a schema's pattern (the reference decides which match).
const PATTERN_PROBES: &[&str] = &[
    "#a1b2c3",
    "#A1B2C3FF",
    "#abc",
    "#a1b2c3d",
    "x#a1b2c3",
    "#a1b2c3 ",
    "#g1b2c3",
    "red",
];

fn gen_str(src: &mut ChoiceSource, schema: &Value) -> Draw<String> {
    if schema.get("pattern").is_some() && !one_in(src, 4)? {
        return Ok(pick(src, PATTERN_PROBES)?.to_string());
    }
    let mut s = text(src)?;
    let min = schema.get("minLength").and_then(Value::as_u64).unwrap_or(0) as usize;
    let max = schema
        .get("maxLength")
        .and_then(Value::as_u64)
        .map(|m| m as usize);
    while s.chars().count() < min {
        s.push('x');
    }
    if let Some(max) = max {
        s = s.chars().take(max).collect();
    }
    Ok(s)
}

/// A value meant to satisfy `schema` (the reference validator still decides whether it does).
fn gen_valid(src: &mut ChoiceSource, schema: &Value, depth: usize) -> Draw<Value> {
    let schema = choose_branch(src, schema)?;
    if let Some(c) = schema.get("const") {
        return Ok(c.clone());
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array)
        && !options.is_empty()
    {
        return Ok(pick(src, options)?.clone());
    }
    let types: Vec<String> = type_names(&schema)
        .into_iter()
        .map(str::to_string)
        .collect();
    let kind = if types.is_empty() {
        if properties(&schema).is_some() {
            Some("object".to_string())
        } else {
            None
        }
    } else {
        Some(pick(src, &types)?.clone())
    };
    Ok(match kind.as_deref() {
        Some("null") => Value::Null,
        Some("boolean") => Value::Bool(one_in(src, 2)?),
        Some("integer") => Value::from(gen_int(src, &schema)?),
        Some("number") => Value::from(gen_num(src, &schema)?),
        Some("string") => Value::String(gen_str(src, &schema)?),
        Some("array") => {
            let min = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0) as usize;
            let max = schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .map(|m| m as usize)
                .unwrap_or(min + 3);
            let n = if depth > 3 {
                min
            } else {
                min + below(src, max.min(min + 3).saturating_sub(min) + 1)?
            };
            let mut items: Vec<Value> = Vec::new();
            for i in 0..n {
                let item_schema = match schema.get("items") {
                    Some(Value::Array(tuple)) => tuple.get(i).cloned().unwrap_or(json!({})),
                    Some(s) => s.clone(),
                    None => json!({}),
                };
                let item = gen_valid(src, &item_schema, depth + 1)?;
                if schema.get("uniqueItems") == Some(&Value::Bool(true))
                    && items.iter().any(|x| json_eq(x, &item))
                {
                    continue;
                }
                items.push(item);
            }
            Value::Array(items)
        }
        Some("object") => Value::Object(gen_map(src, &schema, depth)?),
        _ => match below(src, 3)? {
            0 => Value::from(int_in(src, -5, 5)?),
            1 => Value::String(text(src)?),
            _ => Value::Bool(one_in(src, 2)?),
        },
    })
}

fn gen_map(src: &mut ChoiceSource, schema: &Value, depth: usize) -> Draw<Map<String, Value>> {
    let mut map = Map::new();
    let empty = Map::new();
    let props = properties(schema).unwrap_or(&empty);
    let required: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect();
    for (name, child) in props {
        if required.contains(name) || (depth <= 4 && one_in(src, 3)?) {
            map.insert(name.clone(), gen_valid(src, child, depth + 1)?);
        }
    }
    for name in &required {
        if !map.contains_key(name) {
            map.insert(name.clone(), Value::String(text(src)?));
        }
    }
    if props.is_empty() && !closed(schema) && one_in(src, 3)? {
        map.insert(format!("k{}", word(src)?), Value::String(text(src)?));
    }
    let min = schema
        .get("minProperties")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let mut extra = 0;
    while map.len() < min {
        let missing = props.iter().find(|(name, _)| !map.contains_key(*name));
        match missing {
            Some((name, child)) => {
                let value = gen_valid(src, child, depth + 1)?;
                map.insert(name.clone(), value);
            }
            None => {
                map.insert(format!("extra{extra}"), json!(1));
                extra += 1;
            }
        }
    }
    Ok(map)
}

fn gen_params(src: &mut ChoiceSource, spec: &CommandSpec) -> Draw<Map<String, Value>> {
    match gen_valid(src, &spec.params_schema, 0)? {
        Value::Object(map) => Ok(map),
        _ => Ok(Map::new()),
    }
}

/// Every top-level flag of a command and every `a.b` flag one level down.
fn flag_paths(spec: &CommandSpec) -> Vec<String> {
    fn props_of(schema: &Value) -> Vec<(&String, &Value)> {
        let mut layers = vec![schema];
        layers.extend(branches(schema));
        layers
            .into_iter()
            .filter_map(properties)
            .flatten()
            .collect()
    }
    let mut out: Vec<String> = Vec::new();
    for (name, child) in props_of(&spec.params_schema) {
        out.push(name.clone());
        for (inner, _) in props_of(child) {
            out.push(format!("{name}.{inner}"));
        }
    }
    out.sort();
    out.dedup();
    out
}

// ---------------------------------------------------------------------------------------------
// Running the CLI
// ---------------------------------------------------------------------------------------------

/// argv parsing, then the command's params when it is a registered command.
#[allow(clippy::result_large_err)] // CliError is ba-cli's own error type
fn run_argv(argv: &[String], stdin: &mut FakeStdin) -> Result<(Parsed, Option<Value>), CliError> {
    let parsed = args::parse(argv)?;
    let params = match &parsed.invocation {
        Invocation::Run { cmd, args } => match SPECS.iter().find(|spec| &spec.name == cmd) {
            Some(spec) => Some(coerce_params_with_stdin(spec, args, stdin)?),
            None => None,
        },
        _ => None,
    };
    Ok((parsed, params))
}

/// The shape every usage error must have: a known code, exit status 2, a message, and the
/// protocol-shaped body.
fn structured(error: &CliError, codes: &[&str]) -> Result<(), String> {
    if !codes.contains(&error.code) {
        return Err(format!("code {} is not one of {codes:?}", error.code));
    }
    if error.exit != 2 {
        return Err(format!(
            "usage error {} exits {}, not 2",
            error.code, error.exit
        ));
    }
    if error.message.trim().is_empty() {
        return Err("empty message".into());
    }
    let body = error.to_value();
    if body["ok"] != json!(false)
        || body["error"]["code"] != json!(error.code)
        || body["error"]["message"] != json!(error.message)
    {
        return Err(format!("error body {body} does not match the error"));
    }
    Ok(())
}

fn agrees(expected: &Option<Value>, actual: &Result<Value, CliError>) -> Result<(), String> {
    match (expected, actual) {
        (Some(e), Ok(a)) if json_eq(e, a) => Ok(()),
        (None, Err(error)) => structured(error, &["VALIDATION_ERROR"]),
        _ => Err(format!("reference {expected:?}, ba-cli {actual:?}")),
    }
}

// ---------------------------------------------------------------------------------------------
// P-CLI-1 global flags at any position
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum RefInv {
    Help,
    Version,
    Guide,
    Describe(Vec<String>),
    Commands(Vec<String>),
    Search(Vec<String>),
    Daemon(Vec<String>),
    SessionList(Vec<String>),
    Mcp,
    SubHelp,
    Run { cmd: String, args: Vec<String> },
}

fn inv_of(invocation: &Invocation) -> RefInv {
    match invocation {
        Invocation::Help => RefInv::Help,
        Invocation::Version => RefInv::Version,
        Invocation::Guide => RefInv::Guide,
        Invocation::Describe(v) => RefInv::Describe(v.clone()),
        Invocation::Commands(v) => RefInv::Commands(v.clone()),
        Invocation::Search(v) => RefInv::Search(v.clone()),
        Invocation::Daemon(v) => RefInv::Daemon(v.clone()),
        Invocation::SessionList(v) => RefInv::SessionList(v.clone()),
        Invocation::Mcp(_) => RefInv::Mcp,
        Invocation::SubHelp(_) => RefInv::SubHelp,
        Invocation::Run { cmd, args } => RefInv::Run {
            cmd: cmd.clone(),
            args: args.clone(),
        },
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct RefGlobals {
    session: Option<String>,
    socket: Option<String>,
    token: Option<String>,
    runtime_dir: Option<String>,
    pretty: bool,
    no_start: bool,
}

fn globals_of(parsed: &Parsed) -> RefGlobals {
    let g = &parsed.globals;
    let path = |p: &Option<PathBuf>| p.as_ref().map(|p| p.to_string_lossy().into_owned());
    RefGlobals {
        session: g.session.clone(),
        socket: path(&g.socket),
        token: g.token.clone(),
        runtime_dir: path(&g.runtime_dir),
        pretty: g.pretty,
        no_start: g.no_start,
    }
}

#[derive(Clone, Debug)]
struct GlobalsCase {
    /// The command line without global flags, in units that stay together.
    units: Vec<Vec<String>>,
    /// `--` and what follows it.
    tail: Vec<String>,
    globals: Vec<Vec<String>>,
    /// Where each global unit goes: before `units[at]`, or at the end (before the tail).
    at: Vec<usize>,
    invocation: RefInv,
    expected: RefGlobals,
}

impl GlobalsCase {
    fn argv(&self, at: &[usize]) -> Vec<String> {
        let mut out = Vec::new();
        for pos in 0..=self.units.len() {
            for (unit, &p) in self.globals.iter().zip(at) {
                if p == pos {
                    out.extend(unit.iter().cloned());
                }
            }
            if let Some(unit) = self.units.get(pos) {
                out.extend(unit.iter().cloned());
            }
        }
        out.extend(self.tail.iter().cloned());
        out
    }
}

const GLOBAL_VALUES: &[&str] = &[
    "hero",
    "teartest-a",
    "/tmp/ba x.sock",
    "a=b",
    "ü",
    "--looks",
    "-p",
    "x",
];
const VALUE_GLOBALS: &[&str] = &["session", "socket", "token", "runtime-dir"];

fn value_unit(src: &mut ChoiceSource, name: &str, value: &str) -> Draw<Vec<String>> {
    if !value.starts_with('-') && one_in(src, 2)? {
        Ok(vec![format!("--{name}"), value.to_string()])
    } else {
        Ok(vec![format!("--{name}={value}")])
    }
}

fn gen_globals(src: &mut ChoiceSource) -> Draw<(Vec<Vec<String>>, RefGlobals)> {
    let mut units = Vec::new();
    let mut g = RefGlobals::default();
    for name in VALUE_GLOBALS {
        if !one_in(src, 2)? {
            continue;
        }
        let mut value = pick(src, GLOBAL_VALUES)?.to_string();
        if *name == "token" && one_in(src, 4)? {
            value.clear();
        }
        units.push(value_unit(src, name, &value)?);
        if one_in(src, 4)? {
            units.push(value_unit(src, name, &value)?);
        }
        let slot = match *name {
            "session" => &mut g.session,
            "socket" => &mut g.socket,
            "token" => &mut g.token,
            _ => &mut g.runtime_dir,
        };
        *slot = Some(value);
    }
    for (name, short) in [("pretty", Some("-p")), ("no-start", None)] {
        if !one_in(src, 2)? {
            continue;
        }
        let (unit, value) = match below(src, 3)? {
            0 => (format!("--{name}"), true),
            1 if short.is_some() => (short.unwrap_or_default().to_string(), true),
            _ => {
                let w = pick(src, BOOL_WORDS)?;
                (format!("--{name}={w}"), ref_bool(w).unwrap_or_default())
            }
        };
        units.push(vec![unit]);
        if name == "pretty" {
            g.pretty = value
        } else {
            g.no_start = value
        }
    }
    Ok((units, g))
}

const PLAIN: &[&str] = &[
    "Hero",
    "5",
    "a b",
    "{\"a\":1}",
    "[1,2]",
    "x=y",
    "ü",
    "",
    "-x",
    "-5",
    "-",
    "-1.5",
    "-V",
    "-h",
];
const PAYLOADS: &[&str] = &[
    "{}",
    "--session",
    "-p",
    "--pretty",
    "--",
    "--k=5",
    "@x.json",
    "-",
    "--no-start",
];
const TAIL: &[&str] = &[
    "--session",
    "x",
    "-p",
    "--pretty",
    "--no-start",
    "--",
    "--k=1",
    "--json",
];

fn command_units(src: &mut ChoiceSource) -> Draw<Vec<Vec<String>>> {
    let n = below(src, 5)?;
    let mut units = Vec::new();
    for _ in 0..n {
        units.push(match below(src, 4)? {
            0 => vec![format!("--k{}", word(src)?)],
            1 => vec![format!("--k{}={}", word(src)?, pick(src, PLAIN)?)],
            2 => vec![pick(src, PLAIN)?.to_string()],
            _ => vec![
                pick(src, &["--json", "--params", "--file", "-f"])?.to_string(),
                pick(src, PAYLOADS)?.to_string(),
            ],
        });
    }
    Ok(units)
}

fn gen_tail(src: &mut ChoiceSource) -> Draw<Vec<String>> {
    if !one_in(src, 3)? {
        return Ok(Vec::new());
    }
    let mut tail = vec!["--".to_string()];
    for _ in 0..below(src, 4)? {
        tail.push(pick(src, TAIL)?.to_string());
    }
    Ok(tail)
}

fn globals_case() -> Gen<GlobalsCase> {
    Gen::from_fn(|src| {
        let flat = |units: &[Vec<String>], tail: &[String]| -> Vec<String> {
            units.iter().flatten().chain(tail).cloned().collect()
        };
        let (units, tail, invocation) = match below(src, 6)? {
            0 => {
                let cmd = pick(src, &SPECS)?.name.clone();
                let rest = command_units(src)?;
                let tail = gen_tail(src)?;
                let args = flat(&rest, &tail);
                let mut units = vec![vec![cmd.clone()]];
                units.extend(rest);
                (units, tail, RefInv::Run { cmd, args })
            }
            1 => {
                let base = "job".to_string();
                let sub = word(src)?;
                let rest = command_units(src)?;
                let tail = gen_tail(src)?;
                let args = flat(&rest, &tail);
                let mut units = vec![vec![base.clone()], vec![sub.clone()]];
                units.extend(rest);
                (
                    units,
                    tail,
                    RefInv::Run {
                        cmd: format!("{base}.{sub}"),
                        args,
                    },
                )
            }
            2 => {
                let mut rest = Vec::new();
                for _ in 0..below(src, 4)? {
                    rest.push(vec![
                        pick(
                            src,
                            &[
                                "stop", "start", "status", "list", "restart", "hero", "--all",
                            ],
                        )?
                        .to_string(),
                    ]);
                }
                let tail = gen_tail(src)?;
                let inv = RefInv::Daemon(flat(&rest, &tail));
                let mut units = vec![vec!["daemon".to_string()]];
                units.extend(rest);
                (units, tail, inv)
            }
            3 => {
                let name = pick(src, &["describe", "help", "commands", "search"])?.to_string();
                let mut rest = Vec::new();
                for _ in 0..below(src, 3)? {
                    rest.push(vec![
                        pick(
                            src,
                            &["scene.inspect", "scene", "--check", "--stdout", "x y"],
                        )?
                        .to_string(),
                    ]);
                }
                let tail = gen_tail(src)?;
                let v = flat(&rest, &tail);
                let inv = match name.as_str() {
                    "describe" | "help" => RefInv::Describe(v),
                    "commands" => RefInv::Commands(v),
                    _ => RefInv::Search(v),
                };
                let mut units = vec![vec![name]];
                units.extend(rest);
                (units, tail, inv)
            }
            4 => (vec![vec!["mcp".to_string()]], vec![], RefInv::Mcp),
            _ => (vec![vec!["version".to_string()]], vec![], RefInv::Version),
        };
        let (globals, expected) = gen_globals(src)?;
        let mut at = Vec::new();
        for _ in &globals {
            at.push(below(src, units.len() + 1)?);
        }
        Ok(GlobalsCase {
            units,
            tail,
            globals,
            at,
            invocation,
            expected,
        })
    })
}

#[test]
fn p_cli_1_global_flags_at_any_position() {
    property(globals_case(), |cx, case| {
        cx.collect(&format!("{} global units", case.globals.len().min(4)));
        let argv = case.argv(&case.at);
        let front = case.argv(&vec![0; case.globals.len()]);
        let bare = case.argv(&[]);
        let parsed = args::parse(&argv);
        let parsed_front = args::parse(&front);
        let (Ok(parsed), Ok(parsed_front), Ok(_)) = (parsed, parsed_front, args::parse(&bare))
        else {
            prop_assert!(false, "{argv:?} or {front:?} or {bare:?} failed to parse");
            return;
        };
        prop_assert_eq!(inv_of(&parsed.invocation), case.invocation.clone());
        prop_assert_eq!(globals_of(&parsed), case.expected.clone());
        prop_assert_eq!(format!("{parsed:?}"), format!("{parsed_front:?}"));
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// P-CLI-2 equivalent param sources
// ---------------------------------------------------------------------------------------------

const FILE_MARK: &str = "\u{0}FILE";

#[derive(Clone, Debug)]
struct Variant {
    label: &'static str,
    tokens: Vec<String>,
    stdin: Option<String>,
    file: Option<String>,
}

#[derive(Clone, Debug)]
struct SourceCase {
    command: String,
    params: Map<String, Value>,
    variants: Vec<Variant>,
}

fn render_flags(
    src: &mut ChoiceSource,
    root: &Value,
    object: &Map<String, Value>,
    prefix: &str,
    out: &mut Vec<FlagUse>,
) -> Draw<bool> {
    for (key, value) in object {
        if key.is_empty() || key.contains('.') || key.contains('=') {
            return Ok(false);
        }
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let slot = ref_slot(root, &path);
        if let (Slot::Known(schema), Value::Object(inner)) = (&slot, value)
            && flag_type(schema) == Some("object")
            && !inner.is_empty()
            && !inner.keys().any(|k| k.bytes().all(|b| b.is_ascii_digit()))
            && one_in(src, 2)?
        {
            if !render_flags(src, root, inner, &path, out)? {
                return Ok(false);
            }
            continue;
        }
        if is_bool_slot(&slot) && value == &Value::Bool(true) && one_in(src, 3)? {
            out.push(FlagUse {
                path,
                raw: String::new(),
                form: Form::Bare,
            });
            continue;
        }
        let Some(raw) = render_raw(value, &slot) else {
            return Ok(false);
        };
        let form = if space_ok(&raw, &slot) && one_in(src, 2)? {
            Form::Space
        } else {
            Form::Eq
        };
        out.push(FlagUse { path, raw, form });
    }
    Ok(true)
}

/// Make the params invalid in one way (the reference still decides).
/// Replace one value somewhere inside `value` with a value of another kind.
fn corrupt(src: &mut ChoiceSource, value: &mut Value) -> Draw<()> {
    let children = match value {
        Value::Object(map) => map.len(),
        Value::Array(items) => items.len(),
        _ => 0,
    };
    if children > 0 && !one_in(src, 3)? {
        let i = below(src, children)?;
        let child = match value {
            Value::Object(map) => map.values_mut().nth(i),
            Value::Array(items) => items.get_mut(i),
            _ => None,
        };
        if let Some(child) = child {
            return corrupt(src, child);
        }
    }
    *value = pick(
        src,
        &[
            json!("zz"),
            json!(7),
            json!(-1.5),
            json!(true),
            json!(null),
            json!([1]),
            json!({"z": 1}),
        ],
    )?
    .clone();
    Ok(())
}

fn break_params(
    src: &mut ChoiceSource,
    params: &mut Map<String, Value>,
    schema: &Value,
) -> Draw<()> {
    match below(src, 4)? {
        3 => {
            let mut whole = Value::Object(std::mem::take(params));
            corrupt(src, &mut whole)?;
            if let Value::Object(map) = whole {
                *params = map;
            }
        }
        0 => {
            let required: Vec<String> = schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str().map(str::to_string))
                .collect();
            if !required.is_empty() {
                let name = pick(src, &required)?.clone();
                params.remove(&name);
            }
        }
        1 => {
            let keys: Vec<String> = properties(schema)
                .map(|p| p.keys().cloned().collect())
                .unwrap_or_default();
            if !keys.is_empty() {
                let key = pick(src, &keys)?.clone();
                let wrong = pick(
                    src,
                    &[
                        json!("zz"),
                        json!(7),
                        json!(true),
                        json!([1]),
                        json!({"z": 1}),
                    ],
                )?
                .clone();
                params.insert(key, wrong);
            }
        }
        _ => {
            params.insert(format!("zz{}", word(src)?), json!(1));
        }
    }
    Ok(())
}

fn source_case(src: &mut ChoiceSource, spec: &'static CommandSpec) -> Draw<SourceCase> {
    let schema = &spec.params_schema;
    let mut params = gen_params(src, spec)?;
    if one_in(src, 5)? {
        break_params(src, &mut params, schema)?;
    }
    let compact = Value::Object(params.clone()).to_string();
    let pretty = serde_json::to_string_pretty(&params).expect("json");
    let flag = |src: &mut ChoiceSource| -> Draw<&'static str> { Ok(*pick(src, sources(spec))?) };
    let mut variants = Vec::new();
    for source in sources(spec) {
        let (spaced, joined) = match *source {
            "--json" => ("--json VALUE", "--json=VALUE"),
            _ => ("--params VALUE", "--params=VALUE"),
        };
        let (a, b) = if one_in(src, 2)? {
            (&compact, &pretty)
        } else {
            (&pretty, &compact)
        };
        variants.push(Variant {
            label: spaced,
            tokens: vec![source.to_string(), a.clone()],
            stdin: None,
            file: None,
        });
        variants.push(Variant {
            label: joined,
            tokens: vec![format!("{source}={b}")],
            stdin: None,
            file: None,
        });
    }
    let f = flag(src)?;
    let file_text = if one_in(src, 2)? {
        pretty.clone()
    } else {
        compact.clone()
    };
    let file_token = if one_in(src, 2)? {
        vec![f.to_string(), FILE_MARK.to_string()]
    } else {
        vec![format!("{f}={FILE_MARK}")]
    };
    variants.push(Variant {
        label: "@file",
        tokens: file_token,
        stdin: None,
        file: Some(file_text),
    });
    let f = flag(src)?;
    let stdin_token = if one_in(src, 2)? {
        vec![f.to_string(), "-".to_string()]
    } else {
        vec![format!("{f}=-")]
    };
    variants.push(Variant {
        label: "stdin",
        tokens: stdin_token,
        stdin: Some(pretty.clone()),
        file: None,
    });

    // Several whole objects deep-merge in argv order, the later one winning per key: the first
    // holds some keys and stale values for the rest, the second the rest.
    let mut first = Map::new();
    let mut second = Map::new();
    for (key, value) in &params {
        if one_in(src, 2)? {
            first.insert(key.clone(), value.clone());
        } else {
            if one_in(src, 2)? {
                first.insert(key.clone(), json!("stale"));
            }
            second.insert(key.clone(), value.clone());
        }
    }
    let (a, b) = (flag(src)?, flag(src)?);
    variants.push(Variant {
        label: "two whole objects",
        tokens: vec![
            a.to_string(),
            Value::Object(first).to_string(),
            b.to_string(),
            Value::Object(second).to_string(),
        ],
        stdin: None,
        file: None,
    });

    let mut flags = Vec::new();
    if render_flags(src, schema, &params, "", &mut flags)? {
        let tokens = flags.iter().flat_map(FlagUse::tokens).collect();
        variants.push(Variant {
            label: "typed flags",
            tokens,
            stdin: None,
            file: None,
        });
    }

    // Some keys as typed flags, the rest (and stale values for the flagged keys) as --json.
    let mut json_part = Map::new();
    let mut flag_part = Map::new();
    for (key, value) in &params {
        if one_in(src, 2)? {
            flag_part.insert(key.clone(), value.clone());
        } else {
            json_part.insert(key.clone(), value.clone());
        }
    }
    let mut flags = Vec::new();
    if render_flags(src, schema, &flag_part, "", &mut flags)? {
        for flag in &flags {
            if !flag.path.contains('.') && one_in(src, 3)? {
                json_part.insert(flag.path.clone(), json!("stale"));
            }
        }
        let json_tokens = vec![flag(src)?.to_string(), Value::Object(json_part).to_string()];
        let flag_tokens: Vec<String> = flags.iter().flat_map(FlagUse::tokens).collect();
        // Typed flags override --json per key wherever they stand.
        let tokens = if one_in(src, 2)? {
            flag_tokens.into_iter().chain(json_tokens).collect()
        } else {
            json_tokens.into_iter().chain(flag_tokens).collect()
        };
        variants.push(Variant {
            label: "--json and typed flags",
            tokens,
            stdin: None,
            file: None,
        });
    }
    Ok(SourceCase {
        command: spec.name.clone(),
        params,
        variants,
    })
}

#[test]
fn p_cli_2_param_sources_agree() {
    property(every_command(source_case), |cx, cases| {
        let mut failures = Vec::new();
        for case in &cases {
            let spec = spec_named(&case.command);
            let params = Value::Object(case.params.clone());
            let expected = ref_valid(&params, &spec.params_schema).then_some(params);
            cx.collect(if expected.is_some() {
                "valid params"
            } else {
                "invalid params"
            });
            for variant in &case.variants {
                let file = variant.file.as_deref().map(TempFile::new);
                let mut argv = vec![case.command.clone()];
                for token in &variant.tokens {
                    argv.push(match &file {
                        Some(file) => token.replace(FILE_MARK, &format!("@{}", file.0.display())),
                        None => token.clone(),
                    });
                }
                let mut stdin = FakeStdin::new(variant.stdin.as_deref().map(str::as_bytes));
                let actual = match run_argv(&argv, &mut stdin) {
                    Ok((_, Some(params))) => Ok(params),
                    Ok((parsed, None)) => {
                        prop_assert!(false, "{argv:?} parsed as {:?}", parsed.invocation);
                        return;
                    }
                    Err(error) => Err(error),
                };
                if let Err(why) = agrees(&expected, &actual) {
                    failures.push(format!(
                        "{} [{}] {argv:?}: {why}",
                        case.command, variant.label
                    ));
                }
                prop_assert!(
                    variant.stdin.is_some() || stdin.reads == 0,
                    "{argv:?} read stdin"
                );
            }
        }
        prop_assert!(
            failures.is_empty(),
            "{} disagreement(s):\n{}",
            failures.len(),
            failures.join("\n")
        );
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// P-CLI-3 typed flag coercion for every command
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CoercionCase {
    command: String,
    base: Option<Map<String, Value>>,
    flags: Vec<FlagUse>,
}

impl CoercionCase {
    fn tokens(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(base) = &self.base {
            out.push("--json".to_string());
            out.push(Value::Object(base.clone()).to_string());
        }
        out.extend(self.flags.iter().flat_map(FlagUse::tokens));
        out
    }
}

fn boundary_raw(src: &mut ChoiceSource, slot: &Slot) -> Draw<String> {
    let Slot::Known(schema) = slot else {
        return text(src);
    };
    match flag_type(schema) {
        Some(kind @ ("integer" | "number")) => {
            let bounds: Vec<f64> = ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"]
                .iter()
                .filter_map(|key| bound(schema, key))
                .collect();
            let b = if bounds.is_empty() {
                0.0
            } else {
                *pick(src, &bounds)?
            };
            let deltas: &[f64] = if kind == "integer" {
                &[0.0, -1.0, 1.0]
            } else {
                &[0.0, -1.0, 1.0, -0.5, 0.5, -1e-9, 1e-9]
            };
            let x = b + *pick(src, deltas)?;
            Ok(if kind == "integer" {
                format!("{}", x as i64)
            } else {
                format!("{x}")
            })
        }
        Some("string") => {
            let lens: Vec<u64> = ["minLength", "maxLength"]
                .iter()
                .filter_map(|k| schema.get(*k)?.as_u64())
                .collect();
            let len = if lens.is_empty() {
                0
            } else {
                *pick(src, &lens)? as i64 + int_in(src, -1, 1)?
            };
            Ok("x".repeat(len.max(0) as usize))
        }
        Some("array")
            if schema.get("uniqueItems") == Some(&Value::Bool(true)) && one_in(src, 2)? =>
        {
            let item = gen_valid(src, schema.get("items").unwrap_or(&json!({})), 2)?;
            Ok(Value::Array(vec![item.clone(), item]).to_string())
        }
        Some("object") => {
            let min = schema
                .get("minProperties")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(if min > 0 && one_in(src, 2)? {
                "{}".to_string()
            } else {
                Value::Object(gen_map(src, schema, 2)?).to_string()
            })
        }
        Some("array") => {
            let lens: Vec<u64> = ["minItems", "maxItems"]
                .iter()
                .filter_map(|k| schema.get(*k)?.as_u64())
                .collect();
            let len = if lens.is_empty() {
                0
            } else {
                *pick(src, &lens)? as i64 + int_in(src, -1, 1)?
            };
            Ok(format!("[{}]", vec!["0"; len.max(0) as usize].join(",")))
        }
        _ => text(src),
    }
}

fn gen_raw(src: &mut ChoiceSource, slot: &Slot) -> Draw<String> {
    match below(src, 4)? {
        0 | 1 => {
            let schema = match slot {
                Slot::Known(schema) => (*schema).clone(),
                _ => json!({}),
            };
            let value = gen_valid(src, &schema, 1)?;
            Ok(render_raw(&value, slot).unwrap_or_else(|| value.to_string()))
        }
        2 => boundary_raw(src, slot),
        _ => {
            if one_in(src, 4)? {
                text(src)
            } else {
                Ok(pick(src, RAWS)?.to_string())
            }
        }
    }
}

fn coercion_case(src: &mut ChoiceSource, spec: &'static CommandSpec) -> Draw<CoercionCase> {
    let schema = &spec.params_schema;
    let paths = flag_paths(spec);
    let mut flags = Vec::new();
    for _ in 0..1 + below(src, 3)? {
        let path = if paths.is_empty() || one_in(src, 10)? {
            match paths.first() {
                Some(_) if one_in(src, 2)? => format!("{}.zz{}", pick(src, &paths)?, word(src)?),
                _ => format!("zz{}", word(src)?),
            }
        } else {
            pick(src, &paths)?.clone()
        };
        // Giving one key twice, directly or through a dotted path, is not part of the documented
        // grammar.
        let overlaps = |a: &str, b: &str| {
            a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."))
        };
        if flags
            .iter()
            .any(|flag: &FlagUse| overlaps(&flag.path, &path))
        {
            continue;
        }
        let slot = ref_slot(schema, &path);
        let mut raw = gen_raw(src, &slot)?;
        let form = if is_bool_slot(&slot) {
            match below(src, 3)? {
                0 => Form::Eq,
                1 => Form::Bare,
                _ => Form::Space,
            }
        } else if one_in(src, 12)? {
            Form::Bare
        } else if raw.starts_with("--") || raw == "-p" || raw == "-h" || one_in(src, 2)? {
            Form::Eq
        } else {
            Form::Space
        };
        if form == Form::Space && is_bool_slot(&slot) {
            raw = pick(src, BOOL_WORDS)?.to_string();
        }
        if form == Form::Bare {
            raw.clear();
        }
        flags.push(FlagUse { path, raw, form });
    }
    let base = if one_in(src, 4)? {
        None
    } else {
        let mut base = gen_params(src, spec)?;
        for flag in &flags {
            base.remove(flag.path.split('.').next().unwrap_or_default());
        }
        Some(base)
    };
    Ok(CoercionCase {
        command: spec.name.clone(),
        base,
        flags,
    })
}

#[test]
fn p_cli_3_typed_flag_coercion_every_command() {
    property(every_command(coercion_case), |cx, cases| {
        let mut failures = Vec::new();
        for case in &cases {
            let spec = spec_named(&case.command);
            let tokens = case.tokens();
            let expected = ref_params(&spec.params_schema, case.base.as_ref(), &case.flags);
            if sources(spec).len() == 1
                && case
                    .flags
                    .iter()
                    .any(|f| f.path.split('.').next() == Some("params"))
            {
                cx.collect("--params as the typed flag of a params parameter");
            }
            cx.collect(if expected.is_some() {
                "accepted"
            } else {
                "rejected"
            });
            let actual = coerce_params_with_stdin(spec, &tokens, &mut FakeStdin::new(None));
            if let Err(why) = agrees(&expected, &actual) {
                failures.push(format!("{} {tokens:?}: {why}", case.command));
            }
        }
        prop_assert!(
            failures.is_empty(),
            "{} disagreement(s):\n{}",
            failures.len(),
            failures.join("\n")
        );
    })
    .check();
}

fn corrupted_case(
    src: &mut ChoiceSource,
    spec: &'static CommandSpec,
) -> Draw<(String, Map<String, Value>)> {
    let mut whole = Value::Object(gen_params(src, spec)?);
    corrupt(src, &mut whole)?;
    let params = match whole {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    Ok((spec.name.clone(), params))
}

/// Local validation of a value changed anywhere inside otherwise valid params agrees with the
/// schema: the CLI accepts exactly what the schema accepts.
#[test]
fn p_cli_3_nested_values_validated_like_the_schema() {
    property(every_command(corrupted_case), |cx, cases| {
        let mut failures = Vec::new();
        for (command, params) in &cases {
            let spec = spec_named(command);
            let params = Value::Object(params.clone());
            let expected = ref_valid(&params, &spec.params_schema).then(|| params.clone());
            cx.collect(if expected.is_some() {
                "still valid"
            } else {
                "invalid"
            });
            let tokens = vec!["--json".to_string(), params.to_string()];
            let actual = coerce_params_with_stdin(spec, &tokens, &mut FakeStdin::new(None));
            if let Err(why) = agrees(&expected, &actual) {
                failures.push(format!("{command} {tokens:?}: {why}"));
            }
        }
        prop_assert!(
            failures.is_empty(),
            "{} disagreement(s):\n{}",
            failures.len(),
            failures.join("\n")
        );
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// P-CLI-4 malformed argv: structured errors, no panics
// ---------------------------------------------------------------------------------------------

const ATOMS: &[&str] = &[
    "--session",
    "--socket",
    "--token",
    "--runtime-dir",
    "--pretty",
    "-p",
    "--no-start",
    "--session=",
    "--timeout=5s",
    "--pretty=maybe",
    "--no-start=1",
    "--",
    "-",
    "-h",
    "--help",
    "-V",
    "--version",
    "--json",
    "--params",
    "--json=",
    "--params=[1]",
    "--file",
    "-f",
    "--=x",
    "--nope",
    "-x",
    "daemon",
    "stop",
    "--all",
    "mcp",
    "job",
    "snapshot",
    "config",
    "list",
    "describe",
    "search",
    "docs",
    "commands",
    "version",
    "help",
    "{}",
    "{\"a\":",
    "[1]",
    "null",
    "@/nonexistent-ba-tear/x.json",
    "true",
    "0",
    "-1",
    "1e999",
    "ü",
    "a=b",
    "x.y",
    "--a.b",
    "--a.0",
    "--0",
    "--.",
    "--a..b",
    "--a.",
    "=",
];

fn argv_atom(src: &mut ChoiceSource) -> Draw<String> {
    Ok(match below(src, 6)? {
        0 | 1 => pick(src, ATOMS)?.to_string(),
        2 => pick(src, &SPECS)?.name.clone(),
        3 => {
            let paths = flag_paths(pick(src, &SPECS)?);
            let path = if paths.is_empty() {
                "x".to_string()
            } else {
                pick(src, &paths)?.clone()
            };
            match below(src, 3)? {
                0 => format!("--{path}"),
                1 => format!("--{path}={}", pick(src, RAWS)?),
                _ => format!("--{path}.{}", pick(src, &["0", "1", "zz", ""])?),
            }
        }
        4 => pick(src, RAWS)?.to_string(),
        _ => text(src)?,
    })
}

fn arbitrary_argv() -> Gen<(Vec<String>, Vec<u8>)> {
    Gen::from_fn(|src| {
        let mut argv = Vec::new();
        for _ in 0..below(src, 13)? {
            argv.push(argv_atom(src)?);
        }
        let stdin = if one_in(src, 2)? {
            let spec = pick(src, &SPECS)?;
            Value::Object(gen_params(src, spec)?)
                .to_string()
                .into_bytes()
        } else {
            r#gen::bytes().max_len(24).draw(src)?
        };
        Ok((argv, stdin))
    })
}

#[test]
fn p_cli_4_arbitrary_argv_never_panics() {
    property(arbitrary_argv(), |cx, (argv, stdin)| {
        let mut input = FakeStdin::new(Some(&stdin));
        match run_argv(&argv, &mut input) {
            Ok((parsed, params)) => {
                cx.collect("ok");
                if let Some(params) = params {
                    prop_assert!(
                        params.is_object(),
                        "{argv:?} gave non-object params {params}"
                    );
                }
                if let Invocation::Run { cmd, .. } = &parsed.invocation {
                    prop_assert!(
                        !cmd.is_empty() || argv.iter().any(|a| a.is_empty()),
                        "{argv:?}: empty command"
                    );
                }
            }
            Err(error) => {
                cx.collect(error.code);
                if let Err(why) = structured(&error, &["PARSE_ERROR", "VALIDATION_ERROR"]) {
                    prop_assert!(false, "{argv:?}: {why} ({error:?})");
                }
            }
        }
    })
    .check();
}

#[derive(Clone, Debug)]
struct BadCase {
    what: &'static str,
    argv: Vec<String>,
    stdin: Option<String>,
    code: &'static str,
    /// The flag at fault, which the error must name.
    flag: Option<String>,
}

const CORES: &[&[&str]] = &[
    &["session.ping"],
    &["daemon", "stop"],
    &["scene.inspect", "--limit", "3"],
];

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn global_unit(src: &mut ChoiceSource, name: &str, value: &str) -> Draw<Vec<String>> {
    if one_in(src, 2)? {
        Ok(vec![format!("--{name}"), value.to_string()])
    } else {
        Ok(vec![format!("--{name}={value}")])
    }
}

/// Commands with a flag of the given kind: (command, flag).
fn flags_where(pred: fn(&Value) -> bool) -> Vec<(String, String)> {
    SPECS
        .iter()
        .flat_map(|spec| {
            properties(&spec.params_schema)
                .into_iter()
                .flatten()
                .filter(|(_, schema)| pred(schema))
                .map(|(name, _)| (spec.name.clone(), name.clone()))
        })
        .collect()
}

static VALUE_FLAGS: LazyLock<Vec<(String, String)>> =
    LazyLock::new(|| flags_where(|schema| flag_type(schema) != Some("boolean")));
static RANGE_FLAGS: LazyLock<Vec<(String, String)>> = LazyLock::new(|| {
    flags_where(|schema| {
        matches!(flag_type(schema), Some("integer" | "number"))
            && (schema.get("minimum").is_some() || schema.get("maximum").is_some())
    })
});
static ENUM_FLAGS: LazyLock<Vec<(String, String)>> = LazyLock::new(|| {
    flags_where(|schema| flag_type(schema) == Some("string") && schema.get("enum").is_some())
});
static MIN_LENGTH_FLAGS: LazyLock<Vec<(String, String)>> = LazyLock::new(|| {
    flags_where(|schema| {
        flag_type(schema) == Some("string")
            && schema.get("minLength").and_then(Value::as_u64).unwrap_or(0) > 0
    })
});
static TYPED_FLAGS: LazyLock<Vec<(String, String)>> = LazyLock::new(|| {
    flags_where(|schema| {
        matches!(
            flag_type(schema),
            Some("integer" | "number" | "boolean" | "array" | "object")
        )
    })
});

fn bad_case() -> Gen<BadCase> {
    Gen::from_fn(|src| {
        let core = s(pick(src, CORES)?);
        let spec = pick(src, &SPECS)?;
        let cmd = spec.name.clone();
        let parse_error = |what, argv| BadCase {
            what,
            argv,
            stdin: None,
            code: "PARSE_ERROR",
            flag: None,
        };
        let invalid = |what, argv: Vec<String>| BadCase {
            what,
            argv,
            stdin: None,
            code: "VALIDATION_ERROR",
            flag: None,
        };
        let at = |flag: &str, case: BadCase| BadCase {
            flag: Some(flag.to_string()),
            ..case
        };
        Ok(match below(src, 21)? {
            0 => {
                let name = pick(src, VALUE_GLOBALS)?;
                let a = word(src)?;
                let b = format!("{a}x");
                let mut argv = global_unit(src, name, &a)?;
                argv.extend(core);
                argv.extend(global_unit(src, name, &b)?);
                parse_error("conflicting global values", argv)
            }
            1 => {
                // The client wait is no flag: --timeout before a command is an unknown flag.
                let unit = if one_in(src, 2)? {
                    vec!["--timeout".to_string(), "5s".to_string()]
                } else {
                    vec!["--timeout=5s".to_string()]
                };
                parse_error("unknown global flag --timeout", [unit, core].concat())
            }
            2 => {
                let mut argv = core;
                let name = pick(src, &["session", "socket", "token", "runtime-dir"])?;
                argv.push(format!("--{name}"));
                at(name, parse_error("global flag without a value", argv))
            }
            3 => {
                let unknown = match below(src, 3)? {
                    0 => format!("--k{}", word(src)?),
                    1 => format!("-{}", pick(src, &["a", "b", "x", "q", "z", "P", "v"])?),
                    _ => format!("--k{}=1", word(src)?),
                };
                parse_error("unknown global flag", [vec![unknown], core].concat())
            }
            4 => {
                let name = pick(src, &["session", "socket", "runtime-dir"])?;
                at(
                    name,
                    parse_error(
                        "empty global value",
                        [global_unit(src, name, "")?, core].concat(),
                    ),
                )
            }
            5 => {
                let name = pick(src, &["session", "socket", "runtime-dir"])?;
                at(
                    name,
                    parse_error(
                        "empty global value",
                        [global_unit(src, name, "")?, core].concat(),
                    ),
                )
            }
            6 => {
                let name = pick(src, &["pretty", "no-start"])?;
                let flag = format!("--{name}={}", pick(src, &["maybe", "2", "", "y"])?);
                at(
                    name,
                    parse_error("bad boolean global", [vec![flag], core].concat()),
                )
            }
            7 => parse_error("alias without a subcommand", s(&["job"])),
            8 => parse_error("mcp with an argument", vec!["mcp".into(), word(src)?]),
            9 => {
                let closed_specs: Vec<&CommandSpec> =
                    SPECS.iter().filter(|s| closed(&s.params_schema)).collect();
                let spec = pick(src, &closed_specs)?;
                let name = format!("zz{}", word(src)?);
                let mut argv = vec![spec.name.clone(), format!("--{name}")];
                if one_in(src, 2)? {
                    argv.push("1".into());
                }
                at(&name, invalid("unknown flag", argv))
            }
            10 => {
                let (cmd, flag) = pick(src, &VALUE_FLAGS)?.clone();
                let mut argv = vec![cmd, format!("--{flag}")];
                if one_in(src, 2)? {
                    argv.push(format!("--zz{}", word(src)?));
                }
                at(&flag, invalid("flag without a value", argv))
            }
            11 => {
                let bad = pick(
                    src,
                    &[
                        "{",
                        "{\"a\":",
                        "{'a': 1}",
                        "",
                        "{\"a\" 1}",
                        "not json",
                        "{}}",
                    ],
                )?;
                invalid(
                    "bad JSON",
                    vec![cmd, pick(src, sources(spec))?.to_string(), bad.to_string()],
                )
            }
            12 => {
                let bad = pick(src, &["[1]", "3", "\"s\"", "null", "true"])?;
                invalid(
                    "JSON that is not an object",
                    vec![cmd, format!("{}={bad}", pick(src, sources(spec))?)],
                )
            }
            13 => invalid(
                "--json without a value",
                vec![cmd, pick(src, sources(spec))?.to_string()],
            ),
            14 => invalid(
                "missing @file",
                vec![cmd, "--json".into(), "@/nonexistent-ba-tear/p.json".into()],
            ),
            15 => invalid("empty flag name", vec![cmd, format!("--={}", word(src)?)]),
            16 => {
                let (cmd, flag) = pick(src, &TYPED_FLAGS)?.clone();
                at(
                    &flag,
                    invalid(
                        "value of the wrong type",
                        vec![cmd, format!("--{flag}=zz{}", word(src)?)],
                    ),
                )
            }
            18 => {
                let (cmd, flag) = pick(src, &RANGE_FLAGS)?.clone();
                let schema =
                    &properties(&spec_named(&cmd).params_schema).expect("properties")[&flag];
                let raw = match (bound(schema, "minimum"), bound(schema, "maximum")) {
                    (Some(min), Some(_)) if one_in(src, 2)? => min - 1.0,
                    (_, Some(max)) => max + 1.0,
                    (Some(min), None) => min - 1.0,
                    (None, None) => 0.0,
                };
                at(
                    &flag,
                    invalid("value out of range", vec![cmd, format!("--{flag}={raw}")]),
                )
            }
            19 => {
                let (cmd, flag) = pick(src, &ENUM_FLAGS)?.clone();
                at(
                    &flag,
                    invalid(
                        "value not in the enum",
                        vec![cmd, format!("--{flag}=zz{}", word(src)?)],
                    ),
                )
            }
            20 => {
                let (cmd, flag) = pick(src, &MIN_LENGTH_FLAGS)?.clone();
                at(
                    &flag,
                    invalid("string too short", vec![cmd, format!("--{flag}=")]),
                )
            }
            _ => BadCase {
                what: "bad JSON on stdin",
                argv: vec![cmd, "--json".into(), "-".into()],
                stdin: Some(pick(src, &["{nope", "", "[1]", "{\"a\":"])?.to_string()),
                code: "VALIDATION_ERROR",
                flag: None,
            },
        })
    })
}

#[allow(clippy::result_large_err)]
fn run_bad(case: &BadCase) -> Result<(), CliError> {
    let mut stdin = FakeStdin::new(case.stdin.as_deref().map(str::as_bytes));
    run_argv(&case.argv, &mut stdin).map(|_| ())
}

#[test]
fn p_cli_4_malformed_argv_is_a_structured_error() {
    property(bad_case(), |cx, case| {
        cx.collect(case.what);
        match run_bad(&case) {
            Ok(()) => prop_assert!(false, "{} {:?}: accepted", case.what, case.argv),
            Err(error) => {
                if let Err(why) = structured(&error, &[case.code]) {
                    prop_assert!(false, "{} {:?}: {why} ({error:?})", case.what, case.argv);
                }
            }
        }
    })
    .check();
}

#[test]
fn p_cli_4_errors_carry_a_hint() {
    property(bad_case(), |cx, case| {
        cx.collect(case.what);
        if let Err(error) = run_bad(&case) {
            let hint = error.fix_hint.as_deref().unwrap_or_default();
            prop_assert!(
                !hint.trim().is_empty(),
                "{} {:?}: {} '{}' has no fix_hint",
                case.what,
                case.argv,
                error.code,
                error.message
            );
            if let Some(flag) = &case.flag {
                prop_assert!(
                    error.message.contains(flag.as_str()) || hint.contains(flag.as_str()),
                    "{} {:?}: '{}' / '{hint}' does not name {flag}",
                    case.what,
                    case.argv,
                    error.message
                );
            }
        }
    })
    .check();
}

#[derive(Clone, Debug)]
struct MergeCase {
    command: String,
    base: Map<String, Value>,
    flags: Vec<FlagUse>,
    /// The JSON source goes before `flags[json_at]` (or last).
    json_at: usize,
    source: &'static str,
    stdin: bool,
}

impl MergeCase {
    fn argv(&self) -> Vec<String> {
        let text = Value::Object(self.base.clone()).to_string();
        let json = vec![
            self.source.to_string(),
            if self.stdin { "-".to_string() } else { text },
        ];
        let mut argv = vec![self.command.clone()];
        for (i, flag) in self.flags.iter().enumerate() {
            if i == self.json_at {
                argv.extend(json.iter().cloned());
            }
            argv.extend(flag.tokens());
        }
        if self.json_at >= self.flags.len() {
            argv.extend(json);
        }
        argv
    }
}

fn merge_case(src: &mut ChoiceSource, spec: &'static CommandSpec) -> Draw<Option<MergeCase>> {
    let base = gen_params(src, spec)?;
    let overlay = gen_params(src, spec)?;
    let mut chosen = Map::new();
    for (key, value) in overlay {
        if one_in(src, 2)? {
            chosen.insert(key, value);
        }
    }
    let mut flags = Vec::new();
    if !render_flags(src, &spec.params_schema, &chosen, "", &mut flags)? {
        return Ok(None);
    }
    let json_at = below(src, flags.len() + 1)?;
    let source = *pick(src, sources(spec))?;
    let stdin = one_in(src, 4)?;
    Ok(Some(MergeCase {
        command: spec.name.clone(),
        base,
        flags,
        json_at,
        source,
        stdin,
    }))
}

/// Two param sources: `--json` (or `--params`, `@file`, stdin) gives the base object, typed
/// flags override it per key wherever they stand on the line, and every other key of the base is
/// kept.
#[test]
fn p_cli_4_json_base_and_typed_flags_merge_per_key() {
    property(every_command(merge_case), |cx, cases| {
        let mut failures = Vec::new();
        for case in cases.iter().flatten() {
            let spec = spec_named(&case.command);
            let expected = ref_params(&spec.params_schema, Some(&case.base), &case.flags);
            cx.collect(if case.json_at < case.flags.len() {
                "json before a flag"
            } else {
                "json last"
            });
            let argv = case.argv();
            let text = Value::Object(case.base.clone()).to_string();
            let mut stdin = FakeStdin::new(case.stdin.then_some(text.as_bytes()));
            let actual = match run_argv(&argv, &mut stdin) {
                Ok((_, Some(params))) => Ok(params),
                Ok((parsed, None)) => {
                    prop_assert!(false, "{argv:?} parsed as {:?}", parsed.invocation);
                    return;
                }
                Err(error) => Err(error),
            };
            if let Err(why) = agrees(&expected, &actual) {
                failures.push(format!("{argv:?}: {why}"));
            }
        }
        prop_assert!(
            failures.is_empty(),
            "{} disagreement(s):\n{}",
            failures.len(),
            failures.join("\n")
        );
    })
    .check();
}
