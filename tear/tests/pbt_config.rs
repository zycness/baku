//! P-CFG: persistent daemon configuration (ba-protocol::config).
//!
//! Independent reference rules (from the config module docs, the config.* specs and
//! tear/PROPERTIES.md):
//! - BaConfig is JSON with every field defaulted: save_to then load_file round-trips any config,
//!   the file is pretty JSON with a trailing newline, a missing/blank file is the default, a
//!   missing field takes its default and an unknown field is ignored.
//! - ENV_OVERRIDES lists, in order, the 15 canonical BAKU_* variables mapped by name to
//!   gpu, default_engine, cycles_device, cache_dir, default_timeout_ms, idle_shutdown_secs,
//!   log_level, shader_cache_size, gpu_slots, gpu_min_free_mib, gpu_slot_prefix, gpu_slots_for_cpu_renders, script_max_source_bytes
//!   script_module_paths (the platform's path list, empty entries dropped) and tasks.
//! - Precedence is environment over file over default. Values are trimmed first. Booleans accept
//!   1/true/yes/on and 0/false/no/off case-insensitively; integer fields parse as integers of
//!   their field type (Rust's FromStr: decimal digits, optional '+'); text fields reject an
//!   empty value; cache_dir and gpu_slot_prefix map empty to None. gpu also accepts auto (its
//!   default; JSON "auto", true or false).
//! - An invalid value is ConfigError::InvalidEnv naming the variable. BA_INIT_GPU is a deprecated
//!   alias for BAKU_GPU and loses when both are set.
//!
//! Overrides go through apply_env_overrides_with and a closure only; the process environment is
//! never read or written.

use ba_protocol::config::{
    DEFAULT_GPU_SLOTS, DEFAULT_SCRIPT_MAX_SOURCE_BYTES, DEFAULT_SHADER_CACHE_SIZE,
    MAX_GPU_SESSIONS_CEILING, MAX_PARKED_BYTES_CEILING, PARKED_TTL_SECS_CEILING,
};
use ba_protocol::{BaConfig, ConfigError, ENV_OVERRIDES, GpuMode};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tear_pbt::prelude::*;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A unique directory under the system temp dir, removed when the guard drops.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nonce = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = ba_protocol::transport::test_root().join(format!(
            "ba-tear-pbt-cfg-{tag}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create a unique temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Reference table: env var -> JSON field, and how its value parses
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Bool,
    /// gpu: auto or a boolean word.
    Gpu,
    Usize,
    U64,
    Text,
    /// An optional path (cache_dir, gpu_slot_prefix): empty is None.
    CacheDir,
    /// A list of paths (script_module_paths): the platform's separator, empty entries dropped.
    PathList,
}

#[derive(Clone, Copy, Debug)]
struct KeySpec {
    env: &'static str,
    json: &'static str,
    kind: Kind,
}

const fn key(env: &'static str, json: &'static str, kind: Kind) -> KeySpec {
    KeySpec { env, json, kind }
}

const KEYS: &[KeySpec] = &[
    key("BAKU_GPU", "gpu", Kind::Gpu),
    key("BAKU_DEFAULT_ENGINE", "default_engine", Kind::Text),
    key("BAKU_CYCLES_DEVICE", "cycles_device", Kind::Text),
    key("BAKU_CACHE_DIR", "cache_dir", Kind::CacheDir),
    key("BAKU_DEFAULT_TIMEOUT_MS", "default_timeout_ms", Kind::U64),
    key("BAKU_IDLE_SHUTDOWN_SECS", "idle_shutdown_secs", Kind::U64),
    key("BAKU_LOG_LEVEL", "log_level", Kind::Text),
    key("BAKU_SHADER_CACHE_SIZE", "shader_cache_size", Kind::U64),
    key("BAKU_GPU_SLOTS", "gpu_slots", Kind::Usize),
    key("BAKU_GPU_MIN_FREE_MIB", "gpu_min_free_mib", Kind::U64),
    key("BAKU_GPU_SLOT_PREFIX", "gpu_slot_prefix", Kind::CacheDir),
    key(
        "BAKU_GPU_SLOTS_FOR_CPU_RENDERS",
        "gpu_slots_for_cpu_renders",
        Kind::Bool,
    ),
    key(
        "BAKU_SCRIPT_MAX_SOURCE_BYTES",
        "script_max_source_bytes",
        Kind::U64,
    ),
    key(
        "BAKU_SCRIPT_MODULE_PATHS",
        "script_module_paths",
        Kind::PathList,
    ),
    key("BAKU_TASKS", "tasks", Kind::Bool),
];

#[derive(Clone, Debug, PartialEq)]
enum RefValue {
    Bool(bool),
    Gpu(GpuMode),
    UInt(u64),
    Text(String),
    CacheDir(Option<PathBuf>),
    Paths(Vec<PathBuf>),
}

impl RefValue {
    fn to_json(&self) -> Value {
        match self {
            RefValue::Bool(v) => Value::Bool(*v),
            RefValue::Gpu(GpuMode::Auto) => Value::String("auto".to_string()),
            RefValue::Gpu(GpuMode::On) => Value::Bool(true),
            RefValue::Gpu(GpuMode::Off) => Value::Bool(false),
            RefValue::UInt(v) => Value::from(*v),
            RefValue::Text(v) => Value::String(v.clone()),
            RefValue::CacheDir(Some(path)) => Value::String(path.display().to_string()),
            RefValue::CacheDir(None) => Value::Null,
            RefValue::Paths(paths) => Value::Array(
                paths
                    .iter()
                    .map(|p| Value::String(p.display().to_string()))
                    .collect(),
            ),
        }
    }
}

/// The documented defaults, taken from the protocol's named constants rather than
/// BaConfig::default(), so a changed default shows up as a failing property.
fn reference_default(env: &str) -> RefValue {
    match env {
        "BAKU_GPU" => RefValue::Gpu(GpuMode::Auto),
        "BAKU_DEFAULT_ENGINE" => RefValue::Text("BLENDER_EEVEE".to_string()),
        "BAKU_CYCLES_DEVICE" => RefValue::Text("AUTO".to_string()),
        "BAKU_CACHE_DIR" => RefValue::CacheDir(None),
        "BAKU_DEFAULT_TIMEOUT_MS" => RefValue::UInt(600_000),
        "BAKU_IDLE_SHUTDOWN_SECS" => RefValue::UInt(600),
        "BAKU_LOG_LEVEL" => RefValue::Text("info".to_string()),
        "BAKU_SHADER_CACHE_SIZE" => RefValue::UInt(DEFAULT_SHADER_CACHE_SIZE),
        "BAKU_GPU_SLOTS" => RefValue::UInt(DEFAULT_GPU_SLOTS as u64),
        "BAKU_GPU_MIN_FREE_MIB" => RefValue::UInt(0),
        "BAKU_GPU_SLOT_PREFIX" => RefValue::CacheDir(None),
        "BAKU_GPU_SLOTS_FOR_CPU_RENDERS" => RefValue::Bool(false),
        "BAKU_TASKS" => RefValue::Bool(true),
        "BAKU_SCRIPT_MAX_SOURCE_BYTES" => RefValue::UInt(DEFAULT_SCRIPT_MAX_SOURCE_BYTES),
        "BAKU_SCRIPT_MODULE_PATHS" => RefValue::Paths(Vec::new()),
        other => panic!("unknown reference key {other}"),
    }
}

fn field(config: &BaConfig, env: &str) -> RefValue {
    match env {
        "BAKU_GPU" => RefValue::Gpu(config.gpu),
        "BAKU_DEFAULT_ENGINE" => RefValue::Text(config.default_engine.clone()),
        "BAKU_CYCLES_DEVICE" => RefValue::Text(config.cycles_device.clone()),
        "BAKU_CACHE_DIR" => RefValue::CacheDir(config.cache_dir.clone()),
        "BAKU_DEFAULT_TIMEOUT_MS" => RefValue::UInt(config.default_timeout_ms),
        "BAKU_IDLE_SHUTDOWN_SECS" => RefValue::UInt(config.idle_shutdown_secs),
        "BAKU_LOG_LEVEL" => RefValue::Text(config.log_level.clone()),
        "BAKU_SHADER_CACHE_SIZE" => RefValue::UInt(config.shader_cache_size),
        "BAKU_GPU_SLOTS" => RefValue::UInt(config.gpu_slots as u64),
        "BAKU_GPU_MIN_FREE_MIB" => RefValue::UInt(config.gpu_min_free_mib),
        "BAKU_GPU_SLOT_PREFIX" => RefValue::CacheDir(config.gpu_slot_prefix.clone()),
        "BAKU_GPU_SLOTS_FOR_CPU_RENDERS" => RefValue::Bool(config.gpu_slots_for_cpu_renders),
        "BAKU_TASKS" => RefValue::Bool(config.tasks),
        "BAKU_SCRIPT_MAX_SOURCE_BYTES" => RefValue::UInt(config.script_max_source_bytes),
        "BAKU_SCRIPT_MODULE_PATHS" => RefValue::Paths(config.script_module_paths.clone()),
        other => panic!("unknown reference key {other}"),
    }
}

/// The documented parse of one environment value, implemented independently of the code under
/// test.
fn parse_ref(kind: Kind, raw: &str) -> Result<RefValue, ()> {
    let trimmed = raw.trim();
    match kind {
        Kind::Bool => match trimmed.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(RefValue::Bool(true)),
            "0" | "false" | "no" | "off" => Ok(RefValue::Bool(false)),
            _ => Err(()),
        },
        Kind::Gpu => match trimmed.to_ascii_lowercase().as_str() {
            "auto" => Ok(RefValue::Gpu(GpuMode::Auto)),
            other => match parse_ref(Kind::Bool, other)? {
                RefValue::Bool(true) => Ok(RefValue::Gpu(GpuMode::On)),
                _ => Ok(RefValue::Gpu(GpuMode::Off)),
            },
        },
        Kind::Usize => trimmed
            .parse::<usize>()
            .map(|n| RefValue::UInt(n as u64))
            .map_err(|_| ()),
        Kind::U64 => trimmed.parse::<u64>().map(RefValue::UInt).map_err(|_| ()),
        Kind::Text => {
            if trimmed.is_empty() {
                Err(())
            } else {
                Ok(RefValue::Text(trimmed.to_string()))
            }
        }
        Kind::CacheDir => Ok(RefValue::CacheDir(if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        })),
        Kind::PathList => Ok(RefValue::Paths(
            trimmed
                .split(if cfg!(windows) { ';' } else { ':' })
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .collect(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------

fn bool_case() -> Gen<(&'static str, bool)> {
    r#gen::constant_from(vec![
        ("1", true),
        ("true", true),
        ("TRUE", true),
        ("yes", true),
        ("On", true),
        (" 1 ", true),
        ("0", false),
        ("false", false),
        ("FALSE", false),
        ("no", false),
        ("off", false),
        ("\tfalse ", false),
    ])
}

fn text() -> Gen<String> {
    r#gen::frequency([
        (2, r#gen::alphanumeric().max_len(16)),
        (1, r#gen::string().max_len(16)),
    ])
}

/// Any value a JSON file can hold for this kind (the file layer is not validated).
fn file_value(kind: Kind) -> Gen<RefValue> {
    match kind {
        Kind::Bool => r#gen::bool().map(RefValue::Bool),
        Kind::Gpu => gpu_mode().map(RefValue::Gpu),
        Kind::Usize | Kind::U64 => r#gen::u64_range(0..=u64::MAX).map(RefValue::UInt),
        Kind::Text => text().map(RefValue::Text),
        Kind::CacheDir => r#gen::option(text().map(PathBuf::from)).map(RefValue::CacheDir),
        Kind::PathList => path_list().map(RefValue::Paths),
    }
}

fn gpu_mode() -> Gen<GpuMode> {
    r#gen::constant_from(vec![GpuMode::Auto, GpuMode::On, GpuMode::Off])
}

fn gpu_from(on: bool) -> GpuMode {
    if on { GpuMode::On } else { GpuMode::Off }
}

/// Up to three paths, as a JSON file may list them.
fn path_list() -> Gen<Vec<PathBuf>> {
    r#gen::u8_range(0..=3).flat_map(|n| r#gen::vec(text().map(PathBuf::from), n as usize))
}

fn padded(raw: String, pad: u8) -> String {
    match pad {
        0 => raw,
        1 => format!(" {raw}"),
        2 => format!("{raw}\t"),
        _ => format!(" \t{raw}\n "),
    }
}

/// A raw environment string for this kind: valid spellings, and unless `valid_only` also near
/// misses and arbitrary text.
fn env_raw(kind: Kind, valid_only: bool) -> Gen<String> {
    let valid = match kind {
        Kind::Bool => bool_case().map(|(raw, _)| raw.to_string()),
        Kind::Gpu => r#gen::frequency([
            (3, bool_case().map(|(raw, _)| raw.to_string())),
            (
                1,
                r#gen::constant_from(vec!["auto", "AUTO", " Auto\t"]).map(str::to_string),
            ),
        ]),
        Kind::Usize | Kind::U64 => r#gen::u64_range(0..=u64::MAX).map(|n| n.to_string()),
        Kind::Text | Kind::CacheDir => text(),
        Kind::PathList => r#gen::u8_range(0..=3)
            .flat_map(|n| r#gen::vec(r#gen::alphanumeric().min_len(1).max_len(8), n as usize))
            .map(|parts| parts.join(if cfg!(windows) { ";" } else { ":" })),
    };
    let near_miss = r#gen::constant_from(
        [
            "",
            " ",
            "+5",
            "-0",
            "-1",
            "0x10",
            "007",
            "1.5",
            "1e3",
            "١",
            "4294967296",
            "18446744073709551616",
            "2",
            "y",
            "tru",
            "true false",
            "nope",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect::<Vec<_>>(),
    );
    let raw = if valid_only {
        valid
    } else {
        r#gen::frequency([(4, valid), (2, near_miss), (1, r#gen::string().max_len(10))])
    };
    r#gen::tuple((raw, r#gen::u8_range(0..=3))).map(|(raw, pad)| padded(raw, pad))
}

/// Per key: an optional file value and an optional environment string.
type Layers = Vec<(Option<RefValue>, Option<String>)>;

/// Half the cases keep every environment value valid, so the precedence check runs as often as
/// the invalid-value check.
fn layers_gen() -> Gen<Layers> {
    r#gen::bool().flat_map(layers_with)
}

fn layers_with(valid_only: bool) -> Gen<Layers> {
    let mut per_key: Vec<Gen<(Option<RefValue>, Option<String>)>> = Vec::new();
    for spec in KEYS {
        per_key.push(r#gen::tuple((
            r#gen::option(file_value(spec.kind)),
            r#gen::option(env_raw(spec.kind, valid_only)),
        )));
    }
    // Draw the keys in order: fold the per-key generators into one Vec generator.
    per_key
        .into_iter()
        .fold(r#gen::constant(Vec::new()), |acc, one| {
            acc.flat_map(move |done: Layers| {
                one.clone().map(move |layer| {
                    let mut next = done.clone();
                    next.push(layer);
                    next
                })
            })
        })
}

fn config_gen() -> Gen<BaConfig> {
    r#gen::tuple((
        r#gen::tuple((gpu_mode(), text(), text())),
        r#gen::tuple((
            r#gen::option(text().map(PathBuf::from)),
            r#gen::u64_range(0..=u64::MAX),
            r#gen::u64_range(0..=u64::MAX),
            text(),
        )),
        r#gen::tuple((
            r#gen::u64_range(0..=u64::MAX),
            r#gen::u64_range(0..=u64::MAX).map(|n| n as usize),
            r#gen::u64_range(0..=u64::MAX),
            r#gen::option(text().map(PathBuf::from)),
        )),
        r#gen::tuple((
            r#gen::bool(),
            r#gen::u64_range(0..=201),
            r#gen::u64_range(0..=u64::MAX),
            path_list(),
        )),
        r#gen::tuple((
            r#gen::u64_range(1..=MAX_GPU_SESSIONS_CEILING as u64),
            r#gen::u64_range(0..=MAX_PARKED_BYTES_CEILING),
            r#gen::u64_range(0..=PARKED_TTL_SECS_CEILING),
        )),
        r#gen::bool(),
    ))
    .map(
        |(
            (gpu, default_engine, cycles_device),
            (cache_dir, default_timeout_ms, idle_shutdown_secs, log_level),
            (shader_cache_size, gpu_slots, gpu_min_free_mib, gpu_slot_prefix),
            (gpu_slots_for_cpu_renders, priority, script_max_source_bytes, script_module_paths),
            (max_gpu_sessions, max_parked_bytes, parked_ttl_secs),
            tasks,
        )| BaConfig {
            max_gpu_sessions: max_gpu_sessions as usize,
            max_parked_bytes,
            parked_ttl_secs,
            gpu,
            gpu_env: None,
            default_engine,
            cycles_device,
            cache_dir,
            default_timeout_ms,
            idle_shutdown_secs,
            log_level,
            shader_cache_size,
            gpu_slots,
            gpu_min_free_mib,
            gpu_slot_prefix,
            gpu_slots_for_cpu_renders,
            // 201: no entry; otherwise one prefix at -100..=100.
            gpu_priority: (priority <= 200)
                .then(|| ("film-*".to_string(), priority as i32 - 100))
                .into_iter()
                .collect(),
            script_max_source_bytes,
            script_module_paths,
            tasks,
        },
    )
}

// ---------------------------------------------------------------------------
// P-CFG-1: save_to then load_file round-trips every config
// ---------------------------------------------------------------------------

#[tear_pbt::test]
fn p_cfg_1_save_load_roundtrip() {
    let cases = r#gen::tuple((
        config_gen(),
        r#gen::vec(r#gen::bool(), KEYS.len()),
        r#gen::option(r#gen::tuple((
            r#gen::alphanumeric().min_len(1).max_len(12),
            r#gen::i64_range(-5..=5),
        ))),
    ));
    property(cases, |cx, (config, drop_keys, unknown)| {
        cx.collect(if config.cache_dir.is_some() {
            "cache dir"
        } else {
            "no cache dir"
        });
        let dir = TempDir::new("roundtrip");
        let path = dir.path().join("nested").join("config.json");

        config.save_to(&path).expect("save a config");
        prop_assert_eq!(
            BaConfig::load_file(&path).expect("load the saved config"),
            config.clone()
        );

        let text = fs::read_to_string(&path).expect("read the saved JSON");
        prop_assert!(text.ends_with('\n'), "saved config must end with a newline");
        let mut saved: Map<String, Value> =
            serde_json::from_str(&text).expect("the saved config is a JSON object");
        for spec in KEYS {
            prop_assert!(
                saved.get(spec.json) == Some(&field(&config, spec.env).to_json()),
                "saved JSON field {} does not hold the config's value",
                spec.json
            );
        }

        // Fields missing from the file take their defaults; unknown fields are ignored.
        for (spec, &dropped) in KEYS.iter().zip(&drop_keys) {
            if dropped {
                saved.remove(spec.json);
            }
        }
        if let Some((name, value)) = &unknown {
            let name = format!("zz_unknown_{name}");
            if !KEYS.iter().any(|spec| spec.json == name) {
                saved.insert(name, Value::from(*value));
            }
        }
        let partial = dir.path().join("partial.json");
        fs::write(&partial, serde_json::to_string(&saved).expect("serialize")).expect("write");
        let loaded = BaConfig::load_file(&partial).expect("a partial config loads");
        for (spec, &dropped) in KEYS.iter().zip(&drop_keys) {
            let want = if dropped {
                reference_default(spec.env)
            } else {
                field(&config, spec.env)
            };
            prop_assert!(
                field(&loaded, spec.env) == want,
                "field {} (dropped: {dropped}) loaded as {:?}, expected {want:?}",
                spec.json,
                field(&loaded, spec.env)
            );
        }

        // A missing or blank file is the default config.
        let missing = BaConfig::load_file(dir.path().join("missing.json")).expect("missing file");
        let blank = dir.path().join("blank.json");
        fs::write(&blank, "  \n\t").expect("write a blank config");
        let blank = BaConfig::load_file(&blank).expect("blank file is valid");
        for spec in KEYS {
            prop_assert_eq!(field(&missing, spec.env), reference_default(spec.env));
            prop_assert_eq!(field(&blank, spec.env), reference_default(spec.env));
        }
    })
    .check();
}

// ---------------------------------------------------------------------------
// P-CFG-2: env > file > default, for every key at once
// ---------------------------------------------------------------------------

#[tear_pbt::test]
fn p_cfg_2_env_beats_file_beats_default() {
    // The canonical env list and the reference table agree, in documentation order.
    let listed: Vec<&str> = KEYS.iter().map(|spec| spec.env).collect();
    assert_eq!(ENV_OVERRIDES, listed.as_slice());

    property(layers_gen(), |cx, layers| {
        // The file layer holds exactly the keys that have a file value.
        let mut file = Map::new();
        for (spec, (file_value, _)) in KEYS.iter().zip(&layers) {
            if let Some(value) = file_value {
                file.insert(spec.json.to_string(), value.to_json());
            }
        }
        let dir = TempDir::new("env");
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            serde_json::to_string_pretty(&file).expect("serialize"),
        )
        .expect("write");
        let mut config = BaConfig::load_file(&path).expect("load the file layer");

        let mut asked = Vec::new();
        let result = config.apply_env_overrides_with(|name| {
            asked.push(name.to_string());
            let index = KEYS.iter().position(|spec| spec.env == name)?;
            layers[index].1.clone()
        });
        let invalid: Vec<&str> = KEYS
            .iter()
            .zip(&layers)
            .filter(|(spec, (_, raw))| {
                raw.as_ref()
                    .is_some_and(|raw| parse_ref(spec.kind, raw).is_err())
            })
            .map(|(spec, _)| spec.env)
            .collect();

        match result {
            Err(err) => {
                cx.collect("invalid env value");
                let ConfigError::InvalidEnv { var, .. } = &err else {
                    prop_assert!(false, "expected ConfigError::InvalidEnv, got {err:?}");
                    return;
                };
                prop_assert!(
                    invalid.contains(var),
                    "the error names {var}, but the invalid variables are {invalid:?}: {err}"
                );
                prop_assert!(err.to_string().contains(var), "the message must name {var}");
            }
            Ok(()) => {
                cx.collect("all env values valid");
                prop_assert!(
                    invalid.is_empty(),
                    "invalid env values {invalid:?} were accepted: {layers:?}"
                );
                for spec in KEYS {
                    prop_assert!(
                        asked.iter().any(|name| name == spec.env),
                        "{} was never looked up",
                        spec.env
                    );
                }
                for (spec, (file_value, raw)) in KEYS.iter().zip(&layers) {
                    let (source, want) = match (raw, file_value) {
                        (Some(raw), _) => ("env", parse_ref(spec.kind, raw).expect("valid")),
                        (None, Some(value)) => ("file", value.clone()),
                        (None, None) => ("default", reference_default(spec.env)),
                    };
                    cx.collect_in("source", source);
                    prop_assert!(
                        field(&config, spec.env) == want,
                        "{} should come from the {source} as {want:?}, got {:?}",
                        spec.env,
                        field(&config, spec.env)
                    );
                }
            }
        }
    })
    .check();
}

fn invalid_raw(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Bool => &["", "maybe", "2", "true false", "yesno"],
        Kind::Gpu => &["", "maybe", "2", "true false", "automatic"],
        Kind::Usize | Kind::U64 => &[
            "",
            "   ",
            "abc",
            "-1",
            "1.5",
            "12x",
            "999999999999999999999999999999999",
        ],
        Kind::Text => &["", "   ", "\t\n"],
        Kind::CacheDir | Kind::PathList => &[],
    }
}

#[tear_pbt::test]
fn p_cfg_2_invalid_env_names_the_variable() {
    let mut cases = Vec::new();
    for (index, spec) in KEYS.iter().enumerate() {
        for raw in invalid_raw(spec.kind) {
            cases.push((index, (*raw).to_string()));
        }
    }

    property(r#gen::constant_from(cases), |cx, (index, raw)| {
        let spec = KEYS[index];
        cx.collect(spec.env);
        prop_assert!(
            parse_ref(spec.kind, &raw).is_err(),
            "reference parser should reject {raw:?} for {}",
            spec.env
        );

        let mut config = BaConfig::default();
        let raw_for_closure = raw.clone();
        let err = config
            .apply_env_overrides_with(|name| (name == spec.env).then(|| raw_for_closure.clone()))
            .expect_err("an invalid env value is rejected");
        match &err {
            ConfigError::InvalidEnv { var, .. } => prop_assert_eq!(*var, spec.env),
            other => prop_assert!(
                false,
                "expected ConfigError::InvalidEnv naming {}, got {other:?}",
                spec.env
            ),
        }
        prop_assert!(
            err.to_string().contains(spec.env),
            "the error must name {}: {err}",
            spec.env
        );
    })
    .check();
}

#[tear_pbt::test]
fn p_cfg_2_deprecated_gpu_alias_loses() {
    property(
        r#gen::tuple((bool_case(), r#gen::bool())),
        |cx, ((primary_raw, primary), file_gpu)| {
            cx.collect(if primary {
                "primary true"
            } else {
                "primary false"
            });
            let alias_raw = if primary { "0" } else { "1" };
            let start = BaConfig {
                gpu: gpu_from(file_gpu),
                ..BaConfig::default()
            };

            // The canonical variable wins when both are set.
            let mut config = start.clone();
            config
                .apply_env_overrides_with(|name| match name {
                    "BAKU_GPU" => Some(primary_raw.to_string()),
                    "BA_INIT_GPU" => Some(alias_raw.to_string()),
                    _ => None,
                })
                .expect("two valid booleans are accepted");
            prop_assert_eq!(config.gpu, gpu_from(primary));

            // The deprecated alias still beats the file when the canonical variable is absent.
            let mut config = start.clone();
            config
                .apply_env_overrides_with(|name| {
                    (name == "BA_INIT_GPU").then(|| alias_raw.to_string())
                })
                .expect("the alias is accepted on its own");
            prop_assert_eq!(config.gpu, gpu_from(!primary));

            // A bad alias value names the alias.
            let mut config = start.clone();
            let err = config
                .apply_env_overrides_with(|name| {
                    (name == "BA_INIT_GPU").then(|| "sometimes".to_string())
                })
                .expect_err("a bad alias value is rejected");
            match &err {
                ConfigError::InvalidEnv { var, .. } => prop_assert_eq!(*var, "BA_INIT_GPU"),
                other => prop_assert!(false, "expected InvalidEnv for the alias, got {other:?}"),
            }

            // A bad canonical value is an error naming it, even with a valid alias beside it.
            let mut config = start.clone();
            let err = config
                .apply_env_overrides_with(|name| match name {
                    "BAKU_GPU" => Some("sometimes".to_string()),
                    "BA_INIT_GPU" => Some(alias_raw.to_string()),
                    _ => None,
                })
                .expect_err("a bad canonical value is rejected");
            match &err {
                ConfigError::InvalidEnv { var, .. } => prop_assert_eq!(*var, "BAKU_GPU"),
                other => prop_assert!(
                    false,
                    "expected InvalidEnv for the canonical, got {other:?}"
                ),
            }
        },
    )
    .check();
}
