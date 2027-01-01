//! Bloodgres: Embeddable, 10x-efficient PostgreSQL-dialect database written in Blood.
//!
//! Designed for zero-fork drop-in use with Laravel for Rust 0.5.0 (`database-postgres` + `ai`)
//! and any standard `tokio-postgres` / libpq client.

pub mod auth;
pub(crate) mod datadir;
pub mod ffi;
pub(crate) mod internal;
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

    /// Replace the database in `dir`, whose owner lock the caller holds, with the one in `stage`.
    pub fn replace_database(
        stage: &std::path::Path,
        dir: &std::path::Path,
    ) -> std::io::Result<()> {
        crate::datadir::replace_database(stage, dir)
    }

    /// A session with superuser rights in `db` that is ready for queries, whether or not the role
    /// `postgres` may log in. Creates `db` if it does not exist.
    pub fn admin_session(
        engine: &crate::Engine,
        db: &str,
    ) -> std::result::Result<crate::Session, Box<dyn std::error::Error>> {
        use crate::internal::{Admin, open_admin};
        let deadline = crate::server::deadline_after(std::time::Duration::from_secs(60));
        match open_admin(engine, db, deadline, &std::sync::atomic::AtomicBool::new(false))? {
            Admin::Session(session) => Ok(session),
            Admin::NoLogin(_) => Err("no superuser is permitted to log in".into()),
            Admin::Failed => Err(format!("cannot open a session in database \"{db}\"").into()),
        }
    }
}
