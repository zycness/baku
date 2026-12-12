//! `session.reset`'s shared `ResetSpec`: the defaults its schema documents, and the
//! reply the daemon handler returns — also used for a pending reset with no daemon.

use ba_spec::{ResetSpec, SpecRegistry, validate_params};
use serde_json::json;

#[test]
fn defaults_are_the_documented_ones() {
    let registry = SpecRegistry::load_all();
    let spec = registry.get("session.reset").expect("session.reset spec");
    let properties = spec.params_schema["properties"]
        .as_object()
        .expect("params properties");
    let reset = ResetSpec::from_params(&json!({}));
    assert_eq!(
        reset.width as i64,
        properties["width"]["default"].as_i64().unwrap()
    );
    assert_eq!(
        reset.height as i64,
        properties["height"]["default"].as_i64().unwrap()
    );
    assert_eq!(
        reset.samples as i64,
        properties["samples"]["default"].as_i64().unwrap()
    );
    assert_eq!(
        reset.fps as i64,
        properties["fps"]["default"].as_i64().unwrap()
    );
    assert_eq!(
        reset.clear_snapshots,
        properties["clear_snapshots"]["default"].as_bool().unwrap()
    );
}

#[test]
fn params_are_taken_as_given() {
    let reset = ResetSpec::from_params(&json!({
        "width": 640, "height": 360, "samples": 4, "fps": 25, "clear_snapshots": true
    }));
    assert_eq!(
        reset,
        ResetSpec {
            width: 640,
            height: 360,
            samples: 4,
            fps: 25,
            clear_snapshots: true,
        }
    );
    // Params are validated before this is called; anything else reads as the defaults.
    assert_eq!(ResetSpec::from_params(&json!(null)), ResetSpec::default());
}

#[test]
fn result_is_the_daemon_reply() {
    let registry = SpecRegistry::load_all();
    let spec = registry.get("session.reset").expect("session.reset spec");
    let reset = ResetSpec::from_params(&json!({
        "width": 320, "height": 180, "samples": 1, "fps": 12
    }));
    let result = reset.result();
    assert_eq!(
        result,
        json!({
            "object_count": 0,
            "engine": "BLENDER_EEVEE",
            "resolution": [320, 180, 100],
            "fps": 12
        })
    );
    let errors = validate_params(&result, &spec.result_schema);
    assert!(errors.is_empty(), "{errors:?}");
}
