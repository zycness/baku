//! session.save writes what stock Blender's save writes: an image loaded for its pixels that
//! nothing uses, loaded twice (check_existing too), and a material nothing uses are left out; a
//! fake-user image is kept. The same steps run in ba (ba.session.save inside script.run and the
//! session.save command) and in stock Blender 5.3's Python (`~/opt/blender/blender -b`,
//! BA_STOCK_BLENDER overrides; skipped when stock Blender is missing); each file is reopened and
//! its images and materials listed with users and fake users. GPU-free.
#![cfg(feature = "script")]

mod support;

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::shared_engine;
use serde_json::{Value, json};
use std::process::Command;

/// The images and materials this test makes, as [name, users, use_fake_user], after a reopen.
const LIST_JS: &str = "const mine = (i) => /^(pixels|Kept|Orphan)/.test(i.name);
return [...D.images, ...D.materials].filter(mine).map((i) => [i.name, i.users, i.use_fake_user]);";

const STOCK_PY: &str = r#"
import bpy, json, sys
png, out = sys.argv[sys.argv.index("--") + 1:]
a = bpy.data.images.load(png)
b = bpy.data.images.load(png, check_existing=True)
c = bpy.data.images.load(png)
n = len(a.pixels)
kept = bpy.data.images.new("Kept", 2, 2)
kept.use_fake_user = True
bpy.data.materials.new("Orphan")
bpy.ops.wm.save_as_mainfile(filepath=out)
bpy.ops.wm.open_mainfile(filepath=out)
mine = lambda i: i.name.startswith(("pixels", "Kept", "Orphan"))
print("LISTING" + json.dumps([[i.name, i.users, i.use_fake_user] for i in [*bpy.data.images, *bpy.data.materials] if mine(i)]))
"#;

#[test]
fn session_save_writes_what_stock_blender_writes() {
    let dir = std::env::temp_dir().join(format!("ba_save_stock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let png = dir.join("pixels.png");
    image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 100, 50, 255]))
        .save(&png)
        .unwrap();

    let (png_in, dir_in) = (png.clone(), dir.clone());
    let listings = shared_engine(move |eng| {
        let (png, dir) = (png_in, dir_in);
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-save-matches-stock");
        let mut cfg = BaConfig::default();
        let mut ok = |cmd: &str, params: Value| {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
        };
        ok("session.reset", json!({}));
        let (in_script, by_command) = (dir.join("in_script.blend"), dir.join("by_command.blend"));
        ok(
            "script.run",
            json!({"code": "const a = D.images.load(params.png);
const b = D.images.load(params.png, {check_existing: true});
const c = D.images.load(params.png);
const n = a.pixels.length;
D.images.new('Kept', 2, 2).use_fake_user = true;
D.materials.new('Orphan');
await ba.session.save({path: params.out});
return n;", "params": {"png": png, "out": in_script}}),
        );
        ok("session.save", json!({"path": by_command}));
        [in_script, by_command].map(|file| {
            ok("session.open", json!({"path": file}));
            ok("script.run", json!({"code": LIST_JS}))["result"].clone()
        })
    });

    // Only the fake-user image is written, as Blender's save does.
    let want = json!([["Kept", 1, true]]);
    assert_eq!(listings[0], want, "ba.session.save in a script");
    assert_eq!(listings[1], want, "session.save");

    let Some(stock) = support::stock_blender() else {
        eprintln!("skipping the stock run: stock Blender not found (set BA_STOCK_BLENDER)");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    let out = Command::new(&stock)
        .args(["-b", "--factory-startup", "--python-expr", STOCK_PY, "--"])
        .arg(&png)
        .arg(dir.join("stock.blend"))
        .output()
        .expect("run stock blender");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("LISTING"))
        .unwrap_or_else(|| panic!("stock Blender printed no listing: {stdout}"));
    let stock_listing: Value = serde_json::from_str(line).unwrap();
    assert_eq!(stock_listing, want, "stock Blender 5.3");
    let _ = std::fs::remove_dir_all(&dir);
}
