//! Public wire contract for the Tamma Cloud Workflow Brain.
//!
//! The contract is versioned by module (`v1`). Breaking changes require a new
//! module; additive, optional fields may be added to an existing version.
//! Consumers:
//! - `Tam-ma/tamma-desktop` (Rust) depends on this crate directly.
//! - `Tam-ma/tamma` (TypeScript) pins the JSON Schemas exported to `schemas/v1/`.
#![forbid(unsafe_code)]

pub mod erasure_log;
pub mod github;
pub mod json_keys;
pub mod refusal;
pub mod repo_hygiene;
pub mod schema;
pub mod triage;
pub mod unread_fields;
pub mod v1;

pub use json_keys::{
    refuse_duplicate_keys, refuse_list, ERROR_DUPLICATE_KEY, ERROR_INVALID_JSON,
    ERROR_NOT_AN_OBJECT,
};
pub use refusal::*;
pub use unread_fields::unread_receipt_fields;
pub use v1::*;
