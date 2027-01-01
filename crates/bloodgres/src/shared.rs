//! Multi-process ownership of one database directory:
//! `bloodgres::shared("storage/bloodgres")?.url("app")`.
//!
//! The process that holds the exclusive lock on `<dir>/owner.lock` is the *owner*. It runs the
//! only [`Server`] on the directory and publishes where to reach it in `<dir>/endpoint.meta`.
//! Every other caller is a *client*: it gets the owner's connection URL and opens no database
//! files. The operating system releases the lock when the owner exits or crashes, and the next
//! call to [`shared`] takes over.
//!
//! A client handle records the endpoint of the owner it found and does not follow a new one.
//! After the owner goes away, call [`shared`] again.
//!
//! Never delete `owner.lock` while a process may be using the directory: a new file would have
//! its own lock, and two owners would open the same database.

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
#[cfg(not(unix))]
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

use crate::ffi::{OwnerLock, Result, prepare_db_dir};
use crate::rng::random_hex;
use crate::server::{Server, ServerConfig, format_tcp_url, format_tls_url};

const LOCK_FILE: &str = "owner.lock";
const META_FILE: &str = "endpoint.meta";
/// A well-formed `endpoint.meta` is well under this.
const MAX_META_BYTES: u64 = 4096;
/// Maximum hex-encoded custom token length in `endpoint.meta` (1024 raw bytes = 2048 hex chars).
const MAX_HEX_TOKEN_CHARS: usize = 2048;
/// How long a client waits for the lock holder to publish a live endpoint (or to exit).
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);

// `open(2)` flags, which `std` does not export. Zero where unknown: the file type checks around
// every open still apply.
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
pub(crate) const O_NOFOLLOW: i32 = 0x8000;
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
pub(crate) const O_NOFOLLOW: i32 = 0x2_0000;
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
pub(crate) const O_NOFOLLOW: i32 = 0x100;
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
pub(crate) const O_NOFOLLOW: i32 = 0;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(target_arch = "mips", target_arch = "mips64", target_arch = "sparc64"))
))]
pub(crate) const O_NONBLOCK: i32 = 0x800;
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
pub(crate) const O_NONBLOCK: i32 = 0x4;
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
pub(crate) const O_NONBLOCK: i32 = 0;

/// Join the database in `dir`, creating the directory (mode `0700` on Unix) if needed.
///
/// The first caller starts a server and owns the directory; while it lives, later callers in
/// this or any other process get a client handle to the same server. Blocks for up to five
/// seconds while an owner is starting or stopping, then fails with
/// [`io::ErrorKind::TimedOut`].
pub fn shared(dir: impl AsRef<Path>) -> Result<SharedHandle> {
    shared_with_config(dir, ServerConfig::default())
}

/// Like [`shared`], but applies `config` if this process becomes the directory owner and starts
/// the [`Server`].
pub fn shared_with_config(dir: impl AsRef<Path>, config: ServerConfig) -> Result<SharedHandle> {
    let dir = prepare_db_dir(dir.as_ref())?;
    let meta_path = dir.join(META_FILE);
    let lock = open_lock_file(&dir.join(LOCK_FILE))?;
    // Whether the endpoint's socket belongs to whoever owns the directory. Only its owner can
    // open the lock file for writing, so that file tells who this is. Root is trusted too: it may
    // own a directory another user created.
    #[cfg(unix)]
    let trusted = {
        let uid = lock.metadata()?.uid();
        move |endpoint: &Endpoint| {
            endpoint
                .socket_dir_owner()
                .is_some_and(|owner| owner == uid || owner == 0)
        }
    };
    #[cfg(not(unix))]
    let trusted = |_: &Endpoint| true;

    let deadline = Instant::now() + ATTACH_TIMEOUT;
    let mut backoff = Duration::from_millis(10);
    loop {
        match lock.try_lock() {
            Ok(()) => return SharedHandle::own(&dir, lock, meta_path, config),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        if let Some(endpoint) = Endpoint::read(&meta_path)
            && endpoint.auth_published
            && trusted(&endpoint)
            && endpoint.is_live()
        {
            return Ok(SharedHandle::attach(endpoint));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{} is locked, but its owner published no reachable endpoint",
                    dir.display()
                ),
            )
            .into());
        }
        thread::sleep(backoff);
        backoff = (backoff + Duration::from_millis(5)).min(Duration::from_millis(25));
    }
}

/// A handle on a database directory opened with [`shared`] or [`shared_with_config`].
///
/// Dropping the owner's handle stops the server, closes its client connections and releases the
/// directory. Keep the handle alive for as long as its URL is in use. Clones of the owner's
/// [`Engine`](crate::Engine) still have the database files open, so the directory stays locked
/// until they are dropped too; until then [`shared`] fails with [`io::ErrorKind::TimedOut`].
pub struct SharedHandle {
    endpoint: Endpoint,
    owner: Option<Owner>,
}

impl SharedHandle {
    fn own(dir: &Path, lock: File, meta_path: PathBuf, config: ServerConfig) -> Result<Self> {
        // Whatever is published now was left by an owner that is gone. Withdraw it before
        // starting, so that clients do not probe it in the meantime.
        #[cfg(unix)]
        let lock_uid = lock.metadata()?.uid();
        let lock = OwnerLock::from_locked(lock);
        #[cfg(unix)]
        {
            if let Some(stale) = Endpoint::read(&meta_path) {
                stale.remove_stale_socket(lock_uid);
            }
        }
        match fs::remove_file(&meta_path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }

        // The engine owns the lock from here on: it is released when the last user of the engine
        // has gone, also when something below fails.
        let mut owner = Owner {
            server: None,
            meta_path,
        };
        let server = owner.server.insert(
            Server::open_builder(dir)
                .config(config)
                .owner_lock(lock)
                .build()?,
        );
        let endpoint = Endpoint {
            pid: std::process::id(),
            port: server.port(),
            tcp_token: server.tcp_token().map(str::to_owned),
            auth_published: true,
            tls: server.has_tls(),
            require_tls: server.require_tls(),
            #[cfg(unix)]
            socket_dir: server.socket_dir().to_path_buf(),
        };
        endpoint.publish(&owner.meta_path)?;
        Ok(Self {
            endpoint,
            owner: Some(owner),
        })
    }

    fn attach(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            owner: None,
        }
    }

    /// Whether this handle runs the server.
    pub fn is_owner(&self) -> bool {
        self.owner.is_some()
    }

    /// The owner's loopback TCP port.
    pub fn port(&self) -> u16 {
        self.endpoint.port
    }

    /// Preferred connection URL: the owner's Unix domain socket on Unix, loopback TLS/TCP elsewhere.
    pub fn url(&self, database: &str) -> String {
        #[cfg(unix)]
        {
            crate::server::format_unix_url(self.endpoint.port, &self.endpoint.socket_dir, database)
        }
        #[cfg(not(unix))]
        {
            if self.endpoint.require_tls {
                self.tls_url(database)
                    .unwrap_or_else(|| self.tcp_url(database))
            } else {
                self.tcp_url(database)
            }
        }
    }

    /// Connection URL over loopback TCP (`sslmode=disable`). It carries the owner's password, so
    /// treat it as a secret.
    pub fn tcp_url(&self, database: &str) -> String {
        format_tcp_url(self.endpoint.port, self.endpoint.tcp_token.as_deref(), database)
    }

    /// Connection URL over loopback TLS (`sslmode=require`) if the owner has TLS enabled, or
    /// `None` if TLS is not enabled on the owner.
    pub fn tls_url(&self, database: &str) -> Option<String> {
        self.endpoint.tls.then(|| {
            format_tls_url(self.endpoint.port, self.endpoint.tcp_token.as_deref(), database)
        })
    }

    /// The server, if this handle is the owner.
    pub fn server(&self) -> Option<&Server> {
        self.owner.as_ref().and_then(|owner| owner.server.as_ref())
    }

    /// Gracefully shut down the owned server (closing all client sessions), flush a durable
    /// checkpoint while still holding `owner.lock`, and release the directory lock.
    ///
    /// The lock is kept while clones of the server's [`Engine`](crate::Engine) or its sessions
    /// remain, and released when the last of them is dropped.
    ///
    /// For client handles (not the owner), this is a no-op and returns `Ok(())`.
    pub fn close(mut self) -> Result<()> {
        let Some(mut owner) = self.owner.take() else {
            return Ok(());
        };
        let _ = fs::remove_file(&owner.meta_path);
        let Some(server) = owner.server.take() else {
            return Ok(());
        };
        let engine = server.engine().clone();
        // Stop listeners and join every active session thread before checkpointing.
        drop(server);
        if engine.is_poisoned() {
            return Err(crate::ffi::Error::Poisoned);
        }
        engine.checkpoint()
    }
}

impl fmt::Debug for SharedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedHandle")
            .field("is_owner", &self.is_owner())
            .field("port", &self.port())
            .field("tls", &self.endpoint.tls)
            .field("require_tls", &self.endpoint.require_tls)
            .finish_non_exhaustive()
    }
}

/// What only the owner holds.
struct Owner {
    server: Option<Server>,
    meta_path: PathBuf,
}

impl Drop for Owner {
    fn drop(&mut self) {
        // Only while this still has the server, whose engine holds the lock: afterwards the endpoint
        // file may be that of the next owner.
        if let Some(server) = self.server.take() {
            let _ = fs::remove_file(&self.meta_path);
            drop(server);
        }
    }
}

/// Open the lock file, creating it (mode `0600`) if needed. Symlinks and special files are
/// refused.
pub(crate) fn open_lock_file(path: &Path) -> io::Result<File> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(not_a_regular_file(path)),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(O_NOFOLLOW | O_NONBLOCK);
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(not_a_regular_file(path));
    }
    Ok(file)
}

fn not_a_regular_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not a regular file", path.display()),
    )
}

/// The text of `endpoint.meta`, if it is a regular file of a sane size. Never follows a symlink,
/// blocks on a FIFO or reads without bound.
fn read_meta(path: &Path) -> io::Result<String> {
    // Before opening: opening a FIFO for reading blocks until somebody writes.
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(not_a_regular_file(path));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(not_a_regular_file(path));
    }
    let mut text = String::new();
    file.take(MAX_META_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_META_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "endpoint file too large",
        ));
    }
    Ok(text)
}

/// Whether `dir` is spelled exactly like the socket directory of process `pid`:
/// `/tmp/bg-<pid>-<hex>`.
#[cfg(unix)]
fn is_socket_dir_of(dir: &str, pid: u32) -> bool {
    dir.strip_prefix(&format!("/tmp/bg-{pid}-"))
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode_token(hex: &str) -> Option<String> {
    if hex.is_empty()
        || hex.len() > MAX_HEX_TOKEN_CHARS
        || !hex.len().is_multiple_of(2)
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        bytes.push((hi << 4) | lo);
    }
    let s = String::from_utf8(bytes).ok()?;
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(s)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_standard_32_hex(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Where an owner's server listens, as recorded in `endpoint.meta`.
struct Endpoint {
    pid: u32,
    port: u16,
    /// The TCP password (decoded).
    tcp_token: Option<String>,
    /// Whether this metadata explicitly published TCP auth info (standard `tcp_token`,
    /// `tcp_token_hex`, or `tcp_token_none=1`). Legacy/incomplete metadata without it is only used
    /// for stale-socket cleanup.
    auth_published: bool,
    tls: bool,
    require_tls: bool,
    #[cfg(unix)]
    socket_dir: PathBuf,
}

impl Endpoint {
    /// `None` if the file is missing or anything in it is not as an owner writes it. The values
    /// end up in file operations and URLs, so they are checked strictly.
    fn read(path: &Path) -> Option<Self> {
        let text = read_meta(path).ok()?;
        let value = |key: &str| {
            text.lines()
                .filter_map(|line| line.trim_end_matches('\r').split_once('='))
                .find_map(|(k, v)| (k == key).then_some(v))
        };
        let pid: u32 = value("pid")?.parse().ok()?;
        let port: u16 = value("port")?.parse().ok().filter(|&port| port != 0)?;

        let raw_std = value("tcp_token");
        let raw_hex = value("tcp_token_hex");
        let raw_none = value("tcp_token_none");

        // At most one token representation may appear; malformed token values fail closed.
        let token_fields = usize::from(raw_std.is_some())
            + usize::from(raw_hex.is_some())
            + usize::from(raw_none.is_some());
        if token_fields > 1 {
            return None;
        }
        let (tcp_token, auth_published) = if let Some(t) = raw_std {
            if is_standard_32_hex(t) {
                (Some(t.to_owned()), true)
            } else {
                // Keep exact backwards-compatible behavior: crafted `tcp_token=x@example.com`
                // cannot be attached to (and isn't treated as a valid token).
                (None, false)
            }
        } else if let Some(h) = raw_hex {
            (Some(hex_decode_token(h)?), true)
        } else if let Some(n) = raw_none {
            if n != "1" {
                return None;
            }
            (None, true)
        } else {
            (None, false)
        };

        let tls = match value("tls") {
            None => false,
            Some("1") => true,
            Some(_) => return None,
        };
        let require_tls = match value("require_tls") {
            None => false,
            Some("1") => true,
            Some(_) => return None,
        };
        if require_tls && !tls {
            return None;
        }

        Some(Self {
            pid,
            port,
            tcp_token,
            auth_published,
            tls,
            require_tls,
            #[cfg(unix)]
            socket_dir: value("socket_dir")
                .filter(|dir| is_socket_dir_of(dir, pid))
                .map(PathBuf::from)?,
        })
    }

    /// Replace `path` atomically, readable by the current user only.
    fn publish(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        let socket_dir = self.socket_dir.to_string_lossy();
        #[cfg(not(unix))]
        let socket_dir = "";

        let token_line = match self.tcp_token.as_deref() {
            Some(tok) if is_standard_32_hex(tok) => format!("tcp_token={tok}\n"),
            Some(tok) => format!("tcp_token_hex={}\n", hex_encode(tok.as_bytes())),
            None => "tcp_token_none=1\n".to_owned(),
        };

        let mut text = format!(
            "pid={}\nport={}\n{token_line}socket_dir={socket_dir}\n",
            self.pid, self.port,
        );
        if self.tls {
            text.push_str("tls=1\n");
        }
        if self.require_tls {
            text.push_str("require_tls=1\n");
        }

        let tmp = path.with_file_name(format!("{META_FILE}.tmp.{}", random_hex(8)?));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp)?;
        let published = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&tmp, path));
        if published.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        published
    }

    /// Whether something accepts connections there. The server treats a connection that closes
    /// without sending anything as an ordinary disconnect.
    fn is_live(&self) -> bool {
        // Only the socket on Unix: after a crash the TCP port may belong to another program.
        #[cfg(unix)]
        {
            UnixStream::connect(self.socket_path()).is_ok()
        }
        #[cfg(not(unix))]
        {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
            TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok()
        }
    }

    #[cfg(unix)]
    fn socket_path(&self) -> PathBuf {
        self.socket_dir.join(format!(".s.PGSQL.{}", self.port))
    }

    /// The user owning the socket directory, if it is a real directory.
    #[cfg(unix)]
    fn socket_dir_owner(&self) -> Option<u32> {
        let meta = fs::symlink_metadata(&self.socket_dir).ok()?;
        meta.is_dir().then(|| meta.uid())
    }

    /// Whether nothing can be listening there. Other failures to connect may pass, so they do not
    /// count.
    #[cfg(unix)]
    fn is_dead(&self) -> bool {
        UnixStream::connect(self.socket_path()).is_err_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            )
        })
    }

    /// Best-effort removal of the socket directory a crashed owner left behind. [`Self::read`]
    /// has checked that the path is `/tmp/bg-<pid>-<hex>`; it must also be a directory of user
    /// `uid` holding a socket nobody accepts on.
    #[cfg(unix)]
    fn remove_stale_socket(&self, uid: u32) {
        let socket = self.socket_path();
        if self.socket_dir_owner() == Some(uid)
            && fs::symlink_metadata(&socket).is_ok_and(|m| m.file_type().is_socket())
            && self.is_dead()
        {
            let _ = fs::remove_file(socket);
            // Fails, harmlessly, if the directory holds anything else.
            let _ = fs::remove_dir(&self.socket_dir);
        }
    }
}
