//! Pure-Rust RFC 5802 / RFC 7677 `SCRAM-SHA-256` & `SCRAM-SHA-256-PLUS` authentication,
//! PostgreSQL verifier parsing/generation, and role credential lookup.
//!
//! Zero `unsafe` code and zero external cryptography dependencies.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::io;
#[cfg(unix)]
use std::io::Read as _;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::ffi::{Engine, FeedStatus, Result};

/// PostgreSQL default SCRAM-SHA-256 PBKDF2 iteration count.
pub const DEFAULT_SCRAM_ITERATIONS: u32 = 4096;

/// Minimum PBKDF2 iteration count enforced when generating new [`ScramVerifier`]s.
pub const MIN_GENERATED_SCRAM_ITERATIONS: u32 = 4096;

/// Maximum PBKDF2 iteration count permitted when generating new [`ScramVerifier`]s.
pub const MAX_GENERATED_SCRAM_ITERATIONS: u32 = 1_000_000;

/// Upper bound on iteration counts accepted when parsing stored PostgreSQL verifiers.
///
/// The server never runs PBKDF2 during SCRAM verification (only two HMAC-SHA-256 calls and one
/// SHA-256 call), so high-iteration stored verifiers from PostgreSQL are accepted without DoS risk.
pub const MAX_PARSED_SCRAM_ITERATIONS: u32 = 10_000_000;

/// Maximum wire size (including 4-byte length field) of a `SASLInitialResponse` or `SASLResponse`.
pub(crate) const MAX_SASL_MESSAGE_BYTES: usize = 4096;

/// Maximum allowed length of a client SCRAM nonce.
const MAX_CLIENT_NONCE_LEN: usize = 256;

/// Number of CSPRNG bytes used for the server SCRAM nonce (24 bytes -> 32 Base64 chars).
const SERVER_NONCE_BYTES: usize = 24;

/// Number of CSPRNG bytes used for generated SCRAM salts.
const DEFAULT_SALT_BYTES: usize = 16;

/// SASL mechanism name for SCRAM-SHA-256 (RFC 7677).
pub const MECHANISM_SCRAM_SHA_256: &str = "SCRAM-SHA-256";

/// SASL mechanism name for SCRAM-SHA-256 with TLS channel binding (RFC 7677).
pub const MECHANISM_SCRAM_SHA_256_PLUS: &str = "SCRAM-SHA-256-PLUS";

// ---------------------------------------------------------------------------
// Zero-unsafe buffer wiping
// ---------------------------------------------------------------------------

/// Best-effort zeroization of sensitive byte slices without `unsafe`.
pub(crate) fn zeroize_bytes(buf: &mut [u8]) {
    buf.fill(0);
    std::hint::black_box(buf);
}

// ---------------------------------------------------------------------------
// Authentication configuration & verifier types
// ---------------------------------------------------------------------------

/// Authentication mode enforced on TCP connections by [`Server`](crate::Server).
///
/// Unix domain socket connections continue to use local peer trust (the socket directory is `0700`
/// and accessible only to the owning user).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthMode {
    /// Legacy PostgreSQL cleartext password authentication (`AuthenticationCleartextPassword`).
    ///
    /// Default for [`Server::in_memory`](crate::Server::in_memory),
    /// [`Server::open`](crate::Server::open), and
    /// [`Server::from_engine`](crate::Server::from_engine) for 100% backwards compatibility.
    #[default]
    Cleartext,
    /// RFC 5802 / RFC 7677 `SCRAM-SHA-256`, automatically upgrading to `SCRAM-SHA-256-PLUS` when
    /// TLS 1.3 is active with an RFC 5929-compatible server certificate and the client supports
    /// `tls-server-end-point` channel binding.
    ScramSha256,
    /// Require RFC 7677 `SCRAM-SHA-256-PLUS` with `tls-server-end-point` channel binding over TLS.
    ///
    /// Rejects non-TLS connections and clients that do not complete channel binding.
    ScramSha256Plus,
}

impl AuthMode {
    /// Parse a CLI / configuration auth mode string (`cleartext`, `scram-sha-256`,
    /// `scram-sha-256-plus`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cleartext" => Some(Self::Cleartext),
            "scram-sha-256" => Some(Self::ScramSha256),
            "scram-sha-256-plus" => Some(Self::ScramSha256Plus),
            _ => None,
        }
    }

    /// Canonical string representation of this authentication mode.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Cleartext => "cleartext",
            Self::ScramSha256 => "scram-sha-256",
            Self::ScramSha256Plus => "scram-sha-256-plus",
        }
    }
}

impl fmt::Display for AuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AuthMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| {
            format!(
                "invalid auth mode '{s}' (expected cleartext, scram-sha-256, or scram-sha-256-plus)"
            )
        })
    }
}

/// PostgreSQL-format `SCRAM-SHA-256` password verifier:
/// `SCRAM-SHA-256$<iterations>:<b64salt>$<b64stored>:<b64server>`.
///
/// Intentionally does not implement [`fmt::Display`] so verifier key material cannot accidentally
/// leak into logs via `{}`; call [`ScramVerifier::to_pg_string`] explicitly when serializing.
/// Sensitive key material is wiped on [`Drop`].
#[derive(Clone, PartialEq, Eq)]
pub struct ScramVerifier {
    iterations: u32,
    salt: Vec<u8>,
    stored_key: [u8; 32],
    server_key: [u8; 32],
}

impl Drop for ScramVerifier {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.salt);
        zeroize_bytes(&mut self.stored_key);
        zeroize_bytes(&mut self.server_key);
    }
}

impl fmt::Debug for ScramVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScramVerifier")
            .field("iterations", &self.iterations)
            .field("salt_len", &self.salt.len())
            .field("stored_key", &"[REDACTED]")
            .field("server_key", &"[REDACTED]")
            .finish()
    }
}

/// Validate that a password hashed locally has deterministic RFC 4013 SASLprep semantics.
///
/// Printable ASCII is invariant under RFC 4013 SASLprep (and ASCII control characters fall back to
/// raw bytes identically to `postgres-protocol` / PostgreSQL). Non-ASCII passwords require full
/// Unicode NFKC / SASLprep tables (e.g., `Ⅸ` -> `IX` or `\u{00A0}` -> ` `), so they are rejected
/// here rather than silently hashing to a different key than `tokio-postgres` / libpq. Precomputed
/// verifiers for arbitrary Unicode passwords can still be loaded via [`ScramVerifier::parse`].
fn validate_scram_password_for_local_hash(password: &str) -> io::Result<()> {
    if !password.is_ascii() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "non-ASCII passwords require RFC 4013 SASLprep normalization; use ASCII or load a precomputed verifier with ScramVerifier::parse",
        ));
    }
    Ok(())
}

impl ScramVerifier {
    /// Derive a new PostgreSQL `SCRAM-SHA-256` verifier from an ASCII `password` using a 16-byte
    /// CSPRNG salt and [`DEFAULT_SCRAM_ITERATIONS`] (4096).
    ///
    /// Rejects non-ASCII passwords so verifier generation never silently diverges from clients
    /// applying RFC 4013 SASLprep (NFKC); load precomputed verifiers for non-ASCII passwords with
    /// [`ScramVerifier::parse`].
    pub fn from_password(password: &str) -> io::Result<Self> {
        Self::from_password_with_iterations(password, DEFAULT_SCRAM_ITERATIONS)
    }

    /// Derive a new PostgreSQL `SCRAM-SHA-256` verifier from an ASCII `password` using a 16-byte
    /// CSPRNG salt and explicit `iterations` (must be in
    /// [`MIN_GENERATED_SCRAM_ITERATIONS`]..=[`MAX_GENERATED_SCRAM_ITERATIONS`]).
    pub fn from_password_with_iterations(password: &str, iterations: u32) -> io::Result<Self> {
        let mut salt = [0u8; DEFAULT_SALT_BYTES];
        csprng_bytes(&mut salt)?;
        let res = Self::from_password_with_salt(password, &salt, iterations);
        zeroize_bytes(&mut salt);
        res
    }

    /// Derive a `SCRAM-SHA-256` verifier from an ASCII `password`, explicit `salt`, and
    /// `iterations` (`4096..=1_000_000`).
    pub fn from_password_with_salt(
        password: &str,
        salt: &[u8],
        iterations: u32,
    ) -> io::Result<Self> {
        validate_scram_password_for_local_hash(password)?;
        if !(MIN_GENERATED_SCRAM_ITERATIONS..=MAX_GENERATED_SCRAM_ITERATIONS).contains(&iterations)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "SCRAM iterations must be in {MIN_GENERATED_SCRAM_ITERATIONS}..={MAX_GENERATED_SCRAM_ITERATIONS}"
                ),
            ));
        }
        if salt.is_empty() || salt.len() > 128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "SCRAM salt length must be in 1..=128 bytes",
            ));
        }
        let mut salted_password = pbkdf2_hmac_sha256(password.as_bytes(), salt, iterations);
        let mut client_key = hmac_sha256(&salted_password, b"Client Key");
        let stored_key = sha256(&client_key);
        let server_key = hmac_sha256(&salted_password, b"Server Key");
        zeroize_bytes(&mut client_key);
        zeroize_bytes(&mut salted_password);
        Ok(Self {
            iterations,
            salt: salt.to_vec(),
            stored_key,
            server_key,
        })
    }

    /// Parse a PostgreSQL `SCRAM-SHA-256` verifier string:
    /// `SCRAM-SHA-256$<iterations>:<b64salt>$<b64stored>:<b64server>`.
    pub fn parse(verifier: &str) -> Option<Self> {
        let rest = verifier.strip_prefix("SCRAM-SHA-256$")?;
        let (iter_salt, keys) = rest.split_once('$')?;
        if keys.contains('$') {
            return None;
        }
        let (iter_str, salt_b64) = iter_salt.split_once(':')?;
        if salt_b64.contains(':') {
            return None;
        }
        let (stored_b64, server_b64) = keys.split_once(':')?;
        if server_b64.contains(':') {
            return None;
        }

        // Strict canonical positive decimal iteration count (no leading '+' or '0').
        if iter_str.is_empty()
            || !iter_str.bytes().all(|b| b.is_ascii_digit())
            || iter_str.starts_with('0')
        {
            return None;
        }
        let iterations: u32 = iter_str.parse().ok()?;
        if !(1..=MAX_PARSED_SCRAM_ITERATIONS).contains(&iterations) {
            return None;
        }

        let salt = base64_decode(salt_b64)?;
        if salt.is_empty() || salt.len() > 128 {
            return None;
        }
        let mut stored_vec = base64_decode(stored_b64)?;
        let mut server_vec = base64_decode(server_b64)?;
        let stored_key: [u8; 32] = match stored_vec.as_slice().try_into() {
            Ok(k) => k,
            Err(_) => {
                zeroize_bytes(&mut stored_vec);
                zeroize_bytes(&mut server_vec);
                return None;
            }
        };
        let server_key: [u8; 32] = match server_vec.as_slice().try_into() {
            Ok(k) => k,
            Err(_) => {
                zeroize_bytes(&mut stored_vec);
                zeroize_bytes(&mut server_vec);
                return None;
            }
        };
        zeroize_bytes(&mut stored_vec);
        zeroize_bytes(&mut server_vec);

        Some(Self {
            iterations,
            salt,
            stored_key,
            server_key,
        })
    }

    /// Format this verifier in PostgreSQL's canonical `pg_authid.rolpassword` string syntax.
    pub fn to_pg_string(&self) -> String {
        format!(
            "SCRAM-SHA-256${}:{}${}:{}",
            self.iterations,
            base64_encode(&self.salt),
            base64_encode(&self.stored_key),
            base64_encode(&self.server_key),
        )
    }

    /// PBKDF2 iteration count.
    pub const fn iterations(&self) -> u32 {
        self.iterations
    }

    /// Raw salt bytes.
    pub fn salt(&self) -> &[u8] {
        &self.salt
    }

    /// 32-byte `StoredKey = SHA-256(ClientKey)`.
    pub const fn stored_key(&self) -> &[u8; 32] {
        &self.stored_key
    }

    /// 32-byte `ServerKey = HMAC-SHA-256(SaltedPassword, "Server Key")`.
    pub const fn server_key(&self) -> &[u8; 32] {
        &self.server_key
    }
}

impl FromStr for ScramVerifier {
    type Err = &'static str;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(s).ok_or("invalid PostgreSQL SCRAM-SHA-256 verifier")
    }
}

/// Strategy for resolving role SCRAM verifiers during authentication.
#[derive(Clone, Debug)]
pub enum RoleLookup {
    /// Static in-memory map of `rolname -> ScramVerifier`.
    ///
    /// If `"postgres"` is not present in the map, `"postgres"` continues to authenticate against
    /// the server's configured `tcp_token` / `postgres_verifier`.
    Static(HashMap<String, ScramVerifier>),
    /// Query `pg_catalog.pg_authid` on an internal Bloodgres session (`user = "postgres"`) using a
    /// parameterized extended query (`WHERE rolname = $1`).
    ///
    /// Only falls back to `tcp_token` for `"postgres"` when `pg_catalog.pg_authid` does not exist
    /// yet (SQLSTATE `42P01`) or when `"postgres"` has `rolcanlogin = true` and `rolpassword IS
    /// NULL`. Never falls back on invalid/corrupted stored verifiers, missing roles, timeouts, or
    /// other catalog errors.
    EnginePgAuthid,
}

/// Stored password state retrieved from `pg_catalog.pg_authid`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StoredPassword {
    Null,
    Invalid,
    Valid(ScramVerifier),
}

/// Exact outcome of querying `pg_catalog.pg_authid`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LookupOutcome {
    /// `pg_catalog.pg_authid` does not exist in the engine (SQLSTATE `42P01`).
    CatalogMissing,
    /// Query succeeded cleanly, and no row matched `rolname = $1`.
    RoleAbsent,
    /// A matching row was found in `pg_catalog.pg_authid`.
    Found {
        can_login: bool,
        password: StoredPassword,
    },
    /// Query failed (non-`42P01` SQL error, deadline exceeded, shutdown, or malformed frame).
    Failed,
}

/// How the credentials in a [`ResolvedRole`] were sourced (used for H3 post-proof re-verification).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialSource {
    /// From `pg_catalog.pg_authid` with an explicit SCRAM verifier.
    PgAuthidVerifier,
    /// From `pg_catalog.pg_authid` where `postgres` had `rolcanlogin = true` and `rolpassword IS NULL`.
    PgAuthidBootstrapNull,
    /// Static map, default `postgres` verifier, or `CatalogMissing` fallback.
    StaticOrBoot,
    /// Deterministic fake-salt mock verifier for unknown/unusable roles.
    Mock,
}

/// Internal result of resolving a connecting username prior to sending `AuthenticationSASLContinue`.
#[derive(Clone)]
pub(crate) struct ResolvedRole {
    pub(crate) verifier: ScramVerifier,
    pub(crate) can_login: bool,
    pub(crate) is_real: bool,
    pub(crate) source: CredentialSource,
}

/// Generate a deterministic fake-salt verifier for unknown or unconfigured roles so probes cannot
/// distinguish existing vs. non-existing roles from the server-first challenge or timing.
pub(crate) fn mock_verifier(
    mock_secret: &[u8; 32],
    username: &str,
    iterations: u32,
) -> ScramVerifier {
    let hmac = HmacSha256State::new(mock_secret);
    let digest = hmac.mac_two(b"bloodgres-mock-salt:", username.as_bytes());
    ScramVerifier {
        iterations,
        salt: digest[..DEFAULT_SALT_BYTES].to_vec(),
        stored_key: [0u8; 32],
        server_key: [0u8; 32],
    }
}

/// Resolve credentials for `username` using optional `role_lookup`, falling back to
/// `postgres_verifier` for `"postgres"` ONLY when permitted (no `role_lookup`, `Static` without
/// `"postgres"`, `CatalogMissing` `42P01`, or `postgres` with `rolcanlogin = true` and
/// `rolpassword IS NULL`). Never fails open on `Invalid`, `RoleAbsent`, or `Failed` lookups!
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_role(
    engine: &Engine,
    role_lookup: Option<&RoleLookup>,
    postgres_verifier: &ScramVerifier,
    mock_secret: &[u8; 32],
    mock_iterations: u32,
    username: &str,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<ResolvedRole> {
    if username.is_empty() || username.contains('\0') {
        return Ok(ResolvedRole {
            verifier: mock_verifier(mock_secret, username, mock_iterations),
            can_login: false,
            is_real: false,
            source: CredentialSource::Mock,
        });
    }

    if let Some(lookup) = role_lookup {
        match lookup {
            RoleLookup::Static(map) => {
                if let Some(verifier) = map.get(username) {
                    return Ok(ResolvedRole {
                        verifier: verifier.clone(),
                        can_login: true,
                        is_real: true,
                        source: CredentialSource::StaticOrBoot,
                    });
                }
                if username == "postgres" {
                    return Ok(ResolvedRole {
                        verifier: postgres_verifier.clone(),
                        can_login: true,
                        is_real: true,
                        source: CredentialSource::StaticOrBoot,
                    });
                }
                return Ok(ResolvedRole {
                    verifier: mock_verifier(mock_secret, username, mock_iterations),
                    can_login: false,
                    is_real: false,
                    source: CredentialSource::Mock,
                });
            }
            RoleLookup::EnginePgAuthid => {
                return match lookup_pg_authid(engine, username, deadline, shutdown)? {
                    LookupOutcome::Found { can_login, password } => match (can_login, password) {
                        (true, StoredPassword::Valid(verifier)) => Ok(ResolvedRole {
                            verifier,
                            can_login: true,
                            is_real: true,
                            source: CredentialSource::PgAuthidVerifier,
                        }),
                        (false, StoredPassword::Valid(verifier)) => Ok(ResolvedRole {
                            verifier,
                            can_login: false,
                            is_real: true,
                            source: CredentialSource::PgAuthidVerifier,
                        }),
                        (true, StoredPassword::Null) if username == "postgres" => {
                            // Explicit bootstrap rule: `postgres` with `rolcanlogin = true` and
                            // `rolpassword IS NULL` (never assigned a SQL password) authenticates
                            // with the server's boot `postgres_verifier`.
                            Ok(ResolvedRole {
                                verifier: postgres_verifier.clone(),
                                can_login: true,
                                is_real: true,
                                source: CredentialSource::PgAuthidBootstrapNull,
                            })
                        }
                        // `Invalid`, non-postgres `Null`, or `NOLOGIN` + `Null`: fail closed!
                        _ => Ok(ResolvedRole {
                            verifier: mock_verifier(mock_secret, username, mock_iterations),
                            can_login: false,
                            is_real: false,
                            source: CredentialSource::Mock,
                        }),
                    },
                    LookupOutcome::CatalogMissing => {
                        if username == "postgres" {
                            Ok(ResolvedRole {
                                verifier: postgres_verifier.clone(),
                                can_login: true,
                                is_real: true,
                                source: CredentialSource::StaticOrBoot,
                            })
                        } else {
                            Ok(ResolvedRole {
                                verifier: mock_verifier(mock_secret, username, mock_iterations),
                                can_login: false,
                                is_real: false,
                                source: CredentialSource::Mock,
                            })
                        }
                    }
                    // Role does not exist in `pg_authid` — NEVER fall back to boot token even for `postgres`!
                    LookupOutcome::RoleAbsent => Ok(ResolvedRole {
                        verifier: mock_verifier(mock_secret, username, mock_iterations),
                        can_login: false,
                        is_real: false,
                        source: CredentialSource::Mock,
                    }),
                    // Catalog query failed / timed out — fail closed, NEVER fall back!
                    LookupOutcome::Failed => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "role catalog lookup failed or exceeded auth deadline",
                    )
                    .into()),
                };
            }
        }
    }

    if username == "postgres" {
        return Ok(ResolvedRole {
            verifier: postgres_verifier.clone(),
            can_login: true,
            is_real: true,
            source: CredentialSource::StaticOrBoot,
        });
    }

    Ok(ResolvedRole {
        verifier: mock_verifier(mock_secret, username, mock_iterations),
        can_login: false,
        is_real: false,
        source: CredentialSource::Mock,
    })
}

/// Re-verify `pg_catalog.pg_authid` immediately after a valid SCRAM proof (closing the H3
/// `DROP ROLE` / `ALTER ROLE ... NOLOGIN` / password-rotation race window between challenge and
/// final authentication).
pub(crate) fn reverify_pg_authid_after_proof(
    engine: &Engine,
    username: &str,
    verified: &ResolvedRole,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<std::result::Result<(), ScramError>> {
    match verified.source {
        CredentialSource::PgAuthidVerifier | CredentialSource::PgAuthidBootstrapNull => {}
        CredentialSource::StaticOrBoot | CredentialSource::Mock => return Ok(Ok(())),
    }

    match lookup_pg_authid(engine, username, deadline, shutdown)? {
        LookupOutcome::Found { can_login, password } => {
            if !can_login {
                return Ok(Err(ScramError::role_cannot_login()));
            }
            let still_matches = match (verified.source, password) {
                (CredentialSource::PgAuthidVerifier, StoredPassword::Valid(current)) => {
                    current == verified.verifier
                }
                (CredentialSource::PgAuthidBootstrapNull, StoredPassword::Null) => {
                    username == "postgres"
                }
                _ => false,
            };
            if still_matches {
                Ok(Ok(()))
            } else {
                Ok(Err(ScramError::auth_failed("password authentication failed")))
            }
        }
        LookupOutcome::RoleAbsent => {
            Ok(Err(ScramError::auth_failed("password authentication failed")))
        }
        LookupOutcome::CatalogMissing | LookupOutcome::Failed => Ok(Err(ScramError {
            sqlstate: "XX000",
            message: "failed to verify role status in catalog",
        })),
    }
}

/// Query `pg_catalog.pg_authid` using a strictly parameterized extended query (`Parse` + `Bind` +
/// `Execute` + `Sync`) on an internal Blood session so SQL injection via startup `user` is
/// impossible, bounded strictly by `deadline` and `shutdown`.
pub(crate) fn lookup_pg_authid(
    engine: &Engine,
    username: &str,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<LookupOutcome> {
    if username.is_empty() || username.contains('\0') {
        return Ok(LookupOutcome::RoleAbsent);
    }
    if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Ok(LookupOutcome::Failed);
    }

    let mut session = engine.open_session()?;
    // No name stands for the bootstrap superuser, which may have been renamed.
    let startup = build_internal_startup("", "postgres");
    let Some(startup_reply) = exchange_internal(&mut session, &startup, deadline, shutdown)? else {
        return Ok(LookupOutcome::Failed);
    };
    if extract_pg_error_code(&startup_reply).is_some() {
        return Ok(LookupOutcome::Failed);
    }

    let pipeline = build_pg_authid_query_pipeline(username);
    let Some(query_reply) = exchange_internal(&mut session, &pipeline, deadline, shutdown)? else {
        return Ok(LookupOutcome::Failed);
    };
    if let Some(code) = extract_pg_error_code(&query_reply) {
        return if code == "42P01" {
            Ok(LookupOutcome::CatalogMissing)
        } else {
            Ok(LookupOutcome::Failed)
        };
    }

    Ok(parse_pg_authid_outcome(&query_reply))
}

fn build_internal_startup(user: &str, database: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(32 + user.len() + database.len());
    body.extend_from_slice(&196_608u32.to_be_bytes());
    body.extend_from_slice(b"user\0");
    body.extend_from_slice(user.as_bytes());
    body.push(0);
    body.extend_from_slice(b"database\0");
    body.extend_from_slice(database.as_bytes());
    body.push(0);
    body.push(0);

    let len = (body.len() + 4) as u32;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    frame
}

fn push_pg_frame(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
}

fn build_pg_authid_query_pipeline(username: &str) -> Vec<u8> {
    const SQL: &str =
        "SELECT rolcanlogin, rolpassword FROM pg_catalog.pg_authid WHERE rolname = $1";
    const TEXT_OID: u32 = 25;

    let mut out = Vec::with_capacity(160 + username.len());

    // Parse ('P'): unnamed stmt "", SQL, 1 param with TEXT OID (25).
    let mut parse_body = Vec::with_capacity(1 + SQL.len() + 1 + 2 + 4);
    parse_body.push(0); // statement name ""
    parse_body.extend_from_slice(SQL.as_bytes());
    parse_body.push(0);
    parse_body.extend_from_slice(&1u16.to_be_bytes());
    parse_body.extend_from_slice(&TEXT_OID.to_be_bytes());
    push_pg_frame(&mut out, b'P', &parse_body);

    // Bind ('B'): unnamed portal "", unnamed stmt "", 1 text param format (0),
    // 1 param value (raw bytes, length-prefixed), 1 text result format (0).
    let mut bind_body = Vec::with_capacity(16 + username.len());
    bind_body.push(0); // portal ""
    bind_body.push(0); // statement ""
    bind_body.extend_from_slice(&1u16.to_be_bytes()); // 1 param format code
    bind_body.extend_from_slice(&0u16.to_be_bytes()); // text format
    bind_body.extend_from_slice(&1u16.to_be_bytes()); // 1 param value
    bind_body.extend_from_slice(&(username.len() as i32).to_be_bytes());
    bind_body.extend_from_slice(username.as_bytes());
    bind_body.extend_from_slice(&1u16.to_be_bytes()); // 1 result format code (applies to all)
    bind_body.extend_from_slice(&0u16.to_be_bytes()); // text format
    push_pg_frame(&mut out, b'B', &bind_body);

    // Execute ('E'): unnamed portal "", max rows = 1.
    let mut exec_body = Vec::with_capacity(5);
    exec_body.push(0);
    exec_body.extend_from_slice(&1u32.to_be_bytes());
    push_pg_frame(&mut out, b'E', &exec_body);

    // Sync ('S'): empty body.
    push_pg_frame(&mut out, b'S', &[]);

    out
}

fn exchange_internal(
    session: &mut crate::ffi::Session,
    message: &[u8],
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let mut input = message;
    let mut scratch = vec![0u8; 4096];
    let mut reply = Vec::new();
    loop {
        if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Ok(None);
        }
        match session.feed(input, &mut scratch)? {
            FeedStatus::Ok(written) => {
                input = &[];
                if written == 0 {
                    return Ok(None);
                }
                reply.extend_from_slice(&scratch[..written]);
                if frames_have_ready_for_query(&reply) {
                    return Ok(Some(reply));
                }
            }
            FeedStatus::NeedMore | FeedStatus::Terminated => return Ok(None),
            FeedStatus::WouldBlock => {
                input = &[];
                if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
                    return Ok(None);
                }
                let rem = deadline
                    .checked_duration_since(Instant::now())
                    .unwrap_or(Duration::ZERO);
                if rem.is_zero() {
                    return Ok(None);
                }
                thread::sleep(rem.min(Duration::from_millis(1)));
            }
        }
    }
}

fn frames_have_ready_for_query(bytes: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
        ]) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return false;
        }
        if tag == b'Z' {
            return true;
        }
        pos += 1 + len;
    }
    false
}

/// Extract the SQLSTATE code from the first `ErrorResponse ('E')` frame in `bytes`, if any.
/// Returns `Some("XX000")` on malformed framing so callers never treat corrupt output as healthy.
fn extract_pg_error_code(bytes: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
        ]) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return Some("XX000".to_owned());
        }
        if tag == b'E' {
            let body = &bytes[pos + 5..pos + 1 + len];
            let mut off = 0usize;
            while off < body.len() && body[off] != 0 {
                let field_tag = body[off];
                off += 1;
                let end = body[off..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| off + p)
                    .unwrap_or(body.len());
                if field_tag == b'C' {
                    return Some(String::from_utf8_lossy(&body[off..end]).into_owned());
                }
                off = (end + 1).min(body.len());
            }
            return Some("XX000".to_owned());
        }
        pos += 1 + len;
    }
    None
}

fn parse_pg_authid_outcome(bytes: &[u8]) -> LookupOutcome {
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
        ]) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return LookupOutcome::Failed;
        }
        if tag == b'D' {
            let body = &bytes[pos + 5..pos + 1 + len];
            if body.len() < 2 {
                return LookupOutcome::Failed;
            }
            let ncols = u16::from_be_bytes([body[0], body[1]]);
            if ncols != 2 {
                return LookupOutcome::Failed;
            }
            let mut off = 2usize;

            // Column 0: rolcanlogin (BOOL in text format: "t" / "true")
            if off + 4 > body.len() {
                return LookupOutcome::Failed;
            }
            let col0_len =
                i32::from_be_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]]);
            off += 4;
            let can_login = if col0_len < 0 {
                false
            } else {
                let n = col0_len as usize;
                if off + n > body.len() {
                    return LookupOutcome::Failed;
                }
                let val = &body[off..off + n];
                off += n;
                val == b"t" || val.eq_ignore_ascii_case(b"true")
            };

            // Column 1: rolpassword (TEXT or NULL)
            if off + 4 > body.len() {
                return LookupOutcome::Failed;
            }
            let col1_len =
                i32::from_be_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]]);
            off += 4;
            let password = if col1_len < 0 {
                StoredPassword::Null
            } else {
                let n = col1_len as usize;
                if off + n > body.len() {
                    return LookupOutcome::Failed;
                }
                match std::str::from_utf8(&body[off..off + n])
                    .ok()
                    .and_then(ScramVerifier::parse)
                {
                    Some(v) => StoredPassword::Valid(v),
                    None => StoredPassword::Invalid,
                }
            };

            return LookupOutcome::Found { can_login, password };
        }
        pos += 1 + len;
    }
    LookupOutcome::RoleAbsent
}

// ---------------------------------------------------------------------------
// StartupMessage parameter extraction
// ---------------------------------------------------------------------------

/// Extract the `user` parameter from a PostgreSQL v3.0 `StartupMessage` frame
/// (`[u32 len][u32 196608][k\0v\0...\0]`).
///
/// Rejects malformed framing, invalid UTF-8, trailing non-empty garbage after the terminating
/// NUL, or duplicate `user` keys (eliminating any parser differential between auth and the Blood
/// session).
pub(crate) fn extract_startup_user(startup_frame: &[u8]) -> Option<String> {
    if startup_frame.len() < 9 {
        return None;
    }
    let body = &startup_frame[8..];
    let mut off = 0usize;
    let mut user: Option<String> = None;
    while off < body.len() {
        if body[off] == 0 {
            // Require clean end of StartupMessage right after the terminating NUL.
            return (off + 1 == body.len()).then(|| user.unwrap_or_default());
        }
        let key_rel = body[off..].iter().position(|&b| b == 0)?;
        let key = std::str::from_utf8(&body[off..off + key_rel]).ok()?;
        off += key_rel + 1;
        if off >= body.len() {
            return None;
        }
        let val_rel = body[off..].iter().position(|&b| b == 0)?;
        let val = std::str::from_utf8(&body[off..off + val_rel]).ok()?;
        off += val_rel + 1;
        if key == "user" {
            if user.is_some() {
                // Reject duplicate `user` keys so auth and engine can never disagree.
                return None;
            }
            user = Some(val.to_owned());
        }
    }
    // Missing terminating NUL byte.
    None
}

// ---------------------------------------------------------------------------
// PG v3.0 SASL / SCRAM-SHA-256 & SCRAM-SHA-256-PLUS Server State Machine
// ---------------------------------------------------------------------------

/// Error returned by [`ScramServer`] during a SASL authentication exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScramError {
    pub(crate) sqlstate: &'static str,
    pub(crate) message: &'static str,
}

impl ScramError {
    const fn auth_failed(message: &'static str) -> Self {
        Self {
            sqlstate: "28P01",
            message,
        }
    }

    const fn protocol(message: &'static str) -> Self {
        Self {
            sqlstate: "08P01",
            message,
        }
    }

    const fn role_cannot_login() -> Self {
        Self {
            sqlstate: "28000",
            message: "role is not permitted to log in",
        }
    }
}

/// Validated `SASLInitialResponse` produced BEFORE querying any role catalog (M1).
pub(crate) struct ParsedClientFirst {
    client_first_bare: String,
    client_nonce: String,
    expected_cbind_input: Vec<u8>,
}

/// Verified client proof output, carrying the `AuthenticationSASLFinal` frame and the
/// [`ResolvedRole`] so the caller can perform any post-proof catalog re-check before sending
/// `AuthenticationSASLFinal` (H3).
pub(crate) struct VerifiedScramFinal {
    pub(crate) final_frame: Vec<u8>,
    pub(crate) resolved: ResolvedRole,
}

enum ScramState {
    AwaitInitial,
    AwaitClientFinal {
        client_first_bare: String,
        server_first: String,
        full_nonce: String,
        expected_cbind_input: Vec<u8>,
        resolved: ResolvedRole,
    },
    Done,
}

/// Server-side RFC 5802 / RFC 7677 `SCRAM-SHA-256` & `SCRAM-SHA-256-PLUS` state machine speaking
/// PostgreSQL v3.0 wire frames (`AuthenticationSASL` / `AuthenticationSASLContinue` /
/// `AuthenticationSASLFinal`).
pub(crate) struct ScramServer {
    offer_plus: bool,
    require_plus: bool,
    channel_binding_data: Option<Vec<u8>>,
    state: ScramState,
}

impl ScramServer {
    /// Construct a new SCRAM server exchange for a connection.
    ///
    /// Pass `channel_binding_data = Some(hash)` when TLS 1.3 is active with an RFC 5929-compatible
    /// leaf certificate digest, or `None` on plaintext connections or unsupported cert algorithms.
    pub(crate) fn new(
        auth_mode: AuthMode,
        channel_binding_data: Option<&[u8]>,
    ) -> std::result::Result<Self, ScramError> {
        let require_plus = auth_mode == AuthMode::ScramSha256Plus;
        let offer_plus = channel_binding_data.is_some();
        if require_plus && !offer_plus {
            return Err(ScramError {
                sqlstate: "28000",
                message: "SCRAM-SHA-256-PLUS authentication requires TLS with channel binding",
            });
        }
        Ok(Self {
            offer_plus,
            require_plus,
            channel_binding_data: channel_binding_data.map(|b| b.to_vec()),
            state: ScramState::AwaitInitial,
        })
    }

    /// Encode the `AuthenticationSASL` (code `10`) wire message advertising supported mechanisms.
    pub(crate) fn authentication_sasl_frame(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(48);
        body.extend_from_slice(&10u32.to_be_bytes());
        if self.require_plus {
            body.extend_from_slice(MECHANISM_SCRAM_SHA_256_PLUS.as_bytes());
            body.push(0);
        } else if self.offer_plus {
            body.extend_from_slice(MECHANISM_SCRAM_SHA_256_PLUS.as_bytes());
            body.push(0);
            body.extend_from_slice(MECHANISM_SCRAM_SHA_256.as_bytes());
            body.push(0);
        } else {
            body.extend_from_slice(MECHANISM_SCRAM_SHA_256.as_bytes());
            body.push(0);
        }
        body.push(0); // list terminator
        encode_backend_frame(b'R', &body)
    }

    /// Parse and strictly validate a `SASLInitialResponse` body BEFORE touching any role catalog.
    pub(crate) fn parse_initial_response(
        &self,
        body: &[u8],
    ) -> std::result::Result<ParsedClientFirst, ScramError> {
        if !matches!(self.state, ScramState::AwaitInitial) {
            return Err(ScramError::protocol("unexpected SASLInitialResponse"));
        }

        // Parse mechanism C-string + i32 initial response length + exact payload bytes.
        let nul_pos = body
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| ScramError::protocol("malformed SASLInitialResponse mechanism"))?;
        let mechanism = std::str::from_utf8(&body[..nul_pos])
            .map_err(|_| ScramError::protocol("invalid UTF-8 in SASL mechanism name"))?;
        let rest = &body[nul_pos + 1..];
        if rest.len() < 4 {
            return Err(ScramError::protocol(
                "truncated SASLInitialResponse length field",
            ));
        }
        let resp_len = i32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
        if resp_len <= 0 {
            return Err(ScramError::protocol(
                "missing client-first-message in SASLInitialResponse",
            ));
        }
        let resp_bytes = &rest[4..];
        if resp_bytes.len() != resp_len as usize {
            return Err(ScramError::protocol(
                "SASLInitialResponse length mismatch",
            ));
        }

        let client_first = std::str::from_utf8(resp_bytes)
            .map_err(|_| ScramError::protocol("invalid UTF-8 in SCRAM client-first-message"))?;
        if client_first.contains('\0') {
            return Err(ScramError::protocol(
                "NUL byte in SCRAM client-first-message",
            ));
        }

        // Check advertised mechanism selection.
        let using_plus = match mechanism {
            MECHANISM_SCRAM_SHA_256_PLUS => {
                if !self.offer_plus {
                    return Err(ScramError::protocol(
                        "SCRAM-SHA-256-PLUS was not offered by server",
                    ));
                }
                true
            }
            MECHANISM_SCRAM_SHA_256 => {
                if self.require_plus {
                    return Err(ScramError::protocol(
                        "server requires SCRAM-SHA-256-PLUS channel binding",
                    ));
                }
                false
            }
            _ => {
                return Err(ScramError::protocol("unsupported SASL mechanism"));
            }
        };

        // Parse strict GS2 header: `<gs2-cbind-flag>,<authzid>,` where `<authzid>` MUST be empty.
        let (gs2_header, client_first_bare) = parse_gs2_header(client_first)?;
        let expected_cbind_input = match gs2_header {
            "p=tls-server-end-point,," => {
                if !using_plus {
                    return Err(ScramError::protocol(
                        "channel binding requested without SCRAM-SHA-256-PLUS",
                    ));
                }
                let cbind = self.channel_binding_data.as_deref().ok_or_else(|| {
                    ScramError::protocol("TLS channel binding data unavailable")
                })?;
                let mut v = Vec::with_capacity(gs2_header.len() + cbind.len());
                v.extend_from_slice(gs2_header.as_bytes());
                v.extend_from_slice(cbind);
                v
            }
            "n,," => {
                if using_plus {
                    return Err(ScramError::protocol(
                        "SCRAM-SHA-256-PLUS requires p=tls-server-end-point channel binding",
                    ));
                }
                gs2_header.as_bytes().to_vec()
            }
            "y,," => {
                if using_plus {
                    return Err(ScramError::protocol(
                        "SCRAM-SHA-256-PLUS requires p=tls-server-end-point channel binding",
                    ));
                }
                // RFC 5802 §6: if client sends `y` ("I think server doesn't support channel
                // binding") when server DID advertise `-PLUS`, a downgrade attack occurred!
                if self.offer_plus {
                    return Err(ScramError::protocol(
                        "SCRAM channel binding downgrade detected",
                    ));
                }
                gs2_header.as_bytes().to_vec()
            }
            _ => {
                return Err(ScramError::protocol("unsupported GS2 channel binding flag"));
            }
        };

        // Parse strict client-first-message-bare: `n=<saslname>,r=<client-nonce>`.
        let client_nonce = parse_client_first_bare(client_first_bare)?;
        Ok(ParsedClientFirst {
            client_first_bare: client_first_bare.to_owned(),
            client_nonce: client_nonce.to_owned(),
            expected_cbind_input,
        })
    }

    /// Generate a 24-byte CSPRNG server nonce and build the `AuthenticationSASLContinue` (code
    /// `11`) wire message for a validated [`ParsedClientFirst`] and [`ResolvedRole`].
    pub(crate) fn build_server_first(
        &mut self,
        parsed: ParsedClientFirst,
        resolved: ResolvedRole,
    ) -> std::result::Result<Vec<u8>, ScramError> {
        let mut nonce_bytes = [0u8; SERVER_NONCE_BYTES];
        csprng_bytes(&mut nonce_bytes).map_err(|_| ScramError {
            sqlstate: "XX000",
            message: "failed to generate SCRAM server nonce",
        })?;
        let server_nonce = base64_encode(&nonce_bytes);
        zeroize_bytes(&mut nonce_bytes);
        self.build_server_first_with_nonce(parsed, resolved, &server_nonce)
    }

    /// Deterministic variant of [`Self::build_server_first`] taking an explicit `server_nonce`
    /// for RFC 7677 test vectors and unit tests.
    pub(crate) fn build_server_first_with_nonce(
        &mut self,
        parsed: ParsedClientFirst,
        resolved: ResolvedRole,
        server_nonce: &str,
    ) -> std::result::Result<Vec<u8>, ScramError> {
        if !matches!(self.state, ScramState::AwaitInitial) {
            return Err(ScramError::protocol("unexpected SASLInitialResponse"));
        }

        let full_nonce = format!("{}{server_nonce}", parsed.client_nonce);
        let server_first = format!(
            "r={full_nonce},s={},i={}",
            base64_encode(&resolved.verifier.salt),
            resolved.verifier.iterations,
        );

        let mut frame_body = Vec::with_capacity(4 + server_first.len());
        frame_body.extend_from_slice(&11u32.to_be_bytes());
        frame_body.extend_from_slice(server_first.as_bytes());
        let continue_frame = encode_backend_frame(b'R', &frame_body);

        self.state = ScramState::AwaitClientFinal {
            client_first_bare: parsed.client_first_bare,
            server_first,
            full_nonce,
            expected_cbind_input: parsed.expected_cbind_input,
            resolved,
        };

        Ok(continue_frame)
    }

    /// Process a `SASLResponse` body (everything after the `'p'` tag and 4-byte length),
    /// verify channel binding, nonce, and `ClientProof` in constant time, and return the
    /// `AuthenticationSASLFinal` (code `12`) wire message plus the verified [`ResolvedRole`].
    pub(crate) fn handle_client_final(
        &mut self,
        body: &[u8],
    ) -> std::result::Result<VerifiedScramFinal, ScramError> {
        let state = std::mem::replace(&mut self.state, ScramState::Done);
        let ScramState::AwaitClientFinal {
            client_first_bare,
            server_first,
            full_nonce,
            expected_cbind_input,
            resolved,
        } = state
        else {
            return Err(ScramError::protocol("unexpected SASLResponse"));
        };

        let client_final = std::str::from_utf8(body)
            .map_err(|_| ScramError::protocol("invalid UTF-8 in SCRAM client-final-message"))?;
        if client_final.is_empty() || client_final.contains('\0') {
            return Err(ScramError::protocol("malformed SCRAM client-final-message"));
        }

        let (without_proof, proof_b64) = client_final
            .rsplit_once(",p=")
            .ok_or_else(|| ScramError::protocol("missing client proof in SCRAM final message"))?;
        if proof_b64.contains(',') || without_proof.contains(",p=") {
            return Err(ScramError::protocol(
                "malformed proof attribute in SCRAM final message",
            ));
        }

        let (cbind_b64, client_nonce) = parse_client_final_without_proof(without_proof)?;
        let decoded_cbind = base64_decode(cbind_b64)
            .ok_or_else(|| ScramError::protocol("invalid Base64 in SCRAM channel binding"))?;
        if !ct_eq(&decoded_cbind, &expected_cbind_input) {
            return Err(ScramError::protocol("SCRAM channel binding mismatch"));
        }
        if !ct_eq(client_nonce.as_bytes(), full_nonce.as_bytes()) {
            return Err(ScramError::protocol("SCRAM nonce mismatch"));
        }

        let mut proof_bytes = base64_decode(proof_b64)
            .ok_or_else(|| ScramError::protocol("invalid Base64 in SCRAM client proof"))?;
        let client_proof: [u8; 32] = match proof_bytes.as_slice().try_into() {
            Ok(p) => p,
            Err(_) => {
                zeroize_bytes(&mut proof_bytes);
                return Err(ScramError::protocol("SCRAM client proof must be 32 bytes"));
            }
        };
        zeroize_bytes(&mut proof_bytes);

        // RFC 5802 §3 verification: always execute full HMAC + SHA-256 + ct_eq even for unknown
        // roles so response timing does not leak role existence.
        let auth_message = format!("{client_first_bare},{server_first},{without_proof}");
        let mut client_signature =
            hmac_sha256(&resolved.verifier.stored_key, auth_message.as_bytes());
        let mut client_key = [0u8; 32];
        for i in 0..32 {
            client_key[i] = client_proof[i] ^ client_signature[i];
        }
        let mut computed_stored_key = sha256(&client_key);
        let proof_ok = ct_eq(&computed_stored_key, &resolved.verifier.stored_key);
        zeroize_bytes(&mut client_signature);
        zeroize_bytes(&mut client_key);
        zeroize_bytes(&mut computed_stored_key);

        if !resolved.is_real || !proof_ok {
            return Err(ScramError::auth_failed("password authentication failed"));
        }
        if !resolved.can_login {
            return Err(ScramError::role_cannot_login());
        }

        let server_signature = hmac_sha256(&resolved.verifier.server_key, auth_message.as_bytes());
        let server_final = format!("v={}", base64_encode(&server_signature));
        let mut frame_body = Vec::with_capacity(4 + server_final.len());
        frame_body.extend_from_slice(&12u32.to_be_bytes());
        frame_body.extend_from_slice(server_final.as_bytes());
        Ok(VerifiedScramFinal {
            final_frame: encode_backend_frame(b'R', &frame_body),
            resolved,
        })
    }
}

fn encode_backend_frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + body.len());
    frame.push(tag);
    frame.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    frame.extend_from_slice(body);
    frame
}

/// Split strict GS2 header (`n,,`, `y,,`, `p=tls-server-end-point,,`) from
/// `client-first-message-bare`. Rejects non-empty authzid (`a=...`) and malformed headers.
fn parse_gs2_header(client_first: &str) -> std::result::Result<(&str, &str), ScramError> {
    let first_comma = client_first
        .find(',')
        .ok_or_else(|| ScramError::protocol("malformed GS2 header"))?;
    let after_first = &client_first[first_comma + 1..];
    let second_comma = after_first
        .find(',')
        .ok_or_else(|| ScramError::protocol("malformed GS2 header"))?;
    // Authzid sits between the two commas; PostgreSQL forbids non-empty authzid.
    if second_comma != 0 {
        return Err(ScramError::protocol(
            "SASL authorization identity (authzid) is not supported",
        ));
    }
    let header_len = first_comma + 2;
    let header = &client_first[..header_len];
    let bare = &client_first[header_len..];
    if bare.is_empty() {
        return Err(ScramError::protocol("empty SCRAM client-first-message-bare"));
    }
    Ok((header, bare))
}

/// Parse strict RFC 5802 `client-first-message-bare`: `n=<saslname>,r=<client-nonce>`.
fn parse_client_first_bare(bare: &str) -> std::result::Result<&str, ScramError> {
    if bare.starts_with("m=") {
        return Err(ScramError::protocol(
            "unsupported mandatory SCRAM extension",
        ));
    }
    let rest = bare
        .strip_prefix("n=")
        .ok_or_else(|| ScramError::protocol("SCRAM client-first-message must start with n="))?;
    let (saslname, after_n) = rest
        .split_once(',')
        .ok_or_else(|| ScramError::protocol("missing nonce in SCRAM client-first-message"))?;
    validate_saslname(saslname)?;

    let after_r = after_n
        .strip_prefix("r=")
        .ok_or_else(|| ScramError::protocol("expected r= nonce in SCRAM client-first-message"))?;
    let (nonce, extra) = match after_r.split_once(',') {
        Some((n, ext)) => (n, Some(ext)),
        None => (after_r, None),
    };
    validate_nonce(nonce)?;

    if let Some(ext) = extra {
        validate_extensions(ext)?;
    }

    Ok(nonce)
}

fn validate_saslname(name: &str) -> std::result::Result<(), ScramError> {
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b',' || b == 0 {
            return Err(ScramError::protocol("invalid character in SCRAM username"));
        }
        if b == b'=' {
            // RFC 5802 §5.1: only `=2C` and `=3D` are valid escapes in saslname.
            if i + 2 >= bytes.len() {
                return Err(ScramError::protocol("truncated escape in SCRAM username"));
            }
            let esc = &bytes[i + 1..i + 3];
            if esc != b"2C" && esc != b"3D" {
                return Err(ScramError::protocol("invalid escape in SCRAM username"));
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    Ok(())
}

fn validate_nonce(nonce: &str) -> std::result::Result<(), ScramError> {
    if nonce.is_empty() || nonce.len() > MAX_CLIENT_NONCE_LEN {
        return Err(ScramError::protocol("invalid SCRAM client nonce length"));
    }
    // RFC 5802 §7: printable = %x21-2B / %x2D-7E (all printable ASCII except ',')
    if !nonce
        .bytes()
        .all(|b| (0x21..=0x7E).contains(&b) && b != b',')
    {
        return Err(ScramError::protocol("invalid character in SCRAM nonce"));
    }
    Ok(())
}

fn validate_extensions(ext: &str) -> std::result::Result<(), ScramError> {
    if ext.is_empty() {
        return Err(ScramError::protocol("trailing comma in SCRAM message"));
    }
    for part in ext.split(',') {
        let (k, v) = part
            .split_once('=')
            .ok_or_else(|| ScramError::protocol("malformed SCRAM extension"))?;
        if k.len() != 1 || !k.bytes().all(|b| b.is_ascii_alphabetic()) || v.is_empty() {
            return Err(ScramError::protocol("malformed SCRAM extension"));
        }
        // Reject mandatory extension `m=` or duplicate core SCRAM attributes.
        if matches!(k, "m" | "n" | "r" | "c" | "p") {
            return Err(ScramError::protocol("invalid SCRAM extension attribute"));
        }
        if !v.bytes().all(|b| (0x21..=0x7E).contains(&b) && b != b',') {
            return Err(ScramError::protocol(
                "invalid character in SCRAM extension value",
            ));
        }
    }
    Ok(())
}

/// Parse strict `client-final-message-without-proof`: `c=<b64>,r=<nonce>`.
fn parse_client_final_without_proof(
    without_proof: &str,
) -> std::result::Result<(&str, &str), ScramError> {
    let rest = without_proof
        .strip_prefix("c=")
        .ok_or_else(|| ScramError::protocol("SCRAM client-final-message must start with c="))?;
    let (cbind_b64, after_c) = rest
        .split_once(',')
        .ok_or_else(|| ScramError::protocol("missing nonce in SCRAM client-final-message"))?;
    let after_r = after_c
        .strip_prefix("r=")
        .ok_or_else(|| ScramError::protocol("expected r= nonce in SCRAM client-final-message"))?;
    let (nonce, extra) = match after_r.split_once(',') {
        Some((n, ext)) => (n, Some(ext)),
        None => (after_r, None),
    };
    if let Some(ext) = extra {
        validate_extensions(ext)?;
    }
    Ok((cbind_b64, nonce))
}

// ---------------------------------------------------------------------------
// Pure-Rust, zero-unsafe cryptography primitives (SHA-224, SHA-256, SHA-384,
// SHA-512, HMAC-SHA-256, PBKDF2-HMAC-SHA-256, Base64, ct_eq, CSPRNG)
// ---------------------------------------------------------------------------

/// Constant-time equality comparison over byte slices.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && std::hint::black_box(a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y))) == 0
}

/// Fill `out` with cryptographically secure random bytes (`/dev/urandom` on Unix, `ring`'s
/// `SystemRandom` via `rustls` on non-Unix when the `tls` feature is enabled, or an OS-seeded
/// SHA-256 fallback otherwise).
pub(crate) fn csprng_bytes(out: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open("/dev/urandom")?.read_exact(out)?;
        Ok(())
    }
    #[cfg(all(not(unix), feature = "tls"))]
    {
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        provider
            .secure_random
            .fill(out)
            .map_err(|_| io::Error::other("CSPRNG failed"))
    }
    #[cfg(all(not(unix), not(feature = "tls")))]
    {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for chunk in out.chunks_mut(32) {
            let mut h = Sha256::new();
            for _ in 0..4 {
                let mut rs = RandomState::new().build_hasher();
                rs.write_u32(std::process::id());
                rs.write_u128(nanos);
                rs.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
                h.update(&rs.finish().to_le_bytes());
            }
            let block = h.finalize();
            chunk.copy_from_slice(&block[..chunk.len()]);
        }
        Ok(())
    }
}

/// Streaming FIPS 180-4 SHA-256 hasher.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

const SHA224_H0: [u32; 8] = [
    0xc1059ed8, 0x367cd507, 0x3070dd17, 0xf70e5939,
    0xffc00b31, 0x68581511, 0x64f98fa7, 0xbefa4fa4,
];

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// Create a fresh SHA-256 context.
    pub const fn new() -> Self {
        Self::with_iv(SHA256_H0)
    }

    const fn with_iv(state: [u32; 8]) -> Self {
        Self {
            state,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    /// Absorb `data` into the SHA-256 state.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            if data.len() < need {
                self.buffer[self.buffer_len..self.buffer_len + data.len()].copy_from_slice(data);
                self.buffer_len += data.len();
                return;
            }
            self.buffer[self.buffer_len..64].copy_from_slice(&data[..need]);
            let block = self.buffer;
            compress_sha256(&mut self.state, &block);
            self.buffer_len = 0;
            data = &data[need..];
        }

        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().expect("64-byte chunk");
            compress_sha256(&mut self.state, block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize_words(mut self) -> [u32; 8] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            compress_sha256(&mut self.state, &block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        compress_sha256(&mut self.state, &block);
        self.state
    }

    /// Finalize and return the 32-byte SHA-256 digest.
    pub fn finalize(self) -> [u8; 32] {
        let words = self.finalize_words();
        let mut out = [0u8; 32];
        for (i, word) in words.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn compress_sha256(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Compute the 28-byte FIPS 180-4 SHA-224 digest of `data`.
pub fn sha224(data: &[u8]) -> [u8; 28] {
    let mut h = Sha256::with_iv(SHA224_H0);
    h.update(data);
    let words = h.finalize_words();
    let mut out = [0u8; 28];
    for (i, word) in words[..7].iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Compute the 32-byte FIPS 180-4 SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

// --- SHA-384 / SHA-512 (for RFC 5929 tls-server-end-point on SHA-384/SHA-512 certs) ---

const SHA384_H0: [u64; 8] = [
    0xcbbb9d5dc1059ed8, 0x629a292a367cd507, 0x9159015a3070dd17, 0x152fecd8f70e5939,
    0x67332667ffc00b31, 0x8eb44a8768581511, 0xdb0c2e0d64f98fa7, 0x47b5481dbefa4fa4,
];

const SHA512_H0: [u64; 8] = [
    0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1,
    0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179,
];

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc,
    0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118,
    0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694,
    0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5,
    0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70,
    0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df,
    0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30,
    0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8, 0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b,
    0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178,
    0x06f067aa72176fba, 0x0a637dc5a2c898a6, 0x113f9804bef90dae, 0x1b710b35131c471b,
    0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

fn compress_sha512(state: &mut [u64; 8], block: &[u8; 128]) {
    let mut w = [0u64; 80];
    for (i, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
        w[i] = u64::from_be_bytes(*chunk);
    }
    for i in 16..80 {
        let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
        let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..80 {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA512_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

fn sha512_family(iv: [u64; 8], mut data: &[u8]) -> [u64; 8] {
    let mut state = iv;
    let total_bits: u128 = (data.len() as u128).wrapping_mul(8);

    while data.len() >= 128 {
        let block: &[u8; 128] = data[..128].try_into().expect("128-byte chunk");
        compress_sha512(&mut state, block);
        data = &data[128..];
    }

    let mut block = [0u8; 128];
    block[..data.len()].copy_from_slice(data);
    block[data.len()] = 0x80;
    if data.len() >= 112 {
        compress_sha512(&mut state, &block);
        block = [0u8; 128];
    }
    block[112..128].copy_from_slice(&total_bits.to_be_bytes());
    compress_sha512(&mut state, &block);
    state
}

/// Compute the 48-byte FIPS 180-4 SHA-384 digest of `data`.
pub fn sha384(data: &[u8]) -> [u8; 48] {
    let state = sha512_family(SHA384_H0, data);
    let mut out = [0u8; 48];
    for (i, word) in state[..6].iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Compute the 64-byte FIPS 180-4 SHA-512 digest of `data`.
pub fn sha512(data: &[u8]) -> [u8; 64] {
    let state = sha512_family(SHA512_H0, data);
    let mut out = [0u8; 64];
    for (i, word) in state.iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_be_bytes());
    }
    out
}

// --- HMAC-SHA-256 & PBKDF2-HMAC-SHA-256 ---

struct HmacSha256State {
    ipad_ctx: Sha256,
    opad_ctx: Sha256,
}

impl HmacSha256State {
    fn new(key: &[u8]) -> Self {
        let mut key_block = [0u8; 64];
        if key.len() > 64 {
            let mut hashed = sha256(key);
            key_block[..32].copy_from_slice(&hashed);
            zeroize_bytes(&mut hashed);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }

        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for i in 0..64 {
            ipad[i] ^= key_block[i];
            opad[i] ^= key_block[i];
        }

        let mut ipad_ctx = Sha256::new();
        ipad_ctx.update(&ipad);
        let mut opad_ctx = Sha256::new();
        opad_ctx.update(&opad);

        zeroize_bytes(&mut key_block);
        zeroize_bytes(&mut ipad);
        zeroize_bytes(&mut opad);

        Self { ipad_ctx, opad_ctx }
    }

    fn mac(&self, data: &[u8]) -> [u8; 32] {
        let mut inner = self.ipad_ctx.clone();
        inner.update(data);
        let mut inner_hash = inner.finalize();

        let mut outer = self.opad_ctx.clone();
        outer.update(&inner_hash);
        zeroize_bytes(&mut inner_hash);
        outer.finalize()
    }

    fn mac_two(&self, a: &[u8], b: &[u8]) -> [u8; 32] {
        let mut inner = self.ipad_ctx.clone();
        inner.update(a);
        inner.update(b);
        let mut inner_hash = inner.finalize();

        let mut outer = self.opad_ctx.clone();
        outer.update(&inner_hash);
        zeroize_bytes(&mut inner_hash);
        outer.finalize()
    }
}

/// Compute RFC 2104 HMAC-SHA-256.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    HmacSha256State::new(key).mac(data)
}

/// Compute 32-byte RFC 8018 PBKDF2-HMAC-SHA-256 (SCRAM-SHA-256 `Hi(password, salt, iterations)`).
///
/// # Panics
/// Panics if `iterations == 0`.
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    assert!(iterations >= 1, "PBKDF2 iteration count must be >= 1");
    let hmac = HmacSha256State::new(password);
    let mut u = hmac.mac_two(salt, &1u32.to_be_bytes());
    let mut out = u;
    for _ in 1..iterations {
        u = hmac.mac(&u);
        for (dst, src) in out.iter_mut().zip(u) {
            *dst ^= src;
        }
    }
    zeroize_bytes(&mut u);
    out
}

/// Interruptible variant of [`pbkdf2_hmac_sha256`] for client SCRAM auth: checks `stop`,
/// `shutdown`, and `deadline` every 1,024 iterations so an adversarial server sending a high
/// iteration count cannot stall failover promotion or server shutdown.
pub(crate) fn pbkdf2_hmac_sha256_interruptible(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    deadline: Instant,
    stop: &AtomicBool,
    shutdown: &AtomicBool,
) -> Option<[u8; 32]> {
    if iterations == 0 {
        return None;
    }
    let hmac = HmacSha256State::new(password);
    let mut u = hmac.mac_two(salt, &1u32.to_be_bytes());
    let mut out = u;
    for iter in 1..iterations {
        if (iter & 0x3FF) == 0
            && (stop.load(Ordering::Acquire)
                || shutdown.load(Ordering::Acquire)
                || Instant::now() >= deadline)
        {
            zeroize_bytes(&mut u);
            zeroize_bytes(&mut out);
            return None;
        }
        u = hmac.mac(&u);
        for (dst, src) in out.iter_mut().zip(u) {
            *dst ^= src;
        }
    }
    zeroize_bytes(&mut u);
    Some(out)
}

// --- Strict RFC 4648 Standard Base64 ---

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `input` using standard RFC 4648 Base64 with `=` padding.
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[(n & 0x3f) as usize] as char);
    }
    match remainder {
        [b0] => {
            let n = (*b0 as u32) << 16;
            out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [b0, b1] => {
            let n = ((*b0 as u32) << 16) | ((*b1 as u32) << 8);
            out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push(B64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strictly decode standard RFC 4648 Base64 (requiring canonical padding and zero trailing bits).
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return None;
    }

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (quartets, _) = bytes.as_chunks::<4>();
    let num_quartets = quartets.len();
    for (idx, q) in quartets.iter().enumerate() {
        let is_last = idx + 1 == num_quartets;
        let v0 = b64_val(q[0])?;
        let v1 = b64_val(q[1])?;
        if q[2] == b'=' {
            if !is_last || q[3] != b'=' || (v1 & 0x0f) != 0 {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
        } else if q[3] == b'=' {
            if !is_last {
                return None;
            }
            let v2 = b64_val(q[2])?;
            if (v2 & 0x03) != 0 {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        } else {
            let v2 = b64_val(q[2])?;
            let v3 = b64_val(q[3])?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
            out.push((v2 << 6) | v3);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha224_sha256_sha384_sha512_fips_vectors() {
        // FIPS 180-4 SHA-224
        assert_eq!(
            hex(&sha224(b"abc")),
            "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7"
        );
        // FIPS 180-4 SHA-256
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let mut h = Sha256::new();
        h.update(b"abcdbcdecdefdefgefghfghighijhijk");
        h.update(b"ijkljklmklmnlmnomnopnopq");
        assert_eq!(
            hex(&h.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        // FIPS 180-4 SHA-384
        assert_eq!(
            hex(&sha384(b"abc")),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );

        // FIPS 180-4 SHA-512
        assert_eq!(
            hex(&sha512(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        assert_eq!(
            hex(&sha512(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            )),
            "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909"
        );
    }

    #[test]
    fn hmac_sha256_rfc4231_vectors() {
        assert_eq!(
            hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn base64_rfc4648_and_strict_rejections() {
        for (plain, enc) in [
            (b"".as_slice(), ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(plain), enc);
            assert_eq!(base64_decode(enc).as_deref(), Some(plain));
        }
        for bad in ["Zg", "Zg=", "Z===", "====", "Zh==", "Zm9=", "Zg==Zg==", "Zm 9v"] {
            assert_eq!(base64_decode(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn rfc7677_scram_sha256_vector_and_verifier_roundtrip() {
        // RFC 7677 §3 test vector
        let salt = base64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let verifier = ScramVerifier::from_password_with_salt("pencil", &salt, 4096).unwrap();
        let encoded = verifier.to_pg_string();
        assert_eq!(ScramVerifier::parse(&encoded), Some(verifier.clone()));

        let mut srv = ScramServer::new(AuthMode::ScramSha256, None).unwrap();
        let mut init_body = Vec::new();
        init_body.extend_from_slice(b"SCRAM-SHA-256\0");
        let client_first = b"n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
        init_body.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
        init_body.extend_from_slice(client_first);

        let parsed = srv.parse_initial_response(&init_body).unwrap();
        let cont = srv
            .build_server_first_with_nonce(
                parsed,
                ResolvedRole {
                    verifier,
                    can_login: true,
                    is_real: true,
                    source: CredentialSource::StaticOrBoot,
                },
                "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0",
            )
            .unwrap();
        assert_eq!(cont[0], b'R');
        assert_eq!(&cont[5..9], &11u32.to_be_bytes());
        assert_eq!(
            &cont[9..],
            b"r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"
        );

        let client_final = b"c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
        let verified = srv.handle_client_final(client_final).unwrap();
        assert_eq!(verified.final_frame[0], b'R');
        assert_eq!(&verified.final_frame[5..9], &12u32.to_be_bytes());
        assert_eq!(
            &verified.final_frame[9..],
            b"v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
    }

    #[test]
    fn verifier_generation_and_parsing_rules() {
        let good = ScramVerifier::from_password("secret").unwrap().to_pg_string();
        assert!(ScramVerifier::parse(&good).is_some());

        // L4: generating a new verifier below 4096 iterations is rejected.
        assert!(ScramVerifier::from_password_with_salt("secret", b"0123456789abcdef", 1000).is_err());

        // M6: non-ASCII passwords (e.g. Roman numeral IX U+2168 that SASLprep NFKC-maps to "IX")
        // are rejected locally rather than silently producing a mismatched hash.
        assert!(ScramVerifier::from_password("\u{2168}").is_err());
        assert!(ScramVerifier::from_password("caf\u{00e9}").is_err());

        // H2: high-iteration stored verifiers (e.g. 600_000) parse cleanly because server never runs PBKDF2.
        let high_iter = "SCRAM-SHA-256$600000:AAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert_eq!(ScramVerifier::parse(high_iter).unwrap().iterations(), 600_000);

        // Malformed verifiers rejected.
        for bad in [
            "",
            "md5abcdef",
            "SCRAM-SHA-256$0:AAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "SCRAM-SHA-256$04096:AAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "SCRAM-SHA-256$10000001:AAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "SCRAM-SHA-256$4096:$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "SCRAM-SHA-256$4096:AAAA$AAAA:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "SCRAM-SHA-256$4096:AAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAA",
            "SCRAM-SHA-256$4096:AAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=$extra",
        ] {
            assert_eq!(ScramVerifier::parse(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn scram_downgrade_and_bad_gs2_rejected_before_role_lookup() {
        let make_init = |mech: &str, msg: &str| {
            let mut b = Vec::new();
            b.extend_from_slice(mech.as_bytes());
            b.push(0);
            b.extend_from_slice(&(msg.len() as i32).to_be_bytes());
            b.extend_from_slice(msg.as_bytes());
            b
        };

        // Downgrade: server offered -PLUS, client sends y,,
        let srv = ScramServer::new(AuthMode::ScramSha256, Some(&[0x42; 32])).unwrap();
        let err = srv
            .parse_initial_response(&make_init("SCRAM-SHA-256", "y,,n=,r=clientnonce"))
            .err()
            .expect("must reject y,, downgrade");
        assert_eq!(err.sqlstate, "08P01");

        // Non-empty authzid rejected
        let srv = ScramServer::new(AuthMode::ScramSha256, None).unwrap();
        let err = srv
            .parse_initial_response(&make_init("SCRAM-SHA-256", "n,a=admin,n=,r=clientnonce"))
            .err()
            .expect("must reject authzid");
        assert_eq!(err.sqlstate, "08P01");

        // Unsupported mandatory extension m= rejected
        let err = srv
            .parse_initial_response(&make_init("SCRAM-SHA-256", "n,,m=foo,n=,r=clientnonce"))
            .err()
            .expect("must reject m=");
        assert_eq!(err.sqlstate, "08P01");
    }

    #[test]
    fn parse_pg_authid_outcome_and_error_codes() {
        let verifier = ScramVerifier::from_password("pg-authid-pass").unwrap();
        let v_str = verifier.to_pg_string();

        let make_row = |col0: Option<&[u8]>, col1: Option<&[u8]>| -> Vec<u8> {
            let mut body = Vec::new();
            body.extend_from_slice(&2u16.to_be_bytes());
            for col in [col0, col1] {
                match col {
                    Some(b) => {
                        body.extend_from_slice(&(b.len() as i32).to_be_bytes());
                        body.extend_from_slice(b);
                    }
                    None => body.extend_from_slice(&(-1i32).to_be_bytes()),
                }
            }
            let mut out = encode_backend_frame(b'D', &body);
            out.extend_from_slice(&encode_backend_frame(b'Z', b"I"));
            out
        };

        assert_eq!(
            parse_pg_authid_outcome(&make_row(Some(b"t"), Some(v_str.as_bytes()))),
            LookupOutcome::Found {
                can_login: true,
                password: StoredPassword::Valid(verifier.clone()),
            }
        );
        assert_eq!(
            parse_pg_authid_outcome(&make_row(Some(b"f"), Some(v_str.as_bytes()))),
            LookupOutcome::Found {
                can_login: false,
                password: StoredPassword::Valid(verifier),
            }
        );
        assert_eq!(
            parse_pg_authid_outcome(&make_row(Some(b"t"), None)),
            LookupOutcome::Found {
                can_login: true,
                password: StoredPassword::Null,
            }
        );
        assert_eq!(
            parse_pg_authid_outcome(&make_row(Some(b"t"), Some(b"md5deadbeef"))),
            LookupOutcome::Found {
                can_login: true,
                password: StoredPassword::Invalid,
            }
        );
        assert_eq!(
            parse_pg_authid_outcome(&encode_backend_frame(b'Z', b"I")),
            LookupOutcome::RoleAbsent
        );

        let err_42p01 = encode_backend_frame(b'E', b"SERROR\0C42P01\0Mmissing\0\0");
        assert_eq!(extract_pg_error_code(&err_42p01).as_deref(), Some("42P01"));
    }

    #[test]
    fn extract_startup_user_rejects_duplicate_user_keys() {
        let body = b"\0\x03\0\0user\0alice\0user\0postgres\0database\0app\0\0";
        let mut frame = Vec::new();
        frame.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        frame.extend_from_slice(body);
        assert_eq!(extract_startup_user(&frame), None);

        let good_body = b"\0\x03\0\0user\0alice\0database\0app\0\0";
        let mut good = Vec::new();
        good.extend_from_slice(&((good_body.len() + 4) as u32).to_be_bytes());
        good.extend_from_slice(good_body);
        assert_eq!(extract_startup_user(&good).as_deref(), Some("alice"));
    }
}
