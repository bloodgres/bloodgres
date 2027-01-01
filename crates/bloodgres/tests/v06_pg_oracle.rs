//! Live differential oracle comparing Bloodgres against real PostgreSQL 18 across
//! Phases 14, 15, 16, 17, and 18.
//!
//! Spawns a temporary local PostgreSQL 18 cluster (with `max_prepared_transactions = 16`):
//! - First checks native `/usr/lib/postgresql/18/bin/postgres` and `initdb`.
//! - Otherwise spawns an ephemeral Docker container from `pgvector/pgvector:pg18`.
//! - Never falls back to PostgreSQL 16; skips cleanly if neither PG18 source is available.
//!
//! Executes identical SQL workloads against both PostgreSQL 18 and Bloodgres, asserting
//! exact parity on rows and SQLSTATE codes.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bloodgres::Server;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

const PG18_DOCKER_IMAGE: &str = "pgvector/pgvector:pg18";

enum Pg18Backend {
    Native { child: Child, dir: PathBuf },
    Docker { container_id: String },
}

struct Pg18Instance {
    backend: Pg18Backend,
    port: u16,
}

impl Pg18Instance {
    fn try_start() -> Option<Self> {
        if let Some(native) = Self::try_start_native() {
            return Some(native);
        }
        Self::try_start_docker()
    }

    fn try_start_native() -> Option<Self> {
        let initdb = Path::new("/usr/lib/postgresql/18/bin/initdb");
        let postgres = Path::new("/usr/lib/postgresql/18/bin/postgres");
        if !initdb.exists() || !postgres.exists() {
            return None;
        }
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("bg_pg18_oracle_{}_{}", std::process::id(), seq));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        let sock = dir.join("sock");
        std::fs::create_dir_all(&sock).expect("create sock dir");

        let out = Command::new(initdb)
            .args([
                "-D",
                data.to_str().unwrap(),
                "-U",
                "postgres",
                "-A",
                "trust",
                "--no-locale",
                "--no-sync",
                "-E",
                "UTF8",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run PG18 initdb");
        assert!(
            out.status.success(),
            "PG18 initdb failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Pick a free loopback TCP port.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let child = Command::new(postgres)
            .args([
                "-D",
                data.to_str().unwrap(),
                "-k",
                sock.to_str().unwrap(),
                "-h",
                "127.0.0.1",
                "-p",
                &port.to_string(),
                "-c",
                "max_prepared_transactions=16",
                "-c",
                "fsync=off",
                "-c",
                "listen_addresses=127.0.0.1",
                "-c",
                "lc_monetary=C",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn PG18 postgres");

        Some(Self {
            backend: Pg18Backend::Native { child, dir },
            port,
        })
    }

    fn try_start_docker() -> Option<Self> {
        let image_ok = Command::new("docker")
            .args(["image", "inspect", PG18_DOCKER_IMAGE])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !image_ok {
            return None;
        }

        let run = Command::new("docker")
            .args([
                "run",
                "-d",
                "--rm",
                "--tmpfs",
                "/var/lib/postgresql:rw,size=256m",
                "-e",
                "POSTGRES_USER=postgres",
                "-e",
                "POSTGRES_HOST_AUTH_METHOD=trust",
                "-e",
                "POSTGRES_INITDB_ARGS=--no-sync --no-locale -E UTF8",
                "-p",
                "127.0.0.1:0:5432",
                PG18_DOCKER_IMAGE,
                "postgres",
                "-c",
                "max_prepared_transactions=16",
                "-c",
                "fsync=off",
                "-c",
                "synchronous_commit=off",
                "-c",
                "full_page_writes=off",
                "-c",
                "lc_monetary=C",
            ])
            .output()
            .expect("spawn docker run for PG18");
        assert!(
            run.status.success(),
            "docker run {PG18_DOCKER_IMAGE} failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let container_id = String::from_utf8_lossy(&run.stdout).trim().to_owned();
        assert!(!container_id.is_empty(), "docker run returned empty container id");

        // Construct self immediately so Drop always cleans up the container on any error below.
        let mut inst = Self {
            backend: Pg18Backend::Docker {
                container_id: container_id.clone(),
            },
            port: 0,
        };

        let port_out = Command::new("docker")
            .args(["port", &container_id, "5432"])
            .output()
            .expect("run docker port");
        assert!(
            port_out.status.success(),
            "docker port failed: {}",
            String::from_utf8_lossy(&port_out.stderr)
        );
        let port_text = String::from_utf8_lossy(&port_out.stdout);
        let port: u16 = port_text
            .lines()
            .find_map(|line| line.trim().rsplit_once(':').and_then(|(_, p)| p.parse().ok()))
            .unwrap_or_else(|| panic!("failed to parse docker port output: {port_text:?}"));
        inst.port = port;
        Some(inst)
    }

    fn backend_label(&self) -> &'static str {
        match self.backend {
            Pg18Backend::Native { .. } => "native PG18",
            Pg18Backend::Docker { .. } => "docker pgvector/pgvector:pg18",
        }
    }

    fn url(&self) -> String {
        format!("postgres://postgres@127.0.0.1:{}/postgres?sslmode=disable", self.port)
    }

    fn diagnostics(&self) -> String {
        match &self.backend {
            Pg18Backend::Native { .. } => String::new(),
            Pg18Backend::Docker { container_id } => Command::new("docker")
                .args(["logs", container_id])
                .output()
                .ok()
                .map(|o| {
                    format!(
                        "\nstdout:\n{}\nstderr:\n{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    )
                })
                .unwrap_or_default(),
        }
    }

    async fn wait_ready(&self) -> Client {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let last_err = match tokio_postgres::connect(&self.url(), NoTls).await {
                Ok((client, conn)) => {
                    tokio::spawn(async move {
                        let _ = conn.await;
                    });
                    match client
                        .query_one(
                            "SELECT 1, current_setting('server_version_num')::int, version()",
                            &[],
                        )
                        .await
                    {
                        Ok(row) => {
                            let one: i32 = row.get(0);
                            let ver_num: i32 = row.get(1);
                            let ver_str: String = row.get(2);
                            assert_eq!(one, 1);
                            assert!(
                                ver_num >= 180_000,
                                "expected PostgreSQL 18+, got server_version_num={ver_num} ({ver_str})"
                            );
                            eprintln!(
                                "PG18 differential oracle connected ({}): {ver_str}",
                                self.backend_label()
                            );
                            return client;
                        }
                        Err(e) => format!("readiness query failed: {e}"),
                    }
                }
                Err(e) => format!("connect failed: {e}"),
            };
            if Instant::now() >= deadline {
                panic!(
                    "PostgreSQL 18 ({}) did not become ready within 60s: {last_err}{}",
                    self.backend_label(),
                    self.diagnostics()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for Pg18Instance {
    fn drop(&mut self) {
        match &mut self.backend {
            Pg18Backend::Native { child, dir } => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(dir);
            }
            Pg18Backend::Docker { container_id } => {
                let _ = Command::new("docker")
                    .args(["rm", "-f", container_id])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

async fn connect_url(url: &str) -> Client {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

async fn run_simple(client: &Client, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    match client.simple_query(sql).await {
        Ok(msgs) => {
            let mut rows = Vec::new();
            for m in msgs {
                if let SimpleQueryMessage::Row(r) = m {
                    let mut cols = Vec::with_capacity(r.len());
                    for i in 0..r.len() {
                        cols.push(r.get(i).map(|s| s.to_owned()));
                    }
                    rows.push(cols);
                }
            }
            Ok(rows)
        }
        Err(e) => Err(e
            .code()
            .map(|c| c.code().to_owned())
            .unwrap_or_else(|| format!("ERR:{e}"))),
    }
}

async fn check_parity(pg: &Client, bg: &Client, stmts: &[&str], diffs: &mut Vec<String>) {
    for &sql in stmts {
        let pg_res = run_simple(pg, sql).await;
        let bg_res = run_simple(bg, sql).await;
        if bg_res != pg_res {
            diffs.push(format!("SQL: {sql}\n  Bloodgres: {bg_res:?}\n  Postgres : {pg_res:?}"));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg18_differential_oracle_v060_phases_14_to_18() {
    let Some(pg_inst) = Pg18Instance::try_start() else {
        eprintln!(
            "skipping PG18 differential oracle: neither /usr/lib/postgresql/18/bin/postgres nor Docker image {PG18_DOCKER_IMAGE} is available"
        );
        return;
    };
    let pg = pg_inst.wait_ready().await;
    let pg2 = connect_url(&pg_inst.url()).await;

    let bg_srv = Server::in_memory().expect("start bloodgres");
    let bg = connect_url(&bg_srv.url("postgres")).await;
    let bg2 = connect_url(&bg_srv.url("postgres")).await;

    let mut diffs = Vec::new();

    // Phase 14: Rules, updatable views, ALTER TABLE, MERGE extensions
    check_parity(&pg, &bg, &[
        "CREATE TABLE p14_t (id int PRIMARY KEY, name text, qty int DEFAULT 0)",
        "CREATE TABLE p14_log (info text)",
        "CREATE RULE p14_ins_log AS ON INSERT TO p14_t DO ALSO INSERT INTO p14_log VALUES (NEW.name)",
        "INSERT INTO p14_t VALUES (1, 'a', 10), (2, 'b', 20)",
        "SELECT info FROM p14_log ORDER BY info",
        "CREATE VIEW p14_v AS SELECT id, name, qty FROM p14_t",
        "CREATE RULE p14_v_ins AS ON INSERT TO p14_v DO INSTEAD INSERT INTO p14_t VALUES (NEW.id, NEW.name, NEW.qty)",
        "INSERT INTO p14_v VALUES (3, 'c', 5)",
        "SELECT id, name, qty FROM p14_t ORDER BY id",
        "CREATE TABLE p14_src (id int, name text, qty int)",
        "INSERT INTO p14_src VALUES (2, 'b2', 25), (5, 'e', 50)",
        // MERGE on table with rules must fail 0A000 in both PG18 and Bloodgres
        "MERGE INTO p14_t t USING p14_src s ON t.id = s.id WHEN MATCHED THEN UPDATE SET name = s.name, qty = s.qty",
        // MERGE on plain table
        "CREATE TABLE p14_m (id int PRIMARY KEY, name text, qty int)",
        "INSERT INTO p14_m VALUES (1, 'a', 10), (2, 'b', 20)",
        "MERGE INTO p14_m t USING p14_src s ON t.id = s.id WHEN MATCHED THEN UPDATE SET name = s.name, qty = s.qty WHEN NOT MATCHED THEN INSERT (id, name, qty) VALUES (s.id, s.name, s.qty)",
        "SELECT id, name, qty FROM p14_m ORDER BY id",
    ], &mut diffs).await;

    // Phase 15: Additional built-in types (money, bit/varbit, macaddr, geometric)
    check_parity(&pg, &bg, &[
        "SELECT '$12.50'::money + '$3.25'::money",
        "SELECT B'1010' & B'1100', B'1010' | B'1100', B'1010' # B'1100', ~B'1010', bit_length(B'10101')",
        "SELECT '08:00:2b:01:02:03'::macaddr, trunc('08:00:2b:01:02:03'::macaddr)",
        "SELECT point(1, 2) + point(3, 4), circle(point(0, 0), 5) @> point(3, 4), box(point(0,0), point(2,2)) && box(point(1,1), point(3,3))",
    ], &mut diffs).await;

    // Phase 16: Domains, composite types, custom ranges, multiranges
    check_parity(&pg, &bg, &[
        "CREATE DOMAIN pos_int AS int CHECK (VALUE > 0)",
        "CREATE TABLE p16_d (v pos_int)",
        "INSERT INTO p16_d VALUES (7)",
        "INSERT INTO p16_d VALUES (-2)",
        "SELECT v FROM p16_d",
        "CREATE TYPE pair_ty AS (a int, b text)",
        "SELECT (ROW(42, 'hi')::pair_ty).a, (ROW(42, 'hi')::pair_ty).b",
        "CREATE TYPE float8range AS RANGE (subtype = float8)",
        "SELECT '[1.5, 4.5)'::float8range @> 2.0::float8, '[1.5, 4.5)'::float8range && '[4.0, 6.0)'::float8range",
        "SELECT '{[1,3),[5,8)}'::int4multirange @> 6, '{[1,3),[5,8)}'::int4multirange @> 4",
    ], &mut diffs).await;

    // Phase 17: INSTEAD OF triggers, transition tables, PL/pgSQL SRFs, named/VARIADIC args, PROCEDURE/CALL, contrib extensions
    check_parity(&pg, &bg, &[
        "CREATE TABLE p17_base (id int PRIMARY KEY, v text)",
        "CREATE VIEW p17_v AS SELECT id, v FROM p17_base",
        "CREATE FUNCTION p17_iof() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF TG_OP = 'INSERT' THEN INSERT INTO p17_base VALUES (NEW.id, upper(NEW.v)); RETURN NEW; END IF; RETURN NULL; END; $$",
        "CREATE TRIGGER p17_trg INSTEAD OF INSERT ON p17_v FOR EACH ROW EXECUTE FUNCTION p17_iof()",
        "INSERT INTO p17_v VALUES (1, 'hello') RETURNING id, v",
        "SELECT id, v FROM p17_base",
        "CREATE FUNCTION p17_srf(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$ DECLARE i int; BEGIN FOR i IN 1..n LOOP RETURN NEXT i * 10; END LOOP; END; $$",
        "SELECT x FROM p17_srf(3) AS x ORDER BY x",
        "CREATE FUNCTION p17_add(a int, b int DEFAULT 5) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END; $$",
        "SELECT p17_add(b => 20, a => 3), p17_add(a => 7)",
        "CREATE PROCEDURE p17_inc(INOUT x int, delta int) LANGUAGE plpgsql AS $$ BEGIN x := x + delta; END; $$",
        "CALL p17_inc(10, 4)",
        "CREATE EXTENSION citext",
        "SELECT 'Hello'::citext = 'hello'::citext, 'abc'::citext < 'DEF'::citext",
        "CREATE EXTENSION pgcrypto",
        "SELECT encode(digest('hello', 'sha256'), 'hex'), encode(hmac('data', 'key', 'sha256'), 'hex')",
        "CREATE EXTENSION hstore",
        "SELECT ('a=>1, b=>2'::hstore -> 'a'), (('a=>1, b=>2'::hstore) ? 'b'), ((('a=>1'::hstore) || ('b=>2'::hstore)) - 'a'::text)::text",
        "CREATE EXTENSION ltree",
        "SELECT 'a.b.c'::ltree <@ 'a.b'::ltree, 'a.b.c'::ltree ~ 'a.*.c'::lquery, nlevel('a.b.c'::ltree), subpath('a.b.c.d'::ltree, 1, 2)::text",
    ], &mut diffs).await;

    // Phase 18: Large Objects + Two-Phase Commit
    check_parity(&pg, &bg, &[
        "SELECT lo_create(55001)",
        "SELECT lo_put(55001, 0, 'hello world'::bytea)",
        "SELECT convert_from(lo_get(55001), 'UTF8'), convert_from(lo_get(55001, 6, 5), 'UTF8')",
        "SELECT lo_unlink(55001)",
        "SELECT lo_get(55001)",
        "CREATE TABLE p18_2pc (id int PRIMARY KEY, bal int)",
        "INSERT INTO p18_2pc VALUES (1, 100)",
        "BEGIN",
        "UPDATE p18_2pc SET bal = 250 WHERE id = 1",
        "INSERT INTO p18_2pc VALUES (2, 500)",
        "PREPARE TRANSACTION 'oracle_gid_1'",
    ], &mut diffs).await;

    // Cross-session visibility before & after COMMIT PREPARED
    check_parity(&pg2, &bg2, &[
        "SELECT gid, owner, database FROM pg_prepared_xacts WHERE gid = 'oracle_gid_1'",
        "SELECT id, bal FROM p18_2pc ORDER BY id",
        "COMMIT PREPARED 'oracle_gid_1'",
        "SELECT count(*) FROM pg_prepared_xacts WHERE gid = 'oracle_gid_1'",
        "SELECT id, bal FROM p18_2pc ORDER BY id",
    ], &mut diffs).await;

    // ROLLBACK PREPARED parity
    check_parity(&pg, &bg, &[
        "BEGIN",
        "DELETE FROM p18_2pc WHERE id = 1",
        "PREPARE TRANSACTION 'oracle_gid_2'",
    ], &mut diffs).await;
    check_parity(&pg2, &bg2, &[
        "ROLLBACK PREPARED 'oracle_gid_2'",
        "SELECT id, bal FROM p18_2pc ORDER BY id",
        "COMMIT PREPARED 'oracle_gid_nonexistent'",
    ], &mut diffs).await;

    assert!(
        diffs.is_empty(),
        "PG18 vs Bloodgres differential oracle found {} mismatch(es):\n\n{}",
        diffs.len(),
        diffs.join("\n\n")
    );
}
