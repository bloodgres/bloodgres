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
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

use crate::ffi::{Result, prepare_db_dir};
use crate::server::{Server, format_tcp_url};

const LOCK_FILE: &str = "owner.lock";
const META_FILE: &str = "endpoint.meta";
/// How long a client waits for the lock holder to publish a live endpoint (or to exit).
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);

/// Join the database in `dir`, creating the directory (mode `0700` on Unix) if needed.
///
/// The first caller starts a server and owns the directory; while it lives, later callers in
/// this or any other process get a client handle to the same server. Blocks for up to five
/// seconds while an owner is starting or stopping, then fails with
/// [`io::ErrorKind::TimedOut`].
pub fn shared(dir: impl AsRef<Path>) -> Result<SharedHandle> {
    let dir = prepare_db_dir(dir.as_ref())?;
    let meta_path = dir.join(META_FILE);
    let lock = open_lock_file(&dir.join(LOCK_FILE))?;

    let deadline = Instant::now() + ATTACH_TIMEOUT;
    let mut backoff = Duration::from_millis(10);
    loop {
        match lock.try_lock() {
            Ok(()) => return SharedHandle::own(&dir, lock, meta_path),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        if let Some(endpoint) = Endpoint::read(&meta_path)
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
    fn own(dir: &Path, lock: File, meta_path: PathBuf) -> Result<Self> {
        // Whatever is published now was left by an owner that is gone. Withdraw it before
        // starting, so that clients do not probe it in the meantime.
        if let Some(stale) = Endpoint::read(&meta_path) {
            stale.remove_stale_socket();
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
        let server = owner.server.insert(Server::open(dir)?);
        let endpoint = Endpoint {
            port: server.port(),
            #[cfg(unix)]
            socket_dir: Some(server.socket_dir().to_path_buf()),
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
        if let Some(dir) = &self.endpoint.socket_dir {
            return crate::server::format_unix_url(self.endpoint.port, dir, database);
        }
        self.tcp_url(database)
    }

    /// Connection URL over loopback TCP.
    pub fn tcp_url(&self, database: &str) -> String {
        format_tcp_url(self.endpoint.port, database)
    }

    /// The server, if this handle is the owner.
    pub fn server(&self) -> Option<&Server> {
        self.owner.as_ref().and_then(|owner| owner.server.as_ref())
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

fn open_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

/// Where an owner's server listens, as recorded in `endpoint.meta`.
struct Endpoint {
    port: u16,
    #[cfg(unix)]
    socket_dir: Option<PathBuf>,
}

impl Endpoint {
    /// `None` if the file is missing or does not name a port.
    fn read(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let value = |key: &str| {
            text.lines()
                .filter_map(|line| line.split_once('='))
                .find_map(|(k, v)| (k == key).then_some(v))
        };
        Some(Self {
            port: value("port")?.parse().ok().filter(|&port| port != 0)?,
            #[cfg(unix)]
            socket_dir: value("socket_dir")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        })
    }

    /// Replace `path` atomically, readable by the current user only.
    fn publish(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        let socket_dir = self
            .socket_dir
            .as_deref()
            .map(Path::to_string_lossy)
            .unwrap_or_default();
        #[cfg(not(unix))]
        let socket_dir = "";

        let pid = std::process::id();
        let tmp = path.with_file_name(format!("{META_FILE}.tmp.{pid}"));
        let _ = fs::remove_file(&tmp);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        options.open(&tmp)?.write_all(
            format!("pid={pid}\nport={}\nsocket_dir={socket_dir}\n", self.port).as_bytes(),
        )?;
        fs::rename(&tmp, path)
    }

    /// Whether something accepts connections there. The server treats a connection that closes
    /// without sending anything as an ordinary disconnect.
    fn is_live(&self) -> bool {
        // Only the socket on Unix: after a crash the TCP port may belong to another program.
        #[cfg(unix)]
        if let Some(path) = self.socket_path() {
            return UnixStream::connect(path).is_ok();
        }
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok()
    }

    #[cfg(unix)]
    fn socket_path(&self) -> Option<PathBuf> {
        let dir = self.socket_dir.as_ref()?;
        Some(dir.join(format!(".s.PGSQL.{}", self.port)))
    }

    /// Best-effort removal of the `/tmp/bg-<pid>-<seq>` socket a crashed owner left behind.
    /// The path comes from a file, so anything that does not look exactly like ours is kept.
    fn remove_stale_socket(&self) {
        #[cfg(unix)]
        {
            let (Some(dir), Some(socket)) = (&self.socket_dir, self.socket_path()) else {
                return;
            };
            let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            let ours = dir.parent() == Some(Path::new("/tmp"))
                && dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_prefix("bg-"))
                    .and_then(|rest| rest.split_once('-'))
                    .is_some_and(|(pid, seq)| is_number(pid) && is_number(seq));
            if ours
                && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
                && fs::symlink_metadata(&socket).is_ok_and(|m| m.file_type().is_socket())
                && !self.is_live()
            {
                let _ = fs::remove_file(socket);
                // Fails, harmlessly, if the directory holds anything else.
                let _ = fs::remove_dir(dir);
            }
        }
    }
}
