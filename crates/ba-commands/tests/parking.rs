//! Parking round-trips a real CPU-only scene through `checkpoint::save`/`restore`.
//!
//! An unsaved new scene (zero-user datablocks, frame and dirty flag) comes back exactly; a saved
//! base with a packed image at a relative path keeps both the path and the payload; a dirty image
//! is refused and the live session keeps editing. The committed copy is byte-identical to the
//! engine's exact save of the same unchanged scene, and a restore is compared with the
//! deterministic semantic digest (`blend_digest`), never with saved pointer addresses; a copy or
//! metadata that changed after the park is refused. GPU-free, on the shared engine. No render,
//! no GPU.
#![cfg(feature = "script")]

use ba_commands::blend_digest::digest_blend_ids;
use ba_commands::{HandlerRegistry, SessionState, checkpoint};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine, name: &str) -> Self {
        let mut session = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(name),
            cfg: BaConfig::default(),
        };
        session.ok("session.reset", json!({}));
        std::fs::create_dir_all(&session.state.scratch_dir).unwrap();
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

    fn run(&mut self, code: &str) -> Value {
        self.ok("script.run", json!({"code": code}))["result"].clone()
    }

    fn info(&mut self) -> Value {
        self.ok("session.info", json!({"digest": true}))
    }

    fn save(&mut self, dir: &Path) -> Result<Value, String> {
        checkpoint::save(dir, self.eng, &mut self.state)
    }

    fn restore(&mut self, dir: &Path, meta: &Value) -> Result<(), String> {
        checkpoint::restore(dir, meta, self.eng, &mut self.state)
    }

    /// The exact save of the live scene, kept in memory and never written.
    fn exact_bytes(&self) -> Vec<u8> {
        self.eng
            .file_save_exact_bytes(self.state.scratch_dir.join("parking-exact.blend"))
            .expect("exact save")
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ba-parking-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn epoch(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn scene_file(meta: &Value) -> PathBuf {
    let name = meta["scene_file"]
        .as_str()
        .expect("the manifest names its scene file");
    PathBuf::from(name)
}

fn ids(bytes: &[u8]) -> std::collections::BTreeMap<(String, String), u64> {
    digest_blend_ids(bytes).expect("the exact copy digests")
}

fn key(code: &str, name: &str) -> (String, String) {
    (code.to_string(), name.to_string())
}

#[test]
fn an_unsaved_scene_round_trips_and_keeps_editing() {
    shared_engine(|eng| {
        let root = temp_dir("unsaved");
        let mut s = Session::new(eng, "teartest-parking-unsaved");
        s.run(
            "bpy.ops.mesh.primitive_cube_add();\n\
             const box = C.active_object; box.name = 'Box'; box.location = [1, 2, 3];\n\
             const cam = D.objects.new('Cam', D.cameras.new('Cam'));\n\
             C.scene.collection.objects.link(cam);\n\
             C.scene.frame_current = 7;\n\
             D.meshes.new('Orphan');\n\
             return D.objects.length;",
        );
        let before = s.info();
        assert_eq!(before["filepath"], json!(""), "a new scene has no file");
        assert_eq!(before["dirty"], json!(true));
        assert_eq!(before["digest"]["scene"].as_str().unwrap().len(), 16);
        let before_digest = before["digest"].clone();
        let count = s.state.command_count;

        let epoch = epoch(&root, "epoch-1");
        let meta = s
            .save(&epoch)
            .unwrap_or_else(|e| panic!("checkpoint save: {e}"));
        assert_eq!(meta["format"], json!(1));
        assert_eq!(meta["file"], json!(""), "an unsaved scene has no base file");
        assert_eq!(meta["dirty"], json!(true));
        assert_eq!(meta["digest"]["scene"], before_digest["scene"]);
        assert_eq!(meta["digest"]["cameras"], before_digest["cameras"]);
        assert_eq!(s.state.command_count, count, "a park is not a command");

        let raw = std::fs::read(epoch.join(scene_file(&meta))).unwrap();
        assert_eq!(raw.len() as u64, meta["bytes"].as_u64().unwrap());
        let saved_ids = ids(&raw);
        assert!(saved_ids.contains_key(&key("OB", "Box")));
        assert!(
            saved_ids.contains_key(&key("ME", "Orphan")),
            "the exact writer keeps a zero-user datablock"
        );
        // The committed copy is the exact save of the same unchanged scene, byte for byte.
        assert_eq!(raw, s.exact_bytes(), "the checkpoint copy is not exact");
        assert_eq!(saved_ids, ids(&s.exact_bytes()));

        s.run("D.objects.get('Box').location = [9, 9, 9]; return 1;");
        let edited = s.info();
        assert_ne!(edited["digest"]["scene"], before_digest["scene"]);
        assert_eq!(edited["dirty"], json!(true));

        s.restore(&epoch, &meta)
            .unwrap_or_else(|e| panic!("checkpoint restore: {e}"));
        assert_eq!(
            s.state.command_count, count,
            "the command count is restored"
        );
        let after = s.info();
        assert_eq!(after["filepath"], json!(""));
        assert_eq!(after["dirty"], json!(true));
        assert_eq!(after["digest"], before_digest, "the scene digest changed");
        // Reopening writes new addresses: compare meaning, not pointer bytes.
        assert_eq!(
            ids(&s.exact_bytes()),
            saved_ids,
            "the restored datablocks are not the checkpoint's"
        );

        let probe = s.run(
            "return {location: Array.from(D.objects.get('Box').location),\n\
                    orphan: !!D.meshes.get('Orphan'), frame: C.scene.frame_current,\n\
                    filepath: D.filepath};",
        );
        let location: Vec<f64> = probe["location"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        assert_eq!(location, vec![1.0, 2.0, 3.0]);
        assert_eq!(probe["orphan"], json!(true));
        assert_eq!(probe["frame"].as_i64(), Some(7));
        assert_eq!(probe["filepath"], json!(""));

        // The restored session still edits, and the next park sees the new scene.
        s.run("D.objects.get('Box').location = [4, 5, 6]; D.meshes.new('Later'); return 1;");
        let later = s.info();
        assert_ne!(later["digest"]["scene"], before_digest["scene"]);
        assert_eq!(later["dirty"], json!(true));
        let _ = std::fs::remove_dir_all(&root);
    });
}

#[test]
fn a_saved_base_with_a_relative_packed_image_round_trips() {
    shared_engine(|eng| {
        let root = temp_dir("packed");
        let mut s = Session::new(eng, "teartest-parking-packed");
        let tex_dir = root.join("tex");
        std::fs::create_dir_all(&tex_dir).unwrap();
        let png = tex_dir.join("pixels.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([200, 100, 50, 255]))
            .save(&png)
            .unwrap();
        let png_bytes = std::fs::read(&png).unwrap();
        let base = root.join("film").join("shot04.blend");

        let built = s.run(&format!(
            "bpy.ops.mesh.primitive_cube_add();\n\
             const box = C.active_object; box.name = 'Box'; box.location = [1, 2, 3];\n\
             const tex = D.images.load({png:?}); tex.name = 'Packed';\n\
             tex.pack();\n\
             tex.filepath = '//textures/pixels.png';\n\
             const mat = D.materials.new('Packed'); mat.use_nodes = true;\n\
             const node = mat.node_tree.nodes.new('ShaderNodeTexImage'); node.image = tex;\n\
             box.data.materials.append(mat);\n\
             C.scene.frame_current = 12;\n\
             return {{path: tex.filepath, packed: tex.packed_file ? tex.packed_file.size : 0,\n\
                      dirty: tex.is_dirty}};"
        ));
        assert_eq!(built["path"], json!("//textures/pixels.png"));
        assert_eq!(built["dirty"], json!(false));
        assert_eq!(built["packed"].as_u64(), Some(png_bytes.len() as u64));

        s.ok("session.save", json!({"path": base}));
        let saved = s.run(
            "return {path: D.images.get('Packed').filepath, filepath: D.filepath,\n\
                    packed: D.images.get('Packed').packed_file.size};",
        );
        assert_eq!(saved["path"], json!("//textures/pixels.png"));
        assert_eq!(saved["filepath"], json!(base.to_string_lossy()));
        assert_eq!(saved["packed"].as_u64(), Some(png_bytes.len() as u64));
        let base_bytes = std::fs::read(&base).unwrap();
        let before = s.info();
        assert_eq!(before["filepath"], json!(base.to_string_lossy()));
        assert_eq!(before["dirty"], json!(false));
        let before_digest = before["digest"].clone();

        let epoch = epoch(&root, "epoch-1");
        let meta = s
            .save(&epoch)
            .unwrap_or_else(|e| panic!("checkpoint save: {e}"));
        assert_eq!(meta["file"], json!(base.to_string_lossy()));
        assert_eq!(meta["dirty"], json!(false));
        assert_eq!(meta["digest"]["scene"], before_digest["scene"]);
        assert_eq!(
            std::fs::read(&base).unwrap(),
            base_bytes,
            "a park must not overwrite the source .blend"
        );

        let raw = std::fs::read(epoch.join(scene_file(&meta))).unwrap();
        assert_eq!(raw, s.exact_bytes(), "the checkpoint copy is not exact");
        let saved_ids = ids(&raw);
        assert!(
            saved_ids.contains_key(&key("IM", "Packed")),
            "the packed image is in the exact copy"
        );

        s.run("D.objects.get('Box').location = [4, 5, 6]; C.scene.frame_current = 3; return 1;");
        assert_ne!(s.info()["digest"]["scene"], before_digest["scene"]);

        s.restore(&epoch, &meta)
            .unwrap_or_else(|e| panic!("checkpoint restore: {e}"));
        let after = s.info();
        assert_eq!(after["filepath"], json!(base.to_string_lossy()));
        assert_eq!(after["dirty"], json!(false));
        assert_eq!(after["digest"], before_digest, "the scene digest changed");
        let probe = s.run(
            "const tex = D.images.get('Packed');\n\
             return {path: tex.filepath, packed: tex.packed_file ? tex.packed_file.size : 0,\n\
                     dirty: tex.is_dirty, filepath: D.filepath};",
        );
        assert_eq!(probe["path"], json!("//textures/pixels.png"));
        assert_eq!(probe["packed"].as_u64(), Some(png_bytes.len() as u64));
        assert_eq!(probe["dirty"], json!(false));
        assert_eq!(probe["filepath"], json!(base.to_string_lossy()));
        assert_eq!(
            ids(&s.exact_bytes()),
            saved_ids,
            "the restored packed image payload is not the checkpoint's"
        );
        assert_eq!(
            std::fs::read(&base).unwrap(),
            base_bytes,
            "a restore must not rewrite the base .blend"
        );

        // The restored session edits and can save a new copy.
        s.run("D.objects.get('Box').location = [-1, -2, -3]; return 1;");
        assert_ne!(s.info()["digest"]["scene"], before_digest["scene"]);
        let copy = root.join("film").join("after.blend");
        let out = s.ok("session.save", json!({"path": copy, "copy": true}));
        assert!(out["bytes"].as_u64().unwrap() > 0);
        let _ = std::fs::remove_dir_all(&root);
    });
}

#[test]
fn a_dirty_image_is_refused_and_the_session_keeps_editing() {
    shared_engine(|eng| {
        let root = temp_dir("dirty");
        let mut s = Session::new(eng, "teartest-parking-dirty");
        let png = root.join("paint.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([42, 22, 66, 255]))
            .save(&png)
            .unwrap();
        s.run(&format!("bpy.ops.mesh.primitive_cube_add(); C.active_object.name='Box'; const img=D.images.load({png:?}); img.name='Painted'; img.pack();
             img.pixels.foreach_set(new Float32Array(64).map((_, i) => ((i * 37) % 256) / 255)); return 1;"));
        let before = s.info();
        let probe = s.run(
            "const img = D.images.get('Painted');\n\
             return {packed: img.packed_file ? img.packed_file.size : 0, dirty: img.is_dirty};",
        );
        assert_eq!(probe["dirty"], json!(true), "the painted image is dirty");
        assert!(probe["packed"].as_u64().unwrap() > 0, "it was packed");

        let epoch = epoch(&root, "epoch-1");
        let err = s
            .save(&epoch)
            .expect_err("a dirty image cannot be parked losslessly");
        assert!(err.contains("Painted"), "{err}");
        assert!(err.contains("unsaved pixels"), "{err}");
        assert!(
            !epoch.join("scene.blend").exists(),
            "a refused park commits no scene"
        );
        assert_eq!(
            std::fs::read_dir(&epoch).unwrap().count(),
            0,
            "the staging file is removed"
        );

        // The refusal changed nothing: edits still land and the image keeps its pixels.
        s.run("D.objects.get('Box').location = [2, 4, 6]; return 1;");
        let edited = s.info();
        assert_ne!(edited["digest"]["scene"], before["digest"]["scene"]);
        assert_eq!(edited["dirty"], json!(true));
        let after = s.run(
            "const img = D.images.get('Painted');\n\
             return {packed: img.packed_file ? img.packed_file.size : 0, dirty: img.is_dirty};",
        );
        assert_eq!(after, probe);
        let _ = std::fs::remove_dir_all(&root);
    });
}

#[test]
fn restore_verifies_the_recorded_copy_before_and_after_the_load() {
    shared_engine(|eng| {
        let root = temp_dir("verify");
        let mut s = Session::new(eng, "teartest-parking-verify");
        s.run(
            "bpy.ops.mesh.primitive_cube_add();\n\
             C.active_object.name = 'Box'; C.scene.frame_current = 9; return 1;",
        );
        let id = "verify";
        ba_supervisor::parking::commit(&root, id, &BaConfig::default(), true, |dir| {
            let meta = s.save(dir)?;
            std::fs::write(dir.join("state.json"), meta.to_string()).map_err(|e| e.to_string())?;
            Ok(json!({"dirty":true}))
        })
        .unwrap();
        let (epoch, meta) = ba_supervisor::parking::document(&root, id)
            .unwrap()
            .unwrap();
        assert!(meta.get("config").is_none() && meta.get("source").is_none());
        let scene = epoch.join(scene_file(&meta));
        let original = std::fs::read(&scene).unwrap();
        let mut grown = original.clone();
        grown.push(0);
        let mut changed = original.clone();
        changed[original.len() / 2] ^= 1;
        for damaged in [grown, changed] {
            std::fs::write(&scene, damaged).unwrap();
            let err = ba_supervisor::parking::document(&root, id).unwrap_err();
            assert!(err.contains("integrity check"), "{err}");
        }

        // The unchanged copy still restores, and the loaded scene matches the recorded digest.
        std::fs::write(&scene, &original).unwrap();
        let (verified, meta) = ba_supervisor::parking::document(&root, id)
            .unwrap()
            .unwrap();
        s.restore(&verified, &meta).unwrap();
        assert_eq!(s.info()["digest"]["scene"], meta["digest"]["scene"]);
        let _ = std::fs::remove_dir_all(&root);
    });
}

#[test]
fn a_restored_scene_must_match_the_recorded_digest() {
    shared_engine(|eng| {
        let root = temp_dir("digest");
        let mut s = Session::new(eng, "teartest-parking-digest");
        s.run(
            "bpy.ops.mesh.primitive_cube_add();\n\
             const cam = D.objects.new('Cam', D.cameras.new('Cam'));\n\
             C.scene.collection.objects.link(cam); return 1;",
        );
        let epoch = epoch(&root, "epoch-1");
        let meta = s
            .save(&epoch)
            .unwrap_or_else(|e| panic!("checkpoint save: {e}"));
        let mut bad = meta.clone();
        bad["digest"]["scene"] = json!("0000000000000000");
        let err = s
            .restore(&epoch, &bad)
            .expect_err("a recorded digest that does not match the copy fails the restore");
        assert!(err.contains("digest"), "{err}");
        let mut bad = meta;
        bad.as_object_mut().unwrap().remove("digest");
        let err = s
            .restore(&epoch, &bad)
            .expect_err("a manifest without a digest cannot be verified");
        assert!(err.contains("digest"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    });
}

#[test]
fn a_packed_linked_object_survives_without_its_source_library() {
    shared_engine(|eng| {
        let root = temp_dir("linked");
        let mut s = Session::new(eng, "teartest-park-linked");
        let library = root.join("library.blend");
        s.run("bpy.ops.mesh.primitive_cube_add(); C.active_object.name='Hero';return 1;");
        s.ok("session.save", json!({"path":library}));
        s.ok("session.reset", json!({}));
        s.run(&format!(
            r#"
            const linked=D.libraries.load({library:?},{{objects:['Hero'],link:true}});
            C.scene.collection.objects.link(linked.objects[0]);
            return D.libraries.length;
        "#
        ));
        assert!(
            s.save(&epoch(&root, "external"))
                .unwrap_err()
                .contains("linked")
        );
        s.ok("session.save", json!({"path":root.join("shot.blend")}));
        let packed=s.run("bpy.ops.file.make_paths_relative(); bpy.ops.file.pack_libraries(); return D.libraries[0].packed_file.size;");
        assert!(packed.as_u64().unwrap() > 0);
        let dir = epoch(&root, "packed");
        let meta = s.save(&dir).unwrap();
        s.ok("session.reset", json!({}));
        std::fs::remove_file(library).unwrap();
        s.restore(&dir, &meta).unwrap();
        assert_eq!(
            s.run("return D.objects.get('Hero').library.packed_file.size;"),
            packed
        );
        std::fs::remove_dir_all(root).unwrap();
    });
}
