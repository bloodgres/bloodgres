//! Safe Rust FFI wrapper around `bloodgres-sys` with RAII thread registration
//! (`bloodgres_thread_enter`/`bloodgres_thread_leave`) and trap containment.

use std::cell::Cell;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use bloodgres_sys as sys;

use crate::server::random_hex;
#[cfg(unix)]
use crate::shared::{O_NOFOLLOW, O_NONBLOCK};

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

/// Largest buffered response [`Session::feed`] will allocate for.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// Largest database snapshot image [`Engine::dump_image`] will allocate for.
const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;
/// Initial buffer allocated by [`Engine::dump_image`] before retrying on `BUF_SMALL`.
const INITIAL_IMAGE_BUFFER_BYTES: usize = 64 * 1024;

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

impl ThreadGuard {
    fn ensure_entered(&self) {
        if !self.registered.get() {
            let rc = unsafe { sys::bloodgres_thread_enter() };
            assert_eq!(rc, 0, "bloodgres_thread_enter failed with code {rc}");
            self.registered.set(true);
        }
    }
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        if self.registered.get() {
            unsafe { sys::bloodgres_thread_leave() };
            self.registered.set(false);
        }
    }
}

thread_local! {
    static BLOOD_THREAD: ThreadGuard = const { ThreadGuard { registered: Cell::new(false) } };
}

pub(crate) fn ensure_blood_thread() {
    BLOOD_THREAD.with(ThreadGuard::ensure_entered);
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
    ensure_blood_thread();
    unsafe { sys::bloodgres_abi_version() }
}

/// Trigger a deliberate Blood checked-arithmetic trap to verify containment in Rust/Tokio tests.
pub fn trigger_test_trap(trigger: i32) -> Result<()> {
    ensure_blood_thread();
    let status = unsafe { sys::bloodgres_test_trap(trigger) };
    if status == sys::BLOODGRES_TRAP {
        return Err(read_thread_trap());
    }
    if status != sys::BLOODGRES_OK {
        return Err(Error::Abi(status));
    }
    Ok(())
}

struct EngineInner {
    handle: u64,
    poisoned: AtomicBool,
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        // Closing checkpoints. After a trap the arena may be torn, and writing it out would
        // replace a healthy `db.bg`, so the engine is leaked and recovery replays the WAL.
        if self.poisoned.load(Ordering::Acquire) {
            return;
        }
        ensure_blood_thread();
        unsafe {
            let _ = sys::bloodgres_engine_close(self.handle);
        }
    }
}

/// Shared, thread-safe embedded Bloodgres database engine.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
}

/// Immutable O(1) Copy-on-Write database snapshot handle for fast test slot branching.
#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    pub(crate) id: u64,
}

impl Engine {
    /// Open an in-memory Bloodgres engine (sub-millisecond startup, zero `initdb`).
    pub fn in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    /// Open a Bloodgres engine on the database directory `path`, creating it (mode `0700` on
    /// Unix) if it does not exist. The path must be valid UTF-8.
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
        ensure_blood_thread();
        let mut handle: u64 = 0;
        let bytes = path.as_bytes();
        let status = unsafe { sys::bloodgres_engine_open(bytes.as_ptr(), bytes.len(), &mut handle) };
        if status == sys::BLOODGRES_TRAP {
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        Ok(Self {
            inner: Arc::new(EngineInner {
                handle,
                poisoned: AtomicBool::new(false),
            }),
        })
    }

    /// Whether a Blood runtime trap has made this engine unusable.
    pub fn is_poisoned(&self) -> bool {
        self.inner.poisoned.load(Ordering::Acquire)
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
        ensure_blood_thread();
        let mut snap_id: u64 = 0;
        let status = unsafe { sys::bloodgres_engine_snapshot(self.inner.handle, &mut snap_id) };
        if status == sys::BLOODGRES_TRAP {
            self.inner.poisoned.store(true, Ordering::Release);
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        Ok(Snapshot { id: snap_id })
    }

    /// Spawn a fresh isolated engine branched from `snap` in sub-millisecond time.
    pub fn branch(&self, snap: Snapshot) -> Result<Self> {
        self.check_not_poisoned()?;
        ensure_blood_thread();
        let mut child_handle: u64 = 0;
        let status = unsafe { sys::bloodgres_engine_branch(self.inner.handle, snap.id, &mut child_handle) };
        if status == sys::BLOODGRES_TRAP {
            self.inner.poisoned.store(true, Ordering::Release);
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        Ok(Self {
            inner: Arc::new(EngineInner {
                handle: child_handle,
                poisoned: AtomicBool::new(false),
            }),
        })
    }

    /// Flush a durable checkpoint (`db.bg.tmp` -> `db.bg` + truncate `wal.bg`).
    pub fn checkpoint(&self) -> Result<()> {
        self.check_not_poisoned()?;
        ensure_blood_thread();
        let status = unsafe { sys::bloodgres_engine_checkpoint(self.inner.handle) };
        if status == sys::BLOODGRES_TRAP {
            self.inner.poisoned.store(true, Ordering::Release);
            return Err(read_thread_trap());
        }
        if status != sys::BLOODGRES_OK {
            return Err(Error::Abi(status));
        }
        Ok(())
    }

    /// Total compact redo-only committed WAL bytes written by this engine.
    pub fn wal_bytes_written(&self) -> u64 {
        ensure_blood_thread();
        unsafe { sys::bloodgres_engine_wal_bytes(self.inner.handle) }
    }

    /// Serialize a consistent image of all committed state across every database (in the exact
    /// on-disk `db.bg` format with CRC32C checksum). Open uncommitted transactions are excluded.
    pub fn dump_image(&self) -> Result<Vec<u8>> {
        self.check_not_poisoned()?;
        ensure_blood_thread();

        let mut buf = vec![0u8; INITIAL_IMAGE_BUFFER_BYTES];
        for attempt in 0..16u32 {
            let mut needed: u64 = 0;
            let status = unsafe {
                sys::bloodgres_engine_dump_image(
                    self.inner.handle,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut needed,
                )
            };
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
        ensure_blood_thread();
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
            inner: Arc::new(EngineInner {
                handle,
                poisoned: AtomicBool::new(false),
            }),
        })
    }

    /// Request cancellation of an in-flight or lock-waiting query identified by its PostgreSQL
    /// `BackendKeyData` `(pid, secret_key)`.
    ///
    /// Returns `Ok(true)` if an active session matched both `pid` and `secret_key` and was
    /// signaled, or `Ok(false)` if no matching session exists.
    pub fn cancel_query(&self, pid: i32, secret_key: i32) -> Result<bool> {
        self.check_not_poisoned()?;
        ensure_blood_thread();
        let status =
            unsafe { sys::bloodgres_engine_cancel_query(self.inner.handle, pid, secret_key) };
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
        ensure_blood_thread();
        let mut sess_handle: u64 = 0;
        let status = unsafe { sys::bloodgres_session_open(self.inner.handle, &mut sess_handle) };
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
        })
    }
}

/// Independent PostgreSQL v3.0 wire-protocol session (`Send`, `!Sync`).
pub struct Session {
    engine: Engine,
    handle: u64,
}

// SAFETY: Session handles live in Blood's atomic `std.hot` shared table and are mutated
// exclusively through `&mut Session`.
unsafe impl Send for Session {}

impl Session {
    /// Feed PG v3.0 frontend bytes and collect all ready backend response bytes into `out`.
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<FeedStatus> {
        self.engine.check_not_poisoned()?;
        ensure_blood_thread();

        if out.len() < 4096 {
            out.resize(4096, 0);
        }
        let mut needed: u64 = 0;
        let mut status = unsafe {
            sys::bloodgres_session_feed(
                self.handle,
                input.as_ptr(),
                input.len(),
                out.as_mut_ptr(),
                out.len(),
                &mut needed,
            )
        };

        if status == sys::BLOODGRES_BUF_SMALL {
            grow_response(out, needed)?;
            needed = 0;
            // Drain buffered response without re-feeding `input`
            let empty: [u8; 0] = [];
            status = unsafe {
                sys::bloodgres_session_feed(
                    self.handle,
                    empty.as_ptr(),
                    0,
                    out.as_mut_ptr(),
                    out.len(),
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
                Ok(written) if written <= out.len() => Ok(FeedStatus::Ok(written)),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "engine reported more response bytes than the buffer holds",
                )
                .into()),
            },
            sys::BLOODGRES_NEED_MORE => Ok(FeedStatus::NeedMore),
            sys::BLOODGRES_WOULD_BLOCK => Ok(FeedStatus::WouldBlock),
            sys::BLOODGRES_TERMINATED => Ok(FeedStatus::Terminated),
            other => Err(Error::Abi(other)),
        }
    }
}

/// Grow `out` to the `needed` bytes of a buffered response, up to [`MAX_RESPONSE_BYTES`].
fn grow_response(out: &mut Vec<u8>, needed: u64) -> io::Result<()> {
    let needed = usize::try_from(needed)
        .ok()
        .filter(|&n| n <= MAX_RESPONSE_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("response of {needed} bytes exceeds the 64 MiB limit"),
            )
        })?;
    out.try_reserve_exact(needed.saturating_sub(out.len()))
        .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
    out.resize(needed, 0);
    Ok(())
}

fn restore_image_to_dir_inner(image: &[u8], dir: &Path, force: bool) -> Result<()> {
    // Validate CRC32C, schema, and recovery before creating or modifying anything on disk.
    let validated = Engine::from_image(image)?;
    drop(validated);

    let dir = prepare_db_dir(dir)?;
    if !force && fs::read_dir(&dir)?.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "destination directory {} is not empty (pass --force or use restore_image_to_dir_force to overwrite)",
                dir.display()
            ),
        )
        .into());
    }

    // Never overwrite files underneath a running `bloodgres::shared` owner.
    let _owner_lock = try_lock_existing_owner_lock(&dir)?;

    let db_path = dir.join("db.bg");
    if let Ok(meta) = fs::symlink_metadata(&db_path)
        && meta.is_dir()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a directory", db_path.display()),
        )
        .into());
    }

    // Stage the full image into an unpredictable 0600 temp file and fsync it first.
    let tmp_path = write_staged_file(&dir, ".db.bg.restore", image)?;
    let finish = (|| -> io::Result<()> {
        // Remove stale WAL and checkpoint temp files before swapping db.bg so a crash can never
        // pair the restored db.bg with an older database's wal.bg.
        let mut removed_stale = false;
        for stale in ["wal.bg", "wal.bg.tmp", "db.bg.tmp"] {
            let stale_path = dir.join(stale);
            match fs::symlink_metadata(&stale_path) {
                Ok(meta) if meta.is_dir() => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} is a directory", stale_path.display()),
                    ));
                }
                Ok(_) => {
                    fs::remove_file(&stale_path)?;
                    removed_stale = true;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if removed_stale {
            sync_dir(&dir)?;
        }
        fs::rename(&tmp_path, &db_path)?;
        sync_dir(&dir)?;
        Ok(())
    })();

    if finish.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    finish?;
    Ok(())
}

/// Acquire an exclusive non-blocking lock on `dir/owner.lock` only if it already exists.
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
                "{} is locked by a running Bloodgres server; stop it before restoring",
                dir.display()
            ),
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Write `payload` to a new unpredictable `0600` temp file in `dir` and fsync it.
fn write_staged_file(dir: &Path, prefix: &str, payload: &[u8]) -> io::Result<PathBuf> {
    let pid = std::process::id();
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);

    for _ in 0..32 {
        let tmp = dir.join(format!("{prefix}-{pid}-{}.tmp", random_hex(16)?));
        match opts.open(&tmp) {
            Ok(mut file) => {
                let res = file.write_all(payload).and_then(|()| file.sync_all());
                drop(file);
                if let Err(err) = res {
                    let _ = fs::remove_file(&tmp);
                    return Err(err);
                }
                return Ok(tmp);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temporary file",
    ))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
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
        ensure_blood_thread();
        let status = unsafe { sys::bloodgres_session_close(self.handle) };
        if status == sys::BLOODGRES_TRAP {
            self.engine.inner.poisoned.store(true, Ordering::Release);
        }
    }
}
