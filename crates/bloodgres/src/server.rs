//! Embedded PostgreSQL v3.0 wire-protocol server for zero-fork Laravel Rust & tokio-postgres use.
//!
//! Spawns a dedicated OS thread per session (with 8 MiB stack and automatic `bloodgres_thread_enter`
//! RAII registration), keeping Tokio's current-thread test runtimes completely unblocked and
//! allowing true multi-session concurrent MVCC (`SKIP LOCKED`, `outside_transaction()`, lock waits).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;

use crate::ffi::{Engine, FeedStatus, Result, Snapshot};

static SOCKET_SEQ: AtomicU64 = AtomicU64::new(1);

/// Running in-process PostgreSQL v3.0 server backed by a Bloodgres [`Engine`].
pub struct Server {
    engine: Engine,
    shutdown: Arc<AtomicBool>,
    tcp_port: u16,
    #[cfg(unix)]
    socket_dir: PathBuf,
    accept_handles: Vec<thread::JoinHandle<()>>,
}

impl Server {
    /// Start an in-memory Bloodgres server listening on both a short `0700` Unix domain socket
    /// (on Unix) and `127.0.0.1:<ephemeral>` loopback TCP.
    pub fn in_memory() -> Result<Self> {
        Self::from_engine(Engine::in_memory()?)
    }

    /// Start a Bloodgres server backed by an existing [`Engine`] (e.g. a COW [`Engine::branch`]).
    pub fn from_engine(engine: Engine) -> Result<Self> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut accept_handles = Vec::new();

        // Always bind an ephemeral loopback TCP port (works on Linux, macOS, and Windows).
        let tcp_listener = TcpListener::bind("127.0.0.1:0")?;
        let tcp_port = tcp_listener.local_addr()?.port();
        tcp_listener.set_nonblocking(true)?;
        {
            let eng = engine.clone();
            let stop = Arc::clone(&shutdown);
            accept_handles.push(
                thread::Builder::new()
                    .name("bloodgres-tcp-accept".into())
                    .spawn(move || accept_tcp_loop(tcp_listener, eng, stop))?,
            );
        }

        // On Unix, also bind a short 0700 Unix domain socket (always < 48 bytes, well below
        // Linux/macOS's 107-byte `sun_path` ceiling!) using PG's `.s.PGSQL.<port>` convention.
        #[cfg(unix)]
        let socket_dir = {
            let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/bg-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            let sock_path = dir.join(format!(".s.PGSQL.{tcp_port}"));
            let unix_listener = UnixListener::bind(&sock_path)?;
            unix_listener.set_nonblocking(true)?;
            let eng = engine.clone();
            let stop = Arc::clone(&shutdown);
            accept_handles.push(
                thread::Builder::new()
                    .name("bloodgres-uds-accept".into())
                    .spawn(move || accept_unix_loop(unix_listener, eng, stop))?,
            );
            dir
        };

        Ok(Self {
            engine,
            shutdown,
            tcp_port,
            #[cfg(unix)]
            socket_dir,
            accept_handles,
        })
    }

    /// Access the underlying Bloodgres [`Engine`] (for COW snapshots, branching, WAL metrics).
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Capture a template snapshot of the current committed state.
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.engine.snapshot()
    }

    /// Spawn a brand-new isolated [`Server`] branched from `snap` in sub-millisecond time.
    pub fn branch_server(&self, snap: Snapshot) -> Result<Self> {
        let child = self.engine.branch(snap)?;
        Self::from_engine(child)
    }

    /// Ephemeral loopback TCP port.
    pub fn port(&self) -> u16 {
        self.tcp_port
    }

    /// Unix socket directory containing `.s.PGSQL.<port>` (for `PostgresOptions::socket`).
    #[cfg(unix)]
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    /// PostgreSQL connection URL over loopback TCP (`sslmode=disable`), usable directly as
    /// `DATABASE_URL` in Laravel Rust 0.5.0 and `tokio-postgres`.
    pub fn tcp_url(&self, database: &str) -> String {
        format!(
            "postgres://postgres@127.0.0.1:{}/{database}?sslmode=disable",
            self.tcp_port
        )
    }

    /// Preferred PostgreSQL connection URL: Unix domain socket on Unix (`5–20 µs` RTT),
    /// loopback TCP on Windows. Compatible with both `url::Url` (Laravel Rust 0.5.0) and `tokio-postgres`.
    pub fn url(&self, database: &str) -> String {
        #[cfg(unix)]
        {
            format!(
                "postgres://postgres@localhost:{}/{database}?host={}&sslmode=disable",
                self.tcp_port,
                self.socket_dir.display()
            )
        }
        #[cfg(not(unix))]
        {
            self.tcp_url(database)
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        for handle in self.accept_handles.drain(..) {
            let _ = handle.join();
        }
        #[cfg(unix)]
        {
            let _ = std::fs::remove_dir_all(&self.socket_dir);
        }
    }
}

fn accept_tcp_loop(listener: TcpListener, engine: Engine, shutdown: Arc<AtomicBool>) {
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_nonblocking(false);
                spawn_session_thread(stream, engine.clone(), Arc::clone(&shutdown));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_micros(250));
            }
            Err(_) => break,
        }
    }
}

#[cfg(unix)]
fn accept_unix_loop(listener: UnixListener, engine: Engine, shutdown: Arc<AtomicBool>) {
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                spawn_session_thread(stream, engine.clone(), Arc::clone(&shutdown));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_micros(250));
            }
            Err(_) => break,
        }
    }
}

fn spawn_session_thread<S>(mut stream: S, engine: Engine, shutdown: Arc<AtomicBool>)
where
    S: Read + Write + Send + 'static,
{
    let _ = thread::Builder::new()
        .name("bloodgres-session".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let Ok(mut session) = engine.open_session() else {
                return;
            };
            let mut rx = vec![0u8; 8192];
            let mut tx = vec![0u8; 8192];
            loop {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                let n = match stream.read(&mut rx) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let mut input: &[u8] = &rx[..n];
                loop {
                    match session.feed(input, &mut tx) {
                        Ok(FeedStatus::Ok(written)) => {
                            if written > 0 && stream.write_all(&tx[..written]).is_err() {
                                return;
                            }
                            break;
                        }
                        Ok(FeedStatus::NeedMore) => break,
                        Ok(FeedStatus::WouldBlock) => {
                            // Resumable row-lock wait: sleep briefly so the lock holder can
                            // commit, then re-enter `feed` with empty input to retry cleanly!
                            input = &[];
                            if shutdown.load(Ordering::Acquire) {
                                return;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                        Ok(FeedStatus::Terminated) => return,
                        Err(_) => return,
                    }
                }
            }
        });
}
