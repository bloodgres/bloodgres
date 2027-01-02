//! Embedded PostgreSQL v3.0 wire-protocol server for zero-fork Laravel Rust & tokio-postgres use.
//!
//! Spawns a dedicated OS thread per session (with 8 MiB stack and automatic `bloodgres_thread_enter`
//! RAII registration), keeping Tokio's current-thread test runtimes completely unblocked and
//! allowing true multi-session concurrent MVCC (`SKIP LOCKED`, `outside_transaction()`, lock waits).
//!
//! Supports:
//! - Loopback TCP with cleartext password (backwards-compatible default) or RFC 5802 / RFC 7677
//!   `SCRAM-SHA-256` and `SCRAM-SHA-256-PLUS` authentication.
//! - Real TLS 1.3 (`SSLRequest` -> `'S'`) via `rustls` (when the default `tls` feature is enabled),
//!   with optional `--require-tls` / `.require_tls(true)` enforcement and RFC 5929
//!   `tls-server-end-point` channel binding.
//! - Local `0700` Unix domain socket (on Unix) with peer-trust authentication.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
#[cfg(not(unix))]
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

pub use crate::auth::{AuthMode, RoleLookup, ScramVerifier};
use crate::auth::{
    DEFAULT_SCRAM_ITERATIONS, MAX_GENERATED_SCRAM_ITERATIONS, MAX_SASL_MESSAGE_BYTES,
    Lookup, LookupOutcome, MIN_GENERATED_SCRAM_ITERATIONS, ScramServer, check_cleartext_password,
    lookup_role, recheck_after_proof, resolve_role, seed_boot_password, set_role_password,
    zeroize_bytes,
};
use crate::datadir::load_or_create_mock_secret;
use crate::ffi::{
    Engine, Error, FeedStatus, OwnerLock, RESPONSE_CHUNK_BYTES, Result, Session, Snapshot,
    prepare_db_dir,
};
use crate::repl::{
    self, PrimaryEndpoint, ReplPrivResult, ReplicationMode, StartupInfo,
};
use crate::internal::create_database_for;
use crate::rng::random_hex;
#[cfg(unix)]
use crate::shared::O_NONBLOCK;
#[cfg(feature = "tls")]
pub use crate::tls::TlsConfig;

/// Concurrent sessions per listener. Each listener counts its own, so that a flood of TCP
/// connections cannot lock out the Unix socket.
const MAX_SESSIONS: usize = 512;
/// Extra concurrent handler threads reserved above [`MAX_SESSIONS`] to read the initial frame so
/// `CancelRequest` succeeds even when all session slots are busy.
const CANCEL_HEADROOM: usize = 16;
/// Initial-frame deadline when a connection enters through [`CANCEL_HEADROOM`] while all session
/// slots are full.
const CANCEL_HEADROOM_TIMEOUT: Duration = Duration::from_secs(1);
/// When all connections are in use, one that has not sent its first message after this long is cut off
/// for a new one, which waits for that. Clients send it as soon as they are connected.
const PRE_STARTUP_GRACE: Duration = Duration::from_millis(20);
/// Cut-off connections whose thread has not returned yet; a bound on threads beyond the limit.
const MAX_EVICTED: usize = 64;
/// How long a client has to complete its startup / TLS / authentication handshake by default.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on configurable `auth_timeout` (prevents `Instant` overflow on `Duration::MAX`).
const MAX_AUTH_TIMEOUT: Duration = Duration::from_secs(3600);
/// How long to wait for the 8-byte `(pid, secret)` body of a 16-byte `CancelRequest`.
const CANCEL_BODY_TIMEOUT: Duration = Duration::from_millis(500);
/// Largest startup packet read from a client that has not authenticated.
const MAX_STARTUP_BYTES: usize = 64 * 1024;
/// Largest password message read from a client that has not authenticated.
const MAX_PASSWORD_BYTES: usize = 1024;
/// Maximum cleartext password length that fits in [`MAX_PASSWORD_BYTES`] (`4` len + `1` NUL).
const MAX_CLEARTEXT_TOKEN_BYTES: usize = MAX_PASSWORD_BYTES - 5;
/// A session's receive buffer, and the size its send buffer returns to.
const BUFFER_BYTES: usize = 8192;
/// How often an idle authenticated session wakes from its blocking socket read to flush queued
/// async `NotificationResponse` frames, check idle `COPY FROM STDIN` deadlines, and observe
/// server shutdown without busy-spinning.
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Per-call write timeout on authenticated sessions so a zero-window stalled peer cannot block
/// server shutdown (`Drop` / `SIGTERM`) indefinitely in the kernel.
const WRITE_STEP_TIMEOUT: Duration = Duration::from_millis(250);
/// Maximum time a session may make zero write progress to a stalled peer before disconnecting it
/// to reclaim its session slot and prevent unbounded notification mailbox buildup.
const WRITE_STALL_LIMIT: Duration = Duration::from_secs(10);
/// How long to wait for a refused client to read its `ErrorResponse` and close.
pub(crate) const LINGER_TIMEOUT: Duration = Duration::from_millis(250);
/// Maximum idle session worker threads kept warm per listener for connection reuse.
/// Reusing Blood-registered worker threads across short-lived connections avoids allocating a new
/// Blood generational slab and glibc malloc arena on every connect.
const MAX_IDLE_WORKERS: usize = 16;
/// How long an idle pooled session worker waits for another connection before exiting and
/// releasing its stack and Blood thread-local arena.
const IDLE_WORKER_TIMEOUT: Duration = Duration::from_secs(30);
/// How often an accept loop without new connections releases the stacks of workers that have left.
const REAP_INTERVAL: Duration = Duration::from_secs(2);
/// A response of this size leaves enough behind to be worth asking the allocator to give back.
const TRIM_FROM_BYTES: usize = 8 * 1024 * 1024;
/// Brief grace window when a new connection arrives while all existing workers are busy:
/// if a worker about to return to idle picks up the queued job within this window, we avoid
/// spawning an extra OS thread, Blood generational slab, and glibc malloc arena.
const WORKER_REUSE_GRACE: Duration = Duration::from_millis(2);
/// Extended grace window used only while at least one worker has already observed EOF/Terminate
/// and is actively running session teardown (`drop_session_box`, e.g. rolling back a large
/// uncommitted batch after an abrupt client disconnect).
const WORKER_CLOSING_GRACE: Duration = Duration::from_millis(30);


/// Configuration for a Bloodgres [`Server`] (authentication mode, TLS 1.3, role lookup, and
/// connection limits).
#[derive(Clone)]
pub struct ServerConfig {
    auth_mode: AuthMode,
    #[cfg(feature = "tls")]
    tls: Option<TlsConfig>,
    require_tls: bool,
    role_lookup: Option<RoleLookup>,
    tcp_token: Option<String>,
    postgres_verifier: Option<ScramVerifier>,
    scram_iterations: Option<u32>,
    max_sessions: usize,
    auth_timeout: Duration,
    archive_dir: Option<PathBuf>,
    replica_of: Option<String>,
}

impl Drop for ServerConfig {
    fn drop(&mut self) {
        if let Some(tok) = self.tcp_token.take() {
            let mut bytes = tok.into_bytes();
            zeroize_bytes(&mut bytes);
        }
        if let Some(url) = self.replica_of.take() {
            let mut bytes = url.into_bytes();
            zeroize_bytes(&mut bytes);
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            auth_mode: AuthMode::Cleartext,
            #[cfg(feature = "tls")]
            tls: None,
            require_tls: false,
            role_lookup: None,
            tcp_token: None,
            postgres_verifier: None,
            scram_iterations: None,
            max_sessions: MAX_SESSIONS,
            auth_timeout: AUTH_TIMEOUT,
            archive_dir: None,
            replica_of: None,
        }
    }
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ds = f.debug_struct("ServerConfig");
        ds.field("auth_mode", &self.auth_mode);
        #[cfg(feature = "tls")]
        ds.field("tls", &self.tls);
        ds.field("require_tls", &self.require_tls)
            .field("role_lookup", &self.role_lookup)
            .field(
                "tcp_token",
                &self.tcp_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("postgres_verifier", &self.postgres_verifier)
            .field("scram_iterations", &self.scram_iterations)
            .field("max_sessions", &self.max_sessions)
            .field("auth_timeout", &self.auth_timeout)
            .field("archive_dir", &self.archive_dir)
            .field(
                "replica_of",
                &self.replica_of.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl ServerConfig {
    /// Create a default configuration (`AuthMode::Cleartext`, no TLS, `MAX_SESSIONS = 512`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the TCP authentication mode (`Cleartext`, `ScramSha256`, or `ScramSha256Plus`).
    pub fn with_auth_mode(mut self, mode: AuthMode) -> Self {
        self.auth_mode = mode;
        self
    }

    /// Configure TLS 1.3 (`SSLRequest` -> `'S'`).
    #[cfg(feature = "tls")]
    pub fn with_tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Require TLS on all TCP client startups (rejecting unencrypted `StartupMessage` with `28000`
    /// while still permitting plaintext `CancelRequest`).
    pub fn with_require_tls(mut self, require: bool) -> Self {
        self.require_tls = require;
        self
    }

    /// Enable or disable `pg_catalog.pg_authid` role credential lookup during SCRAM auth.
    pub fn with_role_auth(mut self, enabled: bool) -> Self {
        self.role_lookup = enabled.then_some(RoleLookup::EnginePgAuthid);
        self
    }

    /// Set a custom [`RoleLookup`] strategy (`Static` or `EnginePgAuthid`).
    pub fn with_role_lookup(mut self, lookup: RoleLookup) -> Self {
        self.role_lookup = Some(lookup);
        self
    }

    /// Set an explicit TCP password/token for `postgres` (defaults to a random 128-bit hex token).
    pub fn with_tcp_token(mut self, token: impl Into<String>) -> Self {
        self.tcp_token = Some(token.into());
        self
    }

    /// Set a precomputed [`ScramVerifier`] for `postgres` instead of deriving one from `tcp_token`.
    ///
    /// When set without an explicit [`Self::with_tcp_token`], [`Server::tcp_url`] and
    /// [`Server::tls_url`] omit the password component so they never advertise a mismatched random
    /// token.
    pub fn with_postgres_verifier(mut self, verifier: ScramVerifier) -> Self {
        self.postgres_verifier = Some(verifier);
        self
    }

    /// Configure the SCRAM-SHA-256 PBKDF2 iteration count used for newly derived default verifiers
    /// and unknown-role fake challenges (`4096..=1_000_000`, default `4096`).
    pub fn with_scram_iterations(mut self, iterations: u32) -> Self {
        self.scram_iterations = Some(iterations);
        self
    }

    /// Set maximum concurrent sessions per listener.
    pub fn with_max_sessions(mut self, max_sessions: usize) -> Self {
        self.max_sessions = max_sessions;
        self
    }

    /// Set the startup / TLS / authentication handshake deadline (non-zero, up to 1 hour).
    pub fn with_auth_timeout(mut self, timeout: Duration) -> Self {
        self.auth_timeout = timeout;
        self
    }

    /// Enable continuous WAL v3 archiving to `path` for Point-in-Time Recovery (PITR).
    pub fn with_archive_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.archive_dir = Some(path.into());
        self
    }

    /// Configure this server as a read-only live streaming standby replicating WAL from
    /// `primary_url` (`postgres://` / `postgresql://` over TCP or Unix domain socket).
    ///
    /// The standby takes over the system identifier of that primary once it streams, and then only
    /// follows primaries of the same cluster whose timeline continues its own. Its directory opens
    /// read-only from then on, with or without a primary, until [`Server::promote`].
    pub fn with_replica_of(mut self, primary_url: impl Into<String>) -> Self {
        self.replica_of = Some(primary_url.into());
        self
    }

    /// Configured TCP authentication mode.
    pub const fn auth_mode(&self) -> AuthMode {
        self.auth_mode
    }

    /// Configured TLS 1.3 settings, if any.
    #[cfg(feature = "tls")]
    pub fn tls(&self) -> Option<&TlsConfig> {
        self.tls.as_ref()
    }

    /// Whether unencrypted TCP startups are rejected.
    pub const fn require_tls(&self) -> bool {
        self.require_tls
    }

    /// Configured role lookup strategy, if any.
    pub fn role_lookup(&self) -> Option<&RoleLookup> {
        self.role_lookup.as_ref()
    }

    /// Configured SCRAM iteration count override, if any.
    pub const fn scram_iterations(&self) -> Option<u32> {
        self.scram_iterations
    }

    /// Maximum concurrent sessions per listener.
    pub const fn max_sessions(&self) -> usize {
        self.max_sessions
    }

    /// Startup / TLS / authentication handshake timeout.
    pub const fn auth_timeout(&self) -> Duration {
        self.auth_timeout
    }

    /// Configured WAL archive directory, if any.
    pub fn archive_dir(&self) -> Option<&Path> {
        self.archive_dir.as_deref()
    }

    /// Configured streaming replication primary URL, if any.
    pub fn replica_of(&self) -> Option<&str> {
        self.replica_of.as_deref()
    }

    /// Whether SCRAM credentials come from `pg_authid`.
    fn uses_pg_authid(&self) -> bool {
        self.auth_mode != AuthMode::Cleartext
            && matches!(self.role_lookup, Some(RoleLookup::EnginePgAuthid))
    }

    fn validate(&self) -> Result<()> {
        if self.max_sessions == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_sessions must be at least 1",
            )
            .into());
        }
        if self.auth_timeout.is_zero() || self.auth_timeout > MAX_AUTH_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "auth_timeout must be non-zero and at most {}s",
                    MAX_AUTH_TIMEOUT.as_secs()
                ),
            )
            .into());
        }
        if let Some(iterations) = self.scram_iterations
            && !(MIN_GENERATED_SCRAM_ITERATIONS..=MAX_GENERATED_SCRAM_ITERATIONS)
                .contains(&iterations)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "scram_iterations must be in {MIN_GENERATED_SCRAM_ITERATIONS}..={MAX_GENERATED_SCRAM_ITERATIONS}"
                ),
            )
            .into());
        }
        // M3: reject SCRAM-only options when AuthMode::Cleartext is selected.
        if self.auth_mode == AuthMode::Cleartext && self.role_lookup.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "role_lookup / role_auth requires AuthMode::ScramSha256 or AuthMode::ScramSha256Plus",
            )
            .into());
        }
        if self.auth_mode == AuthMode::Cleartext && self.postgres_verifier.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "postgres_verifier requires AuthMode::ScramSha256 or AuthMode::ScramSha256Plus",
            )
            .into());
        }
        // M2, M6, M7: validate custom tcp_token strictly.
        if let Some(ref token) = self.tcp_token {
            if token.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tcp_token must not be empty",
                )
                .into());
            }
            if token.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tcp_token must not contain ASCII control characters",
                )
                .into());
            }
            if self.auth_mode == AuthMode::Cleartext && token.len() > MAX_CLEARTEXT_TOKEN_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "tcp_token exceeds maximum cleartext PasswordMessage length ({MAX_CLEARTEXT_TOKEN_BYTES} bytes)"
                    ),
                )
                .into());
            }
            if self.auth_mode != AuthMode::Cleartext && !token.is_ascii() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "SCRAM tcp_token must be ASCII (or supply a precomputed ScramVerifier via postgres_verifier)",
                )
                .into());
            }
        }
        #[cfg(feature = "tls")]
        {
            if self.require_tls && self.tls.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "require_tls requires a TLS configuration",
                )
                .into());
            }
            if self.auth_mode == AuthMode::ScramSha256Plus {
                let Some(tls) = &self.tls else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "SCRAM-SHA-256-PLUS requires a TLS configuration",
                    )
                    .into());
                };
                // M4: refuse ScramSha256Plus if the leaf cert has no RFC 5929 channel-binding hash
                // (e.g. Ed25519).
                if tls.channel_binding_hash().is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "SCRAM-SHA-256-PLUS requires a TLS certificate with an RFC 5929-compatible signature algorithm",
                    )
                    .into());
                }
            }
        }
        #[cfg(not(feature = "tls"))]
        {
            if self.require_tls {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "require_tls requires the `tls` Cargo feature",
                )
                .into());
            }
            if self.auth_mode == AuthMode::ScramSha256Plus {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "SCRAM-SHA-256-PLUS requires the `tls` Cargo feature",
                )
                .into());
            }
        }
        if let Some(ref primary_url) = self.replica_of {
            let _ = repl::parse_primary_url(primary_url)?;
        }
        Ok(())
    }
}

enum EngineSource {
    Existing(Engine),
    InMemory,
    OpenDir(PathBuf),
}

/// Fluent builder for configuring and launching a Bloodgres [`Server`].
pub struct ServerBuilder {
    source: EngineSource,
    config: ServerConfig,
    owner_lock: Option<OwnerLock>,
}

impl ServerBuilder {
    /// Set the TCP authentication mode (`Cleartext`, `ScramSha256`, or `ScramSha256Plus`).
    pub fn auth_mode(mut self, mode: AuthMode) -> Self {
        self.config.auth_mode = mode;
        self
    }

    /// Enable TLS 1.3 (`SSLRequest` -> `'S'`) with the supplied [`TlsConfig`].
    #[cfg(feature = "tls")]
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.config.tls = Some(tls);
        self
    }

    /// Require TLS on all TCP `StartupMessage` connections (plaintext `CancelRequest` remains
    /// permitted).
    pub fn require_tls(mut self, require: bool) -> Self {
        self.config.require_tls = require;
        self
    }

    /// Enable or disable `pg_catalog.pg_authid` role lookup during SCRAM authentication.
    pub fn role_auth(mut self, enabled: bool) -> Self {
        self.config.role_lookup = enabled.then_some(RoleLookup::EnginePgAuthid);
        self
    }

    /// Set a custom [`RoleLookup`] strategy (`RoleLookup::Static` or `RoleLookup::EnginePgAuthid`).
    pub fn role_lookup(mut self, lookup: RoleLookup) -> Self {
        self.config.role_lookup = Some(lookup);
        self
    }

    /// Set a custom TCP password/token for `postgres`.
    pub fn tcp_token(mut self, token: impl Into<String>) -> Self {
        self.config.tcp_token = Some(token.into());
        self
    }

    /// Set a precomputed [`ScramVerifier`] for `postgres`.
    ///
    /// When set without [`Self::tcp_token`], [`Server::tcp_url`] and [`Server::tls_url`] omit the
    /// password component instead of advertising a random unrelated token.
    pub fn postgres_verifier(mut self, verifier: ScramVerifier) -> Self {
        self.config.postgres_verifier = Some(verifier);
        self
    }

    /// Configure the SCRAM-SHA-256 PBKDF2 iteration count for derived verifiers and unknown-role
    /// mock challenges (`4096..=1_000_000`, default `4096`).
    pub fn scram_iterations(mut self, iterations: u32) -> Self {
        self.config.scram_iterations = Some(iterations);
        self
    }

    /// Set maximum concurrent sessions per listener.
    pub fn max_sessions(mut self, max_sessions: usize) -> Self {
        self.config.max_sessions = max_sessions;
        self
    }

    /// Set the startup / TLS / authentication handshake deadline (non-zero, up to 1 hour).
    pub fn auth_timeout(mut self, timeout: Duration) -> Self {
        self.config.auth_timeout = timeout;
        self
    }

    /// Enable continuous WAL v3 archiving to `path` for Point-in-Time Recovery (PITR).
    pub fn archive_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.archive_dir = Some(path.into());
        self
    }

    /// Configure this server as a read-only live streaming standby replicating WAL from
    /// `primary_url`.
    pub fn replica_of(mut self, primary_url: impl Into<String>) -> Self {
        self.config.replica_of = Some(primary_url.into());
        self
    }

    /// Replace the builder's [`ServerConfig`] wholesale.
    pub fn config(mut self, config: ServerConfig) -> Self {
        self.config = config;
        self
    }

    /// Hand the directory lock to the engine this opens.
    pub(crate) fn owner_lock(mut self, lock: OwnerLock) -> Self {
        self.owner_lock = Some(lock);
        self
    }

    /// Validate configuration, open the underlying [`Engine`] if needed, and start listening.
    pub fn build(self) -> Result<Server> {
        self.config.validate()?;
        let engine = match self.source {
            EngineSource::Existing(engine) => engine,
            EngineSource::InMemory => Engine::in_memory()?,
            EngineSource::OpenDir(path) => {
                let canon = prepare_db_dir(&path)?;
                let engine = Engine::open_dir(&canon)?;
                if let Some(lock) = self.owner_lock {
                    engine.hold_owner_lock(lock);
                }
                engine
            }
        };
        Server::start(engine, self.config)
    }
}

/// Shared runtime authentication and TLS configuration passed to TCP accept/session threads.
struct TcpAuthConfig {
    auth_mode: AuthMode,
    tcp_token: Option<Arc<str>>,
    postgres_verifier: Option<ScramVerifier>,
    mock_secret: [u8; 32],
    mock_iterations: u32,
    role_lookup: Option<RoleLookup>,
    #[cfg(feature = "tls")]
    tls: Option<TlsConfig>,
    require_tls: bool,
    auth_timeout: Duration,
}

impl Drop for TcpAuthConfig {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.mock_secret);
    }
}

#[repr(align(128))]
struct PaddedAtomicU64(AtomicU64);

#[repr(align(128))]
struct PaddedAtomicUsize(AtomicUsize);

/// Condition-variable notifier that wakes sessions blocked on row/table locks as soon as
/// another session finishes a `feed` call (zero mutex traffic when nobody is waiting).
///
/// Both `epoch` and `waiters` use `Ordering::SeqCst` to satisfy the C++20/Rust P0668R5
/// StoreLoad Dekker barrier (preventing lost wakeups on ARMv8.3+ `LDAPR` / Apple Silicon)
/// and are 128-byte aligned to avoid false sharing across cores.
struct LockWaiter {
    epoch: PaddedAtomicU64,
    waiters: PaddedAtomicUsize,
    mu: Mutex<()>,
    cvar: Condvar,
}

impl LockWaiter {
    fn new() -> Self {
        Self {
            epoch: PaddedAtomicU64(AtomicU64::new(0)),
            waiters: PaddedAtomicUsize(AtomicUsize::new(0)),
            mu: Mutex::new(()),
            cvar: Condvar::new(),
        }
    }

    #[inline]
    fn generation(&self) -> u64 {
        self.epoch.0.load(Ordering::SeqCst)
    }

    #[inline]
    fn notify(&self) {
        self.epoch.0.fetch_add(1, Ordering::SeqCst);
        if self.waiters.0.load(Ordering::SeqCst) > 0 {
            let _guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            self.cvar.notify_all();
        }
    }

    fn wait(&self, seen_gen: u64, max_wait: Duration) {
        let guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.waiters.0.fetch_add(1, Ordering::SeqCst);
        if self.epoch.0.load(Ordering::SeqCst) == seen_gen {
            let _ = self.cvar.wait_timeout(guard, max_wait);
        }
        self.waiters.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(unix)]
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[cfg(unix)]
const POLLIN: i16 = 0x0001;
#[cfg(unix)]
const F_GETFL: i32 = 3;
#[cfg(unix)]
const F_SETFL: i32 = 4;

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
type PollNfds = std::ffi::c_ulong;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
type PollNfds = std::ffi::c_uint;

#[cfg(unix)]
unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: PollNfds, timeout: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

#[cfg(unix)]
fn set_fd_nonblocking(fd: i32) -> io::Result<()> {
    if O_NONBLOCK == 0 {
        return Ok(());
    }
    // SAFETY: `fd` is a valid open file descriptor owned by the caller; `F_GETFL`/`F_SETFL`
    // only query and update its status flags.
    let flags = unsafe { fcntl(fd, F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wakes accept loops immediately when shutdown or a poisoned engine occurs.
///
/// On Unix, uses a pre-allocated nonblocking `CLOEXEC` self-pipe + `poll(2)` so shutdown allocates
/// zero new file descriptors and cannot deadlock under `EMFILE`, full listen backlogs, or macOS
/// Unix-socket blocking connects.
struct AcceptWake {
    #[cfg(not(unix))]
    tcp_port: u16,
    #[cfg(unix)]
    wake_read: io::PipeReader,
    #[cfg(unix)]
    wake_write: Mutex<io::PipeWriter>,
    #[cfg(unix)]
    woken: AtomicBool,
}

impl AcceptWake {
    fn new(_tcp_port: u16) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let (wake_read, wake_write) = io::pipe()?;
            set_fd_nonblocking(wake_read.as_raw_fd())?;
            set_fd_nonblocking(wake_write.as_raw_fd())?;
            Ok(Self {
                wake_read,
                wake_write: Mutex::new(wake_write),
                woken: AtomicBool::new(false),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self { tcp_port: _tcp_port })
        }
    }

    fn wake(&self) {
        #[cfg(unix)]
        {
            // Level-triggered self-pipe: writing 1 byte once wakes every accept loop polling
            // `wake_read` without allocating new FDs or contending on drain.
            if !self.woken.swap(true, Ordering::AcqRel) {
                let mut writer = self.wake_write.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writer.write(&[1u8]);
            }
        }
        #[cfg(not(unix))]
        {
            let addr = SocketAddr::from(([127, 0, 0, 1], self.tcp_port));
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(50));
        }
    }

    /// Block until `listen_fd` is readable, `idle` has passed or shutdown/wake triggers. Returns
    /// `true` when the caller should drain `accept()`, `false` when it should exit.
    #[cfg(unix)]
    fn wait_readable(
        &self,
        listen_fd: i32,
        shutdown: &AtomicBool,
        idle: Option<Duration>,
    ) -> bool {
        let timeout = idle.map_or(-1, |d| i32::try_from(d.as_millis()).unwrap_or(i32::MAX));
        let wake_fd = self.wake_read.as_raw_fd();
        loop {
            if shutdown.load(Ordering::Acquire) || self.woken.load(Ordering::Acquire) {
                return false;
            }
            let mut fds = [
                PollFd {
                    fd: listen_fd,
                    events: POLLIN,
                    revents: 0,
                },
                PollFd {
                    fd: wake_fd,
                    events: POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` points to 2 valid `PollFd` entries for the duration of `poll`.
            let rc = unsafe { poll(fds.as_mut_ptr(), fds.len() as PollNfds, timeout) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return !shutdown.load(Ordering::Acquire);
            }
            if fds[1].revents != 0 || shutdown.load(Ordering::Acquire) {
                return false;
            }
            if fds[0].revents != 0 || rc == 0 {
                return true;
            }
        }
    }

    /// Back off after an `accept()` error (e.g. `EMFILE`) while remaining instantaneously wakeable
    /// on shutdown.
    #[cfg(unix)]
    fn backoff(&self, millis: i32, shutdown: &AtomicBool) {
        if shutdown.load(Ordering::Acquire) || self.woken.load(Ordering::Acquire) {
            return;
        }
        let mut fds = [PollFd {
            fd: self.wake_read.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        }];
        // SAFETY: `fds` points to 1 valid `PollFd` entry for the duration of `poll`.
        let _ = unsafe { poll(fds.as_mut_ptr(), 1 as PollNfds, millis) };
    }
}

/// Running in-process PostgreSQL v3.0 server backed by a Bloodgres [`Engine`].
pub struct Server {
    engine: Engine,
    shutdown: Arc<AtomicBool>,
    lock_waiter: Arc<LockWaiter>,
    accept_wake: Arc<AcceptWake>,
    promote_lock: Mutex<()>,
    walrecv_endpoint: Option<PrimaryEndpoint>,
    walrecv_stop: Arc<AtomicBool>,
    walrecv_handle: Mutex<Option<thread::JoinHandle<()>>>,
    tcp_port: u16,
    /// Password carried in `tcp_url` / `tls_url` (`None` only when `postgres_verifier` was set
    /// without an explicit `tcp_token`, so URLs never advertise a mismatched random password).
    tcp_token: Option<Arc<str>>,
    /// Passwords set by [`Server::issue_role_password`].
    role_passwords: Mutex<HashMap<String, Arc<str>>>,
    config: ServerConfig,
    #[cfg(unix)]
    socket_dir: PathBuf,
    accept_handles: Vec<thread::JoinHandle<()>>,
}

impl Server {
    /// Start an in-memory Bloodgres server listening on both a short `0700` Unix domain socket
    /// (on Unix) and `127.0.0.1:<ephemeral>` loopback TCP.
    ///
    /// The Unix socket trusts whoever can reach it, which is this user only. TCP is open to every
    /// local user, so it requires the random password carried by [`Server::tcp_url`].
    pub fn in_memory() -> Result<Self> {
        Self::from_engine(Engine::in_memory()?)
    }

    /// Create a [`ServerBuilder`] for a fresh in-memory database.
    pub fn in_memory_builder() -> ServerBuilder {
        ServerBuilder {
            source: EngineSource::InMemory,
            config: ServerConfig::default(),
            owner_lock: None,
        }
    }

    /// Start a Bloodgres server on the database directory `path`, creating it (mode `0700` on
    /// Unix) if it does not exist. See [`Engine::open_dir`].
    ///
    /// This takes no cross-process lock; use [`shared`](crate::shared()) when more than one
    /// process may open the same directory.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_builder(path).build()
    }

    /// Create a [`ServerBuilder`] for the database directory `path`.
    pub fn open_builder(path: impl AsRef<Path>) -> ServerBuilder {
        ServerBuilder {
            source: EngineSource::OpenDir(path.as_ref().to_path_buf()),
            config: ServerConfig::default(),
            owner_lock: None,
        }
    }

    /// Start a Bloodgres server backed by an existing [`Engine`] (e.g. a COW [`Engine::branch`]).
    pub fn from_engine(engine: Engine) -> Result<Self> {
        Self::builder(engine).build()
    }

    /// Create a [`ServerBuilder`] backed by an existing [`Engine`].
    pub fn builder(engine: Engine) -> ServerBuilder {
        ServerBuilder {
            source: EngineSource::Existing(engine),
            config: ServerConfig::default(),
            owner_lock: None,
        }
    }

    /// Start a Bloodgres server backed by `engine` with the given [`ServerConfig`].
    pub fn from_engine_with_config(engine: Engine, config: ServerConfig) -> Result<Self> {
        Self::builder(engine).config(config).build()
    }

    #[cfg(test)]
    fn from_engine_with_max_sessions(engine: Engine, max_sessions: usize) -> Result<Self> {
        Self::builder(engine).max_sessions(max_sessions).build()
    }

    fn start(engine: Engine, config: ServerConfig) -> Result<Self> {
        config.validate()?;

        let primary_endpoint = match config.replica_of.as_deref() {
            Some(url) => {
                let endpoint = repl::parse_primary_url(url)?;
                engine.become_replica()?;
                Some(endpoint)
            }
            None => None,
        };
        // A standby does not archive under the timeline of its primary.
        if let Some(ref archive_dir) = config.archive_dir {
            engine.set_archive_dir(Some(archive_dir))?;
        }
        if config.uses_pg_authid() {
            seed_boot_password(&engine)?;
        }
        if !engine.is_standby() {
            engine.system_id()?;
        }

        // Always bind an ephemeral loopback TCP port (works on Linux, macOS, and Windows).
        let tcp_listener = TcpListener::bind("127.0.0.1:0")?;
        let tcp_port = tcp_listener.local_addr()?.port();

        // L8: if the caller provided a precomputed `postgres_verifier` without an explicit
        // `tcp_token`, do not generate a mismatched random token that would mislead `tcp_url()`.
        let tcp_token: Option<Arc<str>> = match (&config.tcp_token, &config.postgres_verifier) {
            (Some(tok), _) => Some(Arc::from(tok.as_str())),
            (None, Some(_)) => None,
            (None, None) => Some(random_hex(16)?.into()),
        };

        let scram_iters = config
            .scram_iterations
            .or_else(|| config.postgres_verifier.as_ref().map(|v| v.iterations()))
            .unwrap_or(DEFAULT_SCRAM_ITERATIONS);

        // Only run PBKDF2 to derive the default `postgres` verifier when SCRAM is enabled, so
        // cleartext `Server::in_memory()` keeps its sub-millisecond cold start.
        let postgres_verifier = if config.auth_mode != AuthMode::Cleartext {
            match &config.postgres_verifier {
                Some(v) => Some(v.clone()),
                None => {
                    let tok = tcp_token.as_deref().expect("token generated when verifier absent");
                    Some(ScramVerifier::from_password_with_iterations(tok, scram_iters)?)
                }
            }
        } else {
            None
        };

        // M8: persist a per-directory mock salt secret on disk-backed SCRAM servers so unknown
        // role fake salts remain stable across restarts without touching cleartext directories.
        let mock_secret = if config.auth_mode != AuthMode::Cleartext {
            load_or_create_mock_secret(engine.data_dir())?
        } else {
            [0u8; 32]
        };

        let tcp_auth = Arc::new(TcpAuthConfig {
            auth_mode: config.auth_mode,
            tcp_token: tcp_token.clone(),
            postgres_verifier,
            mock_secret,
            mock_iterations: scram_iters,
            role_lookup: config.role_lookup.clone(),
            #[cfg(feature = "tls")]
            tls: config.tls.clone(),
            require_tls: config.require_tls,
            auth_timeout: config.auth_timeout,
        });
        let max_sessions = config.max_sessions;

        // Built before any thread starts, so that an error below drops it and stops them.
        let lock_waiter = Arc::new(LockWaiter::new());
        let accept_wake = Arc::new(AcceptWake::new(tcp_port)?);
        #[cfg(unix)]
        tcp_listener.set_nonblocking(true)?;
        let mut server = Self {
            engine,
            shutdown: Arc::new(AtomicBool::new(false)),
            lock_waiter: Arc::clone(&lock_waiter),
            accept_wake: Arc::clone(&accept_wake),
            promote_lock: Mutex::new(()),
            walrecv_endpoint: primary_endpoint.clone(),
            walrecv_stop: Arc::new(AtomicBool::new(false)),
            walrecv_handle: Mutex::new(None),
            tcp_port,
            tcp_token,
            role_passwords: Mutex::new(HashMap::new()),
            config,
            #[cfg(unix)]
            socket_dir: PathBuf::new(),
            accept_handles: Vec::new(),
        };
        {
            let eng = server.engine.clone();
            let stop = Arc::clone(&server.shutdown);
            let lw = Arc::clone(&lock_waiter);
            let aw = Arc::clone(&accept_wake);
            server.accept_handles.push(
                thread::Builder::new()
                    .name("bloodgres-tcp-accept".into())
                    .spawn(move || {
                        accept_tcp_loop(tcp_listener, eng, stop, tcp_auth, max_sessions, lw, aw)
                    })?,
            );
        }

        // On Unix, also bind a short 0700 Unix domain socket (always < 80 bytes, well below
        // Linux/macOS's 107-byte `sun_path` ceiling!) using PG's `.s.PGSQL.<port>` convention.
        #[cfg(unix)]
        {
            server.socket_dir = create_socket_dir()?;
            // The umask may have removed bits from the mode the directory was created with.
            std::fs::set_permissions(&server.socket_dir, std::fs::Permissions::from_mode(0o700))?;
            let sock_path = server.socket_dir.join(format!(".s.PGSQL.{tcp_port}"));
            // 104 bytes is macOS's `sun_path`; Linux allows 108.
            if sock_path.as_os_str().len() >= 104 {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "socket path too long").into(),
                );
            }
            let unix_listener = UnixListener::bind(&sock_path)?;
            unix_listener.set_nonblocking(true)?;
            let eng = server.engine.clone();
            let stop = Arc::clone(&server.shutdown);
            let auth_timeout = server.config.auth_timeout;
            let lw = Arc::clone(&lock_waiter);
            let aw = Arc::clone(&accept_wake);
            server.accept_handles.push(
                thread::Builder::new()
                    .name("bloodgres-uds-accept".into())
                    .spawn(move || {
                        accept_unix_loop(unix_listener, eng, stop, max_sessions, auth_timeout, lw, aw)
                    })?,
            );
        }

        if let Some(endpoint) = primary_endpoint {
            let eng = server.engine.clone();
            let recv_stop = Arc::clone(&server.walrecv_stop);
            let stop = Arc::clone(&server.shutdown);
            let lw = Arc::clone(&lock_waiter);
            let aw = Arc::clone(&accept_wake);
            let handle = thread::Builder::new()
                .name("bloodgres-walrecv".into())
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    repl::run_wal_receiver(eng.clone(), endpoint, recv_stop, stop);
                    if eng.is_poisoned() {
                        lw.notify();
                        aw.wake();
                    }
                })?;
            *server
                .walrecv_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(handle);
        }

        Ok(server)
    }

    /// Access the underlying Bloodgres [`Engine`] (for COW snapshots, branching, WAL metrics).
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Whether this server is currently operating in read-only standby recovery mode.
    pub fn is_standby(&self) -> bool {
        self.engine.is_standby()
    }

    /// Stop any live WAL receiver cleanly and promote a read-only standby server to a writable
    /// primary on a timeline of its own, after that of its former primary.
    pub fn promote(&self) -> Result<()> {
        let _guard = self.promote_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Stop and join the WAL receiver thread BEFORE calling `engine.promote()` so no
        // concurrent `apply_wal_frames` call can race promotion.
        self.walrecv_stop.store(true, Ordering::Release);
        if let Some(handle) = self
            .walrecv_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        match self.engine.promote() {
            Ok(()) => {
                // Roles are this server's own from now on.
                if self.config.uses_pg_authid()
                    && let Err(e) = seed_boot_password(&self.engine)
                {
                    eprintln!("bloodgres: promoted, but: {e}");
                }
                Ok(())
            }
            Err(err) => {
                // If promotion failed while still in standby, restart walrecv so the standby is
                // not left orphaned without a receiver.
                if !self.shutdown.load(Ordering::Acquire)
                    && !self.engine.is_poisoned()
                    && self.engine.is_standby()
                    && let Some(ref endpoint) = self.walrecv_endpoint
                {
                    self.walrecv_stop.store(false, Ordering::Release);
                    let eng = self.engine.clone();
                    let ep = endpoint.clone();
                    let recv_stop = Arc::clone(&self.walrecv_stop);
                    let stop = Arc::clone(&self.shutdown);
                    if let Ok(handle) = thread::Builder::new()
                        .name("bloodgres-walrecv".into())
                        .stack_size(8 * 1024 * 1024)
                        .spawn(move || repl::run_wal_receiver(eng, ep, recv_stop, stop))
                    {
                        *self
                            .walrecv_handle
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(handle);
                    }
                }
                Err(err)
            }
        }
    }

    /// Capture a template snapshot of the current committed state.
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.engine.snapshot()
    }

    /// Spawn a brand-new isolated [`Server`] branched from `snap` in sub-millisecond time.
    pub fn branch_server(&self, snap: Snapshot) -> Result<Self> {
        let child = self.engine.branch(snap)?;
        let mut branch_cfg = self.config.clone();
        branch_cfg.archive_dir = None;
        branch_cfg.replica_of = None;
        let branch = Self::start(child, branch_cfg)?;
        *lock(&branch.role_passwords) = lock(&self.role_passwords).clone();
        Ok(branch)
    }

    /// Ephemeral loopback TCP port.
    pub fn port(&self) -> u16 {
        self.tcp_port
    }

    /// Configured TCP authentication mode.
    pub const fn auth_mode(&self) -> AuthMode {
        self.config.auth_mode
    }

    /// Whether TLS 1.3 is enabled on this server's TCP listener.
    pub fn has_tls(&self) -> bool {
        #[cfg(feature = "tls")]
        {
            self.config.tls.is_some()
        }
        #[cfg(not(feature = "tls"))]
        {
            false
        }
    }

    /// Whether unencrypted TCP startups are rejected.
    pub const fn require_tls(&self) -> bool {
        self.config.require_tls
    }

    /// Flush a durable checkpoint (`db.bg` + truncated `wal.bg`) on disk-backed engines.
    pub fn checkpoint(&self) -> Result<()> {
        self.engine.checkpoint()
    }

    /// Unix socket directory containing `.s.PGSQL.<port>` (for `PostgresOptions::socket`).
    #[cfg(unix)]
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    /// PostgreSQL connection URL over loopback TCP (`sslmode=disable`), usable directly as
    /// `DATABASE_URL` in Laravel Rust 0.5.0 and `tokio-postgres`. It carries this server's
    /// password (unless `postgres_verifier` was configured without `tcp_token`), so treat it as a
    /// secret.
    pub fn tcp_url(&self, database: &str) -> String {
        self.tcp_url_for_user("postgres", database)
    }

    /// [`Server::tcp_url`] for the role `user`. It carries the password that
    /// [`Server::issue_role_password`] gave the role, and otherwise none: this server's own password
    /// is that of the superuser `postgres` and is never handed out for another role.
    pub fn tcp_url_for_user(&self, user: &str, database: &str) -> String {
        let password = self.password_for(user);
        format_tcp_url_for_user(self.tcp_port, user, password.as_deref(), database)
    }

    fn password_for(&self, user: &str) -> Option<Arc<str>> {
        if user == "postgres" {
            self.tcp_token.clone()
        } else {
            lock(&self.role_passwords).get(user).cloned()
        }
    }

    /// Set the password of the existing role `role` to a new random one (`ALTER ROLE ... PASSWORD`),
    /// which [`Server::tcp_url_for_user`] and [`Server::tls_url_for_user`] then carry. It opens
    /// nothing but that role.
    pub fn issue_role_password(&self, role: &str) -> Result<()> {
        if role == "postgres" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the role postgres has the password of the server",
            )
            .into());
        }
        let password = random_hex(16)?;
        set_role_password(&self.engine, role, &password)?;
        lock(&self.role_passwords).insert(role.to_owned(), password.into());
        Ok(())
    }

    /// PostgreSQL connection URL over loopback TCP with `?sslmode=require` when TLS is configured
    /// (falling back to [`Server::tcp_url`] when TLS is not configured). It carries this server's
    /// password (unless `postgres_verifier` was configured without `tcp_token`), so treat it as a
    /// secret.
    pub fn tls_url(&self, database: &str) -> String {
        self.tls_url_for_user("postgres", database)
    }

    /// [`Server::tls_url`] for the role `user`; see [`Server::tcp_url_for_user`].
    pub fn tls_url_for_user(&self, user: &str, database: &str) -> String {
        if self.has_tls() {
            let password = self.password_for(user);
            format_tls_url_for_user(self.tcp_port, user, password.as_deref(), database)
        } else {
            self.tcp_url_for_user(user, database)
        }
    }

    /// The TCP password carried by [`Server::tcp_url`], if any. Treat it as a secret.
    pub fn tcp_token(&self) -> Option<&str> {
        self.tcp_token.as_deref()
    }

    /// Preferred PostgreSQL connection URL: Unix domain socket on Unix (`5–20 µs` RTT),
    /// loopback TLS/TCP on Windows. Compatible with both `url::Url` (Laravel Rust 0.5.0) and
    /// `tokio-postgres`.
    pub fn url(&self, database: &str) -> String {
        self.url_for_user("postgres", database)
    }

    /// [`Server::url`] for the role `user`.
    pub fn url_for_user(&self, user: &str, database: &str) -> String {
        #[cfg(unix)]
        {
            format_unix_url_for_user(self.tcp_port, user, &self.socket_dir, database)
        }
        #[cfg(not(unix))]
        {
            if self.require_tls() {
                self.tls_url_for_user(user, database)
            } else {
                self.tcp_url_for_user(user, database)
            }
        }
    }
}

fn percent_encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub(crate) fn format_tcp_url(port: u16, token: Option<&str>, database: &str) -> String {
    format_tcp_url_for_user(port, "postgres", token, database)
}

pub(crate) fn format_tls_url(port: u16, token: Option<&str>, database: &str) -> String {
    format_tls_url_for_user(port, "postgres", token, database)
}

fn format_tcp_url_for_user(port: u16, user: &str, token: Option<&str>, database: &str) -> String {
    format_loopback_url(port, user, token, database, "disable")
}

fn format_tls_url_for_user(port: u16, user: &str, token: Option<&str>, database: &str) -> String {
    format_loopback_url(port, user, token, database, "require")
}

fn format_loopback_url(
    port: u16,
    user: &str,
    token: Option<&str>,
    database: &str,
    sslmode: &str,
) -> String {
    let user = percent_encode_uri_component(user);
    let db = percent_encode_uri_component(database);
    let password = token
        .map(|tok| format!(":{}", percent_encode_uri_component(tok)))
        .unwrap_or_default();
    format!("postgres://{user}{password}@127.0.0.1:{port}/{db}?sslmode={sslmode}")
}

/// Create a new `/tmp/bg-<pid>-<8 hex>` directory with mode `0700`. An existing path is never
/// reused or removed, whoever it belongs to.
#[cfg(unix)]
fn create_socket_dir() -> io::Result<PathBuf> {
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    for _ in 0..16 {
        let dir = PathBuf::from(format!(
            "/tmp/bg-{}-{}",
            std::process::id(),
            random_hex(4)?
        ));
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free socket directory in /tmp",
    ))
}

#[cfg(unix)]
pub(crate) fn format_unix_url(port: u16, socket_dir: &Path, database: &str) -> String {
    format_unix_url_for_user(port, "postgres", socket_dir, database)
}

#[cfg(unix)]
fn format_unix_url_for_user(port: u16, user: &str, socket_dir: &Path, database: &str) -> String {
    let user = percent_encode_uri_component(user);
    let db = percent_encode_uri_component(database);
    format!(
        "postgres://{user}@localhost:{port}/{db}?host={}&sslmode=disable",
        socket_dir.display()
    )
}

impl Drop for Server {
    /// Cancels active queries, stops any live WAL receiver, closes every client connection, and
    /// waits for all background threads, so the server holds no reference to the engine once this
    /// returns.
    fn drop(&mut self) {
        self.walrecv_stop.store(true, Ordering::Release);
        self.shutdown.store(true, Ordering::Release);
        self.lock_waiter.notify();
        self.accept_wake.wake();
        if !self.engine.is_poisoned() {
            let _ = self.engine.cancel_all();
        }
        if let Some(handle) = self
            .walrecv_handle
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        for handle in self.accept_handles.drain(..) {
            let _ = handle.join();
        }
        #[cfg(unix)]
        if !self.socket_dir.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.socket_dir);
        }
    }
}

/// Compute `Instant::now() + duration` safely without ever panicking on `Instant` overflow (L1).
pub(crate) fn deadline_after(duration: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(duration)
        .unwrap_or_else(|| now + MAX_AUTH_TIMEOUT)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A raw underlying socket that `Sessions::close` can cut off from another thread.
trait HangUp: Send + Sync + 'static {
    fn hang_up(&self);
    fn write_refusal(&self, bytes: &[u8]);
}

impl HangUp for TcpStream {
    fn hang_up(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }

    fn write_refusal(&self, bytes: &[u8]) {
        let mut s = self;
        let _ = s.write_all(bytes);
    }
}

#[cfg(unix)]
impl HangUp for UnixStream {
    fn hang_up(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }

    fn write_refusal(&self, bytes: &[u8]) {
        let mut s = self;
        let _ = s.write_all(bytes);
    }
}

/// Apply a bounded non-zero socket timeout (`SO_RCVTIMEO` / `SO_SNDTIMEO`), tolerating
/// already-disconnected sockets on macOS/BSD (`EINVAL` / `ECONNRESET` / `ENOTCONN`).
///
/// On XNU/macOS, when a peer closes a `UnixStream` (or resets a `TcpStream`), `unp_disconnect` /
/// `soisdisconnected` immediately sets both `SS_CANTRCVMORE | SS_CANTSENDMORE` on the local socket
/// even while unread bytes (such as `tokio-postgres`'s 16-byte `CancelRequest`, which writes,
/// calls `shutdown(SHUT_WR)`, and closes immediately without waiting for EOF) remain buffered in
/// `so_rcv`. XNU's `sosetoptlock` then rejects `setsockopt(..., SO_RCVTIMEO / SO_SNDTIMEO, ...)`
/// with `EINVAL` (`ErrorKind::InvalidInput`). Because `timeout` is clamped to
/// `1ns..=MAX_AUTH_TIMEOUT`, `InvalidInput` here only arises on a fully shut-down socket whose
/// subsequent `read`/`write` cannot block — it drains buffered data and immediately observes EOF
/// or `EPIPE`/`ECONNRESET`.
fn apply_socket_timeout(
    timeout: Duration,
    set: impl FnOnce(Option<Duration>) -> io::Result<()>,
) -> io::Result<()> {
    let clamped = timeout.clamp(Duration::from_nanos(1), MAX_AUTH_TIMEOUT);
    match set(Some(clamped)) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::InvalidInput
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotConnected
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Owned handle to a shared `Arc<TcpStream>` with optional absolute read/write deadlines (H1).
///
/// Every inner `read`/`write` recomputes remaining time to the deadline and returns
/// [`io::ErrorKind::TimedOut`] immediately once the deadline passes — preventing a slow-drip peer
/// from resetting `SO_RCVTIMEO` inside `rustls::Connection::complete_io` or `StreamOwned::read`.
#[derive(Clone)]
pub(crate) struct SharedTcp {
    stream: Arc<TcpStream>,
    read_deadline: Option<Instant>,
    write_deadline: Option<Instant>,
}

impl SharedTcp {
    fn new(stream: Arc<TcpStream>) -> Self {
        Self {
            stream,
            read_deadline: None,
            write_deadline: None,
        }
    }
}

impl Read for SharedTcp {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.read_deadline {
            let Some(left) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TCP read deadline exceeded",
                ));
            };
            apply_socket_timeout(left, |t| self.stream.set_read_timeout(t))?;
        }
        (&*self.stream).read(buf)
    }
}

impl Write for SharedTcp {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(deadline) = self.write_deadline {
            let Some(left) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TCP write deadline exceeded",
                ));
            };
            apply_socket_timeout(left, |t| self.stream.set_write_timeout(t))?;
        }
        (&*self.stream).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.stream).flush()
    }
}

#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct SharedUnix {
    stream: Arc<UnixStream>,
    read_deadline: Option<Instant>,
    write_deadline: Option<Instant>,
}

#[cfg(unix)]
impl SharedUnix {
    fn new(stream: Arc<UnixStream>) -> Self {
        Self {
            stream,
            read_deadline: None,
            write_deadline: None,
        }
    }
}

#[cfg(unix)]
impl Read for SharedUnix {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.read_deadline {
            let Some(left) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Unix socket read deadline exceeded",
                ));
            };
            apply_socket_timeout(left, |t| self.stream.set_read_timeout(t))?;
        }
        (&*self.stream).read(buf)
    }
}

#[cfg(unix)]
impl Write for SharedUnix {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(deadline) = self.write_deadline {
            let Some(left) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Unix socket write deadline exceeded",
                ));
            };
            apply_socket_timeout(left, |t| self.stream.set_write_timeout(t))?;
        }
        (&*self.stream).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.stream).flush()
    }
}

/// Unified client session transport across plaintext TCP, TLS 1.3 TCP, and Unix domain sockets.
pub(crate) enum ClientTransport {
    Tcp(SharedTcp),
    #[cfg(feature = "tls")]
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, SharedTcp>>),
    #[cfg(unix)]
    Unix(SharedUnix),
}

impl ClientTransport {
    fn is_tls(&self) -> bool {
        #[cfg(feature = "tls")]
        {
            matches!(self, Self::Tls(_))
        }
        #[cfg(not(feature = "tls"))]
        {
            false
        }
    }

    pub(crate) fn set_read_deadline(&mut self, deadline: Option<Instant>) {
        match self {
            Self::Tcp(s) => s.read_deadline = deadline,
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.sock.read_deadline = deadline,
            #[cfg(unix)]
            Self::Unix(u) => u.read_deadline = deadline,
        }
    }

    fn set_write_deadline(&mut self, deadline: Option<Instant>) {
        match self {
            Self::Tcp(s) => s.write_deadline = deadline,
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.sock.write_deadline = deadline,
            #[cfg(unix)]
            Self::Unix(u) => u.write_deadline = deadline,
        }
    }

    fn set_read_timeout(&self, timeout: Duration) -> io::Result<()> {
        match self {
            Self::Tcp(s) => apply_socket_timeout(timeout, |t| s.stream.set_read_timeout(t)),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => {
                apply_socket_timeout(timeout, |t| tls.sock.stream.set_read_timeout(t))
            }
            #[cfg(unix)]
            Self::Unix(u) => apply_socket_timeout(timeout, |t| u.stream.set_read_timeout(t)),
        }
    }

    fn set_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        match self {
            Self::Tcp(s) => apply_socket_timeout(timeout, |t| s.stream.set_write_timeout(t)),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => {
                apply_socket_timeout(timeout, |t| tls.sock.stream.set_write_timeout(t))
            }
            #[cfg(unix)]
            Self::Unix(u) => apply_socket_timeout(timeout, |t| u.stream.set_write_timeout(t)),
        }
    }

    pub(crate) fn shutdown_write(&mut self) {
        match self {
            Self::Tcp(s) => {
                let _ = s.stream.shutdown(Shutdown::Write);
            }
            #[cfg(feature = "tls")]
            Self::Tls(tls) => {
                tls.conn.send_close_notify();
                tls.sock.write_deadline = Some(deadline_after(WRITE_STEP_TIMEOUT));
                let _ = tls.flush();
                tls.sock.write_deadline = None;
                let _ = tls.sock.stream.shutdown(Shutdown::Write);
            }
            #[cfg(unix)]
            Self::Unix(u) => {
                let _ = u.stream.shutdown(Shutdown::Write);
            }
        }
    }

    /// Close the sending side, then discard input until the client closes or `deadline` passes.
    ///
    /// Closing a socket with unread input resets the connection, which can destroy a final
    /// `ErrorResponse` before the client has read it.
    pub(crate) fn linger_close(&mut self, deadline: Instant) {
        self.shutdown_write();
        let mut discard = [0u8; 1024];
        // Ends strictly at `deadline`, even on slow-drip.
        while read_exact_by(self, &mut discard, deadline).is_some() {}
        self.hang_up();
    }

    fn hang_up(&self) {
        match self {
            Self::Tcp(s) => {
                let _ = s.stream.shutdown(Shutdown::Both);
            }
            #[cfg(feature = "tls")]
            Self::Tls(tls) => {
                let _ = tls.sock.stream.shutdown(Shutdown::Both);
            }
            #[cfg(unix)]
            Self::Unix(u) => {
                let _ = u.stream.shutdown(Shutdown::Both);
            }
        }
    }

    /// Write all of `data` to the transport, aborting promptly on `shutdown` or if the peer makes
    /// zero forward progress for `stall_limit`.
    pub(crate) fn write_all_checked(
        &mut self,
        data: &[u8],
        shutdown: &AtomicBool,
        stall_limit: Duration,
    ) -> bool {
        self.set_write_deadline(None);
        match self {
            Self::Tcp(s) => write_all_checked(s, data, shutdown, stall_limit),
            #[cfg(unix)]
            Self::Unix(u) => write_all_checked(u, data, shutdown, stall_limit),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => {
                // Chunk at TLS 1.3's 16 KiB max plaintext record size so large responses (e.g.
                // 300 KiB) stay bounded in memory and every write_tls step tracks socket progress.
                let mut stalled_since: Option<Instant> = None;
                for chunk in data.chunks(16 * 1024) {
                    if shutdown.load(Ordering::Acquire) {
                        return false;
                    }
                    if tls.conn.writer().write_all(chunk).is_err() {
                        return false;
                    }
                    while tls.conn.wants_write() {
                        if shutdown.load(Ordering::Acquire) {
                            return false;
                        }
                        match tls.conn.write_tls(&mut tls.sock) {
                            Ok(0) => return false,
                            Ok(_) => stalled_since = None,
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                            Err(e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::TimedOut =>
                            {
                                if shutdown.load(Ordering::Acquire) {
                                    return false;
                                }
                                let start = *stalled_since.get_or_insert_with(Instant::now);
                                if start.elapsed() >= stall_limit {
                                    return false;
                                }
                            }
                            Err(_) => return false,
                        }
                    }
                }
                true
            }
        }
    }
}

impl Read for ClientTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.read(buf),
            #[cfg(unix)]
            Self::Unix(u) => u.read(buf),
        }
    }
}

impl Write for ClientTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.write(buf),
            #[cfg(unix)]
            Self::Unix(u) => u.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.flush(),
            #[cfg(unix)]
            Self::Unix(u) => u.flush(),
        }
    }
}

/// RAII reservation of one active session slot up to `max_sessions`.
struct SessionSlotGuard {
    active: Arc<AtomicUsize>,
}

impl SessionSlotGuard {
    fn try_acquire(active: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut cur = active.load(Ordering::Acquire);
        loop {
            if cur >= limit {
                return None;
            }
            match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(Self {
                        active: Arc::clone(active),
                    });
                }
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for SessionSlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

enum ClientMode {
    Sql,
    Replication {
        mode: ReplicationMode,
        user: String,
        database: String,
    },
}

struct AdmittedClient {
    transport: ClientTransport,
    startup: Vec<u8>,
    slot: SessionSlotGuard,
    mode: ClientMode,
}

type SessionJob = Box<dyn FnOnce() + Send + 'static>;

struct WaitingWorker {
    id: usize,
    wake: Arc<Condvar>,
    job: Option<SessionJob>,
}

/// A connection that has not sent its `StartupMessage` yet.
struct PreStartup<S> {
    id: u64,
    since: Instant,
    stream: Weak<S>,
}

struct SessionPool<S> {
    jobs: VecDeque<SessionJob>,
    /// Oldest first.
    pre_startup: VecDeque<PreStartup<S>>,
    /// Ids of connections cut off by [`SessionPool::evict_silent`] whose worker is still returning.
    evicted: Vec<u64>,
    next_id: u64,
    waiters: Vec<WaitingWorker>,
    used_ids: Vec<bool>,
    // Weak: a finished session must close its socket so the client sees EOF.
    streams: Vec<Weak<S>>,
    busy: usize,
    closed: bool,
}

impl<S: HangUp> SessionPool<S> {
    /// Cut off the connection that has kept the server waiting for its first message the longest, to
    /// make room for a new one. If that is not long enough yet, returns how long to wait, and `None`
    /// if there is no such connection.
    ///
    /// At most `max_sessions` connections have a session slot, so whenever the pool is full at least
    /// [`CANCEL_HEADROOM`] others do not. Whoever opens connections and stays silent only ever gets
    /// those, and cannot keep clients and cancel requests out with them.
    fn evict_silent(&mut self) -> Option<Duration> {
        if self.evicted.len() >= MAX_EVICTED {
            return None;
        }
        let oldest = self.pre_startup.front()?;
        let wait = PRE_STARTUP_GRACE.saturating_sub(oldest.since.elapsed());
        if wait.is_zero() {
            if let Some(stream) = oldest.stream.upgrade() {
                stream.hang_up();
            }
            self.evicted.push(oldest.id);
            self.pre_startup.pop_front();
            self.busy = self.busy.saturating_sub(1);
        }
        Some(wait)
    }
}

impl<S> SessionPool<S> {
    fn alloc_worker_id(&mut self) -> usize {
        if let Some(pos) = self.used_ids.iter().position(|used| !*used) {
            self.used_ids[pos] = true;
            pos
        } else {
            let id = self.used_ids.len();
            self.used_ids.push(true);
            id
        }
    }

    fn release_worker_id(&mut self, id: usize) {
        if let Some(slot) = self.used_ids.get_mut(id) {
            *slot = false;
        }
    }

    #[cfg(test)]
    fn ready_waiters(&self) -> usize {
        self.waiters.iter().filter(|w| w.job.is_none()).count()
    }
}

struct BusyGuard<S> {
    pool: Arc<(Mutex<SessionPool<S>>, Condvar)>,
    id: u64,
}

impl<S> Drop for BusyGuard<S> {
    fn drop(&mut self) {
        let mut state = lock(&self.pool.0);
        state.pre_startup.retain(|c| c.id != self.id);
        if let Some(at) = state.evicted.iter().position(|&id| id == self.id) {
            state.evicted.swap_remove(at);
        } else {
            state.busy = state.busy.saturating_sub(1);
        }
    }
}

/// What a connection needs from its listener to become a session.
struct Admission<S> {
    pool: Arc<(Mutex<SessionPool<S>>, Condvar)>,
    id: u64,
    active: Arc<AtomicUsize>,
    max_sessions: usize,
}

impl<S> Admission<S> {
    /// How long the client may take for its first message. Only cancel requests can succeed while
    /// every session slot is taken, and those arrive at once.
    fn initial_frame_deadline(&self, auth_timeout: Duration) -> Instant {
        if self.active.load(Ordering::Acquire) >= self.max_sessions {
            deadline_after(CANCEL_HEADROOM_TIMEOUT.min(auth_timeout))
        } else {
            deadline_after(auth_timeout)
        }
    }

    /// Reserve a session slot for a client whose `StartupMessage` has arrived.
    fn acquire_slot(&self) -> Option<SessionSlotGuard> {
        let slot = SessionSlotGuard::try_acquire(&self.active, self.max_sessions)?;
        lock(&self.pool.0).pre_startup.retain(|c| c.id != self.id);
        Some(slot)
    }
}

/// Tracks whether the current worker is tearing down a closed session (`drop_session_box`), so
/// `Sessions::spawn` knows a worker is about to become idle instead of spawning a burst thread.
struct ClosingSlot {
    count: Arc<AtomicUsize>,
    marked: bool,
}

impl ClosingSlot {
    fn mark(&mut self) {
        if !self.marked {
            self.marked = true;
            self.count.fetch_add(1, Ordering::Release);
        }
    }
}

impl Drop for ClosingSlot {
    fn drop(&mut self) {
        if self.marked {
            self.count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct WorkerIdGuard<S> {
    pool: Arc<(Mutex<SessionPool<S>>, Condvar)>,
    id: usize,
}

impl<S> Drop for WorkerIdGuard<S> {
    fn drop(&mut self) {
        let mut state = self.pool.0.lock().unwrap_or_else(|e| e.into_inner());
        state.waiters.retain(|w| w.id != self.id);
        state.release_worker_id(self.id);
    }
}

fn session_worker_loop<S>(
    pool: Arc<(Mutex<SessionPool<S>>, Condvar)>,
    worker_id: usize,
    max_idle: usize,
) {
    let _id_guard = WorkerIdGuard {
        pool: Arc::clone(&pool),
        id: worker_id,
    };
    let my_wake = Arc::new(Condvar::new());
    loop {
        let job = {
            let mut state = pool.0.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                break;
            }
            if let Some(job) = state.jobs.pop_front() {
                pool.1.notify_one();
                Some(job)
            } else if state.waiters.len() >= max_idle {
                None
            } else {
                state.waiters.push(WaitingWorker {
                    id: worker_id,
                    wake: Arc::clone(&my_wake),
                    job: None,
                });
                let deadline = Instant::now() + IDLE_WORKER_TIMEOUT;
                loop {
                    let Some(pos) = state.waiters.iter().position(|w| w.id == worker_id) else {
                        break None;
                    };
                    if state.closed {
                        state.waiters.swap_remove(pos);
                        break None;
                    }
                    if let Some(job) = state.waiters[pos].job.take() {
                        state.waiters.swap_remove(pos);
                        break Some(job);
                    }
                    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                        state.waiters.swap_remove(pos);
                        break None;
                    };
                    if left.is_zero() {
                        state.waiters.swap_remove(pos);
                        break None;
                    }
                    let (next_state, wait_res) = my_wake
                        .wait_timeout(state, left)
                        .unwrap_or_else(|e| e.into_inner());
                    state = next_state;
                    if wait_res.timed_out() {
                        if let Some(pos) = state.waiters.iter().position(|w| w.id == worker_id) {
                            if !state.closed
                                && let Some(job) = state.waiters[pos].job.take()
                            {
                                state.waiters.swap_remove(pos);
                                break Some(job);
                            }
                            state.waiters.swap_remove(pos);
                        }
                        break None;
                    }
                }
            }
        };
        let Some(job) = job else {
            break;
        };
        job();
    }
}

/// The pooled session worker threads of one accept loop.
struct Sessions<S> {
    pool: Arc<(Mutex<SessionPool<S>>, Condvar)>,
    workers: Vec<thread::JoinHandle<()>>,
    active: Arc<AtomicUsize>,
    closing: Arc<AtomicUsize>,
    max_sessions: usize,
    #[cfg(test)]
    spawned_workers: usize,
}

impl<S: HangUp> Sessions<S> {
    fn new(max_sessions: usize) -> Self {
        Self {
            pool: Arc::new((
                Mutex::new(SessionPool {
                    jobs: VecDeque::new(),
                    pre_startup: VecDeque::new(),
                    evicted: Vec::new(),
                    next_id: 0,
                    waiters: Vec::new(),
                    used_ids: Vec::new(),
                    streams: Vec::new(),
                    busy: 0,
                    closed: false,
                }),
                Condvar::new(),
            )),
            workers: Vec::new(),
            active: Arc::new(AtomicUsize::new(0)),
            closing: Arc::new(AtomicUsize::new(0)),
            max_sessions,
            #[cfg(test)]
            spawned_workers: 0,
        }
    }

    /// Forget the workers that have left, which releases their stacks: a thread that has ended keeps
    /// its stack until somebody joins or drops it. Returns when to look again, if any are left.
    fn reap(&mut self) -> Option<Duration> {
        self.workers.retain(|handle| !handle.is_finished());
        (!self.workers.is_empty()).then_some(REAP_INTERVAL)
    }

    /// Serve `stream` on a pooled session worker thread. `admit` runs there first, before any Blood
    /// session exists: it handles `CancelRequest` (even when all `max_sessions` slots are busy),
    /// optional TLS 1.3 upgrade, authentication, and replication privilege checks, returning an
    /// [`AdmittedClient`] or `None` to close.
    #[allow(clippy::too_many_arguments)]
    fn spawn<A>(
        &mut self,
        stream: S,
        engine: Engine,
        shutdown: Arc<AtomicBool>,
        lock_waiter: Arc<LockWaiter>,
        accept_wake: Arc<AcceptWake>,
        admit: A,
    ) where
        A: FnOnce(Arc<S>, &Engine, &AtomicBool, &Admission<S>) -> Option<AdmittedClient>
            + Send
            + 'static,
    {
        self.reap();
        let limit = self.max_sessions.saturating_add(CANCEL_HEADROOM);
        loop {
            let mut state = lock(&self.pool.0);
            if state.busy < limit {
                break;
            }
            let wait = state.evict_silent();
            drop(state);
            match wait {
                _ if shutdown.load(Ordering::Acquire) => return,
                Some(wait) => thread::sleep(wait.min(Duration::from_millis(1))),
                None => {
                    let refusal = fatal_error("53300", "sorry, too many clients already");
                    stream.write_refusal(&refusal);
                    return;
                }
            }
        }
        let stream = Arc::new(stream);
        let weak = Arc::downgrade(&stream);
        let id = {
            let mut state = lock(&self.pool.0);
            state.next_id += 1;
            let id = state.next_id;
            state.pre_startup.push_back(PreStartup {
                id,
                since: Instant::now(),
                stream: Weak::clone(&weak),
            });
            id
        };
        let admission = Admission {
            pool: Arc::clone(&self.pool),
            id,
            active: Arc::clone(&self.active),
            max_sessions: self.max_sessions,
        };
        let pool_for_guard = Arc::clone(&self.pool);
        let closing_for_job = Arc::clone(&self.closing);
        let job: SessionJob = Box::new(move || {
            let _busy = BusyGuard {
                pool: pool_for_guard,
                id,
            };
            let mut closing = ClosingSlot {
                count: closing_for_job,
                marked: false,
            };
            if let Some(AdmittedClient {
                mut transport,
                startup,
                slot,
                mode,
            }) = admit(stream, &engine, &shutdown, &admission)
            {
                match mode {
                    ClientMode::Sql => {
                        run_session(
                            &mut transport,
                            engine,
                            &shutdown,
                            &startup,
                            &mut closing,
                            &lock_waiter,
                            &accept_wake,
                        );
                    }
                    ClientMode::Replication {
                        mode,
                        user,
                        database,
                    } => {
                        let eng_check = engine.clone();
                        repl::run_walsender(
                            &mut transport,
                            engine,
                            &shutdown,
                            mode,
                            &user,
                            &database,
                        );
                        if eng_check.is_poisoned() {
                            lock_waiter.notify();
                            accept_wake.wake();
                        }
                    }
                }
                drop(transport);
                drop(slot);
            }
        });

        // Prefer waking the lowest-ID idle worker so steady-state traffic stays concentrated on a
        // minimal set of threads instead of rotating through burst workers and warming extra glibc
        // malloc arenas and Blood generational slabs.
        let spawn_id = {
            let mut state = self.pool.0.lock().unwrap_or_else(|e| e.into_inner());
            state.streams.retain(|w| w.strong_count() > 0);
            state.streams.push(weak);
            state.busy += 1;
            if let Some(best) = state
                .waiters
                .iter_mut()
                .filter(|w| w.job.is_none())
                .min_by_key(|w| w.id)
            {
                best.job = Some(job);
                best.wake.notify_one();
                None
            } else {
                state.jobs.push_back(job);
                if !self.workers.is_empty() && state.busy < self.max_sessions {
                    let start = Instant::now();
                    let mut deadline = start
                        + if self.closing.load(Ordering::Acquire) > 0 {
                            WORKER_CLOSING_GRACE
                        } else {
                            WORKER_REUSE_GRACE
                        };
                    while !state.jobs.is_empty() && !state.closed {
                        let now = Instant::now();
                        if now >= deadline {
                            let closing_deadline = start + WORKER_CLOSING_GRACE;
                            if self.closing.load(Ordering::Acquire) > 0 && now < closing_deadline {
                                deadline = closing_deadline;
                            } else {
                                break;
                            }
                        }
                        let left = deadline.saturating_duration_since(now);
                        if left.is_zero() {
                            break;
                        }
                        let (next_state, _) = self
                            .pool
                            .1
                            .wait_timeout(state, left)
                            .unwrap_or_else(|e| e.into_inner());
                        state = next_state;
                    }
                }
                if !state.closed && !state.jobs.is_empty() {
                    Some(state.alloc_worker_id())
                } else {
                    None
                }
            }
        };

        if let Some(worker_id) = spawn_id {
            let pool = Arc::clone(&self.pool);
            let max_idle = self.max_sessions.min(MAX_IDLE_WORKERS);
            let spawned = thread::Builder::new()
                .name("bloodgres-session".into())
                .stack_size(8 * 1024 * 1024)
                .spawn(move || session_worker_loop(pool, worker_id, max_idle));
            match spawned {
                Ok(handle) => {
                    self.workers.push(handle);
                    #[cfg(test)]
                    {
                        self.spawned_workers += 1;
                    }
                }
                Err(e) => {
                    eprintln!("bloodgres: failed to spawn session thread: {e}");
                    let mut state = self.pool.0.lock().unwrap_or_else(|e| e.into_inner());
                    state.release_worker_id(worker_id);
                    if state.jobs.pop_back().is_some() {
                        state.busy = state.busy.saturating_sub(1);
                        state.pre_startup.retain(|c| c.id != id);
                    }
                }
            }
        }
    }

    /// Unblock every session's socket I/O, re-signal query cancellation, and join every thread.
    fn close(self, engine: &Engine, lock_waiter: &LockWaiter) {
        let streams = {
            let mut state = self.pool.0.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.jobs.clear();
            for w in &mut state.waiters {
                w.job = None;
                w.wake.notify_one();
            }
            std::mem::take(&mut state.streams)
        };
        self.pool.1.notify_all();
        for stream in &streams {
            if let Some(stream) = stream.upgrade() {
                stream.hang_up();
            }
        }
        if !engine.is_poisoned() {
            let _ = engine.cancel_all();
        }
        lock_waiter.notify();
        for handle in self.workers {
            let mut re_signals = 0u32;
            while !handle.is_finished() && re_signals < 100 && !engine.is_poisoned() {
                if re_signals < 3 {
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
                let _ = engine.cancel_all();
                lock_waiter.notify();
                re_signals += 1;
            }
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn accept_tcp_loop(
    listener: TcpListener,
    engine: Engine,
    shutdown: Arc<AtomicBool>,
    auth: Arc<TcpAuthConfig>,
    max_sessions: usize,
    lock_waiter: Arc<LockWaiter>,
    accept_wake: Arc<AcceptWake>,
) {
    let mut sessions = Sessions::new(max_sessions);
    while !shutdown.load(Ordering::Acquire) {
        if engine.is_poisoned() {
            poison_and_wake(&shutdown, &lock_waiter, &accept_wake, None);
            break;
        }
        #[cfg(unix)]
        if !accept_wake.wait_readable(listener.as_raw_fd(), &shutdown, sessions.reap()) {
            break;
        }
        // Drain up to 64 queued connections per wake so a connection flood cannot starve shutdown.
        let mut drained = 0usize;
        while drained < 64 && !shutdown.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    drained += 1;
                    if shutdown.load(Ordering::Acquire) || engine.is_poisoned() {
                        if engine.is_poisoned() {
                            poison_and_wake(&shutdown, &lock_waiter, &accept_wake, None);
                        }
                        drop(stream);
                        break;
                    }
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_nonblocking(false);
                    let auth = Arc::clone(&auth);
                    let lw_admit = Arc::clone(&lock_waiter);
                    let aw_admit = Arc::clone(&accept_wake);
                    sessions.spawn(
                        stream,
                        engine.clone(),
                        Arc::clone(&shutdown),
                        Arc::clone(&lock_waiter),
                        Arc::clone(&accept_wake),
                        move |stream, engine, shutdown, admission| {
                            admit_tcp(
                                stream,
                                engine,
                                shutdown,
                                &auth,
                                admission,
                                &lw_admit,
                                &aw_admit,
                            )
                        },
                    );
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    break;
                }
                // e.g. running out of descriptors (`EMFILE`): back off briefly while keeping
                // shutdown wakeable.
                Err(_) => {
                    #[cfg(unix)]
                    accept_wake.backoff(10, &shutdown);
                    #[cfg(not(unix))]
                    thread::sleep(Duration::from_millis(10));
                    break;
                }
            }
        }
    }
    // Refuse new connections while the sessions are still winding down.
    drop(listener);
    sessions.close(&engine, &lock_waiter);
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn accept_unix_loop(
    listener: UnixListener,
    engine: Engine,
    shutdown: Arc<AtomicBool>,
    max_sessions: usize,
    auth_timeout: Duration,
    lock_waiter: Arc<LockWaiter>,
    accept_wake: Arc<AcceptWake>,
) {
    let mut sessions = Sessions::new(max_sessions);
    while !shutdown.load(Ordering::Acquire) {
        if engine.is_poisoned() {
            poison_and_wake(&shutdown, &lock_waiter, &accept_wake, None);
            break;
        }
        if !accept_wake.wait_readable(listener.as_raw_fd(), &shutdown, sessions.reap()) {
            break;
        }
        let mut drained = 0usize;
        while drained < 64 && !shutdown.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    drained += 1;
                    if shutdown.load(Ordering::Acquire) || engine.is_poisoned() {
                        if engine.is_poisoned() {
                            poison_and_wake(&shutdown, &lock_waiter, &accept_wake, None);
                        }
                        drop(stream);
                        break;
                    }
                    let _ = stream.set_nonblocking(false);
                    // Only this user can reach the socket, so no password is requested, but we
                    // still intercept `CancelRequest` before opening a Blood session so
                    // cancellation never blocks behind an executing query's engine lock.
                    let lw_admit = Arc::clone(&lock_waiter);
                    let aw_admit = Arc::clone(&accept_wake);
                    sessions.spawn(
                        stream,
                        engine.clone(),
                        Arc::clone(&shutdown),
                        Arc::clone(&lock_waiter),
                        Arc::clone(&accept_wake),
                        move |stream, engine, shutdown, admission| {
                            admit_unix(
                                stream,
                                engine,
                                shutdown,
                                admission,
                                auth_timeout,
                                &lw_admit,
                                &aw_admit,
                            )
                        },
                    );
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    break;
                }
                Err(_) => {
                    accept_wake.backoff(10, &shutdown);
                    break;
                }
            }
        }
    }
    drop(listener);
    sessions.close(&engine, &lock_waiter);
}

/// Stop the whole server after a trap, and log why.
pub(crate) fn shut_down_poisoned(shutdown: &AtomicBool, cause: Option<&Error>) {
    let first = !shutdown.swap(true, Ordering::AcqRel);
    if worth_logging(first, cause) {
        eprintln!(
            "bloodgres: shutting down: {}",
            cause.unwrap_or(&Error::Poisoned)
        );
    }
}

fn poison_and_wake(
    shutdown: &AtomicBool,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
    cause: Option<&Error>,
) {
    shut_down_poisoned(shutdown, cause);
    lock_waiter.notify();
    accept_wake.wake();
}

/// A trap carries the only record of what went wrong, so it is logged even if an accept loop or
/// another session noticed the poisoned engine first. The rest is logged once.
fn worth_logging(first: bool, cause: Option<&Error>) -> bool {
    first || matches!(cause, Some(Error::Trap { .. }))
}

enum InitialFrame {
    Startup(Vec<u8>),
    Cancel { pid: i32, secret: i32 },
}

fn handle_cancel(
    engine: &Engine,
    shutdown: &AtomicBool,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
    pid: i32,
    secret: i32,
) {
    match engine.cancel_query(pid, secret) {
        Ok(canceled) => {
            if canceled {
                lock_waiter.notify();
            }
        }
        Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
            poison_and_wake(shutdown, lock_waiter, accept_wake, Some(&e));
        }
        Err(e) => {
            eprintln!("bloodgres: cancel request failed: {e}");
        }
    }
}

/// Parse the `StartupMessage`, before anything is asked of the client.
fn read_startup_info(
    transport: &mut ClientTransport,
    startup: &[u8],
    deadline: Instant,
) -> Option<StartupInfo> {
    let (code, message) = match repl::parse_startup_info(startup) {
        // The engine takes no name for the bootstrap superuser.
        Ok(info) if info.user.is_empty() => (
            "28000",
            "no PostgreSQL user name specified in startup packet",
        ),
        Ok(info) => return Some(info),
        Err(message) => ("08P01", message),
    };
    reject(transport, code, message, deadline);
    None
}

/// Look up the role and database a client asks for.
#[allow(clippy::too_many_arguments)]
fn lookup_client(
    transport: &mut ClientTransport,
    info: &StartupInfo,
    engine: &Engine,
    shutdown: &AtomicBool,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
    deadline: Instant,
) -> Option<Lookup> {
    let database = match info.replication {
        None => &info.sql_database,
        Some(ReplicationMode::Database) => &info.database,
        // Physical replication is not bound to a database.
        Some(ReplicationMode::Physical) => "postgres",
    };
    match lookup_role(engine, &info.user, database, deadline, shutdown) {
        Ok(lookup) if lookup.role != LookupOutcome::Failed => return Some(lookup),
        Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
            poison_and_wake(shutdown, lock_waiter, accept_wake, Some(&e));
            return None;
        }
        Ok(_) | Err(_) => {}
    }
    if !shutdown.load(Ordering::Acquire) && Instant::now() < deadline {
        reject(transport, "XX000", "failed to look up the role", deadline);
    }
    None
}

/// Refuse an authenticated client whose role does not exist or may not log in, or whose database does
/// not exist. The engine is no help: until the first `CREATE ROLE` it takes any name for the
/// superuser, and it creates any database a client names.
fn admit_role(
    transport: &mut ClientTransport,
    info: &StartupInfo,
    lookup: &Lookup,
    engine: &Engine,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Option<()> {
    let user = &info.user;
    let can_create_db = match &lookup.role {
        LookupOutcome::Found(role) if !role.can_login => {
            let message = format!("role \"{user}\" is not permitted to log in");
            reject(transport, "28000", &message, deadline);
            return None;
        }
        LookupOutcome::Found(role) => role.can_create_db,
        LookupOutcome::CatalogMissing if user == "postgres" => true,
        LookupOutcome::CatalogMissing | LookupOutcome::RoleAbsent | LookupOutcome::Failed => {
            let message = format!("role \"{user}\" does not exist");
            reject(transport, "28000", &message, deadline);
            return None;
        }
    };
    if lookup.database_exists {
        return Some(());
    }
    let database = match info.replication {
        None => &info.sql_database,
        Some(_) => &info.database,
    };
    // Naming a new database creates it, for roles that could create it with SQL.
    if !can_create_db || engine.is_standby() {
        let message = format!("database \"{database}\" does not exist");
        reject(transport, "3D000", &message, deadline);
        return None;
    }
    // The engine would make `postgres` its owner, and then nobody else could create anything in it.
    if user != "postgres" && create_database_for(engine, user, database, deadline, shutdown).is_err() {
        let message = format!("failed to create database \"{database}\"");
        reject(transport, "XX000", &message, deadline);
        return None;
    }
    Some(())
}

/// Enforce the replication privilege gate (`rolsuper || rolreplication`) after authentication.
fn resolve_client_mode(
    transport: &mut ClientTransport,
    info: StartupInfo,
    engine: &Engine,
    shutdown: &AtomicBool,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
    deadline: Instant,
) -> Option<ClientMode> {
    if let Some(value) = &info.invalid_replication {
        let message = format!("invalid value for parameter \"replication\": \"{value}\"");
        reject(transport, "22023", &message, deadline);
        return None;
    }
    let Some(repl_mode) = info.replication else {
        return Some(ClientMode::Sql);
    };

    match repl::check_replication_privilege(engine, &info.user, deadline, shutdown) {
        Ok(ReplPrivResult::Allowed) => Some(ClientMode::Replication {
            mode: repl_mode,
            user: info.user,
            database: info.database,
        }),
        Ok(ReplPrivResult::CannotLogin) => {
            reject(transport, "28000", "role is not permitted to log in", deadline);
            None
        }
        Ok(ReplPrivResult::Denied) => {
            reject(
                transport,
                "42501",
                "must be superuser or replication role to start walsender",
                deadline,
            );
            None
        }
        Ok(ReplPrivResult::Failed) => {
            if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
                return None;
            }
            reject(
                transport,
                "XX000",
                "failed to verify replication privileges",
                deadline,
            );
            None
        }
        Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
            poison_and_wake(shutdown, lock_waiter, accept_wake, Some(&e));
            None
        }
        Err(_) => {
            if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
                return None;
            }
            reject(
                transport,
                "XX000",
                "failed to verify replication privileges",
                deadline,
            );
            None
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn admit_unix(
    stream: Arc<UnixStream>,
    engine: &Engine,
    shutdown: &AtomicBool,
    admission: &Admission<UnixStream>,
    auth_timeout: Duration,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
) -> Option<AdmittedClient> {
    let deadline = admission.initial_frame_deadline(auth_timeout);
    let mut transport = ClientTransport::Unix(SharedUnix::new(stream));
    match read_initial_frame_plain(&mut transport, deadline)? {
        InitialFrame::Cancel { pid, secret } => {
            handle_cancel(engine, shutdown, lock_waiter, accept_wake, pid, secret);
            None
        }
        InitialFrame::Startup(startup) => {
            let info = read_startup_info(&mut transport, &startup, deadline)?;
            let Some(slot) = admission.acquire_slot() else {
                reject(
                    &mut transport,
                    "53300",
                    "sorry, too many clients already",
                    deadline,
                );
                return None;
            };
            let lookup = lookup_client(
                &mut transport,
                &info,
                engine,
                shutdown,
                lock_waiter,
                accept_wake,
                deadline,
            )?;
            admit_role(&mut transport, &info, &lookup, engine, shutdown, deadline)?;
            let mode = resolve_client_mode(
                &mut transport,
                info,
                engine,
                shutdown,
                lock_waiter,
                accept_wake,
                deadline,
            )?;
            // Wake periodically while idle to flush async notifications and check COPY deadlines.
            transport.set_read_deadline(None);
            transport.set_write_deadline(None);
            transport.set_read_timeout(IDLE_POLL_INTERVAL).ok()?;
            transport.set_write_timeout(WRITE_STEP_TIMEOUT).ok()?;
            Some(AdmittedClient {
                transport,
                startup,
                slot,
                mode,
            })
        }
    }
}

/// Admit a TCP client: handle `CancelRequest`, optional TLS 1.3 upgrade (`SSLRequest` -> `'S'`),
/// `require_tls` enforcement, session slot reservation, and cleartext or SCRAM-SHA-256[-PLUS]
/// authentication.
#[allow(clippy::too_many_arguments)]
fn admit_tcp(
    stream: Arc<TcpStream>,
    engine: &Engine,
    shutdown: &AtomicBool,
    auth: &TcpAuthConfig,
    admission: &Admission<TcpStream>,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
) -> Option<AdmittedClient> {
    let auth_deadline = deadline_after(auth.auth_timeout);
    let initial_deadline = admission.initial_frame_deadline(auth.auth_timeout);
    let mut transport = ClientTransport::Tcp(SharedTcp::new(stream));

    let startup = match read_initial_frame_tcp(&mut transport, auth, shutdown, initial_deadline)? {
        InitialFrame::Cancel { pid, secret } => {
            handle_cancel(engine, shutdown, lock_waiter, accept_wake, pid, secret);
            return None;
        }
        InitialFrame::Startup(startup) => startup,
    };
    let info = read_startup_info(&mut transport, &startup, initial_deadline)?;

    if !transport.is_tls() && (auth.require_tls || auth.auth_mode == AuthMode::ScramSha256Plus) {
        reject(
            &mut transport,
            "28000",
            "no pg_hba.conf entry for host \"127.0.0.1\", no encryption",
            initial_deadline,
        );
        return None;
    }

    let Some(slot) = admission.acquire_slot() else {
        reject(
            &mut transport,
            "53300",
            "sorry, too many clients already",
            initial_deadline,
        );
        return None;
    };

    let lookup = match auth.auth_mode {
        AuthMode::Cleartext => authenticate_cleartext(
            &mut transport,
            &info,
            engine,
            shutdown,
            lock_waiter,
            accept_wake,
            auth,
            auth_deadline,
        )?,
        AuthMode::ScramSha256 | AuthMode::ScramSha256Plus => authenticate_scram(
            &mut transport,
            &info,
            engine,
            shutdown,
            lock_waiter,
            accept_wake,
            auth,
            auth_deadline,
        )?,
    };
    admit_role(
        &mut transport,
        &info,
        &lookup,
        engine,
        shutdown,
        auth_deadline,
    )?;

    let mode = resolve_client_mode(
        &mut transport,
        info,
        engine,
        shutdown,
        lock_waiter,
        accept_wake,
        auth_deadline,
    )?;

    // An authenticated session may idle indefinitely; wake periodically to flush async
    // notifications and check idle COPY deadlines without busy-spinning.
    transport.set_read_deadline(None);
    transport.set_write_deadline(None);
    transport.set_read_timeout(IDLE_POLL_INTERVAL).ok()?;
    transport.set_write_timeout(WRITE_STEP_TIMEOUT).ok()?;
    Some(AdmittedClient {
        transport,
        startup,
        slot,
        mode,
    })
}

/// Ask for a password and check it against the role's, without telling a wrong password from a role
/// that does not exist or has none.
#[allow(clippy::too_many_arguments)]
fn authenticate_cleartext(
    transport: &mut ClientTransport,
    info: &StartupInfo,
    engine: &Engine,
    shutdown: &AtomicBool,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
    auth: &TcpAuthConfig,
    deadline: Instant,
) -> Option<Lookup> {
    write_all_by(transport, &[b'R', 0, 0, 0, 8, 0, 0, 0, 3], deadline)?;
    if let Some(mut given) = read_password(transport, deadline) {
        let lookup = lookup_client(
            transport,
            info,
            engine,
            shutdown,
            lock_waiter,
            accept_wake,
            deadline,
        );
        let ok = lookup.as_ref().and_then(|lookup| {
            check_cleartext_password(
                &lookup.role,
                &given,
                auth.tcp_token.as_deref(),
                deadline,
                shutdown,
            )
        });
        zeroize_bytes(&mut given);
        if ok? {
            return lookup;
        }
    }
    reject(transport, "28P01", "password authentication failed", deadline);
    None
}

/// Complete RFC 5802 / RFC 7677 `SCRAM-SHA-256` or `SCRAM-SHA-256-PLUS` authentication over
/// `transport`. On success, `AuthenticationSASLFinal` has been flushed and `run_session` will
/// immediately feed `startup` to Blood to emit `AuthenticationOk` + `ReadyForQuery`.
#[allow(clippy::too_many_arguments)]
fn authenticate_scram(
    transport: &mut ClientTransport,
    info: &StartupInfo,
    engine: &Engine,
    shutdown: &AtomicBool,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
    auth: &TcpAuthConfig,
    deadline: Instant,
) -> Option<Lookup> {
    #[cfg(feature = "tls")]
    let channel_binding = if transport.is_tls() {
        auth.tls.as_ref().and_then(|t| t.channel_binding_hash())
    } else {
        None
    };
    #[cfg(not(feature = "tls"))]
    let channel_binding: Option<&[u8]> = None;

    let mut scram = match ScramServer::new(auth.auth_mode, channel_binding) {
        Ok(s) => s,
        Err(err) => {
            reject(transport, err.sqlstate, err.message, deadline);
            return None;
        }
    };

    // 1. Send AuthenticationSASL (code 10).
    let sasl_frame = scram.authentication_sasl_frame();
    write_all_by(transport, &sasl_frame, deadline)?;

    // 2. Read SASLInitialResponse ('p') and strictly validate BEFORE querying any role catalog (M1).
    let init_body = match read_sasl_message(transport, deadline) {
        SaslRead::Message(body) => body,
        SaslRead::Malformed(msg) => {
            reject(transport, "08P01", msg, deadline);
            return None;
        }
        SaslRead::ClosedOrTimeout => return None,
    };
    let parsed_first = match scram.parse_initial_response(&init_body) {
        Ok(parsed) => parsed,
        Err(err) => {
            reject(transport, err.sqlstate, err.message, deadline);
            return None;
        }
    };

    let Some(postgres_verifier) = auth.postgres_verifier.as_ref() else {
        reject(transport, "XX000", "SCRAM verifier unavailable", deadline);
        return None;
    };

    // 3. Resolve role credentials with explicit deadline & shutdown bounds (H2, M1).
    let resolved = match resolve_role(
        engine,
        auth.role_lookup.as_ref(),
        postgres_verifier,
        &auth.mock_secret,
        auth.mock_iterations,
        &info.user,
        deadline,
        shutdown,
    ) {
        Ok(role) => role,
        Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
            poison_and_wake(shutdown, lock_waiter, accept_wake, Some(&e));
            return None;
        }
        Err(_) => {
            if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
                return None;
            }
            reject(
                transport,
                "XX000",
                "failed to resolve role credentials",
                deadline,
            );
            return None;
        }
    };

    // 4. Send AuthenticationSASLContinue (code 11).
    let continue_frame = match scram.build_server_first(parsed_first, resolved) {
        Ok(frame) => frame,
        Err(err) => {
            reject(transport, err.sqlstate, err.message, deadline);
            return None;
        }
    };
    write_all_by(transport, &continue_frame, deadline)?;

    // 5. Read SASLResponse ('p').
    let final_body = match read_sasl_message(transport, deadline) {
        SaslRead::Message(body) => body,
        SaslRead::Malformed(msg) => {
            reject(transport, "08P01", msg, deadline);
            return None;
        }
        SaslRead::ClosedOrTimeout => return None,
    };

    // 6. Verify channel binding, nonce, and ClientProof in constant time.
    let verified = match scram.handle_client_final(&final_body) {
        Ok(v) => v,
        Err(err) => {
            reject(transport, err.sqlstate, err.message, deadline);
            return None;
        }
    };

    // 7. Look the role up again right after the proof (H3 drop-role / NOLOGIN / password-rotation
    //    race guard). What is found also decides on admission.
    let lookup = lookup_client(
        transport,
        info,
        engine,
        shutdown,
        lock_waiter,
        accept_wake,
        deadline,
    )?;
    if let Err(err) = recheck_after_proof(engine, &verified.resolved, &lookup.role) {
        reject(transport, err.sqlstate, err.message, deadline);
        return None;
    }

    // 8. Send AuthenticationSASLFinal (code 12).
    write_all_by(transport, &verified.final_frame, deadline)?;
    Some(lookup)
}

/// Read the initial untagged PostgreSQL frame (`StartupMessage` or `CancelRequest`) on a Unix
/// socket (turning down SSL/GSSAPI negotiation).
#[cfg(unix)]
fn read_initial_frame_plain(
    transport: &mut ClientTransport,
    deadline: Instant,
) -> Option<InitialFrame> {
    const PROTOCOL_3_0: u32 = 196_608;
    const CANCEL_REQUEST: u32 = 80_877_102;
    const SSL_REQUEST: u32 = 80_877_103;
    const GSSENC_REQUEST: u32 = 80_877_104;
    for _ in 0..3 {
        let mut frame = vec![0u8; 8];
        read_exact_by(transport, &mut frame, deadline)?;
        let len = u32::from_be_bytes(frame[..4].try_into().ok()?) as usize;
        if !(8..=MAX_STARTUP_BYTES).contains(&len) {
            return None;
        }
        match u32::from_be_bytes(frame[4..].try_into().ok()?) {
            SSL_REQUEST | GSSENC_REQUEST if len == 8 => {
                write_all_by(transport, b"N", deadline)?;
            }
            PROTOCOL_3_0 => {
                frame.resize(len, 0);
                read_exact_by(transport, &mut frame[8..], deadline)?;
                return Some(InitialFrame::Startup(frame));
            }
            CANCEL_REQUEST => {
                if len != 16 {
                    return None;
                }
                let mut payload = [0u8; 8];
                let cancel_deadline = deadline.min(deadline_after(CANCEL_BODY_TIMEOUT));
                read_exact_by(transport, &mut payload, cancel_deadline)?;
                let pid = i32::from_be_bytes(payload[..4].try_into().ok()?);
                let secret = i32::from_be_bytes(payload[4..8].try_into().ok()?);
                return Some(InitialFrame::Cancel { pid, secret });
            }
            _ => {
                reject(transport, "0A000", "unsupported frontend protocol", deadline);
                return None;
            }
        }
    }
    None
}

/// Read the initial untagged PostgreSQL frame on TCP, upgrading to TLS 1.3 (`SSLRequest` -> `'S'`)
/// when TLS is configured, and rejecting nested `SSLRequest` frames inside TLS cleanly.
fn read_initial_frame_tcp(
    transport: &mut ClientTransport,
    auth: &TcpAuthConfig,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Option<InitialFrame> {
    const PROTOCOL_3_0: u32 = 196_608;
    const CANCEL_REQUEST: u32 = 80_877_102;
    const SSL_REQUEST: u32 = 80_877_103;
    const GSSENC_REQUEST: u32 = 80_877_104;
    #[cfg(not(feature = "tls"))]
    let _ = (auth, shutdown);

    // At most one `GSSENCRequest` and one `SSLRequest` precede the startup or cancel message.
    for _ in 0..4 {
        let mut frame = vec![0u8; 8];
        read_exact_by(transport, &mut frame, deadline)?;
        let len = u32::from_be_bytes(frame[..4].try_into().ok()?) as usize;
        if !(8..=MAX_STARTUP_BYTES).contains(&len) {
            return None;
        }
        match u32::from_be_bytes(frame[4..].try_into().ok()?) {
            SSL_REQUEST if len == 8 => {
                if transport.is_tls() {
                    reject(
                        transport,
                        "0A000",
                        "nested SSLRequest is not allowed on an encrypted connection",
                        deadline,
                    );
                    return None;
                }
                #[cfg(feature = "tls")]
                if let Some(tls_cfg) = &auth.tls {
                    write_all_by(transport, b"S", deadline)?;
                    upgrade_transport_to_tls(transport, tls_cfg, shutdown, deadline)?;
                    continue;
                }
                write_all_by(transport, b"N", deadline)?;
            }
            GSSENC_REQUEST if len == 8 => {
                write_all_by(transport, b"N", deadline)?;
            }
            PROTOCOL_3_0 => {
                frame.resize(len, 0);
                read_exact_by(transport, &mut frame[8..], deadline)?;
                return Some(InitialFrame::Startup(frame));
            }
            CANCEL_REQUEST => {
                if len != 16 {
                    return None;
                }
                let mut payload = [0u8; 8];
                let cancel_deadline = deadline.min(deadline_after(CANCEL_BODY_TIMEOUT));
                read_exact_by(transport, &mut payload, cancel_deadline)?;
                let pid = i32::from_be_bytes(payload[..4].try_into().ok()?);
                let secret = i32::from_be_bytes(payload[4..8].try_into().ok()?);
                return Some(InitialFrame::Cancel { pid, secret });
            }
            _ => {
                reject(transport, "0A000", "unsupported frontend protocol", deadline);
                return None;
            }
        }
    }
    None
}

/// Perform a blocking TLS 1.3 server handshake on `transport` strictly within `deadline` (H1),
/// replacing `ClientTransport::Tcp` with `ClientTransport::Tls`.
#[cfg(feature = "tls")]
fn upgrade_transport_to_tls(
    transport: &mut ClientTransport,
    tls_cfg: &TlsConfig,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Option<()> {
    let mut io_stream = match transport {
        ClientTransport::Tcp(s) => s.clone(),
        _ => return None,
    };
    io_stream.read_deadline = Some(deadline);
    io_stream.write_deadline = Some(deadline);

    let mut conn = rustls::ServerConnection::new(Arc::clone(tls_cfg.server_config())).ok()?;
    while conn.is_handshaking() {
        if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
            return None;
        }
        match conn.complete_io(&mut io_stream) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    io_stream.read_deadline = None;
    io_stream.write_deadline = None;
    *transport = ClientTransport::Tls(Box::new(rustls::StreamOwned::new(conn, io_stream)));
    Some(())
}

/// The password in a `PasswordMessage`; `None` for anything else.
fn read_password(transport: &mut ClientTransport, deadline: Instant) -> Option<Vec<u8>> {
    let mut header = [0u8; 5];
    read_exact_by(transport, &mut header, deadline)?;
    let len = u32::from_be_bytes(header[1..].try_into().ok()?) as usize;
    if header[0] != b'p' || !(5..=MAX_PASSWORD_BYTES).contains(&len) {
        return None;
    }
    let mut password = vec![0u8; len - 4];
    if read_exact_by(transport, &mut password, deadline).is_none() {
        zeroize_bytes(&mut password);
        return None;
    }
    if password.pop() == Some(0) {
        Some(password)
    } else {
        zeroize_bytes(&mut password);
        None
    }
}

enum SaslRead {
    Message(Vec<u8>),
    Malformed(&'static str),
    ClosedOrTimeout,
}

/// Read a bounded `SASLInitialResponse` or `SASLResponse` (`'p'`) message body within `deadline`.
fn read_sasl_message(transport: &mut ClientTransport, deadline: Instant) -> SaslRead {
    let mut header = [0u8; 5];
    if read_exact_by(transport, &mut header, deadline).is_none() {
        return SaslRead::ClosedOrTimeout;
    }
    if header[0] != b'p' {
        return SaslRead::Malformed("expected SASL response message ('p')");
    }
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len < 4 {
        return SaslRead::Malformed("invalid SASL message length");
    }
    if len > MAX_SASL_MESSAGE_BYTES {
        return SaslRead::Malformed("SASL message exceeds maximum allowed size");
    }
    let mut body = vec![0u8; len - 4];
    if read_exact_by(transport, &mut body, deadline).is_none() {
        return SaslRead::ClosedOrTimeout;
    }
    SaslRead::Message(body)
}

/// `read_exact` that enforces an absolute `deadline` across every underlying socket read (H1),
/// even when a peer slow-drips 1 byte at a time inside a TLS record.
fn read_exact_by(
    transport: &mut ClientTransport,
    mut buf: &mut [u8],
    deadline: Instant,
) -> Option<()> {
    transport.set_read_deadline(Some(deadline));
    transport.set_write_deadline(Some(deadline));
    let mut ok = true;
    while !buf.is_empty() {
        if Instant::now() >= deadline {
            ok = false;
            break;
        }
        match transport.read(buf) {
            Ok(0) => {
                ok = false;
                break;
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                ok = false;
                break;
            }
        }
    }
    transport.set_read_deadline(None);
    transport.set_write_deadline(None);
    ok.then_some(())
}

/// `write_all` + `flush` that enforces an absolute `deadline` across every underlying socket write,
/// ensuring TLS records hit the wire.
fn write_all_by(
    transport: &mut ClientTransport,
    mut data: &[u8],
    deadline: Instant,
) -> Option<()> {
    transport.set_write_deadline(Some(deadline));
    transport.set_read_deadline(Some(deadline));
    let mut ok = true;
    while !data.is_empty() {
        if Instant::now() >= deadline {
            ok = false;
            break;
        }
        match transport.write(data) {
            Ok(0) => {
                ok = false;
                break;
            }
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                ok = false;
                break;
            }
        }
    }
    if ok {
        loop {
            if Instant::now() >= deadline {
                ok = false;
                break;
            }
            match transport.flush() {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
    }
    transport.set_write_deadline(None);
    transport.set_read_deadline(None);
    ok.then_some(())
}

/// Send a fatal error and close the connection.
fn reject(transport: &mut ClientTransport, code: &str, message: &str, deadline: Instant) {
    let now = Instant::now();
    // Always allow a brief bounded window to flush the FATAL ErrorResponse even if `deadline` is
    // nearly reached, while never stalling shutdown.
    let err_deadline = (now + Duration::from_millis(250))
        .max(deadline.min(now + Duration::from_millis(500)));
    let _ = write_all_by(transport, &fatal_error(code, message), err_deadline);
    transport.linger_close(deadline.min(deadline_after(LINGER_TIMEOUT)));
}

/// If `frames`, the last output of a session, end in an `ErrorResponse`, that error with severity
/// `FATAL`: it ends the connection, which is what the severity tells a client. `None` if the session
/// ended without an error.
pub(crate) fn final_error_as_fatal(frames: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0usize;
    let mut last = None;
    while let Some(head) = frames.get(at..at + 5) {
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let end = at + 1 + len.max(4);
        last = Some((at, head[0], frames.get(at + 5..end)?));
        at = end;
    }
    let (start, b'E', body) = last? else {
        return None;
    };
    let mut fields = Vec::with_capacity(body.len() + 2);
    for field in body.split(|&b| b == 0).take_while(|f| !f.is_empty()) {
        match field[0] {
            tag @ (b'S' | b'V') => {
                fields.push(tag);
                fields.extend_from_slice(b"FATAL");
            }
            _ => fields.extend_from_slice(field),
        }
        fields.push(0);
    }
    fields.push(0);
    let mut out = frames[..start].to_vec();
    out.push(b'E');
    out.extend_from_slice(&(fields.len() as u32 + 4).to_be_bytes());
    out.extend_from_slice(&fields);
    Some(out)
}

/// A PostgreSQL `ErrorResponse` of severity `FATAL`.
fn fatal_error(code: &str, message: &str) -> Vec<u8> {
    let mut fields = Vec::new();
    for (tag, value) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', code),
        (b'M', message),
    ] {
        fields.push(tag);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    let mut frame = vec![b'E'];
    frame.extend_from_slice(&(fields.len() as u32 + 4).to_be_bytes());
    frame.extend_from_slice(&fields);
    frame
}

enum PumpOutcome {
    Continue,
    /// Client cleanly sent PostgreSQL `'X'` Terminate.
    CleanTerminate,
    /// Write error, server shutdown, or trap.
    Abort,
}

/// Serve one connection until the client leaves or the server shuts down. `startup` is what was
/// already read from the client.
fn run_session(
    transport: &mut ClientTransport,
    engine: Engine,
    shutdown: &AtomicBool,
    startup: &[u8],
    closing: &mut ClosingSlot,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
) {
    if shutdown.load(Ordering::Acquire) {
        return;
    }
    let mut session = match engine.open_session() {
        Ok(session) => session,
        Err(e) => {
            if engine.is_poisoned() {
                poison_and_wake(shutdown, lock_waiter, accept_wake, Some(&e));
            } else if !shutdown.load(Ordering::Acquire) {
                eprintln!("bloodgres: failed to open session: {e}");
                let _ = transport.write_all_checked(
                    &fatal_error("XX000", "failed to open database session"),
                    shutdown,
                    WRITE_STEP_TIMEOUT,
                );
            }
            return;
        }
    };
    let mut rx = vec![0u8; BUFFER_BYTES];
    let mut tx = vec![0u8; BUFFER_BYTES];
    let mut clean_close = false;
    let is_tls = transport.is_tls();

    if !startup.is_empty() {
        match pump(
            &mut session,
            transport,
            startup,
            &mut tx,
            shutdown,
            lock_waiter,
            accept_wake,
        ) {
            PumpOutcome::Continue => {}
            PumpOutcome::CleanTerminate => {
                if !shutdown.load(Ordering::Acquire) {
                    transport.shutdown_write();
                }
                return;
            }
            PumpOutcome::Abort => return,
        }
    }

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        // Plaintext TCP and Unix sockets already have `SO_RCVTIMEO = IDLE_POLL_INTERVAL` set once
        // at admission (`admit_tcp`/`admit_unix`); only TLS needs a per-read absolute deadline to
        // bound slow-drip partial TLS records without invoking `setsockopt` on every statement.
        if is_tls {
            transport.set_read_deadline(Some(deadline_after(IDLE_POLL_INTERVAL)));
        }
        let read_res = transport.read(&mut rx);
        if is_tls {
            transport.set_read_deadline(None);
        }

        let n = match read_res {
            Ok(0) => {
                clean_close = true;
                break;
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                match pump(
                    &mut session,
                    transport,
                    &[],
                    &mut tx,
                    shutdown,
                    lock_waiter,
                    accept_wake,
                ) {
                    PumpOutcome::Continue => continue,
                    PumpOutcome::CleanTerminate => {
                        clean_close = true;
                        break;
                    }
                    PumpOutcome::Abort => break,
                }
            }
            Err(_) => break,
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match pump(
            &mut session,
            transport,
            &rx[..n],
            &mut tx,
            shutdown,
            lock_waiter,
            accept_wake,
        ) {
            PumpOutcome::Continue => {}
            PumpOutcome::CleanTerminate => {
                clean_close = true;
                break;
            }
            PumpOutcome::Abort => break,
        }
    }

    // L2: send TLS 1.3 `close_notify` cleanly on normal client disconnect / `'X'` Terminate,
    // skipping during forced server shutdown so `Server::drop` never blocks.
    if clean_close && !shutdown.load(Ordering::Acquire) {
        transport.shutdown_write();
    }
    // Mark closing before dropping the Blood session so the accept loop waits briefly to reuse
    // this worker, then notify lock waiters after the rollback inside `drop(session)` completes.
    closing.mark();
    drop(session);
    lock_waiter.notify();
}

/// Write all of `data` to `stream`, aborting promptly on `shutdown` or if the peer makes
/// zero forward progress for `stall_limit`.
fn write_all_checked<W: Write>(
    stream: &mut W,
    mut data: &[u8],
    shutdown: &AtomicBool,
    stall_limit: Duration,
) -> bool {
    let mut stalled_since: Option<Instant> = None;
    while !data.is_empty() {
        if shutdown.load(Ordering::Acquire) {
            return false;
        }
        match stream.write(data) {
            Ok(0) => return false,
            Ok(n) => {
                data = &data[n..];
                stalled_since = None;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                if shutdown.load(Ordering::Acquire) {
                    return false;
                }
                let start = *stalled_since.get_or_insert_with(Instant::now);
                if start.elapsed() >= stall_limit {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Feed `input` to the session and send what it answers.
fn pump(
    session: &mut Session,
    transport: &mut ClientTransport,
    mut input: &[u8],
    tx: &mut Vec<u8>,
    shutdown: &AtomicBool,
    lock_waiter: &LockWaiter,
    accept_wake: &AcceptWake,
) -> PumpOutcome {
    let mut sent = 0;
    loop {
        let gen_before = lock_waiter.generation();
        match session.feed_chunk(input, tx) {
            Ok(FeedStatus::Ok(written)) => {
                lock_waiter.notify();
                if written > 0
                    && !transport.write_all_checked(&tx[..written], shutdown, WRITE_STALL_LIMIT)
                {
                    shrink_response(tx, sent + written);
                    return PumpOutcome::Abort;
                }
                sent += written;
                // A full buffer may hold only the first part of a large response.
                if written >= RESPONSE_CHUNK_BYTES && written == tx.len() {
                    if written > RESPONSE_CHUNK_BYTES {
                        tx.truncate(BUFFER_BYTES);
                        tx.shrink_to_fit();
                    }
                    input = &[];
                    continue;
                }
                shrink_response(tx, sent);
                return PumpOutcome::Continue;
            }
            Ok(FeedStatus::NeedMore) => {
                shrink_response(tx, sent);
                return PumpOutcome::Continue;
            }
            Ok(FeedStatus::WouldBlock) => {
                // Resumable row/table-lock wait: block on `lock_waiter` until another session
                // completes a statement (or up to 1 ms for timeouts / pg_sleep), then retry.
                input = &[];
                if shutdown.load(Ordering::Acquire) {
                    return PumpOutcome::Abort;
                }
                lock_waiter.wait(gen_before, Duration::from_millis(1));
            }
            Ok(FeedStatus::Terminated) => {
                lock_waiter.notify();
                // What the session still had to say: the reason it was refused, or the results of
                // statements sent together with the client's Terminate.
                let output = &tx[..session.last_written()];
                if let Some(error) = final_error_as_fatal(output) {
                    if transport.write_all_checked(&error, shutdown, WRITE_STALL_LIMIT) {
                        transport.linger_close(deadline_after(LINGER_TIMEOUT));
                    }
                    return PumpOutcome::Abort;
                }
                if !output.is_empty()
                    && !transport.write_all_checked(output, shutdown, WRITE_STALL_LIMIT)
                {
                    return PumpOutcome::Abort;
                }
                return PumpOutcome::CleanTerminate;
            }
            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
                shut_down_poisoned(shutdown, Some(&e));
                lock_waiter.notify();
                accept_wake.wake();
                return PumpOutcome::Abort;
            }
            Err(e) => {
                lock_waiter.notify();
                eprintln!("bloodgres: closing a session: {e}");
                // The client can be told why, if what it has got so far is whole.
                let (code, message) = match &e {
                    Error::Io(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                        ("53200", "out of memory")
                    }
                    _ => ("XX000", "internal error, the session ends"),
                };
                shrink_response(tx, sent);
                if sent == 0
                    && transport.write_all_checked(
                        &fatal_error(code, message),
                        shutdown,
                        WRITE_STEP_TIMEOUT,
                    )
                {
                    transport.linger_close(deadline_after(LINGER_TIMEOUT));
                }
                return PumpOutcome::Abort;
            }
        }
    }
}

/// One large result, of which `sent` bytes went out, must not stay allocated for the life of the
/// session: neither the buffer nor what the engine had it in.
fn shrink_response(tx: &mut Vec<u8>, sent: usize) {
    let large = sent.max(tx.capacity()) >= TRIM_FROM_BYTES;
    if tx.capacity() > 64 * 1024 {
        tx.truncate(BUFFER_BYTES);
        tx.shrink_to_fit();
    }
    if large {
        trim_heap();
    }
}

/// Return the memory freed by a large response, and by the engine that built it, to the system.
fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: may be called at any time, from any thread.
        let _ = unsafe { malloc_trim(0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_error_of_a_session_becomes_fatal() {
        let error = |severity: &str| {
            let body = format!("S{severity}\0V{severity}\0C28000\0Mno\0\0");
            let mut f = vec![b'E'];
            f.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
            f.extend_from_slice(body.as_bytes());
            f
        };
        let ready = [b'Z', 0, 0, 0, 5, b'I'];
        assert_eq!(final_error_as_fatal(&error("ERROR")), Some(error("FATAL")));
        assert_eq!(final_error_as_fatal(&error("FATAL")), Some(error("FATAL")));
        let earlier = [&error("ERROR")[..], &ready, &error("ERROR")].concat();
        let expected = [&error("ERROR")[..], &ready, &error("FATAL")].concat();
        assert_eq!(final_error_as_fatal(&earlier), Some(expected));
        assert_eq!(final_error_as_fatal(&[&error("ERROR")[..], &ready].concat()), None);
        assert_eq!(final_error_as_fatal(&[]), None);
        assert_eq!(final_error_as_fatal(&[b'E', 0, 0, 0, 99, 1]), None);
    }

    #[test]
    fn a_trap_is_logged_even_after_shutdown_began() {
        let trap = Error::Trap {
            code: 1,
            message: "integer_overflow".into(),
        };
        assert!(worth_logging(false, Some(&trap)));
        assert!(worth_logging(true, None));
        assert!(!worth_logging(false, None));
        assert!(!worth_logging(false, Some(&Error::Poisoned)));
    }

    #[test]
    fn write_all_checked_aborts_on_shutdown_and_stalls_but_allows_slow_progress() {
        use std::cell::RefCell;

        struct ScriptedWriter {
            steps: RefCell<Vec<io::Result<usize>>>,
            out: RefCell<Vec<u8>>,
            flip_shutdown: Option<Arc<AtomicBool>>,
        }

        impl Write for ScriptedWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let step = {
                    let mut steps = self.steps.borrow_mut();
                    if steps.is_empty() {
                        Err(io::Error::new(io::ErrorKind::TimedOut, "stalled"))
                    } else {
                        steps.remove(0)
                    }
                };
                if let Ok(n) = step {
                    self.out.borrow_mut().extend_from_slice(&buf[..n]);
                } else if let Some(flag) = &self.flip_shutdown {
                    flag.store(true, Ordering::Release);
                }
                step
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // 1. Slow forward progress across WouldBlock + Interrupted + partial writes succeeds.
        let shutdown = AtomicBool::new(false);
        let mut slow = ScriptedWriter {
            steps: RefCell::new(vec![
                Err(io::Error::new(io::ErrorKind::WouldBlock, "full")),
                Ok(2),
                Err(io::Error::new(io::ErrorKind::Interrupted, "eintr")),
                Err(io::Error::new(io::ErrorKind::TimedOut, "slow")),
                Ok(3),
            ]),
            out: RefCell::new(Vec::new()),
            flip_shutdown: None,
        };
        assert!(write_all_checked(
            &mut slow,
            b"hello",
            &shutdown,
            Duration::from_secs(5),
        ));
        assert_eq!(*slow.out.borrow(), b"hello");

        // 2. Shutdown arriving during a write timeout aborts immediately.
        let stop = Arc::new(AtomicBool::new(false));
        let mut shutting = ScriptedWriter {
            steps: RefCell::new(vec![Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "stalled",
            ))]),
            out: RefCell::new(Vec::new()),
            flip_shutdown: Some(Arc::clone(&stop)),
        };
        assert!(!write_all_checked(
            &mut shutting,
            b"hello",
            &stop,
            Duration::from_secs(10),
        ));

        // 3. Persistent zero-progress stall disconnects once stall_limit elapses.
        let mut stall = ScriptedWriter {
            steps: RefCell::new(Vec::new()),
            out: RefCell::new(Vec::new()),
            flip_shutdown: None,
        };
        let t0 = Instant::now();
        assert!(!write_all_checked(
            &mut stall,
            b"hello",
            &AtomicBool::new(false),
            Duration::from_millis(15),
        ));
        assert!(t0.elapsed() >= Duration::from_millis(15));
        assert!(t0.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn poisoned_engine_stops_the_server_and_is_not_checkpointed() {
        let root = std::env::temp_dir().join(format!("bloodgres-poison-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let checkpointed = |dir: &str, poison: bool| {
            let dir = root.join(dir);
            let server = Server::open(&dir).expect("open");
            let address = ("127.0.0.1", server.port());
            if poison {
                server.engine().poison();
                let deadline = Instant::now() + Duration::from_secs(5);
                while TcpStream::connect(address).is_ok() {
                    assert!(Instant::now() < deadline, "the server kept accepting");
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(server.shutdown.load(Ordering::Acquire));
                assert!(matches!(server.checkpoint(), Err(Error::Poisoned)));
            }
            drop(server);
            dir.join("db.bg").exists()
        };
        std::fs::create_dir_all(&root).expect("root");
        assert!(
            checkpointed("healthy", false),
            "closing a healthy engine checkpoints"
        );
        assert!(
            !checkpointed("poisoned", true),
            "a poisoned engine was written out"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn read_pg_frame(stream: &mut impl Read) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 5];
        stream.read_exact(&mut hdr).expect("read frame header");
        let len = u32::from_be_bytes(hdr[1..].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len - 4];
        stream.read_exact(&mut body).expect("read frame body");
        (hdr[0], body)
    }

    fn pg_startup_packet() -> Vec<u8> {
        let body = b"\0\x03\0\0user\0postgres\0database\0app\0\0";
        let mut pkt = Vec::with_capacity(4 + body.len());
        pkt.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
        pkt.extend_from_slice(body);
        pkt
    }

    fn pg_password_packet(token: &str) -> Vec<u8> {
        let len = (token.len() + 1 + 4) as u32;
        let mut pkt = Vec::with_capacity(1 + len as usize);
        pkt.push(b'p');
        pkt.extend_from_slice(&len.to_be_bytes());
        pkt.extend_from_slice(token.as_bytes());
        pkt.push(0);
        pkt
    }

    fn pg_query_packet(sql: &str) -> Vec<u8> {
        let len = (sql.len() + 1 + 4) as u32;
        let mut pkt = Vec::with_capacity(1 + len as usize);
        pkt.push(b'Q');
        pkt.extend_from_slice(&len.to_be_bytes());
        pkt.extend_from_slice(sql.as_bytes());
        pkt.push(0);
        pkt
    }

    fn pg_cancel_packet(pid: i32, secret: i32) -> [u8; 16] {
        let mut pkt = [0u8; 16];
        pkt[0..4].copy_from_slice(&16u32.to_be_bytes());
        pkt[4..8].copy_from_slice(&80_877_102u32.to_be_bytes());
        pkt[8..12].copy_from_slice(&pid.to_be_bytes());
        pkt[12..16].copy_from_slice(&secret.to_be_bytes());
        pkt
    }

    fn start_tcp_session(port: u16, token: &str) -> (TcpStream, i32, i32) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect tcp");
        s.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        s.write_all(&pg_startup_packet()).expect("startup");
        assert_eq!(read_pg_frame(&mut s), (b'R', vec![0, 0, 0, 3]));
        s.write_all(&pg_password_packet(token)).expect("password");
        let mut pid = 0i32;
        let mut secret = 0i32;
        loop {
            let (tag, body) = read_pg_frame(&mut s);
            if tag == b'K' && body.len() == 8 {
                pid = i32::from_be_bytes(body[0..4].try_into().unwrap());
                secret = i32::from_be_bytes(body[4..8].try_into().unwrap());
            } else if tag == b'Z' {
                break;
            }
        }
        assert_ne!(pid, 0);
        assert_ne!(secret, 0);
        (s, pid, secret)
    }

    #[test]
    fn cancel_request_succeeds_when_session_slots_are_full() {
        let srv = Server::from_engine_with_max_sessions(Engine::in_memory().expect("engine"), 2)
            .expect("server");
        let port = srv.port();
        let token = srv.tcp_token().expect("tcp token").to_owned();

        // Fill both TCP session slots.
        let (mut s1, pid1, secret1) = start_tcp_session(port, &token);
        let (s2, _, _) = start_tcp_session(port, &token);

        // Start a slow CPU query on slot 1. It takes seconds on any machine: a larger join would end by
        // itself within half a second, at the limit for its result, and could do so before the cancel.
        const SLOW_QUERY: &str = "SELECT count(*) FROM generate_series(1, 2000) a, \
             generate_series(1, 2000) b WHERE md5(a.a::text || b.b::text) = ''";
        s1.write_all(&pg_query_packet(SLOW_QUERY))
        .expect("send slow query");
        thread::sleep(Duration::from_millis(25));

        // A 3rd StartupMessage must receive FATAL 53300 (`too_many_connections`).
        let mut s3 = TcpStream::connect(("127.0.0.1", port)).expect("connect 3rd");
        s3.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        s3.write_all(&pg_startup_packet()).expect("startup 3rd");
        let (tag, body) = read_pg_frame(&mut s3);
        assert_eq!(tag, b'E', "expected ErrorResponse when full");
        assert!(
            body.split(|&b| b == 0).any(|f| f == b"C53300"),
            "expected SQLSTATE 53300, got {body:?}"
        );

        // A CancelRequest MUST still succeed via CANCEL_HEADROOM even while all slots are full.
        let mut cancel = TcpStream::connect(("127.0.0.1", port)).expect("connect cancel");
        cancel
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        cancel
            .write_all(&pg_cancel_packet(pid1, secret1))
            .expect("send cancel");
        let mut reply = Vec::new();
        cancel
            .read_to_end(&mut reply)
            .expect("cancel closes silently");
        assert!(reply.is_empty());

        // Slot 1 receives SQLSTATE 57014 promptly.
        let mut saw_57014 = false;
        loop {
            let (tag, body) = read_pg_frame(&mut s1);
            if tag == b'E' && body.split(|&b| b == 0).any(|f| f == b"C57014") {
                saw_57014 = true;
            }
            if tag == b'Z' {
                break;
            }
        }
        assert!(saw_57014, "canceled query must fail with 57014");

        // Releasing slot 2 lets a new connection succeed.
        drop(s2);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut s4 = TcpStream::connect(("127.0.0.1", port)).expect("connect s4");
            s4.set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            s4.write_all(&pg_startup_packet()).expect("startup s4");
            let (tag, _) = read_pg_frame(&mut s4);
            if tag == b'R' {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "freed slot never became available"
            );
            thread::sleep(Duration::from_millis(10));
        }

        drop(s1);

        // On Unix, verify the exact same `CANCEL_HEADROOM` + `53300` path on the UDS listener.
        #[cfg(unix)]
        {
            let sock_path = srv.socket_dir().join(format!(".s.PGSQL.{port}"));
            let start_uds = || -> (UnixStream, i32, i32) {
                let mut u = UnixStream::connect(&sock_path).expect("connect uds");
                u.set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("timeout");
                u.write_all(&pg_startup_packet()).expect("uds startup");
                let mut pid = 0i32;
                let mut secret = 0i32;
                loop {
                    let (tag, body) = read_pg_frame(&mut u);
                    if tag == b'K' && body.len() == 8 {
                        pid = i32::from_be_bytes(body[0..4].try_into().unwrap());
                        secret = i32::from_be_bytes(body[4..8].try_into().unwrap());
                    } else if tag == b'Z' {
                        break;
                    }
                }
                (u, pid, secret)
            };

            let (mut u1, upid1, usecret1) = start_uds();
            let (u2, _, _) = start_uds();
            u1.write_all(&pg_query_packet(SLOW_QUERY))
                .expect("uds slow query");
            thread::sleep(Duration::from_millis(25));

            let mut u3 = UnixStream::connect(&sock_path).expect("connect uds 3rd");
            u3.set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            u3.write_all(&pg_startup_packet()).expect("uds startup 3rd");
            let (tag, body) = read_pg_frame(&mut u3);
            assert_eq!(tag, b'E');
            assert!(body.split(|&b| b == 0).any(|f| f == b"C53300"));

            let mut ucancel = UnixStream::connect(&sock_path).expect("connect uds cancel");
            ucancel
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            ucancel
                .write_all(&pg_cancel_packet(upid1, usecret1))
                .expect("send uds cancel");
            let mut ureply = Vec::new();
            ucancel
                .read_to_end(&mut ureply)
                .expect("uds cancel closes silently");
            assert!(ureply.is_empty());

            let mut saw_57014 = false;
            loop {
                let (tag, body) = read_pg_frame(&mut u1);
                if tag == b'E' && body.split(|&b| b == 0).any(|f| f == b"C57014") {
                    saw_57014 = true;
                }
                if tag == b'Z' {
                    break;
                }
            }
            assert!(saw_57014, "canceled UDS query must fail with 57014");
            drop(u2);
            drop(u1);
        }

        drop(srv);
    }

    #[test]
    fn apply_socket_timeout_tolerates_disconnected_sockopt_errors_and_clamps_bounds() {
        let mut seen = Vec::new();
        apply_socket_timeout(Duration::ZERO, |t| {
            seen.push(t);
            Ok(())
        })
        .expect("zero clamped to 1ns");
        apply_socket_timeout(Duration::MAX, |t| {
            seen.push(t);
            Ok(())
        })
        .expect("max clamped to MAX_AUTH_TIMEOUT");
        assert_eq!(
            seen,
            vec![Some(Duration::from_nanos(1)), Some(MAX_AUTH_TIMEOUT)]
        );

        // XNU `sosetoptlock` returns `EINVAL` (`InvalidInput`) once both `SS_CANTRCVMORE` and
        // `SS_CANTSENDMORE` are set on a peer-closed UDS or reset TCP socket.
        for kind in [
            io::ErrorKind::InvalidInput,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::NotConnected,
        ] {
            apply_socket_timeout(Duration::from_millis(50), |_| {
                Err(io::Error::new(kind, "peer disconnected"))
            })
            .expect("disconnected socket timeout error must fall through to drain buffered bytes");
        }

        let err = apply_socket_timeout(Duration::from_millis(50), |_| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "eperm"))
        })
        .expect_err("unrelated setsockopt error must propagate");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn fire_and_forget_uds_cancel_after_peer_close() {
        let srv = Server::in_memory().expect("server");
        let sock_path = srv.socket_dir().join(format!(".s.PGSQL.{}", srv.port()));

        let mut u1 = UnixStream::connect(&sock_path).expect("connect uds");
        u1.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        u1.write_all(&pg_startup_packet()).expect("startup");
        let mut pid = 0i32;
        let mut secret = 0i32;
        loop {
            let (tag, body) = read_pg_frame(&mut u1);
            if tag == b'K' && body.len() == 8 {
                pid = i32::from_be_bytes(body[0..4].try_into().unwrap());
                secret = i32::from_be_bytes(body[4..8].try_into().unwrap());
            } else if tag == b'Z' {
                break;
            }
        }
        assert_ne!(pid, 0);
        assert_ne!(secret, 0);

        // Start a slow CPU query on UDS session `u1`.
        u1.write_all(&pg_query_packet(
            "SELECT count(*) FROM generate_series(1, 2000) a, generate_series(1, 2000) b \
             WHERE md5(a.a::text || b.b::text) = ''",
        ))
        .expect("send slow query");
        thread::sleep(Duration::from_millis(40));

        // Replicate `tokio-postgres::CancelToken::cancel_query` over UDS: write 16-byte
        // CancelRequest, flush, shutdown(Write), and close the client fd immediately without
        // waiting for server EOF! On macOS/XNU this triggers `soisdisconnected` before `accept`
        // or `SharedUnix::read` runs.
        {
            let mut ucancel = UnixStream::connect(&sock_path).expect("connect uds cancel");
            ucancel
                .write_all(&pg_cancel_packet(pid, secret))
                .expect("write cancel");
            ucancel.flush().expect("flush cancel");
            let _ = ucancel.shutdown(Shutdown::Write);
        }

        let started = Instant::now();
        let mut saw_57014 = false;
        loop {
            let (tag, body) = read_pg_frame(&mut u1);
            if tag == b'E' && body.split(|&b| b == 0).any(|f| f == b"C57014") {
                saw_57014 = true;
            }
            if tag == b'Z' {
                break;
            }
        }
        assert!(
            saw_57014,
            "single fire-and-forget UDS CancelRequest must cancel active query with 57014"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "fire-and-forget UDS cancel took {:?}",
            started.elapsed()
        );

        // Direct deterministic test of `read_initial_frame_plain` on a peer-closed `UnixStream`:
        // on macOS/XNU, dropping the peer immediately sets `SS_CANTRCVMORE | SS_CANTSENDMORE`
        // so `setsockopt(SO_RCVTIMEO)` returns `EINVAL` even while the 16 bytes sit in `so_rcv`.
        let (mut client_end, server_end) = UnixStream::pair().expect("unix stream pair");
        client_end
            .write_all(&pg_cancel_packet(777, 0x1234_5678))
            .expect("write cancel to pair");
        client_end.flush().expect("flush pair");
        let _ = client_end.shutdown(Shutdown::Write);
        drop(client_end);

        let mut transport = ClientTransport::Unix(SharedUnix::new(Arc::new(server_end)));
        match read_initial_frame_plain(&mut transport, deadline_after(Duration::from_secs(2))) {
            Some(InitialFrame::Cancel { pid, secret }) => {
                assert_eq!(pid, 777);
                assert_eq!(secret, 0x1234_5678);
            }
            _ => panic!("read_initial_frame_plain must read CancelRequest after peer UDS close"),
        }

        drop(u1);
        drop(srv);
    }

    #[test]
    fn a7_workers_that_left_are_forgotten_without_another_connection() {
        struct DummyStream;
        impl HangUp for DummyStream {
            fn hang_up(&self) {}
            fn write_refusal(&self, _bytes: &[u8]) {}
        }

        let engine = Engine::in_memory().expect("in-memory engine");
        // No session may be kept waiting, so each worker leaves after its one job.
        let mut sessions = Sessions::<DummyStream>::new(0);
        assert_eq!(sessions.reap(), None);
        let lock_waiter = Arc::new(LockWaiter::new());
        for _ in 0..3 {
            sessions.spawn(
                DummyStream,
                engine.clone(),
                Arc::new(AtomicBool::new(false)),
                Arc::clone(&lock_waiter),
                Arc::new(AcceptWake::new(0).expect("accept wake")),
                |_s, _e, _stop, _admission| None,
            );
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(again) = sessions.reap() {
            assert_eq!(again, REAP_INTERVAL);
            assert!(Instant::now() < deadline, "workers were not reaped");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(sessions.workers.is_empty());
        sessions.close(&engine, &lock_waiter);
    }

    #[test]
    #[cfg(unix)]
    fn a7_accept_loop_looks_up_from_waiting_now_and_then() {
        let wake = AcceptWake::new(0).expect("accept wake");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
        let shutdown = AtomicBool::new(false);
        let start = Instant::now();
        let idle = Some(Duration::from_millis(20));
        assert!(wake.wait_readable(listener.as_raw_fd(), &shutdown, idle));
        assert!(start.elapsed() >= Duration::from_millis(15));
        wake.wake();
        assert!(!wake.wait_readable(listener.as_raw_fd(), &shutdown, None));
    }

    #[test]
    fn issue8_session_pool_reuses_worker_threads_across_sequential_connections() {
        struct DummyStream;
        impl HangUp for DummyStream {
            fn hang_up(&self) {}
            fn write_refusal(&self, _bytes: &[u8]) {}
        }

        let engine = Engine::in_memory().expect("in-memory engine");
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut sessions = Sessions::<DummyStream>::new(8);
        let lock_waiter = Arc::new(LockWaiter::new());
        let accept_wake = Arc::new(AcceptWake::new(0).expect("accept wake"));
        let ran = Arc::new(AtomicUsize::new(0));
        let done_signal = Arc::new((Mutex::new(0usize), Condvar::new()));

        for expected in 1..=40usize {
            let ran_c = Arc::clone(&ran);
            let sig_c = Arc::clone(&done_signal);
            sessions.spawn(
                DummyStream,
                engine.clone(),
                Arc::clone(&shutdown),
                Arc::clone(&lock_waiter),
                Arc::clone(&accept_wake),
                move |_s, _e, _stop, _admission| {
                    ran_c.fetch_add(1, Ordering::AcqRel);
                    let mut n = sig_c.0.lock().unwrap();
                    *n += 1;
                    sig_c.1.notify_one();
                    None
                },
            );
            let mut n = done_signal.0.lock().unwrap();
            while *n < expected {
                n = done_signal.1.wait(n).unwrap();
            }
            // Wait until the worker returns to idle before dispatching the next sequential job.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let st = sessions.pool.0.lock().unwrap();
                if st.busy == 0 && st.ready_waiters() >= 1 {
                    break;
                }
                drop(st);
                assert!(Instant::now() < deadline, "pooled worker did not return to idle");
                thread::yield_now();
            }
        }

        assert_eq!(ran.load(Ordering::Acquire), 40);
        assert!(
            sessions.spawned_workers <= 2,
            "expected pooled worker reuse across 40 sequential connections, spawned {}",
            sessions.spawned_workers
        );
        sessions.close(&engine, &lock_waiter);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn issue8_sequential_indexed_rollbacks_do_not_leak_1m_vmas() {
        fn count_1m_anon_vmas() -> usize {
            let text = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
            let mut count = 0usize;
            for line in text.lines() {
                if !line.contains('-') || (!line.contains("rw") && !line.contains("r-")) {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let Some(range) = parts.next() else { continue };
                let Some((a, b)) = range.split_once('-') else { continue };
                let (Ok(start), Ok(end)) = (u64::from_str_radix(a, 16), u64::from_str_radix(b, 16))
                else {
                    continue;
                };
                let name = parts.nth(4).unwrap_or("");
                if name.is_empty() && (end.saturating_sub(start)) == 1024 * 1024 {
                    count += 1;
                }
            }
            count
        }

        let srv = Server::in_memory().expect("in-memory server");
        let sock_path = srv.socket_dir().join(format!(".s.PGSQL.{}", srv.port()));

        let run_simple = |sql: &str, clean: bool| {
            let mut s = UnixStream::connect(&sock_path).expect("connect uds");
            s.write_all(&pg_startup_packet()).unwrap();
            loop {
                let (tag, _) = read_pg_frame(&mut s);
                if tag == b'Z' {
                    break;
                }
            }
            s.write_all(&pg_query_packet(sql)).unwrap();
            loop {
                let (tag, _) = read_pg_frame(&mut s);
                if tag == b'Z' {
                    break;
                }
            }
            if clean {
                s.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
            }
        };

        run_simple(
            "CREATE TABLE i8_vma (id bigserial PRIMARY KEY, email text UNIQUE); \
             INSERT INTO i8_vma (email) SELECT 'seed' || g FROM generate_series(1, 200) g;",
            true,
        );
        thread::sleep(Duration::from_millis(20));
        let before = count_1m_anon_vmas();

        for i in 0..60u32 {
            let sql = format!("BEGIN; INSERT INTO i8_vma (email) VALUES ('u{i}'); ROLLBACK;");
            run_simple(&sql, i % 5 != 0);
        }
        thread::sleep(Duration::from_millis(50));
        let after = count_1m_anon_vmas();

        assert!(
            after <= before + 8,
            "60 sequential indexed rollbacks grew 1 MiB anon VMAs from {before} to {after}"
        );
        drop(srv);
    }

    #[test]
    fn issue8_session_pool_prefers_lowest_worker_id() {
        struct DummyStream;
        impl HangUp for DummyStream {
            fn hang_up(&self) {}
            fn write_refusal(&self, _frame: &[u8]) {}
        }

        let engine = Engine::in_memory().expect("in-memory engine");
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut sessions = Sessions::<DummyStream>::new(8);
        let lock_waiter = Arc::new(LockWaiter::new());
        let accept_wake = Arc::new(AcceptWake::new(0).expect("accept wake"));

        // Create two concurrent jobs so workers 0 and 1 both exist and enter the idle pool.
        let gate = Arc::new((Mutex::new((0usize, false)), Condvar::new()));
        for _ in 0..2 {
            let g = Arc::clone(&gate);
            sessions.spawn(
                DummyStream,
                engine.clone(),
                Arc::clone(&shutdown),
                Arc::clone(&lock_waiter),
                Arc::clone(&accept_wake),
                move |_s, _e, _stop, _admission| {
                    let mut st = g.0.lock().unwrap();
                    st.0 += 1;
                    g.1.notify_all();
                    while !st.1 {
                        st = g.1.wait(st).unwrap();
                    }
                    None
                },
            );
        }
        {
            let mut st = gate.0.lock().unwrap();
            while st.0 < 2 {
                st = gate.1.wait(st).unwrap();
            }
            st.1 = true;
            gate.1.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let st = sessions.pool.0.lock().unwrap();
            if st.busy == 0 && st.ready_waiters() == 2 {
                break;
            }
            drop(st);
            assert!(Instant::now() < deadline, "both workers did not return to idle");
            thread::yield_now();
        }

        // Subsequent sequential jobs must always wake the same lowest-ID worker rather than
        // rotating across both workers.
        let seen = Arc::new((Mutex::new(Vec::<thread::ThreadId>::new()), Condvar::new()));
        for expected in 1..=10usize {
            let s = Arc::clone(&seen);
            sessions.spawn(
                DummyStream,
                engine.clone(),
                Arc::clone(&shutdown),
                Arc::clone(&lock_waiter),
                Arc::clone(&accept_wake),
                move |_s, _e, _stop, _admission| {
                    let mut list = s.0.lock().unwrap();
                    list.push(thread::current().id());
                    s.1.notify_one();
                    None
                },
            );
            let mut list = seen.0.lock().unwrap();
            while list.len() < expected {
                list = seen.1.wait(list).unwrap();
            }
            drop(list);
            let dl = Instant::now() + Duration::from_secs(2);
            loop {
                let st = sessions.pool.0.lock().unwrap();
                if st.busy == 0 && st.ready_waiters() == 2 {
                    break;
                }
                drop(st);
                assert!(Instant::now() < dl, "worker did not return to idle");
                thread::yield_now();
            }
        }

        let ids = seen.0.lock().unwrap().clone();
        assert_eq!(ids.len(), 10);
        assert!(
            ids.iter().all(|id| *id == ids[0]),
            "expected all sequential jobs to reuse the lowest-ID worker, got {ids:?}"
        );
        sessions.close(&engine, &lock_waiter);
    }
}
