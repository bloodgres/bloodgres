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

use crate::ffi::{Result, prepare_db_dir};
use crate::server::{Server, ServerConfig, format_tcp_url, random_hex};

const LOCK_FILE: &str = "owner.lock";
const META_FILE: &str = "endpoint.meta";
/// A well-formed `endpoint.meta` is well under this.
const MAX_META_BYTES: u64 = 4096;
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
            && endpoint.tcp_token.is_some()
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

/// A handle on a database directory opened with [`shared`].
///
/// Dropping the owner's handle stops the server, closes its client connections and releases the
/// directory. Keep the handle alive for as long as its URL is in use. Do not keep clones of the
/// owner's [`Engine`](crate::Engine) beyond the handle: the lock is released with the handle.
pub struct SharedHandle {
    endpoint: Endpoint,
    owner: Option<Owner>,
}

impl SharedHandle {
    fn own(dir: &Path, lock: File, meta_path: PathBuf, config: ServerConfig) -> Result<Self> {
        // Whatever is published now was left by an owner that is gone. Withdraw it before
        // starting, so that clients do not probe it in the meantime.
        #[cfg(unix)]
        {
            if let Some(stale) = Endpoint::read(&meta_path) {
                stale.remove_stale_socket(lock.metadata()?.uid());
            }
        }
        match fs::remove_file(&meta_path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }

        // From here on an early return drops `owner`, which stops the server, then unlocks.
        let mut owner = Owner {
            server: None,
            meta_path,
            lock,
        };
        let server = owner
            .server
            .insert(Server::open_builder(dir).config(config).build()?);
        let endpoint = Endpoint {
            pid: std::process::id(),
            port: server.port(),
            tcp_token: Some(server.tcp_token().to_owned()),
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

    /// Preferred connection URL: the owner's Unix domain socket on Unix, loopback TCP elsewhere.
    pub fn url(&self, database: &str) -> String {
        #[cfg(unix)]
        {
            crate::server::format_unix_url(self.endpoint.port, &self.endpoint.socket_dir, database)
        }
        #[cfg(not(unix))]
        {
            self.tcp_url(database)
        }
    }

    /// Connection URL over loopback TCP. It carries the owner's password, so treat it as a secret.
    pub fn tcp_url(&self, database: &str) -> String {
        // Every handle is built from an endpoint that has a token.
        let token = self.endpoint.tcp_token.as_deref().unwrap_or_default();
        format_tcp_url(self.endpoint.port, token, database)
    }

    /// The server, if this handle is the owner.
    pub fn server(&self) -> Option<&Server> {
        self.owner.as_ref().and_then(|owner| owner.server.as_ref())
    }

    /// Gracefully shut down the owned server (closing all client sessions), flush a durable
    /// checkpoint while still holding `owner.lock`, and release the directory lock.
    ///
    /// For client handles (not the owner), this is a no-op and returns `Ok(())`.
    pub fn close(mut self) -> Result<()> {
        let Some(mut owner) = self.owner.take() else {
            return Ok(());
        };
        let _ = fs::remove_file(&owner.meta_path);
        let result = if let Some(server) = owner.server.take() {
            let engine = server.engine().clone();
            // Stop listeners and join every active session thread before checkpointing.
            drop(server);
            let res = if engine.is_poisoned() {
                Err(crate::ffi::Error::Poisoned)
            } else {
                engine.checkpoint()
            };
            drop(engine);
            res
        } else {
            Ok(())
        };
        // Dropping `owner` finishes cleanup and releases `owner.lock` strictly after
        // `endpoint.meta` removal and checkpointing.
        drop(owner);
        result
    }
}

impl fmt::Debug for SharedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedHandle")
            .field("is_owner", &self.is_owner())
            .field("port", &self.port())
            .finish_non_exhaustive()
    }
}

/// What only the owner holds.
struct Owner {
    server: Option<Server>,
    meta_path: PathBuf,
    lock: File,
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.meta_path);
        // The engine must be closed before another process may open the directory.
        drop(self.server.take());
        // Explicit, because a child that is between `fork` and `exec` still has the descriptor.
        let _ = self.lock.unlock();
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
        return Err(io::Error::new(io::ErrorKind::InvalidData, "endpoint file too large"));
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

/// Where an owner's server listens, as recorded in `endpoint.meta`.
struct Endpoint {
    pid: u32,
    port: u16,
    /// The TCP password. Without one the endpoint is only good for cleaning up after.
    tcp_token: Option<String>,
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
        Some(Self {
            pid,
            port: value("port")?.parse().ok().filter(|&port| port != 0)?,
            tcp_token: value("tcp_token")
                .filter(|t| t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_owned),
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

        let text = format!(
            "pid={}\nport={}\ntcp_token={}\nsocket_dir={socket_dir}\n",
            self.pid,
            self.port,
            self.tcp_token.as_deref().unwrap_or_default(),
        );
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
