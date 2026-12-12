//! A frame write the OS refuses fails the call, naming the file and the OS error, and leaves no
//! empty or truncated file behind. The refusal is a file size limit (RLIMIT_FSIZE, with SIGXFSZ
//! ignored), which the kernel enforces on every write like a full disk: 0 bytes leaves empty files,
//! 300 truncated ones, deterministically. Before, a PNG sequence written through OpenImageIO
//! reported success, and Blender logged "Saved", for every one of them. Cycles on the CPU, on the
//! shared engine. Unix only: the limit and its "File too large" error are the POSIX ones; Windows
//! has no RLIMIT_FSIZE and refuses a write with its own error instead.
#![cfg(all(unix, feature = "script"))]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::shared_engine;
use serde_json::{Value, json};
use std::path::Path;

const SCENE: &str = r#"const sc = C.scene;
sc.render.engine = "CYCLES"; sc.cycles.samples = 1; sc.cycles.device = "CPU";
const me = D.meshes.new("Plane");
me.from_pydata([[-3, -3, 0], [3, -3, 0], [3, 3, 0], [-3, 3, 0]], [], [[0, 1, 2, 3]]);
const ob = D.objects.new("Plane", me); sc.collection.objects.link(ob);
const cam = D.objects.new("Cam", D.cameras.new("Cam")); sc.collection.objects.link(cam);
cam.location = [0, 0, 4]; sc.camera = cam;
return 0;"#;

/// Runs `f` with this process's files limited to `bytes`, then puts the limit back.
fn with_file_size_limit<R>(bytes: u64, f: impl FnOnce() -> R) -> R {
    let mut old = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain libc calls on this process's own limits and signal disposition.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        libc::getrlimit(libc::RLIMIT_FSIZE, &mut old);
        let limited = libc::rlimit {
            rlim_cur: bytes,
            rlim_max: old.rlim_max,
        };
        libc::setrlimit(libc::RLIMIT_FSIZE, &limited);
    }
    let result = f();
    // SAFETY: as above.
    unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &old) };
    result
}

fn files(dir: &Path) -> Vec<(String, u64)> {
    let mut found: Vec<(String, u64)> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| {
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        e.metadata().map(|m| m.len()).unwrap_or(0),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

fn refused(result: Result<Value, CommandError>, path: &Path, what: &str) {
    let error = result.expect_err(&format!("{what}: a refused write must fail the call"));
    let message = format!("{} {}", error.message, error.fix_hint.unwrap_or_default());
    assert!(
        message.contains(&*path.to_string_lossy()),
        "{what}: names the file: {message}"
    );
    assert!(
        message.contains("File too large"),
        "{what}: names the OS error: {message}"
    );
}

#[test]
fn a_refused_frame_write_fails_the_call_and_leaves_no_file() {
    shared_engine(|eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-frame-write-refused");
        let mut cfg = BaConfig {
            gpu: ba_protocol::GpuMode::Off,
            cycles_device: "CPU".into(),
            ..BaConfig::default()
        };
        let mut call = |cmd: &str, params: Value| {
            handlers.dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
        };
        call("session.reset", json!({"width": 32, "height": 18})).unwrap();
        call("script.run", json!({"code": SCENE})).unwrap();
        let root = std::env::temp_dir().join(format!("ba_frame_refused_{}", std::process::id()));
        for limit in [0u64, 300] {
            let dir = root.join(format!("limit_{limit}"));
            std::fs::create_dir_all(&dir).unwrap();
            let (sequence, jpeg, png) = with_file_size_limit(limit, || {
                (
                    call(
                        "render.sequence",
                        json!({"frame_start": 1, "frame_end": 3, "out_dir": dir.to_string_lossy(), "device": "CPU"}),
                    ),
                    call(
                        "render.frame",
                        json!({"file_format": "JPEG", "path": dir.join("still.jpg").to_string_lossy(), "device": "CPU"}),
                    ),
                    call(
                        "render.frame",
                        json!({"path": dir.join("still.png").to_string_lossy(), "device": "CPU"}),
                    ),
                )
            });
            // A PNG sequence written through OpenImageIO.
            refused(
                sequence,
                &dir.join("frame_0001.png"),
                &format!("render.sequence, {limit} bytes"),
            );
            // A JPEG written by Blender.
            refused(
                jpeg,
                &dir.join("still.jpg"),
                &format!("render.frame JPEG, {limit} bytes"),
            );
            // A PNG written by ba.
            refused(
                png,
                &dir.join("still.png"),
                &format!("render.frame PNG, {limit} bytes"),
            );
            assert_eq!(
                files(&dir),
                vec![],
                "nothing left as if written at {limit} bytes"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    });
}
