//! Phase 7 integration tests:
//! - PostgreSQL `CancelRequest` over both Unix domain sockets and loopback TCP (`tokio-postgres`)
//! - Wall-clock `statement_timeout` (`57014`) on CPU loops and lock waits
//! - Wall-clock `lock_timeout` (`55P03`) on contended row locks
//! - `Engine::dump_image` / `Engine::from_image` / `Engine::restore_image_to_dir[_force]`
//! - End-to-end pure-`std` `bloodgres` CLI (`serve`, `snapshot`, `verify`, `restore`)

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bloodgres::{Engine, Error, Server};
use tokio_postgres::{Client, NoTls};

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "bloodgres-p7-{name}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create scratch dir");
        Self(root)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

fn sqlstate(err: &tokio_postgres::Error) -> &str {
    err.code()
        .map(|c| c.code())
        .unwrap_or("<missing SQLSTATE>")
}

/// Slow CPU-bound query with tiny memory footprint that materializes zero join rows
/// (4M nested-loop pairs, ~8M exec steps < MAX_EXEC_STEPS=20M, ~32 KB RAM, >2s pure CPU
/// without ever triggering 54000 join/step caps).
const SLOW_CPU_QUERY: &str =
    "SELECT count(*) FROM generate_series(1, 2000) a, generate_series(1, 2000) b \
     WHERE md5(a.a::text || b.b::text) = ''";

/// Slow recursive CTE query for statement_timeout testing (stays strictly below
/// MAX_RECURSIVE_ROWS=100000 so fast CPUs never hit 54000 before statement_timeout fires).
const SLOW_RECURSIVE_QUERY: &str =
    "WITH RECURSIVE r(n) AS ( \
       SELECT 1::bigint \
       UNION ALL \
       SELECT n + 1 FROM r WHERE n < 80000 AND md5(repeat(n::text, 200)) <> '' \
     ) SELECT count(*) FROM r";

async fn assert_cancel_works_over(url: &str, label: &str) {
    // 1. Cancel an active CPU-bound recursive CTE / cross-join query.
    let client = connect(url).await;
    let cancel_token = client.cancel_token();

    let cancel_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_done_bg = std::sync::Arc::clone(&cancel_done);
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        for _ in 0..40 {
            if cancel_done_bg.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            cancel_token
                .cancel_query(NoTls)
                .await
                .expect("cancel_query transport succeeds");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });

    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        client.query_one(SLOW_CPU_QUERY, &[]),
    )
    .await
    .unwrap_or_else(|_| panic!("{label}: CPU query was not canceled in time"))
    .expect_err("CPU query must fail with 57014 when canceled");
    cancel_done.store(true, std::sync::atomic::Ordering::Release);
    cancel_task.await.expect("cancel task joined");
    assert_eq!(sqlstate(&err), "57014", "{label}: expected 57014, got {err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{label}: cancel took {:?}",
        started.elapsed()
    );

    // Session stays completely healthy after cancellation.
    let ok: i64 = client
        .query_one("SELECT 42", &[])
        .await
        .expect("session healthy after cancel")
        .get(0);
    assert_eq!(ok, 42);

    // 2. Cancel a lock-waiting statement parked in `FEED_WOULD_BLOCK`.
    let holder = connect(url).await;
    let table = format!("cancel_lock_{label}");
    holder
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table}; \
             CREATE TABLE {table} (id INT PRIMARY KEY, v INT); \
             INSERT INTO {table} VALUES (1, 0);"
        ))
        .await
        .expect("create table");
    holder
        .batch_execute(&format!("BEGIN; SELECT v FROM {table} WHERE id = 1 FOR UPDATE;"))
        .await
        .expect("holder locks row");

    let waiter = connect(url).await;
    let waiter_cancel = waiter.cancel_token();
    let cancel_lock_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        waiter_cancel
            .cancel_query(NoTls)
            .await
            .expect("cancel lock-waiting query succeeds");
    });

    let t_lock = Instant::now();
    let lock_err = tokio::time::timeout(
        Duration::from_secs(5),
        waiter.execute(&format!("UPDATE {table} SET v = 9 WHERE id = 1"), &[]),
    )
    .await
    .unwrap_or_else(|_| panic!("{label}: lock-wait query was not canceled in time"))
    .expect_err("lock-waiting query must fail with 57014 when canceled");
    cancel_lock_task.await.expect("cancel lock task joined");
    assert_eq!(
        sqlstate(&lock_err),
        "57014",
        "{label}: expected 57014 on canceled lock wait, got {lock_err:?}"
    );
    assert!(
        t_lock.elapsed() < Duration::from_secs(2),
        "{label}: lock-wait cancel took {:?}",
        t_lock.elapsed()
    );

    holder.batch_execute("ROLLBACK").await.expect("holder rollback");
    let after: i32 = waiter
        .query_one(&format!("SELECT v FROM {table} WHERE id = 1"), &[])
        .await
        .expect("waiter healthy after lock-wait cancel")
        .get(0);
    assert_eq!(after, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_cancel_query_over_uds_and_tcp() {
    let srv = Server::in_memory().expect("start bloodgres");

    // Unix domain socket (on Unix; falls back to TCP on Windows).
    assert_cancel_works_over(&srv.url("app"), "uds").await;

    // Loopback TCP (CancelRequest arrives unauthenticated and authenticates via secret_key).
    assert_cancel_works_over(&srv.tcp_url("app"), "tcp").await;

    // A forged CancelRequest with wrong secret_key must be closed silently and not disturb queries.
    let holder = connect(&srv.tcp_url("app")).await;
    holder
        .batch_execute("CREATE TABLE forged_cancel (id INT PRIMARY KEY, v INT); INSERT INTO forged_cancel VALUES (1, 1);")
        .await
        .expect("setup");
    holder
        .batch_execute("BEGIN; SELECT v FROM forged_cancel WHERE id = 1 FOR UPDATE;")
        .await
        .expect("lock");

    let waiter = connect(&srv.tcp_url("app")).await;
    let waiter_task = tokio::spawn(async move {
        let res = waiter
            .execute("UPDATE forged_cancel SET v = 7 WHERE id = 1", &[])
            .await;
        (waiter, res)
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Send a 16-byte CancelRequest with bogus (pid, secret_key) over TCP without password.
    let mut raw = TcpStream::connect(("127.0.0.1", srv.port())).expect("raw tcp connect");
    raw.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let mut cancel_pkt = Vec::with_capacity(16);
    cancel_pkt.extend_from_slice(&16u32.to_be_bytes());
    cancel_pkt.extend_from_slice(&80_877_102u32.to_be_bytes());
    cancel_pkt.extend_from_slice(&1i32.to_be_bytes());
    cancel_pkt.extend_from_slice(&0x1234_5678i32.to_be_bytes());
    raw.write_all(&cancel_pkt).expect("send bogus cancel");
    let mut reply = Vec::new();
    raw.read_to_end(&mut reply).expect("cancel closes silently");
    assert!(reply.is_empty(), "CancelRequest must produce no response bytes");

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !waiter_task.is_finished(),
        "forged CancelRequest with wrong secret must not cancel waiter"
    );

    holder.batch_execute("COMMIT").await.expect("holder commit");
    let (waiter, res) = tokio::time::timeout(Duration::from_secs(5), waiter_task)
        .await
        .expect("waiter completes")
        .expect("waiter joined");
    assert_eq!(res.expect("waiter update succeeds"), 1);
    let val: i32 = waiter
        .query_one("SELECT v FROM forged_cancel WHERE id = 1", &[])
        .await
        .expect("read")
        .get(0);
    assert_eq!(val, 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_statement_timeout_cpu_and_lock_wait() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let client = connect(&url).await;

    // Reject negative/invalid duration values with 22023.
    let bad = client
        .batch_execute("SET statement_timeout = '-5ms'")
        .await
        .expect_err("negative timeout rejected");
    assert_eq!(sqlstate(&bad), "22023");

    client
        .batch_execute("SET statement_timeout = '50ms'")
        .await
        .expect("set statement_timeout");
    let shown: String = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .expect("show statement_timeout")
        .get(0);
    assert_eq!(shown, "50ms");

    // 1. Recursive CTE exceeds statement_timeout -> 57014.
    let t0 = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        client.query_one(SLOW_RECURSIVE_QUERY, &[]),
    )
    .await
    .expect("statement_timeout must fire on recursive CTE")
    .expect_err("must fail with 57014");
    assert_eq!(sqlstate(&err), "57014", "expected 57014, got {err:?}");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "statement_timeout took {:?}",
        t0.elapsed()
    );

    // 2. Lock wait exceeds statement_timeout -> 57014.
    let holder = connect(&url).await;
    holder
        .batch_execute(
            "CREATE TABLE st_lock (id INT PRIMARY KEY, v INT); INSERT INTO st_lock VALUES (1, 10);",
        )
        .await
        .expect("setup");
    holder
        .batch_execute("BEGIN; SELECT v FROM st_lock WHERE id = 1 FOR UPDATE;")
        .await
        .expect("holder lock");

    let t1 = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        client.execute("UPDATE st_lock SET v = 20 WHERE id = 1", &[]),
    )
    .await
    .expect("statement_timeout must fire during lock wait")
    .expect_err("lock wait must fail with 57014");
    assert_eq!(sqlstate(&err), "57014", "expected 57014, got {err:?}");
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "lock-wait statement_timeout took {:?}",
        t1.elapsed()
    );

    // 3. Inside an explicit transaction, timeout aborts txn (25P02 until ROLLBACK) and SET LOCAL reverts.
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .expect("reset session statement_timeout");
    client
        .batch_execute("BEGIN; SET LOCAL statement_timeout = '40ms';")
        .await
        .expect("begin + set local");
    let txn_err = client
        .execute("UPDATE st_lock SET v = 30 WHERE id = 1", &[])
        .await
        .expect_err("timeout in txn");
    assert_eq!(sqlstate(&txn_err), "57014");
    let aborted = client
        .query_one("SELECT 1", &[])
        .await
        .expect_err("25P02 after timeout in txn");
    assert_eq!(sqlstate(&aborted), "25P02");
    client.batch_execute("ROLLBACK").await.expect("rollback");
    let reset: String = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .expect("show after rollback")
        .get(0);
    assert_eq!(reset, "0");

    holder.batch_execute("ROLLBACK").await.expect("holder rollback");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_lock_timeout_on_contended_row_lock() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let holder = connect(&url).await;
    let waiter = connect(&url).await;

    holder
        .batch_execute(
            "CREATE TABLE items (id INT PRIMARY KEY, qty INT NOT NULL); \
             INSERT INTO items VALUES (1, 100);",
        )
        .await
        .expect("schema");
    holder
        .batch_execute("BEGIN; SELECT qty FROM items WHERE id = 1 FOR UPDATE;")
        .await
        .expect("holder acquires FOR UPDATE");

    waiter
        .batch_execute("SET lock_timeout = '40ms'")
        .await
        .expect("set lock_timeout");
    let shown: String = waiter
        .query_one("SHOW lock_timeout", &[])
        .await
        .expect("show lock_timeout")
        .get(0);
    assert_eq!(shown, "40ms");

    let t0 = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        waiter.execute("UPDATE items SET qty = 90 WHERE id = 1", &[]),
    )
    .await
    .expect("lock_timeout must fire promptly")
    .expect_err("contended update must fail with 55P03");
    assert_eq!(sqlstate(&err), "55P03", "expected 55P03, got {err:?}");
    assert!(
        t0.elapsed() >= Duration::from_millis(30) && t0.elapsed() < Duration::from_secs(2),
        "lock_timeout fired in {:?}",
        t0.elapsed()
    );

    // When both are set, whichever expires first wins with its proper SQLSTATE.
    waiter
        .batch_execute("SET statement_timeout = '500ms'; SET lock_timeout = '40ms';")
        .await
        .expect("set both (lock shorter)");
    let err = waiter
        .query_one("SELECT qty FROM items WHERE id = 1 FOR UPDATE", &[])
        .await
        .expect_err("lock_timeout wins");
    assert_eq!(sqlstate(&err), "55P03");

    waiter
        .batch_execute("SET statement_timeout = '40ms'; SET lock_timeout = '500ms';")
        .await
        .expect("set both (statement shorter)");
    let err = waiter
        .query_one("SELECT qty FROM items WHERE id = 1 FOR UPDATE", &[])
        .await
        .expect_err("statement_timeout wins");
    assert_eq!(sqlstate(&err), "57014");

    holder.batch_execute("COMMIT").await.expect("holder commit");
    waiter
        .batch_execute("SET statement_timeout = 0; SET lock_timeout = 0;")
        .await
        .expect("clear timeouts");
    waiter
        .execute("UPDATE items SET qty = 80 WHERE id = 1", &[])
        .await
        .expect("update succeeds once lock released");
    let qty: i32 = waiter
        .query_one("SELECT qty FROM items WHERE id = 1", &[])
        .await
        .expect("read")
        .get(0);
    assert_eq!(qty, 80);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_engine_dump_load_and_restore_image_to_dir() {
    let scratch = Scratch::new("image-api");
    let srv = Server::in_memory().expect("in-memory server");
    let c1 = connect(&srv.url("app")).await;
    let c2 = connect(&srv.url("app")).await;

    c1.batch_execute(
        "CREATE EXTENSION IF NOT EXISTS vector; \
         CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL, emb vector(3)); \
         CREATE INDEX notes_emb_hnsw ON notes USING hnsw (emb vector_cosine_ops); \
         INSERT INTO notes (body, emb) VALUES ('alpha', '[1,0,0]'), ('beta', '[0,1,0]');",
    )
    .await
    .expect("seed committed rows");

    // Leave an uncommitted transaction open while dumping the image: it must NOT leak!
    c2.batch_execute("BEGIN; INSERT INTO notes (body, emb) VALUES ('uncommitted', '[0,0,1]');")
        .await
        .expect("uncommitted insert");

    let image = srv.engine().dump_image().expect("dump_image");
    assert!(image.starts_with(b"BGDB0001"), "expected BGDB0001 header");

    // 1. Load directly into a fresh in-memory Engine and verify committed state + HNSW.
    let loaded = Engine::from_image(&image).expect("from_image");
    let loaded_srv = Server::from_engine(loaded).expect("server from loaded image");
    let lc = connect(&loaded_srv.url("app")).await;
    let rows = lc
        .query("SELECT body FROM notes ORDER BY id", &[])
        .await
        .expect("query loaded");
    let bodies: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(bodies, vec!["alpha", "beta"]);
    let nearest: String = lc
        .query_one(
            "SELECT body FROM notes ORDER BY (emb <=> '[0.95,0.05,0]'::vector) ASC LIMIT 1",
            &[],
        )
        .await
        .expect("hnsw on loaded image")
        .get(0);
    assert_eq!(nearest, "alpha");
    drop(loaded_srv);

    // 2. Restore image to a fresh directory and reopen via Server::open.
    let restore_dir = scratch.path("restored");
    Engine::restore_image_to_dir(&image, &restore_dir).expect("restore_image_to_dir");
    assert!(restore_dir.join("db.bg").is_file());
    assert!(!restore_dir.join("wal.bg").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(restore_dir.join("db.bg"))
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Mutate restored directory so it has a newer row + WAL file.
    {
        let reopened = Server::open(&restore_dir).expect("reopen restored dir");
        let rc = connect(&reopened.url("app")).await;
        rc.execute(
            "INSERT INTO notes (body, emb) VALUES ('after-restore', '[0,0,1]')",
            &[],
        )
        .await
        .expect("insert post-restore");
        let count: i64 = rc
            .query_one("SELECT count(*) FROM notes", &[])
            .await
            .expect("count")
            .get(0);
        assert_eq!(count, 3);
    }

    // 3. Non-force restore refuses to clobber non-empty directory.
    let refuse = Engine::restore_image_to_dir(&image, &restore_dir);
    assert!(
        matches!(refuse, Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists),
        "expected AlreadyExists refusing overwrite, got {refuse:?}"
    );

    // 4. Force restore replaces db.bg and removes stale wal.bg cleanly.
    Engine::restore_image_to_dir_force(&image, &restore_dir).expect("restore force");
    assert!(!restore_dir.join("wal.bg").exists(), "stale wal.bg must be removed");
    {
        let reopened2 = Server::open(&restore_dir).expect("reopen after force restore");
        let rc2 = connect(&reopened2.url("app")).await;
        let rows = rc2
            .query("SELECT body FROM notes ORDER BY id", &[])
            .await
            .expect("query after force restore");
        let bodies: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        assert_eq!(bodies, vec!["alpha", "beta"]);
    }

    // 5. Corrupted images are rejected before touching disk.
    let bad_dir = scratch.path("must-not-exist");
    assert!(Engine::from_image(&[]).is_err());
    assert!(Engine::from_image(&image[..image.len() / 2]).is_err());
    let mut flipped = image.clone();
    let mid = flipped.len() / 2;
    flipped[mid] ^= 0x01;
    assert!(Engine::from_image(&flipped).is_err());
    assert!(Engine::restore_image_to_dir(&flipped, &bad_dir).is_err());
    assert!(!bad_dir.exists(), "corrupt image must not create destination dir");

    // 6. Symlinked destination directory is rejected.
    #[cfg(unix)]
    {
        let real_target = scratch.path("real-target");
        fs::create_dir(&real_target).expect("real target");
        let link_target = scratch.path("link-target");
        std::os::unix::fs::symlink(&real_target, &link_target).expect("symlink");
        let err = Engine::restore_image_to_dir(&image, &link_target);
        assert!(
            matches!(err, Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidInput),
            "expected symlink refusal, got {err:?}"
        );
        assert_eq!(fs::read_dir(&real_target).expect("read").count(), 0);
    }

    c2.batch_execute("ROLLBACK").await.expect("cleanup c2");
}

fn parse_env_file(path: &Path) -> HashMap<String, String> {
    let text = fs::read_to_string(path).expect("read ready file");
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_bloodgres_cli_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let scratch = Scratch::new("cli-e2e");
    let data_dir = scratch.path("data");
    let ready_file = scratch.path("ready.env");
    let snap_file = scratch.path("backup.bg");
    let corrupt_file = scratch.path("corrupt.bg");
    let restored_dir = scratch.path("restored");

    // 1. `bloodgres serve --dir <dir> --db app --db analytics --ready-file <ready>`
    let mut child = KillOnDrop(
        Command::new(bin)
            .args(["serve", "--dir"])
            .arg(&data_dir)
            .args(["--db", "app", "--db", "analytics", "--ready-file"])
            .arg(&ready_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bloodgres serve"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready_file.is_file() {
        if let Some(status) = child.0.try_wait().expect("try_wait") {
            let mut stderr = String::new();
            if let Some(mut s) = child.0.stderr.take() {
                let _ = s.read_to_string(&mut stderr);
            }
            panic!("bloodgres serve exited early ({status}): {stderr}");
        }
        assert!(Instant::now() < deadline, "timed out waiting for ready file");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&ready_file).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "ready file must be mode 0600");
    }

    let env_map = parse_env_file(&ready_file);
    let uds_url = env_map.get("UDS_URL").expect("UDS_URL");
    let tcp_url = env_map.get("TCP_URL").expect("TCP_URL");
    assert_eq!(env_map.get("DATABASE_URL"), Some(uds_url));
    assert!(env_map.get("PORT").and_then(|p| p.parse::<u16>().ok()).is_some());

    // Connect to both pre-created databases (`app` over UDS, `analytics` over TCP).
    let app_client = connect(uds_url).await;
    app_client
        .batch_execute(
            "CREATE TABLE ledger (id BIGSERIAL PRIMARY KEY, label TEXT NOT NULL, amount INT NOT NULL); \
             INSERT INTO ledger (label, amount) VALUES ('deposit', 100), ('bonus', 25);",
        )
        .await
        .expect("write to app db");

    let analytics_tcp_url = tcp_url.replacen("/app?", "/analytics?", 1);
    let analytics_client = connect(&analytics_tcp_url).await;
    analytics_client
        .batch_execute("CREATE TABLE events (id BIGSERIAL PRIMARY KEY, kind TEXT); INSERT INTO events (kind) VALUES ('boot');")
        .await
        .expect("write to analytics db");
    drop(app_client);
    drop(analytics_client);

    // While `bloodgres serve --dir` is running, `bloodgres snapshot` must refuse to race the live server.
    let busy_snap = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&data_dir)
        .arg("--out")
        .arg(&snap_file)
        .output()
        .expect("run bloodgres snapshot while server is active");
    assert!(
        !busy_snap.status.success(),
        "snapshot must refuse locked active data dir"
    );
    assert!(!snap_file.exists());

    // Send SIGTERM on Unix and confirm clean exit 0 + checkpointed db.bg.
    #[cfg(unix)]
    {
        let pid = child.0.id().to_string();
        let kill_status = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("send SIGTERM");
        assert!(kill_status.success(), "kill -TERM failed");

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            if let Some(status) = child.0.try_wait().expect("wait after SIGTERM") {
                break status;
            }
            assert!(Instant::now() < wait_deadline, "bloodgres serve did not exit on SIGTERM");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(exit.success(), "bloodgres serve should exit 0 on SIGTERM, got {exit}");
        assert!(
            !ready_file.exists(),
            "--ready-file must be removed on graceful shutdown"
        );
    }
    #[cfg(not(unix))]
    {
        let _ = child.0.kill();
        let _ = child.0.wait();
    }
    drop(child);

    assert!(data_dir.join("db.bg").is_file(), "db.bg should exist after graceful shutdown");

    // 2. `bloodgres snapshot --dir <data_dir> --out <snap_file>`
    let snap_out = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&data_dir)
        .arg("--out")
        .arg(&snap_file)
        .output()
        .expect("run bloodgres snapshot");
    assert!(
        snap_out.status.success(),
        "snapshot failed: {}",
        String::from_utf8_lossy(&snap_out.stderr)
    );
    assert!(snap_file.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&snap_file).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "snapshot file must be mode 0600");
    }

    // 3. `bloodgres verify <snap_file>` (valid -> 0; corrupted -> non-zero)
    let verify_ok = Command::new(bin)
        .arg("verify")
        .arg(&snap_file)
        .output()
        .expect("run bloodgres verify");
    assert!(
        verify_ok.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify_ok.stderr)
    );

    let mut corrupt_bytes = fs::read(&snap_file).expect("read snapshot");
    let flip_idx = corrupt_bytes.len() - 1;
    corrupt_bytes[flip_idx] ^= 0xFF;
    fs::write(&corrupt_file, &corrupt_bytes).expect("write corrupt snapshot");
    let verify_bad = Command::new(bin)
        .arg("verify")
        .arg(&corrupt_file)
        .output()
        .expect("run bloodgres verify on corrupt file");
    assert!(!verify_bad.status.success(), "verify must reject corrupt snapshot");

    // 4. `bloodgres restore --in <snap_file> --dir <restored_dir>` (+ refuse without --force, succeed with --force)
    let restore_ok = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&snap_file)
        .arg("--dir")
        .arg(&restored_dir)
        .output()
        .expect("run bloodgres restore");
    assert!(
        restore_ok.status.success(),
        "restore failed: {}",
        String::from_utf8_lossy(&restore_ok.stderr)
    );

    let restore_clobber = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&snap_file)
        .arg("--dir")
        .arg(&restored_dir)
        .output()
        .expect("run bloodgres restore without --force");
    assert!(
        !restore_clobber.status.success(),
        "restore without --force must refuse non-empty dir"
    );

    let restore_force = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&snap_file)
        .arg("--dir")
        .arg(&restored_dir)
        .arg("--force")
        .output()
        .expect("run bloodgres restore --force");
    assert!(
        restore_force.status.success(),
        "restore --force failed: {}",
        String::from_utf8_lossy(&restore_force.stderr)
    );

    // 5. Open restored directory and confirm rows from BOTH databases survived!
    let restored_srv = Server::open(&restored_dir).expect("open restored dir");
    let rc_app = connect(&restored_srv.url("app")).await;
    let sum: i64 = rc_app
        .query_one("SELECT sum(amount) FROM ledger", &[])
        .await
        .expect("sum ledger")
        .get(0);
    assert_eq!(sum, 125);

    let rc_analytics = connect(&restored_srv.url("analytics")).await;
    let kind: String = rc_analytics
        .query_one("SELECT kind FROM events", &[])
        .await
        .expect("read analytics event")
        .get(0);
    assert_eq!(kind, "boot");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_restore_force_preserves_existing_db_on_prevalidation_error() {
    let scratch = Scratch::new("h2-restore-safety");
    let src_dir = scratch.path("src");
    let victim_dir = scratch.path("victim");
    fs::create_dir_all(&victim_dir).expect("victim dir");

    // Build an alternate valid image to attempt restoring over `victim_dir`.
    let other_srv = Server::in_memory().expect("other srv");
    let oc = connect(&other_srv.url("app")).await;
    oc.batch_execute("CREATE TABLE other (id INT PRIMARY KEY); INSERT INTO other VALUES (99);")
        .await
        .expect("seed other");
    let other_image = other_srv.engine().dump_image().expect("dump other");
    drop(other_srv);

    // Create a DB with row 1 checkpointed into `db.bg` and row 2 ONLY in `wal.bg` (simulated
    // crash state copied while the server is still alive so Drop doesn't checkpoint row 2).
    {
        let srv = Server::open(&src_dir).expect("open src");
        let c = connect(&srv.url("app")).await;
        c.batch_execute(
            "CREATE TABLE ledger (id INT PRIMARY KEY, label TEXT NOT NULL); \
             INSERT INTO ledger VALUES (1, 'checkpointed');",
        )
        .await
        .expect("row 1");
        srv.checkpoint().expect("checkpoint row 1");
        c.execute("INSERT INTO ledger VALUES (2, 'wal-only')", &[])
            .await
            .expect("row 2 in wal");
        fs::copy(src_dir.join("db.bg"), victim_dir.join("db.bg")).expect("copy db.bg");
        fs::copy(src_dir.join("wal.bg"), victim_dir.join("wal.bg")).expect("copy wal.bg");
    }

    let original_wal = fs::read(victim_dir.join("wal.bg")).expect("read original wal");

    // Obstructing `db.bg.tmp` or `wal.bg.tmp` as a directory must fail during pre-validation
    // WITHOUT deleting or modifying `wal.bg` or `db.bg`.
    for blocker in ["db.bg.tmp", "wal.bg.tmp"] {
        let blocker_path = victim_dir.join(blocker);
        fs::create_dir(&blocker_path).expect("create obstructing dir");
        let err = Engine::restore_image_to_dir_force(&other_image, &victim_dir)
            .expect_err("obstructing dir must abort restore --force");
        assert!(
            matches!(err, Error::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidInput),
            "{blocker}: expected InvalidInput, got {err:?}"
        );
        assert_eq!(
            fs::read(victim_dir.join("wal.bg")).expect("wal.bg must remain intact"),
            original_wal,
            "{blocker}: wal.bg was damaged or deleted before db.bg swap"
        );
        fs::remove_dir(&blocker_path).expect("remove obstructing dir");
    }

    // Reopening `victim_dir` must recover BOTH row 1 (db.bg) and row 2 (wal.bg).
    let reopened = Server::open(&victim_dir).expect("reopen intact victim");
    let rc = connect(&reopened.url("app")).await;
    let rows = rc
        .query("SELECT label FROM ledger ORDER BY id", &[])
        .await
        .expect("query victim");
    let labels: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(labels, vec!["checkpointed", "wal-only"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_restore_and_snapshot_owner_lock_discipline() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let scratch = Scratch::new("h3-lock-race");

    let srv = Server::in_memory().expect("in-memory srv");
    let c = connect(&srv.url("app")).await;
    c.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1);")
        .await
        .expect("seed");
    let image = srv.engine().dump_image().expect("dump");
    drop(srv);

    // 1. Live `bloodgres::shared` owner blocks BOTH non-force and force restore with WouldBlock.
    let shared_dir = scratch.path("shared-live");
    let owner = bloodgres::shared(&shared_dir).expect("own shared dir");
    for force in [false, true] {
        let res = if force {
            Engine::restore_image_to_dir_force(&image, &shared_dir)
        } else {
            Engine::restore_image_to_dir(&image, &shared_dir)
        };
        assert!(
            matches!(res, Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock),
            "force={force}: expected WouldBlock on locked shared dir, got {res:?}"
        );
    }
    owner.close().expect("close owner");

    // 2. Non-force restore locks `owner.lock` BEFORE checking emptiness and ignores `owner.lock`.
    let empty_with_lock = scratch.path("empty-with-lock");
    fs::create_dir_all(&empty_with_lock).expect("create dir");
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(empty_with_lock.join("owner.lock"))
        .expect("open owner.lock");
    lock_file.try_lock().expect("lock owner.lock");

    let blocked = Engine::restore_image_to_dir(&image, &empty_with_lock);
    assert!(
        matches!(blocked, Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock),
        "non-force restore must check owner.lock before emptiness, got {blocked:?}"
    );
    lock_file.unlock().expect("unlock");
    drop(lock_file);

    // Once unlocked, `owner.lock` alone must NOT cause non-force restore to treat dir as non-empty.
    Engine::restore_image_to_dir(&image, &empty_with_lock)
        .expect("non-force restore ignores owner.lock");
    assert!(empty_with_lock.join("db.bg").is_file());

    // 3. `bloodgres snapshot` respects `owner.lock` on a DB dir.
    let snap_out = scratch.path("snap.bg");
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(empty_with_lock.join("owner.lock"))
        .expect("reopen owner.lock");
    lock_file.try_lock().expect("hold owner.lock");

    let busy = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&empty_with_lock)
        .arg("--out")
        .arg(&snap_out)
        .output()
        .expect("run snapshot while locked");
    assert!(!busy.status.success(), "snapshot must refuse locked dir");
    assert!(!snap_out.exists(), "snapshot output must not be created when locked");

    lock_file.unlock().expect("release lock");
    drop(lock_file);

    let ok = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&empty_with_lock)
        .arg("--out")
        .arg(&snap_out)
        .output()
        .expect("run snapshot after unlock");
    assert!(
        ok.status.success(),
        "snapshot after unlock failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(snap_out.is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_fast_drop_and_sigterm_cancel_active_queries() {
    // 1. `Server::drop` cancels active CPU queries AND lock-waiting queries in milliseconds.
    let srv = Server::in_memory().expect("in-memory server");
    let url = srv.url("app");
    let cpu_client = connect(&url).await;
    let holder = connect(&url).await;
    let waiter = connect(&url).await;

    holder
        .batch_execute(
            "CREATE TABLE drop_lock (id INT PRIMARY KEY, v INT); \
             INSERT INTO drop_lock VALUES (1, 0); \
             BEGIN; SELECT v FROM drop_lock WHERE id = 1 FOR UPDATE;",
        )
        .await
        .expect("lock row");

    let cpu_task = tokio::spawn(async move { cpu_client.query_one(SLOW_CPU_QUERY, &[]).await });
    let lock_task = tokio::spawn(async move {
        waiter
            .execute("UPDATE drop_lock SET v = 1 WHERE id = 1", &[])
            .await
    });

    tokio::time::sleep(Duration::from_millis(40)).await;
    let drop_start = Instant::now();
    drop(srv);
    let drop_elapsed = drop_start.elapsed();
    assert!(
        drop_elapsed < Duration::from_secs(2),
        "Server::drop with active CPU & lock-wait queries took {drop_elapsed:?}"
    );
    assert!(cpu_task.await.expect("cpu task join").is_err());
    assert!(lock_task.await.expect("lock task join").is_err());
    drop(holder);

    // 2. `bloodgres serve` shuts down promptly on SIGTERM while a client runs SLOW_CPU_QUERY.
    #[cfg(unix)]
    {
        let bin = env!("CARGO_BIN_EXE_bloodgres");
        let scratch = Scratch::new("m3-sigterm");
        let data_dir = scratch.path("data");
        let ready_file = scratch.path("ready.env");

        let mut child = KillOnDrop(
            Command::new(bin)
                .args(["serve", "--dir"])
                .arg(&data_dir)
                .args(["--db", "app", "--ready-file"])
                .arg(&ready_file)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn serve"),
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready_file.is_file() {
            assert!(Instant::now() < deadline, "timed out waiting for ready file");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let env_map = parse_env_file(&ready_file);
        let uds_url = env_map.get("UDS_URL").expect("UDS_URL");

        let client = connect(uds_url).await;
        client
            .batch_execute("CREATE TABLE keep (id INT PRIMARY KEY); INSERT INTO keep VALUES (7);")
            .await
            .expect("commit row");

        let busy_query = tokio::spawn(async move { client.query_one(SLOW_CPU_QUERY, &[]).await });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let t0 = Instant::now();
        let pid = child.0.id().to_string();
        let kill_status = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("send SIGTERM");
        assert!(kill_status.success());

        let wait_deadline = Instant::now() + Duration::from_secs(3);
        let exit = loop {
            if let Some(status) = child.0.try_wait().expect("try_wait") {
                break status;
            }
            assert!(
                Instant::now() < wait_deadline,
                "bloodgres serve hung on SIGTERM while query was running"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        };
        assert!(exit.success(), "expected exit 0 on SIGTERM, got {exit}");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "SIGTERM shutdown took {:?}",
            t0.elapsed()
        );
        assert!(!ready_file.exists(), "--ready-file must be removed on SIGTERM");
        let _ = busy_query.await;
        drop(child);

        let reopened = Server::open(&data_dir).expect("reopen after SIGTERM");
        let rc = connect(&reopened.url("app")).await;
        let id: i32 = rc
            .query_one("SELECT id FROM keep", &[])
            .await
            .expect("committed row survived fast SIGTERM")
            .get(0);
        assert_eq!(id, 7);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_open_session_dump_image_and_cancel_resilience() {
    let srv = Server::in_memory().expect("in-memory srv");
    let client = connect(&srv.url("app")).await;
    client
        .batch_execute(
            "CREATE TABLE stress (id BIGSERIAL PRIMARY KEY, body TEXT); \
             INSERT INTO stress (body) VALUES ('a'), ('b'), ('c');",
        )
        .await
        .expect("seed");

    let e1 = srv.engine().clone();
    let e2 = srv.engine().clone();
    let e3 = srv.engine().clone();

    let t_dump = std::thread::spawn(move || {
        for _ in 0..25 {
            let img = e1.dump_image().expect("concurrent dump_image must succeed");
            assert!(img.starts_with(b"BGDB0001"));
        }
    });
    let t_open = std::thread::spawn(move || {
        for _ in 0..40 {
            let sess = e2.open_session().expect("concurrent open_session must succeed");
            drop(sess);
        }
    });
    let t_cancel = std::thread::spawn(move || {
        for i in 1..=40 {
            let matched = e3
                .cancel_query(999_000 + i, 123_456 + i)
                .expect("concurrent cancel_query must not fail with ABI error");
            assert!(!matched);
        }
    });

    for i in 0..25 {
        client
            .execute("INSERT INTO stress (body) VALUES ($1)", &[&format!("row-{i}")])
            .await
            .expect("concurrent client insert");
    }

    t_dump.join().expect("dump thread");
    t_open.join().expect("open thread");
    t_cancel.join().expect("cancel thread");
}

fn open_raw_tcp_session(port: u16, token: &str) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect raw tcp");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");

    let body = b"\0\x03\0\0user\0postgres\0database\0app\0\0";
    let mut startup = Vec::with_capacity(4 + body.len());
    startup.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    startup.extend_from_slice(body);
    stream.write_all(&startup).expect("send startup");

    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).expect("read auth header");
    let len = u32::from_be_bytes(hdr[1..].try_into().unwrap()) as usize;
    let mut auth = vec![0u8; len - 4];
    stream.read_exact(&mut auth).expect("read auth body");
    assert_eq!((hdr[0], auth), (b'R', vec![0, 0, 0, 3]));

    let pw_len = (token.len() + 1 + 4) as u32;
    let mut pw = Vec::with_capacity(1 + pw_len as usize);
    pw.push(b'p');
    pw.extend_from_slice(&pw_len.to_be_bytes());
    pw.extend_from_slice(token.as_bytes());
    pw.push(0);
    stream.write_all(&pw).expect("send password");

    loop {
        stream.read_exact(&mut hdr).expect("read backend header");
        let len = u32::from_be_bytes(hdr[1..].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; len - 4];
        stream.read_exact(&mut payload).expect("read backend payload");
        if hdr[0] == b'Z' {
            return stream;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_cancel_request_succeeds_at_max_512_sessions() {
    let srv = Server::in_memory().expect("in-memory srv");
    let tcp_url = srv.tcp_url("app");
    let token = tcp_url
        .strip_prefix("postgres://postgres:")
        .expect("token prefix")
        .split_once('@')
        .expect("token split")
        .0
        .to_owned();

    // Slot 1/512: a `tokio-postgres` client running SLOW_CPU_QUERY.
    let client0 = connect(&tcp_url).await;
    let cancel_token = client0.cancel_token();

    // Slots 2..=512/512: 511 live authenticated raw TCP sessions.
    let port = srv.port();
    let fillers = tokio::task::spawn_blocking(move || {
        let mut streams = Vec::with_capacity(511);
        for _ in 0..511 {
            streams.push(open_raw_tcp_session(port, &token));
        }
        streams
    })
    .await
    .expect("open 511 filler sessions");

    // Start a slow query on slot 1 so we can cancel it while all 512 slots are occupied.
    let query_task = tokio::spawn(async move {
        let res = client0.query_one(SLOW_CPU_QUERY, &[]).await;
        (client0, res)
    });
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Connection #513 must fail with SQLSTATE 53300 (`too_many_connections`).
    let overflow_err = tokio_postgres::connect(&tcp_url, NoTls)
        .await
        .err()
        .expect("513th TCP connection must be rejected");
    assert_eq!(
        sqlstate(&overflow_err),
        "53300",
        "expected 53300 when 512 sessions are full, got {overflow_err:?}"
    );

    // Out-of-band `CancelRequest` MUST still succeed through `CANCEL_HEADROOM`!
    cancel_token
        .cancel_query(NoTls)
        .await
        .expect("CancelRequest must succeed at 512 busy sessions");

    let (client0, res) = tokio::time::timeout(Duration::from_secs(5), query_task)
        .await
        .expect("canceled query finishes promptly")
        .expect("query task join");
    let cancel_err = res.expect_err("query must fail with 57014");
    assert_eq!(sqlstate(&cancel_err), "57014");

    // Free filler sessions and verify normal connections resume cleanly.
    drop(fillers);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok((c, conn)) = tokio_postgres::connect(&tcp_url, NoTls).await {
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let v: i64 = c.query_one("SELECT 1", &[]).await.expect("query").get(0);
            assert_eq!(v, 1);
            break;
        }
        assert!(Instant::now() < deadline, "slots did not free after closing fillers");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(client0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_snapshot_readonly_on_live_server_open_and_rejects_empty_dir() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let scratch = Scratch::new("m6-snapshot");

    // 1. Empty directory must fail cleanly WITHOUT creating db.bg, wal.bg, or owner.lock.
    let empty_dir = scratch.path("empty");
    fs::create_dir_all(&empty_dir).expect("empty dir");
    let snap_empty = scratch.path("empty.bg");
    let out = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&empty_dir)
        .arg("--out")
        .arg(&snap_empty)
        .output()
        .expect("snapshot empty dir");
    assert!(!out.status.success(), "snapshot must reject empty dir");
    assert!(!snap_empty.exists());
    assert_eq!(
        fs::read_dir(&empty_dir).expect("read empty").count(),
        0,
        "snapshot must not create any files in an empty non-DB directory"
    );

    // 2. Non-DB directory with unrelated files must fail cleanly without adding DB files.
    let nondb_dir = scratch.path("nondb");
    fs::create_dir_all(&nondb_dir).expect("nondb dir");
    fs::write(nondb_dir.join("notes.txt"), b"hello").expect("write notes");
    let out = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&nondb_dir)
        .arg("--out")
        .arg(&snap_empty)
        .output()
        .expect("snapshot nondb dir");
    assert!(!out.status.success(), "snapshot must reject non-DB dir");
    assert!(!nondb_dir.join("db.bg").exists());
    assert!(!nondb_dir.join("wal.bg").exists());
    assert!(!nondb_dir.join("owner.lock").exists());

    // 3. Snapshot of a directory held by a live `Server::open` (without `owner.lock`) must be
    // read-only on `db.bg`/`wal.bg` and never break the live server's WAL write generation!
    let live_dir = scratch.path("live-open");
    let srv = Server::open(&live_dir).expect("Server::open");
    let client = connect(&srv.url("app")).await;
    client
        .batch_execute(
            "CREATE TABLE logs (id BIGSERIAL PRIMARY KEY, msg TEXT NOT NULL); \
             INSERT INTO logs (msg) VALUES ('before-snap');",
        )
        .await
        .expect("initial WAL write");
    assert!(!live_dir.join("db.bg").exists(), "WAL-only before checkpoint");
    let wal_before = fs::metadata(live_dir.join("wal.bg")).expect("wal meta").len();

    let snap1 = scratch.path("snap1.bg");
    let snap1_out = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&live_dir)
        .arg("--out")
        .arg(&snap1)
        .output()
        .expect("snapshot live Server::open dir");
    assert!(
        snap1_out.status.success(),
        "snapshot failed: {}",
        String::from_utf8_lossy(&snap1_out.stderr)
    );
    assert!(
        !live_dir.join("db.bg").exists(),
        "snapshot must not checkpoint the source directory"
    );
    assert_eq!(
        fs::metadata(live_dir.join("wal.bg")).expect("wal meta after").len(),
        wal_before,
        "snapshot must not truncate or rewrite wal.bg in source directory"
    );

    // The live `Server::open` MUST keep committing with zero `changed_elsewhere` errors!
    client
        .execute("INSERT INTO logs (msg) VALUES ('after-snap')", &[])
        .await
        .expect("live Server::open must continue committing after snapshot");

    // Verify `snap1` contains `'before-snap'`.
    let img1 = fs::read(&snap1).expect("read snap1");
    let loaded1 = Server::from_engine(Engine::from_image(&img1).expect("load snap1"))
        .expect("server from snap1");
    let lc1 = connect(&loaded1.url("app")).await;
    let msgs1: Vec<String> = lc1
        .query("SELECT msg FROM logs ORDER BY id", &[])
        .await
        .expect("query snap1")
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(msgs1, vec!["before-snap"]);
    drop(loaded1);

    // Checkpoint + another WAL write, snapshot again while live, then commit once more.
    srv.checkpoint().expect("checkpoint");
    client
        .execute("INSERT INTO logs (msg) VALUES ('post-ckpt')", &[])
        .await
        .expect("post-ckpt write");
    let snap2 = scratch.path("snap2.bg");
    let snap2_out = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&live_dir)
        .arg("--out")
        .arg(&snap2)
        .output()
        .expect("second snapshot while live");
    assert!(
        snap2_out.status.success(),
        "second snapshot failed: {}",
        String::from_utf8_lossy(&snap2_out.stderr)
    );
    client
        .execute("INSERT INTO logs (msg) VALUES ('final-live')", &[])
        .await
        .expect("live Server::open must still commit after second snapshot");

    let img2 = fs::read(&snap2).expect("read snap2");
    let loaded2 = Server::from_engine(Engine::from_image(&img2).expect("load snap2"))
        .expect("server from snap2");
    let lc2 = connect(&loaded2.url("app")).await;
    let msgs2: Vec<String> = lc2
        .query("SELECT msg FROM logs ORDER BY id", &[])
        .await
        .expect("query snap2")
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(msgs2, vec!["before-snap", "after-snap", "post-ckpt"]);
}

#[test]
fn test_cli_broken_pipe_and_non_utf8_args() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");

    // 1. Writing to an already-closed stdout pipe must exit 0 cleanly (no exit-101 panic).
    for arg in ["--help", "--version"] {
        let (reader, writer) = std::io::pipe().expect("create pipe");
        drop(reader);
        let out = Command::new(bin)
            .arg(arg)
            .stdout(Stdio::from(writer))
            .stderr(Stdio::piped())
            .output()
            .expect("spawn with closed stdout pipe");
        assert!(
            out.status.success(),
            "{arg} with closed stdout pipe exited {:?}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{arg} printed unexpected stderr on BrokenPipe: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Non-UTF-8 OS arguments must return a clean CLI error (exit 1), never a panic (exit 101).
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let bad_path = OsStr::from_bytes(b"/tmp/bloodgres-non-utf8-\xff-missing.bg");
        let out = Command::new(bin)
            .arg("verify")
            .arg(bad_path)
            .output()
            .expect("run verify with non-UTF-8 path");
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected clean exit code 1 (not panic 101), got {:?}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("bloodgres:"),
            "expected clean error prefix on stderr"
        );
    }
}
