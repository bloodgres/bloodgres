//! Bloodgres: Embeddable, 10x-efficient PostgreSQL-dialect database written in Blood.
//!
//! Designed for zero-fork drop-in use with Laravel for Rust 0.5.0 (`database-postgres` + `ai`)
//! and any standard `tokio-postgres` / libpq client.

pub mod auth;
pub mod ffi;
pub(crate) mod repl;
pub(crate) mod rng;
pub mod server;
pub mod shared;
#[cfg(feature = "tls")]
pub mod tls;

pub use auth::{AuthMode, RoleLookup, ScramVerifier};
pub use ffi::{Engine, Error, FeedStatus, PitrTarget, Result, Session, Snapshot};
pub use server::{Server, ServerBuilder, ServerConfig};
pub use shared::{SharedHandle, shared, shared_with_config};
#[cfg(feature = "tls")]
pub use tls::TlsConfig;

/// Support for the `bloodgres` CLI binary. Not part of the public API.
#[doc(hidden)]
pub mod __cli {
    /// `bytes` bytes from the operating-system CSPRNG, as lowercase hex.
    pub fn random_hex(bytes: usize) -> std::io::Result<String> {
        crate::rng::random_hex(bytes)
    }
}
