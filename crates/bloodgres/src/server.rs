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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
/// Extra concurrent handler threads reserved above [`MAX_SESSIONS`] to read the initial frame so
/// `CancelRequest` succeeds even when all session slots are busy.
const CANCEL_HEADROOM: usize = 16;
/// Initial-frame deadline when a connection enters through [`CANCEL_HEADROOM`] while all session
/// slots are full.
const CANCEL_HEADROOM_TIMEOUT: Duration = Duration::from_secs(1);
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
        Self::from_engine_with_max_sessions(engine, MAX_SESSIONS)
    }

    fn from_engine_with_max_sessions(engine: Engine, max_sessions: usize) -> Result<Self> {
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
                    .spawn(move || accept_tcp_loop(tcp_listener, eng, stop, token, max_sessions))?,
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
                    .spawn(move || accept_unix_loop(unix_listener, eng, stop, max_sessions))?,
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
    /// Cancels active queries, closes every client connection, and waits for the session threads,
    /// so the server holds no reference to the engine once this returns.
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if !self.engine.is_poisoned() {
            let _ = self.engine.cancel_all();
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

/// The session threads of one accept loop.
struct Sessions<S> {
    // Weak: a finished session thread must close its socket so the client sees EOF.
    live: Vec<(Weak<S>, thread::JoinHandle<()>)>,
    active: Arc<AtomicUsize>,
    max_sessions: usize,
}

impl<S: ClientStream> Sessions<S>
where
    for<'a> &'a S: Read + Write,
{
    fn new(max_sessions: usize) -> Self {
        Self {
            live: Vec::new(),
            active: Arc::new(AtomicUsize::new(0)),
            max_sessions,
        }
    }

    /// Serve `stream` on its own thread. `admit` runs there first, before any Blood session
    /// exists: it handles `CancelRequest` (even when all `max_sessions` slots are busy) or
    /// acquires a session slot and returns the bytes to open the session with, or `None` to hang
    /// up.
    fn spawn<A>(&mut self, stream: S, engine: Engine, shutdown: Arc<AtomicBool>, admit: A)
    where
        A: FnOnce(&S, &Engine, &AtomicBool, &Arc<AtomicUsize>, usize) -> Option<(Vec<u8>, SessionSlotGuard)>
            + Send
            + 'static,
    {
        self.live.retain(|(_, handle)| !handle.is_finished());
        if self.live.len() >= self.max_sessions.saturating_add(CANCEL_HEADROOM) {
            let refusal = fatal_error("53300", "sorry, too many clients already");
            let _ = (&stream).write_all(&refusal);
            return;
        }
        let stream = Arc::new(stream);
        let weak = Arc::downgrade(&stream);
        let active = Arc::clone(&self.active);
        let max_sessions = self.max_sessions;
        let spawned = thread::Builder::new()
            .name("bloodgres-session".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                if let Some((startup, slot)) =
                    admit(&stream, &engine, &shutdown, &active, max_sessions)
                {
                    run_session(&*stream, engine, &shutdown, &startup);
                    drop(slot);
                }
            });
        match spawned {
            Ok(handle) => self.live.push((weak, handle)),
            Err(e) => eprintln!("bloodgres: failed to spawn session thread: {e}"),
        }
    }

    /// Unblock every session's socket I/O, re-signal query cancellation, and join every thread.
    fn close(self, engine: &Engine) {
        for (stream, _) in &self.live {
            if let Some(stream) = stream.upgrade() {
                stream.hang_up();
            }
        }
        if !engine.is_poisoned() {
            let _ = engine.cancel_all();
        }
        for (_, handle) in self.live {
            let mut re_signals = 0u32;
            while !handle.is_finished() && re_signals < 100 && !engine.is_poisoned() {
                if re_signals < 3 {
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
                let _ = engine.cancel_all();
                re_signals += 1;
            }
            let _ = handle.join();
        }
    }
}

fn accept_tcp_loop(
    listener: TcpListener,
    engine: Engine,
    shutdown: Arc<AtomicBool>,
    token: Arc<str>,
    max_sessions: usize,
) {
    let mut sessions = Sessions::new(max_sessions);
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
                    move |stream, engine, shutdown, active, max_sessions| {
                        authenticate(stream, engine, shutdown, &token, active, max_sessions)
                    },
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
    sessions.close(&engine);
}

#[cfg(unix)]
fn accept_unix_loop(
    listener: UnixListener,
    engine: Engine,
    shutdown: Arc<AtomicBool>,
    max_sessions: usize,
) {
    let mut sessions = Sessions::new(max_sessions);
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
    sessions.close(&engine);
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

fn initial_frame_deadline(active: &AtomicUsize, max_sessions: usize) -> Instant {
    if active.load(Ordering::Acquire) >= max_sessions {
        Instant::now() + CANCEL_HEADROOM_TIMEOUT
    } else {
        Instant::now() + AUTH_TIMEOUT
    }
}

#[cfg(unix)]
fn admit_unix(
    stream: &UnixStream,
    engine: &Engine,
    shutdown: &AtomicBool,
    active: &Arc<AtomicUsize>,
    max_sessions: usize,
) -> Option<(Vec<u8>, SessionSlotGuard)> {
    let deadline = initial_frame_deadline(active, max_sessions);
    match read_initial_frame(stream, deadline)? {
        InitialFrame::Cancel { pid, secret } => {
            handle_cancel(engine, shutdown, pid, secret);
            None
        }
        InitialFrame::Startup(startup) => {
            let Some(slot) = SessionSlotGuard::try_acquire(active, max_sessions) else {
                reject(stream, "53300", "sorry, too many clients already", deadline);
                return None;
            };
            // Wake periodically while idle to flush async notifications and check COPY deadlines.
            stream.set_read_timeout(Some(IDLE_POLL_INTERVAL)).ok()?;
            stream.set_write_timeout(Some(WRITE_STEP_TIMEOUT)).ok()?;
            Some((startup, slot))
        }
    }
}

/// Ask a TCP client for the server's password (`AuthenticationCleartextPassword`; the
/// connection never leaves the loopback interface), except for PostgreSQL `CancelRequest`
/// connections which authenticate solely via the 32-bit `secret_key` and close immediately.
/// Returns the client's `StartupMessage` and reserved session slot once authenticated.
fn authenticate(
    stream: &TcpStream,
    engine: &Engine,
    shutdown: &AtomicBool,
    token: &str,
    active: &Arc<AtomicUsize>,
    max_sessions: usize,
) -> Option<(Vec<u8>, SessionSlotGuard)> {
    let auth_deadline = Instant::now() + AUTH_TIMEOUT;
    let initial_deadline = initial_frame_deadline(active, max_sessions);
    let startup = match read_initial_frame(stream, initial_deadline)? {
        InitialFrame::Cancel { pid, secret } => {
            handle_cancel(engine, shutdown, pid, secret);
            return None;
        }
        InitialFrame::Startup(startup) => startup,
    };
    let Some(slot) = SessionSlotGuard::try_acquire(active, max_sessions) else {
        reject(stream, "53300", "sorry, too many clients already", initial_deadline);
        return None;
    };
    let mut writer = stream;
    writer.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).ok()?;
    if !read_password(stream, auth_deadline).is_some_and(|p| ct_eq(&p, token.as_bytes())) {
        reject(stream, "28P01", "password authentication failed", auth_deadline);
        return None;
    }
    // An authenticated session may idle indefinitely; wake periodically to flush async
    // notifications and check idle COPY deadlines without busy-spinning.
    stream.set_read_timeout(Some(IDLE_POLL_INTERVAL)).ok()?;
    stream.set_write_timeout(Some(WRITE_STEP_TIMEOUT)).ok()?;
    Some((startup, slot))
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
    if shutdown.load(Ordering::Acquire) {
        return;
    }
    let mut session = match engine.open_session() {
        Ok(session) => session,
        Err(e) => {
            if engine.is_poisoned() {
                shut_down_poisoned(shutdown, Some(&e));
            } else if !shutdown.load(Ordering::Acquire) {
                eprintln!("bloodgres: failed to open session: {e}");
                let _ = stream.write_all(&fatal_error("XX000", "failed to open database session"));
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
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if !pump(&mut session, stream, &[], &mut tx, shutdown) {
                    break;
                }
                continue;
            }
            Err(_) => break,
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if !pump(&mut session, stream, &rx[..n], &mut tx, shutdown) {
            break;
        }
    }
}

/// Write all of `data` to `stream`, aborting promptly on `shutdown` or if the peer makes
/// zero forward progress for `stall_limit`.
fn write_all_checked<S>(
    mut stream: &S,
    mut data: &[u8],
    shutdown: &AtomicBool,
    stall_limit: Duration,
) -> bool
where
    for<'a> &'a S: Write,
{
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

/// Feed `input` to the session and send what it answers. `false` ends the connection.
fn pump<S>(
    session: &mut Session,
    stream: &S,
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
                let sent = written == 0
                    || write_all_checked(stream, &tx[..written], shutdown, WRITE_STALL_LIMIT);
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
    fn write_all_checked_aborts_on_shutdown_and_stalls_but_allows_slow_progress() {
        use std::cell::RefCell;

        struct ScriptedWriter {
            steps: RefCell<Vec<io::Result<usize>>>,
            out: RefCell<Vec<u8>>,
            flip_shutdown: Option<Arc<AtomicBool>>,
        }

        impl Write for &ScriptedWriter {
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
        let slow = ScriptedWriter {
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
            &slow,
            b"hello",
            &shutdown,
            Duration::from_secs(5),
        ));
        assert_eq!(*slow.out.borrow(), b"hello");

        // 2. Shutdown arriving during a write timeout aborts immediately.
        let stop = Arc::new(AtomicBool::new(false));
        let shutting = ScriptedWriter {
            steps: RefCell::new(vec![Err(io::Error::new(io::ErrorKind::TimedOut, "stalled"))]),
            out: RefCell::new(Vec::new()),
            flip_shutdown: Some(Arc::clone(&stop)),
        };
        assert!(!write_all_checked(
            &shutting,
            b"hello",
            &stop,
            Duration::from_secs(10),
        ));

        // 3. Persistent zero-progress stall disconnects once stall_limit elapses.
        let stall = ScriptedWriter {
            steps: RefCell::new(Vec::new()),
            out: RefCell::new(Vec::new()),
            flip_shutdown: None,
        };
        let t0 = Instant::now();
        assert!(!write_all_checked(
            &stall,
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
        assert!(checkpointed("healthy", false), "closing a healthy engine checkpoints");
        assert!(!checkpointed("poisoned", true), "a poisoned engine was written out");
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
        s.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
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
        let token = srv.tcp_token().to_owned();

        // Fill both TCP session slots.
        let (mut s1, pid1, secret1) = start_tcp_session(port, &token);
        let (s2, _, _) = start_tcp_session(port, &token);

        // Start a slow CPU query on slot 1.
        s1.write_all(&pg_query_packet(
            "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b",
        ))
        .expect("send slow query");
        thread::sleep(Duration::from_millis(25));

        // A 3rd StartupMessage must receive FATAL 53300 (`too_many_connections`).
        let mut s3 = TcpStream::connect(("127.0.0.1", port)).expect("connect 3rd");
        s3.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
        s3.write_all(&pg_startup_packet()).expect("startup 3rd");
        let (tag, body) = read_pg_frame(&mut s3);
        assert_eq!(tag, b'E', "expected ErrorResponse when full");
        assert!(
            body.split(|&b| b == 0).any(|f| f == b"C53300"),
            "expected SQLSTATE 53300, got {body:?}"
        );

        // A CancelRequest MUST still succeed via CANCEL_HEADROOM even while all slots are full.
        let mut cancel = TcpStream::connect(("127.0.0.1", port)).expect("connect cancel");
        cancel.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
        cancel.write_all(&pg_cancel_packet(pid1, secret1)).expect("send cancel");
        let mut reply = Vec::new();
        cancel.read_to_end(&mut reply).expect("cancel closes silently");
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
            s4.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
            s4.write_all(&pg_startup_packet()).expect("startup s4");
            let (tag, _) = read_pg_frame(&mut s4);
            if tag == b'R' {
                break;
            }
            assert!(Instant::now() < deadline, "freed slot never became available");
            thread::sleep(Duration::from_millis(10));
        }

        drop(s1);

        // On Unix, verify the exact same `CANCEL_HEADROOM` + `53300` path on the UDS listener.
        #[cfg(unix)]
        {
            let sock_path = srv.socket_dir().join(format!(".s.PGSQL.{port}"));
            let start_uds = || -> (UnixStream, i32, i32) {
                let mut u = UnixStream::connect(&sock_path).expect("connect uds");
                u.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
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
            u1.write_all(&pg_query_packet(
                "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b",
            ))
            .expect("uds slow query");
            thread::sleep(Duration::from_millis(25));

            let mut u3 = UnixStream::connect(&sock_path).expect("connect uds 3rd");
            u3.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
            u3.write_all(&pg_startup_packet()).expect("uds startup 3rd");
            let (tag, body) = read_pg_frame(&mut u3);
            assert_eq!(tag, b'E');
            assert!(body.split(|&b| b == 0).any(|f| f == b"C53300"));

            let mut ucancel = UnixStream::connect(&sock_path).expect("connect uds cancel");
            ucancel.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
            ucancel.write_all(&pg_cancel_packet(upid1, usecret1)).expect("send uds cancel");
            let mut ureply = Vec::new();
            ucancel.read_to_end(&mut ureply).expect("uds cancel closes silently");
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
}
