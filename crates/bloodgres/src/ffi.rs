//! Safe Rust FFI wrapper around `bloodgres-sys` with RAII thread registration
//! (`bloodgres_thread_enter`/`bloodgres_thread_leave`) and trap containment.

use std::cell::Cell;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use bloodgres_sys as sys;

use crate::datadir::{
    History, STANDBY_FILE, StageDir, Upstream, claim_timeline, is_occupied,
    load_or_create_archive_id, load_or_create_cluster_id, newest_timeline, read_cluster_id,
    read_history, read_standby_marker, remove_standby_marker, replace_database, write_cluster_id,
    write_history, write_standby_marker,
};
use crate::internal::AdminCache;
use crate::shared::open_lock_file;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Blood runtime trap (code {code}): {message}")]
    Trap { code: i32, message: String },

    #[error("Bloodgres engine is poisoned after a runtime trap")]
    Poisoned,

    #[error("Bloodgres ABI error (code {0})")]
    Abi(i32),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Output buffer a response is sent in, piece by piece, if the engine hands it out in pieces. An
/// engine that hands out only whole responses asks for more, and gets what it asks for.
pub(crate) const RESPONSE_CHUNK_BYTES: usize = 1024 * 1024;
/// What `needed` holds on the way into a feed to say that the caller takes a response in pieces: as
/// long as a buffer of [`RESPONSE_CHUNK_BYTES`] or more comes back full, it asks again. Without that an
/// engine must not hand out a part, since other callers would take it for the whole.
const TAKES_PIECES: u64 = u64::MAX;
/// Maximum consecutive `BLOODGRES_BUF_SMALL` retries in [`Session::feed`] when concurrent
/// async notifications arrive while draining a growing response buffer.
const MAX_BUF_SMALL_RETRIES: u32 = 16;
/// Largest database snapshot image [`Engine::dump_image`] will allocate for.
const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;
/// Initial buffer allocated by [`Engine::dump_image`] before retrying on `BUF_SMALL`.
const INITIAL_IMAGE_BUFFER_BYTES: usize = 64 * 1024;
/// Largest raw WAL batch [`Engine::wal_read_since`] will allocate for.
const MAX_WAL_READ_BYTES: usize = 64 * 1024 * 1024;
/// Initial buffer allocated by [`Engine::wal_read_since`] before retrying on `BUF_SMALL`.
const INITIAL_WAL_READ_BYTES: usize = 64 * 1024;

/// PITR target kind constants matching Blood's `pitr13.blood` C-ABI contract.
const PITR_TARGET_LATEST: i32 = 0;
const PITR_TARGET_XID: i32 = 1;
const PITR_TARGET_TIME_US: i32 = 2;

/// PostgreSQL epoch (`2000-01-01T00:00:00Z`) expressed as Unix epoch microseconds.
pub const PG_EPOCH_UNIX_MICROS: i64 = 946_684_800_000_000;

/// Point-in-Time Recovery (PITR) stop target passed to [`Engine::restore_pitr_to_dir`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PitrTarget {
    /// Replay all available archived WAL segments through the latest committed LSN.
    Latest,
    /// Stop recovery at transaction ID `xid`.
    Xid(u64),
    /// Stop recovery at a PostgreSQL epoch timestamp (microseconds since `2000-01-01T00:00:00Z`).
    TimestampUs(i64),
}

impl PitrTarget {
    /// Convert a Unix epoch timestamp in microseconds (since `1970-01-01T00:00:00Z`) into a
    /// [`PitrTarget::TimestampUs`] using checked arithmetic.
    pub fn from_unix_micros(unix_micros: i64) -> Option<Self> {
        unix_micros
            .checked_sub(PG_EPOCH_UNIX_MICROS)
            .map(Self::TimestampUs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedStatus {
    Ok(usize),
    NeedMore,
    WouldBlock,
    Terminated,
}

/// Create the database directory if it is missing (mode `0700` on Unix) and canonicalize it.
/// An existing directory keeps its permissions. The directory itself must not be a symlink;
/// its parents may be.
pub(crate) fn prepare_db_dir(path: &Path) -> io::Result<PathBuf> {
    // Without this, `link/` or `link/.` would be resolved before the symlink check sees it.
    let path: PathBuf = path.components().collect();
    let path = path.as_path();
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
    };
    match builder.create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(e) => return Err(e),
    }
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "database directory must not be a symlink",
        ));
    }
    path.canonicalize()
}

/// Automatically registers every OS thread entering Blood with `bloodgres_thread_enter()`
/// and tears down its Blood arena cleanly via `bloodgres_thread_leave()` on thread exit.
struct ThreadGuard {
    registered: Cell<bool>,
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        if self.registered.get() {
            self.registered.set(false);
            unsafe { sys::bloodgres_thread_leave() };
        }
    }
}

thread_local! {
    static BLOOD_THREAD: ThreadGuard = const { ThreadGuard { registered: Cell::new(false) } };
    /// Nesting depth of short-lived registrations made after [`BLOOD_THREAD`] was destroyed. Has no
    /// destructor, so unlike `BLOOD_THREAD` it stays usable for the whole of thread teardown.
    static TEARDOWN_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Proof that the current OS thread is registered with the Blood runtime. Hold it across the FFI
/// calls and any read of the thread's trap state.
///
/// Normally registration is cached for the life of the thread and dropping this does nothing. While
/// the thread's `thread_local!` destructors run, that cache may already be gone; the thread is then
/// registered only until the outermost `BloodThread` is dropped.
#[must_use = "the thread may be registered only while this is held"]
pub(crate) struct BloodThread {
    transient: bool,
    // Registration belongs to the current thread.
    _not_send: PhantomData<*const ()>,
}

impl Drop for BloodThread {
    fn drop(&mut self) {
        if self.transient {
            let depth = TEARDOWN_DEPTH.get() - 1;
            TEARDOWN_DEPTH.set(depth);
            if depth == 0 {
                unsafe { sys::bloodgres_thread_leave() };
            }
        }
    }
}

/// Register the current thread with the Blood runtime, or `Err(code)` if the runtime refuses.
/// Never panics, so that it can be used from `Drop` during thread teardown, where a panic aborts.
fn try_enter_blood_thread() -> std::result::Result<BloodThread, i32> {
    let enter = || match unsafe { sys::bloodgres_thread_enter() } {
        0 => Ok(()),
        rc => Err(rc),
    };
    let cached = BLOOD_THREAD.try_with(|guard| {
        if !guard.registered.get() {
            enter()?;
            guard.registered.set(true);
        }
        Ok::<(), i32>(())
    });
    let transient = match cached {
        Ok(entered) => {
            entered?;
            false
        }
        Err(_) => {
            let depth = TEARDOWN_DEPTH.get();
            if depth == 0 {
                enter()?;
            }
            TEARDOWN_DEPTH.set(depth + 1);
            true
        }
    };
    Ok(BloodThread {
        transient,
        _not_send: PhantomData,
    })
}

fn ensure_blood_thread() -> BloodThread {
    try_enter_blood_thread()
        .unwrap_or_else(|rc| panic!("bloodgres_thread_enter failed with code {rc}"))
}

fn read_thread_trap() -> Error {
    let code = unsafe { sys::bloodgres_last_trap_code() };
    let msg_ptr = unsafe { sys::bloodgres_last_trap_msg() };
    let message = if msg_ptr.is_null() {
        "unknown Blood trap".to_owned()
    } else {
        unsafe { CStr::from_ptr(msg_ptr) }
            .to_string_lossy()
            .into_owned()
    };
    Error::Trap { code, message }
}

/// Verify ABI version exported by the linked Blood staticlib.
pub fn abi_version() -> u32 {
    let _thread = ensure_blood_thread();
    unsafe { sys::bloodgres_abi_version() }
}

/// Trigger a deliberate Blood checked-arithmetic trap to verify containment in Rust/Tokio tests.
pub fn trigger_test_trap(trigger: i32) -> Result<()> {
    let _thread = ensure_blood_thread();
    let status = unsafe { sys::bloodgres_test_trap(trigger) };
    if status == sys::BLOODGRES_TRAP {
        return Err(read_thread_trap());
    }
    if status != sys::BLOODGRES_OK {
        return Err(Error::Abi(status));
    }
    Ok(())
}

/// Exclusive lock on a database directory's `owner.lock`, released on drop.
pub(crate) struct OwnerLock(File);

impl OwnerLock {
    /// Wrap a file this process already holds the exclusive lock on.
    pub(crate) fn from_locked(file: File) -> Self {
        Self(file)
    }
}

impl Drop for OwnerLock {
    fn drop(&mut self) {
        // Explicit, because a child that is between `fork` and `exec` still has the descriptor.
        let _ = self.0.unlock();
    }
}

struct EngineInner {
    handle: u64,
    /// Process-wide identity. Blood numbers snapshots per engine, so a bare snapshot id from one
    /// engine is also a plausible id in another.
    uid: u64,
    poisoned: AtomicBool,
    /// Mirrors Blood's standby flag, which only [`Engine::set_standby`] changes. Reading it here
    /// needs no session, so it cannot be fooled by role changes such as `NOLOGIN`.
    standby: AtomicBool,
    /// The WAL archive directory. Locked during standby transitions, so that `standby` matches the
    /// last one that succeeded, and because a promoted standby archives under a new timeline.
    archive_dir: Mutex<Option<PathBuf>>,
    /// The directory lock, if this engine was opened under one. Every clone and session keeps
    /// `EngineInner` alive, so the directory stays locked until the last of them has gone and the
    /// database files are closed.
    owner_lock: OnceLock<OwnerLock>,
    admin: AdminCache,
    /// The database directory; `None` in memory.
    dir: Option<PathBuf>,
    /// Whether the bootstrap superuser had a password at some time, so that `NULL` means that it was
    /// taken away.
    boot_password_seeded: AtomicBool,
    lineage: Mutex<Lineage>,
}

/// Which cluster a database belongs to, and the timelines its WAL has been on.
#[derive(Default)]
struct Lineage {
    /// `None` until somebody asks.
    system_id: Option<Arc<str>>,
    /// The engine's timeline; 0 if it was not looked up yet.
    timeline: u32,
    /// Whether this is the standby of a primary it may not have reached yet.
    replica: bool,
    /// The primary of a standby that has streamed from one. The engine keeps the timeline it had
    /// before, so this is where the timeline of the primary is.
    upstream: Option<Upstream>,
    /// Whether the directory has a standby marker.
    marked: bool,
    history: History,
}

impl EngineInner {
    fn new(handle: u64, dir: Option<PathBuf>) -> Self {
        static NEXT_UID: AtomicU64 = AtomicU64::new(1);
        Self {
            handle,
            uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
            poisoned: AtomicBool::new(false),
            standby: AtomicBool::new(false),
            archive_dir: Mutex::new(None),
            owner_lock: OnceLock::new(),
            admin: AdminCache::default(),
            dir,
            boot_password_seeded: AtomicBool::new(false),
            lineage: Mutex::default(),
        }
    }
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        // Closing checkpoints. After a trap the arena may be torn, and writing it out would
        // replace a healthy `db.bg`, so the engine is leaked and recovery replays the WAL.
        if self.poisoned.load(Ordering::Acquire) {
            return;
        }
        // If the thread cannot be registered, leak the engine for the same reason.
        if let Ok(_thread) = try_enter_blood_thread() {
            unsafe {
                let _ = sys::bloodgres_engine_close(self.handle);
            }
        }
        // `owner_lock` is dropped after this, once the files are closed.
    }
}

/// Shared, thread-safe embedded Bloodgres database engine.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
}

/// Immutable O(1) Copy-on-Write database snapshot handle for fast test slot branching.
///
/// It belongs to the engine that captured it and can only be branched from that engine.
#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    engine_uid: u64,
    id: u64,
    boot_password_seeded: bool,
}

/// Retry briefly if an active engine handle sees transient `BLOODGRES_ERR_NOT_FOUND` contention.
fn retry_transient_not_found(max_attempts: u32, mut call: impl FnMut() -> i32) -> i32 {
    let mut status = call();
    for attempt in 1..max_attempts {
        if status != sys::BLOODGRES_ERR_NOT_FOUND {
            break;
        }
        if attempt <= 3 {
            thread::yield_now();
        } else {
            thread::sleep(Duration::from_millis(1));
        }
        status = call();
    }
    status
}

impl Engine {
    /// Open an in-memory Bloodgres engine (sub-millisecond startup, zero `initdb`).
    pub fn in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    /// Open a Bloodgres engine on the database directory `path`, creating it (mode `0700` on
    /// Unix) if it does not exist. The path must be valid UTF-8.
    ///
    /// The directory of a standby that has followed a primary opens read-only, also without that
    /// primary, until [`promote`](Self::promote) makes it a primary on a timeline of its own.
    ///
    /// This takes no cross-process lock; use [`shared`](crate::shared()) when more than one
    /// process may open the same directory.
    pub fn open_dir(path: impl AsRef<Path>) -> Result<Self> {
        let dir = prepare_db_dir(path.as_ref())?;
        // Blood falls back to `:memory:` on a path that is not UTF-8, so reject it here.
        let dir = dir.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "database path is not valid UTF-8")
        })?;
        Self::open(dir)
    }

    /// Open a Bloodgres engine at `path` (or `":memory:"`).
    pub fn open(path: &str) -> Result<Self> {
        let dir = match path {
            "" | ":memory:" => None,
            _ => Some(std::path::absolute(path)?),
        };
        let mut lineage = Lineage::default();
        match &dir {
            Some(dir) => {
                if let Some(upstream) = read_standby_marker(dir)? {
                    lineage.marked = true;
                    lineage.system_id = upstream.as_ref().map(|u| Arc::clone(&u.system_id));
                    lineage.upstream = upstream;
                }
                lineage.history = read_history(dir)?;
            }
            None => lineage.timeline = 1,
        }
        let _thread = ensure_blood_thread();
        let mut handle: u64 = 0;
        let bytes = path.as_bytes();
        let status = unsafe { sys::bloodgres_engine_open(bytes.as_ptr(), bytes.len(), &mut handle) };
        if status == sys::BLOODGRES_TRAP {
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        let mut inner = EngineInner::new(handle, dir);
        let marked = lineage.marked;
        inner.lineage = Mutex::new(lineage);
        let engine = Self {
            inner: Arc::new(inner),
        };
        if marked {
            engine.set_standby(true).map_err(|e| match e {
                Error::Abi(_) => io::Error::other(format!(
                    "{path} belongs to a standby but cannot be opened as one, perhaps because of \
                     a prepared transaction; removing {STANDBY_FILE} there makes it a primary, \
                     which must not be done while another one exists"
                ))
                .into(),
                e => e,
            })?;
        }
        Ok(engine)
    }

    /// Whether a Blood runtime trap has made this engine unusable.
    pub fn is_poisoned(&self) -> bool {
        self.inner.poisoned.load(Ordering::Acquire)
    }

    /// Keep the directory lock `lock` until this engine and everything that shares it are gone.
    pub(crate) fn hold_owner_lock(&self, lock: OwnerLock) {
        let fresh = self.inner.owner_lock.set(lock).is_ok();
        debug_assert!(fresh, "an engine is opened under one lock");
    }

    /// The database directory, or `None` in memory.
    pub(crate) fn data_dir(&self) -> Option<&Path> {
        self.inner.dir.as_deref()
    }

    pub(crate) fn boot_password_seeded(&self) -> bool {
        self.inner.boot_password_seeded.load(Ordering::Acquire)
    }

    pub(crate) fn note_boot_password_seeded(&self) {
        self.inner.boot_password_seeded.store(true, Ordering::Release);
    }

    pub(crate) fn admin_cache(&self) -> &AdminCache {
        &self.inner.admin
    }

    /// Whether this engine is a read-only standby.
    pub(crate) fn is_standby(&self) -> bool {
        self.inner.standby.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn poison(&self) {
        self.inner.poisoned.store(true, Ordering::Release);
    }

    fn check_not_poisoned(&self) -> Result<()> {
        if self.is_poisoned() {
            return Err(Error::Poisoned);
        }
        Ok(())
    }

    /// Capture an immutable template snapshot (e.g. after running Laravel migrations once).
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.check_not_poisoned()?;
        let _thread = ensure_blood_thread();
        let mut snap_id: u64 = 0;
        let status = retry_transient_not_found(16, || unsafe {
            sys::bloodgres_engine_snapshot(self.inner.handle, &mut snap_id)
        });
        if status == sys::BLOODGRES_TRAP {
            self.inner.poisoned.store(true, Ordering::Release);
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        Ok(Snapshot {
            engine_uid: self.inner.uid,
            // Before the capture: claiming less than it holds only leaves `NULL` ambiguous.
            boot_password_seeded: self.boot_password_seeded(),
            id: snap_id,
        })
    }

    /// Spawn a fresh isolated engine branched from `snap` in sub-millisecond time.
    ///
    /// Fails with [`io::ErrorKind::InvalidInput`] if `snap` was captured by a different engine.
    /// Clones of an [`Engine`] are the same engine; its branches are not.
    pub fn branch(&self, snap: Snapshot) -> Result<Self> {
        self.check_not_poisoned()?;
        if snap.engine_uid != self.inner.uid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot belongs to a different engine",
            )
            .into());
        }
        let _thread = ensure_blood_thread();
        let mut child_handle: u64 = 0;
        let status = retry_transient_not_found(4, || unsafe {
            sys::bloodgres_engine_branch(self.inner.handle, snap.id, &mut child_handle)
        });
        if status == sys::BLOODGRES_TRAP {
            self.inner.poisoned.store(true, Ordering::Release);
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        let child = EngineInner::new(child_handle, None);
        if snap.boot_password_seeded {
            child.boot_password_seeded.store(true, Ordering::Release);
        }
        Ok(Self {
            inner: Arc::new(child),
        })
    }

    /// Flush a durable checkpoint (`db.bg.tmp` -> `db.bg` + truncate `wal.bg`).
    pub fn checkpoint(&self) -> Result<()> {
        self.check_not_poisoned()?;
        let _thread = ensure_blood_thread();
        let status = retry_transient_not_found(16, || unsafe {
            sys::bloodgres_engine_checkpoint(self.inner.handle)
        });
        if status == sys::BLOODGRES_TRAP {
            self.inner.poisoned.store(true, Ordering::Release);
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        Ok(())
    }

    /// Total compact redo-only committed WAL bytes written by this engine, or `0` if the engine is
    /// [poisoned](Self::is_poisoned): a trap may have left its locks held, so asking could hang.
    pub fn wal_bytes_written(&self) -> u64 {
        if self.is_poisoned() {
            return 0;
        }
        let _thread = ensure_blood_thread();
        unsafe { sys::bloodgres_engine_wal_bytes(self.inner.handle) }
    }

    /// Serialize a consistent image of all committed state across every database (in the exact
    /// on-disk `db.bg` format with CRC32C checksum). Open uncommitted transactions are excluded.
    pub fn dump_image(&self) -> Result<Vec<u8>> {
        self.check_not_poisoned()?;
        let _thread = ensure_blood_thread();

        let mut buf = vec![0u8; INITIAL_IMAGE_BUFFER_BYTES];
        for attempt in 0..16u32 {
            let mut needed: u64 = 0;
            let status = retry_transient_not_found(16, || unsafe {
                sys::bloodgres_engine_dump_image(
                    self.inner.handle,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut needed,
                )
            });
            match status {
                sys::BLOODGRES_TRAP => {
                    self.inner.poisoned.store(true, Ordering::Release);
                    return Err(read_thread_trap());
                }
                sys::BLOODGRES_OK => {
                    let written = usize::try_from(needed)
                        .ok()
                        .filter(|&n| n <= buf.len())
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "engine reported more image bytes than the buffer holds",
                            )
                        })?;
                    buf.truncate(written);
                    buf.shrink_to_fit();
                    return Ok(buf);
                }
                sys::BLOODGRES_BUF_SMALL => {
                    let req = usize::try_from(needed)
                        .ok()
                        .filter(|&n| n > buf.len() && n <= MAX_IMAGE_BYTES)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("database image of {needed} bytes exceeds the 256 MiB limit"),
                            )
                        })?;
                    // After the first resize, add headroom so concurrent writers don't starve dump.
                    let target = if attempt == 0 {
                        req
                    } else {
                        req.saturating_add((req / 8).max(4096)).min(MAX_IMAGE_BYTES)
                    };
                    buf.try_reserve_exact(target.saturating_sub(buf.len()))
                        .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
                    buf.resize(target, 0);
                }
                other => return Err(Error::Abi(other)),
            }
        }
        Err(io::Error::other("database grew continuously while dumping image").into())
    }

    /// Open a fresh in-memory engine populated from a snapshot image produced by
    /// [`Engine::dump_image`] (or a `db.bg` file). Returns an error if the image is damaged or
    /// fails CRC32C validation.
    pub fn from_image(image: &[u8]) -> Result<Self> {
        let _thread = ensure_blood_thread();
        let mut handle: u64 = 0;
        let status = unsafe {
            sys::bloodgres_engine_load_image(image.as_ptr(), image.len(), &mut handle)
        };
        if status == sys::BLOODGRES_TRAP {
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        if handle == 0 {
            return Err(Error::Abi(sys::BLOODGRES_ERR_INVALID));
        }
        Ok(Self {
            inner: Arc::new(EngineInner::new(handle, None)),
        })
    }

    /// Request cancellation of an in-flight or lock-waiting query identified by its PostgreSQL
    /// `BackendKeyData` `(pid, secret_key)`.
    ///
    /// Returns `Ok(true)` if an active session matched both `pid` and `secret_key` and was
    /// signaled, or `Ok(false)` if no matching session exists.
    pub fn cancel_query(&self, pid: i32, secret_key: i32) -> Result<bool> {
        self.check_not_poisoned()?;
        let _thread = ensure_blood_thread();
        let status = retry_transient_not_found(4, || unsafe {
            sys::bloodgres_engine_cancel_query(self.inner.handle, pid, secret_key)
        });
        match status {
            sys::BLOODGRES_TRAP => {
                self.inner.poisoned.store(true, Ordering::Release);
                Err(read_thread_trap())
            }
            sys::BLOODGRES_OK => Ok(true),
            sys::BLOODGRES_ERR_NOT_FOUND => Ok(false),
            other => Err(Error::Abi(other)),
        }
    }

    /// Signal cancellation to every active session on this engine without blocking on the engine
    /// state lock.
    pub fn cancel_all(&self) -> Result<()> {
        self.check_not_poisoned()?;
        let _thread = ensure_blood_thread();
        let status = retry_transient_not_found(16, || unsafe {
            sys::bloodgres_engine_cancel_all(self.inner.handle)
        });
        match status {
            sys::BLOODGRES_TRAP => {
                self.inner.poisoned.store(true, Ordering::Release);
                Err(read_thread_trap())
            }
            sys::BLOODGRES_OK => Ok(()),
            other => Err(Error::Abi(other)),
        }
    }

    /// Configure continuous WAL archiving to `path` (`Some(dir)` creates a real non-symlink
    /// `0700` directory if missing and enables archiving; `None` disables archiving).
    ///
    /// Fails with [`io::ErrorKind::AlreadyExists`] if another database archives the same timeline
    /// there: one would overwrite the WAL of the other.
    pub fn set_archive_dir(&self, path: Option<&Path>) -> Result<()> {
        self.check_not_poisoned()?;
        // Also keeps the timeline from changing under the claim.
        let mut archive = self.archive_lock();
        let owned = match path {
            Some(p) => {
                if self.inner.dir.is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "cannot enable WAL archiving on an in-memory engine",
                    )
                    .into());
                }
                let dir = prepare_db_dir(p)?;
                let utf8 = dir
                    .to_str()
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "WAL archive directory path is not valid UTF-8",
                        )
                    })?
                    .to_owned();
                if !self.is_standby() {
                    self.claim_archive(&dir, self.timeline())?;
                }
                if utf8.contains('\0') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "WAL archive directory path must not contain NUL",
                    )
                    .into());
                }
                utf8
            }
            None => String::new(),
        };
        self.switch_archive(&owned)?;
        *archive = path.is_some().then(|| PathBuf::from(owned));
        Ok(())
    }

    fn lineage(&self) -> MutexGuard<'_, Lineage> {
        self.inner.lineage.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The timeline of the engine itself. On a standby, that of the WAL may be a later one.
    fn own_timeline(&self, lineage: &mut Lineage) -> u32 {
        if lineage.timeline == 0 {
            lineage.timeline = match self.data_dir() {
                Some(dir) => match timeline_on_disk(dir) {
                    Ok(timeline) => timeline,
                    Err(e) => {
                        eprintln!("bloodgres: cannot read the timeline in {}: {e}", dir.display());
                        return 1;
                    }
                },
                None => self
                    .dump_image()
                    .map_or(1, |image| crate::repl::parse_bgrp_timeline(&image)),
            };
        }
        lineage.timeline
    }

    /// The timeline of the WAL of this database, which for a standby is that of its primary.
    pub(crate) fn timeline(&self) -> u32 {
        let mut lineage = self.lineage();
        let own = self.own_timeline(&mut lineage);
        lineage.upstream.as_ref().map_or(own, |u| own.max(u.timeline))
    }

    /// Like [`Self::timeline`], but waits for a promotion in progress. WAL that was read before is
    /// on this timeline or an earlier one.
    pub(crate) fn settled_timeline(&self) -> u32 {
        let _transition = self.archive_lock();
        self.timeline()
    }

    /// Where the timelines before the current one ended, as far as that is known.
    pub(crate) fn history(&self) -> History {
        self.lineage().history.clone()
    }

    /// The identifier of the cluster this database belongs to, which a standby shares with its
    /// primary. Fails with [`io::ErrorKind::NotConnected`] on a standby that does not know yet.
    pub(crate) fn system_id(&self) -> io::Result<Arc<str>> {
        let mut lineage = self.lineage();
        if let Some(id) = &lineage.system_id {
            return Ok(Arc::clone(id));
        }
        if lineage.replica && self.is_standby() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "this standby has not reached its primary yet",
            ));
        }
        let id = match self.data_dir() {
            Some(dir) => load_or_create_cluster_id(dir)?,
            None => crate::repl::generate_system_id()?,
        };
        Ok(Arc::clone(lineage.system_id.insert(id)))
    }

    /// Become a standby that is going to follow a primary.
    pub(crate) fn become_replica(&self) -> Result<()> {
        self.set_standby(true)?;
        self.lineage().replica = true;
        Ok(())
    }

    /// The primary this standby has streamed from.
    pub(crate) fn upstream(&self) -> Option<Upstream> {
        self.lineage().upstream.clone()
    }

    /// Record, before any of its WAL is applied, that this standby follows `upstream`, whose
    /// earlier timelines are `history`. From now on the directory does not open as a primary until
    /// it is promoted.
    pub(crate) fn follow(&self, upstream: Upstream, history: History) -> Result<()> {
        // Keeps a promotion from happening meanwhile.
        let _transition = self.archive_lock();
        if !self.is_standby() {
            return Err(io::Error::other("no longer a standby").into());
        }
        let mut lineage = self.lineage();
        if let Some(dir) = self.data_dir() {
            if !lineage.marked || lineage.upstream.as_ref() != Some(&upstream) {
                // The marker also names the cluster, in place of `cluster.id`, until a promotion.
                if !lineage.marked
                    && let Some(old) = read_cluster_id(dir)?
                    && old != upstream.system_id
                {
                    eprintln!(
                        "bloodgres: {} now follows the cluster {} (it had the identifier {old})",
                        dir.display(),
                        upstream.system_id
                    );
                }
                write_standby_marker(dir, &upstream)?;
                lineage.marked = true;
            }
            if lineage.history != history {
                write_history(dir, &history)?;
            }
        }
        lineage.system_id = Some(Arc::clone(&upstream.system_id));
        lineage.history = history;
        lineage.upstream = Some(upstream);
        Ok(())
    }

    /// Lock against changes between standby and primary, and of the archive directory.
    fn archive_lock(&self) -> MutexGuard<'_, Option<PathBuf>> {
        self.inner.archive_dir.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make sure that no other database archives its WAL under `timeline` in `archive`.
    fn claim_archive(&self, archive: &Path, timeline: u32) -> Result<()> {
        // Only a database in a directory has an archive.
        if let Some(dir) = self.data_dir() {
            let id = load_or_create_archive_id(dir)?;
            claim_timeline(archive, timeline, &id, crate::repl::query_wal_lsn(self)?)?;
        }
        Ok(())
    }

    /// Move on to the first timeline after `newest`. Only for an engine nobody else uses.
    fn advance_timeline_past(&self, newest: u32) -> Result<()> {
        let mut timeline = self.timeline();
        if newest.saturating_sub(timeline) > 10_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("implausible timeline {newest} in the WAL archive"),
            )
            .into());
        }
        while timeline <= newest {
            self.switch_standby(true)?;
            self.switch_standby(false)?;
            timeline += 1;
            self.lineage().timeline = timeline;
        }
        Ok(())
    }

    /// Toggle read-only standby recovery mode (`true` enters standby mode, rejecting writes with
    /// SQLSTATE `25006`; `false` promotes the standby to a writable primary and bumps the WAL
    /// timeline).
    pub fn set_standby(&self, standby: bool) -> Result<()> {
        self.check_not_poisoned()?;
        let archive = self.archive_lock();
        if standby {
            self.switch_standby(true)?;
            self.inner.standby.store(true, Ordering::Release);
            return Ok(());
        }
        if !self.is_standby() {
            return self.switch_standby(false);
        }

        let old = self.timeline();
        let new = old
            .checked_add(1)
            .ok_or_else(|| io::Error::other("there is no timeline left"))?;
        if let Some(archive) = archive.as_deref() {
            // The checkpoint that ends recovery already archives under the new timeline.
            self.claim_archive(archive, new)?;
        }
        let switch_lsn = crate::repl::query_wal_lsn(self)?;
        self.skip_timelines_before(new, archive.as_deref())?;
        self.switch_standby(false)?;
        self.inner.standby.store(false, Ordering::Release);

        let mut lineage = self.lineage();
        lineage.timeline = new;
        lineage.upstream = None;
        lineage.history.retain(|(timeline, _)| *timeline < old);
        lineage.history.extend(switch_lsn.filter(|lsn| *lsn > 0).map(|lsn| (old, lsn)));
        let marked = std::mem::take(&mut lineage.marked);
        if let Some(dir) = self.data_dir() {
            if let Err(e) = write_history(dir, &lineage.history) {
                // Only standbys of this database miss it, and they say so.
                eprintln!("bloodgres: cannot record the end of timeline {old}: {e}");
            }
            // Not before the new timeline is on disk.
            if marked {
                let identified = match &lineage.system_id {
                    Some(id) => write_cluster_id(dir, id),
                    None => Ok(()),
                };
                identified.and_then(|()| remove_standby_marker(dir)).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!(
                            "promoted, but {} would be a standby again when reopened, because its \
                             {STANDBY_FILE} could not be replaced: {e}",
                            dir.display()
                        ),
                    )
                })?;
            }
        }
        Ok(())
    }

    /// Bring the engine of a standby to the timeline before `new`. It follows a primary on a later
    /// timeline than its own without noticing, and a promotion only ever takes it to the next one.
    fn skip_timelines_before(&self, new: u32, archive: Option<&Path>) -> Result<()> {
        let own = self.own_timeline(&mut self.lineage());
        if own + 1 >= new {
            return Ok(());
        }
        // The timelines on the way belong to others.
        if archive.is_some() {
            self.switch_archive("")?;
        }
        for timeline in own + 1..new {
            self.switch_standby(false)?;
            self.lineage().timeline = timeline;
            // For a moment clients can write, and an open transaction that has is in the way.
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Err(e) = self.switch_standby(true) {
                if !matches!(e, Error::Abi(_)) || Instant::now() >= deadline {
                    self.inner.standby.store(false, Ordering::Release);
                    return Err(io::Error::other(format!(
                        "promotion stopped at timeline {timeline}, which is not free: {e}; \
                         restart the server and promote it again"
                    ))
                    .into());
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
        match archive.and_then(Path::to_str) {
            Some(archive) => self.switch_archive(archive),
            None => Ok(()),
        }
    }

    fn switch_standby(&self, standby: bool) -> Result<()> {
        let _thread = ensure_blood_thread();
        let on = i32::from(standby);
        self.check(retry_transient_not_found(16, || unsafe {
            sys::bloodgres_engine_set_standby(self.inner.handle, on)
        }))
    }

    /// Archive WAL to `dir`, or nowhere if it is empty.
    fn switch_archive(&self, dir: &str) -> Result<()> {
        let _thread = ensure_blood_thread();
        self.check(retry_transient_not_found(16, || unsafe {
            sys::bloodgres_engine_set_archive_dir(self.inner.handle, dir.as_ptr(), dir.len())
        }))
    }

    fn check(&self, status: i32) -> Result<()> {
        match status {
            sys::BLOODGRES_TRAP => {
                self.inner.poisoned.store(true, Ordering::Release);
                Err(read_thread_trap())
            }
            sys::BLOODGRES_OK => Ok(()),
            other => Err(Error::Abi(other)),
        }
    }

    /// Promote a read-only standby engine to a writable primary (equivalent to
    /// `self.set_standby(false)`).
    pub fn promote(&self) -> Result<()> {
        self.set_standby(false)
    }

    /// Read concatenated self-contained WAL v3 frames with `frame.lsn > from_lsn` for physical
    /// streaming replication. Returns an empty `Vec` when no newer committed WAL exists yet.
    pub fn wal_read_since(&self, from_lsn: u64) -> Result<Vec<u8>> {
        self.check_not_poisoned()?;
        let _thread = ensure_blood_thread();

        let mut buf = vec![0u8; INITIAL_WAL_READ_BYTES];
        for attempt in 0..16u32 {
            let mut needed: u64 = 0;
            let status = retry_transient_not_found(16, || unsafe {
                sys::bloodgres_engine_wal_read_since(
                    self.inner.handle,
                    from_lsn,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut needed,
                )
            });
            match status {
                sys::BLOODGRES_TRAP => {
                    self.inner.poisoned.store(true, Ordering::Release);
                    return Err(read_thread_trap());
                }
                sys::BLOODGRES_OK => {
                    let written = usize::try_from(needed)
                        .ok()
                        .filter(|&n| n <= buf.len())
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "engine reported more WAL bytes than the buffer holds",
                            )
                        })?;
                    if written == 0 {
                        return Ok(Vec::new());
                    }
                    buf.truncate(written);
                    buf.shrink_to_fit();
                    return Ok(buf);
                }
                sys::BLOODGRES_BUF_SMALL => {
                    let req = usize::try_from(needed)
                        .ok()
                        .filter(|&n| n > buf.len() && n <= MAX_WAL_READ_BYTES)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("WAL batch of {needed} bytes exceeds the 64 MiB limit"),
                            )
                        })?;
                    let target = if attempt == 0 {
                        req
                    } else {
                        req.saturating_add((req / 8).max(4096))
                            .min(MAX_WAL_READ_BYTES)
                    };
                    buf.try_reserve_exact(target.saturating_sub(buf.len()))
                        .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
                    buf.resize(target, 0);
                }
                other => return Err(Error::Abi(other)),
            }
        }
        Err(io::Error::other("WAL stream grew continuously while reading frames").into())
    }

    /// Validate CRC32C and exact LSN continuity on `data` and replay the WAL v3 frames atomically
    /// onto a standby engine, returning the final applied LSN.
    pub fn apply_wal_frames(&self, data: &[u8]) -> Result<u64> {
        self.check_not_poisoned()?;
        let _thread = ensure_blood_thread();
        let mut out_lsn: u64 = 0;
        let status = retry_transient_not_found(16, || unsafe {
            sys::bloodgres_engine_apply_wal(
                self.inner.handle,
                data.as_ptr(),
                data.len(),
                &mut out_lsn,
            )
        });
        match status {
            sys::BLOODGRES_TRAP => {
                self.inner.poisoned.store(true, Ordering::Release);
                Err(read_thread_trap())
            }
            sys::BLOODGRES_OK => Ok(out_lsn),
            other => Err(Error::Abi(other)),
        }
    }

    /// Restore a `base_image` plus archived WAL segments from `archive_dir` into an empty or
    /// non-existent `target_dir`, stopping at `target` (inclusive when `inclusive == true`,
    /// exclusive otherwise). Returns the final recovered LSN.
    ///
    /// Holds the directory's owner lock while it writes to it, and refuses one that is locked by a
    /// running server. The restored database gets a timeline that is not in use in `archive_dir`.
    pub fn restore_pitr_to_dir(
        base_image: &[u8],
        archive_dir: &Path,
        target_dir: &Path,
        target: PitrTarget,
        inclusive: bool,
    ) -> Result<u64> {
        let archive_str = prepare_pitr_archive_dir(archive_dir)?;
        let target_dir = prepare_pitr_target_dir(target_dir)?;
        let existed = target_dir.is_dir();
        // Nothing but the stage is touched until the restore has succeeded. A directory that is in
        // use is refused right away.
        if existed {
            let _lock = match has_owner_lock(&target_dir)? {
                true => Some(acquire_owner_lock(&target_dir)?),
                false => None,
            };
            if is_occupied(&target_dir)? {
                return Err(occupied(&target_dir));
            }
        }
        let ancestor = target_dir
            .ancestors()
            .find(|dir| dir.is_dir())
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let stage = StageDir::reserve(ancestor)?;
        let stage_str = stage.path().to_str().ok_or_else(not_utf8)?;

        let (target_kind, target_val) = match target {
            PitrTarget::Latest => (PITR_TARGET_LATEST, 0i64),
            PitrTarget::Xid(x) => {
                let val = i64::try_from(x).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("PITR target XID {x} exceeds i64::MAX"),
                    )
                })?;
                (PITR_TARGET_XID, val)
            }
            PitrTarget::TimestampUs(us) => (PITR_TARGET_TIME_US, us),
        };

        let _thread = ensure_blood_thread();
        let mut out_lsn: u64 = 0;
        let status = unsafe {
            sys::bloodgres_engine_restore_pitr(
                base_image.as_ptr(),
                base_image.len(),
                archive_str.as_ptr(),
                archive_str.len(),
                stage_str.as_ptr(),
                stage_str.len(),
                target_kind,
                target_val,
                i32::from(inclusive),
                &mut out_lsn,
            )
        };
        if status == sys::BLOODGRES_TRAP {
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        leave_used_timelines(stage.path(), archive_dir)?;

        let _owner_lock;
        if existed {
            _owner_lock = acquire_owner_lock(&target_dir)?;
            // Somebody may have been faster.
            if is_occupied(&target_dir)? {
                return Err(occupied(&target_dir));
            }
            replace_database(stage.path(), &target_dir)?;
        } else {
            // The directory appears with its lock held. Renaming fails if it has been created and
            // filled in the meantime.
            _owner_lock = acquire_owner_lock(stage.path())?;
            if let Some(parent) = target_dir.parent() {
                fs::create_dir_all(parent)?;
                fs::rename(stage.path(), &target_dir)?;
                sync_dir(parent)?;
            }
        }
        Ok(out_lsn)
    }

    /// Validate `image` and write it atomically as `db.bg` inside `dir`, creating `dir` (mode
    /// `0700` on Unix) if needed.
    ///
    /// Refuses symlinked destination directories and refuses to overwrite a non-empty directory.
    /// Use [`Engine::restore_image_to_dir_force`] to replace an existing database directory.
    pub fn restore_image_to_dir(image: &[u8], dir: impl AsRef<Path>) -> Result<()> {
        restore_image_to_dir_inner(image, dir.as_ref(), false)
    }

    /// Validate `image` and write it atomically as `db.bg` inside `dir`, removing any stale
    /// `wal.bg` (and temporary checkpoint files) so the directory reopens cleanly at `image`.
    ///
    /// Refuses symlinked destination directories and refuses directories currently locked by a
    /// live [`shared`](crate::shared()) owner.
    pub fn restore_image_to_dir_force(image: &[u8], dir: impl AsRef<Path>) -> Result<()> {
        restore_image_to_dir_inner(image, dir.as_ref(), true)
    }

    /// Open a new PostgreSQL v3.0 session against this engine.
    pub fn open_session(&self) -> Result<Session> {
        self.check_not_poisoned()?;
        let _thread = ensure_blood_thread();
        let mut sess_handle: u64 = 0;
        let status = retry_transient_not_found(16, || unsafe {
            sys::bloodgres_session_open(self.inner.handle, &mut sess_handle)
        });
        if status == sys::BLOODGRES_TRAP {
            self.inner.poisoned.store(true, Ordering::Release);
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        Ok(Session {
            engine: self.clone(),
            handle: sess_handle,
            last_written: 0,
        })
    }
}

/// Independent PostgreSQL v3.0 wire-protocol session (`Send`, `!Sync`).
pub struct Session {
    engine: Engine,
    handle: u64,
    last_written: usize,
}

// SAFETY: Session handles live in Blood's atomic `std.hot` shared table and are mutated
// exclusively through `&mut Session`.
unsafe impl Send for Session {}

impl Session {
    /// Feed PG v3.0 frontend bytes and collect all ready backend response bytes into `out`.
    ///
    /// A session that ends may still have something to say, usually the `ErrorResponse` explaining
    /// why it was refused. After [`FeedStatus::Terminated`], send the client the first
    /// [`last_written`](Self::last_written) bytes of `out` before closing the connection.
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<FeedStatus> {
        let (status, _) = self.feed_inner(input, out)?;
        Ok(status)
    }

    /// How many bytes at the start of `out` the last [`feed`](Self::feed) filled, whatever status it
    /// returned.
    pub fn last_written(&self) -> usize {
        self.last_written
    }

    /// Internal variant that also returns the byte count written into `out` when Blood emits a
    /// final `ErrorResponse` alongside `BLOODGRES_TERMINATED` (e.g. startup `28000` rejection).
    pub(crate) fn feed_inner(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(FeedStatus, usize)> {
        self.last_written = 0;
        let (status, written) = self.feed_raw(input, out)?;
        self.last_written = written;
        Ok((status, written))
    }

    /// Like [`feed`](Self::feed), but what is ready may be only the first part of the response: a
    /// buffer that comes back full means that there may be more, to be had by feeding nothing.
    pub(crate) fn feed_chunk(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<FeedStatus> {
        self.last_written = 0;
        let (status, written) = self.feed_once(input, out, 0)?;
        self.last_written = written;
        Ok(status)
    }

    fn feed_raw(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<(FeedStatus, usize)> {
        let (mut status, mut written) = self.feed_once(input, out, 0)?;
        while written >= RESPONSE_CHUNK_BYTES
            && written == out.len()
            && matches!(status, FeedStatus::Ok(_))
        {
            let more = written.saturating_mul(2);
            out.try_reserve_exact(more - out.len())
                .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
            out.resize(more, 0);
            match self.feed_once(&[], out, written)? {
                (FeedStatus::Ok(n), _) if n > 0 => {
                    written += n;
                    status = FeedStatus::Ok(written);
                }
                (FeedStatus::Terminated, n) => return Ok((FeedStatus::Terminated, written + n)),
                // Nothing more. Whatever a later statement waits for, the next call finds out.
                _ => break,
            }
        }
        Ok((status, written))
    }

    /// One turn of the engine, whose output goes to `out[at..]`. Returns how much that is.
    fn feed_once(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        at: usize,
    ) -> Result<(FeedStatus, usize)> {
        self.engine.check_not_poisoned()?;
        let _thread = ensure_blood_thread();

        if out.len() < at + 4096 {
            out.resize(at + 4096, 0);
        }
        let mut needed = TAKES_PIECES;
        let room = &mut out[at..];
        // SAFETY: both slices are valid for their lengths during the call.
        let mut status = unsafe {
            sys::bloodgres_session_feed(
                self.handle,
                input.as_ptr(),
                input.len(),
                room.as_mut_ptr(),
                room.len(),
                &mut needed,
            )
        };

        let mut retries = 0u32;
        while status == sys::BLOODGRES_BUF_SMALL {
            if retries >= MAX_BUF_SMALL_RETRIES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "session response kept growing past buffer retry limit",
                )
                .into());
            }
            retries += 1;
            grow_response(out, at, needed)?;
            needed = TAKES_PIECES;
            let room = &mut out[at..];
            // Drain buffered response without re-feeding `input`
            let empty: [u8; 0] = [];
            status = unsafe {
                sys::bloodgres_session_feed(
                    self.handle,
                    empty.as_ptr(),
                    0,
                    room.as_mut_ptr(),
                    room.len(),
                    &mut needed,
                )
            };
        }

        match status {
            sys::BLOODGRES_TRAP => {
                self.engine.inner.poisoned.store(true, Ordering::Release);
                Err(read_thread_trap())
            }
            sys::BLOODGRES_OK => match usize::try_from(needed) {
                Ok(written) if written <= out.len() - at => Ok((FeedStatus::Ok(written), written)),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "engine reported more response bytes than the buffer holds",
                )
                .into()),
            },
            sys::BLOODGRES_NEED_MORE => Ok((FeedStatus::NeedMore, 0)),
            sys::BLOODGRES_WOULD_BLOCK => Ok((FeedStatus::WouldBlock, 0)),
            sys::BLOODGRES_TERMINATED => {
                let written = usize::try_from(needed)
                    .ok()
                    .filter(|&n| n <= out.len() - at)
                    .unwrap_or(0);
                Ok((FeedStatus::Terminated, written))
            }
            other => Err(Error::Abi(other)),
        }
    }
}

/// Make room after `out[..at]` for a buffered response of `needed` bytes: for a piece of it first, which
/// is enough for an engine that hands it out in pieces, then for all of it.
///
/// There is no limit but memory. PostgreSQL has none either.
fn grow_response(out: &mut Vec<u8>, at: usize, needed: u64) -> io::Result<()> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!("out of memory for a response of {needed} bytes"),
        )
    };
    let needed = usize::try_from(needed).map_err(|_| too_large())?;
    let room = if out.len() - at < RESPONSE_CHUNK_BYTES {
        needed.min(RESPONSE_CHUNK_BYTES)
    } else {
        needed
    };
    let len = at.checked_add(room).ok_or_else(too_large)?;
    if len > out.len() {
        out.try_reserve_exact(len - out.len())
            .map_err(|_| too_large())?;
        out.resize(len, 0);
    }
    Ok(())
}

fn occupied(dir: &Path) -> Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "destination directory {} is not empty (pass --force or use restore_image_to_dir_force to overwrite)",
            dir.display()
        ),
    )
    .into()
}

fn restore_image_to_dir_inner(image: &[u8], dir: &Path, force: bool) -> Result<()> {
    // Validate CRC32C, schema, and recovery before creating or modifying anything on disk.
    drop(Engine::from_image(image)?);

    let dir = prepare_db_dir(dir)?;
    // An unrelated directory does not get a lock file.
    if !force && !has_owner_lock(&dir)? && is_occupied(&dir)? {
        return Err(occupied(&dir));
    }
    // Hold the lock for everything that follows, so that concurrent `shared()`, `snapshot`, or
    // `restore` operations cannot race.
    let _owner_lock = acquire_owner_lock(&dir)?;
    if !force && is_occupied(&dir)? {
        return Err(occupied(&dir));
    }

    let stage = StageDir::create(&dir)?;
    write_new_file(&stage.path().join("db.bg"), image)?;
    replace_database(stage.path(), &dir)?;
    Ok(())
}

fn has_owner_lock(dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dir.join("owner.lock")) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Give the unserved database in `dir`, restored from a backup and the WAL in `archive`, a timeline
/// that nobody uses in that archive, like PostgreSQL does.
///
/// The engine takes the next one after that of the backup. Another database restored from the same
/// backup has taken that already if it has archived anything since.
fn leave_used_timelines(dir: &Path, archive: &Path) -> Result<()> {
    let newest = newest_timeline(archive)?;
    if timeline_on_disk(dir)? > newest {
        return Ok(());
    }
    let dir = dir.to_str().ok_or_else(not_utf8)?;
    Engine::open(dir)?.advance_timeline_past(newest)
}

fn not_utf8() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "database path is not valid UTF-8")
}

/// The timeline in `<dir>/db.bg`. That is the current one also of an open engine, which writes a
/// checkpoint whenever it changes.
pub(crate) fn timeline_on_disk(dir: &Path) -> io::Result<u32> {
    // The section with the timeline is among the last ones of the file.
    const MAX_TAIL: u64 = 64 * 1024 * 1024;
    let mut file = match File::open(dir.join("db.bg")) {
        Ok(file) => file,
        // A new database.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(1),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    let mut window = 256 * 1024;
    loop {
        let start = len.saturating_sub(window);
        file.seek(SeekFrom::Start(start))?;
        let mut tail = Vec::new();
        (&mut file).take(window).read_to_end(&mut tail)?;
        if let Some(timeline) = crate::repl::timeline_in_tail(&tail) {
            return Ok(timeline);
        }
        // Without the section, no timeline but the first was ever entered.
        if start == 0 || window >= MAX_TAIL {
            return Ok(1);
        }
        window *= 8;
    }
}

/// Create/open and acquire an exclusive non-blocking lock on `dir/owner.lock`.
fn acquire_owner_lock(dir: &Path) -> io::Result<File> {
    let file = open_lock_file(&dir.join("owner.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "{} is locked by a running Bloodgres server; stop it before restoring",
                dir.display()
            ),
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Write `payload` to the new file `path`, mode `0600`, and fsync it.
fn write_new_file(path: &Path, payload: &[u8]) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path)?;
    file.write_all(payload)?;
    file.sync_all()
}

fn prepare_pitr_archive_dir(path: &Path) -> io::Result<String> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAL archive directory path must not be empty",
        ));
    }
    let norm: PathBuf = path.components().collect();
    let meta = fs::symlink_metadata(&norm)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAL archive directory must not be a symlink",
        ));
    }
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("WAL archive path {} is not a directory", norm.display()),
        ));
    }
    let canon = norm.canonicalize()?;
    let utf8 = canon.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAL archive directory path is not valid UTF-8",
        )
    })?;
    if utf8.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAL archive directory path must not contain NUL",
        ));
    }
    Ok(utf8.to_owned())
}

fn prepare_pitr_target_dir(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PITR target directory path must not be empty",
        ));
    }
    let norm: PathBuf = path.components().collect();
    let resolved = match fs::symlink_metadata(&norm) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "PITR target directory must not be a symlink",
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("PITR target path {} is not a directory", norm.display()),
                ));
            }
            norm.canonicalize()?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let abs = if norm.is_absolute() {
                norm
            } else {
                std::env::current_dir()?.join(&norm)
            };
            // Resolve the deepest existing ancestor so Blood never sees `.`/`..` components,
            // without creating `target_dir` before PITR validation succeeds.
            let mut tail = Vec::new();
            let mut cur = abs.as_path();
            loop {
                match fs::symlink_metadata(cur) {
                    Ok(_) => {
                        let mut base = cur.canonicalize()?;
                        for seg in tail.into_iter().rev() {
                            base.push(seg);
                        }
                        break base;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        let Some(name) = cur.file_name() else {
                            return Err(err);
                        };
                        let Some(parent) = cur.parent() else {
                            return Err(err);
                        };
                        tail.push(name.to_os_string());
                        cur = parent;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Err(e) => return Err(e),
    };
    let utf8 = resolved.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "PITR target directory path is not valid UTF-8",
        )
    })?;
    if utf8.is_empty() || utf8 == ":memory:" || utf8.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid PITR target directory path",
        ));
    }
    Ok(resolved)
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

impl Drop for Session {
    fn drop(&mut self) {
        // Do not re-enter a poisoned engine: a trap can leave its locks held.
        if self.engine.is_poisoned() {
            return;
        }
        let Ok(_thread) = try_enter_blood_thread() else {
            return;
        };
        let status = unsafe { sys::bloodgres_session_close(self.handle) };
        if status == sys::BLOODGRES_TRAP {
            self.engine.inner.poisoned.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_poisoned_engine_reports_zero_wal_bytes_and_still_drops() {
        let engine = Engine::in_memory().expect("engine");
        let session = engine.open_session().expect("session");
        engine.poison();
        assert_eq!(engine.wal_bytes_written(), 0);
        assert!(matches!(engine.snapshot(), Err(Error::Poisoned)));
        drop(session);
        drop(engine);
    }
}
