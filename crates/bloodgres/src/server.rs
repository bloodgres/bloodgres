//! Embedded PostgreSQL v3.0 wire-protocol server for zero-fork Laravel Rust & tokio-postgres use.
//!
//! Spawns a dedicated OS thread per session (with 8 MiB stack and automatic `bloodgres_thread_enter`
//! RAII registration), keeping Tokio's current-thread test runtimes completely unblocked and
//! allowing true multi-session concurrent MVCC (`SKIP LOCKED`, `outside_transaction()`, lock waits).

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

use crate::ffi::{Engine, Error, FeedStatus, Result, Session, Snapshot};

/// Concurrent sessions per listener. Each listener counts its own, so that a flood of TCP
/// connections cannot lock out the Unix socket.
const MAX_SESSIONS: usize = 512;
/// How long a client has to complete its startup / authentication handshake.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the 8-byte `(pid, secret)` body of a 16-byte `CancelRequest`.
const CANCEL_BODY_TIMEOUT: Duration = Duration::from_millis(500);
/// Largest startup packet read from a client that has not authenticated.
const MAX_STARTUP_BYTES: usize = 64 * 1024;
/// Largest password message read from a client that has not authenticated.
const MAX_PASSWORD_BYTES: usize = 1024;
/// A session's receive buffer, and the size its send buffer returns to.
const BUFFER_BYTES: usize = 8192;

/// Running in-process PostgreSQL v3.0 server backed by a Bloodgres [`Engine`].
pub struct Server {
    engine: Engine,
    shutdown: Arc<AtomicBool>,
    tcp_port: u16,
    /// Password every loopback TCP client must present.
    tcp_token: Arc<str>,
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
        let tcp_token: Arc<str> = random_hex(16)?.into();

        // Built before any thread starts, so that an error below drops it and stops them.
        let mut server = Self {
            engine,
            shutdown: Arc::new(AtomicBool::new(false)),
            tcp_port,
            tcp_token,
            #[cfg(unix)]
            socket_dir: PathBuf::new(),
            accept_handles: Vec::new(),
        };
        {
            let eng = server.engine.clone();
            let stop = Arc::clone(&server.shutdown);
            let token = Arc::clone(&server.tcp_token);
            server.accept_handles.push(
                thread::Builder::new()
                    .name("bloodgres-tcp-accept".into())
                    .spawn(move || accept_tcp_loop(tcp_listener, eng, stop, token))?,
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
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path too long").into());
            }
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
    /// password, so treat it as a secret.
    pub fn tcp_url(&self, database: &str) -> String {
        format_tcp_url(self.tcp_port, &self.tcp_token, database)
    }

    pub(crate) fn tcp_token(&self) -> &str {
        &self.tcp_token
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

pub(crate) fn format_tcp_url(port: u16, token: &str, database: &str) -> String {
    format!("postgres://postgres:{token}@127.0.0.1:{port}/{database}?sslmode=disable")
}

/// `bytes` random bytes, as lowercase hex.
pub(crate) fn random_hex(bytes: usize) -> io::Result<String> {
    let mut random = vec![0u8; bytes];
    #[cfg(unix)]
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    // Without `/dev/urandom`: SipHash under keys the standard library seeds from the OS.
    #[cfg(not(unix))]
    for chunk in random.chunks_mut(8) {
        use std::hash::{BuildHasher, RandomState};
        let word = RandomState::new().hash_one(std::process::id()).to_le_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Create a new `/tmp/bg-<pid>-<8 hex>` directory with mode `0700`. An existing path is never
/// reused or removed, whoever it belongs to.
#[cfg(unix)]
fn create_socket_dir() -> io::Result<PathBuf> {
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    for _ in 0..16 {
        let dir = PathBuf::from(format!("/tmp/bg-{}-{}", std::process::id(), random_hex(4)?));
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free socket directory in /tmp"))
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

/// A client connection the server can configure and cut off from another thread.
trait ClientStream: Send + Sync + 'static {
    fn hang_up(&self);
    fn shutdown_write(&self);
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl ClientStream for TcpStream {
    fn hang_up(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }

    fn shutdown_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }
}

#[cfg(unix)]
impl ClientStream for UnixStream {
    fn hang_up(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }

    fn shutdown_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        UnixStream::set_read_timeout(self, timeout)
    }
}

/// The session threads of one accept loop.
struct Sessions<S> {
    // Weak: a finished session thread must close its socket so the client sees EOF.
    live: Vec<(Weak<S>, thread::JoinHandle<()>)>,
}

impl<S: ClientStream> Sessions<S>
where
    for<'a> &'a S: Read + Write,
{
    fn new() -> Self {
        Self { live: Vec::new() }
    }

    /// Serve `stream` on its own thread. `admit` runs there first, before any Blood session
    /// exists: it handles `CancelRequest` or returns the bytes to open the session with, or
    /// `None` to hang up.
    fn spawn<A>(&mut self, stream: S, engine: Engine, shutdown: Arc<AtomicBool>, admit: A)
    where
        A: FnOnce(&S, &Engine, &AtomicBool) -> Option<Vec<u8>> + Send + 'static,
    {
        self.live.retain(|(_, handle)| !handle.is_finished());
        if self.live.len() >= MAX_SESSIONS {
            let refusal = fatal_error("53300", "sorry, too many clients already");
            let _ = (&stream).write_all(&refusal);
            return;
        }
        let stream = Arc::new(stream);
        let weak = Arc::downgrade(&stream);
        let spawned = thread::Builder::new()
            .name("bloodgres-session".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                if let Some(startup) = admit(&stream, &engine, &shutdown) {
                    run_session(&*stream, engine, &shutdown, &startup);
                }
            });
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

fn accept_tcp_loop(listener: TcpListener, engine: Engine, shutdown: Arc<AtomicBool>, token: Arc<str>) {
    let mut sessions = Sessions::new();
    while !shutdown.load(Ordering::Acquire) {
        if engine.is_poisoned() {
            shut_down_poisoned(&shutdown, None);
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_nonblocking(false);
                let token = Arc::clone(&token);
                sessions.spawn(
                    stream,
                    engine.clone(),
                    Arc::clone(&shutdown),
                    move |stream, engine, shutdown| authenticate(stream, engine, shutdown, &token),
                );
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_micros(250));
            }
            // e.g. an aborted handshake or running out of descriptors: keep serving.
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    // Refuse new connections while the sessions are still winding down.
    drop(listener);
    sessions.close();
}

#[cfg(unix)]
fn accept_unix_loop(listener: UnixListener, engine: Engine, shutdown: Arc<AtomicBool>) {
    let mut sessions = Sessions::new();
    while !shutdown.load(Ordering::Acquire) {
        if engine.is_poisoned() {
            shut_down_poisoned(&shutdown, None);
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                // Only this user can reach the socket, so no password is requested, but we still
                // intercept `CancelRequest` before opening a Blood session so cancellation never
                // blocks behind an executing query's engine lock.
                sessions.spawn(stream, engine.clone(), Arc::clone(&shutdown), admit_unix);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_micros(250));
            }
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    drop(listener);
    sessions.close();
}

/// Stop the whole server after a trap, and log why.
fn shut_down_poisoned(shutdown: &AtomicBool, cause: Option<&Error>) {
    let first = !shutdown.swap(true, Ordering::AcqRel);
    if worth_logging(first, cause) {
        eprintln!("bloodgres: shutting down: {}", cause.unwrap_or(&Error::Poisoned));
    }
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

fn handle_cancel(engine: &Engine, shutdown: &AtomicBool, pid: i32, secret: i32) {
    match engine.cancel_query(pid, secret) {
        Ok(_) => {}
        Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
            shut_down_poisoned(shutdown, Some(&e));
        }
        Err(e) => {
            eprintln!("bloodgres: cancel request failed: {e}");
        }
    }
}

#[cfg(unix)]
fn admit_unix(stream: &UnixStream, engine: &Engine, shutdown: &AtomicBool) -> Option<Vec<u8>> {
    let deadline = Instant::now() + AUTH_TIMEOUT;
    match read_initial_frame(stream, deadline)? {
        InitialFrame::Cancel { pid, secret } => {
            handle_cancel(engine, shutdown, pid, secret);
            None
        }
        InitialFrame::Startup(startup) => {
            stream.set_read_timeout(None).ok()?;
            Some(startup)
        }
    }
}

/// Ask a TCP client for the server's password (`AuthenticationCleartextPassword`; the
/// connection never leaves the loopback interface), except for PostgreSQL `CancelRequest`
/// connections which authenticate solely via the 32-bit `secret_key` and close immediately.
/// Returns the client's `StartupMessage` once it has proved it knows `token`.
fn authenticate(
    stream: &TcpStream,
    engine: &Engine,
    shutdown: &AtomicBool,
    token: &str,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + AUTH_TIMEOUT;
    let startup = match read_initial_frame(stream, deadline)? {
        InitialFrame::Cancel { pid, secret } => {
            handle_cancel(engine, shutdown, pid, secret);
            return None;
        }
        InitialFrame::Startup(startup) => startup,
    };
    let mut writer = stream;
    writer.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).ok()?;
    if !read_password(stream, deadline).is_some_and(|p| ct_eq(&p, token.as_bytes())) {
        reject(stream, "28P01", "password authentication failed", deadline);
        return None;
    }
    // An authenticated session may idle for as long as it likes.
    stream.set_read_timeout(None).ok()?;
    Some(startup)
}

/// Read the initial untagged PostgreSQL frame (`StartupMessage` or `CancelRequest`), after turning
/// down any offer of SSL or GSSAPI encryption.
fn read_initial_frame<S: ClientStream>(stream: &S, deadline: Instant) -> Option<InitialFrame>
where
    for<'a> &'a S: Read + Write,
{
    const PROTOCOL_3_0: u32 = 196_608;
    const CANCEL_REQUEST: u32 = 80_877_102;
    const SSL_REQUEST: u32 = 80_877_103;
    const GSSENC_REQUEST: u32 = 80_877_104;
    // At most one `SSLRequest` and one `GSSENCRequest` precede the startup or cancel message.
    for _ in 0..3 {
        let mut frame = vec![0u8; 8];
        read_exact_by(stream, &mut frame, deadline)?;
        let len = u32::from_be_bytes(frame[..4].try_into().ok()?) as usize;
        if !(8..=MAX_STARTUP_BYTES).contains(&len) {
            return None;
        }
        match u32::from_be_bytes(frame[4..].try_into().ok()?) {
            SSL_REQUEST | GSSENC_REQUEST if len == 8 => {
                let mut writer = stream;
                writer.write_all(b"N").ok()?;
            }
            PROTOCOL_3_0 => {
                frame.resize(len, 0);
                read_exact_by(stream, &mut frame[8..], deadline)?;
                return Some(InitialFrame::Startup(frame));
            }
            CANCEL_REQUEST => {
                if len != 16 {
                    return None;
                }
                let mut payload = [0u8; 8];
                let cancel_deadline = deadline.min(Instant::now() + CANCEL_BODY_TIMEOUT);
                read_exact_by(stream, &mut payload, cancel_deadline)?;
                let pid = i32::from_be_bytes(payload[..4].try_into().ok()?);
                let secret = i32::from_be_bytes(payload[4..8].try_into().ok()?);
                return Some(InitialFrame::Cancel { pid, secret });
            }
            _ => {
                reject(stream, "0A000", "unsupported frontend protocol", deadline);
                return None;
            }
        }
    }
    None
}

/// The password in a `PasswordMessage`; `None` for anything else.
fn read_password(stream: &TcpStream, deadline: Instant) -> Option<Vec<u8>> {
    let mut header = [0u8; 5];
    read_exact_by(stream, &mut header, deadline)?;
    let len = u32::from_be_bytes(header[1..].try_into().ok()?) as usize;
    if header[0] != b'p' || !(5..=MAX_PASSWORD_BYTES).contains(&len) {
        return None;
    }
    let mut password = vec![0u8; len - 4];
    read_exact_by(stream, &mut password, deadline)?;
    (password.pop() == Some(0)).then_some(password)
}

/// `read_exact` that gives up at `deadline`, however slowly the bytes arrive.
fn read_exact_by<S: ClientStream>(mut stream: &S, mut buf: &mut [u8], deadline: Instant) -> Option<()>
where
    for<'a> &'a S: Read,
{
    while !buf.is_empty() {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        stream.set_read_timeout(Some(left)).ok()?;
        match stream.read(buf) {
            Ok(0) => return None,
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(())
}

/// Send a fatal error and close the connection.
fn reject<S: ClientStream>(mut stream: &S, code: &str, message: &str, deadline: Instant)
where
    for<'a> &'a S: Read + Write,
{
    let _ = stream.write_all(&fatal_error(code, message));
    stream.shutdown_write();
    // Closing with unread input would reset the connection and could lose the error.
    let deadline = deadline.min(Instant::now() + Duration::from_millis(250));
    let mut discard = [0u8; 1024];
    // Ends when the client closes, or at the deadline.
    while read_exact_by(stream, &mut discard, deadline).is_some() {}
    stream.hang_up();
}

/// A PostgreSQL `ErrorResponse` of severity `FATAL`.
fn fatal_error(code: &str, message: &str) -> Vec<u8> {
    let mut fields = Vec::new();
    for (tag, value) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', code), (b'M', message)] {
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

/// Compare without stopping at the first difference. The length of the token is no secret.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && std::hint::black_box(a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y))) == 0
}

/// Serve one connection until the client leaves or the server shuts down. `startup` is what was
/// already read from the client.
fn run_session<S>(mut stream: &S, engine: Engine, shutdown: &AtomicBool, startup: &[u8])
where
    for<'a> &'a S: Read + Write,
{
    let mut session = match engine.open_session() {
        Ok(session) => session,
        Err(e) => {
            if engine.is_poisoned() {
                shut_down_poisoned(shutdown, Some(&e));
            }
            return;
        }
    };
    let mut rx = vec![0u8; BUFFER_BYTES];
    let mut tx = vec![0u8; BUFFER_BYTES];
    if !startup.is_empty() && !pump(&mut session, stream, startup, &mut tx, shutdown) {
        return;
    }
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let n = match stream.read(&mut rx) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if !pump(&mut session, stream, &rx[..n], &mut tx, shutdown) {
            break;
        }
    }
}

/// Feed `input` to the session and send what it answers. `false` ends the connection.
fn pump<S>(
    session: &mut Session,
    mut stream: &S,
    mut input: &[u8],
    tx: &mut Vec<u8>,
    shutdown: &AtomicBool,
) -> bool
where
    for<'a> &'a S: Read + Write,
{
    loop {
        match session.feed(input, tx) {
            Ok(FeedStatus::Ok(written)) => {
                let sent = written == 0 || stream.write_all(&tx[..written]).is_ok();
                // One large result must not stay allocated for the life of the session.
                if tx.len() > 64 * 1024 {
                    tx.truncate(BUFFER_BYTES);
                    tx.shrink_to_fit();
                }
                return sent;
            }
            Ok(FeedStatus::NeedMore) => return true,
            Ok(FeedStatus::WouldBlock) => {
                // Resumable row-lock wait: sleep briefly so the lock holder can
                // commit, then re-enter `feed` with empty input to retry cleanly!
                input = &[];
                if shutdown.load(Ordering::Acquire) {
                    return false;
                }
                thread::sleep(Duration::from_millis(1));
            }
            Ok(FeedStatus::Terminated) => return false,
            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
                shut_down_poisoned(shutdown, Some(&e));
                return false;
            }
            Err(e) => {
                eprintln!("bloodgres: closing a session: {e}");
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(checkpointed("healthy", false), "closing a healthy engine checkpoints");
        assert!(!checkpointed("poisoned", true), "a poisoned engine was written out");
        let _ = std::fs::remove_dir_all(&root);
    }
}
