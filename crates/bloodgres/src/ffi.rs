//! Safe Rust FFI wrapper around `bloodgres-sys` with RAII thread registration
//! (`bloodgres_thread_enter`/`bloodgres_thread_leave`) and trap containment.

use std::cell::Cell;
use std::ffi::CStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bloodgres_sys as sys;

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
