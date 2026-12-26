//! Minimal standalone Bloodgres PostgreSQL v3.0 server for `psql` and external Laravel/app testing.
//!
//! Usage:
//!   cargo run --release --example serve_bloodgres -- [--memory | --dir /path/to/data] \
//!       [--db actaz] [--ready-file /tmp/bloodgres.env]

use std::env;
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::io::Read as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use bloodgres::Server;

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

fn random_hex(bytes: usize, attempt: u32) -> io::Result<String> {
    let mut buf = vec![0u8; bytes];
    #[cfg(unix)]
    {
        let _ = attempt;
        fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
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

/// Atomically publish `payload` to `path` via an unpredictable `0600` temp file in `path`'s
/// parent directory, so `TCP_URL`'s password is never exposed and symlink attacks are prevented.
fn write_ready_file(path: &Path, payload: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let pid = std::process::id();
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    for attempt in 0..32u32 {
        let suffix = random_hex(16, attempt)?;
        let tmp = parent.join(format!(".bloodgres-ready-{pid}-{suffix}.tmp"));
        match opts.open(&tmp) {
            Ok(mut file) => {
                let result = (|| -> io::Result<()> {
                    file.write_all(payload)?;
                    file.sync_all()?;
                    drop(file);
                    fs::rename(&tmp, path)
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
        "could not allocate unique temporary ready file",
    ))
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("serve_bloodgres: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut data_dir: Option<PathBuf> = None;
    let mut dbs: Vec<String> = Vec::new();
    let mut ready_file: Option<PathBuf> = None;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--memory" => data_dir = None,
            "--dir" => {
                let p = args.next().ok_or("--dir requires a path")?;
                data_dir = Some(PathBuf::from(p));
            }
            "--db" => {
                let name = args.next().ok_or("--db requires a database name")?;
                if name.is_empty() || name.contains('\0') {
                    return Err("--db name must be non-empty and must not contain NUL".into());
                }
                dbs.push(name);
            }
            "--ready-file" => {
                let p = args.next().ok_or("--ready-file requires a path")?;
                ready_file = Some(PathBuf::from(p));
            }
            "-h" | "--help" => {
                println!(
                    "Usage: serve_bloodgres [--memory | --dir PATH] [--db NAME ...] [--ready-file PATH]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    // Install signal handlers before publishing readiness so an immediate SIGTERM is never missed.
    let mut shutdown_signals = ShutdownSignals::install()?;

    let server = match &data_dir {
        Some(dir) => Server::open(dir)?,
        None => Server::in_memory()?,
    };

    // Pre-create requested databases on startup (ignoring 42P04 already-exists on durable reopen).
    if !dbs.is_empty() {
        let admin_url = server.tcp_url("postgres");
        let (client, conn) = tokio_postgres::connect(&admin_url, tokio_postgres::NoTls).await?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        for db in &dbs {
            if db == "postgres" {
                continue;
            }
            let sql = format!("CREATE DATABASE {}", quote_ident(db));
            match client.batch_execute(&sql).await {
                Ok(()) => {}
                Err(e) if e.code().map(|c| c.code()) == Some("42P04") => {}
                Err(e) => return Err(format!("CREATE DATABASE {db}: {e}").into()),
            }
        }
        drop(client);
        let _ = conn_task.await;
    }

    let primary_db = dbs.first().map(String::as_str).unwrap_or("postgres");
    let encoded_primary_db = percent_encode_path_segment(primary_db);
    let uds_url = server.url(&encoded_primary_db);
    let tcp_url = server.tcp_url(&encoded_primary_db);
    let port = server.port();

    let payload = format!(
        "UDS_URL={uds_url}\nTCP_URL={tcp_url}\nDATABASE_URL={uds_url}\nPORT={port}\n"
    );
    if let Some(path) = &ready_file {
        write_ready_file(path, payload.as_bytes())?;
    }
    print!("{payload}");
    io::stdout().flush()?;

    let shutdown_res = shutdown_signals.wait().await;

    // Close listeners and join every active session thread before checkpointing so no live
    // session can race the checkpoint, while retaining an `Engine` handle to surface any error
    // instead of letting `Engine::drop` silently discard it.
    let engine = server.engine().clone();
    drop(server);
    let checkpoint_res = if data_dir.is_some() {
        engine
            .checkpoint()
            .map_err(|e| format!("checkpoint on shutdown failed: {e}"))
    } else {
        Ok(())
    };
    drop(engine);

    shutdown_res?;
    checkpoint_res?;
    Ok(())
}

#[cfg(unix)]
struct ShutdownSignals {
    sigterm: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl ShutdownSignals {
    fn install() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            sigterm: signal(SignalKind::terminate())?,
        })
    }

    async fn wait(&mut self) -> io::Result<()> {
        tokio::select! {
            res = tokio::signal::ctrl_c() => res,
            _ = self.sigterm.recv() => Ok(()),
        }
    }
}

#[cfg(not(unix))]
struct ShutdownSignals;

#[cfg(not(unix))]
impl ShutdownSignals {
    fn install() -> io::Result<Self> {
        Ok(Self)
    }

    async fn wait(&mut self) -> io::Result<()> {
        tokio::signal::ctrl_c().await
    }
}
