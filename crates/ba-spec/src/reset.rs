//! `session.reset`'s parameters and reply, shared by the daemon handler and the
//! pending-reset path so both describe the same clean scene.
//!
//! [`ResetSpec::from_params`] takes parameters that already passed the command's
//! schema, so present keys have the documented type; absent keys take the
//! documented default. [`ResetSpec::result`] is the reply of a reset that
//! succeeded, for a caller that has no daemon to ask.

use serde_json::{Value, json};

/// Render engine id of a factory-settings scene.
pub const RESET_ENGINE: &str = "BLENDER_EEVEE";

/// Render resolution percentage of a factory-settings scene.
const RESET_PERCENTAGE: i32 = 100;

/// One `session.reset`, with the documented defaults applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetSpec {
    /// Render width in pixels.
    pub width: i32,
    /// Render height in pixels.
    pub height: i32,
    /// EEVEE `taa_render_samples`.
    pub samples: i32,
    /// Scene frame rate.
    pub fps: i32,
    /// Also delete this session's snapshots.
    pub clear_snapshots: bool,
}

impl Default for ResetSpec {
    /// The defaults `session.reset` documents in its params schema.
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            samples: 16,
            fps: 24,
            clear_snapshots: false,
        }
    }
}

impl ResetSpec {
    /// Read validated, coerced `session.reset` params.
    pub fn from_params(params: &Value) -> Self {
        let defaults = Self::default();
        let int = |key: &str, default: i32| {
            params
                .get(key)
                .and_then(Value::as_i64)
                .map_or(default, |n| n as i32)
        };
        Self {
            width: int("width", defaults.width),
            height: int("height", defaults.height),
            samples: int("samples", defaults.samples),
            fps: int("fps", defaults.fps),
            clear_snapshots: params
                .get("clear_snapshots")
                .and_then(Value::as_bool)
                .unwrap_or(defaults.clear_snapshots),
        }
    }

    /// The daemon's reply for a successful reset.
    pub fn result(&self) -> Value {
        json!({
            "object_count": 0,
            "engine": RESET_ENGINE,
            "resolution": [self.width, self.height, RESET_PERCENTAGE],
            "fps": self.fps,
        })
    }
}
