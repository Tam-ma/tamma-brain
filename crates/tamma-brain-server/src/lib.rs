//! HTTP surface of the Tamma Cloud Workflow Brain.
//!
//! The server is horizontally stateless: run state travels in encrypted run
//! tokens, so any replica can answer any request. Shared-nothing in-memory
//! structures (replay cache, idempotency, rate limits) are per-replica
//! accelerators behind pluggable traits.
#![forbid(unsafe_code)]

pub mod admin;
pub mod backend;
pub mod blocks;
pub mod client_version;
pub mod config;
pub mod error;
pub mod extract;
pub mod github;
pub mod metrics;
pub mod outgoing;
pub mod replay;
pub mod routes;
pub mod state;

pub use routes::build_router;
pub use state::{AppState, BrainSettings};
