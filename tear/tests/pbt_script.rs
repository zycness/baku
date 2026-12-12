//! P-SCR: script layer confinement, module resolution and safety invariants.
//!
//! - **P-SCR-1**: `script_modules::Loader` loads every regular file inside any configured root
//!   and refuses every specifier reaching outside all roots (symlinks pointing out, `..` escapes,
//!   prefix-colliding sibling dirs, absolute paths) as well as any file when no roots are
//!   configured.
//! - **P-SCR-3**: `script_fs::Roots` confines `read`, `write`, `list` and `exists` to `root`
//!   (rw) and `modules` (ro): escapes (`..`, absolute paths, NUL bytes, prefix-colliding siblings,
//!   symlinks pointing outside, symlinks into read-only module dirs, dangling symlinks) never
//!   read or touch files outside `root`.
//! - **P-SCR-4**: `script_modules::Loader` preserves dotted module stems (`./a.v2` -> `a.v2.js`,
//!   never `a.js`) and refuses lexical escapes even when the target does not exist.

use ba_commands::handlers::script_fs::Roots as FsRoots;
use ba_commands::handlers::script_modules::{Loader, Roots};
use psychoscript_std::modules::{LoadedModule, ModuleLoader};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tear_pbt::prelude::*;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nonce = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ba-tear-pbt-scr-{tag}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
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

fn seg_gen() -> Gen<&'static str> {
    r#gen::constant_from(vec!["alpha", "mod.v2", "sub_1", "a-b"])
}

#[tear_pbt::test]
fn p_scr_1_import_confine_enforces_roots() {
    let dir = TempDir::new("confine");
    let root = dir.path().join("mods");
    let sibling = dir.path().join("mods-evil");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&sibling).unwrap();

    let outside_file = sibling.join("secret.js");
    fs::write(&outside_file, "export const s = 1;\n").unwrap();

    #[cfg(unix)]
    let escape_link = root.join("link_out.js");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_file, &escape_link).unwrap();

    let roots = Roots::new(std::slice::from_ref(&root)).unwrap();
    let loader = Loader::new(&roots, None, Vec::new());
    let unrooted = Loader::new(&Roots::default(), None, Vec::new());
    let id_of = |loaded: Result<Option<LoadedModule>, String>| match loaded {
        Ok(Some(LoadedModule::Source { id, .. } | LoadedModule::Compiled { id, .. })) => Ok(id),
        other => Err(format!("{other:?}")),
    };

    property(r#gen::tuple((seg_gen(), seg_gen())), |_cx, (sub, stem)| {
        let inside_dir = root.join(sub);
        fs::create_dir_all(&inside_dir).unwrap();
        let inside_file = inside_dir.join(format!("{stem}.js"));
        fs::write(&inside_file, "export const ok = true;\n").unwrap();

        for spec in [format!("./{sub}/{stem}.js"), format!("{sub}/{stem}.js")] {
            let got = id_of(loader.load(None, &spec));
            prop_assert!(
                got == Ok(format!("{sub}/{stem}.js")),
                "P-SCR-1: inside file {spec:?} refused: {got:?}"
            );
            prop_assert!(
                unrooted.load(None, &spec).ok().flatten().is_none(),
                "P-SCR-1: no roots loaded {spec:?}"
            );
        }

        let sibling_file = sibling.join(format!("{stem}.js"));
        fs::write(&sibling_file, "export const no = 1;\n").unwrap();
        let mut escapes = vec![
            format!("../mods-evil/{stem}.js"),
            format!("./{sub}/../../mods-evil/{stem}.js"),
            sibling_file.to_string_lossy().into_owned(),
            inside_file.to_string_lossy().into_owned(),
        ];
        if cfg!(unix) {
            escapes.push("./link_out.js".to_string());
        }
        for spec in &escapes {
            prop_assert!(
                loader.load(None, spec).is_err(),
                "P-SCR-1: escape accepted {spec:?}"
            );
            prop_assert!(
                unrooted.load(None, spec).is_err(),
                "P-SCR-1: no roots accepted {spec:?}"
            );
        }
    })
    .check();
}

#[tear_pbt::test]
fn p_scr_3_fs_confinement_blocks_all_escapes_and_module_writes() {
    let dir = TempDir::new("fs-confine");
    let root = dir.path().join("root");
    let sibling = dir.path().join("root-evil");
    let mods = dir.path().join("mods");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::create_dir_all(&mods).unwrap();

    let outside = sibling.join("secret.txt");
    fs::write(&outside, "SECRET").unwrap();
    let mod_file = mods.join("lib.txt");
    fs::write(&mod_file, "MODULE_RO").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, root.join("sym_out.txt")).unwrap();
        std::os::unix::fs::symlink(&sibling, root.join("sym_dir")).unwrap();
        std::os::unix::fs::symlink(&mod_file, root.join("sym_mod.txt")).unwrap();
        std::os::unix::fs::symlink(sibling.join("dangling.txt"), root.join("sym_dangling.txt"))
            .unwrap();
    }

    let fs_roots = FsRoots {
        root: Some(fs::canonicalize(&root).unwrap()),
        modules: vec![fs::canonicalize(&mods).unwrap()],
        max_bytes: 1024 * 1024,
    };

    property(
        r#gen::tuple((seg_gen(), seg_gen(), r#gen::alphanumeric().max_len(32))),
        |_cx, (sub, stem, payload)| {
            // Valid write/read/exists/list inside root round-trips cleanly.
            let rel = format!("{sub}/{stem}.txt");
            let written = fs_roots.write(&rel, &payload);
            prop_assert!(written.is_ok(), "P-SCR-3: valid write failed: {written:?}");
            prop_assert!(fs_roots.exists(&rel).unwrap());
            prop_assert_eq!(fs_roots.read(&rel).unwrap(), payload);

            // Module files are readable, never writable.
            prop_assert_eq!(fs_roots.read("lib.txt").unwrap(), "MODULE_RO");
            prop_assert!(
                fs_roots.write("../mods/lib.txt", "overwrite").is_err(),
                "P-SCR-3: wrote into module path"
            );
            prop_assert_eq!(fs::read_to_string(&mod_file).unwrap(), "MODULE_RO");

            // Escapes via '..', absolute paths, prefix-colliding sibling, NUL bytes are refused.
            let escapes = [
                format!("../root-evil/{stem}.txt"),
                format!("{sub}/../../root-evil/secret.txt"),
                outside.to_string_lossy().into_owned(),
                format!("{stem}\0bad.txt"),
            ];
            for bad in &escapes {
                prop_assert!(
                    fs_roots.read(bad).is_err(),
                    "P-SCR-3: read escape succeeded for {bad:?}"
                );
                prop_assert!(
                    fs_roots.write(bad, "pwn").is_err(),
                    "P-SCR-3: write escape succeeded for {bad:?}"
                );
            }

            #[cfg(unix)]
            {
                for sym in ["sym_out.txt", "sym_dir/secret.txt", "sym_mod.txt"] {
                    prop_assert!(
                        fs_roots.read(sym).is_err() || sym == "sym_mod.txt",
                        "P-SCR-3: symlink escape read succeeded for {sym:?}"
                    );
                    prop_assert!(
                        fs_roots.write(sym, "pwn").is_err(),
                        "P-SCR-3: symlink escape write succeeded for {sym:?}"
                    );
                }
                // Writing to a dangling symlink must never create the outside target.
                let _ = fs_roots.write("sym_dangling.txt", "safe");
                prop_assert!(
                    !sibling.join("dangling.txt").exists(),
                    "P-SCR-3: dangling symlink write created outside file"
                );
                // Recreate dangling symlink if atomic rename replaced it inside root.
                let _ = fs::remove_file(root.join("sym_dangling.txt"));
                let _ = std::os::unix::fs::symlink(
                    sibling.join("dangling.txt"),
                    root.join("sym_dangling.txt"),
                );
            }
            prop_assert_eq!(fs::read_to_string(&outside).unwrap(), "SECRET");
        },
    )
    .check();
}

#[tear_pbt::test]
fn p_scr_4_dotted_module_resolution_and_lexical_escape() {
    let dir = TempDir::new("mod-dotted");
    let root = dir.path().join("mods");
    fs::create_dir_all(&root).unwrap();
    let roots = Roots::new(std::slice::from_ref(&root)).unwrap();
    let loader = Loader::new(&roots, None, Vec::new());

    property(
        r#gen::tuple((
            r#gen::constant_from(vec!["foo", "kit", "mesh", "rig"]),
            r#gen::constant_from(vec!["v1", "v2", "min", "2026"]),
        )),
        |_cx, (base, suffix)| {
            let plain = root.join(format!("{base}.js"));
            let dotted = root.join(format!("{base}.{suffix}.js"));
            fs::write(&plain, "export const v = 'plain';\n").unwrap();
            fs::write(&dotted, "export const v = 'dotted';\n").unwrap();

            let loaded = loader.load(None, &format!("./{base}.{suffix}"));
            let id = match &loaded {
                Ok(Some(LoadedModule::Source { id, .. } | LoadedModule::Compiled { id, .. })) => {
                    id.clone()
                }
                other => format!("{other:?}"),
            };
            prop_assert!(
                id == format!("{base}.{suffix}.js"),
                "P-SCR-4: ./{base}.{suffix} resolved wrongly: {id}"
            );

            // Lexical escape out of root must be refused even when target doesn't exist.
            let esc = loader.load(None, &format!("../../outside_{base}_{suffix}"));
            prop_assert!(esc.is_err(), "P-SCR-4: escape import accepted");
            prop_assert!(
                esc.err()
                    .unwrap_or_default()
                    .contains("outside the module paths"),
                "P-SCR-4: escape error did not report refusal"
            );
        },
    )
    .check();
}
