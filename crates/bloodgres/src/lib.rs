//! Bloodgres: Embeddable, 10x-efficient PostgreSQL-dialect database written in Blood.
//!
//! Designed for zero-fork drop-in use with Laravel for Rust 0.5.0 (`database-postgres` + `ai`)
//! and any standard `tokio-postgres` / libpq client.

pub mod ffi;
pub mod server;
pub mod shared;

pub use ffi::{Engine, Error, FeedStatus, Result, Session, Snapshot};
pub use server::Server;
pub use shared::{SharedHandle, shared};
