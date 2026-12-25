//! Embedded PostgreSQL v3.0 wire-protocol server for zero-fork Laravel Rust & tokio-postgres use.
//!
//! Spawns a dedicated OS thread per session (with 8 MiB stack and automatic `bloodgres_thread_enter`
//! RAII registration), keeping Tokio's current-thread test runtimes completely unblocked and
//! allowing true multi-session concurrent MVCC (`SKIP LOCKED`, `outside_transaction()`, lock waits).

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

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

    /// Start a Bloodgres server on the database directory `path`, creating it (mode `0700` on
    /// Unix) if it does not exist. See [`Engine::open_dir`].
    ///
    /// This takes no cross-process lock; use [`shared`](crate::shared()) when more than one
    /// process may open the same directory.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_engine(Engine::open_dir(path)?)
    }

    /// Start a Bloodgres server backed by an existing [`Engine`] (e.g. a COW [`Engine::branch`]).
    pub fn from_engine(engine: Engine) -> Result<Self> {
        // Always bind an ephemeral loopback TCP port (works on Linux, macOS, and Windows).
        let tcp_listener = TcpListener::bind("127.0.0.1:0")?;
        let tcp_port = tcp_listener.local_addr()?.port();
        tcp_listener.set_nonblocking(true)?;

        // Built before any thread starts, so that an error below drops it and stops them.
        let mut server = Self {
            engine,
            shutdown: Arc::new(AtomicBool::new(false)),
            tcp_port,
            #[cfg(unix)]
            socket_dir: PathBuf::new(),
            accept_handles: Vec::new(),
        };
        {
            let eng = server.engine.clone();
            let stop = Arc::clone(&server.shutdown);
            server.accept_handles.push(
                thread::Builder::new()
                    .name("bloodgres-tcp-accept".into())
                    .spawn(move || accept_tcp_loop(tcp_listener, eng, stop))?,
            );
        }

        // On Unix, also bind a short 0700 Unix domain socket (always < 80 bytes, well below
        // Linux/macOS's 107-byte `sun_path` ceiling!) using PG's `.s.PGSQL.<port>` convention.
        #[cfg(unix)]
        {
            let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/bg-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            server.socket_dir = dir;
            let sock_path = server.socket_dir.join(format!(".s.PGSQL.{tcp_port}"));
            let unix_listener = UnixListener::bind(&sock_path)?;
            unix_listener.set_nonblocking(true)?;
            let eng = server.engine.clone();
            let stop = Arc::clone(&server.shutdown);
            server.accept_handles.push(
                thread::Builder::new()
                    .name("bloodgres-uds-accept".into())
                    .spawn(move || accept_unix_loop(unix_listener, eng, stop))?,
            );
        }

        Ok(server)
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
        format_tcp_url(self.tcp_port, database)
    }

    /// Preferred PostgreSQL connection URL: Unix domain socket on Unix (`5–20 µs` RTT),
    /// loopback TCP on Windows. Compatible with both `url::Url` (Laravel Rust 0.5.0) and `tokio-postgres`.
    pub fn url(&self, database: &str) -> String {
        #[cfg(unix)]
        {
            format_unix_url(self.tcp_port, &self.socket_dir, database)
        }
        #[cfg(not(unix))]
        {
            self.tcp_url(database)
        }
    }
}

pub(crate) fn format_tcp_url(port: u16, database: &str) -> String {
    format!("postgres://postgres@127.0.0.1:{port}/{database}?sslmode=disable")
}

#[cfg(unix)]
pub(crate) fn format_unix_url(port: u16, socket_dir: &Path, database: &str) -> String {
    format!(
        "postgres://postgres@localhost:{port}/{database}?host={}&sslmode=disable",
        socket_dir.display()
    )
}

impl Drop for Server {
    /// Closes every client connection and waits for the session threads, so the server holds no
    /// reference to the engine once this returns.
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        for handle in self.accept_handles.drain(..) {
            let _ = handle.join();
        }
        #[cfg(unix)]
        if !self.socket_dir.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.socket_dir);
        }
    }
}

/// A client connection the server can cut off from another thread.
trait HangUp: Send + Sync + 'static {
    fn hang_up(&self);
}

impl HangUp for TcpStream {
    fn hang_up(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }
}

#[cfg(unix)]
impl HangUp for UnixStream {
    fn hang_up(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }
}

/// The session threads of one accept loop.
struct Sessions<S> {
    // Weak: a finished session thread must close its socket so the client sees EOF.
    live: Vec<(Weak<S>, thread::JoinHandle<()>)>,
}

impl<S: HangUp> Sessions<S>
where
    for<'a> &'a S: Read + Write,
{
    fn new() -> Self {
        Self { live: Vec::new() }
    }

    fn spawn(&mut self, stream: S, engine: Engine, shutdown: Arc<AtomicBool>) {
        self.live.retain(|(_, handle)| !handle.is_finished());
        let stream = Arc::new(stream);
        let weak = Arc::downgrade(&stream);
        let spawned = thread::Builder::new()
            .name("bloodgres-session".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || run_session(&*stream, engine, &shutdown));
        if let Ok(handle) = spawned {
            self.live.push((weak, handle));
        }
    }

    /// Unblock every session's socket I/O, then join its thread.
    fn close(self) {
        for (stream, _) in &self.live {
            if let Some(stream) = stream.upgrade() {
                stream.hang_up();
            }
        }
        for (_, handle) in self.live {
            let _ = handle.join();
        }
    }
}

fn accept_tcp_loop(listener: TcpListener, engine: Engine, shutdown: Arc<AtomicBool>) {
    let mut sessions = Sessions::new();
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_nonblocking(false);
                sessions.spawn(stream, engine.clone(), Arc::clone(&shutdown));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_micros(250));
            }
            // e.g. an aborted handshake or running out of descriptors: keep serving.
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    sessions.close();
}

#[cfg(unix)]
fn accept_unix_loop(listener: UnixListener, engine: Engine, shutdown: Arc<AtomicBool>) {
    let mut sessions = Sessions::new();
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                sessions.spawn(stream, engine.clone(), Arc::clone(&shutdown));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_micros(250));
            }
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    sessions.close();
}

/// Serve one connection until the client leaves or the server shuts down.
fn run_session<S>(mut stream: &S, engine: Engine, shutdown: &AtomicBool)
where
    for<'a> &'a S: Read + Write,
{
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
}
