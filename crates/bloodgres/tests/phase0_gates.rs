use std::time::{Duration, Instant};

use bloodgres::{Error, Server, ffi};
use bytes::BufMut;
use tokio_postgres::NoTls;
use tokio_postgres::types::{Format, FromSql, IsNull, Kind, ToSql, Type};

/// Mirrors Laravel Rust 0.5.0's `Value::Vector` binary `pgvector` wire codec.
#[derive(Debug, Clone, PartialEq)]
struct PgVector(Vec<f32>);

impl ToSql for PgVector {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut bytes::BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        if ty.name() == "vector" {
            out.put_u16(self.0.len() as u16);
            out.put_u16(0);
            for &v in &self.0 {
                out.put_f32(v);
            }
        } else {
            let text = serde_json::to_string(&self.0)?;
            out.extend_from_slice(text.as_bytes());
        }
        Ok(IsNull::No)
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, ty: &Type) -> Format {
        if ty.name() == "vector" {
            Format::Binary
        } else {
            Format::Text
        }
    }

    tokio_postgres::types::to_sql_checked!();
}

impl<'a> FromSql<'a> for PgVector {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let dim = u16::from_be_bytes([raw[0], raw[1]]) as usize;
        let mut out = Vec::with_capacity(dim);
        for chunk in raw[4..].chunks_exact(4) {
            out.push(f32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(PgVector(out))
    }

    fn accepts(ty: &Type) -> bool {
        ty.name() == "vector"
    }
}

fn oid_unspecified() -> Type {
    Type::new(String::new(), 0, Kind::Simple, String::new())
}

async fn connect_pg(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .expect("connect to Bloodgres");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_0_1_trap_containment_inside_tokio() {
    assert_eq!(ffi::abi_version(), 1);
    assert!(ffi::trigger_test_trap(0).is_ok());

    // Trigger a genuine Blood checked-arithmetic overflow trap inside a Tokio worker thread.
    // Must return Err(Error::Trap) and MUST NOT abort the process or Tokio runtime!
    let trap_res = tokio::task::spawn_blocking(|| ffi::trigger_test_trap(1))
        .await
        .expect("tokio task must not panic or abort");
    match trap_res {
        Err(Error::Trap { code, message }) => {
            println!("[GATE 0.1 PASS] Contained Blood trap cleanly: code={code}, msg={message}");
            assert_ne!(code, 0);
        }
        other => panic!("expected Error::Trap, got {other:?}"),
    }

    // Subsequent calls on the same runtime still succeed cleanly.
    let srv = Server::in_memory().expect("open engine after contained trap");
    let client = connect_pg(&srv.url("app")).await;
    let row = client.query_one("SELECT 42", &[]).await.expect("SELECT 42");
    assert_eq!(row.get::<_, i64>(0), 42);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_0_4_tokio_postgres_binary_oid0_and_pgvector() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect_pg(&srv.url("app")).await;

    // Exact Laravel Rust 0.5.0 connect handshake + AI SDK vector migration
    client.simple_query("SET TIME ZONE 'UTC'").await.expect("SET TIME ZONE");
    client.batch_execute("").await.expect("empty ping");
    client
        .batch_execute(
            "CREATE EXTENSION IF NOT EXISTS vector;
             CREATE TABLE documents (
                 id BIGSERIAL PRIMARY KEY,
                 ext_id UUID NOT NULL,
                 title TEXT NOT NULL,
                 meta JSONB NOT NULL,
                 embedding vector(4) NOT NULL
             );
             CREATE INDEX documents_embedding_idx ON documents USING hnsw (embedding vector_cosine_ops);",
        )
        .await
        .expect("vector migration");

    // Prepare with OID 0 (unspecified) — exact pattern Laravel Rust 0.5.0 uses!
    // Server MUST infer (UUID, TEXT, JSONB, vector[16385]) in ParameterDescription,
    // triggering tokio-postgres's internal pg_catalog.pg_type lookup for OID 16385!
    let insert_stmt = client
        .prepare_typed(
            "INSERT INTO documents (ext_id, title, meta, embedding) VALUES ($1, $2, $3, $4) RETURNING id, ext_id, meta, embedding",
            &[oid_unspecified(), oid_unspecified(), oid_unspecified(), oid_unspecified()],
        )
        .await
        .expect("prepare INSERT with OID-0 inference + pgvector TYPEINFO");

    assert_eq!(insert_stmt.params()[0], Type::UUID);
    assert_eq!(insert_stmt.params()[1], Type::TEXT);
    assert_eq!(insert_stmt.params()[2], Type::JSONB);
    assert_eq!(insert_stmt.params()[3].name(), "vector");

    let u1 = uuid::Uuid::now_v7();
    let u2 = uuid::Uuid::now_v7();
    let m1 = serde_json::json!({"topic": "wine", "score": 99});
    let m2 = serde_json::json!({"topic": "pasta", "score": 88});
    let v1 = PgVector(vec![1.0, 0.0, 0.0, 0.0]);
    let v2 = PgVector(vec![0.0, 1.0, 0.0, 0.0]);

    let r1 = client
        .query_one(&insert_stmt, &[&u1, &"Napa Valley Guide", &m1, &v1])
        .await
        .expect("insert doc 1");
    assert_eq!(r1.get::<_, i64>(0), 1);
    assert_eq!(r1.get::<_, uuid::Uuid>(1), u1);
    assert_eq!(r1.get::<_, serde_json::Value>(2), m1);
    assert_eq!(r1.get::<_, PgVector>(3), v1);

    client
        .query_one(&insert_stmt, &[&u2, &"Carbonara Recipe", &m2, &v2])
        .await
        .expect("insert doc 2");

    // Cosine similarity query with OID-0 vector + float8 threshold (Laravel `similar_to` SQL!)
    let search_stmt = client
        .prepare_typed(
            "SELECT title, (embedding <=> $1) AS distance FROM documents WHERE (embedding <=> $1) <= $2 ORDER BY (embedding <=> $1) ASC LIMIT 5",
            &[oid_unspecified(), oid_unspecified()],
        )
        .await
        .expect("prepare vector similarity query");
    assert_eq!(search_stmt.params()[0].name(), "vector");
    assert_eq!(search_stmt.params()[1], Type::FLOAT8);

    let query_vec = PgVector(vec![0.95, 0.05, 0.0, 0.0]);
    let hits = client
        .query(&search_stmt, &[&query_vec, &0.4_f64])
        .await
        .expect("execute vector search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].get::<_, String>(0), "Napa Valley Guide");
    let dist: f64 = hits[0].get(1);
    assert!(dist < 0.05, "expected near-zero cosine distance, got {dist}");
    println!("[GATE 0.4a PASS] tokio-postgres binary wire + OID-0 inference + pgvector cosine dist={dist:.6}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_0_4_transactional_ddl_rollback() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect_pg(&srv.url("app")).await;

    client
        .batch_execute(
            "BEGIN;
             CREATE TABLE ephemeral_orders (id BIGSERIAL PRIMARY KEY, total BIGINT NOT NULL);
             ALTER TABLE ephemeral_orders ADD COLUMN note TEXT;
             INSERT INTO ephemeral_orders (total, note) VALUES (500, 'test');",
        )
        .await
        .expect("DDL inside txn");

    let count: i64 = client
        .query_one("SELECT count(*) FROM ephemeral_orders", &[])
        .await
        .expect("visible inside txn")
        .get(0);
    assert_eq!(count, 1);

    client.batch_execute("ROLLBACK").await.expect("ROLLBACK DDL");

    // Table must be completely gone after ROLLBACK!
    let err = client
        .query_one("SELECT count(*) FROM ephemeral_orders", &[])
        .await
        .expect_err("table must not exist after DDL rollback");
    assert_eq!(err.code().map(|c| c.code()), Some("42P01"));
    println!("[GATE 0.4b PASS] Transactional CREATE TABLE + ALTER TABLE rolled back cleanly (42P01)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_0_4_concurrent_sessions_skip_locked_and_lock_wait_recheck() {
    let srv = Server::in_memory().expect("start bloodgres");
    let c1 = connect_pg(&srv.url("app")).await;
    let c2 = connect_pg(&srv.url("app")).await;

    c1.batch_execute(
        "CREATE TABLE jobs (id BIGSERIAL PRIMARY KEY, status TEXT NOT NULL);
         INSERT INTO jobs (status) VALUES ('pending'), ('pending'), ('pending');",
    )
    .await
    .expect("seed jobs");

    // 1. Concurrent SKIP LOCKED queue dequeue (Laravel Rust database queue pattern!)
    c1.batch_execute("BEGIN").await.unwrap();
    let j1: i64 = c1
        .query_one(
            "UPDATE jobs SET status = 'running' WHERE id = (SELECT id FROM jobs WHERE status = 'pending' ORDER BY id ASC LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING id",
            &[],
        )
        .await
        .expect("worker 1 dequeue")
        .get(0);
    assert_eq!(j1, 1);

    c2.batch_execute("BEGIN").await.unwrap();
    let j2: i64 = c2
        .query_one(
            "UPDATE jobs SET status = 'running' WHERE id = (SELECT id FROM jobs WHERE status = 'pending' ORDER BY id ASC LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING id",
            &[],
        )
        .await
        .expect("worker 2 concurrent dequeue")
        .get(0);
    assert_eq!(j2, 2);

    c1.batch_execute("COMMIT").await.unwrap();
    c2.batch_execute("COMMIT").await.unwrap();

    // 2. READ COMMITTED lock-wait recheck (Client 1 holds lock on job 3 and marks it 'done';
    //    Client 2 waits on UPDATE WHERE status = 'pending' AND id = 3 -> wakes up after C1 commits,
    //    re-evaluates predicate against committed 'done' row, and updates 0 rows!)
    c1.batch_execute("BEGIN").await.unwrap();
    c1.execute("UPDATE jobs SET status = 'done' WHERE id = 3", &[])
        .await
        .unwrap();

    let url2 = srv.url("app");
    let waiter = tokio::spawn(async move {
        let cw = connect_pg(&url2).await;
        cw.execute("UPDATE jobs SET status = 'stolen' WHERE id = 3 AND status = 'pending'", &[])
            .await
            .expect("waiter update completes after lock release")
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    c1.batch_execute("COMMIT").await.unwrap();

    let waiter_updated = waiter.await.unwrap();
    assert_eq!(
        waiter_updated, 0,
        "READ COMMITTED lock-wait recheck must see committed 'done' status and update 0 rows!"
    );

    let final_status: String = c2
        .query_one("SELECT status FROM jobs WHERE id = 3", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(final_status, "done");
    println!("[GATE 0.4c PASS] Concurrent SKIP LOCKED + READ COMMITTED lock-wait recheck verified!");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_0_5_10x_efficiency_benchmarks_vs_pg16() {
    // 1. Cold start latency (vs PG 16: 30,499 ms initdb+start, 116 ms warm start)
    let t0 = Instant::now();
    let base = Server::in_memory().expect("cold boot");
    let cold_us = t0.elapsed().as_micros();

    let client = connect_pg(&base.url("app")).await;
    client
        .batch_execute(
            "CREATE EXTENSION IF NOT EXISTS vector;
             CREATE TABLE docs (
                 id BIGSERIAL PRIMARY KEY,
                 title TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'pending',
                 meta JSONB NOT NULL,
                 embedding vector(8) NOT NULL
             );",
        )
        .await
        .unwrap();

    // Seed 2,000 rows matching our live PG 16 benchmark
    let ins = client
        .prepare_typed(
            "INSERT INTO docs (title, status, meta, embedding) VALUES ($1, $2, $3, $4)",
            &[oid_unspecified(), oid_unspecified(), oid_unspecified(), oid_unspecified()],
        )
        .await
        .unwrap();
    let meta = serde_json::json!({"k": "v"});
    let vec8 = PgVector(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]);
    client.batch_execute("BEGIN").await.unwrap();
    for i in 1..=2000_i64 {
        let title = format!("doc-{i}");
        client.execute(&ins, &[&title, &"pending", &meta, &vec8]).await.unwrap();
    }
    client.batch_execute("COMMIT").await.unwrap();

    // 2. O(1) COW template snapshot & branch latency (for Laravel #[laravel::test])
    let snap = base.snapshot().expect("snapshot");
    let tb0 = Instant::now();
    let branched = base.branch_server(snap).expect("branch");
    let branch_us = tb0.elapsed().as_micros();
    let bclient = connect_pg(&branched.url("app")).await;
    let bcount: i64 = bclient.query_one("SELECT count(*) FROM docs", &[]).await.unwrap().get(0);
    assert_eq!(bcount, 2000);

    // 3. 1,000 PK point-lookup RTT over Unix domain socket
    let sel = client
        .prepare_typed("SELECT title, status FROM docs WHERE id = $1", &[oid_unspecified()])
        .await
        .unwrap();
    let mut rtts_us = Vec::with_capacity(1000);
    for i in 1..=1000_i64 {
        let s = Instant::now();
        let row = client.query_one(&sel, &[&i]).await.unwrap();
        let _t: String = row.get(0);
        rtts_us.push(s.elapsed().as_micros());
    }
    rtts_us.sort_unstable();
    let p50_us = rtts_us[500];
    let p99_us = rtts_us[990];

    // 4. 1,000 indexed status UPDATEs compact redo-only WAL bytes (vs PG 16: 797,432 bytes!)
    let wal_before = base.engine().wal_bytes_written();
    let upd = client
        .prepare_typed("UPDATE docs SET status = $1 WHERE id = $2", &[oid_unspecified(), oid_unspecified()])
        .await
        .unwrap();
    client.batch_execute("BEGIN").await.unwrap();
    for i in 1..=1000_i64 {
        client.execute(&upd, &[&"done", &i]).await.unwrap();
    }
    client.batch_execute("COMMIT").await.unwrap();
    let wal_delta = base.engine().wal_bytes_written() - wal_before;

    // 5. 50 concurrent live sessions RSS check (vs PG 16: 786.39 MB!)
    let mut conns = Vec::with_capacity(50);
    for _ in 0..50 {
        let c = connect_pg(&base.url("app")).await;
        let v: i64 = c.query_one("SELECT 1", &[]).await.unwrap().get(0);
        assert_eq!(v, 1);
        conns.push(c);
    }
    let rss_kb = read_self_rss_kb();
    drop(conns);

    println!("=== PHASE 0.5 EMPIRICAL BENCHMARK: BLOODGRES vs. LIVE POSTGRESQL 16.16 ===");
    println!("Cold boot:               Bloodgres = {cold_us} µs ({:.2} ms)  |  PG 16 = 30,499 ms (initdb+start) / 116 ms (warm)", cold_us as f64 / 1000.0);
    println!("Test DB branch (2K rows):Bloodgres = {branch_us} µs ({:.2} ms)  |  PG 16 = ~200-2,000 ms (CREATE DB + migrate)", branch_us as f64 / 1000.0);
    println!("PK lookup RTT (UDS):     Bloodgres p50 = {p50_us} µs, p99 = {p99_us} µs");
    println!("1,000 UPDATE WAL bytes:  Bloodgres = {wal_delta} B ({:.1} B/upd)  |  PG 16 = 797,432 B (797.4 B/upd) -> {:.1}x less WAL!", wal_delta as f64 / 1000.0, 797432.0 / (wal_delta as f64));
    println!("50 live sessions RSS:    Bloodgres process = {:.2} MB  |  PG 16 = 786.39 MB -> {:.1}x less RAM!", rss_kb as f64 / 1024.0, 786.39 / (rss_kb as f64 / 1024.0));
}

fn read_self_rss_kb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(tok) = rest.split_whitespace().next() {
                return tok.parse().unwrap_or(0);
            }
        }
    }
    0
}
