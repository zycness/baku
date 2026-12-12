//! script.run's script layer: confined text files (fs), the digest a run returns (what changed,
//! problems with fixes, files) and failures that say where and what to do next.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut session = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("teartest-script-fs"),
            cfg: BaConfig::default(),
        };
        session.ok("session.reset", json!({}));
        session
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ba-script-fs-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

fn leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect()
}

/// Links out of the root: a directory link and a file link. Windows needs Developer Mode or an
/// administrator for a symlink, so it reports whether it could make them (and removes a partial
/// pair) instead of failing the test.
fn make_links(outside: &Path, root: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("secret-link.txt"))
            .unwrap();
        true
    }
    #[cfg(not(unix))]
    {
        let dir_link = std::os::windows::fs::symlink_dir(outside, root.join("link")).is_ok();
        let file_link = std::os::windows::fs::symlink_file(
            outside.join("secret.txt"),
            root.join("secret-link.txt"),
        )
        .is_ok();
        if !(dir_link && file_link) {
            let _ = std::fs::remove_dir(root.join("link"));
            let _ = std::fs::remove_file(root.join("secret-link.txt"));
        }
        dir_link && file_link
    }
}

#[test]
fn fs_reads_writes_and_lists_text_inside_the_roots_only() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let base = temp_dir("roots");
        let (root, kit, outside) = (base.join("prod"), base.join("kit"), base.join("outside"));
        for dir in [&root, &kit.join("lib"), &outside] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(root.join("spec.json"), r#"{"shots": 3}"#).unwrap();
        fs::write(kit.join("lib/card.md"), "# card\n").unwrap();
        fs::write(outside.join("secret.txt"), "no").unwrap();
        fs::write(root.join("blob.bin"), [0xff, 0xfe, 0x00]).unwrap();
        let links = make_links(&outside, &root);
        let run = |s: &mut Session<'_>, code: &str| {
            s.call(
                "script.run",
                json!({"code": code, "root": root, "module_paths": [kit]}),
            )
        };

        // Read the spec, write a report (parents created), list, read a module path's file.
        let out = run(
            &mut s,
            "const spec = JSON.parse(fs.read('spec.json'));
const path = fs.write('out/report.json', JSON.stringify({shots: spec.shots, ok: true}));
return {path, back: JSON.parse(fs.read('out/report.json')), list: fs.list(), out: fs.list('out'),
  card: fs.read('lib/card.md'), has: [fs.exists('spec.json'), fs.exists('nope.txt'), fs.exists('lib/card.md')]};",
        )
        .unwrap();
        let report = root.join("out/report.json");
        assert_eq!(out["result"]["path"], json!(report), "{out}");
        assert_eq!(
            out["result"]["back"],
            json!({"shots": 3, "ok": true}),
            "{out}"
        );
        let mut listed = vec!["blob.bin", "out/", "spec.json"];
        if links {
            listed.extend(["link/", "secret-link.txt"]);
        }
        listed.sort();
        assert_eq!(out["result"]["list"], json!(listed), "{out}");
        assert_eq!(out["result"]["out"], json!(["report.json"]), "{out}");
        assert_eq!(out["result"]["card"], json!("# card\n"), "{out}");
        assert_eq!(out["result"]["has"], json!([true, false, true]), "{out}");
        assert_eq!(
            out["files"],
            json!([report]),
            "written files are listed: {out}"
        );

        // Overwriting is atomic: the new text replaces the old, no temporary file stays.
        run(&mut s, "fs.write('out/report.json', 'second');").unwrap();
        assert_eq!(fs::read_to_string(&report).unwrap(), "second");
        assert!(leftovers(&root.join("out")).is_empty());
        let err = run(&mut s, "fs.write('out', 'x');").unwrap_err();
        assert!(err.message.contains("is a directory"), "{err:?}");
        assert!(leftovers(&root).is_empty());

        // Writes go under root only: a module path's file is never written.
        run(&mut s, "fs.write('lib/card.md', 'mine');").unwrap();
        assert_eq!(
            fs::read_to_string(kit.join("lib/card.md")).unwrap(),
            "# card\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("lib/card.md")).unwrap(),
            "mine"
        );

        // An absolute path inside a base names the same file as the relative path under it,
        // so a path a command returned can be passed straight back.
        let out = run(
            &mut s,
            &format!(
                "return {{read: fs.read({:?}), card: fs.read({:?}), has: fs.exists({:?}),
  list: fs.list({:?}), wrote: fs.write({:?}, 'absolute')}};",
                root.join("spec.json"),
                kit.join("lib/card.md"),
                root.join("spec.json"),
                root.join("out"),
                root.join("out/abs.json"),
            ),
        )
        .unwrap();
        assert_eq!(out["result"]["read"], json!(r#"{"shots": 3}"#), "{out}");
        assert_eq!(out["result"]["card"], json!("# card\n"), "{out}");
        assert_eq!(out["result"]["has"], json!(true), "{out}");
        assert_eq!(out["result"]["list"], json!(["report.json"]), "{out}");
        assert_eq!(
            out["result"]["wrote"],
            json!(root.join("out/abs.json")),
            "{out}"
        );
        assert_eq!(
            fs::read_to_string(root.join("out/abs.json")).unwrap(),
            "absolute"
        );
        // Writes stay under the root: a module path's file is read-only by any form of path, and
        // the refusal names the root fs writes under.
        let refused = run(
            &mut s,
            &format!(
                "try {{ fs.write({:?}, 'x') }} catch (e) {{ return e.message }}",
                kit.join("lib/card.md")
            ),
        )
        .unwrap();
        assert!(
            refused["result"]
                .as_str()
                .unwrap()
                .contains(&*root.to_string_lossy()),
            "{refused}"
        );
        assert_eq!(
            fs::read_to_string(kit.join("lib/card.md")).unwrap(),
            "# card\n"
        );

        // Refused: a path outside the bases (the refusal names the root), '..' above the root,
        // symlinks leading out, non-text.
        let root_text = root.to_string_lossy().into_owned();
        let mut refused_cases: Vec<(String, String)> = vec![
            ("fs.read('/etc/hostname')".into(), root_text.clone()),
            (
                format!("fs.read({:?})", outside.join("secret.txt")),
                root_text.clone(),
            ),
            (
                "fs.read('../outside/secret.txt')".into(),
                "leaves the root".into(),
            ),
            (
                "fs.write('a/../../outside/x.txt', 'x')".into(),
                "leaves the root".into(),
            ),
            ("fs.read('blob.bin')".into(), "not UTF-8".into()),
            ("fs.write('x.txt', 42)".into(), "text is a string".into()),
        ];
        if links {
            refused_cases.extend([
                (
                    "fs.read('link/secret.txt')".into(),
                    "outside the root".into(),
                ),
                (
                    "fs.write('link/new.txt', 'x')".into(),
                    "outside the root".into(),
                ),
                (
                    "fs.read('secret-link.txt')".into(),
                    "outside the root".into(),
                ),
                ("fs.list('link')".into(), "outside the root".into()),
            ]);
        }
        #[cfg(windows)]
        refused_cases.extend([
            ("fs.write('NUL', 'x')".into(), "device".into()),
            (
                "fs.write('notes.txt:stream', 'x')".into(),
                "alternate data stream".into(),
            ),
            (
                "fs.write('C:outside.txt', 'x')".into(),
                "leaves the root".into(),
            ),
        ]);
        for (code, needle) in &refused_cases {
            let err = run(
                &mut s,
                &format!(
                    "try {{ {code}; return 'allowed' }} catch (e) {{ return [e.code, e.message] }}"
                ),
            )
            .unwrap();
            assert_eq!(err["result"][0], json!("VALIDATION_ERROR"), "{code}: {err}");
            assert!(
                err["result"][1].as_str().unwrap().contains(needle),
                "{code}: {err}"
            );
        }
        assert!(!outside.join("new.txt").exists() && !outside.join("x.txt").exists());
        let missing = run(
            &mut s,
            "try { fs.read('nope.txt') } catch (e) { return e.code }",
        )
        .unwrap();
        assert_eq!(missing["result"], json!("NOT_FOUND"), "{missing}");

        // Without root nothing is writable; module paths stay readable.
        let out = s
            .call(
                "script.run",
                json!({"code": "const card = fs.read('lib/card.md');\ntry { fs.write('x.txt', 'x') } catch (e) { return [card, e.message] }", "module_paths": [kit]}),
            )
            .unwrap();
        assert_eq!(out["result"][0], json!("# card\n"), "{out}");
        assert!(
            out["result"][1].as_str().unwrap().contains("no root"),
            "{out}"
        );
        let err = s
            .call("script.run", json!({"code": "1", "root": "relative/dir"}))
            .unwrap_err();
        assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");

        // The cap on a file is config.script_max_source_bytes.
        s.cfg.script_max_source_bytes = 200;
        let err = run(
            &mut s,
            "try { fs.write('big.txt', 'x'.repeat(300)) } catch (e) { return e.message }",
        )
        .unwrap();
        assert!(
            err["result"]
                .as_str()
                .unwrap()
                .contains("script_max_source_bytes"),
            "{err}"
        );
        assert!(!root.join("big.txt").exists());
        let _ = fs::remove_dir_all(&base);
    });
}

/// A .blend under the root is a file like any other: fs.list and fs.exists see it, while
/// fs.read and fs.write stay text-only and the read error says so and names session.open.
#[test]
fn fs_sees_a_blend_by_name_and_reads_text_only() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("blend");
        fs::create_dir_all(root.join("shots")).unwrap();
        let blend = root.join("shots/hero.blend");
        s.ok("session.save", json!({"path": blend}));
        assert!(fs::metadata(&blend).unwrap().len() > 0);
        let run = |s: &mut Session<'_>, code: &str| {
            s.call("script.run", json!({"code": code, "root": root}))
        };

        let out = run(
            &mut s,
            "const o = {list: fs.list('shots'), has: fs.exists('shots/hero.blend'),
  missing: fs.exists('shots/nope.blend'), stat: fs.stat('shots/hero.blend'),
  dir: fs.stat('shots')};
try { fs.read('shots/hero.blend') } catch (e) { o.read = [e.code, e.message] }
try { fs.stat('shots/nope.blend') } catch (e) { o.stat_missing = e.code }
o.wrote = fs.write('shots/notes.blend', 'a name is just a name');
return o;",
        )
        .unwrap();
        let result = &out["result"];
        assert_eq!(result["list"], json!(["hero.blend"]), "{out}");
        assert_eq!(result["has"], json!(true), "{out}");
        assert_eq!(result["missing"], json!(false), "{out}");
        assert_eq!(result["read"][0], json!("VALIDATION_ERROR"), "{out}");
        let message = result["read"][1].as_str().unwrap_or_default();
        assert!(message.contains("is not UTF-8 text"), "{message}");
        assert!(message.contains("text files only"), "{message}");
        assert!(message.contains("session.open"), "{message}");
        assert_eq!(
            result["wrote"],
            json!(root.join("shots/notes.blend")),
            "{out}"
        );
        assert_eq!(
            fs::read_to_string(root.join("shots/notes.blend")).unwrap(),
            "a name is just a name"
        );

        // fs.stat says what a file is without reading it.
        let stat = &result["stat"];
        assert_eq!(stat["path"], json!(blend), "{out}");
        assert_eq!(stat["kind"], "file", "{out}");
        assert_eq!(
            stat["bytes"].as_u64(),
            Some(fs::metadata(&blend).unwrap().len()),
            "{out}"
        );
        assert!(stat["modified_at"].as_f64().unwrap_or(0.0) > 0.0, "{out}");
        assert_eq!(result["dir"]["kind"], "dir", "{out}");
        assert_eq!(result["dir"]["bytes"], Value::Null, "{out}");
        assert_eq!(result["stat_missing"], json!("NOT_FOUND"), "{out}");
        let _ = fs::remove_dir_all(&root);
    });
}

#[test]
fn a_member_fs_does_not_have_throws_at_the_access_naming_fs_methods() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("members");
        let run = |s: &mut Session<'_>, code: &str| {
            s.call("script.run", json!({"code": code, "root": root}))
        };

        // The read itself throws a TypeError, before any call: fs, require('fs') and the
        // default import are one object.
        let out = run(
            &mut s,
            "import fsd from 'fs';
const seen = [];
for (const get of [() => fs.appendFileSync, () => require('fs').appendFile, () => fsd.promises]) {
  try { get(); seen.push('read'); } catch (e) { seen.push([e instanceof TypeError, e.message]); }
}
return seen;",
        )
        .unwrap();
        let seen = out["result"].as_array().unwrap();
        for (entry, member) in seen
            .iter()
            .zip(["appendFileSync", "appendFile", "promises"])
        {
            assert_eq!(entry[0], json!(true), "{out}");
            let message = entry[1].as_str().unwrap_or_default();
            assert!(message.contains(member), "{message}");
            for method in ["read", "write", "list", "exists", "stat"] {
                assert!(message.contains(method), "{message}");
            }
        }

        // Uncaught, it fails the run at the access.
        let err = run(&mut s, "fs.appendFileSync('log.txt', 'x');").unwrap_err();
        assert!(err.message.contains("appendFileSync"), "{err:?}");
        assert!(!err.message.contains("is not a function"), "{err:?}");

        // fs's own methods work through every way to reach them, and fs stays a plain value.
        let out = run(
            &mut s,
            "import fsd, { write } from 'fs';
import * as ns from 'fs';
write('a.txt', 'A');
return [fs.read('a.txt'), fsd.read('a.txt'), require('fs').exists('a.txt'), ns.read('a.txt'),
  (await import('fs')).list(), Object.keys(fs), 'read' in fs, JSON.stringify(fs), (await Promise.resolve(fs)) === fs];",
        )
        .unwrap();
        assert_eq!(
            out["result"],
            json!([
                "A",
                "A",
                true,
                "A",
                ["a.txt"],
                ["read", "write", "list", "exists", "stat"],
                true,
                "{}",
                true
            ]),
            "{out}"
        );
        let _ = fs::remove_dir_all(&root);
    });
}
#[test]
fn a_run_returns_what_changed_and_the_problems_with_fixes() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        s.ok(
            "script.run",
            json!({"code": "C.scene.collection.objects.link(D.objects.new('Before', null));"}),
        );

        // A read-only run has nothing to report.
        let out = s.ok(
            "script.run",
            json!({"code": "return (await ba.scene.inspect({})).objects.length"}),
        );
        assert!(
            out.get("changed").is_none() && out.get("problems").is_none(),
            "{out}"
        );

        // A run that adds objects (one with a zero scale) says so, with the problem's fix.
        let out = s.ok(
            "script.run",
            json!({"code": "for (const name of ['A', 'B']) {\n  const me = D.meshes.new(name + 'Me');\n  me.from_pydata([[-1, -1, -1], [1, -1, -1], [1, 1, -1], [-1, 1, -1],\n                  [-1, -1, 1], [1, -1, 1], [1, 1, 1], [-1, 1, 1]], [],\n                 [[0, 1, 2, 3], [4, 7, 6, 5], [0, 4, 5, 1], [1, 5, 6, 2],\n                  [2, 6, 7, 3], [3, 7, 4, 0]]);\n  C.scene.collection.objects.link(D.objects.new(name, me));\n}\nD.objects['A'].scale = [0, 1, 1];\nD.objects['Before'].location = [1, 0, 0];\nreturn 'built'"}),
        );
        let objects = &out["changed"]["objects"];
        assert_eq!(objects["added"], json!(2), "{out}");
        assert_eq!(objects["added_names"], json!(["A", "B"]), "{out}");
        assert_eq!(objects["changed_names"], json!(["Before"]), "{out}");
        let problems = &out["problems"];
        // Only notes here (zero scale, no material), so they lead.
        assert_eq!(problems["errors"], json!(0), "{out}");
        assert!(problems["info"].as_u64().unwrap() >= 1, "{out}");
        let zero = problems["top"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["code"] == "zero_scale")
            .unwrap_or_else(|| panic!("zero_scale in {out}"));
        assert_eq!(zero["object"], json!("A"), "{out}");
        assert!(
            zero["message"].as_str().unwrap().contains("hide_render"),
            "{out}"
        );
        println!("digest: {}", out);
    });
}

/// A write fs refuses says where fs writes: the root it was given (a relative path resolves under
/// it), or that none was given.
#[test]
fn a_refused_write_names_the_root() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("refused-root");
        let elsewhere = temp_dir("refused-elsewhere");
        let code = format!("fs.write({:?}, 'x');", elsewhere.join("h.js"));
        let err = s
            .call("script.run", json!({"code": code, "root": root}))
            .unwrap_err();
        assert!(
            err.message.contains(&root.to_string_lossy().into_owned()),
            "{err:?}"
        );
        assert!(!elsewhere.join("h.js").exists());
        let err = s.call("script.run", json!({"code": code})).unwrap_err();
        assert!(err.message.contains("no root"), "{err:?}");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&elsewhere);
    });
}

/// Reaching for an append (fs.append, fs.appendFileSync) gets the read-modify-write that does
/// it, and that line works as written, on a new file and an existing one.
#[test]
fn an_append_member_names_the_working_idiom() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("append");
        let mut idioms = Vec::new();
        for member in ["append", "appendFileSync"] {
            let code =
                format!("try {{ fs.{member}; return null; }} catch (e) {{ return e.message; }}");
            let out = s
                .call("script.run", json!({"code": code, "root": root}))
                .unwrap();
            let message = out["result"]
                .as_str()
                .unwrap_or_else(|| panic!("{out}"))
                .to_string();
            let idiom = message
                .split("append: ")
                .nth(1)
                .unwrap_or_else(|| panic!("no append idiom: {message}"))
                .to_string();
            idioms.push(idiom);
        }
        assert_eq!(idioms[0], idioms[1]);
        let code = format!(
            "const p = 'rounds.jsonl';\nlet text = 'a\\n';\n{0};\ntext = 'b\\n';\n{0};\nreturn fs.read(p);",
            idioms[0]
        );
        let out = s
            .call("script.run", json!({"code": code, "root": root}))
            .unwrap();
        assert_eq!(out["result"], json!("a\nb\n"), "{out}");
        let _ = fs::remove_dir_all(&root);
    });
}
