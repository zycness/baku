//! A script that writes a `bpy.app` member pins the worker.
//!
//! `bpy.app`'s writable members are process globals (`G.debug`, `G.debug_value`, `G.f`), not scene
//! data, so a reopen from a checkpoint would lose them without a trace. `eligibility::check` must
//! therefore refuse to park a worker whose script wrote one, and must keep allowing a read and a
//! refused write.
//!
//! This runs in its own test binary on purpose: the pin is process-wide, so it would otherwise
//! apply to every other case that shares the engine in the same binary.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState, eligibility};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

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
        self.ok("script.run", json!({ "code": code }))["result"].clone()
    }
}

/// One ordered case: the pin only ever turns on, so the read and the refused write are checked
/// while the worker is still parkable, before the write that must pin it.
#[test]
fn a_bpy_app_write_pins_the_worker() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "teartest-parking-app");
        eligibility::check().expect("a fresh scene is parkable");

        assert_eq!(
            s.run("return typeof bpy.app.version_string;"),
            json!("string")
        );
        eligibility::check().expect("reading bpy.app is parkable");

        let refused = s.call(
            "script.run",
            json!({ "code": "bpy.app.version_string = '9.9';" }),
        );
        assert!(
            refused.is_err(),
            "writing a read-only bpy.app member must fail, got {refused:?}"
        );
        eligibility::check().expect("a refused bpy.app write is parkable");

        assert_eq!(
            s.run("bpy.app.debug_value = 7; return bpy.app.debug_value;"),
            json!(7)
        );
        let reason = eligibility::check().expect_err("a bpy.app write must pin the worker");
        assert!(reason.contains("bpy.app"), "{reason}");
    });
}
