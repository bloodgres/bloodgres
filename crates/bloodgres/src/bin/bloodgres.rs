//! Pure-`std` `bloodgres` CLI binary (`serve`, `snapshot`, `restore`, `verify`).
//!
//! Intentionally depends only on the Rust standard library and `bloodgres` (zero Tokio, zero
//! external CLI parser crates).

use std::collections::HashSet;
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use bloodgres::{Engine, FeedStatus, Server, Session, SharedHandle};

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

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("bloodgres: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        print_main_help();
        return Err("missing subcommand (expected serve, snapshot, restore, or verify)".into());
    };
    match cmd.as_str() {
        "serve" => cmd_serve(args),
        "snapshot" => cmd_snapshot(args),
        "restore" => cmd_restore(args),
        "verify" => cmd_verify(args),
        "-h" | "--help" | "help" => {
            print_main_help();
            Ok(())
        }
        "-V" | "--version" => {
            println!("bloodgres {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => {
            print_main_help();
            Err(format!("unknown subcommand: {other}").into())
        }
    }
}

fn print_main_help() {
    println!(
        "bloodgres {} — embeddable PostgreSQL-dialect database CLI\n\
         \n\
         Usage:\n\
         \x20 bloodgres serve [--memory | --dir PATH] [--db NAME ...] [--ready-file PATH]\n\
         \x20 bloodgres snapshot --dir PATH --out FILE\n\
         \x20 bloodgres restore --in FILE --dir PATH [--force]\n\
         \x20 bloodgres verify FILE\n\
         \n\
         Options:\n\
         \x20 -h, --help     Show help\n\
         \x20 -V, --version  Show version",
        env!("CARGO_PKG_VERSION")
    );
}

// --- `bloodgres serve` ---

fn cmd_serve(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut use_memory = false;
    let mut data_dir: Option<PathBuf> = None;
    let mut dbs: Vec<String> = Vec::new();
    let mut ready_file: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        if arg == "--memory" {
            use_memory = true;
        } else if let Some(val) = take_opt(&arg, "--dir", &mut args)? {
            data_dir = Some(PathBuf::from(val));
        } else if let Some(name) = take_opt(&arg, "--db", &mut args)? {
            if name.is_empty() || name.contains('\0') {
                return Err("--db name must be non-empty and must not contain NUL".into());
            }
            dbs.push(name);
        } else if let Some(val) = take_opt(&arg, "--ready-file", &mut args)? {
            ready_file = Some(PathBuf::from(val));
        } else if arg == "-h" || arg == "--help" {
            println!(
                "Usage: bloodgres serve [--memory | --dir PATH] [--db NAME ...] [--ready-file PATH]"
            );
            return Ok(());
        } else {
            return Err(format!("serve: unknown argument: {arg}").into());
        }
    }

    if use_memory && data_dir.is_some() {
        return Err("serve: --memory and --dir cannot be used together".into());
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

    let handle = match &data_dir {
        Some(dir) => {
            let shared = bloodgres::shared(dir)?;
            if !shared.is_owner() {
                return Err(format!(
                    "serve: {} is already owned by another running Bloodgres server (port {})",
                    dir.display(),
                    shared.port()
                )
                .into());
            }
            precreate_databases(shared.server().expect("owner").engine(), &dbs)?;
            ServeHandle::Dir(shared)
        }
        None => {
            let engine = Engine::in_memory()?;
            precreate_databases(&engine, &dbs)?;
            ServeHandle::Memory(Server::from_engine(engine)?)
        }
    };

    let server = handle.server();
    let primary_db = dbs.first().map(String::as_str).unwrap_or("postgres");
    let encoded_primary_db = percent_encode_path_segment(primary_db);
    let uds_url = server.url(&encoded_primary_db);
    let tcp_url = server.tcp_url(&encoded_primary_db);
    let port = server.port();

    let payload =
        format!("UDS_URL={uds_url}\nTCP_URL={tcp_url}\nDATABASE_URL={uds_url}\nPORT={port}\n");
    if let Some(path) = &ready_file {
        write_file_atomic_0600(path, payload.as_bytes(), ".bloodgres-ready")?;
    }
    print!("{payload}");
    io::stdout().flush()?;

    while !SHUTDOWN_REQUESTED.load(Ordering::Acquire) && !handle.server().engine().is_poisoned() {
        thread::sleep(Duration::from_millis(25));
    }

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

fn cmd_snapshot(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut dir: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        if let Some(val) = take_opt(&arg, "--dir", &mut args)? {
            dir = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt(&arg, "--out", &mut args)? {
            out = Some(PathBuf::from(val));
        } else if arg == "-h" || arg == "--help" {
            println!("Usage: bloodgres snapshot --dir PATH --out FILE");
            return Ok(());
        } else {
            return Err(format!("snapshot: unknown argument: {arg}").into());
        }
    }

    let dir = dir.ok_or("snapshot: --dir PATH is required")?;
    let out = out.ok_or("snapshot: --out FILE is required")?;

    // Normalize trailing slashes so symlink checks see the link itself, and refuse missing dirs
    // so a typo never creates an empty database directory.
    let norm_dir: PathBuf = dir.components().collect();
    let meta = fs::symlink_metadata(&norm_dir)
        .map_err(|e| format!("snapshot: cannot access {}: {e}", norm_dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "snapshot: database directory {} must not be a symlink",
            norm_dir.display()
        )
        .into());
    }
    if !meta.is_dir() {
        return Err(format!(
            "snapshot: {} is not a directory",
            norm_dir.display()
        )
        .into());
    }

    let _owner_lock = try_lock_existing_owner_lock(&norm_dir)?;

    let engine = Engine::open_dir(&norm_dir)?;
    let image = engine.dump_image()?;
    drop(engine);

    write_file_atomic_0600(&out, &image, ".bloodgres-snap")?;
    println!("Snapshot written: {} ({} bytes)", out.display(), image.len());
    Ok(())
}

// --- `bloodgres restore` ---

fn cmd_restore(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut input: Option<PathBuf> = None;
    let mut dir: Option<PathBuf> = None;
    let mut force = false;

    while let Some(arg) = args.next() {
        if let Some(val) = take_opt(&arg, "--in", &mut args)? {
            input = Some(PathBuf::from(val));
        } else if let Some(val) = take_opt(&arg, "--dir", &mut args)? {
            dir = Some(PathBuf::from(val));
        } else if arg == "--force" {
            force = true;
        } else if arg == "-h" || arg == "--help" {
            println!("Usage: bloodgres restore --in FILE --dir PATH [--force]");
            return Ok(());
        } else {
            return Err(format!("restore: unknown argument: {arg}").into());
        }
    }

    let input = input.ok_or("restore: --in FILE is required")?;
    let dir = dir.ok_or("restore: --dir PATH is required")?;

    let image = read_image_file(&input)?;
    if force {
        Engine::restore_image_to_dir_force(&image, &dir)?;
    } else {
        Engine::restore_image_to_dir(&image, &dir)?;
    }

    let (version, next_xid) = parse_image_header(&image);
    println!(
        "Restored {} bytes from {} to {} (format v{}, next_xid={}, CRC32C and schema verified)",
        image.len(),
        input.display(),
        dir.join("db.bg").display(),
        version,
        next_xid
    );
    Ok(())
}

// --- `bloodgres verify` ---

fn cmd_verify(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut file: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        if arg == "-h" || arg == "--help" {
            println!("Usage: bloodgres verify FILE");
            return Ok(());
        } else if let Some(val) = take_opt(&arg, "--in", &mut args)? {
            if file.is_some() {
                return Err("verify: multiple input files specified".into());
            }
            file = Some(PathBuf::from(val));
        } else if arg.starts_with('-') {
            return Err(format!("verify: unknown argument: {arg}").into());
        } else if file.is_some() {
            return Err(format!("verify: unexpected argument: {arg}").into());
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
    println!(
        "OK: {} ({} bytes, format v{}, next_xid={})",
        file.display(),
        image.len(),
        version,
        next_xid
    );
    Ok(())
}

// --- Helpers ---

fn take_opt(
    arg: &str,
    flag: &str,
    rest: &mut impl Iterator<Item = String>,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if arg == flag {
        let val = rest
            .next()
            .ok_or_else(|| format!("{flag} requires a value"))?;
        return Ok(Some(val));
    }
    if let Some(prefix) = arg.strip_prefix(flag)
        && let Some(val) = prefix.strip_prefix('=')
    {
        return Ok(Some(val.to_owned()));
    }
    Ok(None)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Percent-encode a single URI path segment per RFC 3986 (leaving unreserved bytes intact).
fn percent_encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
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

/// Acquire an exclusive non-blocking lock on `dir/owner.lock` if it exists, preventing a snapshot
/// from racing an active `bloodgres::shared` owner process.
fn try_lock_existing_owner_lock(dir: &Path) -> io::Result<Option<File>> {
    let lock_path = dir.join("owner.lock");
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", lock_path.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(_) => {}
    }

    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    let file = options.open(&lock_path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", lock_path.display()),
        ));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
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
