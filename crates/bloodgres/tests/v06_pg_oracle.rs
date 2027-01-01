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
        self.url_for_user("postgres")
    }

    fn url_for_user(&self, user: &str) -> String {
        format!("postgres://{user}@127.0.0.1:{}/postgres?sslmode=disable", self.port)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg18_differential_oracle_v061_issues_11_12_14() {
    let Some(pg_inst) = Pg18Instance::try_start() else {
        eprintln!(
            "skipping PG18 differential oracle (v0.6.1 #11/#12/#14): neither /usr/lib/postgresql/18/bin/postgres nor Docker image {PG18_DOCKER_IMAGE} is available"
        );
        return;
    };
    let pg = pg_inst.wait_ready().await;

    let bg_srv = Server::in_memory().expect("start bloodgres");
    let bg = connect_url(&bg_srv.url("postgres")).await;

    let mut diffs = Vec::new();

    // -------------------------------------------------------------------------
    // Issue #11: Schema, extension, and FDW/SERVER/USER MAPPING privilege checks
    // -------------------------------------------------------------------------
    check_parity(
        &pg,
        &bg,
        &[
            "CREATE ROLE plain LOGIN",
            "CREATE ROLE srv_own LOGIN",
        ],
        &mut diffs,
    )
    .await;

    let pg_plain = connect_url(&pg_inst.url_for_user("plain")).await;
    let bg_plain = connect_url(&bg_srv.url_for_user("plain", "postgres")).await;
    let pg_srv_own = connect_url(&pg_inst.url_for_user("srv_own")).await;
    let bg_srv_own = connect_url(&bg_srv.url_for_user("srv_own", "postgres")).await;

    // Non-superuser `plain` must be denied 42501 on CREATE SCHEMA and CREATE EXTENSION
    check_parity(
        &pg_plain,
        &bg_plain,
        &[
            "CREATE SCHEMA extra",
            "CREATE SCHEMA IF NOT EXISTS extra",
            "CREATE EXTENSION pgcrypto",
            "CREATE EXTENSION file_fdw",
            "CREATE EXTENSION vector",
        ],
        &mut diffs,
    )
    .await;

    // Superuser creates FDWs & servers, transfers one server to non-superuser `srv_own`
    check_parity(
        &pg,
        &bg,
        &[
            "CREATE EXTENSION file_fdw",
            "CREATE FOREIGN DATA WRAPPER dummy_fdw",
            "CREATE SERVER fsrv FOREIGN DATA WRAPPER file_fdw",
            "CREATE SERVER dsrv FOREIGN DATA WRAPPER dummy_fdw",
            "ALTER SERVER dsrv OWNER TO srv_own",
        ],
        &mut diffs,
    )
    .await;

    // Non-superuser `plain` denied 42501 on FDW, SERVER, USER MAPPING, and DROP EXTENSION DDL;
    // already-installed extension checks (IF NOT EXISTS skip, 42710 duplicate, 0A000 unknown) match PG 18.7
    check_parity(
        &pg_plain,
        &bg_plain,
        &[
            "CREATE EXTENSION IF NOT EXISTS file_fdw",
            "CREATE EXTENSION file_fdw",
            "CREATE EXTENSION IF NOT EXISTS nosuch",
            "DROP EXTENSION file_fdw",
            "CREATE FOREIGN DATA WRAPPER plain_fdw",
            "CREATE SERVER plain_srv FOREIGN DATA WRAPPER file_fdw",
            "CREATE SERVER plain_dsrv FOREIGN DATA WRAPPER dummy_fdw",
            "ALTER SERVER fsrv VERSION '2.0'",
            "DROP SERVER fsrv",
            "CREATE USER MAPPING FOR current_user SERVER fsrv OPTIONS (user 'x')",
            "CREATE USER MAPPING FOR current_user SERVER dsrv OPTIONS (user 'x')",
        ],
        &mut diffs,
    )
    .await;

    // Server owner `srv_own` can manage user mappings on `dsrv`, not on `fsrv`
    check_parity(
        &pg_srv_own,
        &bg_srv_own,
        &[
            "CREATE USER MAPPING FOR current_user SERVER dsrv OPTIONS (user 'own_secret')",
            "CREATE USER MAPPING FOR public SERVER dsrv OPTIONS (user 'pub_opt')",
            "CREATE USER MAPPING FOR current_user SERVER fsrv OPTIONS (user 'denied')",
        ],
        &mut diffs,
    )
    .await;

    // Superuser adds mappings for `postgres` and `plain` on `dsrv`
    check_parity(
        &pg,
        &bg,
        &[
            "CREATE USER MAPPING FOR postgres SERVER dsrv OPTIONS (user 'pg_secret')",
            "CREATE USER MAPPING FOR plain SERVER dsrv OPTIONS (user 'plain_secret')",
        ],
        &mut diffs,
    )
    .await;

    // `pg_user_mappings` option masking parity:
    // - non-superuser server owner sees own + public options, masks other users' options to NULL
    // - non-superuser without USAGE on server sees all options masked to NULL
    // - superuser sees all options unmasked
    let um_query = "SELECT usename, coalesce(umoptions::text, 'MASKED') FROM pg_user_mappings WHERE srvname = 'dsrv' ORDER BY usename";
    check_parity(&pg_srv_own, &bg_srv_own, &[um_query], &mut diffs).await;
    check_parity(&pg_plain, &bg_plain, &[um_query], &mut diffs).await;
    check_parity(&pg, &bg, &[um_query], &mut diffs).await;

    // -------------------------------------------------------------------------
    // Issue #12: Regex bracket escapes (\x, \u) & POSIX classes (cntrl/graph/print)
    // -------------------------------------------------------------------------
    check_parity(
        &pg,
        &bg,
        &[
            r"SELECT 'A' ~ '\x41', 'A' ~ '[\x41]', 'x' ~ '[\x41]', '4' ~ '[\x41]', '1' ~ '[\x41]'",
            "SELECT 'Sketch map' ~ '[\\x01-\\x1f]', 'Sketch map' !~ '[\\x01-\\x1f]', '\x01' ~ '[\\x01-\\x1f]', '\x1f' ~ '[\\x01-\\x1f]', ' ' ~ '[\\x01-\\x1f]'",
            r"SELECT 'A' ~ '[\u0041]', 'M' ~ '[\u0041-\u005a]', 'm' ~ '[\u0041-\u005a]', 'é' ~ '[\u00e9]'",
            "SELECT 'x' ~ '[[:cntrl:]]', E'\\t' ~ '[[:cntrl:]]', '\x01' ~ '[[:cntrl:]]', '\x1f' ~ '[[:cntrl:]]', ' ' ~ '[[:cntrl:]]'",
            "SELECT 'x' ~ '[[:graph:]]', '!' ~ '[[:graph:]]', '~' ~ '[[:graph:]]', ' ' ~ '[[:graph:]]', E'\\t' ~ '[[:graph:]]', '\x01' ~ '[[:graph:]]'",
            "SELECT 'x' ~ '[[:print:]]', ' ' ~ '[[:print:]]', '~' ~ '[[:print:]]', E'\\t' ~ '[[:print:]]', '\x01' ~ '[[:print:]]', '\x1f' ~ '[[:print:]]'",
            "SELECT 'a' ~ '[^\\x01-\\x1f]', '\x01' ~ '[^\\x01-\\x1f]', 'a' ~ '[^[:cntrl:]]', E'\\t' ~ '[^[:cntrl:]]'",
            r"SELECT 'a' ~* '[\x41]', 'm' ~* '[\x41-\x5a]'",
            "SELECT regexp_replace('a\x01b\x1fc', '[\\x01-\\x1f]', '', 'g'), regexp_replace('a b\x01c', '[^[:graph:]]', '.', 'g'), regexp_replace('a b\x01c', '[^[:print:]]', '.', 'g')",
            r"CREATE TABLE i12_docs (id int PRIMARY KEY, title text CHECK (title !~ '[\x01-\x1f]'))",
            "INSERT INTO i12_docs VALUES (1, 'Sketch map')",
            "INSERT INTO i12_docs VALUES (2, 'Clean ASCII 0x20 ~!')",
            "INSERT INTO i12_docs VALUES (3, 'bad\x01title')",
            r"INSERT INTO i12_docs VALUES (4, E'bad\ttitle')",
            "INSERT INTO i12_docs VALUES (5, 'bad\x1ftitle')",
            r"INSERT INTO i12_docs VALUES (6, E'bad\ntitle')",
            "SELECT id, title FROM i12_docs ORDER BY id",
        ],
        &mut diffs,
    )
    .await;

    // -------------------------------------------------------------------------
    // Issue #14: SQL-standard POSITION(substring IN string)
    // -------------------------------------------------------------------------
    check_parity(
        &pg,
        &bg,
        &[
            "SELECT position('b' IN 'abc')",
            "SELECT position(',' || 'b' || ',' IN ',' || 'a,b,c' || ','), position(',' || 'b' || ',' IN ',' || 'a,b,c' || ',') > 0",
            "CREATE TABLE i14_tags (id int PRIMARY KEY, tags text)",
            "INSERT INTO i14_tags VALUES (1, 'a,b'), (2, 'a,c')",
            "UPDATE i14_tags SET tags = CASE WHEN position(',' || 'b' || ',' IN ',' || tags || ',') > 0 THEN tags ELSE tags || ',b' END",
            "SELECT id, tags FROM i14_tags ORDER BY id",
            "SELECT position('é' IN 'aéb'), position('b' IN 'aéb'), position('😀' IN 'a😀b'), position('b' IN 'a😀b'), position('世界' IN '你好世界!')",
            "SELECT position(NULL IN 'abc'), position('a' IN NULL), position(NULL IN NULL)",
            "SELECT position('' IN 'abc'), position('' IN ''), position('a' IN ''), position('z' IN 'abc'), position('a' IN 'abc'), position('c' IN 'abc')",
            "SELECT pg_typeof(position('b' IN 'abc')), pg_catalog.position('abc', 'b'), \"position\"('abc', 'b')",
            "SELECT position(CASE WHEN true THEN 'b' ELSE 'c' END IN 'abc'), position((SELECT 'b') IN 'abc'), position(b'10' IN b'0101')",
            // Syntax errors (42601)
            "SELECT position('b')",
            "SELECT position('b', 'abc')",
            "SELECT position()",
            "SELECT position('b' IN)",
            "SELECT pg_catalog.position('b' IN 'abc')",
            "SELECT \"position\"('b' IN 'abc')",
            // Type mismatch & undefined function errors (42883)
            "SELECT position(1 IN '123')",
            "SELECT position('1' IN 123)",
            "SELECT position(true IN 'true')",
            "SELECT public.position('abc', 'b')",
        ],
        &mut diffs,
    )
    .await;

    assert!(
        diffs.is_empty(),
        "PG18 vs Bloodgres differential oracle (v0.6.1 #11/#12/#14) found {} mismatch(es):\n\n{}",
        diffs.len(),
        diffs.join("\n\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg18_differential_oracle_v062_issues_15_16_17_and_p0s() {
    let Some(pg_inst) = Pg18Instance::try_start() else {
        eprintln!(
            "skipping PG18 differential oracle (v0.6.2): neither /usr/lib/postgresql/18/bin/postgres nor Docker image {PG18_DOCKER_IMAGE} is available"
        );
        return;
    };
    let pg = pg_inst.wait_ready().await;

    let bg_srv = Server::in_memory().expect("start bloodgres");
    let bg = connect_url(&bg_srv.url("postgres")).await;

    let mut diffs = Vec::new();

    // -------------------------------------------------------------------------
    // Issue #15: Ordered-set aggregates (percentile_cont, percentile_disc, mode)
    // -------------------------------------------------------------------------
    check_parity(
        &pg,
        &bg,
        &[
            "CREATE TABLE i15 (grp text, v int)",
            "INSERT INTO i15 VALUES ('a', 10), ('a', 20), ('a', 30), ('a', 40), ('a', NULL), ('b', 5), ('b', 5), ('b', 15), ('b', 25)",
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY v) FROM i15",
            "SELECT percentile_cont(0.25) WITHIN GROUP (ORDER BY v), percentile_cont(0.75) WITHIN GROUP (ORDER BY v) FROM i15",
            "SELECT pg_typeof(percentile_cont(ARRAY[0.0, 0.25, 0.5, 0.75, 1.0]) WITHIN GROUP (ORDER BY v)), (percentile_cont(ARRAY[0.0, 0.25, 0.5, 0.75, 1.0]) WITHIN GROUP (ORDER BY v))[2], (percentile_cont(ARRAY[0.0, 0.25, 0.5, 0.75, 1.0]) WITHIN GROUP (ORDER BY v))[3], (percentile_cont(ARRAY[0.0, 0.25, 0.5, 0.75, 1.0]) WITHIN GROUP (ORDER BY v))[4] FROM i15",
            "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY v), percentile_disc(ARRAY[0.25, 0.5, 0.75]) WITHIN GROUP (ORDER BY v) FROM i15",
            "SELECT mode() WITHIN GROUP (ORDER BY v) FROM i15",
            "SELECT grp, (percentile_cont(0.5) WITHIN GROUP (ORDER BY v))::numeric, percentile_disc(0.5) WITHIN GROUP (ORDER BY v), mode() WITHIN GROUP (ORDER BY v) FROM i15 GROUP BY grp ORDER BY grp",
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY v) FILTER (WHERE v >= 20), mode() WITHIN GROUP (ORDER BY v) FILTER (WHERE grp = 'b') FROM i15",
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY v), percentile_disc(0.5) WITHIN GROUP (ORDER BY v), mode() WITHIN GROUP (ORDER BY v) FROM i15 WHERE false",
            "SELECT percentile_cont(1.5) WITHIN GROUP (ORDER BY v) FROM i15",
            "SELECT percentile_disc(-0.1) WITHIN GROUP (ORDER BY v) FROM i15",
        ],
        &mut diffs,
    )
    .await;

    // -------------------------------------------------------------------------
    // Issue #16: Size functions (pg_database_size, pg_*_size, pg_size_pretty/bytes)
    // -------------------------------------------------------------------------
    check_parity(
        &pg,
        &bg,
        &[
            "CREATE TABLE i16_t (id int PRIMARY KEY, body text)",
            "INSERT INTO i16_t VALUES (1, repeat('x', 500)), (2, repeat('y', 500))",
            "SELECT pg_size_pretty(0::bigint), pg_size_pretty(1024::bigint), pg_size_pretty(1048576::bigint), pg_size_pretty(-2048::bigint), pg_size_pretty(NULL::bigint)",
            "SELECT pg_size_bytes('512 bytes'), pg_size_bytes('10 kB'), pg_size_bytes('2 MB'), pg_size_bytes('1 GB')",
            "SELECT pg_size_bytes('not_a_size')",
            "SELECT pg_database_size('postgres') > 0, pg_relation_size('i16_t') >= 0, pg_table_size('i16_t') >= 0, pg_total_relation_size('i16_t') >= pg_table_size('i16_t'), pg_indexes_size('i16_t') >= 0, pg_tablespace_size('pg_default') > 0",
            "SELECT pg_typeof(pg_database_size('postgres')), pg_typeof(pg_size_pretty(1024::bigint)), pg_typeof(pg_size_bytes('1 kB'))",
            "SELECT pg_database_size('no_such_db_v062')",
            "SELECT pg_database_size(999999::oid)",
        ],
        &mut diffs,
    )
    .await;

    // -------------------------------------------------------------------------
    // Issue #17 & #19: Schemas, CVE-2018-1058, DB ownership, dotted/cased schemas, GUC/LO auth
    // -------------------------------------------------------------------------
    check_parity(
        &pg,
        &bg,
        &[
            "CREATE ROLE u17 LOGIN",
            "CREATE ROLE u17_owner LOGIN",
        ],
        &mut diffs,
    )
    .await;

    let pg_u17 = connect_url(&pg_inst.url_for_user("u17")).await;
    let bg_u17 = connect_url(&bg_srv.url_for_user("u17", "postgres")).await;

    // Without CREATE on DB or schema public: CVE-2018-1058 blocks CREATE TABLE in public,
    // CREATE SCHEMA fails 42501, ALTER DATABASE SET fails 42501, pg_largeobject fails 42501.
    check_parity(
        &pg_u17,
        &bg_u17,
        &[
            "CREATE TABLE should_fail_pub (id int)",
            "CREATE SCHEMA should_fail_s",
            "ALTER DATABASE postgres SET work_mem = '8MB'",
            "SELECT count(*) FROM pg_largeobject",
        ],
        &mut diffs,
    )
    .await;

    // Grant CREATE ON DATABASE postgres to u17; u17 can now CREATE SCHEMA with inline elements,
    // case-sensitive & dotted schema names, and DROP SCHEMA respects exact case.
    check_parity(
        &pg,
        &bg,
        &["GRANT CREATE ON DATABASE postgres TO u17"],
        &mut diffs,
    )
    .await;

    check_parity(
        &pg_u17,
        &bg_u17,
        &[
            r#"CREATE SCHEMA "CamelS" CREATE TABLE items (id int PRIMARY KEY, label text)"#,
            r#"INSERT INTO "CamelS".items VALUES (1, 'ok')"#,
            r#"SELECT id, label FROM "CamelS".items"#,
            "DROP SCHEMA camels",
            r#"CREATE SCHEMA "dot.ns""#,
            r#"CREATE TABLE "dot.ns".t (x int)"#,
            r#"INSERT INTO "dot.ns".t VALUES (42)"#,
            r#"SELECT x FROM "dot.ns".t"#,
            r#"DROP SCHEMA "dot.ns" CASCADE"#,
        ],
        &mut diffs,
    )
    .await;

    // Extended query protocol search_path resolution & re-planning on SET search_path
    check_parity(
        &pg_u17,
        &bg_u17,
        &[
            r#"CREATE SCHEMA "AltS" CREATE TABLE items (id int PRIMARY KEY, label text)"#,
            r#"INSERT INTO "AltS".items VALUES (1, 'alt')"#,
            r#"SET search_path TO "CamelS""#,
        ],
        &mut diffs,
    )
    .await;
    let pg_ext1: String = pg_u17
        .query_one("SELECT label FROM items WHERE id = $1", &[&1i32])
        .await
        .expect("pg ext1")
        .get(0);
    let bg_ext1: String = bg_u17
        .query_one("SELECT label FROM items WHERE id = $1", &[&1i32])
        .await
        .expect("bg ext1")
        .get(0);
    if bg_ext1 != pg_ext1 {
        diffs.push(format!("Extended search_path #1: Bloodgres={bg_ext1:?}, PG={pg_ext1:?}"));
    }
    check_parity(&pg_u17, &bg_u17, &[r#"SET search_path TO "AltS""#], &mut diffs).await;
    let pg_ext2: String = pg_u17
        .query_one("SELECT label FROM items WHERE id = $1", &[&1i32])
        .await
        .expect("pg ext2")
        .get(0);
    let bg_ext2: String = bg_u17
        .query_one("SELECT label FROM items WHERE id = $1", &[&1i32])
        .await
        .expect("bg ext2")
        .get(0);
    if bg_ext2 != pg_ext2 {
        diffs.push(format!("Extended search_path #2: Bloodgres={bg_ext2:?}, PG={pg_ext2:?}"));
    }

    // -------------------------------------------------------------------------
    // Issues #18, #20, #21: P0 traps, numeric/array/codec & DDL/DML parity
    // -------------------------------------------------------------------------
    check_parity(
        &pg,
        &bg,
        &[
            // Multibyte bit/hex literals (22P02, never trap)
            "SELECT X'é'",
            "SELECT B'é'",
            "SELECT 'é'::bit(4)",
            // Window / SRF inside aggregate
            "SELECT sum(row_number() OVER ()) FROM (VALUES (1)) AS t(x)",
            "SELECT sum(generate_series(1, 2))",
            // int2/int4 overflow (22003) & jagged array concat (2202E) & typed array_agg
            "SELECT 32767::int2 + 1::int2",
            "SELECT 2147483647::int4 + 1::int4",
            "SELECT ARRAY[[1,2]] || ARRAY[3,4,5]",
            "SELECT pg_typeof(array_agg(v)) FROM (VALUES (1::int), (2::int)) AS t(v)",
            // ON UPDATE CASCADE shifted keys (1->10, 2->1, 3->2: no double-cascade)
            "CREATE TABLE p21_p (id int PRIMARY KEY)",
            "CREATE TABLE p21_c (pid int REFERENCES p21_p(id) ON UPDATE CASCADE)",
            "INSERT INTO p21_p VALUES (1), (2), (3)",
            "INSERT INTO p21_c VALUES (1), (2), (3)",
            "UPDATE p21_p SET id = CASE id WHEN 1 THEN 10 WHEN 2 THEN 1 ELSE 2 END",
            "SELECT pid FROM p21_c ORDER BY pid",
            // ONLY on partitioned table & PK DROP NOT NULL
            "CREATE TABLE p21_part (id int) PARTITION BY RANGE (id)",
            "CREATE TABLE p21_part_1 PARTITION OF p21_part FOR VALUES FROM (1) TO (10)",
            "INSERT INTO p21_part VALUES (5)",
            "SELECT count(*) FROM p21_part",
            "SELECT count(*) FROM ONLY p21_part",
            "ALTER TABLE p21_p ALTER COLUMN id DROP NOT NULL",
            // SELECT * view column stability after ADD COLUMN
            "CREATE TABLE p21_vt (a int, b text)",
            "INSERT INTO p21_vt VALUES (1, 'x')",
            "CREATE VIEW p21_v AS SELECT * FROM p21_vt",
            "ALTER TABLE p21_vt ADD COLUMN c int DEFAULT 99",
            "SELECT * FROM p21_v",
            // READ ONLY transaction blocks writes (25006)
            "BEGIN TRANSACTION READ ONLY",
            "INSERT INTO p21_vt VALUES (2, 'y', 0)",
            "ROLLBACK",
        ],
        &mut diffs,
    )
    .await;

    assert!(
        diffs.is_empty(),
        "PG18 vs Bloodgres differential oracle (v0.6.2) found {} mismatch(es):\n\n{}",
        diffs.len(),
        diffs.join("\n\n")
    );
}
