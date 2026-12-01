//! Tamma AI Lite on Cloudflare.
//!
//! * The front Worker (`fetch`) verifies the seat bearer and forwards the
//!   request to that seat's Durable Object (`SeatObject`), named `tenant/seat`.
//! * `SeatObject` keeps all of the seat's state in its SQLite storage
//!   ([`sql::SqlSeatStorage`]) and runs the engine (`tamma-brain-lite`).
//! * Packs are signed bundles in R2, selected by the signed channel file.
#![forbid(unsafe_code)]

#[cfg(target_arch = "wasm32")]
mod packs;
#[cfg(target_arch = "wasm32")]
mod sql;
#[cfg(target_arch = "wasm32")]
mod worker_main;
