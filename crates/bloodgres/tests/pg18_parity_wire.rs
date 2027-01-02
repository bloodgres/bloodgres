//! End-to-end PostgreSQL 18 parity wire tests over real UDS/TCP connections and the
//! `bloodgres serve` CLI (`--user`, `--extension`, non-blocking `pg_sleep`, `sim_clock`,
//! `pg_indexes`, `ctid`/`tid`, `en_US.UTF-8` collation, `sum`/`avg` numeric OIDs, and strict
//! rejection of the 7 SQL leniencies).

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bloodgres::Server;
use tokio_postgres::{NoTls, SimpleQueryMessage, types::Type};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &self.0.id().to_string()])
                .status();
        }
        for _ in 0..40 {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn parse_ready_file(path: &PathBuf) -> std::collections::HashMap<String, String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && text.contains("DATABASE_URL=")
        {
            return text
                .lines()
                .filter_map(|line| line.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for bloodgres ready file {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

async fn connect_url(url: &str) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(url, NoTls)
        .await
        .unwrap_or_else(|e| panic!("connect failed for {url}: {e:?}"));
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

fn first_simple_text(msgs: &[SimpleQueryMessage]) -> Vec<Option<String>> {
    for msg in msgs {
        if let SimpleQueryMessage::Row(row) = msg {
            return (0..row.len()).map(|i| row.get(i).map(str::to_string)).collect();
        }
    }
    Vec::new()
}

#[tokio::test]
async fn cli_serve_non_elevated_user_extensions_and_sim_clock() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let ready = std::env::temp_dir().join(format!(
        "bg-pg18-ready-{}-{}.env",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_file(&ready);

    let child = Command::new(bin)
        .args([
            "serve",
            "--memory",
            "--db",
            "app_test",
            "--user",
            "app_user",
            "--extension",
            "vector",
            "--extension",
            "unaccent",
            "--extension",
            "pg_trgm",
            "--ready-file",
        ])
        .arg(&ready)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn bloodgres serve");
    let _guard = ChildGuard(child);

    let env_map = parse_ready_file(&ready);
    let tcp_url = env_map.get("TCP_URL").expect("TCP_URL present").clone();
    assert!(
        tcp_url.contains("postgres://app_user:"),
        "expected custom user in TCP_URL: {tcp_url}"
    );

    let c1 = connect_url(&tcp_url).await;

    // Role check: non-elevated default user (matches ActaZ db_role_check.rs)
    let row = c1
        .query_one(
            "SELECT current_user::text, rolsuper, rolbypassrls, rolcreaterole \
             FROM pg_roles WHERE rolname = current_user",
            &[],
        )
        .await
        .expect("pg_roles query");
    let who: String = row.get(0);
    let is_super: bool = row.get(1);
    let bypass_rls: bool = row.get(2);
    let create_role: bool = row.get(3);
    assert_eq!(who, "app_user");
    assert!(!is_super);
    assert!(!bypass_rls);
    assert!(!create_role);

    // Pre-installed extensions allow IF NOT EXISTS by non-superuser, and CREATE DATABASE inherits them from template1
    c1.batch_execute(
        "CREATE EXTENSION IF NOT EXISTS vector; \
         CREATE EXTENSION IF NOT EXISTS unaccent; \
         CREATE EXTENSION IF NOT EXISTS pg_trgm; \
         CREATE DATABASE app_slot_1;",
    )
    .await
    .expect("preinstalled extensions IF NOT EXISTS and CREATE DATABASE as non-superuser");

    let slot_url = tcp_url.replace("/app_test?", "/app_slot_1?");
    let c_slot = connect_url(&slot_url).await;
    c_slot
        .batch_execute(
            "CREATE EXTENSION IF NOT EXISTS vector; \
             CREATE EXTENSION IF NOT EXISTS unaccent; \
             CREATE EXTENSION IF NOT EXISTS pg_trgm;",
        )
        .await
        .expect("CREATE DATABASE inherits template1 extensions for non-superuser");

    // Full sim_clock installation, rebind, and ALTER DATABASE SET search_path as non-superuser
    c1.batch_execute(
        "CREATE TABLE public.audit_items (id SERIAL PRIMARY KEY, name TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now()); \
         CREATE SCHEMA IF NOT EXISTS sim_clock; \
         CREATE TABLE IF NOT EXISTS sim_clock.state (id BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id), frozen_at TIMESTAMPTZ NULL); \
         INSERT INTO sim_clock.state (id, frozen_at) VALUES (TRUE, TIMESTAMPTZ '2026-07-04 12:34:56+00') ON CONFLICT (id) DO NOTHING; \
         CREATE OR REPLACE FUNCTION sim_clock.now() RETURNS TIMESTAMPTZ LANGUAGE sql VOLATILE AS $$ \
             SELECT COALESCE((SELECT frozen_at FROM sim_clock.state WHERE id = TRUE), pg_catalog.now()) \
         $$; \
         DO $$ \
         DECLARE c RECORD; \
         BEGIN \
             FOR c IN \
                 SELECT d.adrelid::regclass AS tbl, a.attname AS col \
                 FROM pg_attrdef d \
                 JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum \
                 JOIN pg_class r ON r.oid = d.adrelid \
                 WHERE r.relnamespace = 'public'::regnamespace \
                   AND r.relkind = 'r' \
                   AND pg_get_expr(d.adbin, d.adrelid) ~* '^((pg_catalog\\.)?now\\(\\)|CURRENT_TIMESTAMP)$' \
             LOOP \
                 EXECUTE format('ALTER TABLE %s ALTER COLUMN %I SET DEFAULT sim_clock.now()', c.tbl, c.col); \
             END LOOP; \
         END $$; \
         ALTER DATABASE \"app_test\" SET search_path = public, sim_clock, pg_catalog;",
    )
    .await
    .expect("sim_clock install");

    // A brand-new connection observes ALTER DATABASE search_path and frozen now()
    let c2 = connect_url(&tcp_url).await;
    let frozen: String = c2
        .query_one(
            "SELECT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')",
            &[],
        )
        .await
        .expect("frozen now()")
        .get(0);
    assert_eq!(frozen, "2026-07-04 12:34:56");

    c2.execute("INSERT INTO audit_items (name) VALUES ($1)", &[&"first"])
        .await
        .expect("insert with rebound default");
    let inserted_ts: String = c2
        .query_one(
            "SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') \
             FROM audit_items WHERE name = 'first'",
            &[],
        )
        .await
        .expect("select rebound default")
        .get(0);
    assert_eq!(inserted_ts, "2026-07-04 12:34:56");

    c2.batch_execute("ALTER DATABASE \"app_test\" RESET search_path")
        .await
        .expect("reset database search_path");
    let _ = fs::remove_file(&ready);
}

/// Every call of pg_sleep waits, not only the first of a statement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_sleep_waits_at_each_call() {
    let srv = Server::in_memory().expect("start server");
    let client = connect_url(&srv.tcp_url("postgres")).await;
    for (sql, at_least) in [
        ("SELECT pg_sleep(0.05) FROM generate_series(1, 4)", 200),
        ("SELECT pg_sleep(0.05), pg_sleep(0.15)", 200),
        ("DO $$ BEGIN PERFORM pg_sleep(0.1); PERFORM pg_sleep(0.1); END $$", 200),
        ("SELECT pg_sleep(0.05); SELECT pg_sleep(0.05)", 100),
    ] {
        let start = Instant::now();
        client.batch_execute(sql).await.expect(sql);
        assert!(start.elapsed() >= Duration::from_millis(at_least), "{sql}: {:?}", start.elapsed());
    }
    let start = Instant::now();
    let rows = client.query("SELECT pg_sleep(0.05) FROM generate_series(1, 4)", &[]).await.expect("extended");
    assert!(rows.len() == 4 && start.elapsed() >= Duration::from_millis(200), "{:?}", start.elapsed());
}

#[tokio::test]
async fn real_pg_sleep_is_non_blocking_holds_locks_and_respects_cancel_and_timeout() {
    let srv = Server::in_memory().expect("start server");
    let url = srv.tcp_url("postgres");

    let setup = connect_url(&url).await;
    setup
        .batch_execute(
            "CREATE TABLE holds (id INT PRIMARY KEY, held BOOLEAN NOT NULL DEFAULT false); \
             INSERT INTO holds VALUES (1, false);",
        )
        .await
        .expect("setup holds");

    // 1. Connection 1 updates and holds the row lock across pg_sleep(0.15) while Connection 2
    //    blocks on FOR SHARE and observes the committed value once Connection 1 finishes.
    let c1 = connect_url(&url).await;
    let c2 = connect_url(&url).await;
    let c3 = connect_url(&url).await;

    let t0 = Instant::now();
    let h1 = tokio::spawn(async move {
        c1.batch_execute("BEGIN").await.unwrap();
        c1.execute("UPDATE holds SET held = true WHERE id = 1", &[])
            .await
            .unwrap();
        c1.execute("SELECT pg_sleep(0.15)", &[]).await.unwrap();
        c1.batch_execute("COMMIT").await.unwrap();
    });

    // Unrelated Connection 3 must not be blocked while Connection 1 sleeps.
    let h3 = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let t_probe = Instant::now();
        let one: i32 = c3.query_one("SELECT 1::int4", &[]).await.unwrap().get(0);
        assert_eq!(one, 1);
        t_probe.elapsed()
    });

    let h2 = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let row = c2
            .query_one("SELECT held FROM holds WHERE id = 1 FOR SHARE", &[])
            .await
            .unwrap();
        let held: bool = row.get(0);
        (held, Instant::now())
    });

    h1.await.unwrap();
    let probe_elapsed = h3.await.unwrap();
    let (held, c2_done) = h2.await.unwrap();
    let total = c2_done.duration_since(t0);

    assert!(held, "reader must observe committed held=true after sleep");
    assert!(
        total >= Duration::from_millis(120),
        "sleep + lock wait should take >=120ms, took {total:?}"
    );
    assert!(
        probe_elapsed < Duration::from_millis(80),
        "unrelated connection should not block during pg_sleep, took {probe_elapsed:?}"
    );

    // 2. statement_timeout cancels pg_sleep with 57014.
    let c_to = connect_url(&url).await;
    c_to.batch_execute("SET statement_timeout = '40ms'")
        .await
        .unwrap();
    let err = c_to
        .execute("SELECT pg_sleep(5)", &[])
        .await
        .expect_err("expected statement_timeout");
    assert_eq!(
        err.code().map(|c| c.code()),
        Some("57014"),
        "expected 57014 on statement_timeout, got {err:?}"
    );

    // 3. CancelRequest interrupts pg_sleep with 57014.
    let c_cancel = connect_url(&url).await;
    let cancel_token = c_cancel.cancel_token();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_token.cancel_query(NoTls).await.unwrap();
    });
    let err = c_cancel
        .execute("SELECT pg_sleep(5)", &[])
        .await
        .expect_err("expected CancelRequest");
    cancel_task.await.unwrap();
    assert_eq!(
        err.code().map(|c| c.code()),
        Some("57014"),
        "expected 57014 on CancelRequest, got {err:?}"
    );
}

#[tokio::test]
async fn wire_ctid_numeric_agg_types_pg_indexes_and_strict_leniencies() {
    let srv = Server::in_memory().expect("start server");
    let c = connect_url(&srv.tcp_url("postgres")).await;

    c.batch_execute(
        "CREATE TABLE items (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, val INT, tag TEXT); \
         CREATE INDEX items_tag_idx ON items (tag); \
         INSERT INTO items (val, tag) VALUES (10, 'Álvaro'), (20, 'abel'), (30, 'Bruno');",
    )
    .await
    .expect("setup items");

    // sum(bigint) & avg(int) return Type::NUMERIC (OID 1700)
    let stmt = c
        .prepare("SELECT sum(id), avg(val), sum(val) FROM items")
        .await
        .expect("prepare agg");
    assert_eq!(*stmt.columns()[0].type_(), Type::NUMERIC);
    assert_eq!(*stmt.columns()[1].type_(), Type::NUMERIC);
    assert_eq!(*stmt.columns()[2].type_(), Type::INT8);

    // ctid keyset scan over wire protocol
    let rows = c
        .query(
            "SELECT ctid::text, id FROM items WHERE ctid > '(0,0)'::tid ORDER BY ctid",
            &[],
        )
        .await
        .expect("ctid scan");
    assert_eq!(rows.len(), 3);
    let ids: Vec<i64> = rows.iter().map(|r| r.get(1)).collect();
    assert_eq!(ids, vec![1, 2, 3]);

    // pg_indexes returns index metadata
    let idx_count: i64 = c
        .query_one(
            "SELECT count(*) FROM pg_indexes WHERE schemaname = 'public' AND tablename = 'items'",
            &[],
        )
        .await
        .expect("pg_indexes")
        .get(0);
    assert_eq!(idx_count, 2);

    // Collation-aware ORDER BY vs COLLATE "C"
    let default_order: Vec<String> = c
        .query("SELECT tag FROM items ORDER BY tag", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(default_order, vec!["abel", "Álvaro", "Bruno"]);

    let c_order: Vec<String> = c
        .query("SELECT tag FROM items ORDER BY tag COLLATE \"C\"", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(c_order, vec!["Bruno", "abel", "Álvaro"]);

    // Typed parameter int = text (server-side Parse with explicit TEXT OID) rejected with 42883
    let err = c
        .prepare_typed("SELECT * FROM items WHERE val = $1", &[Type::TEXT])
        .await
        .expect_err("typed int = text must fail");
    assert_eq!(err.code().map(|c| c.code()), Some("42883"));

    // Column comparison int = text rejected with 42883
    let err = c
        .simple_query("SELECT * FROM items WHERE val = tag")
        .await
        .expect_err("int = text column comparison must fail");
    assert_eq!(err.code().map(|c| c.code()), Some("42883"));

    // Explicit insert into GENERATED ALWAYS fails with 428C9
    let err = c
        .simple_query("INSERT INTO items (id, val) VALUES (99, 1)")
        .await
        .expect_err("generated always explicit insert must fail");
    assert_eq!(err.code().map(|c| c.code()), Some("428C9"));

    // BEGIN READ ONLY rejects writes with 25006
    c.simple_query("BEGIN READ ONLY").await.unwrap();
    let err = c
        .simple_query("INSERT INTO items (val) VALUES (40)")
        .await
        .expect_err("write in READ ONLY txn must fail");
    assert_eq!(err.code().map(|c| c.code()), Some("25006"));
    c.simple_query("ROLLBACK").await.unwrap();

    // Verify simple query result for pg_typeof(sum(id))
    let msgs = c
        .simple_query("SELECT pg_typeof(sum(id))::text, pg_typeof(avg(val))::text FROM items")
        .await
        .unwrap();
    assert_eq!(
        first_simple_text(&msgs),
        vec![Some("numeric".to_string()), Some("numeric".to_string())]
    );
}
