//! Tamma AI Lite: the pack engine served per seat, independent of the host.
//!
//! * [`front::Front`] picks the seat for a request (stateless).
//! * [`seat::SeatService`] serves the seat's requests over its
//!   [`storage::SeatStorage`] — the same protocol, checks and order as the
//!   Hetzner gateway.
//! * [`channel`] verifies the signed channel file and pack bundles and builds
//!   the engine.
//!
//! On Cloudflare the storage is the seat's Durable Object (SQLite) and the
//! packs live in R2 (`tamma-brain-lite-worker`). Everything here also runs
//! natively, which is how it is tested.
#![forbid(unsafe_code)]

pub mod adapters;
pub mod channel;
pub mod front;
pub mod http;
pub mod retention;
pub mod seat;
pub mod settings;
pub mod sql_schema;
pub mod storage;

pub use channel::LitePacks;
pub use front::Front;
pub use http::{LiteRequest, LiteResponse};
pub use seat::SeatService;
pub use settings::LiteSettings;
pub use storage::{MemSeatStorage, SeatStorage};
