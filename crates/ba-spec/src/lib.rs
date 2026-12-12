//! Single source of truth for all Baku commands, schemas, docs, and validation.

pub mod deprecated;
pub mod describe;
pub mod detail;
pub mod guide;
pub mod job_options;
pub mod registry;
pub mod reset;
pub mod schema;
pub mod search;
pub mod specs;
pub mod validator;

pub use detail::{accepts_detail, detail_param, more_schema};
pub use registry::SpecRegistry;
pub use reset::ResetSpec;
pub use schema::{CommandExample, CommandPlane, CommandSpec};
pub use validator::{
    Invalid, accepted_params, check, coerce_params, edit_distance, fix_for, similar_params,
    validate_params,
};
