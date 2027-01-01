//! Issue #2: every database of an engine in memory has a state and a lock of its own. Many clients on many
//! threads must still see one server: roles, databases and settings are shared, and snapshots hold all
//! databases at one instant.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bloodgres::Server;
use tokio_postgres::error::SqlState;
use tokio_postgres::{Client, NoTls};

const ACCOUNTS: i64 = 20;
const TOTAL: i64 = ACCOUNTS * 100;
// Non-equi nested-loop join producing 0 rows so fast CPUs never trip MAX_JOIN_ROWS (54000) before cancel/timeout (57014).
const SLOW: &str = "SELECT count(*) FROM generate_series(1, 100000) a JOIN generate_series(1, 100000) b ON a + b < 0";

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

async fn number(c: &Client, sql: &str) -> i64 {
    c.query_one(sql, &[]).await.unwrap_or_else(|e| panic!("{sql}: {e:?}")).get(0)
}

/// Run `sql`; false if it lost against another transaction.
async fn attempt(c: &Client, sql: &str) -> bool {
    match c.batch_execute(sql).await {
        Ok(()) => true,
        Err(e) if [Some(&SqlState::T_R_SERIALIZATION_FAILURE), Some(&SqlState::T_R_DEADLOCK_DETECTED)].contains(&e.code()) => {
            c.batch_execute("ROLLBACK").await.expect("rollback");
            false
        }
        Err(e) => panic!("{sql}: {e:?}"),
    }
}

/// A small generator, so that a failure does not depend on a crate.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as i64
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn databases_do_not_wait_for_each_other_and_can_be_cancelled() {
    let server = Server::in_memory().expect("server");
    let slow = connect(&server.tcp_url("slow")).await;
    let quick = connect(&server.tcp_url("quick")).await;
    let token = slow.cancel_token();
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let task = tokio::spawn(async move {
        let e = slow.simple_query(SLOW).await.expect_err("cancelled");
        flag.store(true, Ordering::SeqCst);
        (slow, e)
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    for i in 0..200i32 {
        assert_eq!(quick.query_one("SELECT $1::int", &[&i]).await.expect("quick").get::<_, i32>(0), i);
    }
    assert!(!done.load(Ordering::SeqCst), "the slow query is still running");
    token.cancel_query(NoTls).await.expect("cancel");
    let (slow, e) = task.await.expect("task");
    assert_eq!(e.code(), Some(&SqlState::QUERY_CANCELED));
    slow.batch_execute("SET statement_timeout = '50ms'").await.expect("set");
    let started = Instant::now();
    let e = slow.simple_query(SLOW).await.expect_err("timed out");
    assert_eq!(e.code(), Some(&SqlState::QUERY_CANCELED));
    assert!(started.elapsed() < Duration::from_secs(5));
    // Waiting for another database to finish with the roles can be ended like any other wait.
    quick.batch_execute("BEGIN; CREATE ROLE held").await.expect("role");
    let e = slow.batch_execute("CREATE ROLE other").await.expect_err("timed out");
    assert_eq!(e.code(), Some(&SqlState::QUERY_CANCELED));
    quick.batch_execute("COMMIT").await.expect("commit");
    slow.batch_execute("CREATE ROLE other").await.expect("free now");
    assert_eq!(number(&quick, "SELECT count(*) FROM pg_roles WHERE rolname IN ('held', 'other')").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drop_database_over_the_wire() {
    let server = Server::in_memory().expect("server");
    let admin = connect(&server.tcp_url("postgres")).await;
    let used = connect(&server.tcp_url("used")).await;
    let started = Instant::now();
    let e = admin.batch_execute("DROP DATABASE used").await.expect_err("in use");
    assert_eq!(e.code(), Some(&SqlState::OBJECT_IN_USE));
    assert!(started.elapsed() >= Duration::from_secs(4), "it waits for the session to go, as PostgreSQL does");
    assert_eq!(number(&used, "SELECT 1::bigint").await, 1);
    admin.batch_execute("DROP DATABASE used WITH (FORCE)").await.expect("force");
    let e = used.batch_execute("SELECT 1").await.expect_err("its database is gone");
    assert!(e.is_closed() || e.code() == Some(&SqlState::ADMIN_SHUTDOWN), "{e:?}");
    assert_eq!(number(&admin, "SELECT count(*) FROM pg_database WHERE datname = 'used'").await, 0);
    let again = connect(&server.tcp_url("used")).await;
    again.batch_execute("CREATE TABLE t (i int)").await.expect("a new one");
    drop(again);
    admin.batch_execute("DROP DATABASE used").await.expect("nobody is there any more");
}

/// One client that moves money between accounts, and now and then does something else.
async fn customer(url: String, peer: String, db: usize, me: usize, stop: Arc<AtomicBool>, work: Arc<AtomicU64>) {
    let c = connect(&url).await;
    let peer = connect(&peer).await;
    let mut rng = Rng(0x9E37_79B9 + (db * 100 + me) as u64);
    let mut round = 0;
    while !stop.load(Ordering::Relaxed) {
        round += 1;
        let (a, b, n) = (rng.below(ACCOUNTS), rng.below(ACCOUNTS), rng.below(10));
        let end = if rng.below(4) == 0 { "ROLLBACK" } else { "COMMIT" };
        attempt(&c, &format!("BEGIN; UPDATE acc SET n = n - {n} WHERE id = {a}; UPDATE acc SET n = n + {n} WHERE id = {b}; {end}")).await;
        assert_eq!(number(&c, "SELECT sum(n)::bigint FROM acc").await, TOTAL, "database {db}");
        assert_eq!(number(&c, "SELECT min(owner)::bigint FROM acc").await, db as i64, "rows of another database");
        let name = format!("s{db}_{me}_{round}");
        match rng.below(12) {
            0 => {
                attempt(&c, &format!("CREATE TABLE {name} (id serial primary key, x text); INSERT INTO {name} (x) SELECT 'v' || g FROM generate_series(1, 30) g")).await;
                assert_eq!(number(&c, &format!("SELECT count(*) FROM {name}")).await, 30);
                attempt(&c, &format!("DROP TABLE {name}")).await;
            }
            1 => {
                // Alone in its database, or the other client may be the one who fails.
                if attempt(&c, &format!("BEGIN; CREATE ROLE {name}; GRANT SELECT ON acc TO {name}; COMMIT")).await {
                    assert_eq!(number(&c, &format!("SELECT count(*) FROM pg_roles WHERE rolname = '{name}'")).await, 1);
                    // Whoever has been told of the commit can count on it anywhere.
                    assert_eq!(number(&peer, &format!("SELECT count(*) FROM pg_roles WHERE rolname = '{name}'")).await, 1);
                    while !attempt(&c, &format!("REVOKE SELECT ON acc FROM {name}")).await {}
                    while !attempt(&c, &format!("DROP ROLE {name}")).await {}
                    assert_eq!(number(&peer, &format!("SELECT count(*) FROM pg_roles WHERE rolname = '{name}'")).await, 0);
                }
            }
            2 => {
                attempt(&c, &format!("BEGIN; CREATE ROLE {name}; ALTER DATABASE db{db} SET work_mem = '{}MB'; ROLLBACK", 1 + rng.below(50))).await;
                assert_eq!(number(&c, &format!("SELECT count(*) FROM pg_roles WHERE rolname = '{name}'")).await, 0);
            }
            3 => assert!(number(&c, "SELECT count(*) FROM pg_stat_activity").await >= 1),
            4 if me == 0 => {
                attempt(&c, &format!("CREATE DATABASE {name}")).await;
                assert_eq!(number(&c, &format!("SELECT count(*) FROM pg_database WHERE datname = '{name}'")).await, 1);
                let base = url.rsplit_once('/').expect("url").0;
                let inside = connect(&format!("{base}/{name}")).await;
                inside.batch_execute("CREATE TABLE acc (i int)").await.expect("a database of its own");
                drop(inside);
                attempt(&c, &format!("DROP DATABASE {name}")).await;
            }
            _ => {}
        }
        work.fetch_add(1, Ordering::Relaxed);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 12)]
async fn many_databases_at_once_stay_whole() {
    const DATABASES: usize = 6;
    let server = Arc::new(Server::in_memory().expect("server"));
    for db in 0..DATABASES {
        let c = connect(&server.tcp_url(&format!("db{db}"))).await;
        c.batch_execute(&format!(
            "CREATE TABLE acc (id int primary key, n int not null, owner int not null);
             INSERT INTO acc SELECT g, 100, {db} FROM generate_series(0, {ACCOUNTS} - 1) g"
        ))
        .await
        .expect("accounts");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let work: Vec<_> = (0..DATABASES).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let mut tasks = Vec::new();
    for (db, done) in work.iter().enumerate() {
        for me in 0..2 {
            tasks.push(tokio::spawn(customer(server.tcp_url(&format!("db{db}")), server.tcp_url(&format!("db{}", (db + 1) % DATABASES)), db, me, stop.clone(), done.clone())));
        }
    }
    // Copies of the whole server, taken all the while, are whole.
    let until = Instant::now() + Duration::from_secs(6);
    let mut copies = 0;
    while Instant::now() < until && !tasks.iter().any(|t| t.is_finished()) {
        let source = server.clone();
        let copy = tokio::task::spawn_blocking(move || {
            let snap = source.snapshot().expect("snapshot");
            source.branch_server(snap).expect("branch")
        })
        .await
        .expect("copy");
        let mut roles = Vec::new();
        for db in 0..DATABASES {
            let c = connect(&copy.tcp_url(&format!("db{db}"))).await;
            assert_eq!(number(&c, "SELECT sum(n)::bigint FROM acc").await, TOTAL, "copy {copies} of database {db}");
            assert_eq!(number(&c, &format!("SELECT count(*) FROM acc WHERE owner = {db}")).await, ACCOUNTS);
            c.batch_execute("CREATE ROLE only_here; DROP ROLE only_here; UPDATE acc SET n = n").await.expect("a copy can be used");
            roles.push(number(&c, "SELECT count(*) FROM pg_roles").await);
        }
        assert!(roles.windows(2).all(|w| w[0] == w[1]), "{roles:?}");
        copies += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for t in tasks {
        t.await.expect("customer");
    }
    assert!(copies > 0);
    for (db, n) in work.iter().enumerate() {
        assert!(n.load(Ordering::Relaxed) > 10, "database {db} got nothing done");
    }
    for db in 0..DATABASES {
        let c = connect(&server.tcp_url(&format!("db{db}"))).await;
        assert_eq!(number(&c, "SELECT sum(n)::bigint FROM acc").await, TOTAL);
        assert_eq!(number(&c, "SELECT count(*) FROM pg_roles").await, 1, "all roles were dropped again");
        assert_eq!(number(&c, "SELECT count(*) FROM pg_tables WHERE schemaname = 'public'").await, 1);
    }
}
