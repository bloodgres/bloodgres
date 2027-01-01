//! Pure-`std` `bloodgres` CLI binary (`serve`, `snapshot`, `dump`, `restore`, `verify`).
//!
//! Intentionally depends only on the Rust standard library and `bloodgres` (zero Tokio, zero
//! external CLI parser crates).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

#[cfg(feature = "tls")]
use bloodgres::TlsConfig;
use bloodgres::{
    AuthMode, Engine, FeedStatus, PitrTarget, Server, ServerConfig, Session, SharedHandle,
};

/// Largest snapshot image accepted by `restore` / `verify` (matches `Engine::dump_image`).
const MAX_IMAGE_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "m68k"
    )
))]
const O_NOFOLLOW: i32 = 0x8000;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "m68k"
    ))
))]
const O_NOFOLLOW: i32 = 0x2_0000;
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const O_NOFOLLOW: i32 = 0x100;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const O_NOFOLLOW: i32 = 0;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(target_arch = "mips", target_arch = "mips64", target_arch = "sparc64"))
))]
const O_NONBLOCK: i32 = 0x800;
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const O_NONBLOCK: i32 = 0x4;
#[cfg(all(
    unix,
    not(any(
        all(
            any(target_os = "linux", target_os = "android"),
            not(any(target_arch = "mips", target_arch = "mips64", target_arch = "sparc64"))
        ),
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const O_NONBLOCK: i32 = 0;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_glibc_allocator() {
    // Cap glibc ptmalloc2 arenas before worker threads start so multi-connection bursts do not
    // fan out across `8 * cores` separate 64 MiB arenas, while preserving `std.mem.trim_heap()`.
    const M_ARENA_MAX: std::ffi::c_int = -8;
    unsafe extern "C" {
        fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
    }
    // SAFETY: `mallopt(M_ARENA_MAX, 2)` is a documented glibc allocator tuning call invoked
    // single-threaded at process startup before spawning worker threads.
    let _ = unsafe { mallopt(M_ARENA_MAX, 2) };
}

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    tune_glibc_allocator();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr(), "bloodgres: {err}");
            ExitCode::FAILURE
        }
    }
}

fn write_stdout(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e),
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let Some(cmd) = args.next() else {
        let _ = print_main_help();
        return Err("missing subcommand (expected serve, snapshot, dump, restore, or verify)".into());
    };
    match cmd.to_str() {
        Some("serve") => cmd_serve(args),
        Some("snapshot") => cmd_snapshot(args),
        Some("dump") => cmd_dump(args),
        Some("restore") => cmd_restore(args),
        Some("verify") => cmd_verify(args),
        Some("-h" | "--help" | "help") => {
            print_main_help()?;
            Ok(())
        }
        Some("-V" | "--version") => {
            write_stdout(&format!("bloodgres {}\n", env!("CARGO_PKG_VERSION")))?;
            Ok(())
        }
        _ => {
            let _ = print_main_help();
            Err(format!("unknown subcommand: {}", cmd.to_string_lossy()).into())
        }
    }
}

fn print_main_help() -> io::Result<()> {
    write_stdout(&format!(
        "bloodgres {} — embeddable PostgreSQL-dialect database CLI\n\
         \n\
         Usage:\n\
         \x20 bloodgres serve [--memory | --dir PATH] [--db NAME ...] [--ready-file PATH]\n\
         \x20                 [--archive-dir PATH] [--replica-of PRIMARY_URL]\n\
         \x20                 [--auth=cleartext|scram-sha-256|scram-sha-256-plus]\n\
         \x20                 [--tls-cert=PATH --tls-key=PATH] [--require-tls]\n\
         \x20                 [--user NAME] [--extension NAME ...]\n\
         \x20 bloodgres snapshot --dir PATH --out FILE\n\
         \x20 bloodgres dump --dir PATH [--db NAME] [--schema-only | --data-only] [--out FILE]\n\
         \x20 bloodgres restore --in FILE --dir PATH [--wal-archive DIR]\n\
         \x20                   [--pitr-xid N | --pitr-time RFC3339] [--exclusive] [--force]\n\
         \x20 bloodgres restore --sql FILE --dir PATH [--db NAME] [--force]\n\
         \x20 bloodgres verify FILE\n\
         \n\
         Options:\n\
         \x20 -h, --help     Show help\n\
         \x20 -V, --version  Show version\n",
        env!("CARGO_PKG_VERSION")
    ))
}

struct ReadyFileGuard(PathBuf);

impl Drop for ReadyFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// --- `bloodgres serve` ---

fn cmd_serve(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let mut use_memory = false;
    let mut data_dir: Option<PathBuf> = None;
    let mut dbs: Vec<String> = Vec::new();
    let mut ready_file: Option<PathBuf> = None;
    let mut archive_dir: Option<PathBuf> = None;
    let mut replica_of: Option<String> = None;
    let mut auth_mode = AuthMode::Cleartext;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut require_tls = false;
    let mut user: Option<String> = None;
    let mut extensions: Vec<String> = Vec::new();

    while let Some(arg) = args.next() {
        if arg == "--memory" {
            use_memory = true;
        } else if let Some(val) = take_opt_os(&arg, "--dir", &mut args)? {
            data_dir = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--db", &mut args)? {
            let name = val
                .into_string()
                .map_err(|_| "--db name must be valid UTF-8")?;
            if name.is_empty() || name.contains('\0') {
                return Err("--db name must be non-empty and must not contain NUL".into());
            }
            dbs.push(name);
        } else if let Some(val) = take_opt_os(&arg, "--user", &mut args)? {
            user = Some(parse_name("--user", val)?);
        } else if let Some(val) = take_opt_os(&arg, "--extension", &mut args)? {
            extensions.push(parse_name("--extension", val)?);
        } else if let Some(val) = take_opt_os(&arg, "--ready-file", &mut args)? {
            ready_file = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--archive-dir", &mut args)? {
            archive_dir = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--replica-of", &mut args)? {
            let url = val
                .into_string()
                .map_err(|_| "serve: --replica-of URL must be valid UTF-8")?;
            if url.is_empty() || url.contains('\0') {
                return Err("serve: --replica-of URL must be non-empty".into());
            }
            replica_of = Some(url);
        } else if let Some(val) = take_opt_os(&arg, "--auth", &mut args)? {
            let mode_str = val
                .into_string()
                .map_err(|_| "--auth value must be valid UTF-8")?;
            auth_mode = AuthMode::parse(&mode_str).ok_or_else(|| {
                format!(
                    "serve: invalid --auth value '{mode_str}' (expected cleartext, scram-sha-256, or scram-sha-256-plus)"
                )
            })?;
        } else if let Some(val) = take_opt_os(&arg, "--tls-cert", &mut args)? {
            tls_cert = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--tls-key", &mut args)? {
            tls_key = Some(PathBuf::from(val));
        } else if arg == "--require-tls" {
            require_tls = true;
        } else if arg == "-h" || arg == "--help" {
            write_stdout(
                "Usage: bloodgres serve [--memory | --dir PATH] [--db NAME ...] [--ready-file PATH]\n\
                 \x20                      [--archive-dir PATH] [--replica-of PRIMARY_URL]\n\
                 \x20                      [--auth=cleartext|scram-sha-256|scram-sha-256-plus]\n\
                 \x20                      [--tls-cert=PATH --tls-key=PATH] [--require-tls]\n\
                 \x20                      [--user NAME] [--extension NAME ...]\n\
                 \n\
                 \x20 --user NAME       create a non-superuser role (LOGIN CREATEDB) and print its URLs\n\
                 \x20 --extension NAME  install an extension in each database (repeatable)\n",
            )?;
            return Ok(());
        } else {
            return Err(format!("serve: unknown argument: {}", arg.to_string_lossy()).into());
        }
    }

    if use_memory && data_dir.is_some() {
        return Err("serve: --memory and --dir cannot be used together".into());
    }
    if archive_dir.is_some() && data_dir.is_none() {
        return Err("serve: --archive-dir requires --dir PATH".into());
    }
    if replica_of.is_some() && !dbs.is_empty() {
        return Err(
            "serve: --db cannot be used with --replica-of (standby replicates databases from primary)"
                .into(),
        );
    }
    if replica_of.is_some() && user.is_some() {
        return Err(
            "serve: --user cannot be used with --replica-of (standby replicates roles from primary)"
                .into(),
        );
    }
    if replica_of.is_some() && !extensions.is_empty() {
        return Err(
            "serve: --extension cannot be used with --replica-of (standby replicates extensions from primary)"
                .into(),
        );
    }
    if tls_cert.is_some() != tls_key.is_some() {
        return Err("serve: --tls-cert and --tls-key must be provided together".into());
    }
    if require_tls && (tls_cert.is_none() || tls_key.is_none()) {
        return Err("serve: --require-tls requires both --tls-cert and --tls-key".into());
    }
    if auth_mode == AuthMode::ScramSha256Plus && (tls_cert.is_none() || tls_key.is_none()) {
        return Err(
            "serve: --auth=scram-sha-256-plus requires both --tls-cert and --tls-key".into(),
        );
    }

    check_extensions(&extensions)?;

    let mut config = ServerConfig::new()
        .with_auth_mode(auth_mode)
        .with_require_tls(require_tls);
    if matches!(auth_mode, AuthMode::ScramSha256 | AuthMode::ScramSha256Plus) {
        config = config.with_role_auth(true);
    }
    if let Some(ref dir) = archive_dir {
        config = config.with_archive_dir(dir);
    }
    if let Some(ref primary_url) = replica_of {
        config = config.with_replica_of(primary_url);
    }

    #[cfg(feature = "tls")]
    let config = if let (Some(cert_path), Some(key_path)) = (&tls_cert, &tls_key) {
        let tls = TlsConfig::from_pem_files(cert_path, key_path)
            .map_err(|e| format!("serve: failed to load TLS certificate/key: {e}"))?;
        config.with_tls(tls)
    } else {
        config
    };
    #[cfg(not(feature = "tls"))]
    if tls_cert.is_some()
        || tls_key.is_some()
        || require_tls
        || auth_mode == AuthMode::ScramSha256Plus
    {
        return Err(
            "serve: TLS support is not compiled in (rebuild with the `tls` feature)".into(),
        );
    }

    // Reset flag and install signal handlers before publishing readiness so an immediate
    // SIGINT/SIGTERM is never missed.
    SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    install_signal_handlers()?;

    enum ServeHandle {
        Memory(Server),
        Dir(SharedHandle),
    }

    impl ServeHandle {
        fn server(&self) -> &Server {
            match self {
                Self::Memory(server) => server,
                Self::Dir(handle) => handle.server().expect("owner handle carries server"),
            }
        }
    }

    let is_replica = replica_of.is_some();
    let handle = match &data_dir {
        Some(dir) => {
            let shared = bloodgres::shared_with_config(dir, config)?;
            if !shared.is_owner() {
                return Err(format!(
                    "serve: {} is already owned by another running Bloodgres server (port {})",
                    dir.display(),
                    shared.port()
                )
                .into());
            }
            if !is_replica {
                precreate_databases(shared.server().expect("owner").engine(), &dbs)?;
            }
            ServeHandle::Dir(shared)
        }
        None => {
            let engine = Engine::in_memory()?;
            if !is_replica {
                precreate_databases(&engine, &dbs)?;
            }
            ServeHandle::Memory(Server::from_engine_with_config(engine, config)?)
        }
    };

    let server = handle.server();
    let serve_user = user.as_deref().unwrap_or("postgres");
    if !is_replica {
        // SCRAM modes read role passwords from `pg_authid`; cleartext accepts the token as is.
        let password = match auth_mode {
            AuthMode::Cleartext => None,
            _ => server.tcp_token(),
        };
        provision(server.engine(), serve_user, password, &dbs, &extensions)?;
    }
    let primary_db = dbs.first().map(String::as_str).unwrap_or("postgres");
    let uds_url = server.url_for_user(serve_user, primary_db);
    let tcp_url = server.tcp_url_for_user(serve_user, primary_db);
    let port = server.port();

    let payload = if server.has_tls() {
        let tls_url = server.tls_url_for_user(serve_user, primary_db);
        if require_tls {
            format!("UDS_URL={uds_url}\nTLS_URL={tls_url}\nDATABASE_URL={uds_url}\nPORT={port}\n")
        } else {
            format!(
                "UDS_URL={uds_url}\nTCP_URL={tcp_url}\nTLS_URL={tls_url}\nDATABASE_URL={uds_url}\nPORT={port}\n"
            )
        }
    } else {
        format!("UDS_URL={uds_url}\nTCP_URL={tcp_url}\nDATABASE_URL={uds_url}\nPORT={port}\n")
    };
    let ready_guard = if let Some(path) = &ready_file {
        let norm: PathBuf = path.components().collect();
        write_file_atomic_0600(&norm, payload.as_bytes(), ".bloodgres-ready")?;
        Some(ReadyFileGuard(norm))
    } else {
        None
    };
    write_stdout(&payload)?;

    while !SHUTDOWN_REQUESTED.load(Ordering::Acquire) && !handle.server().engine().is_poisoned() {
        thread::sleep(Duration::from_millis(25));
    }

    // Remove `--ready-file` as soon as graceful shutdown starts so clients stop probing it.
    drop(ready_guard);

    match handle {
        ServeHandle::Memory(server) => {
            let poisoned = server.engine().is_poisoned();
            drop(server);
            if poisoned {
                return Err("engine poisoned after a Blood runtime trap".into());
            }
        }
        ServeHandle::Dir(shared) => {
            shared
                .close()
                .map_err(|e| format!("shutdown/checkpoint failed: {e}"))?;
        }
    }
    Ok(())
}

fn parse_name(flag: &str, val: OsString) -> Result<String, Box<dyn std::error::Error>> {
    let name = val
        .into_string()
        .map_err(|_| format!("{flag} name must be valid UTF-8"))?;
    if name.is_empty() || name.contains('\0') {
        return Err(format!("{flag} name must be non-empty and must not contain NUL").into());
    }
    Ok(name)
}

/// Reject an `--extension` the engine does not have before any data directory or port is opened.
/// The engine itself is asked, on a throwaway database.
fn check_extensions(extensions: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if extensions.is_empty() {
        return Ok(());
    }
    let engine = Engine::in_memory()?;
    let mut session = LocalSession::connect(&engine, "postgres", "postgres")?;
    for ext in extensions {
        let create = format!("CREATE EXTENSION IF NOT EXISTS {}", quote_ident(ext));
        run_setup(&mut session, &create, &format!("--extension {ext}"), None)?;
    }
    Ok(())
}

/// Create the `--user` role, then grant it `public` and install the `--extension`s in each
/// target database. Runs as `postgres` in process, before readiness is published.
fn provision(
    engine: &Engine,
    user: &str,
    password: Option<&str>,
    dbs: &[String],
    extensions: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let role = (user != "postgres").then(|| quote_ident(user));
    if role.is_none() && extensions.is_empty() {
        return Ok(());
    }

    if let Some(role) = &role {
        let mut session = LocalSession::connect(engine, "postgres", "postgres")?;
        let create =
            format!("CREATE ROLE {role} LOGIN CREATEDB NOSUPERUSER NOCREATEROLE NOBYPASSRLS");
        run_setup(&mut session, &create, "CREATE ROLE", Some("42710"))?;
        // Set on every start: the token changes between restarts.
        if let Some(password) = password {
            let alter = format!(
                "ALTER ROLE {role} WITH PASSWORD {}",
                quote_sql_literal(password)
            );
            run_setup(&mut session, &alter, "ALTER ROLE ... PASSWORD", None)?;
        }
    }

    let mut targets: Vec<&str> = dbs.iter().map(String::as_str).collect();
    if role.is_some() || targets.is_empty() {
        targets.push("postgres");
    }
    if !extensions.is_empty() {
        let mut session = LocalSession::connect(engine, "postgres", "postgres")?;
        run_setup(
            &mut session,
            "CREATE DATABASE \"template1\"",
            "CREATE DATABASE template1",
            Some("42P04"),
        )?;
        targets.push("template1");
    }
    let mut seen = HashSet::new();
    targets.retain(|db| seen.insert(*db));

    for db in targets {
        let mut session = LocalSession::connect(engine, "postgres", db)?;
        if let Some(role) = &role {
            let grant = format!("GRANT USAGE, CREATE ON SCHEMA public TO {role}");
            run_setup(&mut session, &grant, "GRANT ON SCHEMA public", None)?;
            if dbs.iter().any(|d| d == db) {
                let own = format!("ALTER SCHEMA public OWNER TO {role}");
                run_setup(&mut session, &own, "ALTER SCHEMA public OWNER", None)?;
            }
        }
        for ext in extensions {
            let create = format!("CREATE EXTENSION IF NOT EXISTS {}", quote_ident(ext));
            let label = format!("CREATE EXTENSION {ext} in database {db}");
            run_setup(&mut session, &create, &label, Some("42710"))?;
        }
    }
    Ok(())
}

/// Run one setup statement. Errors name `label`, never the SQL, which may hold a password.
fn run_setup(
    session: &mut LocalSession,
    sql: &str,
    label: &str,
    ignore: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let reply = exchange_pg_message(&mut session.session, &pg_simple_query(sql))?;
    match find_pg_error(&reply)? {
        Some((code, msg)) if ignore != Some(code.as_str()) => {
            Err(format!("serve: {label} failed ({code}): {msg}").into())
        }
        _ => Ok(()),
    }
}

/// Pre-create databases via an in-process PG v3.0 session (zero sockets, zero Tokio).
fn precreate_databases(engine: &Engine, dbs: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut seen = HashSet::new();
    let targets: Vec<&str> = dbs
        .iter()
        .map(String::as_str)
        .filter(|&name| name != "postgres" && seen.insert(name))
        .collect();
    if targets.is_empty() {
        return Ok(());
    }

    let mut session = engine.open_session()?;
    let startup = pg_startup_message("postgres", "postgres");
    let startup_reply = exchange_pg_message(&mut session, &startup)?;
    if let Some((code, msg)) = find_pg_error(&startup_reply)? {
        return Err(format!("startup failed ({code}): {msg}").into());
    }

    for db in targets {
        let sql = format!("CREATE DATABASE {}", quote_ident(db));
        let query = pg_simple_query(&sql);
        let reply = exchange_pg_message(&mut session, &query)?;
        if let Some((code, msg)) = find_pg_error(&reply)?
            && code != "42P04"
        {
            return Err(format!("CREATE DATABASE {db} failed ({code}): {msg}").into());
        }
    }
    Ok(())
}

fn pg_startup_message(user: &str, database: &str) -> Vec<u8> {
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

fn pg_simple_query(sql: &str) -> Vec<u8> {
    let len = (sql.len() + 1 + 4) as u32;
    let mut frame = Vec::with_capacity(1 + len as usize);
    frame.push(b'Q');
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(sql.as_bytes());
    frame.push(0);
    frame
}

/// Extended-query sequence (`Parse ""` + `Bind ""` + `Execute ""` + `Sync`) with zero parameters,
/// used for single statements containing inner semicolons inside parentheses (e.g. multi-action
/// `CREATE RULE ... DO (stmt1; stmt2)`).
fn pg_extended_query(sql: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(sql.len() + 48);
    // Parse: 'P' len ""\0 sql\0 num_params(i16=0)
    let p_len = (4 + 1 + sql.len() + 1 + 2) as u32;
    out.push(b'P');
    out.extend_from_slice(&p_len.to_be_bytes());
    out.push(0);
    out.extend_from_slice(sql.as_bytes());
    out.push(0);
    out.extend_from_slice(&0u16.to_be_bytes());
    // Bind: 'B' len ""\0 ""\0 0 0 0
    out.push(b'B');
    out.extend_from_slice(&12u32.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
    // Execute: 'E' len ""\0 max_rows(i32=0)
    out.push(b'E');
    out.extend_from_slice(&9u32.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0]);
    // Sync: 'S' len=4
    out.push(b'S');
    out.extend_from_slice(&4u32.to_be_bytes());
    out
}

fn exchange_pg_message(
    session: &mut Session,
    message: &[u8],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut input = message;
    let mut scratch = vec![0u8; 8192];
    let mut reply = Vec::new();
    loop {
        match session.feed(input, &mut scratch)? {
            FeedStatus::Ok(written) => {
                input = &[];
                if written == 0 {
                    return Err(
                        "local PostgreSQL session returned empty response before ReadyForQuery"
                            .into(),
                    );
                }
                reply.extend_from_slice(&scratch[..written]);
                if has_ready_for_query(&reply)? {
                    return Ok(reply);
                }
            }
            FeedStatus::NeedMore => {
                return Err("unexpected incomplete PostgreSQL frame in local session".into());
            }
            FeedStatus::WouldBlock => {
                input = &[];
                thread::sleep(Duration::from_millis(1));
            }
            FeedStatus::Terminated => {
                return Err("local PostgreSQL session terminated unexpectedly".into());
            }
        }
    }
}

fn has_ready_for_query(bytes: &[u8]) -> Result<bool, Box<dyn std::error::Error>> {
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes(bytes[pos + 1..pos + 5].try_into().unwrap()) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return Err("malformed PostgreSQL backend frame".into());
        }
        if tag == b'Z' {
            return Ok(true);
        }
        pos += 1 + len;
    }
    Ok(false)
}

fn find_pg_error(bytes: &[u8]) -> Result<Option<(String, String)>, Box<dyn std::error::Error>> {
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes(bytes[pos + 1..pos + 5].try_into().unwrap()) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return Err("malformed PostgreSQL backend frame".into());
        }
        if tag == b'E' {
            let body = &bytes[pos + 5..pos + 1 + len];
            let mut code = String::new();
            let mut msg = String::new();
            let mut i = 0usize;
            while i < body.len() && body[i] != 0 {
                let field_tag = body[i];
                i += 1;
                let end = body[i..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| i + p)
                    .unwrap_or(body.len());
                let val = String::from_utf8_lossy(&body[i..end]);
                match field_tag {
                    b'C' => code = val.into_owned(),
                    b'M' => msg = val.into_owned(),
                    _ => {}
                }
                i = (end + 1).min(body.len());
            }
            return Ok(Some((code, msg)));
        }
        pos += 1 + len;
    }
    Ok(None)
}

// --- `bloodgres snapshot` ---

fn cmd_snapshot(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let mut dir: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        if let Some(val) = take_opt_os(&arg, "--dir", &mut args)? {
            dir = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--out", &mut args)? {
            out = Some(PathBuf::from(val));
        } else if arg == "-h" || arg == "--help" {
            write_stdout("Usage: bloodgres snapshot --dir PATH --out FILE\n")?;
            return Ok(());
        } else {
            return Err(format!("snapshot: unknown argument: {}", arg.to_string_lossy()).into());
        }
    }

    let dir = dir.ok_or("snapshot: --dir PATH is required")?;
    let out = out.ok_or("snapshot: --out FILE is required")?;
    let norm_dir: PathBuf = dir.components().collect();

    // Open `db.bg`, `wal.bg`, `toast.bg`, and `pages.bg` read-only (`O_NOFOLLOW | O_NONBLOCK`)
    // and copy them into a private `0700` scratch directory so `--dir`'s database files are never
    // mutated, truncated, or checkpointed (keeping any un-locked `Server::open` write generation
    // intact).
    let (scratch, _owner_lock) = open_readonly_scratch(&norm_dir, "snapshot")?;

    let engine = Engine::open_dir(scratch.path())?;
    let image = engine.dump_image()?;
    drop(engine);
    drop(scratch);

    write_file_atomic_0600(&out, &image, ".bloodgres-snap")?;
    write_stdout(&format!(
        "Snapshot written: {} ({} bytes)\n",
        out.display(),
        image.len()
    ))?;
    Ok(())
}

// --- `bloodgres dump` ---

#[derive(Clone, Copy, PartialEq, Eq)]
enum DumpMode {
    Full,
    SchemaOnly,
    DataOnly,
}

fn cmd_dump(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let mut dir: Option<PathBuf> = None;
    let mut db_name = String::from("postgres");
    let mut schema_only = false;
    let mut data_only = false;
    let mut out: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        if let Some(val) = take_opt_os(&arg, "--dir", &mut args)? {
            dir = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--db", &mut args)? {
            let name = val
                .into_string()
                .map_err(|_| "dump: --db name must be valid UTF-8")?;
            if name.is_empty() || name.contains('\0') {
                return Err("dump: --db name must be non-empty and must not contain NUL".into());
            }
            db_name = name;
        } else if arg == "--schema-only" {
            schema_only = true;
        } else if arg == "--data-only" {
            data_only = true;
        } else if let Some(val) = take_opt_os(&arg, "--out", &mut args)? {
            out = Some(PathBuf::from(val));
        } else if arg == "-h" || arg == "--help" {
            write_stdout(
                "Usage: bloodgres dump --dir PATH [--db NAME] [--schema-only | --data-only] [--out FILE]\n",
            )?;
            return Ok(());
        } else {
            return Err(format!("dump: unknown argument: {}", arg.to_string_lossy()).into());
        }
    }

    if schema_only && data_only {
        return Err("dump: --schema-only and --data-only cannot be used together".into());
    }
    let mode = if schema_only {
        DumpMode::SchemaOnly
    } else if data_only {
        DumpMode::DataOnly
    } else {
        DumpMode::Full
    };

    let dir = dir.ok_or("dump: --dir PATH is required")?;
    let norm_dir: PathBuf = dir.components().collect();

    // Pre-validate `--out` before doing any database work so symlink/dir outputs fail immediately.
    if let Some(out_path) = &out {
        let norm_out: PathBuf = out_path.components().collect();
        if let Ok(meta) = fs::symlink_metadata(&norm_out) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "dump: output path {} must not be a symlink",
                    norm_out.display()
                )
                .into());
            }
            if meta.is_dir() {
                return Err(format!(
                    "dump: output path {} is a directory",
                    norm_out.display()
                )
                .into());
            }
        }
    }

    let (scratch, _owner_lock) = open_readonly_scratch(&norm_dir, "dump")?;
    let engine = Engine::open_dir(scratch.path())?;
    let sql = dump_database_sql(&engine, &db_name, mode)?;
    drop(engine);
    drop(scratch);

    if let Some(out_path) = &out {
        write_file_atomic_0600(out_path, sql.as_bytes(), ".bloodgres-dump")?;
    } else {
        write_stdout(&sql)?;
    }
    Ok(())
}

/// Safely validate `norm_dir`, acquire `owner.lock`, and copy `db.bg`, `wal.bg`, `toast.bg`, and
/// `pages.bg` into a private `0700` scratch directory without mutating `--dir`.
fn open_readonly_scratch(
    norm_dir: &Path,
    cmd_name: &str,
) -> Result<(TempDirGuard, File), Box<dyn std::error::Error>> {
    let meta = fs::symlink_metadata(norm_dir)
        .map_err(|e| format!("{cmd_name}: cannot access {}: {e}", norm_dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{cmd_name}: database directory {} must not be a symlink",
            norm_dir.display()
        )
        .into());
    }
    if !meta.is_dir() {
        return Err(format!(
            "{cmd_name}: {} is not a directory",
            norm_dir.display()
        )
        .into());
    }

    let db_path = norm_dir.join("db.bg");
    let wal_path = norm_dir.join("wal.bg");
    let toast_path = norm_dir.join("toast.bg");
    let pages_path = norm_dir.join("pages.bg");
    let lock_path = norm_dir.join("owner.lock");

    // Verify `db.bg` or `wal.bg` is present BEFORE creating `owner.lock` so probing an empty or
    // non-database directory leaves zero files behind.
    let lock_exists = match fs::symlink_metadata(&lock_path) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if !lock_exists && !path_exists_nofollow(&db_path)? && !path_exists_nofollow(&wal_path)? {
        return Err(format!(
            "{cmd_name}: {} is not a Bloodgres database directory (neither db.bg nor wal.bg exists)",
            norm_dir.display()
        )
        .into());
    }

    let owner_lock = open_and_lock_owner_lock(norm_dir)?;

    let mut db_file = open_optional_regular_file(&db_path)?;
    let mut wal_file = open_optional_regular_file(&wal_path)?;
    let mut toast_file = open_optional_regular_file(&toast_path)?;
    let mut pages_file = open_optional_regular_file(&pages_path)?;
    if db_file.is_none() && wal_file.is_none() {
        return Err(format!(
            "{cmd_name}: {} is not a Bloodgres database directory (neither db.bg nor wal.bg exists)",
            norm_dir.display()
        )
        .into());
    }

    let scratch = TempDirGuard::create(".bloodgres-ro-work")?;
    for (src_opt, name) in [
        (&mut db_file, "db.bg"),
        (&mut wal_file, "wal.bg"),
        (&mut toast_file, "toast.bg"),
        (&mut pages_file, "pages.bg"),
    ] {
        if let Some(src) = src_opt.as_mut() {
            copy_to_private_file(src, &scratch.path().join(name))?;
        }
    }
    Ok((scratch, owner_lock))
}

// --- `bloodgres restore` ---

fn cmd_restore(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let mut input: Option<PathBuf> = None;
    let mut sql_input: Option<PathBuf> = None;
    let mut db_name: Option<String> = None;
    let mut dir: Option<PathBuf> = None;
    let mut wal_archive: Option<PathBuf> = None;
    let mut pitr_xid: Option<u64> = None;
    let mut pitr_time: Option<i64> = None;
    let mut exclusive = false;
    let mut force = false;

    while let Some(arg) = args.next() {
        if let Some(val) = take_opt_os(&arg, "--in", &mut args)? {
            input = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--sql", &mut args)? {
            sql_input = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--db", &mut args)? {
            let name = val
                .into_string()
                .map_err(|_| "restore: --db name must be valid UTF-8")?;
            if name.is_empty() || name.contains('\0') {
                return Err(
                    "restore: --db name must be non-empty and must not contain NUL".into(),
                );
            }
            db_name = Some(name);
        } else if let Some(val) = take_opt_os(&arg, "--dir", &mut args)? {
            dir = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--wal-archive", &mut args)? {
            wal_archive = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt_os(&arg, "--pitr-xid", &mut args)? {
            let raw = val
                .into_string()
                .map_err(|_| "restore: --pitr-xid value must be valid UTF-8")?;
            let xid: u64 = raw
                .parse()
                .map_err(|_| format!("restore: invalid --pitr-xid '{raw}' (expected positive integer)"))?;
            if xid == 0 || i64::try_from(xid).is_err() {
                return Err(format!("restore: --pitr-xid '{raw}' out of valid range").into());
            }
            pitr_xid = Some(xid);
        } else if let Some(val) = take_opt_os(&arg, "--pitr-time", &mut args)? {
            let raw = val
                .into_string()
                .map_err(|_| "restore: --pitr-time value must be valid UTF-8")?;
            let pg_us = parse_rfc3339_to_pg_micros(&raw)
                .map_err(|e| format!("restore: invalid --pitr-time '{raw}': {e}"))?;
            pitr_time = Some(pg_us);
        } else if arg == "--exclusive" {
            exclusive = true;
        } else if arg == "--force" {
            force = true;
        } else if arg == "-h" || arg == "--help" {
            write_stdout(
                "Usage:\n\
                 \x20 bloodgres restore --in FILE --dir PATH [--wal-archive DIR]\n\
                 \x20                   [--pitr-xid N | --pitr-time RFC3339] [--exclusive] [--force]\n\
                 \x20 bloodgres restore --sql FILE --dir PATH [--db NAME] [--force]\n",
            )?;
            return Ok(());
        } else {
            return Err(format!("restore: unknown argument: {}", arg.to_string_lossy()).into());
        }
    }

    if input.is_some() && sql_input.is_some() {
        return Err("restore: --in and --sql cannot be used together".into());
    }
    if pitr_xid.is_some() && pitr_time.is_some() {
        return Err("restore: --pitr-xid and --pitr-time are mutually exclusive".into());
    }
    if wal_archive.is_none() && (pitr_xid.is_some() || pitr_time.is_some() || exclusive) {
        return Err(
            "restore: --pitr-xid, --pitr-time, and --exclusive require --wal-archive DIR".into(),
        );
    }
    if exclusive && pitr_xid.is_none() && pitr_time.is_none() {
        return Err("restore: --exclusive requires --pitr-xid or --pitr-time".into());
    }
    if wal_archive
        .as_ref()
        .is_some_and(|p| p.as_os_str().is_empty())
    {
        return Err("restore: --wal-archive DIR must not be empty".into());
    }
    if wal_archive.is_some() && sql_input.is_some() {
        return Err("restore: --wal-archive requires --in FILE (incompatible with --sql)".into());
    }

    let dir = dir.ok_or("restore: --dir PATH is required")?;

    if let Some(sql_path) = sql_input {
        let target_db = db_name.unwrap_or_else(|| String::from("postgres"));
        return restore_sql_to_dir(&sql_path, &dir, &target_db, force);
    }

    if db_name.is_some() {
        return Err("restore: --db can only be used with --sql".into());
    }
    let input = input.ok_or("restore: either --in FILE or --sql FILE is required")?;

    if let Some(archive_dir) = wal_archive {
        let target = if let Some(xid) = pitr_xid {
            PitrTarget::Xid(xid)
        } else if let Some(ts) = pitr_time {
            PitrTarget::TimestampUs(ts)
        } else {
            PitrTarget::Latest
        };
        return restore_pitr_atomic(&input, &archive_dir, &dir, target, !exclusive, force);
    }

    let image = read_image_file(&input)?;
    if force {
        Engine::restore_image_to_dir_force(&image, &dir)?;
    } else {
        Engine::restore_image_to_dir(&image, &dir)?;
    }

    let (version, next_xid) = parse_image_header(&image);
    write_stdout(&format!(
        "Restored {} bytes from {} to {} (format v{}, next_xid={}, CRC32C and schema verified)\n",
        image.len(),
        input.display(),
        dir.join("db.bg").display(),
        version,
        next_xid
    ))?;
    Ok(())
}

/// Restore a base image + WAL archive into an isolated staging directory, swapping into `dir`
/// ONLY after complete PITR validation and replay succeed so `--force` never destroys an existing
/// database on failure and failed restores leave zero files or directories behind.
fn restore_pitr_atomic(
    input: &Path,
    archive_dir: &Path,
    dir: &Path,
    target: PitrTarget,
    inclusive: bool,
    force: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if archive_dir.as_os_str().is_empty() {
        return Err("restore: --wal-archive DIR must not be empty".into());
    }
    let norm_dir: PathBuf = dir.components().collect();
    if norm_dir.as_os_str().is_empty() {
        return Err("restore: --dir PATH must not be empty".into());
    }

    // L1: Validate destination & existing `owner.lock` BEFORE creating any `owner.lock` or parent
    // directories so rejecting an unrelated non-empty directory leaves zero trace.
    let mut existed = false;
    let mut owner_lock: Option<File> = None;
    match fs::symlink_metadata(&norm_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "restore: destination directory {} must not be a symlink",
                    norm_dir.display()
                )
                .into());
            }
            if !meta.is_dir() {
                return Err(format!(
                    "restore: destination {} is not a directory",
                    norm_dir.display()
                )
                .into());
            }
            if path_exists_nofollow(&norm_dir.join("owner.lock"))? {
                owner_lock = Some(open_and_lock_owner_lock(&norm_dir)?);
            }
            if !force && dir_has_user_entries(&norm_dir)? {
                return Err(format!(
                    "restore: destination directory {} is not empty (pass --force to overwrite)",
                    norm_dir.display()
                )
                .into());
            }
            if owner_lock.is_none() {
                owner_lock = Some(open_and_lock_owner_lock(&norm_dir)?);
            }
            existed = true;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    let base_image = read_image_file(input)?;
    let parent = norm_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    // L1: Only stage inside `parent` when `parent` already exists; otherwise stage in temp_dir
    // first so a failed PITR never creates `parent` on disk!
    let parent_existed = parent.is_dir();
    let stage = if parent_existed {
        TempDirGuard::create_in(parent, ".bloodgres-pitr-stage")?
    } else {
        TempDirGuard::create(".bloodgres-pitr-stage")?
    };

    let recovered_lsn = Engine::restore_pitr_to_dir(
        &base_image,
        archive_dir,
        stage.path(),
        target,
        inclusive,
    )?;

    if !existed {
        if !parent_existed {
            fs::create_dir_all(parent)?;
        }
        // Try direct atomic rename first; if `stage` lived on a different filesystem (`EXDEV`),
        // copy into a sibling temp dir inside `parent` and atomically rename that into `norm_dir`.
        if fs::rename(stage.path(), &norm_dir).is_err() {
            let sibling = TempDirGuard::create_in(parent, ".bloodgres-pitr-install")?;
            copy_pitr_files(stage.path(), sibling.path())?;
            fs::rename(sibling.path(), &norm_dir)?;
        }
        #[cfg(unix)]
        {
            let _ = File::open(parent).and_then(|d| d.sync_all());
        }
    } else {
        swap_pitr_dir_contents(stage.path(), &norm_dir)?;
    }
    drop(owner_lock);

    write_stdout(&format!(
        "PITR restored {} + WAL archive {} to {} (recovered LSN {:X}/{:X})\n",
        input.display(),
        archive_dir.display(),
        norm_dir.display(),
        recovered_lsn >> 32,
        recovered_lsn & 0xFFFF_FFFF
    ))?;
    Ok(())
}

fn copy_pitr_files(src_dir: &Path, dst_dir: &Path) -> io::Result<()> {
    const DB_FILES: [&str; 4] = ["db.bg", "wal.bg", "toast.bg", "pages.bg"];
    for name in DB_FILES {
        let src = src_dir.join(name);
        if path_exists_nofollow(&src)? {
            let mut f = File::open(&src)?;
            let dst = dst_dir.join(name);
            copy_to_private_file(&mut f, &dst)?;
            File::open(&dst)?.sync_all()?;
        }
    }
    Ok(())
}

fn unique_pitr_backup_path(dest_dir: &Path, file_name: &str) -> io::Result<PathBuf> {
    let pid = std::process::id();
    for attempt in 0..32u32 {
        let candidate = dest_dir.join(format!(
            ".pitr-bak-{pid}-{}-{file_name}",
            random_hex(16, attempt)?
        ));
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique PITR backup path",
    ))
}

/// Swap all restored database files from `stage_dir` into an existing (locked) `dest_dir` with
/// rollback if any rename fails before commit.
fn swap_pitr_dir_contents(stage_dir: &Path, dest_dir: &Path) -> io::Result<()> {
    const DB_FILES: [&str; 4] = ["db.bg", "wal.bg", "toast.bg", "pages.bg"];
    const STALE_TMP_FILES: [&str; 4] = ["db.bg.tmp", "wal.bg.tmp", "toast.bg.tmp", "pages.bg.tmp"];

    // M4: Pre-validate that none of `DB_FILES` or `STALE_TMP_FILES` are directories BEFORE
    // renaming or modifying anything in `dest_dir`!
    for name in DB_FILES.into_iter().chain(STALE_TMP_FILES) {
        let path = dest_dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is a directory", path.display()),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut installed: Vec<PathBuf> = Vec::new();

    let result = (|| -> io::Result<()> {
        // 1. Move any existing DB files aside to unique non-colliding backup names.
        for name in DB_FILES {
            let dst = dest_dir.join(name);
            if path_exists_nofollow(&dst)? {
                let bak = unique_pitr_backup_path(dest_dir, name)?;
                fs::rename(&dst, &bak)?;
                backups.push((bak, dst));
            }
        }
        // 2. Rename all newly restored files from sibling `stage_dir` into `dest_dir`.
        for name in DB_FILES {
            let src = stage_dir.join(name);
            if path_exists_nofollow(&src)? {
                let dst = dest_dir.join(name);
                fs::rename(&src, &dst)?;
                installed.push(dst);
            }
        }
        #[cfg(unix)]
        {
            File::open(dest_dir)?.sync_all()?;
        }
        Ok(())
    })();

    if let Err(err) = result {
        for dst in installed {
            let _ = fs::remove_file(dst);
        }
        for (bak, orig) in backups {
            let _ = fs::rename(bak, orig);
        }
        #[cfg(unix)]
        {
            let _ = File::open(dest_dir).and_then(|d| d.sync_all());
        }
        return Err(err);
    }

    // 3. Remove backups and stale temp files only after the new DB files are synced in place.
    for (bak, _) in backups {
        let _ = fs::remove_file(bak);
    }
    for stale in STALE_TMP_FILES {
        let _ = fs::remove_file(dest_dir.join(stale));
    }
    #[cfg(unix)]
    {
        File::open(dest_dir)?.sync_all()?;
    }
    Ok(())
}

/// Strictly parse an RFC-3339 timestamp (`YYYY-MM-DD[T|t| ]HH:MM:SS[.frac](Z|z|+HH:MM|-HH:MM)`)
/// into PostgreSQL epoch microseconds (microseconds since `2000-01-01T00:00:00Z`).
fn parse_rfc3339_to_pg_micros(s: &str) -> Result<i64, String> {
    if !s.is_ascii() {
        return Err("timestamp must be ASCII".to_owned());
    }
    let b = s.as_bytes();
    // Minimum length: "YYYY-MM-DDTHH:MM:SSZ" = 20 bytes
    if b.len() < 20 {
        return Err("timestamp too short (expected YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM))".to_owned());
    }
    if b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return Err("malformed date/time delimiters".to_owned());
    }

    let year = parse_fixed_digits(&b[0..4])? as i64;
    let month = parse_fixed_digits(&b[5..7])?;
    let day = parse_fixed_digits(&b[8..10])?;
    let hour = parse_fixed_digits(&b[11..13])?;
    let minute = parse_fixed_digits(&b[14..16])?;
    let second = parse_fixed_digits(&b[17..19])?;

    if !(1..=12).contains(&month) {
        return Err(format!("month {month} out of range 1..=12"));
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return Err(format!("day {day} out of range 1..={max_day} for {year:04}-{month:02}"));
    }
    if hour > 23 {
        return Err(format!("hour {hour} out of range 0..=23"));
    }
    if minute > 59 {
        return Err(format!("minute {minute} out of range 0..=59"));
    }
    if second > 59 {
        return Err(format!("second {second} out of range 0..=59"));
    }

    let mut pos = 19usize;
    let mut frac_us: i64 = 0;
    if pos < b.len() && b[pos] == b'.' {
        pos += 1;
        let frac_start = pos;
        let mut scale: i64 = 100_000;
        while pos < b.len() && b[pos].is_ascii_digit() {
            let d = (b[pos] - b'0') as i64;
            if scale > 0 {
                frac_us += d * scale;
                scale /= 10;
            }
            pos += 1;
        }
        if pos == frac_start {
            return Err("empty fractional seconds after '.'".to_owned());
        }
    }

    if pos >= b.len() {
        return Err("missing timezone offset (expected Z, +HH:MM, or -HH:MM)".to_owned());
    }

    let tz_offset_secs: i64 = match b[pos] {
        b'Z' | b'z' => {
            if pos + 1 != b.len() {
                return Err("unexpected trailing characters after 'Z'".to_owned());
            }
            0
        }
        sign @ (b'+' | b'-') => {
            if pos + 6 != b.len() || b[pos + 3] != b':' {
                return Err("timezone offset must be +HH:MM or -HH:MM".to_owned());
            }
            let tz_hh = parse_fixed_digits(&b[pos + 1..pos + 3])?;
            let tz_mm = parse_fixed_digits(&b[pos + 4..pos + 6])?;
            if tz_hh > 23 {
                return Err(format!("timezone offset hour {tz_hh} out of range 0..=23"));
            }
            if tz_mm > 59 {
                return Err(format!("timezone offset minute {tz_mm} out of range 0..=59"));
            }
            let mag = i64::from(tz_hh) * 3600 + i64::from(tz_mm) * 60;
            if sign == b'+' { mag } else { -mag }
        }
        _ => {
            return Err("invalid timezone indicator (expected Z, +HH:MM, or -HH:MM)".to_owned());
        }
    };

    // Days since 1970-01-01 (Howard Hinnant's civil calendar formula), then convert to PG epoch.
    let unix_days = days_from_civil(year, month, day);
    let pg_days = unix_days
        .checked_sub(10_957) // 2000-01-01 is 10,957 days after 1970-01-01
        .ok_or_else(|| "timestamp date overflow".to_owned())?;
    let local_secs = pg_days
        .checked_mul(86_400)
        .and_then(|s| s.checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)))
        .ok_or_else(|| "timestamp seconds overflow".to_owned())?;
    let utc_pg_secs = local_secs
        .checked_sub(tz_offset_secs)
        .ok_or_else(|| "timestamp timezone adjustment overflow".to_owned())?;
    utc_pg_secs
        .checked_mul(1_000_000)
        .and_then(|us| us.checked_add(frac_us))
        .ok_or_else(|| "timestamp microsecond overflow".to_owned())
}

fn parse_fixed_digits(bytes: &[u8]) -> Result<u32, String> {
    let mut v: u32 = 0;
    for &c in bytes {
        if !c.is_ascii_digit() {
            return Err("non-digit in numeric timestamp field".to_owned());
        }
        v = v * 10 + u32::from(c - b'0');
    }
    Ok(v)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Execute a plain SQL dump file inside an isolated staging engine, then atomically write the
/// verified image to `dir` so any SQL error leaves zero partial files in `dir`.
fn restore_sql_to_dir(
    sql_path: &Path,
    dir: &Path,
    db_name: &str,
    force: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let raw = read_image_file(sql_path)?;
    let sql_text = String::from_utf8(raw)
        .map_err(|e| format!("restore: {} is not valid UTF-8: {e}", sql_path.display()))?;

    // Pre-validate destination directory without creating it so SQL errors leave zero trace.
    let norm_dir: PathBuf = dir.components().collect();
    match fs::symlink_metadata(&norm_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "restore: destination directory {} must not be a symlink",
                    norm_dir.display()
                )
                .into());
            }
            if !meta.is_dir() {
                return Err(format!(
                    "restore: destination {} is not a directory",
                    norm_dir.display()
                )
                .into());
            }
            if norm_dir.join("owner.lock").exists() {
                let _lock = open_and_lock_owner_lock(&norm_dir)?;
            }
            if !force && dir_has_user_entries(&norm_dir)? {
                return Err(format!(
                    "restore: destination directory {} is not empty (pass --force to overwrite)",
                    norm_dir.display()
                )
                .into());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    let scratch = TempDirGuard::create(".bloodgres-sql-restore")?;
    let engine = Engine::open_dir(scratch.path())?;
    if db_name != "postgres" {
        precreate_databases(&engine, &[db_name.to_owned()])?;
    }

    let mut session = LocalSession::connect(&engine, "postgres", db_name)?;
    let stmt_count = exec_sql_script(&mut session, &sql_text)?;
    drop(session);

    let image = engine.dump_image()?;
    drop(engine);
    drop(scratch);

    if force {
        Engine::restore_image_to_dir_force(&image, &norm_dir)?;
        // Remove any stale Phase 12 sidecars since `dump_image()` is self-contained.
        for sidecar in ["toast.bg", "pages.bg", "toast.bg.tmp", "pages.bg.tmp"] {
            match fs::remove_file(norm_dir.join(sidecar)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    } else {
        Engine::restore_image_to_dir(&image, &norm_dir)?;
    }

    write_stdout(&format!(
        "Restored SQL from {} to {} (database={}, {} statements, {} bytes)\n",
        sql_path.display(),
        norm_dir.join("db.bg").display(),
        db_name,
        stmt_count,
        image.len()
    ))?;
    Ok(())
}

fn dir_has_user_entries(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "owner.lock" {
            continue;
        }
        if name.to_str().is_some_and(|s| s.starts_with(".bg-restore-")) {
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

// --- `bloodgres verify` ---

fn cmd_verify(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let mut file: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        if arg == "-h" || arg == "--help" {
            write_stdout("Usage: bloodgres verify FILE\n")?;
            return Ok(());
        } else if let Some(val) = take_opt_os(&arg, "--in", &mut args)? {
            if file.is_some() {
                return Err("verify: multiple input files specified".into());
            }
            file = Some(PathBuf::from(val));
        } else if starts_with_dash(&arg) {
            return Err(format!("verify: unknown argument: {}", arg.to_string_lossy()).into());
        } else if file.is_some() {
            return Err(format!("verify: unexpected argument: {}", arg.to_string_lossy()).into());
        } else {
            file = Some(PathBuf::from(arg));
        }
    }

    let file = file.ok_or("verify: FILE argument is required")?;
    let image = read_image_file(&file)?;
    let engine = Engine::from_image(&image)
        .map_err(|e| format!("verification failed for {}: {e}", file.display()))?;
    drop(engine);

    let (version, next_xid) = parse_image_header(&image);
    write_stdout(&format!(
        "OK: {} ({} bytes, format v{}, next_xid={})\n",
        file.display(),
        image.len(),
        version,
        next_xid
    ))?;
    Ok(())
}

// --- Helpers ---

fn take_opt_os(
    arg: &OsStr,
    flag: &str,
    rest: &mut impl Iterator<Item = OsString>,
) -> Result<Option<OsString>, Box<dyn std::error::Error>> {
    if arg == flag {
        let val = rest
            .next()
            .ok_or_else(|| format!("{flag} requires a value"))?;
        return Ok(Some(val));
    }
    if let Some(val) = strip_flag_eq(arg, flag) {
        return Ok(Some(val));
    }
    Ok(None)
}

fn strip_flag_eq(arg: &OsStr, flag: &str) -> Option<OsString> {
    #[cfg(unix)]
    {
        let bytes = arg.as_bytes();
        let flag_bytes = flag.as_bytes();
        if bytes.len() > flag_bytes.len()
            && bytes.starts_with(flag_bytes)
            && bytes[flag_bytes.len()] == b'='
        {
            return Some(OsStr::from_bytes(&bytes[flag_bytes.len() + 1..]).to_os_string());
        }
        None
    }
    #[cfg(not(unix))]
    {
        arg.to_str()
            .and_then(|s| s.strip_prefix(flag))
            .and_then(|s| s.strip_prefix('='))
            .map(OsString::from)
    }
}

fn starts_with_dash(arg: &OsStr) -> bool {
    #[cfg(unix)]
    {
        arg.as_bytes().starts_with(b"-")
    }
    #[cfg(not(unix))]
    {
        arg.to_str().is_some_and(|s| s.starts_with('-'))
    }
}

fn path_exists_nofollow(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn open_optional_regular_file(path: &Path) -> io::Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(_) => {}
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    Ok(Some(file))
}

fn copy_to_private_file(src: &mut File, dst: &Path) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut out = opts.open(dst)?;
    io::copy(src, &mut out)?;
    out.flush()?;
    Ok(())
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(prefix: &str) -> io::Result<Self> {
        Self::create_in(&env::temp_dir(), prefix)
    }

    fn create_in(base: &Path, prefix: &str) -> io::Result<Self> {
        let pid = std::process::id();
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        for attempt in 0..32u32 {
            let dir = base.join(format!("{prefix}-{pid}-{}", random_hex(16, attempt)?));
            match builder.create(&dir) {
                Ok(()) => {
                    #[cfg(unix)]
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
                    return Ok(Self(dir));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate unique temporary scratch directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Extract `(version, next_xid)` from an already-validated `BGDB0001` snapshot image.
fn parse_image_header(image: &[u8]) -> (u32, u64) {
    if image.len() < 20 {
        return (0, 0);
    }
    let version = u32::from_le_bytes(image[8..12].try_into().unwrap());
    let next_xid = u64::from_le_bytes(image[12..20].try_into().unwrap());
    (version, next_xid)
}

/// Read a snapshot file safely (regular file only, non-blocking open on Unix so FIFOs cannot hang,
/// capped at [`MAX_IMAGE_BYTES`]).
fn read_image_file(path: &Path) -> io::Result<Vec<u8>> {
    // Reject FIFOs/directories before opening so open(2) cannot block indefinitely.
    let pre_meta = fs::metadata(path)?;
    if !pre_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(O_NONBLOCK);
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is {} bytes, exceeding the 256 MiB snapshot limit",
                path.display(),
                meta.len()
            ),
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_IMAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds the 256 MiB snapshot limit", path.display()),
        ));
    }
    Ok(buf)
}

/// Create/open and acquire an exclusive non-blocking lock on `dir/owner.lock`, preventing a
/// snapshot from racing an active `bloodgres::shared` owner, `serve`, or `restore`.
fn open_and_lock_owner_lock(dir: &Path) -> io::Result<File> {
    let lock_path = dir.join("owner.lock");
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", lock_path.display()),
            ));
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(O_NOFOLLOW | O_NONBLOCK);
    let file = options.open(&lock_path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", lock_path.display()),
        ));
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "{} is locked by a running Bloodgres server; stop the server or snapshot via its owner process",
                dir.display()
            ),
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn random_hex(bytes: usize, attempt: u32) -> io::Result<String> {
    let mut buf = vec![0u8; bytes];
    #[cfg(unix)]
    {
        let _ = attempt;
        File::open("/dev/urandom")?.read_exact(&mut buf)?;
    }
    #[cfg(not(unix))]
    {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, chunk) in buf.chunks_mut(8).enumerate() {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u32(std::process::id());
            hasher.write_u128(nanos);
            hasher.write_u32(attempt);
            hasher.write_usize(i);
            let word = hasher.finish().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
    let mut hex = String::with_capacity(bytes * 2);
    for byte in buf {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Atomically write `payload` to `path` via an unpredictable `0600` temp file in `path`'s parent
/// directory, fsyncing both file and parent directory. Refuses symlink or directory destinations.
fn write_file_atomic_0600(path: &Path, payload: &[u8], prefix: &str) -> io::Result<()> {
    let norm: PathBuf = path.components().collect();
    if let Ok(meta) = fs::symlink_metadata(&norm) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("output path {} must not be a symlink", norm.display()),
            ));
        }
        if meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("output path {} is a directory", norm.display()),
            ));
        }
    }

    let parent = norm
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let pid = std::process::id();
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);

    for attempt in 0..32u32 {
        let suffix = random_hex(16, attempt)?;
        let tmp = parent.join(format!("{prefix}-{pid}-{suffix}.tmp"));
        match opts.open(&tmp) {
            Ok(mut file) => {
                let result = (|| -> io::Result<()> {
                    file.write_all(payload)?;
                    file.sync_all()?;
                    drop(file);
                    fs::rename(&tmp, &norm)?;
                    #[cfg(unix)]
                    {
                        File::open(parent)?.sync_all()?;
                    }
                    Ok(())
                })();
                if result.is_err() {
                    let _ = fs::remove_file(&tmp);
                }
                return result;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temporary output file",
    ))
}

#[cfg(unix)]
fn install_signal_handlers() -> io::Result<()> {
    use std::ffi::c_int;

    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;
    const SIG_ERR: usize = usize::MAX;

    extern "C" fn on_signal(_sig: c_int) {
        // Atomic store is lock-free and async-signal-safe.
        SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    }

    unsafe extern "C" {
        fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
    }

    // SAFETY: `on_signal` only performs an atomic store and conforms to the C `sighandler_t` ABI.
    unsafe {
        if signal(SIGINT, on_signal) == SIG_ERR {
            return Err(io::Error::last_os_error());
        }
        if signal(SIGTERM, on_signal) == SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn install_signal_handlers() -> io::Result<()> {
    extern "system" fn on_ctrl(_ctrl_type: u32) -> i32 {
        SHUTDOWN_REQUESTED.store(true, Ordering::Release);
        1
    }

    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    // SAFETY: `on_ctrl` is a valid console control handler that only sets an atomic flag.
    let ok = unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn install_signal_handlers() -> io::Result<()> {
    Ok(())
}


// --- Pure-std In-Process PG v3.0 Session Client & SQL Script Runner ---

struct LocalSession {
    session: Session,
}

impl LocalSession {
    fn connect(
        engine: &Engine,
        user: &str,
        database: &str,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut session = engine.open_session()?;
        let startup = pg_startup_message(user, database);
        let reply = exchange_pg_message(&mut session, &startup)?;
        if let Some((code, msg)) = find_pg_error(&reply)? {
            return Err(format!("startup failed ({code}): {msg}").into());
        }
        Ok(Self { session })
    }

    fn query(
        &mut self,
        sql: &str,
    ) -> Result<Vec<Vec<Option<String>>>, Box<dyn std::error::Error>> {
        let frame = pg_simple_query(sql);
        let reply = exchange_pg_message(&mut self.session, &frame)?;
        if let Some((code, msg)) = find_pg_error(&reply)? {
            return Err(format!("SQL error ({code}): {msg} [query: {sql}]").into());
        }
        parse_data_rows(&reply)
    }

    fn copy_out(&mut self, sql: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let frame = pg_simple_query(sql);
        let reply = exchange_pg_message(&mut self.session, &frame)?;
        if let Some((code, msg)) = find_pg_error(&reply)? {
            return Err(format!("COPY TO error ({code}): {msg} [query: {sql}]").into());
        }
        parse_copy_out_data(&reply)
    }

    /// Execute a single simple-query statement. Returns `Ok(true)` if the backend entered
    /// `CopyInResponse ('G')` and is now waiting for `CopyData` + `CopyDone`, or `Ok(false)` if
    /// the statement completed cleanly (`ReadyForQuery ('Z')`).
    fn start_query_or_copy_in(
        &mut self,
        sql: &str,
        use_extended: bool,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let frame = if use_extended {
            pg_extended_query(sql)
        } else {
            pg_simple_query(sql)
        };
        let mut input: &[u8] = &frame;
        let mut scratch = vec![0u8; 8192];
        let mut reply = Vec::new();
        loop {
            match self.session.feed(input, &mut scratch)? {
                FeedStatus::Ok(written) => {
                    input = &[];
                    if written == 0 {
                        return Err(
                            "local PostgreSQL session returned empty response".into(),
                        );
                    }
                    reply.extend_from_slice(&scratch[..written]);
                    if has_ready_for_query(&reply)? {
                        if let Some((code, msg)) = find_pg_error(&reply)? {
                            return Err(format!("SQL error ({code}): {msg}").into());
                        }
                        return Ok(false);
                    }
                    if has_copy_in_response(&reply)? {
                        return Ok(true);
                    }
                }
                FeedStatus::NeedMore => {
                    return Err("unexpected incomplete PostgreSQL frame in local session".into());
                }
                FeedStatus::WouldBlock => {
                    input = &[];
                    thread::sleep(Duration::from_millis(1));
                }
                FeedStatus::Terminated => {
                    return Err("local PostgreSQL session terminated unexpectedly".into());
                }
            }
        }
    }

    fn send_copy_data(&mut self, data: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        if data.is_empty() {
            return Ok(());
        }
        let len = u32::try_from(data.len() + 4)
            .map_err(|_| "COPY chunk exceeds PG wire frame size")?;
        let mut frame = Vec::with_capacity(5 + data.len());
        frame.push(b'd');
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(data);

        let mut scratch = vec![0u8; 4096];
        match self.session.feed(&frame, &mut scratch)? {
            FeedStatus::NeedMore => Ok(()),
            FeedStatus::Ok(written) => {
                let slice = &scratch[..written];
                if let Some((code, msg)) = find_pg_error(slice)? {
                    return Err(format!("COPY data error ({code}): {msg}").into());
                }
                Ok(())
            }
            FeedStatus::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
                Ok(())
            }
            FeedStatus::Terminated => {
                Err("local PostgreSQL session terminated during COPY".into())
            }
        }
    }

    fn finish_copy_in(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let done = [b'c', 0, 0, 0, 4];
        let reply = exchange_pg_message(&mut self.session, &done)?;
        if let Some((code, msg)) = find_pg_error(&reply)? {
            return Err(format!("COPY FROM error ({code}): {msg}").into());
        }
        Ok(())
    }

    fn abort_copy_in(&mut self, reason: &str) {
        let len = (reason.len() + 1 + 4) as u32;
        let mut frame = Vec::with_capacity(1 + len as usize);
        frame.push(b'f');
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(reason.as_bytes());
        frame.push(0);
        let _ = exchange_pg_message(&mut self.session, &frame);
    }
}

fn has_copy_in_response(bytes: &[u8]) -> Result<bool, Box<dyn std::error::Error>> {
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes(bytes[pos + 1..pos + 5].try_into().unwrap()) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return Err("malformed PostgreSQL backend frame".into());
        }
        if tag == b'G' {
            return Ok(true);
        }
        pos += 1 + len;
    }
    Ok(false)
}

fn parse_data_rows(
    bytes: &[u8],
) -> Result<Vec<Vec<Option<String>>>, Box<dyn std::error::Error>> {
    let mut rows = Vec::new();
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes(bytes[pos + 1..pos + 5].try_into().unwrap()) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return Err("malformed PostgreSQL backend frame".into());
        }
        if tag == b'D' {
            let body = &bytes[pos + 5..pos + 1 + len];
            if body.len() < 2 {
                return Err("truncated DataRow frame".into());
            }
            let ncols = u16::from_be_bytes([body[0], body[1]]) as usize;
            let mut at = 2usize;
            let mut row = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                if at + 4 > body.len() {
                    return Err("truncated DataRow column length".into());
                }
                let clen = i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
                at += 4;
                if clen < 0 {
                    row.push(None);
                } else {
                    let ulen = clen as usize;
                    if at + ulen > body.len() {
                        return Err("truncated DataRow column payload".into());
                    }
                    let text = std::str::from_utf8(&body[at..at + ulen])
                        .map_err(|_| "non-UTF-8 DataRow cell")?
                        .to_owned();
                    row.push(Some(text));
                    at += ulen;
                }
            }
            rows.push(row);
        }
        pos += 1 + len;
    }
    Ok(rows)
}

fn parse_copy_out_data(bytes: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes(bytes[pos + 1..pos + 5].try_into().unwrap()) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return Err("malformed PostgreSQL backend frame".into());
        }
        if tag == b'd' {
            out.extend_from_slice(&bytes[pos + 5..pos + 1 + len]);
        }
        pos += 1 + len;
    }
    Ok(out)
}

/// Execute a PostgreSQL plain SQL script (supporting single/double/dollar-quoted strings,
/// `--` and nested `/* */` comments, and inline `COPY ... FROM stdin; ... \.`).
fn exec_sql_script(
    session: &mut LocalSession,
    sql: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut stmt_count = 0usize;

    while i < n {
        // Skip leading whitespace and comments so statement line numbers are accurate.
        skip_ws_and_comments(bytes, &mut i, &mut line)?;
        if i >= n {
            break;
        }
        let stmt_start = i;
        let stmt_line = line;

        // Scan to top-level `;` or EOF (tracking parenthesis depth for multi-action CREATE RULE).
        let mut paren_depth: usize = 0;
        let mut has_inner_semicolon = false;
        let stmt_end = loop {
            if i >= n {
                break n;
            }
            let b = bytes[i];
            if b == b';' {
                if paren_depth == 0 {
                    let end = i;
                    i += 1;
                    break end;
                }
                has_inner_semicolon = true;
                i += 1;
                continue;
            }
            if b == b'(' {
                paren_depth += 1;
                i += 1;
            } else if b == b')' {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            } else if b == b'\n' {
                line += 1;
                i += 1;
            } else if b == b'\'' {
                let is_escape = i > stmt_start
                    && matches!(bytes[i - 1], b'E' | b'e')
                    && (i < stmt_start + 2 || !is_ident_char(bytes[i - 2]));
                scan_single_quoted(bytes, &mut i, &mut line, is_escape)?;
            } else if b == b'"' {
                scan_double_quoted(bytes, &mut i, &mut line)?;
            } else if b == b'$' {
                if let Some(tag_len) = dollar_tag_len(bytes, i) {
                    scan_dollar_quoted(bytes, &mut i, &mut line, tag_len)?;
                } else {
                    i += 1;
                }
            } else if b == b'-' && i + 1 < n && bytes[i + 1] == b'-' {
                i += 2;
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                scan_block_comment(bytes, &mut i, &mut line)?;
            } else {
                i += 1;
            }
        };

        let stmt = sql[stmt_start..stmt_end].trim();
        if stmt.is_empty() {
            continue;
        }

        let need_copy = session
            .start_query_or_copy_in(stmt, has_inner_semicolon)
            .map_err(|e| format!("line {stmt_line}: {e}"))?;
        if need_copy {
            // Advance past optional horizontal spaces / comment up to the newline after `;`.
            while i < n && matches!(bytes[i], b' ' | b'\t' | b'\r') {
                i += 1;
            }
            if i + 1 < n && bytes[i] == b'-' && bytes[i + 1] == b'-' {
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            if i < n && bytes[i] == b'\n' {
                i += 1;
                line += 1;
            }

            let mut chunk = Vec::with_capacity(64 * 1024);
            let mut found_end = false;
            while i < n {
                let line_start = i;
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
                let raw_line = &bytes[line_start..i];
                if i < n && bytes[i] == b'\n' {
                    i += 1;
                    line += 1;
                }
                let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
                if trimmed == b"\\." {
                    found_end = true;
                    break;
                }
                chunk.extend_from_slice(trimmed);
                chunk.push(b'\n');
                if chunk.len() >= 64 * 1024 {
                    session
                        .send_copy_data(&chunk)
                        .map_err(|e| format!("line {line}: {e}"))?;
                    chunk.clear();
                }
            }
            if !found_end {
                session.abort_copy_in("unexpected EOF before \\.");
                return Err(format!(
                    "line {stmt_line}: unexpected EOF in COPY FROM stdin data (missing \\.)"
                )
                .into());
            }
            if !chunk.is_empty() {
                session
                    .send_copy_data(&chunk)
                    .map_err(|e| format!("line {line}: {e}"))?;
            }
            session
                .finish_copy_in()
                .map_err(|e| format!("line {stmt_line}: {e}"))?;
        }
        stmt_count += 1;
    }

    Ok(stmt_count)
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_ws_and_comments(
    bytes: &[u8],
    i: &mut usize,
    line: &mut usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let n = bytes.len();
    while *i < n {
        let b = bytes[*i];
        if b == b'\n' {
            *line += 1;
            *i += 1;
        } else if b.is_ascii_whitespace() {
            *i += 1;
        } else if b == b'-' && *i + 1 < n && bytes[*i + 1] == b'-' {
            *i += 2;
            while *i < n && bytes[*i] != b'\n' {
                *i += 1;
            }
        } else if b == b'/' && *i + 1 < n && bytes[*i + 1] == b'*' {
            scan_block_comment(bytes, i, line)?;
        } else {
            break;
        }
    }
    Ok(())
}

fn scan_block_comment(
    bytes: &[u8],
    i: &mut usize,
    line: &mut usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let start_line = *line;
    let n = bytes.len();
    *i += 2;
    let mut depth = 1usize;
    while *i < n && depth > 0 {
        if bytes[*i] == b'\n' {
            *line += 1;
            *i += 1;
        } else if bytes[*i] == b'/' && *i + 1 < n && bytes[*i + 1] == b'*' {
            depth += 1;
            *i += 2;
        } else if bytes[*i] == b'*' && *i + 1 < n && bytes[*i + 1] == b'/' {
            depth -= 1;
            *i += 2;
        } else {
            *i += 1;
        }
    }
    if depth != 0 {
        return Err(format!("line {start_line}: unterminated /* comment").into());
    }
    Ok(())
}

fn scan_single_quoted(
    bytes: &[u8],
    i: &mut usize,
    line: &mut usize,
    is_escape: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let start_line = *line;
    let n = bytes.len();
    *i += 1;
    while *i < n {
        let b = bytes[*i];
        if b == b'\n' {
            *line += 1;
            *i += 1;
        } else if is_escape && b == b'\\' {
            *i += 1;
            if *i < n {
                if bytes[*i] == b'\n' {
                    *line += 1;
                }
                *i += 1;
            }
        } else if b == b'\'' {
            *i += 1;
            if *i < n && bytes[*i] == b'\'' {
                *i += 1;
            } else {
                return Ok(());
            }
        } else {
            *i += 1;
        }
    }
    Err(format!("line {start_line}: unterminated single-quoted string").into())
}

fn scan_double_quoted(
    bytes: &[u8],
    i: &mut usize,
    line: &mut usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let start_line = *line;
    let n = bytes.len();
    *i += 1;
    while *i < n {
        let b = bytes[*i];
        if b == b'\n' {
            *line += 1;
            *i += 1;
        } else if b == b'"' {
            *i += 1;
            if *i < n && bytes[*i] == b'"' {
                *i += 1;
            } else {
                return Ok(());
            }
        } else {
            *i += 1;
        }
    }
    Err(format!("line {start_line}: unterminated double-quoted identifier").into())
}

fn dollar_tag_len(bytes: &[u8], at: usize) -> Option<usize> {
    let n = bytes.len();
    if at >= n || bytes[at] != b'$' {
        return None;
    }
    let mut j = at + 1;
    if j < n && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
        while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
    }
    if j < n && bytes[j] == b'$' {
        Some(j + 1 - at)
    } else {
        None
    }
}

fn scan_dollar_quoted(
    bytes: &[u8],
    i: &mut usize,
    line: &mut usize,
    tag_len: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let start_line = *line;
    let tag = &bytes[*i..*i + tag_len];
    *i += tag_len;
    let n = bytes.len();
    while *i + tag_len <= n {
        if &bytes[*i..*i + tag_len] == tag {
            *i += tag_len;
            return Ok(());
        }
        if bytes[*i] == b'\n' {
            *line += 1;
        }
        *i += 1;
    }
    Err(format!("line {start_line}: unterminated dollar-quoted string").into())
}

// --- Supplemental Metadata Parser over Verified `BGDB0001` Image ---
//
// `bloodgres dump` queries `pg_catalog` and streams all row data via `COPY (...) TO STDOUT` over
// an in-process `Session`, and supplements fields not yet projected into `b962e66`'s virtual
// catalogs (partition bounds, index method/opclass/predicates, function language/OUT/defaults,
// trigger WHEN/columns/args, exact ACL grants, and sequence counters) from the verified image.

const TOK_EOF: u8 = 0;
const TOK_IDENT: u8 = 1;
const TOK_STRING: u8 = 2;
const TOK_SYM: u8 = 6;

const ROLE_POSTGRES_OID: u32 = 10;
const NS_PUBLIC_OID: u32 = 2200;

const SEC_RELATION: u8 = 0;
const SEC_FUNCTION: u8 = 1;
const SEC_SCHEMA: u8 = 2;
const SEC_TYPE: u8 = 3;

const PRIV_SELECT: u32 = 1;
const PRIV_INSERT: u32 = 2;
const PRIV_UPDATE: u32 = 4;
const PRIV_DELETE: u32 = 8;
const PRIV_TRUNCATE: u32 = 16;
const PRIV_REFERENCES: u32 = 32;
const PRIV_TRIGGER: u32 = 64;
const PRIV_USAGE: u32 = 128;
const PRIV_CREATE: u32 = 256;
const PRIV_EXECUTE: u32 = 512;
const PRIVS_TABLE: u32 = 127;
const PRIVS_COLUMN: u32 = PRIV_SELECT | PRIV_INSERT | PRIV_UPDATE | PRIV_REFERENCES;
const PRIVS_SEQUENCE: u32 = 133;
const PRIVS_SCHEMA: u32 = 384;

const PART_RANGE: u8 = b'r';
const PART_LIST: u8 = b'l';
const PART_HASH: u8 = b'h';

const BOUND_RANGE: u8 = 1;
const BOUND_LIST: u8 = 2;
const BOUND_HASH: u8 = 3;
const BOUND_DEFAULT: u8 = 4;
const PART_IDX_LINK: u8 = 5;
const PART_INHERIT: u8 = 6;

const RB_MINVALUE: u8 = 0;
const RB_VALUE: u8 = 1;
const RB_MAXVALUE: u8 = 2;

const ON_INSERT: u8 = 1;
const ON_UPDATE: u8 = 2;
const ON_DELETE: u8 = 4;
const ON_TRUNCATE: u8 = 8;

const LANG_SQL: u8 = 1;
const LANG_PLPGSQL: u8 = 2;

const OID_TRIGGER: u32 = 2279;
const OID_VOID: u32 = 2278;
const OID_RECORD: u32 = 2249;

const ARG_OUT: u8 = 1;
const ARG_INOUT: u8 = 2;
const ARG_VARIADIC: u8 = 3;

#[derive(Clone)]
struct MetaToken {
    kind: u8,
    text: String,
    num: i64,
}

#[derive(Clone)]
enum MetaVal {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    Uuid([u8; 16]),
    Timestamp(i64),
    Date(i32),
    Jsonb(String),
    Vector(Vec<f32>),
    Numeric(String),
    Array(Vec<MetaVal>),
    Enum(String),
    Interval(i32, i32, i64),
    Range(String),
    Inet(String),
}

struct MetaCol {
    name: String,
    auto_inc: bool,
    default_seq: u32,
}

struct MetaTable {
    schema: String,
    name: String,
    next_seq: i64,
    seq_start: i64,
    cols: Vec<MetaCol>,
    view_deps: Vec<u32>,
}

struct MetaType {
    schema: String,
    name: String,
    typtype: String,
    typelem: u32,
    typrelid: u32,
}

struct MetaIndex {
    name: String,
    table_oid: u32,
    col_names: Vec<String>,
    include_cols: Vec<String>,
    unique: bool,
    metric_l2: bool,
    is_constraint: bool,
    nulls_not_distinct: bool,
    method: String,
    opclass: String,
    ivf_lists: u32,
    expr_toks: Vec<Vec<MetaToken>>,
    where_toks: Vec<MetaToken>,
}

struct MetaFunc {
    oid: u32,
    name: String,
    schema: String,
    search_path: String,
    is_proc: bool,
    arg_names: Vec<String>,
    arg_oids: Vec<u32>,
    arg_is_row: Vec<bool>,
    arg_modes: Vec<u8>,
    arg_defaults: Vec<Vec<MetaToken>>,
    ret_oid: u32,
    lang: u8,
    volatility: u8,
    strict: bool,
    ret_set: bool,
    ret_cols: Vec<(String, u32, i32)>,
    source: String,
    expr_toks: Vec<MetaToken>,
}

struct MetaTrigger {
    name: String,
    table_oid: u32,
    function_oid: u32,
    args: Vec<String>,
    events: u8,
    before: bool,
    per_row: bool,
    constraint: bool,
    deferrable: bool,
    initially_deferred: bool,
    enabled: bool,
    instead: bool,
    parent_oid: u32,
    old_table: String,
    new_table: String,
    columns: Vec<String>,
    when_toks: Vec<MetaToken>,
}

struct MetaRole {
    oid: u32,
    password: String,
}

struct MetaAcl {
    grantee: u32,
    privs: u32,
    grantable: u32,
    attnum: u32,
}

struct MetaObjSec {
    kind: u8,
    oid: u32,
    db: String,
    owner: u32,
    acl: Vec<MetaAcl>,
}

struct MetaPartSpec {
    kind: u8,
    key_cols: Vec<i64>,
    key_exprs: Vec<Vec<MetaToken>>,
}

struct MetaPartLink {
    parent_oid: u32,
    kind: u8,
    from_kinds: Vec<u8>,
    from_vals: Vec<MetaVal>,
    to_kinds: Vec<u8>,
    to_vals: Vec<MetaVal>,
    list_vals: Vec<MetaVal>,
    modulus: i64,
    remainder: i64,
}

struct ImageMeta {
    tables: HashMap<u32, MetaTable>,
    indexes: HashMap<u32, MetaIndex>,
    functions: Vec<MetaFunc>,
    triggers: Vec<MetaTrigger>,
    roles: Vec<MetaRole>,
    secs: Vec<MetaObjSec>,
    part_specs: HashMap<u32, MetaPartSpec>,
    part_links: HashMap<u32, MetaPartLink>,
    propagated_child_indexes: HashSet<u32>,
    part_index_links: Vec<(u32, u32)>,
    inherits: HashMap<u32, Vec<(i64, u32)>>,
    user_types: HashMap<u32, MetaType>,
}

struct BinReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Box<dyn std::error::Error>> {
        if self.remaining() < n {
            return Err("truncated BGDB0001 image metadata".into());
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, Box<dyn std::error::Error>> {
        Ok(self.take(1)?[0])
    }

    fn u32_le(&mut self) -> Result<u32, Box<dyn std::error::Error>> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64_le(&mut self) -> Result<u64, Box<dyn std::error::Error>> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn uv(&mut self) -> Result<u64, Box<dyn std::error::Error>> {
        let mut v = 0u64;
        let mut shift = 0u32;
        while shift < 64 {
            let b = self.u8()?;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(v);
            }
            shift += 7;
        }
        Err("varint overflow in BGDB0001 image".into())
    }

    fn iv(&mut self) -> Result<i64, Box<dyn std::error::Error>> {
        let z = self.uv()?;
        let half = z >> 1;
        Ok((if (z & 1) == 1 { half ^ u64::MAX } else { half }) as i64)
    }

    fn str(&mut self) -> Result<String, Box<dyn std::error::Error>> {
        let n = usize::try_from(self.uv()?)?;
        let part = self.take(n)?;
        Ok(std::str::from_utf8(part)?.to_owned())
    }

    fn strs(&mut self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let n = usize::try_from(self.uv()?)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.str()?);
        }
        Ok(out)
    }

    fn oids(&mut self) -> Result<Vec<u32>, Box<dyn std::error::Error>> {
        let n = usize::try_from(self.uv()?)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.u32_le()?);
        }
        Ok(out)
    }

    fn tokens(&mut self) -> Result<Vec<MetaToken>, Box<dyn std::error::Error>> {
        let n = usize::try_from(self.uv()?)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let kind = self.u8()?;
            let text = self.str()?;
            let num = self.iv()?;
            out.push(MetaToken { kind, text, num });
        }
        Ok(out)
    }

    fn val(&mut self, depth: u32) -> Result<MetaVal, Box<dyn std::error::Error>> {
        if depth > 12 {
            return Err("nested array depth exceeded in BGDB0001 image".into());
        }
        match self.u8()? {
            0 => Ok(MetaVal::Null),
            1 => Ok(MetaVal::Bool(false)),
            2 => Ok(MetaVal::Bool(true)),
            3 => Ok(MetaVal::Int(self.iv()?)),
            4 => Ok(MetaVal::Float(f64::from_bits(self.u64_le()?))),
            5 => Ok(MetaVal::Text(self.str()?)),
            6 => {
                let n = usize::try_from(self.uv()?)?;
                Ok(MetaVal::Bytes(self.take(n)?.to_vec()))
            }
            7 => {
                let n = usize::try_from(self.uv()?)?;
                let bytes = self.take(n)?;
                let arr: [u8; 16] = bytes
                    .try_into()
                    .map_err(|_| "invalid UUID byte length in BGDB0001")?;
                Ok(MetaVal::Uuid(arr))
            }
            8 => Ok(MetaVal::Timestamp(self.iv()?)),
            9 => Ok(MetaVal::Date(self.iv()? as i32)),
            10 => Ok(MetaVal::Jsonb(self.str()?)),
            11 => {
                let n = usize::try_from(self.uv()?)?;
                let mut vs = Vec::with_capacity(n);
                for _ in 0..n {
                    vs.push(f32::from_bits(self.u32_le()?));
                }
                Ok(MetaVal::Vector(vs))
            }
            12 => Ok(MetaVal::Numeric(self.str()?)),
            13 => {
                let _elem = self.u32_le()?;
                let n = usize::try_from(self.uv()?)?;
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(self.val(depth + 1)?);
                }
                Ok(MetaVal::Array(items))
            }
            14 => {
                let _ord = self.uv()?;
                Ok(MetaVal::Enum(self.str()?))
            }
            15 => {
                let months = self.iv()? as i32;
                let days = self.iv()? as i32;
                let us = self.iv()?;
                Ok(MetaVal::Interval(months, days, us))
            }
            16 => {
                let _oid = self.u32_le()?;
                Ok(MetaVal::Range(self.str()?))
            }
            17 => {
                let _is_cidr = self.u8()?;
                Ok(MetaVal::Inet(self.str()?))
            }
            18..=21 => {
                let n = usize::try_from(self.uv()?)?;
                let _ = self.take(n)?;
                Ok(MetaVal::Null)
            }
            22 => {
                let _flags = self.u8()?;
                let n = usize::try_from(self.uv()?)?;
                let _ = self.take(n)?;
                Ok(MetaVal::Null)
            }
            23 => {
                let _ = self.take(6)?;
                Ok(MetaVal::Null)
            }
            other => Err(format!("unknown value tag {other} in BGDB0001").into()),
        }
    }

    fn skip_val(&mut self, depth: u32) -> Result<(), Box<dyn std::error::Error>> {
        if depth > 12 {
            return Err("nested array depth exceeded in BGDB0001 image".into());
        }
        match self.u8()? {
            0..=2 => Ok(()),
            3 | 8 | 9 => {
                let _ = self.iv()?;
                Ok(())
            }
            4 => {
                let _ = self.take(8)?;
                Ok(())
            }
            5..=7 | 10 | 12 | 18..=21 => {
                let n = usize::try_from(self.uv()?)?;
                let _ = self.take(n)?;
                Ok(())
            }
            11 => {
                let n = usize::try_from(self.uv()?)?;
                let _ = self.take(n.saturating_mul(4))?;
                Ok(())
            }
            13 => {
                let _ = self.u32_le()?;
                let n = usize::try_from(self.uv()?)?;
                for _ in 0..n {
                    self.skip_val(depth + 1)?;
                }
                Ok(())
            }
            14 => {
                let _ = self.uv()?;
                let n = usize::try_from(self.uv()?)?;
                let _ = self.take(n)?;
                Ok(())
            }
            15 => {
                let _ = self.iv()?;
                let _ = self.iv()?;
                let _ = self.iv()?;
                Ok(())
            }
            16 => {
                let _ = self.u32_le()?;
                let n = usize::try_from(self.uv()?)?;
                let _ = self.take(n)?;
                Ok(())
            }
            17 | 22 => {
                let _ = self.u8()?;
                let n = usize::try_from(self.uv()?)?;
                let _ = self.take(n)?;
                Ok(())
            }
            23 => {
                let _ = self.take(6)?;
                Ok(())
            }
            other => Err(format!("unknown value tag {other} in BGDB0001").into()),
        }
    }
}

fn parse_image_meta(
    image: &[u8],
    target_db: &str,
) -> Result<ImageMeta, Box<dyn std::error::Error>> {
    if image.len() < 44 || &image[0..8] != b"BGDB0001" {
        return Err("invalid BGDB0001 image header".into());
    }
    let body = &image[12..image.len() - 4];
    let mut r = BinReader::new(body);

    // Header counters
    let _next_xid = r.u64_le()?;
    let _next_oid = r.u32_le()?;
    let _catalog_epoch = r.u64_le()?;
    let _last_wal_xid = r.u64_le()?;

    // Catalog head
    let _cat_next_oid = r.u32_le()?;
    let _cat_epoch = r.u64_le()?;
    let _dbs = r.strs()?;
    let nexts = usize::try_from(r.uv()?)?;
    for _ in 0..nexts {
        let _name = r.str()?;
        let _db = r.str()?;
    }

    let mut user_types = HashMap::new();
    let ntypes = usize::try_from(r.uv()?)?;
    for _ in 0..ntypes {
        let oid = r.u32_le()?;
        let typname = r.str()?;
        let typtype = r.str()?;
        let typelem = r.u32_le()?;
        let _typbasetype = r.u32_le()?;
        let raw_nspname = r.str()?;
        let schema = if raw_nspname.is_empty() {
            String::from("public")
        } else {
            raw_nspname
        };
        let typrelid = r.u32_le()?;
        let db_name = r.str()?;
        let _labels = r.strs()?;
        if db_name == target_db {
            user_types.insert(
                oid,
                MetaType {
                    schema,
                    name: typname,
                    typtype,
                    typelem,
                    typrelid,
                },
            );
        }
    }

    let ngone = usize::try_from(r.uv()?)?;
    for _ in 0..ngone {
        let _ = r.u32_le()?;
    }

    let mut tables = HashMap::new();
    let ntables = usize::try_from(r.uv()?)?;
    for _ in 0..ntables {
        let oid = r.u32_le()?;
        let raw_schema = r.str()?;
        let schema = if raw_schema.is_empty() {
            String::from("public")
        } else {
            raw_schema
        };
        let name = r.str()?;
        let db_name = r.str()?;
        let _relkind = r.u8()?;
        let _pk_col = r.iv()?;
        let next_seq = r.iv()?;
        let seq_start = r.iv()?;
        let ncols = usize::try_from(r.uv()?)?;
        let mut cols = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            let cname = r.str()?;
            let coid = r.u32_le()?;
            let _typmod = r.iv()?;
            let cflags = r.u8()?;
            r.skip_val(0)?;
            let default_seq = u32::try_from(r.uv()?).unwrap_or(0);
            if (cflags & 16) != 0 {
                let _ = r.tokens()?;
            }
            if (cflags & 32) != 0 {
                let _ = r.tokens()?;
            }
            cols.push(MetaCol {
                name: cname,
                auto_inc: coid != 0 && (cflags & 4) != 0,
                default_seq: if coid != 0 { default_seq } else { 0 },
            });
        }
        let _view_toks = r.tokens()?;
        let ndeps = usize::try_from(r.uv()?)?;
        let mut view_deps = Vec::with_capacity(ndeps);
        for _ in 0..ndeps {
            view_deps.push(r.u32_le()?);
        }
        let nchecks = usize::try_from(r.uv()?)?;
        for _ in 0..nchecks {
            let _ = r.tokens()?;
        }

        let tflags = r.u8()?;
        if (tflags & 4) != 0 {
            let _check_names = r.strs()?;
            let nfks = usize::try_from(r.uv()?)?;
            for _ in 0..nfks {
                let _fk_oid = r.u32_le()?;
                let _fk_name = r.str()?;
                let _fk_cols = r.strs()?;
                let _ref_table = r.str()?;
                let _ref_oid = r.u32_le()?;
                let _ref_cols = r.strs()?;
                let _on_del = r.u8()?;
                let _set_null_cols = r.strs()?;
                let _on_upd = r.u8()?;
                let _fk_flags = r.u8()?;
            }
        }
        if (tflags & 16) != 0 {
            let nex = usize::try_from(r.uv()?)?;
            for _ in 0..nex {
                let _ex_oid = r.u32_le()?;
                let _ex_name = r.str()?;
                let _ex_method = r.str()?;
                let nelems = usize::try_from(r.uv()?)?;
                for _ in 0..nelems {
                    let _col = r.str()?;
                    let _expr = r.tokens()?;
                    let _op = r.str()?;
                }
                let _where_toks = r.tokens()?;
                let _ex_flags = r.u8()?;
            }
        }
        if (tflags & 1) != 0 {
            let nrows = r.u64_le()?;
            for _ in 0..nrows {
                let _row_id = r.iv()?;
                for _ in 0..ncols {
                    r.skip_val(0)?;
                }
            }
        }

        if db_name == target_db {
            tables.insert(
                oid,
                MetaTable {
                    schema,
                    name,
                    next_seq,
                    seq_start,
                    cols,
                    view_deps,
                },
            );
        }
    }

    let mut indexes = HashMap::new();
    let nindexed = usize::try_from(r.uv()?)?;
    for _ in 0..nindexed {
        let table_oid = r.u32_le()?;
        let nidx = usize::try_from(r.uv()?)?;
        for _ in 0..nidx {
            let oid = r.u32_le()?;
            let name = r.str()?;
            let col_names = r.strs()?;
            let flags = r.u8()?;
            let raw_method = r.str()?;
            let (head, include_cols) = match raw_method.split_once('\x1f') {
                Some((h, tail)) => (
                    h,
                    tail.split('\x1f').map(|s| s.to_owned()).collect::<Vec<_>>(),
                ),
                None => (raw_method.as_str(), Vec::new()),
            };
            let (method, mut opclass) = match head.split_once(':') {
                Some((m, rest)) => (m.to_owned(), rest.to_owned()),
                None => (head.to_owned(), String::new()),
            };
            let mut ivf_lists = 0u32;
            if method.eq_ignore_ascii_case("ivfflat") && !opclass.is_empty() {
                if let Some((opc, lists_s)) = opclass.split_once(',') {
                    ivf_lists = lists_s.parse().unwrap_or(0);
                    opclass = opc.to_owned();
                } else if opclass.as_bytes()[0].is_ascii_digit() {
                    ivf_lists = opclass.parse().unwrap_or(0);
                    opclass.clear();
                }
            }
            let _expr_cols = r.strs()?;
            let mut expr_toks = Vec::new();
            if (flags & 64) != 0 {
                let nexpr = usize::try_from(r.uv()?)?;
                for _ in 0..nexpr {
                    expr_toks.push(r.tokens()?);
                }
            }
            let where_toks = if (flags & 128) != 0 {
                r.tokens()?
            } else {
                Vec::new()
            };
            if tables.contains_key(&table_oid) {
                indexes.insert(
                    oid,
                    MetaIndex {
                        name,
                        table_oid,
                        col_names,
                        include_cols,
                        unique: (flags & 1) != 0,
                        metric_l2: (flags & 2) != 0,
                        is_constraint: (flags & 4) != 0,
                        nulls_not_distinct: (flags & 8) != 0,
                        method,
                        opclass,
                        ivf_lists,
                        expr_toks,
                        where_toks,
                    },
                );
            }
        }
    }

    let mut functions = Vec::new();
    let mut triggers = Vec::new();
    if r.remaining() > 0 {
        let ngone_r = usize::try_from(r.uv()?)?;
        for _ in 0..ngone_r {
            let _ = r.u32_le()?;
        }
        let nfuncs = usize::try_from(r.uv()?)?;
        for _ in 0..nfuncs {
            let oid = r.u32_le()?;
            let name = r.str()?;
            let db_name = r.str()?;
            let arg_names = r.strs()?;
            let mut arg_oids = Vec::with_capacity(arg_names.len());
            let mut arg_is_row = Vec::with_capacity(arg_names.len());
            let mut arg_modes = Vec::with_capacity(arg_names.len());
            let mut arg_defaults = Vec::with_capacity(arg_names.len());
            for _ in 0..arg_names.len() {
                arg_oids.push(r.u32_le()?);
                let rflag = r.u8()?;
                arg_is_row.push((rflag & 1) != 0);
                arg_modes.push((rflag >> 1) & 3);
                arg_defaults.push(r.tokens()?);
            }
            let ret_oid = r.u32_le()?;
            let lang = r.u8()?;
            let volatility = r.u8()?;
            let fflags = r.u8()?;
            let strict = (fflags & 1) != 0;
            let ret_set = (fflags & 2) != 0;
            let has_out_cols = (fflags & 4) != 0;
            let has_schema = (fflags & 8) != 0;
            let has_search_path = (fflags & 16) != 0;
            let is_proc = (fflags & 32) != 0;
            let mut ret_cols = Vec::new();
            if ret_set || has_out_cols {
                let nc = usize::try_from(r.uv()?)?;
                for _ in 0..nc {
                    let cname = r.str()?;
                    let coid = r.u32_le()?;
                    let ctypmod = r.u32_le()? as i32;
                    ret_cols.push((cname, coid, ctypmod));
                }
            }
            let source = r.str()?;
            let expr_toks = r.tokens()?;
            let schema = if has_schema { r.str()? } else { String::from("public") };
            let search_path = if has_search_path { r.str()? } else { String::new() };
            if db_name == target_db {
                functions.push(MetaFunc {
                    oid,
                    name,
                    schema,
                    search_path,
                    is_proc,
                    arg_names,
                    arg_oids,
                    arg_is_row,
                    arg_modes,
                    arg_defaults,
                    ret_oid,
                    lang,
                    volatility,
                    strict,
                    ret_set,
                    ret_cols,
                    source,
                    expr_toks,
                });
            }
        }
        let ntrigs = usize::try_from(r.uv()?)?;
        for _ in 0..ntrigs {
            let _oid = r.u32_le()?;
            let name = r.str()?;
            let table_oid = r.u32_le()?;
            let function_oid = r.u32_le()?;
            let args = r.strs()?;
            let events = r.u8()?;
            let tflags = r.u8()?;
            let columns = r.strs()?;
            let when_toks = r.tokens()?;
            let instead = (tflags & 64) != 0;
            let mut parent_oid = 0u32;
            let mut old_table = String::new();
            let mut new_table = String::new();
            if (tflags & 128) != 0 {
                let ext = r.u8()?;
                if (ext & 1) != 0 {
                    parent_oid = r.u32_le()?;
                }
                if (ext & 2) != 0 {
                    old_table = r.str()?;
                }
                if (ext & 4) != 0 {
                    new_table = r.str()?;
                }
            }
            if tables.contains_key(&table_oid) {
                triggers.push(MetaTrigger {
                    name,
                    table_oid,
                    function_oid,
                    args,
                    events,
                    before: (tflags & 1) != 0,
                    per_row: (tflags & 2) != 0,
                    constraint: (tflags & 4) != 0,
                    deferrable: (tflags & 8) != 0,
                    initially_deferred: (tflags & 16) != 0,
                    enabled: (tflags & 32) != 0,
                    instead,
                    parent_oid,
                    old_table,
                    new_table,
                    columns,
                    when_toks,
                });
            }
        }
    }

    let mut roles = Vec::new();
    let mut secs = Vec::new();
    let mut part_specs = HashMap::new();
    let mut part_links = HashMap::new();
    let mut propagated_child_indexes = HashSet::new();
    let mut part_index_links = Vec::new();
    let mut inherits: HashMap<u32, Vec<(i64, u32)>> = HashMap::new();

    while r.remaining() >= 4 {
        let tag = r.take(4)?;
        match tag {
            b"BGTS" => {
                let _ver = r.u8()?;
                let what = r.u8()?;
                let _gen = r.u64_le()?;
                let count = usize::try_from(r.u64_le()?)?;
                if what == 1 {
                    let _ = r.take(count.saturating_mul(20))?;
                } else if what == 2 {
                    for _ in 0..count {
                        let _id = r.u64_le()?;
                        let stored = r.u32_le()? as usize;
                        let _ = r.take(stored)?;
                    }
                } else {
                    break;
                }
            }
            b"BGHS" => {
                let _ver = r.u8()?;
                let count = usize::try_from(r.uv()?)?;
                for _ in 0..count {
                    let _idx_oid = r.u32_le()?;
                    let dim = usize::try_from(r.uv()?)?;
                    let _flags = r.u8()?;
                    let _entry = r.u32_le()?;
                    let _rng = r.u64_le()?;
                    let nodes = usize::try_from(r.uv()?)?;
                    for _ in 0..nodes {
                        let _row_id = r.iv()?;
                        let _ = r.take(dim.saturating_mul(4))?;
                        let nlevels = usize::try_from(r.uv()?)?;
                        for _ in 0..nlevels {
                            let nlinks = usize::try_from(r.uv()?)?;
                            for _ in 0..nlinks {
                                let _nb = r.uv()?;
                            }
                        }
                    }
                }
            }
            b"BGSC" => {
                let ver = r.u8()?;
                let nroles = usize::try_from(r.uv()?)?;
                for _ in 0..nroles {
                    let oid = r.u32_le()?;
                    let _name = r.str()?;
                    let _flags = r.u8()?;
                    let _conn_limit = r.u32_le()?;
                    let password = r.str()?;
                    let _member_of = r.oids()?;
                    let _admin_of = r.oids()?;
                    if ver == 2 {
                        let ncfg = usize::try_from(r.uv()?)?;
                        for _ in 0..ncfg {
                            let _db = r.str()?;
                            let _param = r.str()?;
                            let _val = r.str()?;
                        }
                    }
                    roles.push(MetaRole { oid, password });
                }
                let nsecs = usize::try_from(r.uv()?)?;
                for _ in 0..nsecs {
                    let kind = r.u8()?;
                    let oid = r.u32_le()?;
                    let db = r.str()?;
                    let owner = r.u32_le()?;
                    let _flags = r.u8()?;
                    let nacl = usize::try_from(r.uv()?)?;
                    let mut acl = Vec::with_capacity(nacl);
                    for _ in 0..nacl {
                        let grantee = r.u32_le()?;
                        let privs = r.u32_le()?;
                        let grantable = r.u32_le()?;
                        let _grantor = r.u32_le()?;
                        let attnum = if ver == 2 { r.u32_le()? } else { 0u32 };
                        acl.push(MetaAcl {
                            grantee,
                            privs,
                            grantable,
                            attnum,
                        });
                    }
                    let npol = usize::try_from(r.uv()?)?;
                    for _ in 0..npol {
                        let _poid = r.u32_le()?;
                        let _pname = r.str()?;
                        let _how = r.u8()?;
                        let _proles = r.oids()?;
                        let _using_toks = r.tokens()?;
                        let _check_toks = r.tokens()?;
                    }
                    secs.push(MetaObjSec {
                        kind,
                        oid,
                        db,
                        owner,
                        acl,
                    });
                }
            }
            b"BGPT" => {
                let _ver = r.u8()?;
                let ngs = usize::try_from(r.uv()?)?;
                for _ in 0..ngs {
                    let _ = r.u32_le()?;
                }
                let ngp = usize::try_from(r.uv()?)?;
                for _ in 0..ngp {
                    let _ = r.u32_le()?;
                    let _ = r.u32_le()?;
                }
                let nspecs = usize::try_from(r.uv()?)?;
                for _ in 0..nspecs {
                    let parent_oid = r.u32_le()?;
                    let db_name = r.str()?;
                    let kind = r.u8()?;
                    let nkeys = usize::try_from(r.uv()?)?;
                    let mut key_cols = Vec::with_capacity(nkeys);
                    let mut key_exprs = Vec::with_capacity(nkeys);
                    for _ in 0..nkeys {
                        let kcol = r.iv()?;
                        let _koid = r.u32_le()?;
                        let kexpr = if kcol < 0 { r.tokens()? } else { Vec::new() };
                        key_cols.push(kcol);
                        key_exprs.push(kexpr);
                    }
                    if db_name == target_db {
                        part_specs.insert(
                            parent_oid,
                            MetaPartSpec {
                                kind,
                                key_cols,
                                key_exprs,
                            },
                        );
                    }
                }
                let nlinks = usize::try_from(r.uv()?)?;
                for _ in 0..nlinks {
                    let parent_oid = r.u32_le()?;
                    let child_oid = r.u32_le()?;
                    let db_name = r.str()?;
                    let kind = r.u8()?;
                    let mut from_kinds = Vec::new();
                    let mut from_vals = Vec::new();
                    let mut to_kinds = Vec::new();
                    let mut to_vals = Vec::new();
                    let mut list_vals = Vec::new();
                    let mut modulus = 0i64;
                    let mut remainder = 0i64;
                    if kind == BOUND_RANGE {
                        let nk = usize::try_from(r.uv()?)?;
                        for _ in 0..nk {
                            let fk = r.u8()?;
                            from_kinds.push(fk);
                            if fk == RB_VALUE {
                                from_vals.push(r.val(0)?);
                            } else {
                                from_vals.push(MetaVal::Null);
                            }
                        }
                        for _ in 0..nk {
                            let tk = r.u8()?;
                            to_kinds.push(tk);
                            if tk == RB_VALUE {
                                to_vals.push(r.val(0)?);
                            } else {
                                to_vals.push(MetaVal::Null);
                            }
                        }
                    } else if kind == BOUND_LIST {
                        let nl = usize::try_from(r.uv()?)?;
                        for _ in 0..nl {
                            list_vals.push(r.val(0)?);
                        }
                    } else if kind == BOUND_HASH {
                        modulus = r.iv()?;
                        remainder = r.iv()?;
                    } else if kind == PART_INHERIT {
                        let inhseqno = r.iv()?;
                        if db_name == target_db {
                            inherits
                                .entry(child_oid)
                                .or_default()
                                .push((inhseqno, parent_oid));
                        }
                        continue;
                    }
                    if db_name == target_db {
                        if kind == PART_IDX_LINK {
                            propagated_child_indexes.insert(child_oid);
                            part_index_links.push((parent_oid, child_oid));
                        } else {
                            part_links.insert(
                                child_oid,
                                MetaPartLink {
                                    parent_oid,
                                    kind,
                                    from_kinds,
                                    from_vals,
                                    to_kinds,
                                    to_vals,
                                    list_vals,
                                    modulus,
                                    remainder,
                                },
                            );
                        }
                    }
                }
            }
            _ => break,
        }
    }

    for parents in inherits.values_mut() {
        parents.sort_by_key(|&(seq, poid)| (seq, poid));
    }

    Ok(ImageMeta {
        tables,
        indexes,
        functions,
        triggers,
        roles,
        secs,
        part_specs,
        part_links,
        propagated_child_indexes,
        part_index_links,
        inherits,
        user_types,
    })
}

// --- Deterministic PostgreSQL-Compatible SQL Dump Generator ---

fn render_tokens(toks: &[MetaToken], calls: bool) -> String {
    let mut out = String::new();
    let mut glue = true;
    let mut word = false;
    for t in toks {
        if t.kind == TOK_EOF || (t.kind == TOK_SYM && t.text == ";") {
            break;
        }
        let tight = t.kind == TOK_SYM
            && (t.text == "."
                || t.text == ","
                || t.text == ")"
                || t.text == "::"
                || (calls && word && t.text == "("));
        word = t.kind == TOK_IDENT;
        if !glue && !tight {
            out.push(' ');
        }
        glue = t.kind == TOK_SYM && (t.text == "." || t.text == "(" || t.text == "::");
        if t.kind == TOK_STRING {
            out.push('\'');
            out.push_str(&t.text.replace('\'', "''"));
            out.push('\'');
        } else if t.kind == TOK_IDENT && t.num == 1 {
            out.push_str(&quote_ident(&t.text));
        } else {
            out.push_str(&t.text);
        }
    }
    out
}

/// Strip leading `select` inserted by `select_of(...)` in Bloodgres's parser.
fn render_select_expr_tokens(toks: &[MetaToken]) -> String {
    if toks
        .first()
        .is_some_and(|t| t.kind == TOK_IDENT && t.text.eq_ignore_ascii_case("select"))
    {
        render_tokens(&toks[1..], true)
    } else {
        render_tokens(toks, true)
    }
}

fn quote_sql_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn pick_dollar_tag(body: &str) -> String {
    if !body.contains("$$") {
        return String::from("$$");
    }
    for n in 0..1000u32 {
        let tag = if n == 0 {
            String::from("$fn$")
        } else {
            format!("$fn{n}$")
        };
        if !body.contains(&tag) {
            return tag;
        }
    }
    String::from("$bloodgres_body$")
}

/// PostgreSQL reserved and type/function-name keywords (strictly ASCII-sorted) that must be
/// double-quoted when used as SQL identifiers.
const SQL_KEYWORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "case",
    "cast",
    "char",
    "character",
    "check",
    "coalesce",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "dec",
    "decimal",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "exists",
    "extract",
    "false",
    "fetch",
    "float",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "greatest",
    "group",
    "grouping",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "inout",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "least",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "national",
    "natural",
    "nchar",
    "none",
    "normalize",
    "not",
    "notnull",
    "null",
    "nullif",
    "numeric",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "outer",
    "overlaps",
    "overlay",
    "placing",
    "position",
    "precision",
    "primary",
    "real",
    "references",
    "returning",
    "right",
    "row",
    "select",
    "session_user",
    "setof",
    "similar",
    "smallint",
    "some",
    "substring",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "time",
    "timestamp",
    "to",
    "trailing",
    "treat",
    "trim",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "values",
    "varchar",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

fn is_sql_keyword(name: &str) -> bool {
    SQL_KEYWORDS.binary_search(&name).is_ok()
}

/// Format an SQL identifier: unquoted when simple lowercase ASCII and non-reserved, double-quoted
/// otherwise (matching PostgreSQL `pg_dump`'s `fmtId`).
fn fmt_ident(name: &str) -> String {
    let simple = !name.is_empty()
        && name.bytes().enumerate().all(|(idx, b)| {
            b == b'_' || b.is_ascii_lowercase() || (idx > 0 && b.is_ascii_digit())
        })
        && !is_sql_keyword(name);
    if simple {
        name.to_owned()
    } else {
        quote_ident(name)
    }
}

/// Format a schema-qualified object name `<schema>.<name>`, preserving quoting for spaces,
/// uppercase letters, dots, and SQL keywords.
fn qualify_ident(schema: &str, name: &str) -> String {
    let sc = if schema.is_empty() { "public" } else { schema };
    format!("{}.{}", fmt_ident(sc), fmt_ident(name))
}

/// Format a schema-qualified identifier cleanly for `regclass` string literals.
fn format_regclass_name(schema: &str, name: &str) -> String {
    qualify_ident(schema, name)
}

/// Resolve a user-defined type OID (enum, composite, range, multirange, domain, or array thereof)
/// to its true schema-qualified SQL name, returning `None` for built-in or extension base types.
fn resolve_user_type_sql(oid: u32, meta: &ImageMeta) -> Option<String> {
    let ut = meta.user_types.get(&oid)?;
    if matches!(ut.typtype.as_str(), "e" | "c" | "r" | "d" | "m") {
        return Some(qualify_ident(&ut.schema, &ut.name));
    }
    if ut.typtype == "b" && ut.typelem != 0 {
        let elem = resolve_user_type_sql(ut.typelem, meta)?;
        return Some(format!("{elem}[]"));
    }
    None
}

fn format_type_with_schema(oid: u32, fallback: &str, meta: &ImageMeta) -> String {
    resolve_user_type_sql(oid, meta).unwrap_or_else(|| fallback.to_owned())
}

/// Rewrite Bloodgres's `pg_attrdef.adbin` default text when a column uses a user-defined type in
/// any schema (`::-`, `::public.<type>`, or bare enum literal).
fn fix_default_expr(expr: &str, col_type_oid: u32, meta: &ImageMeta) -> String {
    let Some(ut_sql) = resolve_user_type_sql(col_type_oid, meta) else {
        return expr.to_owned();
    };
    if let Some(prefix) = expr.strip_suffix("::-") {
        return format!("{prefix}::{ut_sql}");
    }
    let ut_opt = meta.user_types.get(&col_type_oid);
    if let Some(ut) = ut_opt
        && ut.schema != "public"
    {
        for suffix in [
            format!("::public.{}", ut.name),
            format!("::public.{}", quote_ident(&ut.name)),
        ] {
            if let Some(prefix) = expr.strip_suffix(&suffix) {
                return format!("{prefix}::{ut_sql}");
            }
        }
    }
    // Only wrap bare unquoted default literals for enum types (not domains/ranges/composites,
    // whose defaults may be SQL keywords/expressions such as `CURRENT_DATE` or numeric literals).
    if ut_opt.is_some_and(|ut| ut.typtype == "e")
        && !expr.starts_with('\'')
        && !expr.contains('(')
        && !expr.contains("::")
        && !expr.eq_ignore_ascii_case("null")
    {
        return format!("{}::{ut_sql}", quote_sql_literal(expr));
    }
    expr.to_owned()
}

/// Lightweight SQL token scanner (skipping string literals and comments) for dependency analysis.
enum SqlScanTok {
    Ident(String),
    Dot,
    LParen,
}

fn scan_sql_tokens(sql: &str) -> Vec<SqlScanTok> {
    let b = sql.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < n {
        let c = b[i];
        if c == b'\'' {
            i += 1;
            while i < n {
                if b[i] == b'\'' {
                    i += 1;
                    if i < n && b[i] == b'\'' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c == b'-' && i + 1 < n && b[i + 1] == b'-' {
            i += 2;
            while i < n && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < n && depth > 0 {
                if b[i] == b'/' && i + 1 < n && b[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && i + 1 < n && b[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if c == b'"' {
            i += 1;
            let mut ident = String::new();
            while i < n {
                if b[i] == b'"' {
                    i += 1;
                    if i < n && b[i] == b'"' {
                        ident.push('"');
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    let start = i;
                    while i < n && b[i] != b'"' {
                        i += 1;
                    }
                    ident.push_str(&sql[start..i]);
                }
            }
            out.push(SqlScanTok::Ident(ident.to_ascii_lowercase()));
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            i += 1;
            while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$') {
                i += 1;
            }
            out.push(SqlScanTok::Ident(sql[start..i].to_ascii_lowercase()));
        } else if c == b'.' {
            out.push(SqlScanTok::Dot);
            i += 1;
        } else if c == b'(' {
            out.push(SqlScanTok::LParen);
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

fn sql_mentions_ident(sql: &str, ident_lower: &str) -> bool {
    scan_sql_tokens(sql).iter().any(|tok| match tok {
        SqlScanTok::Ident(s) => s == ident_lower,
        _ => false,
    })
}

fn func_body_text(f: &MetaFunc) -> String {
    if !f.source.is_empty() {
        f.source.clone()
    } else if !f.expr_toks.is_empty() {
        render_select_expr_tokens(&f.expr_toks)
    } else {
        String::new()
    }
}

/// True when a `LANGUAGE sql` function body references a relation in `rel_names` via
/// `FROM`/`JOIN`/`INTO`/`UPDATE` (so it cannot be created before those relations exist).
fn sql_func_queries_relation(f: &MetaFunc, rel_names: &HashSet<String>) -> bool {
    if f.lang != LANG_SQL || rel_names.is_empty() {
        return false;
    }
    let body = func_body_text(f);
    let toks = scan_sql_tokens(&body);
    let mut after_rel_kw = false;
    for i in 0..toks.len() {
        match &toks[i] {
            SqlScanTok::Ident(w) => {
                if after_rel_kw {
                    if w == "only" {
                        continue;
                    }
                    let next_dot = matches!(toks.get(i + 1), Some(SqlScanTok::Dot));
                    let next_lparen = matches!(toks.get(i + 1), Some(SqlScanTok::LParen));
                    if next_dot {
                        // Schema qualifier before `.table`; keep `after_rel_kw` true.
                        continue;
                    }
                    after_rel_kw = false;
                    if !next_lparen && rel_names.contains(w) {
                        return true;
                    }
                } else if matches!(w.as_str(), "from" | "join" | "into" | "update") {
                    after_rel_kw = true;
                }
            }
            SqlScanTok::Dot => {}
            SqlScanTok::LParen => {
                after_rel_kw = false;
            }
        }
    }
    false
}

/// True when a function's parameter/return type references a view or materialized view, or when a
/// `LANGUAGE sql` function queries a view or materialized view.
fn func_depends_on_views(
    f: &MetaFunc,
    view_oids: &HashSet<u32>,
    view_rel_names: &HashSet<String>,
    meta: &ImageMeta,
) -> bool {
    if view_oids.is_empty() {
        return false;
    }
    let oid_is_view = |mut oid: u32| -> bool {
        if let Some(ut) = meta.user_types.get(&oid)
            && ut.typtype == "b"
            && ut.typelem != 0
        {
            oid = ut.typelem;
        }
        if view_oids.contains(&oid) {
            return true;
        }
        meta.user_types
            .get(&oid)
            .is_some_and(|ut| ut.typrelid != 0 && view_oids.contains(&ut.typrelid))
    };
    if f.arg_oids.iter().copied().any(&oid_is_view)
        || oid_is_view(f.ret_oid)
        || f.ret_cols.iter().any(|&(_, oid, _)| oid_is_view(oid))
    {
        return true;
    }
    sql_func_queries_relation(f, view_rel_names)
}

/// True when `f` is a scalar (non-procedure, non-trigger) function whose parameter and return
/// types do not depend on tables or not-yet-emitted non-enum user types.
fn func_types_available(
    f: &MetaFunc,
    available_non_enum_types: &HashSet<u32>,
    meta: &ImageMeta,
) -> bool {
    if f.is_proc || f.ret_oid == OID_TRIGGER || f.arg_is_row.iter().any(|&r| r) {
        return false;
    }
    let check_oid = |mut oid: u32| -> bool {
        if let Some(ut) = meta.user_types.get(&oid)
            && ut.typtype == "b"
            && ut.typelem != 0
        {
            oid = ut.typelem;
        }
        if meta.tables.contains_key(&oid) {
            return false;
        }
        if let Some(ut) = meta.user_types.get(&oid)
            && matches!(ut.typtype.as_str(), "c" | "r" | "d" | "m")
            && !available_non_enum_types.contains(&oid)
        {
            return false;
        }
        true
    };
    f.arg_oids.iter().copied().all(&check_oid)
        && check_oid(f.ret_oid)
        && f.ret_cols.iter().all(|&(_, oid, _)| check_oid(oid))
}

/// Topologically sort a set of functions so callees are emitted before callers, tie-broken
/// deterministically by `(schema, name, oid)`.
fn topo_sort_funcs<'a>(funcs: &[&'a MetaFunc]) -> Vec<&'a MetaFunc> {
    let mut sorted: Vec<&'a MetaFunc> = funcs.to_vec();
    sorted.sort_by(|a, b| {
        a.schema
            .cmp(&b.schema)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.oid.cmp(&b.oid))
    });
    let bodies: HashMap<u32, Vec<SqlScanTok>> = sorted
        .iter()
        .map(|f| (f.oid, scan_sql_tokens(&func_body_text(f))))
        .collect();
    let lower_names: HashMap<u32, String> = sorted
        .iter()
        .map(|f| (f.oid, f.name.to_ascii_lowercase()))
        .collect();
    let mut placed: HashSet<u32> = HashSet::new();
    let mut out = Vec::with_capacity(sorted.len());
    while out.len() < sorted.len() {
        let mut progressed = false;
        for &f in &sorted {
            if placed.contains(&f.oid) {
                continue;
            }
            let toks = &bodies[&f.oid];
            let deps_ready = sorted.iter().all(|&other| {
                if other.oid == f.oid || placed.contains(&other.oid) {
                    return true;
                }
                let oname = &lower_names[&other.oid];
                !toks.iter().any(|t| matches!(t, SqlScanTok::Ident(s) if s == oname))
            });
            if deps_ready {
                placed.insert(f.oid);
                out.push(f);
                progressed = true;
            }
        }
        if !progressed {
            for &f in &sorted {
                if placed.insert(f.oid) {
                    out.push(f);
                }
            }
        }
    }
    out
}

/// Emit any unemitted pre-type/pre-table scalar functions referenced by `seed_sqls` (plus their
/// transitive helper callees), returning whether any function was emitted.
#[allow(clippy::too_many_arguments)]
fn emit_referenced_scalar_funcs(
    out: &mut String,
    seed_sqls: &[String],
    all_funcs: &[&MetaFunc],
    available_non_enum_types: &HashSet<u32>,
    non_seq_rel_names: &HashSet<String>,
    proc_meta: &HashMap<u32, (u32, bool)>,
    meta: &ImageMeta,
    emitted_func_oids: &mut HashSet<u32>,
) -> Result<bool, Box<dyn std::error::Error>> {
    if seed_sqls.is_empty() {
        return Ok(false);
    }
    let eligible: Vec<&MetaFunc> = all_funcs
        .iter()
        .copied()
        .filter(|f| {
            !emitted_func_oids.contains(&f.oid)
                && func_types_available(f, available_non_enum_types, meta)
                && !sql_func_queries_relation(f, non_seq_rel_names)
        })
        .collect();
    if eligible.is_empty() {
        return Ok(false);
    }
    let mut selected_oids: HashSet<u32> = HashSet::new();
    for &f in &eligible {
        let lo = f.name.to_ascii_lowercase();
        if seed_sqls.iter().any(|s| sql_mentions_ident(s, &lo)) {
            selected_oids.insert(f.oid);
        }
    }
    // Expand transitive callees among eligible functions.
    loop {
        let mut added = false;
        let current_bodies: Vec<String> = eligible
            .iter()
            .filter(|f| selected_oids.contains(&f.oid))
            .map(|f| func_body_text(f))
            .collect();
        for &f in &eligible {
            if selected_oids.contains(&f.oid) {
                continue;
            }
            let lo = f.name.to_ascii_lowercase();
            if current_bodies.iter().any(|b| sql_mentions_ident(b, &lo)) {
                selected_oids.insert(f.oid);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    if selected_oids.is_empty() {
        return Ok(false);
    }
    let picked: Vec<&MetaFunc> = eligible
        .into_iter()
        .filter(|f| selected_oids.contains(&f.oid))
        .collect();
    for f in topo_sort_funcs(&picked) {
        let secdef = proc_meta.get(&f.oid).map(|t| t.1).unwrap_or(false);
        emit_create_function(out, f, secdef, meta)?;
        emitted_func_oids.insert(f.oid);
    }
    Ok(true)
}

fn normalize_fk_def(def: &str) -> &str {
    def.strip_suffix(" NOT VALID").unwrap_or(def)
}

fn part_ancestor_depth(oid: u32, part_links: &HashMap<u32, MetaPartLink>) -> usize {
    let mut depth = 0usize;
    let mut cur = oid;
    while depth < 32
        && let Some(link) = part_links.get(&cur)
    {
        depth += 1;
        cur = link.parent_oid;
    }
    depth
}

/// Convert PG epoch days (since 2000-01-01) to civil `(year, month, day)`.
fn civil_from_pg_days(pg_days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days uses Unix epoch (1970-01-01). 2000-01-01 = Unix day 10957.
    let z = pg_days + 10_957 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

fn format_pg_date(days: i32) -> String {
    if days == i32::MAX {
        return String::from("infinity");
    }
    if days == i32::MIN {
        return String::from("-infinity");
    }
    let (y, m, d) = civil_from_pg_days(i64::from(days));
    if y <= 0 {
        format!("{:04}-{m:02}-{d:02} BC", 1 - y)
    } else {
        format!("{y:04}-{m:02}-{d:02}")
    }
}

fn format_pg_timestamp(us: i64) -> String {
    if us == i64::MAX {
        return String::from("infinity");
    }
    if us == i64::MIN {
        return String::from("-infinity");
    }
    let micros_per_day = 86_400_000_000i64;
    let days = us.div_euclid(micros_per_day);
    let rem = us.rem_euclid(micros_per_day);
    let secs = rem / 1_000_000;
    let frac = rem % 1_000_000;
    let hh = secs / 3600;
    let mm = (secs / 60) % 60;
    let ss = secs % 60;
    let date = format_pg_date(days as i32);
    if frac == 0 {
        format!("{date} {hh:02}:{mm:02}:{ss:02}+00")
    } else {
        let frac_str = format!("{frac:06}");
        let trimmed = frac_str.trim_end_matches('0');
        format!("{date} {hh:02}:{mm:02}:{ss:02}.{trimmed}+00")
    }
}

fn format_meta_val_sql(v: &MetaVal) -> String {
    match v {
        MetaVal::Null => String::from("NULL"),
        MetaVal::Bool(b) => String::from(if *b { "true" } else { "false" }),
        MetaVal::Int(n) => n.to_string(),
        MetaVal::Float(f) => format!("{f}"),
        MetaVal::Text(s)
        | MetaVal::Jsonb(s)
        | MetaVal::Enum(s)
        | MetaVal::Range(s)
        | MetaVal::Inet(s) => quote_sql_literal(s),
        MetaVal::Numeric(s) => s.clone(),
        MetaVal::Date(d) => quote_sql_literal(&format_pg_date(*d)),
        MetaVal::Timestamp(us) => quote_sql_literal(&format_pg_timestamp(*us)),
        MetaVal::Bytes(bs) => {
            let mut hex = String::with_capacity(4 + bs.len() * 2);
            hex.push_str("'\\x");
            for b in bs {
                let _ = write!(hex, "{b:02x}");
            }
            hex.push('\'');
            hex
        }
        MetaVal::Uuid(bs) => {
            let mut s = String::with_capacity(38);
            s.push('\'');
            for (i, b) in bs.iter().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) {
                    s.push('-');
                }
                let _ = write!(s, "{b:02x}");
            }
            s.push('\'');
            s
        }
        MetaVal::Vector(vs) => {
            let mut s = String::from("'[");
            for (i, f) in vs.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                let _ = write!(s, "{f}");
            }
            s.push_str("]'");
            s
        }
        MetaVal::Interval(months, days, us) => {
            quote_sql_literal(&format!("{months} mon {days} day {us} us"))
        }
        MetaVal::Array(items) => {
            let mut s = String::from("ARRAY[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    s.push_str(", ");
                }
                s.push_str(&format_meta_val_sql(item));
            }
            s.push(']');
            s
        }
    }
}

fn pg_builtin_type_name(oid: u32, typmod: i32, meta: &ImageMeta) -> String {
    if let Some(ut_sql) = resolve_user_type_sql(oid, meta) {
        return ut_sql;
    }
    match oid {
        16 => String::from("boolean"),
        17 => String::from("bytea"),
        18 => String::from("\"char\""),
        19 => String::from("name"),
        20 => String::from("bigint"),
        21 => String::from("smallint"),
        23 => String::from("integer"),
        25 => String::from("text"),
        26 => String::from("oid"),
        114 => String::from("json"),
        600 => String::from("point"),
        601 => String::from("lseg"),
        602 => String::from("path"),
        603 => String::from("box"),
        604 => String::from("polygon"),
        628 => String::from("line"),
        629 => String::from("line[]"),
        650 => String::from("cidr"),
        651 => String::from("cidr[]"),
        700 => String::from("real"),
        701 => String::from("double precision"),
        718 => String::from("circle"),
        719 => String::from("circle[]"),
        774 => String::from("macaddr8"),
        775 => String::from("macaddr8[]"),
        790 => String::from("money"),
        791 => String::from("money[]"),
        829 => String::from("macaddr"),
        869 => String::from("inet"),
        1000 => String::from("boolean[]"),
        1005 => String::from("smallint[]"),
        1007 => String::from("integer[]"),
        1009 => String::from("text[]"),
        1015 => String::from("character varying[]"),
        1016 => String::from("bigint[]"),
        1017 => String::from("point[]"),
        1018 => String::from("lseg[]"),
        1019 => String::from("path[]"),
        1020 => String::from("box[]"),
        1021 => String::from("real[]"),
        1022 => String::from("double precision[]"),
        1027 => String::from("polygon[]"),
        1040 => String::from("macaddr[]"),
        1041 => String::from("inet[]"),
        1043 => {
            if typmod > 0 {
                format!("character varying({typmod})")
            } else {
                String::from("character varying")
            }
        }
        1082 => String::from("date"),
        1083 => String::from("time without time zone"),
        1114 => String::from("timestamp without time zone"),
        1184 => String::from("timestamp with time zone"),
        1186 => String::from("interval"),
        1560 => {
            if typmod > 0 {
                format!("bit({typmod})")
            } else {
                String::from("bit")
            }
        }
        1561 => String::from("bit[]"),
        1562 => {
            if typmod > 0 {
                format!("bit varying({typmod})")
            } else {
                String::from("bit varying")
            }
        }
        1563 => String::from("bit varying[]"),
        1700 => {
            if typmod > 0 {
                let raw = typmod - 4;
                let prec = (raw >> 16) & 0xffff;
                let scale = raw & 0xffff;
                format!("numeric({prec},{scale})")
            } else {
                String::from("numeric")
            }
        }
        2249 => String::from("record"),
        2278 => String::from("void"),
        2279 => String::from("trigger"),
        2950 => String::from("uuid"),
        2951 => String::from("uuid[]"),
        3614 => String::from("tsvector"),
        3615 => String::from("tsquery"),
        3802 => String::from("jsonb"),
        3807 => String::from("jsonb[]"),
        3904 => String::from("int4range"),
        3905 => String::from("int4range[]"),
        3906 => String::from("numrange"),
        3907 => String::from("numrange[]"),
        3908 => String::from("tsrange"),
        3909 => String::from("tsrange[]"),
        3910 => String::from("tstzrange"),
        3911 => String::from("tstzrange[]"),
        3912 => String::from("daterange"),
        3913 => String::from("daterange[]"),
        3926 => String::from("int8range"),
        3927 => String::from("int8range[]"),
        4451 => String::from("int4multirange"),
        4532 => String::from("nummultirange"),
        4533 => String::from("tsmultirange"),
        4534 => String::from("tstzmultirange"),
        4535 => String::from("datemultirange"),
        4536 => String::from("int8multirange"),
        6150 => String::from("int4multirange[]"),
        6151 => String::from("nummultirange[]"),
        6152 => String::from("tsmultirange[]"),
        6153 => String::from("tstzmultirange[]"),
        6155 => String::from("datemultirange[]"),
        6157 => String::from("int8multirange[]"),
        16385 => {
            if typmod > 0 {
                format!("vector({typmod})")
            } else {
                String::from("vector")
            }
        }
        16386 => String::from("citext"),
        16387 => String::from("citext[]"),
        16400 => String::from("hstore"),
        16401 => String::from("hstore[]"),
        16402 => String::from("ltree"),
        16403 => String::from("ltree[]"),
        16404 => String::from("lquery"),
        16405 => String::from("lquery[]"),
        16406 => String::from("ltxtquery"),
        16407 => String::from("ltxtquery[]"),
        other => meta
            .tables
            .get(&other)
            .map(|t| qualify_ident(&t.schema, &t.name))
            .unwrap_or_else(|| String::from("text")),
    }
}

fn parse_pg_text_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        return Vec::new();
    };
    if inner.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escape = false;
    for ch in inner.chars() {
        if escape {
            cur.push(ch);
            escape = false;
        } else if ch == '\\' && in_quotes {
            escape = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ',' && !in_quotes {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    out.push(cur);
    out
}

fn priv_mask_to_words(mask: u32) -> Vec<&'static str> {
    const MAP: [(u32, &str); 10] = [
        (PRIV_SELECT, "SELECT"),
        (PRIV_INSERT, "INSERT"),
        (PRIV_UPDATE, "UPDATE"),
        (PRIV_DELETE, "DELETE"),
        (PRIV_TRUNCATE, "TRUNCATE"),
        (PRIV_REFERENCES, "REFERENCES"),
        (PRIV_TRIGGER, "TRIGGER"),
        (PRIV_USAGE, "USAGE"),
        (PRIV_CREATE, "CREATE"),
        (PRIV_EXECUTE, "EXECUTE"),
    ];
    let mut words = Vec::new();
    for (bit, name) in MAP {
        if (mask & bit) != 0 {
            words.push(name);
        }
    }
    words
}

fn emit_grant_lines(
    out: &mut String,
    target: &str,
    grantee: &str,
    privs: u32,
    grantable: u32,
) {
    let plain = privs & !grantable;
    if plain != 0 {
        let words = priv_mask_to_words(plain);
        if !words.is_empty() {
            let _ = writeln!(out, "GRANT {} ON {target} TO {grantee};", words.join(", "));
        }
    }
    if grantable != 0 {
        let words = priv_mask_to_words(grantable);
        if !words.is_empty() {
            let _ = writeln!(
                out,
                "GRANT {} ON {target} TO {grantee} WITH GRANT OPTION;",
                words.join(", ")
            );
        }
    }
}

fn emit_column_grant_lines(
    out: &mut String,
    table_target: &str,
    col_name: &str,
    grantee: &str,
    privs: u32,
    grantable: u32,
) {
    let qcol = quote_ident(col_name);
    let plain = (privs & !grantable) & PRIVS_COLUMN;
    if plain != 0 {
        let clauses: Vec<String> = priv_mask_to_words(plain)
            .into_iter()
            .map(|w| format!("{w} ({qcol})"))
            .collect();
        if !clauses.is_empty() {
            let _ = writeln!(
                out,
                "GRANT {} ON {table_target} TO {grantee};",
                clauses.join(", ")
            );
        }
    }
    let with_opt = grantable & PRIVS_COLUMN;
    if with_opt != 0 {
        let clauses: Vec<String> = priv_mask_to_words(with_opt)
            .into_iter()
            .map(|w| format!("{w} ({qcol})"))
            .collect();
        if !clauses.is_empty() {
            let _ = writeln!(
                out,
                "GRANT {} ON {table_target} TO {grantee} WITH GRANT OPTION;",
                clauses.join(", ")
            );
        }
    }
}

fn format_fdw_options(raw_arr: Option<&str>) -> String {
    let Some(raw) = raw_arr else {
        return String::new();
    };
    let items = parse_pg_text_array(raw);
    let mut parts = Vec::new();
    for item in items {
        if let Some((k, v)) = item.split_once('=') {
            parts.push(format!("{} {}", fmt_ident(k), quote_sql_literal(v)));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" OPTIONS ({})", parts.join(", "))
    }
}

fn seq_type_bounds(typid: u32) -> (i64, i64) {
    match typid {
        21 => (i64::from(i16::MIN), i64::from(i16::MAX)),
        23 => (i64::from(i32::MIN), i64::from(i32::MAX)),
        _ => (i64::MIN, i64::MAX),
    }
}

fn format_seq_options(seq: &SeqMeta, include_as: bool) -> String {
    let mut opts = String::new();
    if include_as {
        match seq.typid {
            21 => opts.push_str(" AS smallint"),
            23 => opts.push_str(" AS integer"),
            _ => {}
        }
    }
    let (tmin, tmax) = seq_type_bounds(seq.typid);
    let def_min = if seq.increment > 0 { 1 } else { tmin };
    let def_max = if seq.increment > 0 { tmax } else { -1 };
    let def_start = if seq.increment > 0 { seq.min_val } else { seq.max_val };
    if seq.increment != 1 {
        let _ = write!(opts, " INCREMENT BY {}", seq.increment);
    }
    if seq.min_val != def_min {
        let _ = write!(opts, " MINVALUE {}", seq.min_val);
    }
    if seq.max_val != def_max {
        let _ = write!(opts, " MAXVALUE {}", seq.max_val);
    }
    if seq.start != def_start {
        let _ = write!(opts, " START WITH {}", seq.start);
    }
    if seq.cache != 1 {
        let _ = write!(opts, " CACHE {}", seq.cache);
    }
    if seq.cycle {
        opts.push_str(" CYCLE");
    }
    opts
}

fn format_function_identity_args(f: &MetaFunc, meta: &ImageMeta) -> String {
    let mut parts = Vec::with_capacity(f.arg_oids.len());
    for i in 0..f.arg_oids.len() {
        let mode = f.arg_modes.get(i).copied().unwrap_or(0);
        if !f.is_proc && mode == ARG_OUT {
            continue;
        }
        let mut p = String::new();
        match mode {
            ARG_OUT => p.push_str("OUT "),
            ARG_INOUT => p.push_str("INOUT "),
            ARG_VARIADIC => p.push_str("VARIADIC "),
            _ => {}
        }
        let is_row = f.arg_is_row.get(i).copied().unwrap_or(false);
        let ty = if is_row {
            meta.tables
                .get(&f.arg_oids[i])
                .map(|t| qualify_ident(&t.schema, &t.name))
                .unwrap_or_else(|| String::from("record"))
        } else {
            pg_builtin_type_name(f.arg_oids[i], -1, meta)
        };
        p.push_str(&ty);
        parts.push(p);
    }
    parts.join(", ")
}

fn dump_database_sql(
    engine: &Engine,
    db_name: &str,
    mode: DumpMode,
) -> Result<String, Box<dyn std::error::Error>> {
    const NS_USER_FILTER: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') \
         AND n.nspname NOT LIKE 'pg_temp%' \
         AND n.nspname NOT LIKE 'pg_toast_temp%'";
    const SCHEMA_VIEW_FILTER: &str = "schemaname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') \
         AND schemaname NOT LIKE 'pg_temp%' \
         AND schemaname NOT LIKE 'pg_toast_temp%'";

    // 1. Verify target database exists via `pg_database` before connecting to it.
    let mut admin = LocalSession::connect(engine, "postgres", "postgres")?;
    let dbs = admin.query("SELECT datname FROM pg_database ORDER BY datname")?;
    let exists = dbs
        .iter()
        .any(|r| r.first().and_then(|c| c.as_deref()) == Some(db_name));
    if !exists {
        return Err(format!("dump: database '{db_name}' does not exist").into());
    }
    drop(admin);

    // 2. Capture supplemental image metadata + open in-process Session against `db_name`.
    let image = engine.dump_image()?;
    let meta = parse_image_meta(&image, db_name)?;
    drop(image);

    let mut sess = LocalSession::connect(engine, "postgres", db_name)?;

    // Query catalog metadata over the in-process Session across ALL user schemas.
    let schema_rows = sess.query(&format!(
        "SELECT n.oid, n.nspname, n.nspowner \
         FROM pg_namespace n \
         WHERE {NS_USER_FILTER} \
         ORDER BY n.nspname"
    ))?;
    let ext_rows = sess.query("SELECT oid, extname FROM pg_extension ORDER BY extname")?;
    let enum_rows = sess.query(&format!(
        "SELECT t.oid, n.nspname, t.typname, e.enumlabel \
         FROM pg_type t \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         JOIN pg_enum e ON e.enumtypid = t.oid \
         WHERE {NS_USER_FILTER} AND t.typtype = 'e' \
         ORDER BY n.nspname, t.typname, e.enumsortorder"
    ))?;
    let class_rows = sess.query(&format!(
        "SELECT c.oid, n.nspname, c.relname, c.relkind, c.relispartition, c.relowner, \
                c.relrowsecurity, c.relforcerowsecurity, c.relispopulated \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE {NS_USER_FILTER} AND c.relkind IN ('r', 'p', 'S', 'v', 'm', 'f') \
         ORDER BY c.oid"
    ))?;
    let attr_rows = sess.query(
        "SELECT a.attrelid, a.attnum, a.attname, a.atttypid, a.atttypmod, \
                format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attgenerated, \
                d.adbin, a.attidentity, a.attcollation, a.attislocal \
         FROM pg_attribute a \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY a.attrelid, a.attnum",
    )?;
    let seq_rows = sess.query(
        "SELECT seqrelid, seqtypid, seqstart, seqincrement, seqmax, seqmin, seqcache, seqcycle \
         FROM pg_sequence ORDER BY seqrelid",
    )?;
    let seq_state_rows = sess.query(
        "SELECT schemaname, sequencename, last_value FROM pg_sequences",
    )?;
    let seq_dep_rows = sess.query(
        "SELECT objid, refobjid, refobjsubid \
         FROM pg_depend \
         WHERE classid = 1259 AND refclassid = 1259 AND deptype = 'a' AND refobjsubid > 0 \
         ORDER BY objid",
    )?;
    let idx_rows = sess.query(
        "SELECT c.oid, c.relname, i.indrelid, i.indisunique, i.indisprimary \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         ORDER BY i.indrelid, c.relname",
    )?;
    let policy_rows = sess.query(&format!(
        "SELECT schemaname, tablename, policyname, permissive, roles, cmd, qual, with_check \
         FROM pg_policies \
         WHERE {SCHEMA_VIEW_FILTER} \
         ORDER BY schemaname, tablename, policyname"
    ))?;
    let rule_rows = sess.query(&format!(
        "SELECT schemaname, tablename, rulename, definition \
         FROM pg_rules \
         WHERE {SCHEMA_VIEW_FILTER} \
         ORDER BY schemaname, tablename, rulename"
    ))?;
    let trig_oid_rows = sess.query("SELECT oid, tgrelid, tgname FROM pg_trigger ORDER BY oid")?;
    let role_rows = sess.query(
        "SELECT oid, rolname, rolsuper, rolinherit, rolcreaterole, rolcreatedb, \
                rolcanlogin, rolbypassrls, rolconnlimit \
         FROM pg_roles ORDER BY oid",
    )?;
    let member_rows = sess.query(
        "SELECT r1.rolname, r2.rolname, m.admin_option \
         FROM pg_auth_members m \
         JOIN pg_roles r1 ON r1.oid = m.roleid \
         JOIN pg_roles r2 ON r2.oid = m.member \
         ORDER BY r1.rolname, r2.rolname",
    )?;
    let proc_rows = sess.query(
        "SELECT p.oid, p.proowner, p.prosecdef \
         FROM pg_proc p \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM pg_depend d \
             WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e' \
         ) \
         ORDER BY p.oid",
    )?;
    let all_coll_rows = sess.query(
        "SELECT c.oid, n.nspname, c.collname, c.collprovider, c.collisdeterministic, \
                c.collcollate, c.colliculocale \
         FROM pg_collation c JOIN pg_namespace n ON n.oid = c.collnamespace \
         ORDER BY n.nspname, c.collname",
    )?;
    let desc_rows = sess.query(
        "SELECT classoid, objoid, objsubid, description \
         FROM pg_description ORDER BY classoid, objoid, objsubid",
    )?;
    let fdw_rows = sess.query(
        "SELECT oid, fdwname, fdwowner, fdwoptions FROM pg_foreign_data_wrapper ORDER BY fdwname",
    )?;
    let srv_rows = sess.query(
        "SELECT s.oid, s.srvname, s.srvowner, s.srvfdw, s.srvtype, s.srvversion, s.srvoptions \
         FROM pg_foreign_server s ORDER BY s.srvname",
    )?;
    let um_rows = sess.query(
        "SELECT srvname, umuser, usename, umoptions \
         FROM pg_user_mappings ORDER BY srvname, usename",
    )?;
    let ft_rows = sess.query(
        "SELECT ftrelid, ftserver, ftoptions FROM pg_foreign_table ORDER BY ftrelid",
    )?;

    // Query constraint and view definitions with empty `search_path` so cross-schema FK targets
    // and unqualified table references inside views/matviews are schema-qualified by the engine.
    sess.query("SET search_path = ''")?;
    let con_rows = sess.query(
        "SELECT oid, conname, contype, conrelid, confrelid, contypid, \
                pg_catalog.pg_get_constraintdef(oid) \
         FROM pg_catalog.pg_constraint \
         ORDER BY conrelid, contype, conname",
    )?;
    let viewdef_rows = sess.query(&format!(
        "SELECT c.oid, pg_catalog.pg_get_viewdef(c.oid) \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE {NS_USER_FILTER} AND c.relkind IN ('v', 'm') \
         ORDER BY c.oid"
    ))?;
    sess.query("RESET search_path")?;

    let mut schemas: Vec<SchemaInfo> = Vec::with_capacity(schema_rows.len());
    let mut schema_by_oid: HashMap<u32, String> = HashMap::new();
    for r in &schema_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        let name = cell_req(r, 1)?.to_owned();
        let owner: u32 = cell_req(r, 2)?.parse()?;
        schema_by_oid.insert(oid, name.clone());
        schemas.push(SchemaInfo { name, owner });
    }

    let mut ext_by_oid: HashMap<u32, String> = HashMap::new();
    let mut ext_names_set: HashSet<String> = HashSet::new();
    for r in &ext_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        let name = cell_req(r, 1)?.to_owned();
        ext_names_set.insert(name.clone());
        ext_by_oid.insert(oid, name);
    }

    let mut rels_by_oid: HashMap<u32, RelInfo> = HashMap::new();
    for r in &class_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        rels_by_oid.insert(
            oid,
            RelInfo {
                oid,
                schema: cell_req(r, 1)?.to_owned(),
                name: cell_req(r, 2)?.to_owned(),
                kind: cell_req(r, 3)?.to_owned(),
                is_partition: cell_req(r, 4)? == "t",
                owner: cell_req(r, 5)?.parse()?,
                rls: cell_req(r, 6)? == "t",
                force_rls: cell_req(r, 7)? == "t",
                is_populated: cell_req(r, 8)? == "t",
            },
        );
    }

    let mut attrs_by_rel: HashMap<u32, Vec<AttrInfo>> = HashMap::new();
    for r in &attr_rows {
        let relid: u32 = cell_req(r, 0)?.parse()?;
        attrs_by_rel.entry(relid).or_default().push(AttrInfo {
            attnum: cell_req(r, 1)?.parse()?,
            name: cell_req(r, 2)?.to_owned(),
            type_oid: cell_req(r, 3)?.parse()?,
            type_text: cell_req(r, 5)?.to_owned(),
            not_null: cell_req(r, 6)? == "t",
            generated: cell_req(r, 7)? == "s",
            default_expr: r.get(8).and_then(|v| v.clone()),
            identity: cell_req(r, 9)?.to_owned(),
            collation_oid: cell_req(r, 10)?.parse().unwrap_or(0),
            is_local: cell_req(r, 11)? == "t",
        });
    }

    let mut seq_metas: HashMap<u32, SeqMeta> = HashMap::new();
    for r in &seq_rows {
        let relid: u32 = cell_req(r, 0)?.parse()?;
        seq_metas.insert(
            relid,
            SeqMeta {
                typid: cell_req(r, 1)?.parse()?,
                start: cell_req(r, 2)?.parse()?,
                increment: cell_req(r, 3)?.parse()?,
                max_val: cell_req(r, 4)?.parse()?,
                min_val: cell_req(r, 5)?.parse()?,
                cache: cell_req(r, 6)?.parse()?,
                cycle: cell_req(r, 7)? == "t",
            },
        );
    }
    let mut seq_last_vals: HashMap<(String, String), Option<i64>> = HashMap::new();
    for r in &seq_state_rows {
        let sc = cell_req(r, 0)?.to_owned();
        let sn = cell_req(r, 1)?.to_owned();
        let lv = r
            .get(2)
            .and_then(|v| v.as_deref())
            .and_then(|s| s.parse::<i64>().ok());
        seq_last_vals.insert((sc, sn), lv);
    }
    let mut seq_owned_by: HashMap<u32, (u32, i32)> = HashMap::new();
    for r in &seq_dep_rows {
        let soid: u32 = cell_req(r, 0)?.parse()?;
        let toid: u32 = cell_req(r, 1)?.parse()?;
        let attnum: i32 = cell_req(r, 2)?.parse()?;
        seq_owned_by.insert(soid, (toid, attnum));
    }

    // Sequences automatically created for `GENERATED ... AS IDENTITY` columns.
    let mut identity_seq_oids: HashSet<u32> = HashSet::new();
    for (&toid, cols) in &attrs_by_rel {
        if let Some(mt) = meta.tables.get(&toid) {
            for col in cols {
                if (col.identity == "a" || col.identity == "d") && col.attnum > 0
                    && let Some(mcol) = mt.cols.get((col.attnum - 1) as usize)
                    && mcol.default_seq != 0
                {
                    identity_seq_oids.insert(mcol.default_seq);
                }
            }
        }
    }

    let mut collations_by_oid: HashMap<u32, (String, String)> = HashMap::new();
    let mut user_colls: Vec<(String, String, String, bool, String)> = Vec::new();
    for r in &all_coll_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        let ns = cell_req(r, 1)?.to_owned();
        let cname = cell_req(r, 2)?.to_owned();
        collations_by_oid.insert(oid, (ns.clone(), cname.clone()));
        if ns != "pg_catalog"
            && ns != "information_schema"
            && ns != "pg_toast"
            && !ns.starts_with("pg_temp")
            && !ns.starts_with("pg_toast_temp")
        {
            let prov = if cell_req(r, 3)? == "i" { "icu" } else { "libc" };
            let det = cell_req(r, 4)? == "t";
            let loc = r
                .get(6)
                .and_then(|v| v.as_deref())
                .or_else(|| r.get(5).and_then(|v| v.as_deref()))
                .unwrap_or("und")
                .to_owned();
            user_colls.push((ns, cname, prov.to_owned(), det, loc));
        }
    }

    let mut cons_by_rel: HashMap<u32, Vec<ConInfo>> = HashMap::new();
    let mut cons_by_oid: HashMap<u32, (u32, String)> = HashMap::new();
    let mut dom_cons: HashMap<u32, Vec<(String, String)>> = HashMap::new();
    let mut fk_cons: Vec<ConInfo> = Vec::new();
    for r in &con_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        let name = cell_req(r, 1)?.to_owned();
        let contype = cell_req(r, 2)?.to_owned();
        let relid: u32 = cell_req(r, 3)?.parse()?;
        let typid: u32 = cell_req(r, 5)?.parse().unwrap_or(0);
        let def = cell_req(r, 6)?.to_owned();
        if relid != 0 {
            cons_by_oid.insert(oid, (relid, name.clone()));
            let con = ConInfo {
                name,
                contype,
                relid,
                def,
            };
            if con.contype == "f" {
                fk_cons.push(con);
            } else {
                cons_by_rel.entry(con.relid).or_default().push(con);
            }
        } else if typid != 0 && !def.is_empty() {
            dom_cons.entry(typid).or_default().push((name, def));
        }
    }

    let mut view_defs_by_oid: HashMap<u32, String> = HashMap::new();
    for r in &viewdef_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        let raw = cell_req(r, 1)?;
        let cleaned = raw.trim().trim_end_matches(';').trim().to_owned();
        view_defs_by_oid.insert(oid, cleaned);
    }

    let mut trigs_by_oid: HashMap<u32, (u32, String)> = HashMap::new();
    for r in &trig_oid_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        let relid: u32 = cell_req(r, 1)?.parse()?;
        let tgname = cell_req(r, 2)?.to_owned();
        trigs_by_oid.insert(oid, (relid, tgname));
    }

    let mut role_names: HashMap<u32, String> = HashMap::new();
    for r in &role_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        role_names.insert(oid, cell_req(r, 1)?.to_owned());
    }
    let role_passwords: HashMap<u32, &str> = meta
        .roles
        .iter()
        .map(|r| (r.oid, r.password.as_str()))
        .collect();

    let mut proc_meta: HashMap<u32, (u32, bool)> = HashMap::new();
    for r in &proc_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        let owner: u32 = cell_req(r, 1)?.parse()?;
        let secdef = cell_req(r, 2)? == "t";
        proc_meta.insert(oid, (owner, secdef));
    }

    let mut fdw_name_by_oid: HashMap<u32, String> = HashMap::new();
    for r in &fdw_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        fdw_name_by_oid.insert(oid, cell_req(r, 1)?.to_owned());
    }
    let mut srv_name_by_oid: HashMap<u32, String> = HashMap::new();
    for r in &srv_rows {
        let oid: u32 = cell_req(r, 0)?.parse()?;
        srv_name_by_oid.insert(oid, cell_req(r, 1)?.to_owned());
    }
    let mut ft_by_relid: HashMap<u32, (String, Option<String>)> = HashMap::new();
    for r in &ft_rows {
        let relid: u32 = cell_req(r, 0)?.parse()?;
        let srvid: u32 = cell_req(r, 1)?.parse()?;
        if let Some(sname) = srv_name_by_oid.get(&srvid) {
            ft_by_relid.insert(relid, (sname.clone(), r.get(2).and_then(|v| v.clone())));
        }
    }

    let mut all_funcs: Vec<&MetaFunc> = meta.functions.iter().collect();
    all_funcs.sort_by(|a, b| {
        a.schema
            .cmp(&b.schema)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.oid.cmp(&b.oid))
    });
    let mut emitted_func_oids: HashSet<u32> = HashSet::new();
    let non_seq_rel_names: HashSet<String> = rels_by_oid
        .values()
        .filter(|r| r.kind != "S")
        .map(|r| r.name.to_ascii_lowercase())
        .collect();

    let mut out = String::new();
    writeln!(out, "-- Bloodgres SQL dump")?;
    writeln!(out, "-- Database: {db_name}")?;
    writeln!(out, "SET client_encoding = 'UTF8';")?;
    writeln!(out, "SET standard_conforming_strings = on;")?;
    writeln!(out)?;

    // --- SCHEMA PRE-DATA ---
    if mode != DumpMode::DataOnly {
        // 1. Extensions
        for r in &ext_rows {
            let ext = cell_req(r, 1)?;
            // Earlier versions recorded extensions they did not have. Restoring one would fail.
            if check_extensions(&[ext.to_owned()]).is_err() {
                eprintln!("bloodgres: warning: extension {ext:?} is not available and was left out");
                writeln!(out, "-- Extension {ext:?} is not available and was left out")?;
                continue;
            }
            writeln!(out, "CREATE EXTENSION IF NOT EXISTS {};", quote_ident(ext))?;
        }
        if !ext_rows.is_empty() {
            writeln!(out)?;
        }

        // 2. Non-default Roles & Memberships
        let mut custom_roles: Vec<_> = role_rows
            .iter()
            .filter_map(|r| {
                let oid: u32 = cell_req(r, 0).ok()?.parse().ok()?;
                let name = cell_req(r, 1).ok()?.to_owned();
                if oid == ROLE_POSTGRES_OID {
                    None
                } else {
                    Some((oid, name, r))
                }
            })
            .collect();
        custom_roles.sort_by(|a, b| a.1.cmp(&b.1));
        for (oid, name, r) in &custom_roles {
            let superuser = cell_req(r, 2)? == "t";
            let inherit = cell_req(r, 3)? == "t";
            let createrole = cell_req(r, 4)? == "t";
            let createdb = cell_req(r, 5)? == "t";
            let login = cell_req(r, 6)? == "t";
            let bypassrls = cell_req(r, 7)? == "t";
            let conn_limit: i32 = cell_req(r, 8)?.parse()?;
            write!(
                out,
                "CREATE ROLE {} WITH {} {} {} {} {} {}",
                quote_ident(name),
                if superuser { "SUPERUSER" } else { "NOSUPERUSER" },
                if inherit { "INHERIT" } else { "NOINHERIT" },
                if createrole { "CREATEROLE" } else { "NOCREATEROLE" },
                if createdb { "CREATEDB" } else { "NOCREATEDB" },
                if login { "LOGIN" } else { "NOLOGIN" },
                if bypassrls { "BYPASSRLS" } else { "NOBYPASSRLS" },
            )?;
            if conn_limit != -1 {
                write!(out, " CONNECTION LIMIT {conn_limit}")?;
            }
            if let Some(pw) = role_passwords.get(oid)
                && !pw.is_empty()
            {
                write!(out, " PASSWORD {}", quote_sql_literal(pw))?;
            }
            writeln!(out, ";")?;
        }
        for r in &member_rows {
            let group = cell_req(r, 0)?;
            let member = cell_req(r, 1)?;
            let admin = cell_req(r, 2)? == "t";
            writeln!(
                out,
                "GRANT {} TO {}{};",
                quote_ident(group),
                quote_ident(member),
                if admin { " WITH ADMIN OPTION" } else { "" }
            )?;
        }
        if !custom_roles.is_empty() || !member_rows.is_empty() {
            writeln!(out)?;
        }

        // 2a. User Schemas (all non-system schemas other than `public`, plus non-default owners)
        let mut emitted_schema = false;
        for sc in &schemas {
            if sc.name != "public" {
                writeln!(out, "CREATE SCHEMA {};", fmt_ident(&sc.name))?;
                emitted_schema = true;
            }
            if sc.owner != ROLE_POSTGRES_OID
                && let Some(owner_name) = role_names.get(&sc.owner)
            {
                writeln!(
                    out,
                    "ALTER SCHEMA {} OWNER TO {};",
                    fmt_ident(&sc.name),
                    quote_ident(owner_name)
                )?;
                emitted_schema = true;
            }
        }
        if emitted_schema {
            writeln!(out)?;
        }

        // 2b. User-defined Collations across all user schemas
        for (ns, cname, prov, det, loc) in &user_colls {
            writeln!(
                out,
                "CREATE COLLATION {} (provider = {}, locale = {}, deterministic = {});",
                qualify_ident(ns, cname),
                prov,
                quote_sql_literal(loc),
                if *det { "true" } else { "false" }
            )?;
        }
        if !user_colls.is_empty() {
            writeln!(out)?;
        }

        // 3. Custom Enum Types across all user schemas
        let mut enums: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for r in &enum_rows {
            let ns = cell_req(r, 1)?.to_owned();
            let tname = cell_req(r, 2)?.to_owned();
            let label = cell_req(r, 3)?.to_owned();
            enums.entry((ns, tname)).or_default().push(label);
        }
        for ((ns, tname), labels) in &enums {
            let vals: Vec<String> = labels.iter().map(|l| quote_sql_literal(l)).collect();
            writeln!(
                out,
                "CREATE TYPE {} AS ENUM ({});",
                qualify_ident(ns, tname),
                vals.join(", ")
            )?;
        }
        if !enums.is_empty() {
            writeln!(out)?;
        }

        // 3b. Composite Types, Custom Ranges & Domains across all user schemas (dependency-ordered)
        let comp_rows = sess.query(&format!(
            "SELECT t.oid, n.nspname, t.typname, a.attname, a.atttypid, \
                    format_type(a.atttypid, a.atttypmod) \
             FROM pg_type t \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             JOIN pg_class c ON c.oid = t.typrelid \
             JOIN pg_attribute a ON a.attrelid = t.typrelid \
             WHERE {NS_USER_FILTER} AND t.typtype = 'c' AND c.relkind = 'c' \
               AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY n.nspname, t.typname, t.oid, a.attnum"
        ))?;
        let rng_rows = sess.query(&format!(
            "SELECT t.oid, n.nspname, t.typname, r.rngsubtype, format_type(r.rngsubtype, -1), \
                    r.rngcollation, r.rngcanonical, r.rngsubdiff \
             FROM pg_type t \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             JOIN pg_range r ON r.rngtypid = t.oid \
             WHERE {NS_USER_FILTER} AND t.typtype = 'r' \
             ORDER BY n.nspname, t.typname, t.oid"
        ))?;
        let dom_rows = sess.query(&format!(
            "SELECT t.oid, n.nspname, t.typname, t.typbasetype, \
                    format_type(t.typbasetype, t.typtypmod), t.typnotnull, t.typdefault \
             FROM pg_type t \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE {NS_USER_FILTER} AND t.typtype = 'd' \
             ORDER BY n.nspname, t.typname, t.oid"
        ))?;

        let unwrap_type_dep = |oid: u32| -> u32 {
            if let Some(ut) = meta.user_types.get(&oid)
                && ut.typtype == "b"
                && ut.typelem != 0
            {
                ut.typelem
            } else {
                oid
            }
        };

        struct TypeDdlEntry {
            oid: u32,
            schema: String,
            name: String,
            deps: Vec<u32>,
            ddl: String,
        }
        struct CompField {
            name: String,
            dep_oid: u32,
            type_sql: String,
        }

        // Collect all non-enum user types for dependency-ordered emission.
        let mut typed_ddls: Vec<TypeDdlEntry> = Vec::new();

        let mut comps: BTreeMap<(String, String, u32), Vec<CompField>> = BTreeMap::new();
        for r in &comp_rows {
            let oid: u32 = cell_req(r, 0)?.parse()?;
            let ns = cell_req(r, 1)?.to_owned();
            let tname = cell_req(r, 2)?.to_owned();
            let fname = cell_req(r, 3)?.to_owned();
            let foid: u32 = cell_req(r, 4)?.parse()?;
            let fty = format_type_with_schema(foid, cell_req(r, 5)?, &meta);
            comps.entry((ns, tname, oid)).or_default().push(CompField {
                name: fname,
                dep_oid: unwrap_type_dep(foid),
                type_sql: fty,
            });
        }
        for ((ns, tname, oid), fields) in &comps {
            let deps: Vec<u32> = fields.iter().map(|f| f.dep_oid).collect();
            let defs: Vec<String> = fields
                .iter()
                .map(|f| format!("{} {}", quote_ident(&f.name), f.type_sql))
                .collect();
            let ddl = format!(
                "CREATE TYPE {} AS ({});",
                qualify_ident(ns, tname),
                defs.join(", ")
            );
            typed_ddls.push(TypeDdlEntry {
                oid: *oid,
                schema: ns.clone(),
                name: tname.clone(),
                deps,
                ddl,
            });
        }

        for r in &rng_rows {
            let oid: u32 = cell_req(r, 0)?.parse()?;
            let ns = cell_req(r, 1)?.to_owned();
            let tname = cell_req(r, 2)?.to_owned();
            let sub_oid: u32 = cell_req(r, 3)?.parse()?;
            let sub_ty = format_type_with_schema(sub_oid, cell_req(r, 4)?, &meta);
            let coll_oid: u32 = cell_req(r, 5)?.parse().unwrap_or(0);
            let canon = cell_req(r, 6)?;
            let subdiff = cell_req(r, 7)?;
            let mut extra = String::new();
            if coll_oid != 0
                && coll_oid != 100
                && let Some((csc, cname)) = collations_by_oid.get(&coll_oid)
            {
                let c_sql = if csc == "pg_catalog" {
                    quote_ident(cname)
                } else {
                    qualify_ident(csc, cname)
                };
                let _ = write!(extra, ", COLLATION = {c_sql}");
            }
            if !canon.is_empty() && canon != "-" {
                let _ = write!(extra, ", CANONICAL = {canon}");
            }
            if !subdiff.is_empty() && subdiff != "-" {
                let _ = write!(extra, ", SUBTYPE_DIFF = {subdiff}");
            }
            let ddl = format!(
                "CREATE TYPE {} AS RANGE (SUBTYPE = {sub_ty}{extra});",
                qualify_ident(&ns, &tname)
            );
            typed_ddls.push(TypeDdlEntry {
                oid,
                schema: ns,
                name: tname,
                deps: vec![unwrap_type_dep(sub_oid)],
                ddl,
            });
        }

        for r in &dom_rows {
            let doid: u32 = cell_req(r, 0)?.parse()?;
            let ns = cell_req(r, 1)?.to_owned();
            let dname = cell_req(r, 2)?.to_owned();
            let base_oid: u32 = cell_req(r, 3)?.parse()?;
            let bty = format_type_with_schema(base_oid, cell_req(r, 4)?, &meta);
            let nn = if cell_req(r, 5)? == "t" { " NOT NULL" } else { "" };
            let def = r
                .get(6)
                .and_then(|v| v.as_deref())
                .map(|s| format!(" DEFAULT {s}"))
                .unwrap_or_default();
            let mut chks = String::new();
            if let Some(dcs) = dom_cons.get(&doid) {
                for (cname, cdef) in dcs {
                    let _ = write!(chks, " CONSTRAINT {} {cdef}", quote_ident(cname));
                }
            }
            let ddl = format!(
                "CREATE DOMAIN {} AS {bty}{def}{nn}{chks};",
                qualify_ident(&ns, &dname)
            );
            typed_ddls.push(TypeDdlEntry {
                oid: doid,
                schema: ns,
                name: dname,
                deps: vec![unwrap_type_dep(base_oid)],
                ddl,
            });
        }

        typed_ddls.sort_by(|a, b| {
            a.schema
                .cmp(&b.schema)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.oid.cmp(&b.oid))
        });
        let type_id_set: HashSet<u32> = typed_ddls.iter().map(|t| t.oid).collect();
        let mut placed_types: HashSet<u32> = HashSet::new();
        let mut emitted_types = false;
        while placed_types.len() < typed_ddls.len() {
            let mut progressed = false;
            for entry in &typed_ddls {
                if placed_types.contains(&entry.oid) {
                    continue;
                }
                if entry
                    .deps
                    .iter()
                    .all(|d| !type_id_set.contains(d) || placed_types.contains(d))
                {
                    // Emit any scalar functions referenced by range CANONICAL/SUBTYPE_DIFF or
                    // domain CHECK/DEFAULT before emitting the type/domain itself.
                    let _ = emit_referenced_scalar_funcs(
                        &mut out,
                        std::slice::from_ref(&entry.ddl),
                        &all_funcs,
                        &placed_types,
                        &non_seq_rel_names,
                        &proc_meta,
                        &meta,
                        &mut emitted_func_oids,
                    )?;
                    writeln!(out, "{}", entry.ddl)?;
                    placed_types.insert(entry.oid);
                    emitted_types = true;
                    progressed = true;
                }
            }
            if !progressed {
                for entry in &typed_ddls {
                    if placed_types.insert(entry.oid) {
                        let _ = emit_referenced_scalar_funcs(
                            &mut out,
                            std::slice::from_ref(&entry.ddl),
                            &all_funcs,
                            &placed_types,
                            &non_seq_rel_names,
                            &proc_meta,
                            &meta,
                            &mut emitted_func_oids,
                        )?;
                        writeln!(out, "{}", entry.ddl)?;
                        emitted_types = true;
                    }
                }
            }
        }
        if emitted_types {
            writeln!(out)?;
        }

        // 3c. Foreign Data Wrappers, Foreign Servers & User Mappings
        let mut emitted_fdw = false;
        for r in &fdw_rows {
            let fdwname = cell_req(r, 1)?;
            // Built-in extension wrappers are created automatically by CREATE EXTENSION.
            if ext_names_set.contains(fdwname) {
                continue;
            }
            let opts = format_fdw_options(r.get(3).and_then(|v| v.as_deref()));
            writeln!(
                out,
                "CREATE FOREIGN DATA WRAPPER {}{opts};",
                fmt_ident(fdwname)
            )?;
            emitted_fdw = true;
        }
        for r in &srv_rows {
            let srvname = cell_req(r, 1)?;
            let fdw_oid: u32 = cell_req(r, 3)?.parse()?;
            let Some(fdwname) = fdw_name_by_oid.get(&fdw_oid) else {
                continue;
            };
            let stype = r
                .get(4)
                .and_then(|v| v.as_deref())
                .filter(|s| !s.is_empty())
                .map(|s| format!(" TYPE {}", quote_sql_literal(s)))
                .unwrap_or_default();
            let sver = r
                .get(5)
                .and_then(|v| v.as_deref())
                .filter(|s| !s.is_empty())
                .map(|s| format!(" VERSION {}", quote_sql_literal(s)))
                .unwrap_or_default();
            let opts = format_fdw_options(r.get(6).and_then(|v| v.as_deref()));
            writeln!(
                out,
                "CREATE SERVER {}{stype}{sver} FOREIGN DATA WRAPPER {}{opts};",
                fmt_ident(srvname),
                fmt_ident(fdwname)
            )?;
            emitted_fdw = true;
        }
        for r in &um_rows {
            let srvname = cell_req(r, 0)?;
            let umuser: u32 = cell_req(r, 1)?.parse()?;
            let usename = cell_req(r, 2)?;
            let user_sql = if umuser == 0 || usename.eq_ignore_ascii_case("public") {
                String::from("PUBLIC")
            } else {
                quote_ident(usename)
            };
            let opts = format_fdw_options(r.get(3).and_then(|v| v.as_deref()));
            writeln!(
                out,
                "CREATE USER MAPPING FOR {user_sql} SERVER {}{opts};",
                fmt_ident(srvname)
            )?;
            emitted_fdw = true;
        }
        if emitted_fdw {
            writeln!(out)?;
        }

        // 4. Standalone Sequences across all user schemas (skip synthetic serial & identity seqs)
        let mut seqs: Vec<&RelInfo> = rels_by_oid
            .values()
            .filter(|r| {
                r.kind == "S"
                    && meta.tables.contains_key(&r.oid)
                    && !identity_seq_oids.contains(&r.oid)
            })
            .collect();
        seqs.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));
        for s in &seqs {
            let opts = if let Some(sm) = seq_metas.get(&s.oid) {
                format_seq_options(sm, true)
            } else {
                let start = meta.tables.get(&s.oid).map(|t| t.seq_start).unwrap_or(1);
                if start != 1 {
                    format!(" START WITH {start}")
                } else {
                    String::new()
                }
            };
            writeln!(
                out,
                "CREATE SEQUENCE {}{opts};",
                qualify_ident(&s.schema, &s.name)
            )?;
        }
        if !seqs.is_empty() {
            writeln!(out)?;
        }

        // 4b. Pre-table scalar functions referenced by table DEFAULT / CHECK / GENERATED /
        //     EXCLUDE / PARTITION BY expressions (emitted after sequences & types, before tables).
        let mut table_expr_seeds: Vec<String> = Vec::new();
        for (&toid, cols) in &attrs_by_rel {
            if !rels_by_oid
                .get(&toid)
                .is_some_and(|r| r.kind == "r" || r.kind == "p")
            {
                continue;
            }
            for col in cols {
                if let Some(expr) = &col.default_expr {
                    table_expr_seeds.push(expr.clone());
                }
            }
        }
        for (&toid, cons) in &cons_by_rel {
            if !rels_by_oid
                .get(&toid)
                .is_some_and(|r| r.kind == "r" || r.kind == "p")
            {
                continue;
            }
            for c in cons {
                if c.contype == "c" || c.contype == "x" {
                    table_expr_seeds.push(c.def.clone());
                }
            }
        }
        for spec in meta.part_specs.values() {
            for toks in &spec.key_exprs {
                if !toks.is_empty() {
                    table_expr_seeds.push(render_tokens(toks, true));
                }
            }
        }
        if emit_referenced_scalar_funcs(
            &mut out,
            &table_expr_seeds,
            &all_funcs,
            &placed_types,
            &non_seq_rel_names,
            &proc_meta,
            &meta,
            &mut emitted_func_oids,
        )? {
            writeln!(out)?;
        }

        // 5. Tables, Partitions, Inherited Tables & Foreign Tables in topological parent-before-child order
        let mut table_oids: Vec<u32> = rels_by_oid
            .values()
            .filter(|r| r.kind == "r" || r.kind == "p" || r.kind == "f")
            .map(|r| r.oid)
            .collect();
        table_oids.sort_by(|a, b| {
            let ra = &rels_by_oid[a];
            let rb = &rels_by_oid[b];
            ra.schema
                .cmp(&rb.schema)
                .then_with(|| ra.name.cmp(&rb.name))
        });

        let table_oid_set: HashSet<u32> = table_oids.iter().copied().collect();
        let mut ordered_tables: Vec<u32> = Vec::with_capacity(table_oids.len());
        let mut placed: HashSet<u32> = HashSet::new();
        while ordered_tables.len() < table_oids.len() {
            let mut progressed = false;
            for &oid in &table_oids {
                if placed.contains(&oid) {
                    continue;
                }
                let part_parent_ready = match meta.part_links.get(&oid) {
                    Some(link) => {
                        !table_oid_set.contains(&link.parent_oid)
                            || placed.contains(&link.parent_oid)
                    }
                    None => true,
                };
                let inh_parents_ready = match meta.inherits.get(&oid) {
                    Some(parents) => parents
                        .iter()
                        .all(|&(_, poid)| !table_oid_set.contains(&poid) || placed.contains(&poid)),
                    None => true,
                };
                if part_parent_ready && inh_parents_ready {
                    placed.insert(oid);
                    ordered_tables.push(oid);
                    progressed = true;
                }
            }
            if !progressed {
                for &oid in &table_oids {
                    if placed.insert(oid) {
                        ordered_tables.push(oid);
                    }
                }
            }
        }

        for &toid in &ordered_tables {
            let rel = &rels_by_oid[&toid];
            let qrel = qualify_ident(&rel.schema, &rel.name);

            // Foreign table (`relkind = 'f'`).
            if rel.kind == "f" {
                if let Some((srvname, ft_opts_raw)) = ft_by_relid.get(&toid) {
                    let cols = attrs_by_rel.get(&toid).map(Vec::as_slice).unwrap_or(&[]);
                    let mut items: Vec<String> = Vec::with_capacity(cols.len());
                    for col in cols {
                        let ty = format_type_with_schema(col.type_oid, &col.type_text, &meta);
                        let nn = if col.not_null { " NOT NULL" } else { "" };
                        items.push(format!("    {} {ty}{nn}", quote_ident(&col.name)));
                    }
                    let opts = format_fdw_options(ft_opts_raw.as_deref());
                    writeln!(out, "CREATE FOREIGN TABLE {qrel} (")?;
                    writeln!(out, "{}", items.join(",\n"))?;
                    writeln!(out, ") SERVER {}{opts};", fmt_ident(srvname))?;
                    writeln!(out)?;
                }
                continue;
            }

            let part_clause = format_partition_by_clause(toid, &meta, &attrs_by_rel);
            if rel.is_partition
                && let Some(link) = meta.part_links.get(&toid)
                && let Some(parent) = rels_by_oid.get(&link.parent_oid)
            {
                let bound = format_partition_bound(link);
                let qparent = qualify_ident(&parent.schema, &parent.name);
                writeln!(
                    out,
                    "CREATE TABLE {qrel} PARTITION OF {qparent} {bound}{part_clause};",
                )?;
                // Emit any child-local constraints not already inherited from any partition ancestor.
                let mut ancestor_defs: HashSet<(&str, &str)> = HashSet::new();
                let mut cur = toid;
                let mut hops = 0usize;
                while hops < 32
                    && let Some(plink) = meta.part_links.get(&cur)
                {
                    if let Some(pcs) = cons_by_rel.get(&plink.parent_oid) {
                        for c in pcs {
                            ancestor_defs.insert((c.contype.as_str(), c.def.as_str()));
                        }
                    }
                    cur = plink.parent_oid;
                    hops += 1;
                }
                if let Some(child_cons) = cons_by_rel.get(&toid) {
                    for c in child_cons {
                        if !ancestor_defs.contains(&(c.contype.as_str(), c.def.as_str())) {
                            writeln!(
                                out,
                                "ALTER TABLE {qrel} ADD CONSTRAINT {} {};",
                                quote_ident(&c.name),
                                c.def
                            )?;
                        }
                    }
                }
                writeln!(out)?;
                continue;
            }

            // Regular, inherited, or root partitioned table.
            let inh_parents = meta.inherits.get(&toid);
            let mut inherited_checks: HashSet<&str> = HashSet::new();
            if let Some(parents) = inh_parents {
                for &(_, poid) in parents {
                    if let Some(pcs) = cons_by_rel.get(&poid) {
                        for c in pcs {
                            if c.contype == "c" {
                                inherited_checks.insert(c.def.as_str());
                            }
                        }
                    }
                }
            }

            let cols = attrs_by_rel.get(&toid).map(Vec::as_slice).unwrap_or(&[]);
            let meta_table = meta.tables.get(&toid);
            let mut items: Vec<String> = Vec::new();
            for col in cols {
                // For INHERITS child tables, omit purely inherited columns so parent definitions
                // are inherited cleanly without duplicate declarations.
                if inh_parents.is_some() && !col.is_local {
                    continue;
                }
                let mcol = if col.attnum > 0 {
                    meta_table.and_then(|mt| mt.cols.get((col.attnum - 1) as usize))
                } else {
                    None
                };
                let is_auto_inc = mcol.is_some_and(|mc| mc.auto_inc);
                let mut def = String::new();
                write!(def, "    {} ", quote_ident(&col.name))?;
                if col.identity == "a" || col.identity == "d" {
                    let ty = format_type_with_schema(col.type_oid, &col.type_text, &meta);
                    let how = if col.identity == "a" {
                        "ALWAYS"
                    } else {
                        "BY DEFAULT"
                    };
                    write!(def, "{ty} GENERATED {how} AS IDENTITY")?;
                    if let Some(mc) = mcol
                        && mc.default_seq != 0
                        && let Some(sm) = seq_metas.get(&mc.default_seq)
                    {
                        let sopts = format_seq_options(sm, false);
                        if !sopts.is_empty() {
                            write!(def, " ({})", sopts.trim())?;
                        }
                    }
                } else if is_auto_inc {
                    match col.type_oid {
                        20 => def.push_str("bigserial"),
                        21 => def.push_str("smallserial"),
                        _ => def.push_str("serial"),
                    }
                } else {
                    let ty = format_type_with_schema(col.type_oid, &col.type_text, &meta);
                    def.push_str(&ty);
                    if col.collation_oid != 0
                        && col.collation_oid != 100
                        && let Some((csc, cname)) = collations_by_oid.get(&col.collation_oid)
                    {
                        let c_sql = if csc == "pg_catalog" {
                            quote_ident(cname)
                        } else {
                            qualify_ident(csc, cname)
                        };
                        write!(def, " COLLATE {c_sql}")?;
                    }
                    if col.not_null {
                        def.push_str(" NOT NULL");
                    }
                    if col.generated {
                        if let Some(expr) = &col.default_expr {
                            write!(def, " GENERATED ALWAYS AS ({expr}) STORED")?;
                        }
                    } else if let Some(mc) = mcol
                        && mc.default_seq != 0
                        && let Some(seq_rel) = rels_by_oid.get(&mc.default_seq)
                    {
                        let seq_lit = quote_sql_literal(&format_regclass_name(
                            &seq_rel.schema,
                            &seq_rel.name,
                        ));
                        write!(def, " DEFAULT nextval({seq_lit}::regclass)")?;
                    } else if let Some(expr) = &col.default_expr {
                        let fixed = fix_default_expr(expr, col.type_oid, &meta);
                        write!(def, " DEFAULT {fixed}")?;
                    }
                }
                items.push(def);
            }

            if let Some(cons) = cons_by_rel.get(&toid) {
                for c in cons {
                    if c.contype == "c" && inherited_checks.contains(c.def.as_str()) {
                        continue;
                    }
                    items.push(format!("    CONSTRAINT {} {}", quote_ident(&c.name), c.def));
                }
            }

            let inherits_clause = if let Some(parents) = inh_parents {
                let pnames: Vec<String> = parents
                    .iter()
                    .filter_map(|&(_, poid)| {
                        rels_by_oid
                            .get(&poid)
                            .map(|pr| qualify_ident(&pr.schema, &pr.name))
                    })
                    .collect();
                if pnames.is_empty() {
                    String::new()
                } else {
                    format!(" INHERITS ({})", pnames.join(", "))
                }
            } else {
                String::new()
            };

            if items.is_empty() {
                writeln!(out, "CREATE TABLE {qrel} (){inherits_clause}{part_clause};")?;
            } else {
                writeln!(out, "CREATE TABLE {qrel} (")?;
                writeln!(out, "{}", items.join(",\n"))?;
                writeln!(out, "){inherits_clause}{part_clause};")?;
            }
            writeln!(out)?;
        }

        // 5b. Sequence `OWNED BY` links for standalone sequences
        let mut emitted_owned_by = false;
        for s in &seqs {
            if let Some(&(toid, attnum)) = seq_owned_by.get(&s.oid)
                && let Some(tbl) = rels_by_oid.get(&toid)
                && let Some(cols) = attrs_by_rel.get(&toid)
                && let Some(col) = cols.iter().find(|c| c.attnum == attnum)
            {
                writeln!(
                    out,
                    "ALTER SEQUENCE {} OWNED BY {}.{};",
                    qualify_ident(&s.schema, &s.name),
                    qualify_ident(&tbl.schema, &tbl.name),
                    quote_ident(&col.name)
                )?;
                emitted_owned_by = true;
            }
        }
        if emitted_owned_by {
            writeln!(out)?;
        }
    }

    // --- DATA SECTION ---
    if mode != DumpMode::SchemaOnly {
        let mut leaf_tables: Vec<&RelInfo> = rels_by_oid
            .values()
            .filter(|r| r.kind == "r")
            .collect();
        leaf_tables.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));

        for rel in &leaf_tables {
            let cols = attrs_by_rel
                .get(&rel.oid)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let non_gen: Vec<&str> = cols
                .iter()
                .filter(|c| !c.generated)
                .map(|c| c.name.as_str())
                .collect();
            if non_gen.is_empty() {
                continue;
            }
            let col_list: Vec<String> = non_gen.iter().map(|c| quote_ident(c)).collect();
            let cols_joined = col_list.join(", ");
            let qrel = qualify_ident(&rel.schema, &rel.name);

            // Deterministic row ordering: order by primary key columns when present.
            let pk_order = meta
                .indexes
                .values()
                .find(|ix| {
                    let name = ix.name.trim_end_matches(|c: char| c.is_ascii_digit());
                    ix.table_oid == rel.oid && ix.unique && name.ends_with("_pkey")
                })
                .map(|ix| {
                    ix.col_names
                        .iter()
                        .map(|c| quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                });
            // Use `FROM ONLY` so parent tables with INHERITS children dump only their own rows.
            let select_sql = if let Some(order_cols) = pk_order
                && !order_cols.is_empty()
            {
                format!(
                    "COPY (SELECT {cols_joined} FROM ONLY {qrel} ORDER BY {order_cols}) TO STDOUT"
                )
            } else {
                format!("COPY (SELECT {cols_joined} FROM ONLY {qrel}) TO STDOUT")
            };

            let copy_bytes = sess.copy_out(&select_sql)?;
            if !copy_bytes.is_empty() {
                let copy_str = std::str::from_utf8(&copy_bytes)
                    .map_err(|_| "non-UTF-8 COPY output from engine")?;
                writeln!(out, "COPY {qrel} ({cols_joined}) FROM stdin;")?;
                out.push_str(copy_str);
                if !copy_str.ends_with('\n') {
                    out.push('\n');
                }
                writeln!(out, "\\.")?;
                writeln!(out)?;
            }
        }

        // Restore sequence values accurately (standalone, identity, and serial/bigserial).
        let mut seq_sets: Vec<(String, String, i64, bool)> = Vec::new();
        for rel in rels_by_oid.values() {
            if rel.kind == "S" && meta.tables.contains_key(&rel.oid) {
                if let Some(mt) = meta.tables.get(&rel.oid) {
                    if let Some(Some(lv)) =
                        seq_last_vals.get(&(rel.schema.clone(), rel.name.clone()))
                    {
                        seq_sets.push((rel.schema.clone(), rel.name.clone(), *lv, true));
                    } else {
                        let val = if let Some(sm) = seq_metas.get(&rel.oid) {
                            mt.next_seq.clamp(sm.min_val, sm.max_val)
                        } else {
                            mt.next_seq.max(1)
                        };
                        seq_sets.push((rel.schema.clone(), rel.name.clone(), val, false));
                    }
                }
            } else if (rel.kind == "r" || rel.kind == "p")
                && let Some(mt) = meta.tables.get(&rel.oid)
            {
                for col in &mt.cols {
                    if col.auto_inc && col.default_seq == 0 {
                        let seq_name = format!("{}_{}_seq", rel.name, col.name);
                        if let Some(Some(lv)) =
                            seq_last_vals.get(&(rel.schema.clone(), seq_name.clone()))
                        {
                            seq_sets.push((rel.schema.clone(), seq_name, *lv, true));
                        } else {
                            seq_sets.push((
                                rel.schema.clone(),
                                seq_name,
                                mt.next_seq.max(1),
                                false,
                            ));
                        }
                    }
                }
            }
        }
        seq_sets.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (seq_schema, seq_name, val, is_called) in &seq_sets {
            writeln!(
                out,
                "SELECT pg_catalog.setval({}, {val}, {});",
                quote_sql_literal(&format_regclass_name(seq_schema, seq_name)),
                if *is_called { "true" } else { "false" }
            )?;
        }
        if !seq_sets.is_empty() {
            writeln!(out)?;
        }
    }

    // --- SCHEMA POST-DATA ---
    if mode != DumpMode::DataOnly {
        // Partition remaining functions into pre-view (emitted right after data and BEFORE
        // secondary indexes, views, and matviews so expression indexes and views can call them)
        // vs post-view (functions returning/taking a view/matview row type or `LANGUAGE sql`
        // functions querying a view/matview, which must wait until views/matviews exist).
        let view_oids: HashSet<u32> = rels_by_oid
            .values()
            .filter(|r| r.kind == "v" || r.kind == "m")
            .map(|r| r.oid)
            .collect();
        let view_rel_names: HashSet<String> = rels_by_oid
            .values()
            .filter(|r| r.kind == "v" || r.kind == "m")
            .map(|r| r.name.to_ascii_lowercase())
            .collect();
        let remaining_funcs: Vec<&MetaFunc> = all_funcs
            .iter()
            .copied()
            .filter(|f| !emitted_func_oids.contains(&f.oid))
            .collect();
        let mut deferred_view_func_oids: HashSet<u32> = remaining_funcs
            .iter()
            .filter(|f| func_depends_on_views(f, &view_oids, &view_rel_names, &meta))
            .map(|f| f.oid)
            .collect();
        if !deferred_view_func_oids.is_empty() {
            loop {
                let mut added = false;
                let deferred_names: Vec<String> = remaining_funcs
                    .iter()
                    .filter(|f| deferred_view_func_oids.contains(&f.oid))
                    .map(|f| f.name.to_ascii_lowercase())
                    .collect();
                for &f in &remaining_funcs {
                    if deferred_view_func_oids.contains(&f.oid) || f.lang != LANG_SQL {
                        continue;
                    }
                    let lo = f.name.to_ascii_lowercase();
                    let used_by_view = view_defs_by_oid
                        .values()
                        .any(|d| sql_mentions_ident(d, &lo));
                    if used_by_view {
                        continue;
                    }
                    let body = func_body_text(f);
                    if deferred_names.iter().any(|dn| sql_mentions_ident(&body, dn)) {
                        deferred_view_func_oids.insert(f.oid);
                        added = true;
                    }
                }
                if !added {
                    break;
                }
            }
        }

        // 6. Pre-view Functions & Procedures (after tables, before secondary indexes & views)
        let pre_view_funcs: Vec<&MetaFunc> = remaining_funcs
            .iter()
            .copied()
            .filter(|f| !deferred_view_func_oids.contains(&f.oid))
            .collect();
        for f in topo_sort_funcs(&pre_view_funcs) {
            let secdef = proc_meta.get(&f.oid).map(|t| t.1).unwrap_or(false);
            emit_create_function(&mut out, f, secdef, &meta)?;
            emitted_func_oids.insert(f.oid);
        }
        if !pre_view_funcs.is_empty() {
            writeln!(out)?;
        }

        // 7. Secondary Indexes on tables (skip PK/UNIQUE constraint indexes; preserve partitioned
        //    index links with `ON ONLY` + `ALTER INDEX ... ATTACH PARTITION`).
        let mut eligible_idx_oids: HashSet<u32> = HashSet::new();
        for r in &idx_rows {
            let idx_oid: u32 = cell_req(r, 0)?.parse()?;
            let is_primary = cell_req(r, 4)? == "t";
            if is_primary {
                continue;
            }
            let Some(ix) = meta.indexes.get(&idx_oid) else {
                continue;
            };
            if ix.is_constraint || (ix.unique && ix.name.ends_with("_key")) {
                continue;
            }
            if rels_by_oid.contains_key(&ix.table_oid) {
                eligible_idx_oids.insert(idx_oid);
            }
        }
        let mut part_idx_attachments: Vec<(u32, u32)> = meta
            .part_index_links
            .iter()
            .copied()
            .filter(|(p, c)| eligible_idx_oids.contains(p) && eligible_idx_oids.contains(c))
            .collect();
        let parent_idx_with_children: HashSet<u32> =
            part_idx_attachments.iter().map(|&(p, _)| p).collect();

        let mut table_indexes: Vec<(u32, &MetaIndex, bool)> = Vec::new();
        let mut matview_indexes: Vec<&MetaIndex> = Vec::new();
        for r in &idx_rows {
            let idx_oid: u32 = cell_req(r, 0)?.parse()?;
            if !eligible_idx_oids.contains(&idx_oid) {
                continue;
            }
            let Some(ix) = meta.indexes.get(&idx_oid) else {
                continue;
            };
            // Skip auto-propagated child indexes only when their parent index wasn't tracked via
            // `part_idx_attachments`.
            let is_attached_child = part_idx_attachments.iter().any(|&(_, c)| c == idx_oid);
            if meta.propagated_child_indexes.contains(&idx_oid) && !is_attached_child {
                continue;
            }
            if let Some(rel) = rels_by_oid.get(&ix.table_oid) {
                if rel.kind == "m" {
                    matview_indexes.push(ix);
                } else {
                    let only_parent =
                        rel.kind == "p" && parent_idx_with_children.contains(&idx_oid);
                    table_indexes.push((idx_oid, ix, only_parent));
                }
            }
        }
        table_indexes.sort_by(|a, b| {
            let ra = &rels_by_oid[&a.1.table_oid];
            let rb = &rels_by_oid[&b.1.table_oid];
            // Emit parent partitioned indexes before child indexes.
            (rb.kind == "p")
                .cmp(&(ra.kind == "p"))
                .then_with(|| ra.schema.cmp(&rb.schema))
                .then_with(|| ra.name.cmp(&rb.name))
                .then_with(|| a.1.name.cmp(&b.1.name))
        });
        for &(_, ix, only_parent) in &table_indexes {
            let rel = &rels_by_oid[&ix.table_oid];
            emit_create_index(&mut out, ix, &rel.schema, &rel.name, only_parent)?;
        }
        part_idx_attachments.sort_by(|a, b| {
            let pa = &meta.indexes[&a.0];
            let pb = &meta.indexes[&b.0];
            let ca = &meta.indexes[&a.1];
            let cb = &meta.indexes[&b.1];
            rels_by_oid[&pa.table_oid]
                .schema
                .cmp(&rels_by_oid[&pb.table_oid].schema)
                .then_with(|| pa.name.cmp(&pb.name))
                .then_with(|| {
                    rels_by_oid[&ca.table_oid]
                        .schema
                        .cmp(&rels_by_oid[&cb.table_oid].schema)
                })
                .then_with(|| ca.name.cmp(&cb.name))
        });
        for (poid, coid) in &part_idx_attachments {
            let pix = &meta.indexes[poid];
            let cix = &meta.indexes[coid];
            let prel = &rels_by_oid[&pix.table_oid];
            let crel = &rels_by_oid[&cix.table_oid];
            writeln!(
                out,
                "ALTER INDEX {} ATTACH PARTITION {};",
                qualify_ident(&prel.schema, &pix.name),
                qualify_ident(&crel.schema, &cix.name)
            )?;
        }
        if !table_indexes.is_empty() || !part_idx_attachments.is_empty() {
            writeln!(out)?;
        }

        // 8. Foreign Key Constraints (parent partitioned tables first; deduplicate child FKs
        //    inherited from any partition ancestor even when the child copy carries `NOT VALID`).
        fk_cons.sort_by(|a, b| {
            let da = part_ancestor_depth(a.relid, &meta.part_links);
            let db = part_ancestor_depth(b.relid, &meta.part_links);
            let pa = rels_by_oid.get(&a.relid).is_some_and(|r| r.kind == "p");
            let pb = rels_by_oid.get(&b.relid).is_some_and(|r| r.kind == "p");
            let as_ = rels_by_oid
                .get(&a.relid)
                .map(|r| (r.schema.as_str(), r.name.as_str()))
                .unwrap_or(("", ""));
            let bs_ = rels_by_oid
                .get(&b.relid)
                .map(|r| (r.schema.as_str(), r.name.as_str()))
                .unwrap_or(("", ""));
            da.cmp(&db)
                .then_with(|| pb.cmp(&pa))
                .then_with(|| as_.cmp(&bs_))
                .then_with(|| a.name.cmp(&b.name))
        });
        let parent_fks: HashSet<(u32, String)> = fk_cons
            .iter()
            .map(|c| (c.relid, normalize_fk_def(&c.def).to_owned()))
            .collect();
        let mut emitted_fk = false;
        for fk in &fk_cons {
            let Some(rel) = rels_by_oid.get(&fk.relid) else {
                continue;
            };
            if rel.is_partition {
                let norm = normalize_fk_def(&fk.def);
                let mut cur = fk.relid;
                let mut inherited = false;
                let mut hops = 0usize;
                while hops < 32
                    && let Some(link) = meta.part_links.get(&cur)
                {
                    if parent_fks.contains(&(link.parent_oid, norm.to_owned())) {
                        inherited = true;
                        break;
                    }
                    cur = link.parent_oid;
                    hops += 1;
                }
                if inherited {
                    continue;
                }
            }
            writeln!(
                out,
                "ALTER TABLE {} ADD CONSTRAINT {} {};",
                qualify_ident(&rel.schema, &rel.name),
                quote_ident(&fk.name),
                fk.def
            )?;
            emitted_fk = true;
        }
        if emitted_fk {
            writeln!(out)?;
        }

        // 9. Views & Materialized Views across all user schemas in a single combined topological
        //    dependency order via `view_deps` (handles view -> matview -> view chains cleanly),
        //    followed by Materialized View indexes.
        let ordered_view_like = topo_sort_views_and_matviews(&rels_by_oid, &meta);
        for void in &ordered_view_like {
            let rel = &rels_by_oid[void];
            if let Some(def) = view_defs_by_oid.get(void) {
                let qrel = qualify_ident(&rel.schema, &rel.name);
                if rel.kind == "v" {
                    let cols = attrs_by_rel
                        .get(void)
                        .map(|cs| {
                            cs.iter()
                                .map(|c| quote_ident(&c.name))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    if cols.is_empty() {
                        writeln!(out, "CREATE VIEW {qrel} AS {def};")?;
                    } else {
                        writeln!(out, "CREATE VIEW {qrel} ({cols}) AS {def};")?;
                    }
                } else {
                    let with_data = if mode == DumpMode::SchemaOnly || !rel.is_populated {
                        "WITH NO DATA"
                    } else {
                        "WITH DATA"
                    };
                    writeln!(out, "CREATE MATERIALIZED VIEW {qrel} AS {def} {with_data};")?;
                }
            }
        }
        matview_indexes.sort_by(|a, b| {
            let ra = &rels_by_oid[&a.table_oid];
            let rb = &rels_by_oid[&b.table_oid];
            ra.schema
                .cmp(&rb.schema)
                .then_with(|| ra.name.cmp(&rb.name))
                .then_with(|| a.name.cmp(&b.name))
        });
        for ix in &matview_indexes {
            let rel = &rels_by_oid[&ix.table_oid];
            emit_create_index(&mut out, ix, &rel.schema, &rel.name, false)?;
        }
        if !ordered_view_like.is_empty() || !matview_indexes.is_empty() {
            writeln!(out)?;
        }

        // 10. Post-view Functions & Procedures (functions referencing view/matview row types or
        //     `LANGUAGE sql` functions querying views/matviews, emitted before rules & triggers).
        let post_view_funcs: Vec<&MetaFunc> = remaining_funcs
            .iter()
            .copied()
            .filter(|f| deferred_view_func_oids.contains(&f.oid))
            .collect();
        for f in topo_sort_funcs(&post_view_funcs) {
            let secdef = proc_meta.get(&f.oid).map(|t| t.1).unwrap_or(false);
            emit_create_function(&mut out, f, secdef, &meta)?;
            emitted_func_oids.insert(f.oid);
        }
        if !post_view_funcs.is_empty() {
            writeln!(out)?;
        }

        // 10b. Rules across all user schemas
        for r in &rule_rows {
            let def = cell_req(r, 3)?.trim();
            if def.is_empty() {
                continue;
            }
            if def.ends_with(';') {
                writeln!(out, "{def}")?;
            } else {
                writeln!(out, "{def};")?;
            }
        }
        if !rule_rows.is_empty() {
            writeln!(out)?;
        }

        // 11. Triggers across all user schemas
        let func_info: HashMap<u32, (&str, &str)> = meta
            .functions
            .iter()
            .map(|f| {
                let sc = if f.schema.is_empty() {
                    "public"
                } else {
                    f.schema.as_str()
                };
                (f.oid, (sc, f.name.as_str()))
            })
            .collect();
        let mut triggers: Vec<&MetaTrigger> = meta.triggers.iter().collect();
        triggers.sort_by(|a, b| {
            let as_ = rels_by_oid
                .get(&a.table_oid)
                .map(|r| (r.schema.as_str(), r.name.as_str()))
                .unwrap_or(("", ""));
            let bs_ = rels_by_oid
                .get(&b.table_oid)
                .map(|r| (r.schema.as_str(), r.name.as_str()))
                .unwrap_or(("", ""));
            as_.cmp(&bs_).then_with(|| a.name.cmp(&b.name))
        });
        let mut emitted_triggers = false;
        for tg in &triggers {
            if tg.parent_oid != 0 {
                continue;
            }
            let Some(rel) = rels_by_oid.get(&tg.table_oid) else {
                continue;
            };
            let Some(&(fschema, fname)) = func_info.get(&tg.function_oid) else {
                continue;
            };
            let mut events = Vec::new();
            if (tg.events & ON_INSERT) != 0 {
                events.push(String::from("INSERT"));
            }
            if (tg.events & ON_UPDATE) != 0 {
                if tg.columns.is_empty() {
                    events.push(String::from("UPDATE"));
                } else {
                    let cols: Vec<String> = tg.columns.iter().map(|c| quote_ident(c)).collect();
                    events.push(format!("UPDATE OF {}", cols.join(", ")));
                }
            }
            if (tg.events & ON_DELETE) != 0 {
                events.push(String::from("DELETE"));
            }
            if (tg.events & ON_TRUNCATE) != 0 {
                events.push(String::from("TRUNCATE"));
            }
            let timing = if tg.instead {
                "INSTEAD OF"
            } else if tg.before {
                "BEFORE"
            } else {
                "AFTER"
            };
            let level = if tg.per_row { "ROW" } else { "STATEMENT" };
            let deferral = if tg.initially_deferred {
                " DEFERRABLE INITIALLY DEFERRED"
            } else if tg.deferrable {
                " DEFERRABLE"
            } else {
                ""
            };
            let mut ref_clause = String::new();
            if !tg.old_table.is_empty() || !tg.new_table.is_empty() {
                ref_clause.push_str(" REFERENCING");
                if !tg.old_table.is_empty() {
                    let _ = write!(ref_clause, " OLD TABLE AS {}", quote_ident(&tg.old_table));
                }
                if !tg.new_table.is_empty() {
                    let _ = write!(ref_clause, " NEW TABLE AS {}", quote_ident(&tg.new_table));
                }
            }
            let when_clause = if !tg.when_toks.is_empty() {
                format!(" WHEN ({})", render_select_expr_tokens(&tg.when_toks))
            } else {
                String::new()
            };
            let args_clause: Vec<String> = tg.args.iter().map(|a| quote_sql_literal(a)).collect();
            let qrel = qualify_ident(&rel.schema, &rel.name);
            let qfn = qualify_ident(fschema, fname);
            writeln!(
                out,
                "CREATE {}TRIGGER {} {timing} {} ON {qrel}{deferral}{ref_clause} FOR EACH {level}{when_clause} EXECUTE FUNCTION {qfn}({});",
                if tg.constraint { "CONSTRAINT " } else { "" },
                quote_ident(&tg.name),
                events.join(" OR "),
                args_clause.join(", ")
            )?;
            if !tg.enabled {
                writeln!(
                    out,
                    "ALTER TABLE {qrel} DISABLE TRIGGER {};",
                    quote_ident(&tg.name)
                )?;
            }
            emitted_triggers = true;
        }
        if emitted_triggers {
            writeln!(out)?;
        }

        // 12. Row-Level Security & Policies across all user schemas
        let mut rls_tables: Vec<&RelInfo> = rels_by_oid
            .values()
            .filter(|r| (r.kind == "r" || r.kind == "p") && (r.rls || r.force_rls))
            .collect();
        rls_tables.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));
        for rel in &rls_tables {
            let qrel = qualify_ident(&rel.schema, &rel.name);
            if rel.rls {
                writeln!(out, "ALTER TABLE {qrel} ENABLE ROW LEVEL SECURITY;")?;
            }
            if rel.force_rls {
                writeln!(out, "ALTER TABLE {qrel} FORCE ROW LEVEL SECURITY;")?;
            }
        }
        for r in &policy_rows {
            let sname = cell_req(r, 0)?;
            let tname = cell_req(r, 1)?;
            let pname = cell_req(r, 2)?;
            let permissive = cell_req(r, 3)?;
            let roles_raw = cell_req(r, 4)?;
            let cmd = cell_req(r, 5)?;
            let qual = r.get(6).and_then(|v| v.as_deref());
            let with_check = r.get(7).and_then(|v| v.as_deref());
            let parsed_roles = parse_pg_text_array(roles_raw);
            let roles_sql = if parsed_roles.is_empty()
                || (parsed_roles.len() == 1 && parsed_roles[0].eq_ignore_ascii_case("public"))
            {
                String::from("PUBLIC")
            } else {
                parsed_roles
                    .iter()
                    .map(|rn| {
                        if rn.eq_ignore_ascii_case("public") {
                            String::from("PUBLIC")
                        } else {
                            quote_ident(rn)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            write!(
                out,
                "CREATE POLICY {} ON {} AS {permissive} FOR {cmd} TO {roles_sql}",
                quote_ident(pname),
                qualify_ident(sname, tname)
            )?;
            if let Some(q) = qual {
                write!(out, " USING {q}")?;
            }
            if let Some(wc) = with_check {
                write!(out, " WITH CHECK {wc}")?;
            }
            writeln!(out, ";")?;
        }
        if !rls_tables.is_empty() || !policy_rows.is_empty() {
            writeln!(out)?;
        }

        // 13. Non-default Ownership & Grants / Revokes across all user schemas
        let mut owners_emitted = false;
        let mut owned_rels: Vec<&RelInfo> = rels_by_oid
            .values()
            .filter(|r| {
                r.owner != ROLE_POSTGRES_OID
                    && !(r.kind == "S"
                        && (!meta.tables.contains_key(&r.oid)
                            || identity_seq_oids.contains(&r.oid)
                            || seq_owned_by.contains_key(&r.oid)))
            })
            .collect();
        owned_rels.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));
        for rel in &owned_rels {
            if let Some(owner_name) = role_names.get(&rel.owner) {
                let kind_kw = match rel.kind.as_str() {
                    "v" => "VIEW",
                    "m" => "MATERIALIZED VIEW",
                    "S" => "SEQUENCE",
                    "f" => "FOREIGN TABLE",
                    _ => "TABLE",
                };
                writeln!(
                    out,
                    "ALTER {kind_kw} {} OWNER TO {};",
                    qualify_ident(&rel.schema, &rel.name),
                    quote_ident(owner_name)
                )?;
                owners_emitted = true;
            }
        }
        for f in &all_funcs {
            if let Some(&(owner, _)) = proc_meta.get(&f.oid)
                && owner != ROLE_POSTGRES_OID
                && let Some(owner_name) = role_names.get(&owner)
            {
                let kw = if f.is_proc { "ROUTINE" } else { "FUNCTION" };
                let id_args = format_function_identity_args(f, &meta);
                writeln!(
                    out,
                    "ALTER {kw} {}({id_args}) OWNER TO {};",
                    qualify_ident(&f.schema, &f.name),
                    quote_ident(owner_name)
                )?;
                owners_emitted = true;
            }
        }
        let mut owned_types: Vec<(&MetaType, &str)> = Vec::new();
        for sec in &meta.secs {
            if sec.kind == SEC_TYPE
                && sec.owner != ROLE_POSTGRES_OID
                && let Some(ut) = meta.user_types.get(&sec.oid)
                && matches!(ut.typtype.as_str(), "e" | "c" | "r" | "d")
                && let Some(owner_name) = role_names.get(&sec.owner)
            {
                owned_types.push((ut, owner_name.as_str()));
            }
        }
        owned_types.sort_by(|a, b| {
            a.0.schema
                .cmp(&b.0.schema)
                .then_with(|| a.0.name.cmp(&b.0.name))
        });
        for (ut, owner_name) in owned_types {
            let kw = if ut.typtype == "d" { "DOMAIN" } else { "TYPE" };
            writeln!(
                out,
                "ALTER {kw} {} OWNER TO {};",
                qualify_ident(&ut.schema, &ut.name),
                quote_ident(owner_name)
            )?;
            owners_emitted = true;
        }
        if owners_emitted {
            writeln!(out)?;
        }

        // ACL grants & revokes (deterministic ordering by object type, schema, name, grantee)
        let mut acl_stmts: BTreeSet<String> = BTreeSet::new();
        let mut revoke_stmts: BTreeSet<String> = BTreeSet::new();
        for sec in &meta.secs {
            match sec.kind {
                SEC_SCHEMA if sec.db == db_name => {
                    let Some(sname) = schema_by_oid.get(&sec.oid) else {
                        continue;
                    };
                    let target = format!("SCHEMA {}", fmt_ident(sname));
                    let is_public = sec.oid == NS_PUBLIC_OID || sname == "public";
                    if is_public {
                        let pub_privs = sec
                            .acl
                            .iter()
                            .filter(|a| a.grantee == 0 && a.attnum == 0)
                            .fold(0u32, |acc, a| acc | a.privs);
                        let missing = PRIVS_SCHEMA & !pub_privs;
                        if missing != 0 {
                            let words = priv_mask_to_words(missing);
                            revoke_stmts.insert(format!(
                                "REVOKE {} ON {target} FROM PUBLIC;\n",
                                words.join(", ")
                            ));
                        }
                    }
                    for a in &sec.acl {
                        if a.attnum != 0 {
                            continue;
                        }
                        let grantee = if a.grantee == 0 {
                            if is_public
                                && (a.privs & PRIVS_SCHEMA) == PRIVS_SCHEMA
                                && a.grantable == 0
                            {
                                continue;
                            }
                            String::from("PUBLIC")
                        } else if let Some(rn) = role_names.get(&a.grantee) {
                            quote_ident(rn)
                        } else {
                            continue;
                        };
                        let mut buf = String::new();
                        emit_grant_lines(
                            &mut buf,
                            &target,
                            &grantee,
                            a.privs & PRIVS_SCHEMA,
                            a.grantable & PRIVS_SCHEMA,
                        );
                        if !buf.is_empty() {
                            acl_stmts.insert(buf);
                        }
                    }
                }
                SEC_RELATION => {
                    let Some(rel) = rels_by_oid.get(&sec.oid) else {
                        continue;
                    };
                    let is_seq = rel.kind == "S";
                    let qrel = qualify_ident(&rel.schema, &rel.name);
                    let target = if is_seq {
                        format!("SEQUENCE {qrel}")
                    } else {
                        format!("TABLE {qrel}")
                    };
                    let mask = if is_seq { PRIVS_SEQUENCE } else { PRIVS_TABLE };
                    for a in &sec.acl {
                        let grantee = if a.grantee == 0 {
                            String::from("PUBLIC")
                        } else if let Some(rn) = role_names.get(&a.grantee) {
                            quote_ident(rn)
                        } else {
                            continue;
                        };
                        if a.attnum > 0 {
                            if !is_seq
                                && let Some(cols) = attrs_by_rel.get(&rel.oid)
                                && let Some(col) =
                                    cols.iter().find(|c| c.attnum == a.attnum as i32)
                            {
                                let mut cbuf = String::new();
                                emit_column_grant_lines(
                                    &mut cbuf,
                                    &target,
                                    &col.name,
                                    &grantee,
                                    a.privs,
                                    a.grantable,
                                );
                                if !cbuf.is_empty() {
                                    acl_stmts.insert(cbuf);
                                }
                            }
                            continue;
                        }
                        let mut buf = String::new();
                        emit_grant_lines(
                            &mut buf,
                            &target,
                            &grantee,
                            a.privs & mask,
                            a.grantable & mask,
                        );
                        if !buf.is_empty() {
                            acl_stmts.insert(buf);
                        }
                        // Serial column sequences share their table's ObjSec shifted by 12 bits.
                        let seq_privs = (a.privs >> 12) & PRIVS_SEQUENCE;
                        let seq_grant = (a.grantable >> 12) & PRIVS_SEQUENCE;
                        if !is_seq
                            && seq_privs != 0
                            && let Some(mt) = meta.tables.get(&rel.oid)
                        {
                            for col in &mt.cols {
                                if col.auto_inc && col.default_seq == 0 {
                                    let seq_target = format!(
                                        "SEQUENCE {}",
                                        qualify_ident(
                                            &rel.schema,
                                            &format!("{}_{}_seq", rel.name, col.name)
                                        )
                                    );
                                    let mut sbuf = String::new();
                                    emit_grant_lines(
                                        &mut sbuf,
                                        &seq_target,
                                        &grantee,
                                        seq_privs,
                                        seq_grant,
                                    );
                                    if !sbuf.is_empty() {
                                        acl_stmts.insert(sbuf);
                                    }
                                }
                            }
                        }
                    }
                }
                SEC_FUNCTION => {
                    let Some(f) = meta.functions.iter().find(|f| f.oid == sec.oid) else {
                        continue;
                    };
                    let id_args = format_function_identity_args(f, &meta);
                    let kw = if f.is_proc { "ROUTINE" } else { "FUNCTION" };
                    let target = format!("{kw} {}({id_args})", qualify_ident(&f.schema, &f.name));
                    let pub_exec = sec
                        .acl
                        .iter()
                        .any(|a| a.grantee == 0 && a.attnum == 0 && (a.privs & PRIV_EXECUTE) != 0);
                    if !pub_exec {
                        revoke_stmts.insert(format!("REVOKE ALL ON {target} FROM PUBLIC;\n"));
                    }
                    for a in &sec.acl {
                        if a.attnum != 0 || (a.grantee == 0 && a.grantable == 0) {
                            continue;
                        }
                        let grantee = if a.grantee == 0 {
                            String::from("PUBLIC")
                        } else if let Some(rn) = role_names.get(&a.grantee) {
                            quote_ident(rn)
                        } else {
                            continue;
                        };
                        let mut buf = String::new();
                        emit_grant_lines(
                            &mut buf,
                            &target,
                            &grantee,
                            a.privs & PRIV_EXECUTE,
                            a.grantable & PRIV_EXECUTE,
                        );
                        if !buf.is_empty() {
                            acl_stmts.insert(buf);
                        }
                    }
                }
                _ => {}
            }
        }
        for stmt in &revoke_stmts {
            out.push_str(stmt);
        }
        for stmt in &acl_stmts {
            out.push_str(stmt);
        }
        if !revoke_stmts.is_empty() || !acl_stmts.is_empty() {
            writeln!(out)?;
        }

        // 14. Comments across all user schemas and object kinds
        let mut comment_stmts: BTreeSet<String> = BTreeSet::new();
        for r in &desc_rows {
            let classoid: u32 = cell_req(r, 0)?.parse()?;
            let objoid: u32 = cell_req(r, 1)?.parse()?;
            let objsubid: i32 = cell_req(r, 2)?.parse()?;
            let desc = quote_sql_literal(cell_req(r, 3)?);
            let stmt = match classoid {
                2615 => schema_by_oid
                    .get(&objoid)
                    .map(|sn| format!("COMMENT ON SCHEMA {} IS {desc};\n", fmt_ident(sn))),
                1259 => {
                    if objsubid > 0 {
                        rels_by_oid.get(&objoid).and_then(|rel| {
                            attrs_by_rel.get(&objoid).and_then(|cols| {
                                cols.iter().find(|c| c.attnum == objsubid).map(|col| {
                                    format!(
                                        "COMMENT ON COLUMN {}.{} IS {desc};\n",
                                        qualify_ident(&rel.schema, &rel.name),
                                        quote_ident(&col.name)
                                    )
                                })
                            })
                        })
                    } else if let Some(rel) = rels_by_oid.get(&objoid) {
                        // Bloodgres's `COMMENT ON` accepts `TABLE` (not `FOREIGN TABLE`) for
                        // relkind `'f'`, so `'r'`, `'p'`, and `'f'` all map to `TABLE`.
                        let kw = match rel.kind.as_str() {
                            "v" => "VIEW",
                            "m" => "MATERIALIZED VIEW",
                            "S" => "SEQUENCE",
                            _ => "TABLE",
                        };
                        Some(format!(
                            "COMMENT ON {kw} {} IS {desc};\n",
                            qualify_ident(&rel.schema, &rel.name)
                        ))
                    } else {
                        meta.indexes.get(&objoid).and_then(|ix| {
                            rels_by_oid.get(&ix.table_oid).map(|rel| {
                                format!(
                                    "COMMENT ON INDEX {} IS {desc};\n",
                                    qualify_ident(&rel.schema, &ix.name)
                                )
                            })
                        })
                    }
                }
                1255 => meta.functions.iter().find(|f| f.oid == objoid).map(|f| {
                    let kw = if f.is_proc { "PROCEDURE" } else { "FUNCTION" };
                    let id_args = format_function_identity_args(f, &meta);
                    format!(
                        "COMMENT ON {kw} {}({id_args}) IS {desc};\n",
                        qualify_ident(&f.schema, &f.name)
                    )
                }),
                1247 => meta.user_types.get(&objoid).and_then(|ut| {
                    if matches!(ut.typtype.as_str(), "e" | "c" | "r" | "d") {
                        let kw = if ut.typtype == "d" { "DOMAIN" } else { "TYPE" };
                        Some(format!(
                            "COMMENT ON {kw} {} IS {desc};\n",
                            qualify_ident(&ut.schema, &ut.name)
                        ))
                    } else {
                        None
                    }
                }),
                2606 => cons_by_oid.get(&objoid).and_then(|(relid, cname)| {
                    rels_by_oid.get(relid).map(|rel| {
                        format!(
                            "COMMENT ON CONSTRAINT {} ON {} IS {desc};\n",
                            quote_ident(cname),
                            qualify_ident(&rel.schema, &rel.name)
                        )
                    })
                }),
                2620 => trigs_by_oid.get(&objoid).and_then(|(relid, tgname)| {
                    rels_by_oid.get(relid).map(|rel| {
                        format!(
                            "COMMENT ON TRIGGER {} ON {} IS {desc};\n",
                            quote_ident(tgname),
                            qualify_ident(&rel.schema, &rel.name)
                        )
                    })
                }),
                3079 => ext_by_oid
                    .get(&objoid)
                    .map(|ename| format!("COMMENT ON EXTENSION {} IS {desc};\n", quote_ident(ename))),
                _ => None,
            };
            if let Some(s) = stmt {
                comment_stmts.insert(s);
            }
        }
        for stmt in &comment_stmts {
            out.push_str(stmt);
        }
    }

    Ok(out)
}

fn cell_req(
    row: &[Option<String>],
    idx: usize,
) -> Result<&str, Box<dyn std::error::Error>> {
    row.get(idx)
        .and_then(|c| c.as_deref())
        .ok_or_else(|| format!("missing catalog column {idx}").into())
}

fn format_partition_by_clause<T>(
    table_oid: u32,
    meta: &ImageMeta,
    _attrs_by_rel: &HashMap<u32, Vec<T>>,
) -> String {
    let Some(spec) = meta.part_specs.get(&table_oid) else {
        return String::new();
    };
    let strat = match spec.kind {
        PART_RANGE => "RANGE",
        PART_LIST => "LIST",
        PART_HASH => "HASH",
        _ => return String::new(),
    };
    let cols = meta.tables.get(&table_oid).map(|t| t.cols.as_slice()).unwrap_or(&[]);
    let mut keys = Vec::with_capacity(spec.key_cols.len());
    for (i, &kc) in spec.key_cols.iter().enumerate() {
        if kc >= 0 {
            if let Some(c) = cols.get(kc as usize) {
                keys.push(quote_ident(&c.name));
            }
        } else if let Some(toks) = spec.key_exprs.get(i) {
            keys.push(format!("({})", render_tokens(toks, true)));
        }
    }
    if keys.is_empty() {
        String::new()
    } else {
        format!(" PARTITION BY {strat} ({})", keys.join(", "))
    }
}

fn format_partition_bound(link: &MetaPartLink) -> String {
    match link.kind {
        BOUND_DEFAULT => String::from("DEFAULT"),
        BOUND_RANGE => {
            let from: Vec<String> = link
                .from_kinds
                .iter()
                .zip(link.from_vals.iter())
                .map(|(&k, v)| match k {
                    RB_MINVALUE => String::from("MINVALUE"),
                    RB_MAXVALUE => String::from("MAXVALUE"),
                    _ => format_meta_val_sql(v),
                })
                .collect();
            let to: Vec<String> = link
                .to_kinds
                .iter()
                .zip(link.to_vals.iter())
                .map(|(&k, v)| match k {
                    RB_MINVALUE => String::from("MINVALUE"),
                    RB_MAXVALUE => String::from("MAXVALUE"),
                    _ => format_meta_val_sql(v),
                })
                .collect();
            format!("FOR VALUES FROM ({}) TO ({})", from.join(", "), to.join(", "))
        }
        BOUND_LIST => {
            let vals: Vec<String> = link.list_vals.iter().map(format_meta_val_sql).collect();
            format!("FOR VALUES IN ({})", vals.join(", "))
        }
        BOUND_HASH => {
            format!(
                "FOR VALUES WITH (MODULUS {}, REMAINDER {})",
                link.modulus, link.remainder
            )
        }
        _ => String::from("DEFAULT"),
    }
}

fn emit_create_index(
    out: &mut String,
    ix: &MetaIndex,
    schema: &str,
    table_name: &str,
    only_parent: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let unique = if ix.unique { "UNIQUE " } else { "" };
    let only = if only_parent { "ONLY " } else { "" };
    let using = if ix.method.is_empty() || ix.method.eq_ignore_ascii_case("btree") {
        String::new()
    } else {
        format!(" USING {}", ix.method)
    };
    let mut keys = Vec::new();
    let count = ix.col_names.len().max(ix.expr_toks.len());
    for i in 0..count {
        let mut item = if let Some(toks) = ix.expr_toks.get(i)
            && !toks.is_empty()
        {
            format!("({})", render_tokens(toks, true))
        } else if let Some(cname) = ix.col_names.get(i)
            && !cname.is_empty()
        {
            quote_ident(cname)
        } else {
            continue;
        };
        if ix.method.eq_ignore_ascii_case("hnsw") {
            if ix.metric_l2 {
                item.push_str(" vector_l2_ops");
            } else {
                item.push_str(" vector_cosine_ops");
            }
        } else if (ix.method.eq_ignore_ascii_case("ivfflat") && !ix.opclass.is_empty())
            || (ix.method.eq_ignore_ascii_case("btree") && ix.opclass.ends_with("_pattern_ops"))
            || (ix.method.eq_ignore_ascii_case("gist")
                && ix.opclass.eq_ignore_ascii_case("gist_trgm_ops"))
            || (ix.method.eq_ignore_ascii_case("gin")
                && !ix.opclass.is_empty()
                && !ix.opclass.eq_ignore_ascii_case("array_ops")
                && !ix.opclass.eq_ignore_ascii_case("jsonb_ops")
                && !ix.opclass.eq_ignore_ascii_case("tsvector_ops"))
        {
            let _ = write!(item, " {}", ix.opclass);
        }
        keys.push(item);
    }
    let inc = if !ix.include_cols.is_empty() {
        let q: Vec<String> = ix.include_cols.iter().map(|c| quote_ident(c)).collect();
        format!(" INCLUDE ({})", q.join(", "))
    } else {
        String::new()
    };
    let nnd = if ix.nulls_not_distinct {
        " NULLS NOT DISTINCT"
    } else {
        ""
    };
    let with_clause = if ix.method.eq_ignore_ascii_case("ivfflat") && ix.ivf_lists > 0 {
        format!(" WITH (lists = {})", ix.ivf_lists)
    } else if ix.method.eq_ignore_ascii_case("brin") && !ix.opclass.is_empty() {
        let mut ppr = 128u32;
        let mut auto = false;
        for part in ix.opclass.split(',') {
            if let Some(v) = part.strip_prefix("ppr=") {
                ppr = v.parse().unwrap_or(128);
            } else if part == "auto=1" {
                auto = true;
            }
        }
        if ppr != 128 || auto {
            if auto {
                format!(" WITH (pages_per_range = {ppr}, autosummarize = on)")
            } else {
                format!(" WITH (pages_per_range = {ppr})")
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let pred = if !ix.where_toks.is_empty() {
        format!(" WHERE ({})", render_tokens(&ix.where_toks, true))
    } else {
        String::new()
    };
    writeln!(
        out,
        "CREATE {unique}INDEX {} ON {only}{}{using} ({}){inc}{nnd}{with_clause}{pred};",
        fmt_ident(&ix.name),
        qualify_ident(schema, table_name),
        keys.join(", ")
    )?;
    Ok(())
}

fn emit_create_function(
    out: &mut String,
    f: &MetaFunc,
    secdef: bool,
    meta: &ImageMeta,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut params = Vec::with_capacity(f.arg_oids.len());
    let mut has_out_param = false;
    for i in 0..f.arg_oids.len() {
        let mode = f.arg_modes.get(i).copied().unwrap_or(0);
        if mode == ARG_OUT || mode == ARG_INOUT {
            has_out_param = true;
        }
        let mut p = String::new();
        match mode {
            ARG_OUT => p.push_str("OUT "),
            ARG_INOUT => p.push_str("INOUT "),
            ARG_VARIADIC => p.push_str("VARIADIC "),
            _ => {}
        }
        if let Some(aname) = f.arg_names.get(i)
            && !aname.is_empty()
        {
            p.push_str(&quote_ident(aname));
            p.push(' ');
        }
        let is_row = f.arg_is_row.get(i).copied().unwrap_or(false);
        let ty = if is_row {
            meta.tables
                .get(&f.arg_oids[i])
                .map(|t| qualify_ident(&t.schema, &t.name))
                .unwrap_or_else(|| String::from("record"))
        } else {
            pg_builtin_type_name(f.arg_oids[i], -1, meta)
        };
        p.push_str(&ty);
        if let Some(def_toks) = f.arg_defaults.get(i)
            && !def_toks.is_empty()
        {
            let _ = write!(p, " DEFAULT {}", render_tokens(def_toks, true));
        }
        params.push(p);
    }

    let returns_clause = if f.ret_set && !has_out_param && !f.ret_cols.is_empty()
        && (f.ret_cols.len() > 1 || f.ret_oid == OID_RECORD)
    {
        let cols: Vec<String> = f
            .ret_cols
            .iter()
            .map(|(cn, coid, ctm)| {
                format!(
                    "{} {}",
                    quote_ident(cn),
                    pg_builtin_type_name(*coid, *ctm, meta)
                )
            })
            .collect();
        format!(" RETURNS TABLE({})", cols.join(", "))
    } else if f.ret_set {
        let ret_ty = pg_builtin_type_name(f.ret_oid, -1, meta);
        format!(" RETURNS SETOF {ret_ty}")
    } else if has_out_param {
        String::new()
    } else {
        let ret_ty = match f.ret_oid {
            OID_TRIGGER => String::from("trigger"),
            OID_VOID => String::from("void"),
            OID_RECORD => String::from("record"),
            other => pg_builtin_type_name(other, -1, meta),
        };
        format!(" RETURNS {ret_ty}")
    };

    let lang = if f.lang == LANG_PLPGSQL {
        "plpgsql"
    } else {
        let _ = LANG_SQL;
        "sql"
    };
    let vol = match f.volatility {
        b'i' => " IMMUTABLE",
        b's' => " STABLE",
        _ => "",
    };
    let strict = if f.strict { " STRICT" } else { "" };
    let definer = if secdef { " SECURITY DEFINER" } else { "" };

    let body = if !f.source.is_empty() {
        let tag = pick_dollar_tag(&f.source);
        format!(" AS {tag}{}{tag}", f.source)
    } else if !f.expr_toks.is_empty() {
        format!(" RETURN {}", render_select_expr_tokens(&f.expr_toks))
    } else {
        String::from(" AS $$$$")
    };

    let sp = if !f.search_path.is_empty() {
        format!(" SET search_path = {}", quote_sql_literal(&f.search_path))
    } else {
        String::new()
    };
    let qfn = qualify_ident(&f.schema, &f.name);
    if f.is_proc {
        writeln!(
            out,
            "CREATE OR REPLACE PROCEDURE {qfn}({}) LANGUAGE {lang}{definer}{sp}{body};",
            params.join(", ")
        )?;
    } else {
        writeln!(
            out,
            "CREATE OR REPLACE FUNCTION {qfn}({}){returns_clause} LANGUAGE {lang}{vol}{strict}{definer}{sp}{body};",
            params.join(", ")
        )?;
    }
    Ok(())
}

fn topo_sort_views_and_matviews<T>(
    rels_by_oid: &HashMap<u32, T>,
    meta: &ImageMeta,
) -> Vec<u32>
where
    T: ViewSortable,
{
    let mut ids: Vec<u32> = rels_by_oid
        .iter()
        .filter(|(_, r)| r.rel_kind() == "v" || r.rel_kind() == "m")
        .map(|(&oid, _)| oid)
        .collect();
    ids.sort_by(|a, b| {
        rels_by_oid[a]
            .rel_schema()
            .cmp(rels_by_oid[b].rel_schema())
            .then_with(|| rels_by_oid[a].rel_name().cmp(rels_by_oid[b].rel_name()))
    });
    let id_set: HashSet<u32> = ids.iter().copied().collect();
    let mut placed: HashSet<u32> = HashSet::new();
    let mut out = Vec::with_capacity(ids.len());
    while out.len() < ids.len() {
        let mut progressed = false;
        for &oid in &ids {
            if placed.contains(&oid) {
                continue;
            }
            let deps_ready = meta
                .tables
                .get(&oid)
                .map(|t| {
                    t.view_deps
                        .iter()
                        .all(|d| !id_set.contains(d) || placed.contains(d))
                })
                .unwrap_or(true);
            if deps_ready {
                placed.insert(oid);
                out.push(oid);
                progressed = true;
            }
        }
        if !progressed {
            for &oid in &ids {
                if placed.insert(oid) {
                    out.push(oid);
                }
            }
        }
    }
    out
}

struct SchemaInfo {
    name: String,
    owner: u32,
}

struct SeqMeta {
    typid: u32,
    start: i64,
    increment: i64,
    max_val: i64,
    min_val: i64,
    cache: i64,
    cycle: bool,
}

struct RelInfo {
    oid: u32,
    schema: String,
    name: String,
    kind: String,
    is_partition: bool,
    owner: u32,
    rls: bool,
    force_rls: bool,
    is_populated: bool,
}

struct AttrInfo {
    attnum: i32,
    name: String,
    type_oid: u32,
    type_text: String,
    not_null: bool,
    generated: bool,
    default_expr: Option<String>,
    identity: String,
    collation_oid: u32,
    is_local: bool,
}

struct ConInfo {
    name: String,
    contype: String,
    relid: u32,
    def: String,
}

impl ViewSortable for RelInfo {
    fn rel_kind(&self) -> &str {
        &self.kind
    }

    fn rel_schema(&self) -> &str {
        &self.schema
    }

    fn rel_name(&self) -> &str {
        &self.name
    }
}

trait ViewSortable {
    fn rel_kind(&self) -> &str;
    fn rel_schema(&self) -> &str;
    fn rel_name(&self) -> &str;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serve_error(args: &[&str]) -> String {
        cmd_serve(args.iter().map(OsString::from))
            .expect_err("serve must reject these arguments")
            .to_string()
    }

    #[test]
    fn serve_rejects_bad_user_and_extension_args() {
        const PRIMARY: &str = "postgres://postgres@127.0.0.1:1/postgres";
        let err = serve_error(&["--user", "app", "--replica-of", PRIMARY]);
        assert!(
            err.contains("--user cannot be used with --replica-of"),
            "{err}"
        );
        let err = serve_error(&["--extension=vector", "--replica-of", PRIMARY]);
        assert!(
            err.contains("--extension cannot be used with --replica-of"),
            "{err}"
        );
        for args in [["--user", ""], ["--extension", ""], ["--user", "a\0b"]] {
            let err = serve_error(&args);
            assert!(err.contains("must be non-empty"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn serve_rejects_non_utf8_user() {
        let args = [
            OsString::from("--user"),
            OsStr::from_bytes(b"\xff").to_os_string(),
        ];
        let err = cmd_serve(args.into_iter())
            .expect_err("non-UTF-8 name")
            .to_string();
        assert!(err.contains("valid UTF-8"), "{err}");
    }

    #[test]
    fn urls_percent_encode_custom_user() {
        let server = Server::from_engine(Engine::in_memory().unwrap()).unwrap();
        for url in [
            server.url_for_user("a b@c", "app"),
            server.tcp_url_for_user("a b@c", "app"),
            server.tls_url_for_user("a b@c", "app"),
        ] {
            assert!(url.starts_with("postgres://a%20b%40c"), "{url}");
            assert!(url.contains("/app?"), "{url}");
        }
        assert_eq!(server.url("app"), server.url_for_user("postgres", "app"));
        assert_eq!(
            server.tcp_url("app"),
            server.tcp_url_for_user("postgres", "app")
        );
    }

    #[test]
    fn rfc3339_to_pg_micros_valid_and_edge_cases() {
        // Exact PostgreSQL epoch 2000-01-01T00:00:00Z -> 0
        assert_eq!(parse_rfc3339_to_pg_micros("2000-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(parse_rfc3339_to_pg_micros("2000-01-01 00:00:00z").unwrap(), 0);
        // Unix epoch 1970-01-01T00:00:00Z -> -PG_EPOCH_UNIX_MICROS
        assert_eq!(
            parse_rfc3339_to_pg_micros("1970-01-01T00:00:00Z").unwrap(),
            -bloodgres::ffi::PG_EPOCH_UNIX_MICROS
        );
        // Leap day in 2000 (divisible by 400) & 2024 (divisible by 4)
        assert_eq!(
            parse_rfc3339_to_pg_micros("2000-02-29T00:00:00Z").unwrap(),
            59 * 86_400 * 1_000_000
        );
        assert!(parse_rfc3339_to_pg_micros("2024-02-29T23:59:59.123456Z").is_ok());
        // Fractional digits & timezone offsets (+02:00 subtracts 2h; -05:30 adds 5h30m)
        assert_eq!(
            parse_rfc3339_to_pg_micros("2000-01-01T02:00:00.5+02:00").unwrap(),
            500_000
        );
        assert_eq!(
            parse_rfc3339_to_pg_micros("1999-12-31T18:30:00.000001-05:30").unwrap(),
            1
        );
        // Sub-microsecond digits truncate cleanly
        assert_eq!(
            parse_rfc3339_to_pg_micros("2000-01-01T00:00:00.123456789Z").unwrap(),
            123_456
        );

        // Strict rejections
        for bad in [
            "",
            "2000-01-01T00:00:00",         // missing tz
            "2000-01-01T00:00:00.Z",       // empty frac
            "2000-02-30T00:00:00Z",        // invalid Feb 30
            "1900-02-29T00:00:00Z",        // 1900 is NOT a leap year
            "2023-02-29T00:00:00Z",        // 2023 is NOT a leap year
            "2026-13-01T00:00:00Z",        // month 13
            "2026-00-01T00:00:00Z",        // month 0
            "2026-01-00T00:00:00Z",        // day 0
            "2026-01-01T24:00:00Z",        // hour 24
            "2026-01-01T00:60:00Z",        // minute 60
            "2026-01-01T00:00:60Z",        // second 60
            "2026-01-01T00:00:00+24:00",   // tz hour 24
            "2026-01-01T00:00:00+00:60",   // tz minute 60
            "2026-01-01T00:00:00Zextra",   // trailing junk
            "2026-01-01T00:00:00+0200",    // missing colon in tz
        ] {
            assert!(
                parse_rfc3339_to_pg_micros(bad).is_err(),
                "must reject invalid RFC-3339 {bad:?}"
            );
        }
    }

    #[test]
    fn sql_keywords_sorted_and_ident_quoting() {
        for pair in SQL_KEYWORDS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "SQL_KEYWORDS must be strictly sorted: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
        assert_eq!(fmt_ident("public"), "public");
        assert_eq!(fmt_ident("other"), "other");
        assert_eq!(fmt_ident("App Data"), "\"App Data\"");
        assert_eq!(fmt_ident("select"), "\"select\"");
        assert_eq!(fmt_ident("user"), "\"user\"");
        assert_eq!(qualify_ident("other", "b"), "other.b");
        assert_eq!(
            qualify_ident("App Data", "My Table"),
            "\"App Data\".\"My Table\""
        );
        assert_eq!(qualify_ident("", "a"), "public.a");
        assert_eq!(
            qualify_ident("My \"Quoted\" Schema", "t"),
            "\"My \"\"Quoted\"\" Schema\".t"
        );
    }

    #[test]
    fn fix_default_expr_and_fk_normalization() {
        let mut user_types = HashMap::new();
        user_types.insert(
            5001,
            MetaType {
                schema: "other".into(),
                name: "order_state".into(),
                typtype: "e".into(),
                typelem: 0,
                typrelid: 0,
            },
        );
        user_types.insert(
            5002,
            MetaType {
                schema: "other".into(),
                name: "my_date".into(),
                typtype: "d".into(),
                typelem: 0,
                typrelid: 0,
            },
        );
        let meta = ImageMeta {
            tables: HashMap::new(),
            indexes: HashMap::new(),
            functions: Vec::new(),
            triggers: Vec::new(),
            roles: Vec::new(),
            secs: Vec::new(),
            part_specs: HashMap::new(),
            part_links: HashMap::new(),
            propagated_child_indexes: HashSet::new(),
            part_index_links: Vec::new(),
            inherits: HashMap::new(),
            user_types,
        };
        // Enum bare default gets single-quoted + schema-qualified cast
        assert_eq!(
            fix_default_expr("new", 5001, &meta),
            "'new'::other.order_state"
        );
        assert_eq!(
            fix_default_expr("'new'::public.order_state", 5001, &meta),
            "'new'::other.order_state"
        );
        // Domain default expression (CURRENT_DATE, numeric literal) must NOT be single-quoted
        assert_eq!(fix_default_expr("CURRENT_DATE", 5002, &meta), "CURRENT_DATE");
        assert_eq!(fix_default_expr("42", 5002, &meta), "42");
        assert_eq!(
            fix_default_expr("'2026-01-01'::public.my_date", 5002, &meta),
            "'2026-01-01'::other.my_date"
        );
        // FK normalization strips trailing NOT VALID
        assert_eq!(
            normalize_fk_def("FOREIGN KEY (pid) REFERENCES other.orders(id) NOT VALID"),
            "FOREIGN KEY (pid) REFERENCES other.orders(id)"
        );
        assert_eq!(
            normalize_fk_def("FOREIGN KEY (pid) REFERENCES other.orders(id)"),
            "FOREIGN KEY (pid) REFERENCES other.orders(id)"
        );
    }
}
