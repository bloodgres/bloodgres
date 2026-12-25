//! `Server::open` and `bloodgres::shared`: one database directory, one owner, many clients,
//! including real OS processes.
//!
//! Rows are only checked while the owner that wrote them is alive: whether they outlive it is
//! a property of the storage engine, not of directory ownership.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use bloodgres::{Error, Server, SharedHandle};
use tokio_postgres::{Client, NoTls};

/// A scratch directory, removed on drop. `db` inside it does not exist yet.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("bloodgres-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch dir");
        Self(root)
    }

    fn db(&self) -> PathBuf {
        self.0.join("db")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// Create `table`, write to it and read it back.
async fn serves_queries(client: &Client, table: &str) {
    client
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table};
             CREATE TABLE {table} (id BIGSERIAL PRIMARY KEY, n INT);
             INSERT INTO {table} (n) VALUES (1), (2)"
        ))
        .await
        .expect("write");
    let row = client
        .query_one(&format!("SELECT count(*) FROM {table}"), &[])
        .await
        .expect("read");
    assert_eq!(row.get::<_, i64>(0), 2);
}

/// This test binary again, running only the helper test `helper` against `dir`.
fn helper_command(helper: &str, flag: &str, dir: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([helper, "--exact", "--nocapture", "--test-threads=1"])
        .env(flag, "1")
        .env("BLOODGRES_MP_DIR", dir);
    command
}

fn helper_dir(flag: &str) -> Option<PathBuf> {
    std::env::var_os(flag)?;
    Some(std::env::var_os("BLOODGRES_MP_DIR").expect("BLOODGRES_MP_DIR").into())
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Not a test on its own: the worker process of the multi-process test.
#[tokio::test]
async fn mp_helper_worker() {
    let Some(dir) = helper_dir("BLOODGRES_MP_HELPER") else {
        return;
    };
    let handle = bloodgres::shared(&dir).expect("join as client");
    assert!(!handle.is_owner(), "the parent process owns the directory");
    assert!(handle.server().is_none());

    let client = connect(&handle.url("app")).await;
    let seen = client.query_one("SELECT count(*) FROM jobs", &[]).await.expect("read");
    assert_eq!(seen.get::<_, i64>(0), 1, "the worker sees the owner's row");
    client
        .execute("INSERT INTO jobs (body) VALUES ($1), ($2)", &[&"from-worker-1", &"from-worker-2"])
        .await
        .expect("insert");
    println!("BG_WORKER_DONE");
}

/// Not a test on its own: an owner process that waits to be killed.
#[test]
fn mp_helper_owner() {
    let Some(dir) = helper_dir("BLOODGRES_MP_OWNER") else {
        return;
    };
    let handle = bloodgres::shared(&dir).expect("own");
    assert!(handle.is_owner());
    println!("BG_OWNER_READY");
    std::io::stdout().flush().expect("flush");
    thread::sleep(Duration::from_secs(60));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shared_owner_and_client_coordination() {
    let scratch = Scratch::new("coordination");
    let dir = scratch.db();

    let owner = bloodgres::shared(&dir).expect("first handle");
    let client_handle = bloodgres::shared(&dir).expect("second handle");
    assert!(owner.is_owner() && owner.server().is_some());
    assert!(!client_handle.is_owner() && client_handle.server().is_none());
    assert_eq!(client_handle.port(), owner.port());
    assert_eq!(client_handle.url("app"), owner.url("app"));
    assert_eq!(client_handle.tcp_url("app"), owner.tcp_url("app"));

    let writer = connect(&client_handle.url("app")).await;
    writer
        .batch_execute(
            "CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT);
             INSERT INTO notes (body) VALUES ('a'), ('b')",
        )
        .await
        .expect("client writes");
    let reader = connect(&owner.url("app")).await;
    let rows = reader.query("SELECT body FROM notes ORDER BY id", &[]).await.expect("owner reads");
    let bodies: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(bodies, ["a", "b"]);

    // Probes are connections that close without a word; many of them disturb nothing.
    for _ in 0..50 {
        assert!(!bloodgres::shared(&dir).expect("probe").is_owner());
    }
    serves_queries(&connect(&owner.tcp_url("app")).await, "over_tcp").await;

    // A client handle going away leaves the owner serving.
    drop(client_handle);
    serves_queries(&reader, "after_client").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shared_real_multiprocess_owner_and_worker() {
    let scratch = Scratch::new("multiprocess");
    let dir = scratch.db();
    let owner = bloodgres::shared(&dir).expect("own");
    assert!(owner.is_owner());
    let client = connect(&owner.url("app")).await;
    client
        .batch_execute(
            "CREATE TABLE jobs (id BIGSERIAL PRIMARY KEY, body TEXT);
             INSERT INTO jobs (body) VALUES ('from-owner')",
        )
        .await
        .expect("schema");

    let output = helper_command("mp_helper_worker", "BLOODGRES_MP_HELPER", &dir)
        .output()
        .expect("spawn worker");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("BG_WORKER_DONE"),
        "worker failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let rows = client.query("SELECT body FROM jobs ORDER BY id", &[]).await.expect("read back");
    let bodies: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(bodies, ["from-owner", "from-worker-1", "from-worker-2"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shared_killed_owner_process_is_taken_over() {
    let scratch = Scratch::new("killed-owner");
    let dir = scratch.db();
    let mut child = KillOnDrop(
        helper_command("mp_helper_owner", "BLOODGRES_MP_OWNER", &dir)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn owner"),
    );
    let mut lines = BufReader::new(child.0.stdout.take().expect("stdout")).lines();
    assert!(
        lines.any(|line| line.expect("child output").contains("BG_OWNER_READY")),
        "the owner process exited early"
    );

    let attached = bloodgres::shared(&dir).expect("join the other process");
    assert!(!attached.is_owner());
    serves_queries(&connect(&attached.url("app")).await, "remote").await;

    // SIGKILL: no destructor runs, so the metadata and the socket stay behind.
    child.0.kill().expect("kill");
    child.0.wait().expect("reap");
    let meta = fs::read_to_string(dir.join("endpoint.meta")).expect("stale metadata");
    assert!(meta.contains(&format!("pid={}\n", child.0.id())), "{meta}");
    let stale_socket_dir = PathBuf::from(
        meta.lines().find_map(|l| l.strip_prefix("socket_dir=")).expect("socket_dir"),
    );

    let owner = bloodgres::shared(&dir).expect("take over");
    assert!(owner.is_owner());
    serves_queries(&connect(&owner.url("app")).await, "local").await;
    #[cfg(unix)]
    assert!(!stale_socket_dir.exists(), "stale socket left at {stale_socket_dir:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shared_owner_handoff_and_stale_meta_recovery() {
    let scratch = Scratch::new("handoff");
    let dir = scratch.db();
    fs::create_dir_all(&dir).expect("dir");

    // What a crashed owner leaves: a dead PID, a dead port and a socket nobody accepts on.
    let dead_port = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr").port();
    let dead_pid = 999_000_000 + std::process::id() % 1_000_000;
    let stale_socket_dir = PathBuf::from(format!("/tmp/bg-{dead_pid}-1"));
    #[cfg(unix)]
    {
        let _ = fs::remove_dir_all(&stale_socket_dir);
        fs::create_dir(&stale_socket_dir).expect("stale dir");
        drop(
            std::os::unix::net::UnixListener::bind(stale_socket_dir.join(format!(".s.PGSQL.{dead_port}")))
                .expect("stale socket"),
        );
    }
    let meta_path = dir.join("endpoint.meta");
    fs::write(
        &meta_path,
        format!("pid={dead_pid}\nport={dead_port}\nsocket_dir={}\n", stale_socket_dir.display()),
    )
    .expect("plant");

    let first = bloodgres::shared(&dir).expect("recover");
    assert!(first.is_owner());
    assert!(!stale_socket_dir.exists());
    let meta = fs::read_to_string(&meta_path).expect("metadata");
    assert!(meta.contains(&format!("pid={}\n", std::process::id())), "{meta}");
    assert!(meta.contains(&format!("port={}\n", first.port())), "{meta}");
    let connected = connect(&first.url("app")).await;
    let over_tcp = connect(&first.tcp_url("app")).await;
    serves_queries(&connected, "first").await;

    // Dropping the owner must not wait for clients that stay connected, and must cut them off.
    let started = Instant::now();
    drop(first);
    assert!(started.elapsed() < Duration::from_secs(2), "drop took {:?}", started.elapsed());
    assert!(!meta_path.exists());
    assert!(connected.simple_query("SELECT 1").await.is_err());
    assert!(over_tcp.simple_query("SELECT 1").await.is_err());

    let second = bloodgres::shared(&dir).expect("hand off");
    assert!(second.is_owner());
    serves_queries(&connect(&second.url("app")).await, "second").await;
}

#[test]
fn test_shared_waits_out_a_busy_lock_then_takes_over_or_times_out() {
    let scratch = Scratch::new("busy-lock");
    let dir = scratch.db();
    fs::create_dir_all(&dir).expect("dir");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("owner.lock"))
        .expect("lock file");

    // A holder that never publishes an endpoint.
    lock.try_lock().expect("lock");
    let started = Instant::now();
    match bloodgres::shared(&dir) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), ErrorKind::TimedOut),
        other => panic!("expected a timeout, got {other:?}"),
    }
    assert!(started.elapsed() >= Duration::from_secs(5));

    // A holder that lets go while a caller is waiting.
    let waiter = thread::spawn({
        let dir = dir.clone();
        move || bloodgres::shared(dir).map(|handle: SharedHandle| handle.is_owner())
    });
    thread::sleep(Duration::from_millis(200));
    assert!(!waiter.is_finished());
    lock.unlock().expect("unlock");
    assert!(waiter.join().expect("join").expect("take over"));
}

#[cfg(unix)]
#[test]
fn test_shared_directory_permissions_unix() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;

    let scratch = Scratch::new("permissions");
    let dir = scratch.0.join("storage/bloodgres");
    let handle = bloodgres::shared(&dir).expect("own");
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("endpoint.meta")), 0o600);
    assert_eq!(mode(&dir.join("owner.lock")), 0o600);
    let socket_dir = handle.server().expect("owner").socket_dir().to_path_buf();
    assert_eq!(mode(&socket_dir), 0o700);
    assert!(socket_dir.join(format!(".s.PGSQL.{}", handle.port())).as_os_str().len() < 80);

    // A directory the caller already had keeps its permissions.
    let existing = scratch.0.join("existing");
    fs::create_dir(&existing).expect("dir");
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o750)).expect("chmod");
    drop(Server::open(&existing).expect("open"));
    assert_eq!(mode(&existing), 0o750);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_server_open_directory_lifecycle() {
    let scratch = Scratch::new("server-open");
    let dir = scratch.db();

    let server = Server::open(&dir).expect("open");
    assert!(dir.is_dir());
    let url = server.url("app");
    let client = connect(&url).await;
    serves_queries(&client, "t").await;
    #[cfg(unix)]
    let socket_dir = server.socket_dir().to_path_buf();

    drop(server);
    #[cfg(unix)]
    assert!(!socket_dir.exists());
    assert!(client.simple_query("SELECT 1").await.is_err());
    assert!(tokio_postgres::connect(&url, NoTls).await.is_err());

    let again = Server::open(&dir).expect("reopen");
    serves_queries(&connect(&again.url("app")).await, "u").await;

    // A file is not a database directory.
    let file = scratch.0.join("file");
    fs::write(&file, b"").expect("file");
    assert!(matches!(Server::open(&file), Err(Error::Io(_))));
}
