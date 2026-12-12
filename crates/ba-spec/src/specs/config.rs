use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

const CONFIG_KEYS: [&str; 16] = [
    "gpu",
    "default_engine",
    "cycles_device",
    "cache_dir",
    "default_timeout_ms",
    "idle_shutdown_secs",
    "log_level",
    "shader_cache_size",
    "gpu_slots",
    "gpu_min_free_mib",
    "gpu_slot_prefix",
    "gpu_slots_for_cpu_renders",
    "gpu_priority",
    "script_max_source_bytes",
    "script_module_paths",
    "tasks",
];

fn config_properties() -> Value {
    json!({
        "gpu": {
            "enum": ["auto", true, false],
            "default": "auto",
            "description": "Whether new daemons use Blender's GPU backend (Vulkan, Metal or OpenGL, whichever this Blender build uses on this platform). auto: enabled when the machine has a usable GPU device. false: GPU-free mode, Cycles on the CPU. Renders still queue for GPU slots. Env BAKU_GPU (auto, 1 or 0) wins; session.info gpu.reason reports which applied."
        },
        "default_engine": {
            "type": "string",
            "enum": ["BLENDER_EEVEE", "CYCLES", "BLENDER_WORKBENCH"],
            "description": "Engine used when a scene is reset or no explicit engine is given."
        },
        "cycles_device": {
            "type": "string",
            "enum": ["AUTO", "CPU", "CUDA", "OPTIX", "HIP", "METAL", "ONEAPI"],
            "default": "AUTO", "description": "Cycles compute device type, resolved at session start and reported as session.info gpu.cycles_device. AUTO picks the first backend with a usable device in the order OPTIX, CUDA, HIP, ONEAPI, METAL, then CPU. OPTIX/CUDA need NVIDIA, HIP AMD, ONEAPI Intel, METAL Apple silicon. Which device a render uses is scene.cycles.device."
        },
        "cache_dir": {
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Absolute path of the GPU shader and kernel cache shared by all daemons (NVIDIA's shader disk cache, Blender's SPIR-V and Vulkan pipeline caches, Cycles' OptiX and CUDA kernels): each daemon sets it as XDG_CACHE_HOME, which Blender honours on Linux. null: <runtime folder>/shader-cache."
        },
        "default_timeout_ms": {
            "type": "integer",
            "minimum": 1,
            "maximum": 86400000,
            "description": "Budget of a script.run that passes no timeout_ms: its own work, GPU admission waits left out; a run past it stops with TIMEOUT and is rolled back. Nothing else bounds a command; clients wait as long as the daemon works on it. Without persist, config.set applies it to this session's next script.run. Env BAKU_DEFAULT_TIMEOUT_MS."
        },
        "idle_shutdown_secs": {
            "type": "integer",
            "minimum": 0,
            "maximum": 604800,
            "description": "Time without requests before the daemon shuts itself down and releases VRAM. 0 disables idle shutdown."
        },
        "log_level": {
            "type": "string",
            "enum": ["error", "warn", "info", "debug", "trace"],
            "description": "Daemon log verbosity."
        },
        "shader_cache_size": {
            "type": "integer",
            "minimum": 0,
            "maximum": 68719476736u64,
            "default": 4294967296u64,
            "description": "Bound in bytes for everything in the shader cache (cache_dir). NVIDIA's driver gets half (__GL_SHADER_DISK_CACHE_SIZE, set by every daemon where an NVIDIA driver is present); a daemon starting or stopping drops Blender's least recently used SPIR-V entries until the whole cache fits. 0 keeps no shader cache."
        },
        "gpu_slots": {
            "type": "integer",
            "minimum": 0,
            "maximum": 64,
            "default": 2,
            "description": "Cap on concurrent GPU renders, machine-wide across every process with the same gpu_slot_prefix. A GPU session holds a slot only while a command renders; beyond the cap renders wait in one fair queue (first come first served within a gpu_priority; no deadline: until admitted or cancelled by job.cancel or the client disconnecting), report their place as gpu_queue, and get gpu_wait_ms. 0 turns admission off. Env BAKU_GPU_SLOTS."
        },
        "gpu_min_free_mib": {
            "type": "integer",
            "minimum": 0,
            "maximum": 1048576,
            "default": 0,
            "description": "VRAM headroom that holds after admission: a render is admitted only while the card's free VRAM (other programs' and idle daemons' use counts) minus what running renders still have reserved minus its own reservation stays at or above this (MiB). A render reserves its session's expected peak (the highest it reached, else 3000 MiB) minus what the session already holds; it waits in the queue, holding no slot. A render alone on the card needs only this much free. 0 = no check. Where VRAM cannot be measured (NVIDIA via NVML only) the check is skipped with a VRAM_UNKNOWN warning. Env BAKU_GPU_MIN_FREE_MIB."
        },
        "gpu_slot_prefix": {
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Lock file prefix of the GPU slots: slot n is an flock on '<prefix>-<n>.lock'. null = per-user default ~/.baku/gpu-slot (whatever BAKU_RUNTIME_DIR says). A shared path shares slots across users; a flock wrapper script's prefix with the same slot count counts both against one budget. Env BAKU_GPU_SLOT_PREFIX."
        },
        "gpu_slots_for_cpu_renders": {
            "type": "boolean",
            "default": false,
            "description": "Renders in GPU-free daemons (Cycles on the CPU) take GPU slots too. Env BAKU_GPU_SLOTS_FOR_CPU_RENDERS."
        },
        "tasks": {
            "type": "boolean",
            "default": true,
            "description": "Tasks shared by agents: ba task, put, wait, status (MCP tools too). false: none of them exists. Read at start. Env BAKU_TASKS."
        },
        "gpu_priority": {
            "type": "object",
            "additionalProperties": {"type": "integer", "minimum": -100, "maximum": 100},
            "default": {},
            "description": "GPU admission priority by session: an exact session name or a prefix ending in '*' (the longest match wins) to -100..100, default 0. A waiting render goes before every waiting render of lower priority; under constant higher-priority load a lower one waits. Persist it ({\"film-*\": 10}) so it covers every matching session, restarts included."
        },
        "script_max_source_bytes": {
            "type": "integer",
            "minimum": 1,
            "maximum": 1073741824,
            "default": 67108864,
            "description": "Cap on a script.run program's UTF-8 source and on each module file it imports. Env BAKU_SCRIPT_MAX_SOURCE_BYTES."
        },
        "script_module_paths": {
            "type": "array",
            "items": {"type": "string"},
            "default": [],
            "description": "Read-only directories script.run imports module files from (import './x.js' relative to the importing file, or 'kit/rig.js' under a path); files are only read, never outside these directories. script.run module_paths overrides them per call. Env BAKU_SCRIPT_MODULE_PATHS (';' on Windows, ':' on Unix)."
        }
    })
}

fn config_object() -> Value {
    let required: Vec<Value> = CONFIG_KEYS
        .iter()
        .map(|key| Value::String((*key).to_string()))
        .collect();
    json!({
        "type": "object",
        "description": "Effective daemon configuration: file values plus environment overrides.",
        "properties": config_properties(),
        "required": required,
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    let key_enum: Vec<Value> = CONFIG_KEYS
        .iter()
        .map(|key| Value::String((*key).to_string()))
        .collect();

    vec![
        CommandSpec {
            name: "config.get".into(),
            category: "config".into(),
            summary: "Returns the effective daemon configuration and the defaults. → session.info: session state.".into(),
            description: "Use config.set to change a value.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "config": config_object(),
                    "defaults": config_object()
                },
                "required": ["config", "defaults"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Read the effective config and defaults.".into() },
            ],
            mutating: false,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Control,
        },
        CommandSpec {
            name: "config.set".into(),
            category: "config".into(),
            summary: "Sets configuration: for this session only, or with persist in the config file every running and new daemon uses. → script.run: the scene's render settings.".into(),
            description: "Values are validated against documented types and ranges.\nOne config truth: every daemon re-reads the config file when it changes (before each command, while idle and while queued for the GPU), so persist reaches running daemons too. Without persist the keys apply to this session only and stay over later file changes until it ends.\ngpu and cache_dir are read when a daemon starts (they choose its GPU backend and cache environment).\ndefault_engine does not retarget the open scene's render engine.".into(),
            side_effects: "Live config of this session daemon; with persist the set keys in the user config file (e.g. ~/.config/baku/config.json), which every running daemon then reads; never scene data.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: {
                let mut props = match config_properties() {
                    Value::Object(map) => map,
                    _ => unreachable!(),
                };
                props.insert(
                    "persist".into(),
                    json!({"type": "boolean", "default": false, "description": "Merge the keys set here into the user config file, keeping its other keys: every running and new daemon on this machine uses them (keys a session set without persist stay its own)."}),
                );
                props.insert(
                    "apply_engine".into(),
                    json!({"type": "boolean", "default": true, "description": "Apply a cycles_device change to this session now; false stores the preference only. A GPU-free session only stores a GPU backend and keeps Cycles on the CPU."}),
                );
                json!({
                    "type": "object",
                    "properties": Value::Object(props),
                    "minProperties": 1,
                    "additionalProperties": false
                })
            },
            result_schema: json!({
                "type": "object",
                "properties": {
                    "updated": {"type": "array", "items": {"type": "string", "enum": key_enum.clone()}, "description": "Keys that were changed."},
                    "config": config_object()
                },
                "required": ["updated", "config"]
            }),
            examples: vec![
                CommandExample { params: json!({"log_level": "debug"}), note: "Verbose logs.".into() },
                CommandExample { params: json!({"default_timeout_ms": 1800000, "idle_shutdown_secs": 0}), note: "Allow 30-minute commands and keep the daemon alive.".into() },
            ],
            mutating: true,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
