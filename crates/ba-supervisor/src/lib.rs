//! Session supervision, persistent registry, file locks, GPU slots and shared
//! shader cache for Baku (owned by RS-14).
//!
//! Typical CLI flow:
//!
//!   let manager = SessionManager::new(None, BaConfig::load(...));
//!   let pong = manager.call("default", "session.ping", json!({}))?;
//!   let status = manager.status("default")?;
//!   manager.stop("default")?;
//!
//! Crash recovery is automatic in call(): a broken socket respawns the daemon,
//! restores the last snapshot passed to remember_snapshot (or discovered from
//! snapshot.save results), and retries once with _recovered/_recovery metadata.
//!
//! Every daemon is spawned with the same shared shader cache (cache::ShaderCache), which is the
//! single biggest render win: the cold 44.5 s 1080p shader compile becomes 1.55 s.

pub mod boot;
pub mod cache;
pub mod durable;
pub mod error;
pub mod gpu_slot;
pub mod liveness;
pub mod logical;
pub mod parking;
pub mod paths;
pub mod process;
pub mod receipt;
pub mod residency;
pub mod session;
pub mod tasks;
pub mod vram;

/// Re-exported so integration tests and embedders can speak the wire protocol
/// without adding ba-protocol as a direct dependency.
pub use ba_protocol;
/// Re-exported for the same reason (test helpers build JSON statuses).
pub use serde_json;

pub use cache::{CacheBucket, CacheStats, ShaderCache};
pub use error::{Result, SupervisorError};
pub use liveness::{
    Holder, LifeLock, Liveness, OwnedDir, Signalled, dir_owned, life_lock_path, probe,
    remove_unowned_dir, signal, wait_gone,
};
pub use paths::{
    MAX_SOCKET_PATH_BYTES, SESSION_ID_MAX_LEN, check_socket_path, default_gpu_slot_prefix,
    gpu_slot_prefix, resolve_runtime_root, runtime_fs_network, socket_path_for,
    validate_session_id,
};
pub use process::FileLock;
pub use residency::{PARK_WAIT, Permit};
pub use session::{
    DEFAULT_SESSION, DaemonLauncher, ExitRule, ExitWait, SessionClient, SessionManager,
    SessionRecord, SessionState, SessionStatus, StopOutcome, not_exited,
};
pub use vram::{GpuMemory, GpuMemoryBackend, MIN_WORKER_VRAM_MIB, VRAM_HEADROOM_MIB};
