---
title: Rust API and command-line tool
description: Every public item of the bloodgres and bloodgres-sys crates with signatures, limits and errors, Laravel for Rust wiring, and every subcommand, flag, output line and exit code of the bloodgres CLI.
canonical_url: https://bloodgres.github.io/bloodgres/docs/rust-api-and-cli.md
order: 11
applies_to: Crates bloodgres and bloodgres-sys, version 0.7.0 (Phases 0-18), Rust edition 2024, rustc 1.88 or later
scope: Cargo setup, Server, ServerBuilder, ServerConfig, shared, Engine, Session, Snapshot, PITR, auth and TLS types, errors, raw FFI, Laravel wiring, CLI serve, snapshot, dump, restore, verify
related: [storage-durability-and-pitr.md](storage-durability-and-pitr.md), [replication-and-cdc.md](replication-and-cdc.md), [security-auth-and-rls.md](security-auth-and-rls.md), [c-abi-and-connectors.md](c-abi-and-connectors.md)
sources: crates/bloodgres/Cargo.toml, crates/bloodgres/src/lib.rs, crates/bloodgres/src/server.rs, crates/bloodgres/src/shared.rs, crates/bloodgres/src/ffi.rs, crates/bloodgres/src/auth.rs, crates/bloodgres/src/tls.rs, crates/bloodgres/src/bin/bloodgres.rs, crates/bloodgres-sys/src/lib.rs, docs/PACKAGING.md
---

# Rust API and command-line tool

## Choose an entry point {#choose}

| You need | Use | Takes the directory lock |
| --- | --- | --- |
| A database for one test | `Server::in_memory()` | Not needed |
| A durable database used by one or more processes | `bloodgres::shared(dir)` | Yes |
| The same, with TLS, SCRAM, archive or limits | `bloodgres::shared_with_config(dir, config)` | Yes |
| A durable database in one process that you control fully | `Server::open(dir)` | **No** |
| A database without sockets or threads | `Engine` and `Session` | **No** |
| A clone of a migrated database per test | `Server::snapshot()` and `Server::branch_server()` | Not needed |
| A standalone process for any language | CLI `bloodgres serve` | Yes, with `--dir` |

- DO NOT open one directory twice with `Server::open` or `Engine::open_dir`. The second open succeeds, no error is raised, and the two engines overwrite each other's files. Use `shared()`.
- DO NOT mix `Server::open` or `Engine::open_dir` with `shared()` or the CLI on the same directory. They do not see each other.

## Add the crate {#cargo}

Rust 1.88 or later. **crates.io still has `0.5.0`**, so `bloodgres = "0.7.0"` does not resolve there ([packaging state](c-abi-and-connectors.md#packaging)). Take `0.7.0` from the Git tag and supply the engine from one of these places:

| Way | What you need |
| --- | --- |
| Variable `BLOODGRES_PREBUILT_DIR` | Unpacked `bloodgres-lib-<target>-0.7.0.tar.gz` from GitHub Releases. No Blood compiler. [Targets](c-abi-and-connectors.md#platforms) |
| Variable `BLOODGRES_LIB_DIR` | Absolute path of a directory with `libbloodgres.a` (or `.dylib` / `.dll`) |
| Feature `from-source` | Git checkout + Blood `0.0.23` on `PATH`, Clang 16 or later; Linux or Apple arm64 |
| Version `0.5.0` from crates.io | Nothing extra on `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin`. An older engine: this reference describes `0.7.0` |

```toml Cargo.toml
[dependencies]
bloodgres = { git = "https://github.com/bloodgres/bloodgres", tag = "v0.7.0" }
tokio = { version = "1", features = ["full"] }
tokio-postgres = "0.7"
```

| Feature of `bloodgres` | Default | Effect |
| --- | --- | --- |
| `tls` | On | `TlsConfig`, `with_tls`, TLS 1.3 through `rustls` 0.23 (ring) |
| `from-source` | Off | Builds the engine from the repository; forwards to `bloodgres-sys/from-source` |

With `default-features = false`, `TlsConfig` does not exist, and `require_tls(true)` or `AuthMode::ScramSha256Plus` fails at `build()`.

Items re-exported at the crate root: `AuthMode`, `RoleLookup`, `ScramVerifier`, `Engine`, `Error`, `FeedStatus`, `PitrTarget`, `Result`, `Session`, `Snapshot`, `Server`, `ServerBuilder`, `ServerConfig`, `SharedHandle`, `shared`, `shared_with_config`, `TlsConfig`. Public modules: `auth`, `ffi`, `server`, `shared`, `tls`.

## Server {#server}

A `Server` runs an engine behind a loopback TCP port chosen by the system (`127.0.0.1`), and on Unix also a socket in a `0700` directory. Dropping it closes all clients and stops the threads.

```rust
use bloodgres::Server;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = Server::in_memory()?;
    let (client, connection) =
        tokio_postgres::connect(&server.url("app"), tokio_postgres::NoTls).await?;
    tokio::spawn(connection);

    client.batch_execute("CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL)").await?;
    let row = client
        .query_one("INSERT INTO notes (body) VALUES ($1) RETURNING id", &[&"hello"])
        .await?;
    assert_eq!(row.get::<_, i64>(0), 1);
    Ok(())
}
```

A database name in a URL is created at the first connection to it. The names must not be empty.

| Function or method | Signature | Notes |
| --- | --- | --- |
| `Server::in_memory` | `() -> Result<Server>` | Nothing is written to disk |
| `Server::in_memory_builder` | `() -> ServerBuilder` | |
| `Server::open` | `(path: impl AsRef<Path>) -> Result<Server>` | Creates the directory with mode `0700`. No lock |
| `Server::open_builder` | `(path: impl AsRef<Path>) -> ServerBuilder` | No lock |
| `Server::from_engine` | `(engine: Engine) -> Result<Server>` | |
| `Server::builder` | `(engine: Engine) -> ServerBuilder` | Takes an engine; for a new database use `in_memory_builder` or `open_builder` |
| `Server::from_engine_with_config` | `(engine: Engine, config: ServerConfig) -> Result<Server>` | |
| `engine` | `(&self) -> &Engine` | |
| `url` | `(&self, database: &str) -> String` | Unix socket on Unix, loopback TCP or TLS elsewhere |
| `tcp_url` | `(&self, database: &str) -> String` | `sslmode=disable`; holds the password |
| `tls_url` | `(&self, database: &str) -> String` | `sslmode=require`; same as `tcp_url` without TLS |
| `url_for_user`, `tcp_url_for_user`, `tls_url_for_user` | `(&self, user: &str, database: &str) -> String` | The same URLs for another role. The TCP and TLS forms carry the password from `issue_role_password`, otherwise none; never the password of `postgres` |
| `issue_role_password` | `(&self, role: &str) -> Result<()>` | Gives an existing role a new random password. `postgres`: `Error::Io` with kind `InvalidInput` |
| `tcp_token` | `(&self) -> Option<&str>` | The password of `postgres`; `None` when only `postgres_verifier` was set |
| `port` | `(&self) -> u16` | |
| `socket_dir` | `(&self) -> &Path` | Unix only |
| `auth_mode` | `const (&self) -> AuthMode` | |
| `has_tls` | `(&self) -> bool` | |
| `require_tls` | `const (&self) -> bool` | |
| `checkpoint` | `(&self) -> Result<()>` | Writes `db.bg`, empties `wal.bg` |
| `snapshot` | `(&self) -> Result<Snapshot>` | Committed state only |
| `branch_server` | `(&self, snap: Snapshot) -> Result<Server>` | In-memory copy. Keeps the configuration, but drops `archive_dir` and `replica_of` |
| `is_standby` | `(&self) -> bool` | |
| `promote` | `(&self) -> Result<()>` | Stops the WAL receiver and allows writes |

URL forms:

```text
postgres://postgres@localhost:PORT/DB?host=/tmp/bg-PID-HEX&sslmode=disable     url() on Unix
postgres://postgres:TOKEN@127.0.0.1:PORT/DB?sslmode=disable                     tcp_url()
```

DO NOT log `tcp_url()`, `tls_url()` or `tcp_token()`: `TOKEN` is the password of the superuser `postgres`.

```rust An application role that is not a superuser
use bloodgres::Server;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = Server::in_memory()?;
    let (admin, connection) =
        tokio_postgres::connect(&server.url("app"), tokio_postgres::NoTls).await?;
    tokio::spawn(connection);
    admin.batch_execute("CREATE ROLE appuser LOGIN").await?;
    server.issue_role_password("appuser")?;

    let url = server.tcp_url_for_user("appuser", "app");
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
    tokio::spawn(connection);
    let row = client.query_one("SELECT current_user::text", &[]).await?;
    assert_eq!(row.get::<_, String>(0), "appuser");
    Ok(())
}
```

### Server options {#server-config}

`ServerBuilder` methods and `ServerConfig::with_*` methods set the same options. Both take and return `self`. `ServerBuilder` ends with `build() -> Result<Server>`; `ServerConfig` is for `shared_with_config`, `from_engine_with_config` and `ServerBuilder::config`.

| `ServerBuilder` | `ServerConfig` | Argument | Default | Rule |
| --- | --- | --- | --- | --- |
| `auth_mode` | `with_auth_mode` | `AuthMode` | `Cleartext` | |
| `tls` | `with_tls` | `TlsConfig` | None | Feature `tls` |
| `require_tls` | `with_require_tls` | `bool` | `false` | Needs TLS |
| `role_auth` | `with_role_auth` | `bool` | `false` | Needs SCRAM. `true` = passwords of SQL roles work |
| `role_lookup` | `with_role_lookup` | `RoleLookup` | None | Needs SCRAM |
| `tcp_token` | `with_tcp_token` | `impl Into<String>` | Random, 32 hex digits | Not empty, no control characters; ASCII with SCRAM; at most 1,019 bytes with cleartext |
| `postgres_verifier` | `with_postgres_verifier` | `ScramVerifier` | None | Needs SCRAM. URLs then have no password unless `tcp_token` is set |
| `scram_iterations` | `with_scram_iterations` | `u32` | 4096 | 4,096 to 1,000,000 |
| `max_sessions` | `with_max_sessions` | `usize` | 512 | At least 1; per listener (TCP and socket count apart) |
| `auth_timeout` | `with_auth_timeout` | `Duration` | 10 s | More than 0, at most 3,600 s |
| `archive_dir` | `with_archive_dir` | `impl Into<PathBuf>` | None | Durable engine only |
| `replica_of` | `with_replica_of` | `impl Into<String>` | None | `postgres://` or `postgresql://` URL; no `sslmode=require` |
| `config` | none | `ServerConfig` | | Replaces all options set before |

`ServerConfig` getters: `auth_mode`, `tls`, `require_tls`, `role_lookup`, `scram_iterations` (`Option<u32>`), `max_sessions`, `auth_timeout`, `archive_dir`, `replica_of`. There is no getter for the token or the verifier.

A broken rule is `Error::Io` with kind `InvalidInput` from `build()`, for example `max_sessions must be at least 1`.

```rust
use bloodgres::{AuthMode, Server};
use std::time::Duration;

fn main() -> bloodgres::Result<()> {
    let server = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .role_auth(true)
        .tcp_token("local-dev-only")
        .max_sessions(64)
        .auth_timeout(Duration::from_secs(5))
        .build()?;
    assert_eq!(server.auth_mode(), AuthMode::ScramSha256);
    Ok(())
}
```

## shared(): one directory, many processes {#shared}

The first caller owns the directory and runs the server. Later callers, in any process, get a client handle with the URL of that server and open no database files.

```rust
fn main() -> bloodgres::Result<()> {
    let dir = std::env::temp_dir().join(format!("bg-shared-{}", std::process::id()));
    let handle = bloodgres::shared(&dir)?;
    println!("owner: {}, DATABASE_URL={}", handle.is_owner(), handle.url("app"));
    // Keep `handle` alive while the URL is in use.
    handle.close()?;
    std::fs::remove_dir_all(&dir).ok();
    Ok(())
}
```

| Item | Signature | Notes |
| --- | --- | --- |
| `shared` | `(dir: impl AsRef<Path>) -> Result<SharedHandle>` | Waits up to 5 s for an owner that starts or stops, then `Error::Io` with kind `TimedOut` |
| `shared_with_config` | `(dir: impl AsRef<Path>, config: ServerConfig) -> Result<SharedHandle>` | `config` counts only for the owner |
| `is_owner` | `(&self) -> bool` | |
| `port` | `(&self) -> u16` | |
| `url`, `tcp_url` | `(&self, database: &str) -> String` | As for `Server` |
| `tls_url` | `(&self, database: &str) -> Option<String>` | `None` when the owner has no TLS |
| `server` | `(&self) -> Option<&Server>` | `Some` only in the owner |
| `close` | `(self) -> Result<()>` | Owner: stop, checkpoint, release the lock. Client: does nothing |

- When the owner exits, connections of all processes end. Reconnecting to the old URL fails: call `shared()` again. One of the callers becomes the new owner.
- A crash of the owner loses no committed data; the system releases the lock.
- DO NOT delete `owner.lock` while a process may use the directory.
- DO NOT keep a clone of the owner's `Engine` longer than the handle.

## Engine {#engine}

`Engine` is `Clone`, `Send` and `Sync`; clones point to the same database. The last clone, session or server that is dropped closes it with a checkpoint.

| Function or method | Signature | Notes |
| --- | --- | --- |
| `Engine::in_memory` | `() -> Result<Engine>` | |
| `Engine::open_dir` | `(path: impl AsRef<Path>) -> Result<Engine>` | UTF-8 path, not a symbolic link; mode `0700`. No lock |
| `Engine::open` | `(path: &str) -> Result<Engine>` | `""` and `":memory:"` are in memory. Prefer `open_dir` for a directory |
| `Engine::from_image` | `(image: &[u8]) -> Result<Engine>` | In memory. Damaged image: `Error::Abi(-1)` |
| `open_session` | `(&self) -> Result<Session>` | |
| `snapshot` | `(&self) -> Result<Snapshot>` | Lives until the engine closes |
| `branch` | `(&self, snap: Snapshot) -> Result<Engine>` | In-memory copy-on-write engine |
| `checkpoint` | `(&self) -> Result<()>` | No effect in memory |
| `dump_image` | `(&self) -> Result<Vec<u8>>` | All databases, committed state, at most 256 MiB |
| `wal_bytes_written` | `(&self) -> u64` | |
| `cancel_query` | `(&self, pid: i32, secret_key: i32) -> Result<bool>` | `false`: no such session |
| `cancel_all` | `(&self) -> Result<()>` | |
| `is_poisoned` | `(&self) -> bool` | `true` after a trap |
| `set_archive_dir` | `(&self, path: Option<&Path>) -> Result<()>` | `None` turns archiving off. In-memory engine: `Error::Io` |
| `set_standby` | `(&self, standby: bool) -> Result<()>` | `true`: writes fail with `25006` |
| `promote` | `(&self) -> Result<()>` | Same as `set_standby(false)` |
| `wal_read_since` | `(&self, from_lsn: u64) -> Result<Vec<u8>>` | WAL v3 frames after `from_lsn`; empty when there are none. At most 64 MiB |
| `apply_wal_frames` | `(&self, data: &[u8]) -> Result<u64>` | Standby only; the frames must follow the last LSN without a gap |
| `Engine::restore_image_to_dir` | `(image: &[u8], dir: impl AsRef<Path>) -> Result<()>` | The directory must be empty or missing |
| `Engine::restore_image_to_dir_force` | `(image: &[u8], dir: impl AsRef<Path>) -> Result<()>` | Replaces a database. Refuses a directory with a live owner |
| `Engine::restore_pitr_to_dir` | `(base_image: &[u8], archive_dir: &Path, target_dir: &Path, target: PitrTarget, inclusive: bool) -> Result<u64>` | Returns the last LSN. See [PITR](storage-durability-and-pitr.md#pitr) |

```rust
use bloodgres::Engine;

fn main() -> bloodgres::Result<()> {
    let engine = Engine::in_memory()?;
    let image = engine.dump_image()?;
    let copy = Engine::from_image(&image)?;
    let branch = copy.branch(copy.snapshot()?)?;
    assert!(!branch.is_poisoned());
    Ok(())
}
```

### PitrTarget {#pitr-target}

| Variant or function | Meaning |
| --- | --- |
| `Latest` | Everything in the archive |
| `Xid(u64)` | Up to this transaction ID |
| `TimestampUs(i64)` | Up to this commit time, in microseconds since **2000-01-01 UTC** |
| `PitrTarget::from_unix_micros(i64) -> Option<PitrTarget>` | Converts microseconds since 1970 |

`ffi::PG_EPOCH_UNIX_MICROS` is `946_684_800_000_000`.

### Session {#session}

A `Session` is one PostgreSQL connection without a socket. You feed it protocol bytes and get protocol bytes back. It is `Send` but not `Sync`. It keeps its engine alive.

| Item | Signature or meaning |
| --- | --- |
| `feed` | `(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<FeedStatus>` |
| `FeedStatus::Ok(n)` | `out[..n]` holds the reply |
| `FeedStatus::NeedMore` | The message is not complete; send more bytes |
| `FeedStatus::WouldBlock` | The statement waits for a lock; feed empty input later to try again |
| `FeedStatus::Terminated` | The session is over |

- `feed` makes `out` at least 4,096 bytes long. Read only `out[..n]`.
- One reply is at most 64 MiB (`MAX_RESPONSE_BYTES`).
- The first message must be a startup message. No password is asked at this level.

```rust
use bloodgres::{Engine, FeedStatus};

fn main() -> bloodgres::Result<()> {
    let engine = Engine::in_memory()?;
    let mut session = engine.open_session()?;
    let mut out = Vec::new();

    let params = b"\x00\x03\x00\x00user\0postgres\0database\0app\0\0";
    let mut startup = ((params.len() + 4) as u32).to_be_bytes().to_vec();
    startup.extend_from_slice(params);
    assert!(matches!(session.feed(&startup, &mut out)?, FeedStatus::Ok(_)));

    let sql = b"SELECT 41 + 1\0";
    let mut query = vec![b'Q'];
    query.extend_from_slice(&((sql.len() + 4) as u32).to_be_bytes());
    query.extend_from_slice(sql);
    if let FeedStatus::Ok(n) = session.feed(&query, &mut out)? {
        assert!(out[..n].windows(2).any(|w| w == b"42"));
    }
    Ok(())
}
```

## Errors {#errors}

`bloodgres::Result<T>` is `Result<T, bloodgres::Error>`. SQL errors are not in this type: they travel over the wire as SQLSTATE codes ([list](system-catalogs-and-gucs.md#sqlstates)).

| Variant | Text | What to do |
| --- | --- | --- |
| `Trap { code: i32, message: String }` | `Blood runtime trap (code N): …` | The engine is poisoned. Drop it and open the directory again; the WAL is replayed |
| `Poisoned` | `Bloodgres engine is poisoned after a runtime trap` | Same |
| `Abi(i32)` | `Bloodgres ABI error (code N)` | `-1` invalid argument or data, `-2` not found ([codes](c-abi-and-connectors.md#status-codes)) |
| `Io(std::io::Error)` | `I/O error: …` | Files, sockets, bad options, `TimedOut` of `shared()` |

A trap does not end the Rust process. A poisoned engine is not checkpointed when it is dropped, so the files keep the last good state.

## Test isolation {#test-branches}

Migrate once, then give each test its own server. A branch copies no rows until they change.

```rust
use bloodgres::Server;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let template = Server::in_memory()?;
    let (client, connection) =
        tokio_postgres::connect(&template.url("app"), tokio_postgres::NoTls).await?;
    tokio::spawn(connection);
    client.batch_execute("CREATE TABLE users (id INT PRIMARY KEY)").await?;
    let snapshot = template.snapshot()?;

    for _ in 0..3 {
        let server = template.branch_server(snapshot)?;
        let (db, connection) =
            tokio_postgres::connect(&server.url("app"), tokio_postgres::NoTls).await?;
        tokio::spawn(connection);
        assert_eq!(db.execute("INSERT INTO users VALUES (1)", &[]).await?, 1);
    }
    Ok(())
}
```

- Keep `template` alive while you still call `branch_server`.
- Finish the transactions first: a snapshot holds committed data only.

## Primary and standby {#standby}

```rust
use bloodgres::Server;

fn main() -> bloodgres::Result<()> {
    let primary = Server::in_memory()?;
    let standby = Server::in_memory_builder()
        .replica_of(primary.tcp_url("postgres"))
        .build()?;
    assert!(standby.is_standby());
    standby.promote()?;
    assert!(!standby.is_standby());
    Ok(())
}
```

A standby that starts empty is correct only when the primary still has its whole history in the running process. Otherwise [seed it](replication-and-cdc.md#seed).

## Authentication and TLS types {#auth-types}

| Item | Signature or values |
| --- | --- |
| `AuthMode` | `Cleartext` (default), `ScramSha256`, `ScramSha256Plus` |
| `AuthMode::parse` | `(s: &str) -> Option<AuthMode>`; `FromStr` and `Display` too. Names: `cleartext`, `scram-sha-256`, `scram-sha-256-plus` |
| `AuthMode::as_str` | `const (&self) -> &'static str` |
| `RoleLookup::Static` | `(HashMap<String, ScramVerifier>)`. A missing `postgres` still uses the token |
| `RoleLookup::EnginePgAuthid` | Reads the passwords of SQL roles; same as `role_auth(true)` |
| `ScramVerifier::from_password` | `(password: &str) -> io::Result<ScramVerifier>`; ASCII only, 4,096 iterations |
| `ScramVerifier::from_password_with_iterations` | `(password: &str, iterations: u32) -> io::Result<ScramVerifier>` |
| `ScramVerifier::from_password_with_salt` | `(password, salt, iterations) -> io::Result<ScramVerifier>` |
| `ScramVerifier::parse` | `(verifier: &str) -> Option<ScramVerifier>`; at most 10,000,000 iterations |
| `ScramVerifier::to_pg_string` | `(&self) -> String`: `SCRAM-SHA-256$ITER:SALT$STORED:SERVER` |
| `ScramVerifier` getters | `iterations`, `salt`, `stored_key`, `server_key` |
| `TlsConfig::from_pem_files` | `(cert_path, key_path) -> Result<TlsConfig>`; TLS 1.3 only; files up to 1 MiB; key mode without group and other bits |
| `TlsConfig::from_pem_bytes` | `(cert_pem: &[u8], key_pem: &[u8]) -> Result<TlsConfig>`; PKCS#8, PKCS#1, SEC1 keys |
| `TlsConfig::from_server_config` | `(config: Arc<rustls::ServerConfig>, leaf_cert_der: Vec<u8>) -> Result<TlsConfig>`; you choose the TLS versions |
| `TlsConfig` getters | `server_config`, `leaf_cert_der`, `channel_binding_hash` (`None` for Ed25519) |

Public helpers in `bloodgres::auth`: `Sha256` (`new`, `update`, `finalize`), `sha224`, `sha256`, `sha384`, `sha512`, `hmac_sha256`, `pbkdf2_hmac_sha256`, `base64_encode`, `base64_decode`, `ct_eq`. In `bloodgres::tls`: `rfc5929_tls_server_end_point`.

| Constant in `bloodgres::auth` | Value |
| --- | --- |
| `DEFAULT_SCRAM_ITERATIONS`, `MIN_GENERATED_SCRAM_ITERATIONS` | 4,096 |
| `MAX_GENERATED_SCRAM_ITERATIONS` | 1,000,000 |
| `MAX_PARSED_SCRAM_ITERATIONS` | 10,000,000 |
| `MECHANISM_SCRAM_SHA_256` | `SCRAM-SHA-256` |
| `MECHANISM_SCRAM_SHA_256_PLUS` | `SCRAM-SHA-256-PLUS` |

How login works, with every error: [Authentication modes](security-auth-and-rls.md#auth-modes).

## Laravel for Rust {#laravel}

Bloodgres has no Laravel-specific API. Give the framework a URL; it uses its normal PostgreSQL driver.

| Use | Code | `DATABASE_URL` |
| --- | --- | --- |
| Tests | `Server::in_memory()?`, one `branch_server` per test | `server.url("app")` |
| Web server, queue worker and console commands on one directory | `bloodgres::shared("storage/bloodgres")?` in each process | `handle.url("app")` |
| Bloodgres as its own process | `bloodgres serve --dir storage/bloodgres --db app` | `DATABASE_URL` of the ready file |

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let storage = std::env::temp_dir().join(format!("bg-laravel-{}", std::process::id()));
    let database = bloodgres::shared(&storage)?;
    let url = database.url("app");
    println!("DATABASE_URL={url}");
    // Start the framework with this URL here. Keep `database` alive until it stops.
    database.close()?;
    std::fs::remove_dir_all(&storage).ok();
    Ok(())
}
```

- With `shared()`, the process that became the owner must live as long as the others need the database. If a short console command can be first, run `bloodgres serve` as its own process.
- Migrations, jobs with `FOR UPDATE SKIP LOCKED`, and vector columns use SQL covered in [DDL](ddl-and-schema.md), [locking](transactions-mvcc-and-locking.md#row-locks) and [types](types-and-operators.md).

## Raw bindings: bloodgres-sys {#sys}

`bloodgres-sys` declares the 25 C functions and these constants. All functions are `unsafe extern "C"`. Rules and signatures: [C ABI](c-abi-and-connectors.md#c-abi).

| Constant | Value |
| --- | --- |
| `BLOODGRES_TRAP` | 0 |
| `BLOODGRES_OK` | 1 |
| `BLOODGRES_NEED_MORE` | 2 |
| `BLOODGRES_BUF_SMALL` | 3 |
| `BLOODGRES_WOULD_BLOCK` | 4 |
| `BLOODGRES_TERMINATED` | 5 |
| `BLOODGRES_ERR_INVALID` | -1 |
| `BLOODGRES_ERR_NOT_FOUND` | -2 |

Safe helpers in `bloodgres::ffi`: `abi_version() -> u32` (returns 1) and `trigger_test_trap(trigger: i32) -> Result<()>`, which causes a trap on purpose for tests.

## CLI {#cli}

Download it for Linux from the [release](https://github.com/bloodgres/bloodgres/releases/tag/v0.7.0) (`bloodgres-cli-<target>-0.7.0.tar.gz`; the one for `linux-gnu` needs glibc 2.34 or later, the one for `linux-musl` is static and runs on any Linux), or build it with `cargo build --release -p bloodgres --bin bloodgres`. Flags take `--flag value` or `--flag=value`.

| Rule | Value |
| --- | --- |
| Success | Exit code 0 |
| Any error | Exit code 1, one line on standard error: `bloodgres: MESSAGE` |
| No subcommand, or an unknown one | Prints the help, exit code 1 |
| `--help`, `-h` | Prints the help |
| `--version`, `-V` | Prints `bloodgres 0.7.0` |
| Largest image or SQL file | 256 MiB |
| Symbolic links | Not followed for databases, images and archives |

### serve {#serve}

```sh
bloodgres serve --dir ./data --db app --ready-file ./bloodgres.env
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--memory` | Used when `--dir` is absent | Nothing is stored. Not together with `--dir` |
| `--dir PATH` | None | Durable database. Takes the lock |
| `--db NAME` | `postgres` | Database to create if missing. Repeatable; the first one is in the URLs. Not with `--replica-of` |
| `--ready-file PATH` | None | File with the URLs, written when the server accepts connections |
| `--archive-dir PATH` | None | WAL archive. Needs `--dir` |
| `--replica-of URL` | None | Run as a read-only standby of this primary. A directory stays a standby from then on |
| `--promote` | Off | Make a standby directory a primary of its own, on a new timeline. Needs `--dir`; not with `--replica-of` |
| `--auth MODE` | `cleartext` | `cleartext`, `scram-sha-256` or `scram-sha-256-plus` (needs TLS). Both SCRAM modes also accept SQL role passwords |
| `--tls-cert PATH` | None | PEM certificate chain. Only together with `--tls-key` |
| `--tls-key PATH` | None | PEM key; mode `0600` |
| `--require-tls` | Off | Refuse TCP without TLS. Needs both TLS files |
| `--user NAME` | None | Creates the role if it is missing (`LOGIN CREATEDB`, not a superuser), makes it the owner of each `--db` and of schema `public` there, and prints the URLs for it with a password of its own. Not with `--replica-of` |
| `--extension NAME` | None | Installs the extension in each `--db` (or in `postgres` without one) and in `template1`. Repeatable. An unknown name stops the start before any file is made. Not with `--replica-of` |

There is no flag for the port, the host, the session limit or the login timeout. The server listens on `127.0.0.1` with a free port. Use the [Rust API](#server-config) for the limits.

The ready file and standard output have the same lines:

```env bloodgres.env
UDS_URL=postgres://postgres@localhost:34901/app?host=/tmp/bg-1288948-6b554606&sslmode=disable
TCP_URL=postgres://postgres:TOKEN@127.0.0.1:34901/app?sslmode=disable
DATABASE_URL=postgres://postgres@localhost:34901/app?host=/tmp/bg-1288948-6b554606&sslmode=disable
PORT=34901
```

| Fact | Value |
| --- | --- |
| Ready file | Written atomically with mode `0600`; removed when shutdown starts |
| With TLS | Extra line `TLS_URL` (`sslmode=require`) |
| With `--require-tls` | No `TCP_URL` |
| `SIGINT`, `SIGTERM` | Stop clients, checkpoint, exit 0 |
| Engine trap | Exit 1; start again to recover |
| Directory in use | `serve: data is already owned by another running Bloodgres server (port N)`, exit 1 |

DO NOT `source` the ready file in a shell: the URLs contain `&`. Read one value like this:

```sh
DATABASE_URL="$(sed -n 's/^DATABASE_URL=//p' bloodgres.env)"
```

### snapshot {#snapshot}

```sh
bloodgres snapshot --dir ./data --out backup.bg
```

Writes an image of all databases. The server must be stopped; otherwise: `data is locked by a running Bloodgres server; …`. Output: `Snapshot written: backup.bg (215 bytes)`.

### dump {#dump}

```sh
bloodgres dump --dir ./data --db app --out app.sql
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--dir PATH` | Required | Directory without a running server |
| `--db NAME` | `postgres` | One database |
| `--schema-only` | Off | No rows. Not with `--data-only` |
| `--data-only` | Off | Only rows |
| `--out FILE` | Standard output | |

The result is plain SQL with `COPY … FROM stdin` blocks covering **all user schemas** in the database (`CREATE SCHEMA`, schema-qualified collations, enums/composites/ranges/domains, FDWs/servers/foreign tables, sequences with `OWNED BY` and `setval`, tables/partitions/inheritance, `COPY` data, cross-schema foreign keys, indexes, dependency-ordered views and materialized views, functions and procedures, rules, triggers, RLS policies, owners, grants/revokes, and comments). A missing database is an error: `dump: database 'x' does not exist`.

### restore {#restore}

```sh
bloodgres restore --in backup.bg --dir ./restored
bloodgres restore --sql app.sql --dir ./restored-sql --db app
bloodgres restore --in base.bg --wal-archive ./arch --pitr-time 2026-05-01T12:00:00Z --dir ./recovered
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--dir PATH` | Required | Target. Must be empty or missing without `--force` |
| `--in FILE` | None | Image from `snapshot` or `dump_image`. Not with `--sql` |
| `--sql FILE` | None | SQL file from `dump` (supports full multi-schema dumps cleanly). A plain file of `pg_dump` works after you remove its `\restrict` and `\unrestrict` lines |
| `--db NAME` | `postgres` | Target database. Only with `--sql` |
| `--force` | Off | Replace an existing database |
| `--wal-archive DIR` | None | Apply this archive to the image |
| `--pitr-xid N` | None | Stop at a transaction. Needs `--wal-archive`. Not with `--pitr-time` |
| `--pitr-time TIME` | None | Stop at a time in RFC 3339 form with an offset, such as `2026-05-01T12:00:00Z` |
| `--exclusive` | Off | Stop before the target. Needs a target |

- The result is built beside the target and moved into place. A failed restore leaves the target as it was.
- A target that the archive does not reach is an error: `Bloodgres ABI error (code -1)`.
- Output: `Restored 215 bytes from backup.bg to restored/db.bg (format v1, next_xid=12, CRC32C and schema verified)` or `PITR restored base.bg + WAL archive arch to recovered (recovered LSN 0/137)`.

### verify {#verify}

```sh
bloodgres verify backup.bg
```

Checks the checksum and the schema of an image; `--in FILE` works too. Output: `OK: backup.bg (215 bytes, format v1, next_xid=12)`. It does not check WAL archives.

### Not in the CLI {#cli-unsupported}

| Missing | Use |
| --- | --- |
| Interactive SQL shell | `psql "$DATABASE_URL"` for SQL. Most listing commands work, `\d table` does not: [list](c-abi-and-connectors.md#psql) |
| Promote a standby that is running | `Server::promote()` in Rust. From the shell, stop it and start it with `serve --dir DIR --promote` |
| Backup of a running server | [`pg_dump`](storage-durability-and-pitr.md#pg-dump), a WAL archive with a base image, or `dump_image()` in the owner process |
| Parts of a database, compressed dumps | [`pg_dump` and `pg_restore`](storage-durability-and-pitr.md#pg-dump) of PostgreSQL 16 and 18 (verified live against 18.7) |
