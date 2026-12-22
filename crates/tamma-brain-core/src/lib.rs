//! Deterministic, allocation-light hot path and security primitives.
//!
//! Everything here is synchronous and in-memory except the write-behind audit
//! pipeline in [`store`], so a `start` or `next-step` decision completes in
//! well under a millisecond on commodity hardware.
#![forbid(unsafe_code)]

pub mod auth;
pub mod catalog;
pub mod cells;
pub mod compiler;
pub mod engine;
pub mod error;
pub mod flow_relay;
pub mod flow_store;
pub mod github;
pub mod limits;
pub mod pack;
pub mod requires;
pub mod run_events;
#[cfg(any(test, feature = "sample-packs"))]
pub mod sample;
pub mod semver;
pub mod stage_prompt;
pub mod store;
pub mod token;
pub mod util;
pub mod watermark;

pub use error::{CoreError, CoreResult};

/// Wall-clock milliseconds since the Unix epoch.
///
/// Not available on wasm32 (no system clock): every engine and auth call
/// takes the time as an argument, so the Worker passes `Date.now()` instead.
#[cfg(not(target_arch = "wasm32"))]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
