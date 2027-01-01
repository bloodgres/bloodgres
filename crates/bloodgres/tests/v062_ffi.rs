//! v0.6.2: FFI handle safety (issue #22). Thread-local teardown, snapshot ownership, poisoned engines,
//! and how long `owner.lock` is held.

mod common;

use std::cell::RefCell;
use std::io::ErrorKind;
use std::process::Command;
use std::time::{Duration, Instant};

use bloodgres::{Engine, Error, Server, Session, SharedHandle};
use common::{Local, Scratch};

thread_local! {
    static ENGINE: RefCell<Option<Engine>> = const { RefCell::new(None) };
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
    static SERVER: RefCell<Option<Server>> = const { RefCell::new(None) };
    static SHARED: RefCell<Option<SharedHandle>> = const { RefCell::new(None) };
    static LAST_GASP: RefCell<Option<LastGasp>> = const { RefCell::new(None) };
}

/// Uses its engine from its destructor.
struct LastGasp(Engine, std::sync::mpsc::Sender<String>);

impl Drop for LastGasp {
    fn drop(&mut self) {
        let _ = self.1.send(Local::open(&self.0).one("SELECT max(n) FROM t"));
    }
}

/// Runs in a child process: a regression aborts the whole process.
#[test]
fn helper_thread_local_drops() {
    let Some(dir) = std::env::var_os("BG062_TLS_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    // Twice: thread-locals registered before the Blood registration are destroyed in a different
    // order than ones registered after it.
    for warm in [false, true] {
        let (tx, rx) = std::sync::mpsc::channel();
        let sub = dir.join(if warm { "warm" } else { "cold" });
        let sub2 = sub.clone();
        std::thread::spawn(move || {
            if warm {
                drop(Engine::in_memory().expect("register the thread first"));
            } else {
                // Registers the destructors before this thread has entered Blood.
                ENGINE.with(|c| assert!(c.borrow().is_none()));
                SESSION.with(|c| assert!(c.borrow().is_none()));
                SERVER.with(|c| assert!(c.borrow().is_none()));
                SHARED.with(|c| assert!(c.borrow().is_none()));
                LAST_GASP.with(|c| assert!(c.borrow().is_none()));
            }
            let durable = Engine::open_dir(sub.join("engine")).expect("open");
            Local::open(&durable).sql("CREATE TABLE t (n int); INSERT INTO t VALUES (41), (42)");
            SESSION.set(Some(durable.open_session().expect("session")));
            LAST_GASP.set(Some(LastGasp(durable.clone(), tx)));
            ENGINE.set(Some(durable));
            SERVER.set(Some(Server::in_memory().expect("server")));
            SHARED.set(Some(bloodgres::shared(sub.join("shared")).expect("shared")));
        })
        .join()
        .expect("thread");
        assert_eq!(rx.recv().expect("used the engine in a destructor"), "42");
        // The engine really was closed: closing checkpoints.
        let reopened = Engine::open_dir(sub2.join("engine")).expect("reopen");
        assert_eq!(Local::open(&reopened).one("SELECT count(*) FROM t"), "2");
        let shared = bloodgres::shared(sub2.join("shared")).expect("directory was released");
        assert!(shared.is_owner());
    }
    println!("TLS-DROPS-OK");
}

#[test]
fn thread_local_engine_session_and_server_drop_without_aborting() {
    let scratch = Scratch::new("tls");
    let out = Command::new(std::env::current_exe().expect("exe"))
        .args(["helper_thread_local_drops", "--exact", "--nocapture"])
        .env("BG062_TLS_DIR", &scratch.0)
        .output()
        .expect("run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("TLS-DROPS-OK"),
        "{}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn is_invalid_input<T>(res: Result<T, Error>) -> bool {
    matches!(res, Err(Error::Io(e)) if e.kind() == ErrorKind::InvalidInput)
}

#[test]
fn a_snapshot_only_branches_from_the_engine_that_took_it() {
    let a = Engine::in_memory().expect("a");
    let b = Engine::in_memory().expect("b");
    Local::open(&a).sql("CREATE TABLE who (name text); INSERT INTO who VALUES ('a')");
    Local::open(&b).sql("CREATE TABLE who (name text); INSERT INTO who VALUES ('b')");
    let snap_a = a.snapshot().expect("snap a");
    let snap_b = b.snapshot().expect("snap b");

    assert!(is_invalid_input(a.branch(snap_b)));
    assert!(is_invalid_input(b.branch(snap_a)));

    // A clone is the same engine; a branch is a different one.
    let child = a.clone().branch(snap_a).expect("branch through a clone");
    assert_eq!(Local::open(&child).one("SELECT name FROM who"), "a");
    assert!(is_invalid_input(child.branch(snap_a)));
    let grandchild = child.branch(child.snapshot().expect("snap")).expect("branch");
    assert_eq!(Local::open(&grandchild).one("SELECT name FROM who"), "a");

    let server = Server::from_engine(a.clone()).expect("server");
    assert!(server.branch_server(snap_a).is_ok());
    assert!(is_invalid_input(server.branch_server(snap_b)));
}

fn times_out(dir: &std::path::Path) -> bool {
    matches!(bloodgres::shared(dir), Err(Error::Io(e)) if e.kind() == ErrorKind::TimedOut)
}

#[test]
fn owner_lock_outlives_the_handle_while_engine_clones_are_open() {
    let scratch = Scratch::new("lock");
    let dir = scratch.join("db");

    // `close()` with a clone left over.
    let handle = bloodgres::shared(&dir).expect("owner");
    let clone = handle.server().expect("server").engine().clone();
    Local::open(&clone).sql("CREATE TABLE t (n int)");
    handle.close().expect("close");
    assert!(!dir.join("endpoint.meta").exists());
    let refused = std::thread::spawn({
        let dir = dir.clone();
        move || times_out(&dir)
    });
    // Still the only engine on the files, so what it writes is not lost.
    Local::open(&clone).sql("INSERT INTO t VALUES (1)");
    assert!(refused.join().expect("join"), "directory was up for grabs");
    // A session alone holds the directory too.
    let session = clone.open_session().expect("session");
    drop(clone);
    let lock = std::fs::File::open(dir.join("owner.lock")).expect("lock file");
    assert!(lock.try_lock().is_err(), "released under an open session");
    drop(session);
    lock.try_lock().expect("released with the last user");
    lock.unlock().expect("unlock");

    // Dropping the handle behaves the same, and the next owner sees every write.
    let handle = bloodgres::shared(&dir).expect("next owner");
    let clone = handle.server().expect("server").engine().clone();
    drop(handle);
    assert!(lock.try_lock().is_err(), "released under an open engine");
    Local::open(&clone).sql("INSERT INTO t VALUES (2)");
    drop(clone);
    let start = Instant::now();
    let handle = bloodgres::shared(&dir).expect("third owner");
    assert!(handle.is_owner() && start.elapsed() < Duration::from_secs(4));
    let count = Local::open(handle.server().unwrap().engine()).one("SELECT count(*) FROM t");
    assert_eq!(count, "2");
}

#[test]
fn a_failed_start_releases_the_directory() {
    let scratch = Scratch::new("lockfail");
    let dir = scratch.join("db");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("db.bg"), b"not a database").unwrap();
    assert!(bloodgres::shared(&dir).is_err());
    std::fs::remove_file(dir.join("db.bg")).unwrap();
    assert!(bloodgres::shared(&dir).expect("lock was released").is_owner());
}
