//! `Server::open` and `bloodgres::shared`: one database directory, one owner, many clients,
//! including real OS processes.
//!
//! Rows are only checked while the owner that wrote them is alive: whether they outlive it is
//! a property of the storage engine, not of directory ownership.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use bloodgres::{Error, Server, SharedHandle};
use tokio_postgres::error::SqlState;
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
    let local_client = connect(&owner.url("app")).await;
    // Rows written to the killed owner before SIGKILL MUST survive crash recovery!
    let survived: i64 = local_client
        .query_one("SELECT count(*) FROM remote", &[])
        .await
        .expect("committed rows survived SIGKILL")
        .get(0);
    assert_eq!(survived, 2, "committed rows must survive SIGKILL of owner");
    serves_queries(&local_client, "local").await;
    #[cfg(unix)]
    assert!(!stale_socket_dir.exists(), "stale socket left at {stale_socket_dir:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_durable_restart_checkpoint_and_hnsw_persistence() {
    let scratch = Scratch::new("durable-e2e");
    let dir = scratch.db();

    {
        let srv = Server::open(&dir).expect("open durable server");
        let client = connect(&srv.url("app")).await;
        client
            .batch_execute(
                "CREATE EXTENSION IF NOT EXISTS vector;
                 CREATE TABLE docs (
                     id BIGSERIAL PRIMARY KEY,
                     title TEXT NOT NULL,
                     price NUMERIC(10, 2) NOT NULL,
                     meta JSONB NOT NULL,
                     embedding vector(4) NOT NULL
                 );
                 CREATE INDEX docs_emb_hnsw ON docs USING hnsw (embedding vector_cosine_ops);
                 INSERT INTO docs (title, price, meta, embedding) VALUES
                     ('wine', 19.99, '{\"tag\":\"napa\"}', '[1,0,0,0]'),
                     ('pasta', 12.50, '{\"tag\":\"rome\"}', '[0,1,0,0]');
                 UPDATE docs SET price = 24.99 WHERE title = 'wine';",
            )
            .await
            .expect("initial writes");

        // Checkpoint via C ABI, then commit one more post-checkpoint WAL transaction!
        srv.checkpoint().expect("checkpoint via C ABI");
        assert!(dir.join("db.bg").is_file(), "db.bg created by checkpoint");
        assert!(dir.join("wal.bg").is_file(), "wal.bg present");

        client
            .execute(
                "INSERT INTO docs (title, price, meta, embedding) VALUES ('espresso', 4.50, '{\"tag\":\"milan\"}', '[0.9,0.1,0,0]')",
                &[],
            )
            .await
            .expect("post-checkpoint insert");
    }

    // Reopen from disk in a brand-new Engine + Server and verify full recovery + HNSW index + sequence continuation!
    {
        let srv2 = Server::open(&dir).expect("reopen durable server");
        let client = connect(&srv2.url("app")).await;

        let count: i64 = client
            .query_one("SELECT count(*) FROM docs", &[])
            .await
            .expect("count")
            .get(0);
        assert_eq!(count, 3);

        let wine_price: String = client
            .query_one("SELECT price::text FROM docs WHERE title = 'wine'", &[])
            .await
            .expect("wine price")
            .get(0);
        assert_eq!(wine_price, "24.99");

        let nearest: String = client
            .query_one(
                "SELECT title FROM docs ORDER BY (embedding <=> '[0.95,0.05,0,0]'::vector) ASC LIMIT 1",
                &[],
            )
            .await
            .expect("hnsw nearest after recovery")
            .get(0);
        assert_eq!(nearest, "wine");

        // Verify BIGSERIAL continued monotonically past 3 -> 4!
        let next_id: i64 = client
            .query_one(
                "INSERT INTO docs (title, price, meta, embedding) VALUES ('gelato', 6.00, '{\"tag\":\"florence\"}', '[0,0,1,0]') RETURNING id",
                &[],
            )
            .await
            .expect("sequence continuation")
            .get(0);
        assert_eq!(next_id, 4);
    }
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

/// The password inside a `tcp_url`.
fn token_of(url: &str) -> &str {
    let rest = url.strip_prefix("postgres://postgres:").expect("password in the URL");
    rest.split_once('@').expect("authority").0
}

/// The next backend message: its tag and body.
fn read_message(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header).expect("message header");
    let len = u32::from_be_bytes(header[1..].try_into().expect("length")) as usize;
    let mut body = vec![0u8; len - 4];
    stream.read_exact(&mut body).expect("message body");
    (header[0], body)
}

/// Speak the protocol up to the server's password request.
fn start_raw(port: u16) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    // SSLRequest, which is turned down, then the StartupMessage.
    stream.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).expect("ssl request");
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer).expect("answer");
    assert_eq!(&answer, b"N");
    let body = b"\0\x03\0\0user\0postgres\0database\0app\0\0";
    stream.write_all(&(body.len() as u32 + 4).to_be_bytes()).expect("length");
    stream.write_all(body).expect("startup");
    assert_eq!(read_message(&mut stream), (b'R', vec![0, 0, 0, 3]), "cleartext password request");
    stream
}

fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut frame = vec![tag];
    frame.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    frame.extend_from_slice(body);
    frame
}

/// Answer the password request with `reply`: the server must refuse it and hang up.
fn assert_refused(port: u16, reply: &[u8]) {
    let mut stream = start_raw(port);
    stream.write_all(reply).expect("reply");
    let (tag, body) = read_message(&mut stream);
    assert_eq!(tag, b'E');
    assert!(body.split(|&b| b == 0).any(|field| field == b"C28P01"), "{body:?}");
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).expect("closed");
    assert!(rest.is_empty(), "{rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tcp_requires_random_auth_token() {
    let scratch = Scratch::new("tcp-auth");
    let dir = scratch.db();
    let owner = bloodgres::shared(&dir).expect("own");
    let server = owner.server().expect("owner");
    let (port, url) = (server.port(), server.tcp_url("app"));
    let token = token_of(&url);
    assert_eq!(token.len(), 32);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()), "{token}");
    let other = Server::in_memory().expect("second server");
    assert_ne!(token, token_of(&other.tcp_url("app")), "every server has its own password");

    let client = connect(&url).await;
    serves_queries(&client, "authed").await;
    let attached = bloodgres::shared(&dir).expect("client handle");
    assert_eq!(attached.tcp_url("app"), url);
    serves_queries(&connect(&attached.tcp_url("app")).await, "attached").await;
    let meta = fs::read_to_string(dir.join("endpoint.meta")).expect("metadata");
    assert!(meta.contains(&format!("tcp_token={token}\n")), "{meta}");

    // A result far larger than the session's buffers, then a small one on the same session.
    let large = "x".repeat(300_000);
    client.execute("CREATE TABLE big (body TEXT)", &[]).await.expect("create");
    client.execute("INSERT INTO big VALUES ($1)", &[&large]).await.expect("insert");
    let row = client.query_one("SELECT body FROM big", &[]).await.expect("large result");
    assert_eq!(row.get::<_, &str>(0), large);
    serves_queries(&client, "after_large").await;

    let wrong = format!("postgres://postgres:wrong@127.0.0.1:{port}/app?sslmode=disable");
    let error = tokio_postgres::connect(&wrong, NoTls).await.err().expect("wrong password");
    assert_eq!(error.code(), Some(&SqlState::INVALID_PASSWORD), "{error:?}");
    // With no password tokio-postgres gives up by itself, before the server can answer.
    let none = format!("postgres://postgres@127.0.0.1:{port}/app?sslmode=disable");
    assert!(tokio_postgres::connect(&none, NoTls).await.is_err());
    // A client that carries on regardless is told 28P01.
    assert_refused(port, &frame(b'p', b"\0"));
    assert_refused(port, &frame(b'p', format!("{token}0\0").as_bytes()));
    assert_refused(port, &frame(b'p', token.as_bytes()));
    assert_refused(port, &frame(b'Q', b"CREATE TABLE intruder (n INT)\0"));
    assert!(client.query("SELECT * FROM intruder", &[]).await.is_err());
    let mut oversized = vec![b'p'];
    oversized.extend_from_slice(&1_000_000u32.to_be_bytes());
    assert_refused(port, &oversized);

    let mut good = start_raw(port);
    good.write_all(&frame(b'p', format!("{token}\0").as_bytes())).expect("password");
    assert_eq!(read_message(&mut good), (b'R', vec![0, 0, 0, 0]), "AuthenticationOk");

    // Oversized startup packets and cancel requests are dropped without a word.
    for packet in [[0, 1, 0, 1, 0, 3, 0, 0], [0, 0, 0, 16, 4, 210, 22, 46]] {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
        stream.write_all(&packet).expect("packet");
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        assert!(answer.is_empty(), "{answer:?}");
    }
    serves_queries(&client, "still_serving").await;
}

/// Paths removed on drop: the socket directories and victims the crafted metadata points at.
#[cfg(unix)]
struct Cleanup(Vec<PathBuf>);

#[cfg(unix)]
impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
                let _ = fs::remove_dir_all(path);
            } else {
                let _ = fs::remove_file(path);
            }
        }
    }
}

#[cfg(unix)]
const TOKEN: &str = "00112233445566778899aabbccddeeff";

/// A directory holding a socket, listening until the returned listener is dropped.
#[cfg(unix)]
fn socket_in(dir: &Path, port: u16) -> std::os::unix::net::UnixListener {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir(dir).expect("socket dir");
    std::os::unix::net::UnixListener::bind(dir.join(format!(".s.PGSQL.{port}"))).expect("socket")
}

/// While somebody holds the lock, no crafted `endpoint.meta` may be attached to, although
/// something really is listening where each of them points.
#[cfg(unix)]
#[test]
fn test_crafted_endpoint_meta_rejected() {
    use std::os::unix::fs::symlink;

    let pid = std::process::id();
    let tcp = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = tcp.local_addr().expect("addr").port();
    let genuine = PathBuf::from(format!("/tmp/bg-{pid}-a11ce0"));
    let elsewhere = PathBuf::from(format!("/tmp/bg-victim-{pid}"));
    let linked = PathBuf::from(format!("/tmp/bg-{pid}-b0b0b0"));
    let _cleanup = Cleanup(vec![genuine.clone(), elsewhere.clone(), linked.clone()]);
    let _genuine = socket_in(&genuine, port);
    let _elsewhere = socket_in(&elsewhere, port);
    symlink(&elsewhere, &linked).expect("symlink");

    let meta = |pid: u32, socket_dir: &str| {
        format!("pid={pid}\nport={port}\ntcp_token={TOKEN}\nsocket_dir={socket_dir}\n")
    };
    let good = meta(pid, genuine.to_str().expect("utf-8"));
    let locked = |name: &str| {
        let scratch = Scratch::new(name);
        fs::create_dir_all(scratch.db()).expect("dir");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(scratch.db().join("owner.lock"))
            .expect("lock file");
        lock.try_lock().expect("lock");
        (scratch, lock)
    };

    // The control: well-formed metadata, CRLF line ends included, is attached to.
    let (scratch, _lock) = locked("meta-control");
    fs::write(scratch.db().join("endpoint.meta"), good.replace('\n', "\r\n")).expect("meta");
    let attached = bloodgres::shared(scratch.db()).expect("attach");
    assert!(!attached.is_owner());
    assert_eq!(attached.port(), port);

    let traversal = format!("{}/../bg-victim-{pid}", genuine.display());
    let crafted = [
        ("traversal", meta(pid, "/tmp/../etc")),
        ("traversal-real", meta(pid, &traversal)),
        ("wrong-pid", meta(pid + 1, genuine.to_str().expect("utf-8"))),
        ("linked-dir", meta(pid, linked.to_str().expect("utf-8"))),
        ("url-injection", meta(pid, &format!("{}&user=x", genuine.display()))),
        ("no-socket-dir", format!("pid={pid}\nport={port}\ntcp_token={TOKEN}\n")),
        ("empty-socket-dir", meta(pid, "")),
        ("bad-token", good.replace(TOKEN, "x@example.com")),
        ("oversized", format!("{good}padding={}\n", "x".repeat(5000))),
        ("symlinked-meta", good.clone()),
        ("fifo-meta", good.clone()),
    ];
    let waiters: Vec<_> = crafted
        .into_iter()
        .map(|(name, text)| {
            let (scratch, lock) = locked(&format!("meta-{name}"));
            let path = scratch.db().join("endpoint.meta");
            match name {
                "symlinked-meta" => {
                    let target = scratch.0.join("target");
                    fs::write(&target, text).expect("target");
                    symlink(&target, &path).expect("symlink");
                }
                "fifo-meta" => {
                    assert!(Command::new("mkfifo").arg(&path).status().expect("mkfifo").success());
                }
                _ => fs::write(&path, text).expect("meta"),
            }
            thread::spawn(move || {
                let result = bloodgres::shared(scratch.db());
                drop(lock);
                match result {
                    Err(Error::Io(e)) => assert_eq!(e.kind(), ErrorKind::TimedOut, "{name}"),
                    other => panic!("{name}: expected a timeout, got {other:?}"),
                }
            })
        })
        .collect();
    for waiter in waiters {
        waiter.join().expect("crafted metadata was rejected");
    }
    assert!(genuine.join(format!(".s.PGSQL.{port}")).exists());
    assert!(elsewhere.join(format!(".s.PGSQL.{port}")).exists());
}

/// A new owner cleans up after the previous one. Crafted metadata must not turn that into
/// removing anything else.
#[cfg(unix)]
#[test]
fn test_crafted_endpoint_meta_deletes_nothing() {
    use std::os::unix::fs::symlink;

    let pid = std::process::id();
    let port = 1;
    let dead = PathBuf::from(format!("/tmp/bg-{pid}-dead01"));
    let victim = PathBuf::from(format!("/tmp/bg-keep-{pid}"));
    let linked = PathBuf::from(format!("/tmp/bg-{pid}-dead02"));
    let _cleanup = Cleanup(vec![dead.clone(), victim.clone(), linked.clone()]);
    // Dead sockets: the listeners are dropped at once.
    drop(socket_in(&dead, port));
    drop(socket_in(&victim, port));
    symlink(&victim, &linked).expect("symlink");

    let meta = |pid: u32, socket_dir: &str| {
        format!("pid={pid}\nport={port}\nsocket_dir={socket_dir}\n")
    };
    let cases = [
        meta(pid, "/tmp/../etc"),
        meta(pid, &format!("{}/../bg-keep-{pid}", dead.display())),
        meta(pid, victim.to_str().expect("utf-8")),
        meta(pid, linked.to_str().expect("utf-8")),
        meta(pid + 1, dead.to_str().expect("utf-8")),
        format!("{}padding={}\n", meta(pid, dead.to_str().expect("utf-8")), "x".repeat(5000)),
    ];
    for (case, text) in cases.iter().enumerate() {
        let scratch = Scratch::new(&format!("delete-{case}"));
        fs::create_dir_all(scratch.db()).expect("dir");
        fs::write(scratch.db().join("endpoint.meta"), text).expect("meta");
        assert!(bloodgres::shared(scratch.db()).expect("own").is_owner());
        assert!(dead.join(".s.PGSQL.1").exists(), "case {case}");
        assert!(victim.join(".s.PGSQL.1").exists(), "case {case}");
    }

    // A symlinked `endpoint.meta` is replaced, not followed.
    let scratch = Scratch::new("delete-symlinked");
    fs::create_dir_all(scratch.db()).expect("dir");
    let target = scratch.0.join("target");
    let text = meta(pid, dead.to_str().expect("utf-8"));
    fs::write(&target, &text).expect("target");
    symlink(&target, scratch.db().join("endpoint.meta")).expect("symlink");
    let owner = bloodgres::shared(scratch.db()).expect("own");
    assert!(owner.is_owner());
    assert_eq!(fs::read_to_string(&target).expect("target"), text);
    assert!(dead.join(".s.PGSQL.1").exists());
    assert!(!fs::symlink_metadata(scratch.db().join("endpoint.meta")).expect("meta").is_symlink());
}

#[cfg(unix)]
#[test]
fn test_symlinked_lock_and_database_directory_rejected() {
    use std::os::unix::fs::symlink;

    let invalid = |result: Result<bool, Error>| match result {
        Err(Error::Io(e)) => assert_eq!(e.kind(), ErrorKind::InvalidInput, "{e}"),
        other => panic!("expected a refusal, got {other:?}"),
    };
    let join = |dir: &Path| bloodgres::shared(dir).map(|handle| handle.is_owner());

    let scratch = Scratch::new("symlinks");
    let target = scratch.0.join("target");
    fs::write(&target, b"keep").expect("target");
    let dir = scratch.db();
    fs::create_dir(&dir).expect("dir");
    for link_to in [target.clone(), scratch.0.join("missing")] {
        let _ = fs::remove_file(dir.join("owner.lock"));
        symlink(&link_to, dir.join("owner.lock")).expect("symlink");
        invalid(join(&dir));
    }
    assert_eq!(fs::read(&target).expect("target"), b"keep");
    assert!(!scratch.0.join("missing").exists(), "created through a dangling link");

    let real = scratch.0.join("real");
    fs::create_dir(&real).expect("dir");
    let link = scratch.0.join("link");
    symlink(&real, &link).expect("symlink");
    // A trailing slash would otherwise resolve the link before the check.
    for path in [link.clone(), link.join(""), link.join(".")] {
        invalid(join(&path));
        invalid(Server::open(&path).map(|_| false));
    }
    assert_eq!(fs::read_dir(&real).expect("read").count(), 0, "written through the link");

    // Symlinks above the database directory are fine.
    assert!(join(&link.join("db")).expect("symlinked parent"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shared_close_handoff_preserves_new_owner_endpoint_meta() {
    let scratch = Scratch::new("close-handoff");
    let dir = scratch.db();

    let first = bloodgres::shared(&dir).expect("first owner");
    assert!(first.is_owner());
    let client = connect(&first.url("app")).await;
    client
        .batch_execute(
            "CREATE TABLE handoff_items (id BIGSERIAL PRIMARY KEY, round INT NOT NULL);
             INSERT INTO handoff_items (round) VALUES (0);",
        )
        .await
        .expect("seed table");
    drop(client);

    // Repeat close -> immediate concurrent takeover several times to verify `SharedHandle::close`
    // never unlinks `endpoint.meta` after releasing `owner.lock`.
    let mut current = first;
    for round in 1..=8 {
        let dir_next = dir.clone();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let waiter_barrier = std::sync::Arc::clone(&barrier);
        let waiter = thread::spawn(move || {
            waiter_barrier.wait();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match bloodgres::shared(&dir_next) {
                    Ok(handle) if handle.is_owner() => return handle,
                    Ok(client_handle) => {
                        // Attached right before the outgoing owner removed `endpoint.meta`; retry.
                        drop(client_handle);
                    }
                    Err(e) => panic!("round {round}: shared() failed during close handoff: {e}"),
                }
                assert!(Instant::now() < deadline, "round {round}: timed out waiting for takeover");
                thread::yield_now();
            }
        });
        barrier.wait();
        current.close().expect("graceful close");

        let next = waiter.join().expect("waiter join");
        assert!(next.is_owner(), "round {round}: waiter must become owner");

        let meta_path = dir.join("endpoint.meta");
        assert!(
            meta_path.is_file(),
            "round {round}: endpoint.meta must remain intact after previous owner close"
        );
        let meta = fs::read_to_string(&meta_path).expect("read endpoint.meta");
        assert!(
            meta.contains(&format!("port={}\n", next.port())),
            "round {round}: endpoint.meta must publish new owner's port: {meta}"
        );

        let attached = bloodgres::shared(&dir).expect("attach to new owner");
        assert!(!attached.is_owner());
        assert_eq!(attached.port(), next.port());

        let c = connect(&attached.url("app")).await;
        c.execute("INSERT INTO handoff_items (round) VALUES ($1)", &[&round])
            .await
            .expect("write via attached client");
        let count: i64 = c
            .query_one("SELECT count(*) FROM handoff_items", &[])
            .await
            .expect("count rows")
            .get(0);
        assert_eq!(count, i64::from(round) + 1);
        drop(c);
        drop(attached);

        current = next;
    }

    current.close().expect("final close");
    assert!(!dir.join("endpoint.meta").exists());
}
