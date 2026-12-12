//! Home expansion is one place: `HandlerRegistry::dispatch` expands a leading `~` of every
//! filesystem-path parameter (`PATH_PARAMS` in crates/ba-commands/src/lib.rs), so no handler
//! resolves a path of its own. The schema walk below fails when a spec adds a path parameter
//! that is not covered; the behavior test dispatches every covered parameter with `~/...`.
//!
//! GPU-free: `shared_engine(..)` and Cycles CPU renders at 8x8, one sample. Every file
//! goes into a short-lived probe directory under the home directory that the RAII guard deletes.

use ba_commands::handlers::config::{control, set_config_path_override};
use ba_commands::{CommandContext, HandlerRegistry, PATH_PARAMS, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::shared_engine;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

/// Strings that are not filesystem paths even though their name or description mentions one.
/// The schema walk accepts these and nothing else outside [`PATH_PARAMS`].
const NON_PATH: &[(&str, &str, &str)] = &[
    (
        "asset.catalog",
        "create",
        "asset catalog paths ('character/hero') inside the library, not filesystem paths",
    ),
    (
        "asset.export",
        "format",
        "an exchange format name picked from the file extension, not a path",
    ),
    (
        "render.frame",
        "file_format",
        "an image format name (PNG/JPEG/OPEN_EXR), not a file",
    ),
    (
        "scene.inspect",
        "name_prefix",
        "an object-name prefix, not a directory",
    ),
    (
        "schema.describe",
        "id",
        "an RNA struct/operator id, not a filesystem path",
    ),
    ("script.run", "code", "JavaScript source text, not a file"),
];

/// Words that make a parameter name a path parameter.
const PATH_TOKENS: &[&str] = &[
    "path", "paths", "dir", "dirs", "file", "files", "folder", "folders", "root", "audio", "mp4",
    "prefix",
];

fn looks_like_path(name: &str, schema: &Value) -> bool {
    let tokens: BTreeSet<&str> = name.split('_').collect();
    if name == "images" || PATH_TOKENS.iter().any(|token| tokens.contains(token)) {
        return true;
    }
    // A string whose description names a path is one too, whatever its name.
    let Some(description) = schema.get("description").and_then(Value::as_str) else {
        return false;
    };
    let description = description.to_ascii_lowercase();
    let mentions = ["path", "directory", "folder", "file"]
        .iter()
        .any(|word| description.contains(word));
    mentions && takes_strings(schema)
}

/// Whether a schema accepts a string (directly, as array items or through anyOf).
fn takes_strings(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) if kind == "string" => true,
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "string"),
        _ => schema
            .get("anyOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| branches.iter().any(takes_strings)),
    }
}

/// Every `(command, dotted parameter)` naming a filesystem path, nested objects walked
/// (config.set's `values` map) and array items left at their property.
fn path_params(specs: &SpecRegistry) -> Vec<(String, String)> {
    fn walk(cmd: &str, prefix: &str, schema: &Value, out: &mut Vec<(String, String)>) {
        let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
            return;
        };
        for (name, sub) in properties {
            let dotted = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            if looks_like_path(name, sub) {
                out.push((cmd.to_string(), dotted.clone()));
            }
            walk(cmd, &dotted, sub, out);
        }
    }
    let mut out = Vec::new();
    for spec in specs.all() {
        walk(&spec.name, "", &spec.params_schema, &mut out);
    }
    out.sort();
    out
}

/// The parameter's schema, following dotted names (`values`, then its properties).
fn param_schema<'a>(specs: &'a SpecRegistry, cmd: &str, dotted: &str) -> Option<&'a Value> {
    let spec = specs.get(cmd)?;
    let mut schema = &spec.params_schema;
    for part in dotted.split('.') {
        schema = schema.get("properties")?.get(part)?;
    }
    Some(schema)
}

#[test]
fn every_spec_path_parameter_is_in_the_single_expansion_list() {
    let specs = SpecRegistry::load_all();
    assert_eq!(specs.all().len(), 34, "the 34-command registry");
    let found = path_params(&specs);

    for (cmd, param) in &found {
        let covered = PATH_PARAMS.contains(&(cmd.as_str(), param.as_str()));
        let allowed = NON_PATH
            .iter()
            .any(|(non_cmd, non_param, _)| non_cmd == cmd && non_param == param);
        assert!(
            covered || allowed,
            "'{cmd}' parameter '{param}' names a filesystem path but is not in \
             ba_commands::PATH_PARAMS (or in this test's NON_PATH allowlist for \
             non-filesystem strings); add it to the one expansion list"
        );
    }
    // Nothing in the list is stale: each entry exists in the registry and is detected.
    for (cmd, param) in PATH_PARAMS {
        assert!(
            param_schema(&specs, cmd, param).is_some(),
            "PATH_PARAMS names {cmd} {param}, which no registered spec has"
        );
        assert!(
            found
                .iter()
                .any(|(found_cmd, found_param)| found_cmd == cmd && found_param == param),
            "PATH_PARAMS names {cmd} {param}, which the path-parameter walk did not detect"
        );
    }
    for (cmd, param, why) in NON_PATH {
        assert!(
            param_schema(&specs, cmd, param).is_some(),
            "NON_PATH names {cmd} {param} ({why}), which no registered spec has"
        );
    }
}

/// The home directory `~` expands against (HOME, or USERPROFILE on Windows), read the way
/// `ba_protocol::platform::expand_home` reads it.
fn home() -> PathBuf {
    ba_protocol::platform::home_dir().expect("a home directory")
}

/// A probe directory under `$HOME` for real files, deleted when dropped (also on panic);
/// it also owns the test config path so a config.set can never reach the user's config.
struct Probe {
    dir: PathBuf,
}

impl Probe {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = home().join(format!(".ba-tilde-probe-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("probe dir");
        let probe = Self { dir };
        set_config_path_override(Some(probe.abs("config.json")));
        probe
    }

    fn abs(&self, relative: &str) -> PathBuf {
        self.dir.join(relative)
    }

    /// The expanded path of `relative`, as handlers report it.
    fn home(&self, relative: &str) -> String {
        self.abs(relative).to_string_lossy().into_owned()
    }

    /// `~/<probe>/relative`: what a caller passes.
    fn tilde(&self, relative: &str) -> String {
        format!(
            "~/{}/{relative}",
            self.dir.file_name().unwrap().to_string_lossy()
        )
    }

    /// `~\<probe>\relative`: the Win32 spelling of [`tilde`](Self::tilde).
    #[cfg(windows)]
    fn tilde_backslash(&self, relative: &str) -> String {
        format!(
            "~\\{}\\{relative}",
            self.dir.file_name().unwrap().to_string_lossy()
        )
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        set_config_path_override(None);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The error alone (not the params, which keep the caller's raw tilde): what a handler
/// reported.
fn shown(cmd: &str, _params: &Value, error: &CommandError) -> String {
    format!("{cmd}: {error:?}")
}

/// `text` holds the expanded path and no raw `~/` is left.
fn assert_expanded(text: &str, expected: &str) {
    assert!(
        text.contains(expected),
        "expected the expanded path {expected} in: {text}"
    );
    assert!(!text.contains("~/"), "a raw ~/ was left in: {text}");
}

#[test]
fn dispatch_expands_home_for_every_path_parameter() {
    let specs = SpecRegistry::load_all();
    let handlers = HandlerRegistry::new();
    shared_engine(move |engine| {
        let probe = Probe::new();
        engine.file_reset(8, 8, 1, 24).expect("file_reset");
        let mut state = SessionState::new("ba-tilde-probe");
        let mut cfg = BaConfig::default();

        macro_rules! ok {
            ($cmd:expr, $params:expr) => {{
                let params = $params;
                handlers
                    .dispatch($cmd, &params, engine, &mut state, &mut cfg, &specs)
                    .unwrap_or_else(|error| panic!("{}", shown($cmd, &params, &error)))
            }};
        }
        macro_rules! failed {
            ($cmd:expr, $params:expr) => {{
                let params = $params;
                match handlers.dispatch($cmd, &params, engine, &mut state, &mut cfg, &specs) {
                    Ok(value) => panic!("{} {params} unexpectedly succeeded: {value}", $cmd),
                    Err(error) => shown($cmd, &params, &error),
                }
            }};
        }

        // session.save: a real write, reported and done at the expanded path.
        let saved = ok!("session.save", json!({"path": probe.tilde("saved.blend")}));
        assert_eq!(saved["path"], json!(probe.home("saved.blend")));
        assert!(probe.abs("saved.blend").is_file());

        // session.open: a missing file's error names the expanded path, never "~/"; the
        // saved file opens by its tilde path.
        let text = failed!(
            "session.open",
            json!({"path": probe.tilde("missing.blend")})
        );
        assert_expanded(&text, &probe.home("missing.blend"));
        let opened = ok!("session.open", json!({"path": probe.tilde("saved.blend")}));
        assert_eq!(opened["path"], json!(probe.home("saved.blend")));

        // asset.library / asset.load: the library check names the expanded path.
        for cmd in ["asset.library", "asset.load"] {
            let mut params = json!({"path": probe.tilde("missing.blend")});
            if cmd == "asset.load" {
                params["datablocks"] = json!({"objects": ["Missing"]});
            }
            let text = failed!(cmd, params);
            assert_expanded(&text, &probe.home("missing.blend"));
        }
        // asset.catalog: creates the cats file at the expanded path.
        fs::create_dir_all(probe.abs("lib")).unwrap();
        let catalog = ok!(
            "asset.catalog",
            json!({"path": probe.tilde("lib/characters.blend"), "create": ["character/hero"]})
        );
        assert_eq!(
            catalog["file"],
            json!(probe.home("lib/blender_assets.cats.txt"))
        );
        let text = failed!(
            "asset.catalog",
            json!({"path": probe.tilde("nodir/characters.blend"), "create": ["a/b"]})
        );
        assert_expanded(&text, &probe.home("nodir"));

        // asset.export: a real OBJ export at the expanded path.
        let made = ok!(
            "script.run",
            json!({"code": "const ob = D.objects.new('Cube', D.meshes.new('Cube')); C.scene.collection.objects.link(ob); return ob.name;"})
        );
        assert_eq!(made["result"], json!("Cube"));
        let camera = ok!(
            "script.run",
            json!({"code": "const cam = D.objects.new('Cam', D.cameras.new('Cam')); C.scene.collection.objects.link(cam); C.scene.camera = cam; return cam.name;"})
        );
        assert_eq!(camera["result"], json!("Cam"));
        let exported = ok!(
            "asset.export",
            json!({"path": probe.tilde("exports/hero.obj")})
        );
        assert_eq!(exported["path"], json!(probe.home("exports/hero.obj")));
        assert!(probe.abs("exports/hero.obj").is_file());

        // render.frame: a Cycles CPU still at the expanded path.
        let frame = ok!(
            "render.frame",
            json!({
                "engine": "CYCLES", "width": 8, "height": 8, "samples": 1, "frame": 1,
                "path": probe.tilde("frames/frame.png")
            })
        );
        assert_eq!(frame["path"], json!(probe.home("frames/frame.png")));
        assert!(probe.abs("frames/frame.png").is_file());

        // render.contact_sheet: `path` plus every `images` shape, no render at all.
        for n in [1, 2] {
            fs::copy(
                probe.abs("frames/frame.png"),
                probe.abs(&format!("frames/frame_000{n}.png")),
            )
            .unwrap();
        }
        let sheet = ok!(
            "render.contact_sheet",
            json!({"images": probe.tilde("frames"), "path": probe.tilde("sheet_dir.png"), "detail": true})
        );
        assert_eq!(sheet["path"], json!(probe.home("sheet_dir.png")));
        assert!(probe.abs("sheet_dir.png").is_file());
        // A glob string: the ~ is expanded before the pattern is split off.
        let sheet = ok!(
            "render.contact_sheet",
            json!({
                "images": probe.tilde("frames/frame_*.png"),
                "path": probe.tilde("sheet_glob.png"),
                "detail": true
            })
        );
        assert_eq!(sheet["path"], json!(probe.home("sheet_glob.png")));
        let files = [
            probe.tilde("frames/frame_0001.png"),
            probe.tilde("frames/frame_0002.png"),
        ];
        let sheet = ok!(
            "render.contact_sheet",
            json!({"images": files, "path": probe.tilde("sheet_files.png"), "detail": true})
        );
        assert_eq!(sheet["path"], json!(probe.home("sheet_files.png")));
        for tile in sheet["images"].as_array().expect("tile paths") {
            assert!(
                tile.as_str().unwrap().starts_with(&probe.home("frames")),
                "tile path not expanded: {tile}"
            );
        }
        let rows = [
            json!({"path": probe.tilde("frames/frame_0001.png"), "frame": 1}),
            json!({"path": probe.tilde("frames/frame_0002.png"), "frame": 2}),
        ];
        let sheet = ok!(
            "render.contact_sheet",
            json!({"images": rows, "path": probe.tilde("sheet_rows.png"), "detail": true})
        );
        assert_eq!(sheet["path"], json!(probe.home("sheet_rows.png")));

        // render.sequence: out_dir that is a file names the expanded path; a missing audio
        // file does; a one-frame Cycles CPU render writes frames and MP4 where asked.
        fs::write(probe.abs("blocked"), b"not a directory").unwrap();
        let text = failed!(
            "render.sequence",
            json!({"out_dir": probe.tilde("blocked"), "frame_start": 1, "frame_end": 1})
        );
        assert_expanded(&text, &probe.home("blocked"));
        let text = failed!(
            "render.sequence",
            json!({
                "out_dir": probe.tilde("seq"), "encode_mp4": probe.tilde("seq/out.mp4"),
                "audio": probe.tilde("missing.wav"), "frame_start": 1, "frame_end": 1
            })
        );
        assert_expanded(&text, &probe.home("missing.wav"));
        ok!(
            "script.run",
            json!({"code": "C.scene.render.engine = 'CYCLES'; return C.scene.render.engine;"})
        );
        let sequence = ok!(
            "render.sequence",
            json!({
                "out_dir": probe.tilde("seq"), "encode_mp4": probe.tilde("seq/out.mp4"),
                "frame_start": 1, "frame_end": 1, "width": 8, "height": 8, "samples": 1
            })
        );
        assert_eq!(sequence["out_dir"], json!(probe.home("seq")));
        assert_eq!(sequence["video_path"], json!(probe.home("seq/out.mp4")));
        assert!(probe.abs("seq/out.mp4").is_file());

        // script.run path / root / module_paths (and fs confinement is unchanged).
        fs::write(probe.abs("prog.js"), "return 42;").unwrap();
        let program = ok!("script.run", json!({"path": probe.tilde("prog.js")}));
        assert_eq!(program["result"], json!(42));
        fs::create_dir_all(probe.abs("root")).unwrap();
        fs::write(probe.abs("root/a.txt"), "hello").unwrap();
        fs::write(probe.abs("root/kit.js"), "export const x = 7;").unwrap();
        let read = ok!(
            "script.run",
            json!({"code": "return fs.read('a.txt');", "root": probe.tilde("root")})
        );
        assert_eq!(read["result"], json!("hello"));
        let imported = ok!(
            "script.run",
            json!({"code": "import { x } from 'kit.js'; return x;",
                   "module_paths": [probe.tilde("root")]})
        );
        assert_eq!(imported["result"], json!(7));
        // Still confined: no expansion and no escape from either base.
        let text = failed!(
            "script.run",
            json!({"code": "return fs.read('../a.txt');", "root": probe.tilde("root")})
        );
        assert!(text.contains("leaves the root"), "{text}");
        let text = failed!(
            "script.run",
            json!({"code": "return fs.read('/etc/hostname');", "root": probe.tilde("root")})
        );
        assert!(text.contains("outside the root"), "{text}");

        // D.libraries.load('~/...') expands because it runs through dispatch.
        let library = ok!(
            "script.run",
            json!({
                "code": "const lib = D.libraries.load(params.lib); return lib.path;",
                "params": {"lib": probe.tilde("saved.blend")}
            })
        );
        assert_eq!(library["result"], json!(probe.home("saved.blend")));

        // config.set: every path key, and "~" alone.
        // The live config keeps these module paths for later script.run calls.
        fs::create_dir_all(probe.abs("mods")).unwrap();
        let set = ok!(
            "config.set",
            json!({
                "cache_dir": probe.tilde("cache2"),
                "gpu_slot_prefix": probe.tilde("slots/gpu"),
                "script_module_paths": [probe.tilde("mods"), "/tmp"],
                "persist": false
            })
        );
        assert_eq!(set["config"]["cache_dir"], json!(probe.home("cache2")));
        assert_eq!(
            set["config"]["gpu_slot_prefix"],
            json!(probe.home("slots/gpu"))
        );
        assert_eq!(
            set["config"]["script_module_paths"],
            json!([probe.home("mods"), "/tmp"])
        );
        let set = ok!("config.set", json!({"cache_dir": "~", "persist": false}));
        assert_eq!(
            set["config"]["cache_dir"],
            json!(home().to_string_lossy().to_string())
        );
        // Windows spells a home path with backslashes too.
        #[cfg(windows)]
        {
            let set = ok!(
                "config.set",
                json!({"cache_dir": probe.tilde_backslash("win-cache"), "persist": false})
            );
            assert_eq!(set["config"]["cache_dir"], json!(probe.home("win-cache")));
        }

        // The daemon runs config.set on its control plane, not through dispatch: it expands too.
        {
            let names = handlers.names();
            let mut ctx = CommandContext {
                engine,
                state: &mut state,
                config: &mut cfg,
                registry: &specs,
                registered_commands: &names,
            };
            let params = json!({"cache_dir": probe.tilde("cache-control"), "persist": false});
            let admitted = handlers
                .admit("config.set", &params, &specs)
                .unwrap_or_else(|error| panic!("{}", shown("config.set(admit)", &params, &error)));
            let result = control(&admitted, &mut ctx)
                .expect("config.set is a control command")
                .unwrap_or_else(|error| {
                    panic!("{}", shown("config.set(control)", &params, &error))
                });
            assert_eq!(
                result["config"]["cache_dir"],
                json!(probe.home("cache-control"))
            );
        }

        // ~user/... and a ~ anywhere else stay as written.
        let set = ok!(
            "config.set",
            json!({"cache_dir": "~another-user/cache", "persist": false})
        );
        assert_eq!(
            set["config"]["cache_dir"],
            json!("~another-user/cache"),
            "~user/... must not expand"
        );
        let set = ok!(
            "config.set",
            json!({"cache_dir": "/tmp/~/cache", "persist": false})
        );
        assert_eq!(set["config"]["cache_dir"], json!("/tmp/~/cache"));
        let text = failed!("script.run", json!({"path": "~another-user/prog.js"}));
        assert!(text.contains("~another-user/prog.js"), "{text}");
    });
}

/// A leading `//` is the open .blend's directory, as Blender reads it: the same one
/// expansion point as `~`, so render.frame, asset.library and D.libraries.load all agree.
/// With no .blend open or saved there is nothing to resolve against, and the error says so.
#[test]
fn dispatch_resolves_blender_relative_paths_against_the_saved_file() {
    let specs = SpecRegistry::load_all();
    let handlers = HandlerRegistry::new();
    shared_engine(move |engine| {
        let probe = Probe::new();
        engine.file_reset(8, 8, 1, 24).expect("file_reset");
        let mut state = SessionState::new("ba-tilde-relative");
        let mut cfg = BaConfig::default();

        macro_rules! ok {
            ($cmd:expr, $params:expr) => {{
                let params = $params;
                handlers
                    .dispatch($cmd, &params, engine, &mut state, &mut cfg, &specs)
                    .unwrap_or_else(|error| panic!("{}", shown($cmd, &params, &error)))
            }};
        }
        macro_rules! failed {
            ($cmd:expr, $params:expr) => {{
                let params = $params;
                match handlers.dispatch($cmd, &params, engine, &mut state, &mut cfg, &specs) {
                    Ok(value) => panic!("{} {params} unexpectedly succeeded: {value}", $cmd),
                    Err(error) => shown($cmd, &params, &error),
                }
            }};
        }

        // An unsaved scene has no directory for //.
        let frame = json!({
            "engine": "CYCLES", "width": 8, "height": 8, "samples": 1, "frame": 1,
            "path": "//frames/frame.png"
        });
        let text = failed!("render.frame", frame.clone());
        assert!(
            text.contains("Cannot resolve Blender-relative path '//frames/frame.png'"),
            "{text}"
        );
        assert!(
            text.contains("no .blend file is open or saved yet"),
            "{text}"
        );

        // Save a scene, then // is beside it.
        ok!(
            "script.run",
            json!({"code": "const me = D.meshes.new('RelMe'); me.from_pydata([[-1,-1,0],[1,-1,0],[1,1,0],[-1,1,0]], [], [[0,1,2,3]]); const ob = D.objects.new('RelOb', me); C.scene.collection.objects.link(ob); const cam = D.objects.new('RelCam', D.cameras.new('RelCam')); C.scene.collection.objects.link(cam); cam.location = [0,0,4]; C.scene.camera = cam; return 1;"})
        );
        fs::create_dir_all(probe.abs("scene")).unwrap();
        let saved = ok!(
            "session.save",
            json!({"path": probe.tilde("scene/main.blend")})
        );
        assert_eq!(saved["path"], json!(probe.home("scene/main.blend")));

        let rendered = ok!("render.frame", frame);
        assert_eq!(
            rendered["path"],
            json!(probe.home("scene/frames/frame.png")),
            "// is the saved .blend's directory"
        );
        assert!(probe.abs("scene/frames/frame.png").is_file());

        // asset.library resolves // before the handler checks the file.
        let text = failed!("asset.library", json!({"path": "//lib/missing.blend"}));
        assert!(
            text.contains(&probe.home("scene/lib/missing.blend")),
            "the error names the resolved path: {text}"
        );
        assert!(!text.contains("//lib"), "no raw // is left: {text}");

        // A library beside the scene lists through //.
        let saved = ok!(
            "session.save",
            json!({"path": probe.tilde("scene/lib.blend")})
        );
        assert_eq!(saved["path"], json!(probe.home("scene/lib.blend")));
        ok!(
            "session.save",
            json!({"path": probe.tilde("scene/main.blend")})
        );
        let listed = ok!("asset.library", json!({"path": "//lib.blend"}));
        assert_eq!(
            listed["path"],
            json!(probe.home("scene/lib.blend")),
            "{listed}"
        );

        // D.libraries.load('//../...') walks up from the scene's directory, as Blender does.
        ok!(
            "script.run",
            json!({"code": "const me = D.meshes.new('PropMe'); me.from_pydata([[0,0,0],[1,0,0],[0,1,0]], [], [[0,1,2]]); const c = D.collections.new('Wardrobe'); C.scene.collection.children.link(c); c.objects.link(D.objects.new('Prop', me)); return 1;"})
        );
        ok!(
            "session.save",
            json!({"path": probe.tilde("wardrobe.blend")})
        );
        ok!(
            "session.save",
            json!({"path": probe.tilde("scene/main.blend")})
        );
        let loaded = ok!(
            "script.run",
            json!({"code": "const got = D.libraries.load('//../wardrobe.blend', {collections: ['Wardrobe'], link: true}); return [got.path, got.link, got.collections.map((c) => c.name)];"})
        );
        assert_eq!(
            loaded["result"][0],
            json!(probe.home("wardrobe.blend")),
            "the library path is resolved: {loaded}"
        );
        assert_eq!(loaded["result"][1], json!(true), "{loaded}");
        assert_eq!(loaded["result"][2], json!(["Wardrobe"]), "{loaded}");
    });
}
