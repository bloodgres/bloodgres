//! Integration tests for GitHub Issue #13: multi-schema `bloodgres dump` and `bloodgres restore --sql`.
//!
//! Covers:
//! 1. Exact Issue #13 reproduction (`public.a` + `other.b` + rows) -> dump -> restore -> query
//!    (plus live PostgreSQL 18 verification via `pgvector/pgvector:pg18`).
//! 2. Full multi-schema object coverage across `public`, `other`, `analytics`, and quoted `"App Data"`:
//!    schemas, owners, collations, enums, composites, ranges, domains, cross-schema types & arrays,
//!    sequences (`OWNED BY`, custom options, serial, identity), tables, cross-schema partitions &
//!    partitioned index `ATTACH PARTITION`, cross-schema `INHERITS` (verifying `FROM ONLY` avoids
//!    row duplication), foreign tables, cross-schema FKs, indexes, functions, procedures, views
//!    (including same-named views across schemas and unqualified view definitions), materialized
//!    views, single- & multi-action rules, cross-schema triggers + disabled triggers, RLS & policies,
//!    schema/table/column/sequence/function grants & revokes, and comments on every object kind.
//! 3. `--schema-only` and `--data-only` across multiple schemas (and combined round-trip restore).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bloodgres::Server;
use tokio_postgres::{Client, NoTls};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("bg-v061-dump-{tag}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn connect(url: &str) -> Client {
    let (client, conn) = tokio_postgres::connect(url, NoTls)
        .await
        .expect("connect to postgres server");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

fn sqlstate(err: &tokio_postgres::Error) -> &str {
    err.code().map(|c| c.code()).unwrap_or("")
}

/// Ephemeral PostgreSQL 18 container (`pgvector/pgvector:pg18`) for live PG 18 parity verification.
struct EphemeralPg18 {
    cid: String,
    port: u16,
}

impl EphemeralPg18 {
    async fn start() -> Option<Self> {
        let has_image = Command::new("docker")
            .args(["image", "inspect", "pgvector/pgvector:pg18"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?
            .success();
        if !has_image {
            eprintln!("skipping live PG 18 check: docker image pgvector/pgvector:pg18 not present");
            return None;
        }
        let out = Command::new("docker")
            .args([
                "run",
                "-d",
                "--rm",
                "-e",
                "POSTGRES_USER=postgres",
                "-e",
                "POSTGRES_HOST_AUTH_METHOD=trust",
                "-p",
                "127.0.0.1:0:5432",
                "pgvector/pgvector:pg18",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            eprintln!(
                "skipping live PG 18 check: docker run failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            return None;
        }
        let cid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let mut pg = Self { cid, port: 0 };
        let port_out = Command::new("docker")
            .args(["port", &pg.cid, "5432"])
            .output()
            .ok()?;
        let port_str = String::from_utf8_lossy(&port_out.stdout);
        pg.port = port_str
            .lines()
            .next()?
            .rsplit(':')
            .next()?
            .trim()
            .parse()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let url = pg.url("postgres");
        loop {
            if let Ok((c, conn)) = tokio_postgres::connect(&url, NoTls).await {
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                if let Ok(row) = c
                    .query_one("SELECT current_setting('server_version_num')::int", &[])
                    .await
                {
                    let ver_num: i32 = row.get(0);
                    assert!(
                        ver_num >= 180_000,
                        "expected PostgreSQL 18+, got server_version_num={ver_num}"
                    );
                    return Some(pg);
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    fn url(&self, db: &str) -> String {
        format!("postgres://postgres@127.0.0.1:{}/{db}", self.port)
    }

    fn psql_load(&self, db: &str, sql: &str) -> Result<(), String> {
        let mut child = Command::new("docker")
            .args([
                "exec",
                "-i",
                &self.cid,
                "psql",
                "-v",
                "ON_ERROR_STOP=1",
                "-U",
                "postgres",
                "-d",
                db,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn docker exec psql: {e}"))?;
        let mut stdin = child.stdin.take().unwrap();
        let (write_res, out_res) = std::thread::scope(|s| {
            let writer = s.spawn(move || {
                let res = stdin.write_all(sql.as_bytes());
                drop(stdin);
                res
            });
            let out = child.wait_with_output();
            (writer.join().expect("stdin writer thread panicked"), out)
        });
        write_res.map_err(|e| format!("write sql to psql stdin: {e}"))?;
        let out = out_res.map_err(|e| format!("wait docker exec psql: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "psql exited with {:?}\nstderr:\n{}\nstdout:\n{}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            ))
        }
    }
}

impl Drop for EphemeralPg18 {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.cid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn run_bloodgres_dump(dir: &Path, db: &str, extra_args: &[&str], out_file: &Path) -> String {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let out = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(dir)
        .args(["--db", db])
        .args(extra_args)
        .arg("--out")
        .arg(out_file)
        .output()
        .expect("run bloodgres dump");
    assert!(
        out.status.success(),
        "bloodgres dump failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::read_to_string(out_file).expect("read dump sql")
}

fn run_bloodgres_restore_sql(sql_file: &Path, dir: &Path, db: &str) {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let out = Command::new(bin)
        .args(["restore", "--sql"])
        .arg(sql_file)
        .args(["--dir"])
        .arg(dir)
        .args(["--db", db])
        .output()
        .expect("run bloodgres restore --sql");
    assert!(
        out.status.success(),
        "bloodgres restore --sql failed:\nstderr: {}\nSQL:\n{}",
        String::from_utf8_lossy(&out.stderr),
        fs::read_to_string(sql_file).unwrap_or_default()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue13_exact_repro_dump_and_restore() {
    let scratch = Scratch::new("issue13");
    let src_dir = scratch.path("src");
    let dst_dir = scratch.path("dst");
    let dump1 = scratch.path("app1.sql");
    let dump2 = scratch.path("app2.sql");

    // 1. Seed exact Issue #13 repro into database `app`.
    {
        let srv = Server::open(&src_dir).expect("open src");
        let c = connect(&srv.url("app")).await;
        c.batch_execute(
            "CREATE TABLE public.a (t text);
             INSERT INTO public.a VALUES ('in public');
             CREATE SCHEMA other;
             CREATE TABLE other.b (t text);
             INSERT INTO other.b VALUES ('in other');",
        )
        .await
        .expect("seed issue 13 repro");
        srv.checkpoint().expect("checkpoint src");
    }

    // 2. Dump deterministically and assert schema, table, and row contents.
    let sql1 = run_bloodgres_dump(&src_dir, "app", &[], &dump1);
    let sql2 = run_bloodgres_dump(&src_dir, "app", &[], &dump2);
    assert_eq!(sql1, sql2, "bloodgres dump must be deterministic");

    assert!(
        sql1.contains("CREATE SCHEMA other;"),
        "dump missing CREATE SCHEMA other:\n{sql1}"
    );
    assert!(
        sql1.contains("CREATE TABLE public.a"),
        "dump missing public.a:\n{sql1}"
    );
    assert!(
        sql1.contains("CREATE TABLE other.b"),
        "dump missing other.b:\n{sql1}"
    );
    assert!(
        sql1.contains("COPY other.b"),
        "dump missing COPY other.b:\n{sql1}"
    );
    assert!(
        sql1.contains("in public") && sql1.contains("in other"),
        "dump missing row data:\n{sql1}"
    );

    // 3. Restore into a fresh directory and query both tables.
    run_bloodgres_restore_sql(&dump1, &dst_dir, "app");
    {
        let srv = Server::open(&dst_dir).expect("open restored dst");
        let c = connect(&srv.url("app")).await;
        let a_rows: Vec<String> = c
            .query("SELECT t FROM public.a", &[])
            .await
            .expect("query public.a")
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        let b_rows: Vec<String> = c
            .query("SELECT t FROM other.b", &[])
            .await
            .expect("query other.b")
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(a_rows, vec!["in public"]);
        assert_eq!(b_rows, vec!["in other"]);
    }

    // 4. Verify live PostgreSQL 18 loads the exact dump cleanly with 100% parity.
    if let Some(pg) = EphemeralPg18::start().await {
        let admin = connect(&pg.url("postgres")).await;
        admin
            .batch_execute("CREATE DATABASE app")
            .await
            .expect("create app db on pg18");
        drop(admin);

        pg.psql_load("app", &sql1)
            .unwrap_or_else(|e| panic!("PG 18 psql failed on issue #13 dump: {e}\nSQL:\n{sql1}"));

        let pg_c = connect(&pg.url("app")).await;
        let pg_a: String = pg_c
            .query_one("SELECT t FROM public.a", &[])
            .await
            .expect("pg18 public.a")
            .get(0);
        let pg_b: String = pg_c
            .query_one("SELECT t FROM other.b", &[])
            .await
            .expect("pg18 other.b")
            .get(0);
        assert_eq!(pg_a, "in public");
        assert_eq!(pg_b, "in other");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_schema_full_object_roundtrip() {
    let scratch = Scratch::new("full-schemas");
    let src_dir = scratch.path("src");
    let dst_dir = scratch.path("dst");
    let dump1 = scratch.path("full1.sql");
    let dump2 = scratch.path("full2.sql");

    // 1. Seed a comprehensive multi-schema database spanning `public`, `other`, `analytics`,
    //    and a quoted schema with spaces and mixed case (`"App Data"`).
    {
        let srv = Server::open(&src_dir).expect("open src");
        let c = connect(&srv.url("app")).await;
        c.batch_execute(
            r#"
            CREATE EXTENSION IF NOT EXISTS memory_fdw;

            CREATE ROLE schema_owner LOGIN;
            CREATE ROLE app_group NOLOGIN;
            CREATE ROLE app_reader LOGIN;
            GRANT app_group TO app_reader;

            CREATE SCHEMA other;
            ALTER SCHEMA other OWNER TO schema_owner;
            CREATE SCHEMA analytics;
            CREATE SCHEMA "App Data";

            -- Collation in non-public schema
            CREATE COLLATION other.ci_coll (provider = icu, locale = 'und-u-ks-level2', deterministic = false);

            -- Enums, composites, ranges, domains in non-public and quoted schemas
            CREATE TYPE other.order_state AS ENUM ('new', 'paid', 'done');
            CREATE TYPE "App Data"."Priority" AS ENUM ('low', 'high');
            CREATE TYPE other.money_amt AS (cents bigint, currency text);
            CREATE TYPE other.float_range AS RANGE (SUBTYPE = double precision);
            CREATE DOMAIN other.pos_int AS integer CHECK (VALUE > 0);
            CREATE DOMAIN other.nn_code AS text NOT NULL CHECK (length(VALUE) > 0);
            CREATE DOMAIN analytics.big_pos AS other.pos_int CHECK (VALUE >= 10);

            -- Foreign server + user mapping + foreign table in non-public schema
            CREATE SERVER mem_srv FOREIGN DATA WRAPPER memory_fdw OPTIONS (mode 'rw');
            CREATE USER MAPPING FOR app_reader SERVER mem_srv OPTIONS (tag 'reader');
            CREATE FOREIGN TABLE other.ext_notes (
                id integer NOT NULL,
                body text
            ) SERVER mem_srv OPTIONS (table_name 'notes');

            -- Sequences across schemas (custom options, OWNED BY, cross-schema default)
            CREATE SEQUENCE other.inv_seq START WITH 500 INCREMENT BY 5 CACHE 2;
            SELECT nextval('other.inv_seq'), nextval('other.inv_seq');
            CREATE SEQUENCE other.owned_seq START WITH 10;

            -- Same-named tables in three schemas to verify zero cross-schema collisions
            CREATE TABLE public.items (id serial PRIMARY KEY, label text NOT NULL);
            CREATE TABLE other.items (id serial PRIMARY KEY, label text COLLATE other.ci_coll NOT NULL);
            CREATE TABLE "App Data".items (
                id bigserial PRIMARY KEY,
                prio "App Data"."Priority" NOT NULL DEFAULT 'low',
                note text
            );

            INSERT INTO public.items (label) VALUES ('pub-item');
            INSERT INTO other.items (label) VALUES ('Other-Item');
            INSERT INTO "App Data".items (prio, note) VALUES ('high', 'quoted-schema-row');

            -- Core orders table in `other` using enum, domain, composite, range, enum array, identity
            CREATE TABLE other.orders (
                id integer GENERATED ALWAYS AS IDENTITY (START WITH 100) PRIMARY KEY,
                code other.nn_code NOT NULL UNIQUE,
                state other.order_state NOT NULL DEFAULT 'new',
                qtys other.pos_int[] NOT NULL,
                qty other.pos_int NOT NULL,
                amt other.money_amt,
                band other.float_range,
                seq_tag bigint NOT NULL DEFAULT nextval('other.owned_seq')
            );
            ALTER SEQUENCE other.owned_seq OWNED BY other.orders.seq_tag;
            CREATE INDEX idx_other_orders_lower_code ON other.orders (lower(code));
            CREATE INDEX idx_other_orders_paid ON other.orders (qty) WHERE (state = 'paid');

            -- Cross-schema FK + cross-schema sequence default
            CREATE TABLE analytics.order_lines (
                id bigserial PRIMARY KEY,
                order_id integer NOT NULL REFERENCES other.orders(id) ON DELETE CASCADE,
                inv_no bigint NOT NULL DEFAULT nextval('other.inv_seq'),
                weight analytics.big_pos NOT NULL
            );

            -- Quoted schema + quoted table with cross-schema FK to `other.orders`
            CREATE TABLE "App Data"."My Orders" (
                id serial PRIMARY KEY,
                ref_order integer NOT NULL REFERENCES other.orders(id),
                prio "App Data"."Priority" NOT NULL DEFAULT 'low'
            );
            CREATE INDEX "My Orders_prio_idx" ON "App Data"."My Orders" (prio);

            -- Cross-schema declarative partitioning + partitioned index ATTACH PARTITION
            CREATE TABLE other.events (
                id integer NOT NULL,
                day date NOT NULL,
                tag text NOT NULL
            ) PARTITION BY RANGE (day);
            CREATE TABLE other.events_2025 PARTITION OF other.events
                FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
            CREATE TABLE analytics.events_2026 PARTITION OF other.events
                FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
            CREATE INDEX idx_events_tag ON ONLY other.events (tag);
            CREATE INDEX idx_events_2025_tag ON other.events_2025 (tag);
            CREATE INDEX idx_events_2026_tag ON analytics.events_2026 (tag);
            ALTER INDEX other.idx_events_tag ATTACH PARTITION other.idx_events_2025_tag;
            ALTER INDEX other.idx_events_tag ATTACH PARTITION analytics.idx_events_2026_tag;
            INSERT INTO other.events VALUES
                (1, '2025-06-15', 'alpha'),
                (2, '2026-03-20', 'beta');

            -- Cross-schema table INHERITS (parent + child each hold own rows)
            CREATE TABLE other.base_log (
                id integer NOT NULL,
                msg text NOT NULL CHECK (length(msg) > 0)
            );
            CREATE TABLE analytics.child_log (
                severity text NOT NULL
            ) INHERITS (other.base_log);
            INSERT INTO other.base_log VALUES (1, 'parent-only');
            INSERT INTO analytics.child_log VALUES (2, 'child-row', 'warn');

            -- Functions, procedures, triggers (cross-schema & disabled)
            CREATE TABLE other.trig_log (id serial PRIMARY KEY, ref_id integer NOT NULL);
            CREATE TABLE other.rule_log (val integer NOT NULL);
            CREATE TABLE other.multi_src (id integer NOT NULL);

            CREATE FUNCTION other.bump_val(x other.pos_int) RETURNS integer
                LANGUAGE sql IMMUTABLE AS $$ SELECT x::integer + 10 $$;
            CREATE FUNCTION "App Data".fmt_tag(t text) RETURNS text
                LANGUAGE sql IMMUTABLE AS $$ SELECT '[' || t || ']' $$;
            CREATE PROCEDURE other.noop_proc(x integer)
                LANGUAGE plpgsql AS $$ BEGIN END; $$;
            CREATE FUNCTION other.on_line_ins() RETURNS trigger
                LANGUAGE plpgsql SECURITY DEFINER AS $$
            BEGIN
                INSERT INTO other.trig_log (ref_id) VALUES (NEW.order_id);
                RETURN NEW;
            END;
            $$;
            CREATE FUNCTION other.on_disabled_noop() RETURNS trigger
                LANGUAGE plpgsql AS $$
            BEGIN
                INSERT INTO other.trig_log (ref_id) VALUES (-999);
                RETURN NEW;
            END;
            $$;

            CREATE TRIGGER trg_analytics_line AFTER INSERT ON analytics.order_lines
                FOR EACH ROW EXECUTE FUNCTION other.on_line_ins();
            CREATE TRIGGER trg_disabled AFTER INSERT ON analytics.order_lines
                FOR EACH ROW EXECUTE FUNCTION other.on_disabled_noop();
            ALTER TABLE analytics.order_lines DISABLE TRIGGER trg_disabled;

            -- Insert data AFTER triggers/sequences are set up
            INSERT INTO other.orders (code, state, qtys, qty, amt, band) VALUES
                ('ORD-1', 'paid', ARRAY[1, 2]::other.pos_int[], 3, ROW(1250, 'USD')::other.money_amt, '[1.5, 4.5)'::other.float_range),
                ('ORD-2', 'done', ARRAY[7]::other.pos_int[], 7, ROW(500, 'EUR')::other.money_amt, '[0.0, 1.0]'::other.float_range);
            INSERT INTO analytics.order_lines (order_id, weight) VALUES (100, 12), (101, 25);
            INSERT INTO "App Data"."My Orders" (ref_order, prio) VALUES (100, 'high');

            -- Same-named views in different schemas + cross-schema view + unqualified view body
            CREATE VIEW public.summary AS SELECT id, label FROM public.items;
            CREATE VIEW other.summary AS SELECT id, code, other.bump_val(qty) AS bumped FROM other.orders;
            SET search_path = other;
            CREATE VIEW other.unqual_v AS SELECT id, state FROM orders;
            RESET search_path;
            CREATE VIEW analytics.full_summary AS
                SELECT o.id, o.code, "App Data".fmt_tag(o.code) AS tagged, l.weight
                FROM other.orders o
                JOIN analytics.order_lines l ON l.order_id = o.id;

            -- Populated & unpopulated materialized views in non-public schemas
            CREATE MATERIALIZED VIEW analytics.mv_totals AS
                SELECT order_id, count(*)::bigint AS line_cnt
                FROM analytics.order_lines GROUP BY order_id;
            CREATE UNIQUE INDEX mv_totals_oid_idx ON analytics.mv_totals (order_id);
            CREATE MATERIALIZED VIEW other.mv_unpop AS
                SELECT id, code FROM other.orders WITH NO DATA;

            -- Single-action rule in non-public schema
            CREATE RULE r_single AS ON INSERT TO other.orders
                DO ALSO INSERT INTO other.rule_log VALUES (NEW.id);

            -- RLS & policies in non-public and quoted schemas
            CREATE TABLE other.secret_docs (
                id integer PRIMARY KEY,
                owner text NOT NULL,
                note text NOT NULL
            );
            INSERT INTO other.secret_docs VALUES (1, 'app_reader', 'visible'), (2, 'someone_else', 'hidden');
            ALTER TABLE other.secret_docs ENABLE ROW LEVEL SECURITY;
            CREATE POLICY p_other_own ON other.secret_docs AS PERMISSIVE FOR ALL TO app_group
                USING (owner = current_user) WITH CHECK (owner = current_user);

            CREATE TABLE "App Data"."Private Notes" (
                id integer PRIMARY KEY,
                owner text NOT NULL,
                val text NOT NULL
            );
            INSERT INTO "App Data"."Private Notes" VALUES (1, 'app_reader', 'secret-ok'), (2, 'boss', 'secret-no');
            ALTER TABLE "App Data"."Private Notes" ENABLE ROW LEVEL SECURITY;
            ALTER TABLE "App Data"."Private Notes" FORCE ROW LEVEL SECURITY;
            CREATE POLICY p_quoted_own ON "App Data"."Private Notes" AS PERMISSIVE FOR SELECT TO app_group
                USING (owner = current_user);

            -- Ownership & Grants (schema, table, column, sequence, function)
            ALTER TABLE other.orders OWNER TO schema_owner;
            ALTER TYPE other.order_state OWNER TO schema_owner;
            ALTER DOMAIN other.pos_int OWNER TO schema_owner;
            ALTER FUNCTION other.bump_val(other.pos_int) OWNER TO schema_owner;

            GRANT USAGE ON SCHEMA other TO app_group;
            GRANT USAGE ON SCHEMA analytics TO app_group;
            GRANT USAGE ON SCHEMA "App Data" TO app_group;
            GRANT SELECT ON TABLE other.orders TO app_group;
            GRANT SELECT (id, owner, note) ON TABLE other.secret_docs TO app_group;
            GRANT SELECT ON TABLE "App Data"."Private Notes" TO app_group;
            GRANT USAGE ON SEQUENCE other.inv_seq TO app_group;
            REVOKE ALL ON FUNCTION other.bump_val(other.pos_int) FROM PUBLIC;
            GRANT EXECUTE ON FUNCTION other.bump_val(other.pos_int) TO app_group;

            -- Comments across schemas & object kinds
            COMMENT ON SCHEMA other IS 'business schema';
            COMMENT ON SCHEMA "App Data" IS 'quoted app schema';
            COMMENT ON TABLE other.orders IS 'orders table';
            COMMENT ON COLUMN other.orders.state IS 'order lifecycle state';
            COMMENT ON VIEW other.summary IS 'other summary view';
            COMMENT ON SEQUENCE other.inv_seq IS 'invoice numbering';
            COMMENT ON FUNCTION other.bump_val(other.pos_int) IS 'bumps value';
            COMMENT ON TYPE other.order_state IS 'order state enum';
            COMMENT ON DOMAIN other.pos_int IS 'positive integer';
            COMMENT ON TRIGGER trg_analytics_line ON analytics.order_lines IS 'logs line inserts';
            "#,
        )
        .await
        .expect("seed full multi-schema db");
        // Multi-action rule sent as a single statement (tests paren-aware splitter in restore --sql).
        c.execute(
            "CREATE RULE r_multi AS ON INSERT TO other.multi_src \
             DO ALSO (INSERT INTO other.rule_log VALUES (NEW.id); INSERT INTO other.rule_log VALUES (NEW.id + 1000))",
            &[],
        )
        .await
        .expect("create multi-action rule");
        srv.checkpoint().expect("checkpoint src");
    }

    // 2. Dump deterministically and verify multi-schema DDL structure.
    let sql1 = run_bloodgres_dump(&src_dir, "app", &[], &dump1);
    let sql2 = run_bloodgres_dump(&src_dir, "app", &[], &dump2);
    assert_eq!(sql1, sql2, "multi-schema dump must be deterministic");

    for needle in [
        "CREATE SCHEMA analytics;",
        "CREATE SCHEMA other;",
        "ALTER SCHEMA other OWNER TO \"schema_owner\";",
        "CREATE SCHEMA \"App Data\";",
        "CREATE COLLATION other.ci_coll",
        "CREATE TYPE other.order_state AS ENUM",
        "CREATE TYPE \"App Data\".\"Priority\" AS ENUM",
        "CREATE TYPE other.money_amt AS",
        "CREATE TYPE other.float_range AS RANGE",
        "CREATE DOMAIN other.pos_int AS",
        "CREATE DOMAIN analytics.big_pos AS other.pos_int",
        "CREATE SERVER mem_srv",
        "CREATE FOREIGN TABLE other.ext_notes",
        "CREATE SEQUENCE other.inv_seq",
        "ALTER SEQUENCE other.owned_seq OWNED BY other.orders.\"seq_tag\";",
        "CREATE TABLE analytics.events_2026 PARTITION OF other.events",
        "ALTER INDEX other.idx_events_tag ATTACH PARTITION analytics.idx_events_2026_tag;",
        "INHERITS (other.base_log)",
        "COPY other.orders",
        "COPY \"App Data\".\"My Orders\"",
        "CREATE RULE r_single",
        "CREATE RULE r_multi",
        "ON analytics.order_lines",
        "EXECUTE FUNCTION other.on_line_ins()",
        "DISABLE TRIGGER \"trg_disabled\";",
        "CREATE POLICY \"p_quoted_own\" ON \"App Data\".\"Private Notes\"",
        "GRANT USAGE ON SCHEMA other TO \"app_group\";",
        "GRANT USAGE ON SCHEMA \"App Data\" TO \"app_group\";",
        "COMMENT ON SCHEMA other IS 'business schema';",
        "COMMENT ON SCHEMA \"App Data\" IS 'quoted app schema';",
        "COMMENT ON TABLE other.orders IS 'orders table';",
        "COMMENT ON COLUMN other.orders.\"state\" IS 'order lifecycle state';",
    ] {
        assert!(
            sql1.contains(needle),
            "multi-schema dump missing expected snippet {needle:?}:\n{sql1}"
        );
    }

    // 3. Restore via `bloodgres restore --sql` and verify EVERY object & invariant.
    run_bloodgres_restore_sql(&dump1, &dst_dir, "app");
    {
        let srv = Server::open(&dst_dir).expect("open restored dst");
        let c = connect(&srv.url("app")).await;

        // Same-named tables in all 3 schemas preserved independently
        let pub_lbl: String = c
            .query_one("SELECT label FROM public.items", &[])
            .await
            .expect("public.items")
            .get(0);
        let oth_lbl: String = c
            .query_one("SELECT label FROM other.items", &[])
            .await
            .expect("other.items")
            .get(0);
        let app_row: (String, String) = {
            let r = c
                .query_one(r#"SELECT prio::text, note FROM "App Data".items"#, &[])
                .await
                .expect("App Data.items");
            (r.get(0), r.get(1))
        };
        assert_eq!(pub_lbl, "pub-item");
        assert_eq!(oth_lbl, "Other-Item");
        assert_eq!(app_row, ("high".to_owned(), "quoted-schema-row".to_owned()));

        // Collation in `other` preserved and case-insensitive match works
        let ci_match: bool = c
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM other.items WHERE label = 'other-item')",
                &[],
            )
            .await
            .expect("ci collation query")
            .get(0);
        assert!(ci_match, "non-deterministic ICU collation in other must survive");

        // User types (enum, domain, composite, range, domain array) & identity sequence preserved
        let ord = c
            .query_one(
                "SELECT id, code::text, state::text, qtys::text, qty::integer, amt::text, band::text, seq_tag \
                 FROM other.orders WHERE id = 100",
                &[],
            )
            .await
            .expect("other.orders row");
        assert_eq!(ord.get::<_, i32>(0), 100);
        assert_eq!(ord.get::<_, String>(1), "ORD-1");
        assert_eq!(ord.get::<_, String>(2), "paid");
        assert_eq!(ord.get::<_, String>(3), "{1,2}");
        assert_eq!(ord.get::<_, i32>(4), 3);
        assert_eq!(ord.get::<_, String>(5), "(1250,USD)");
        assert_eq!(ord.get::<_, String>(6), "[1.5,4.5)");
        assert_eq!(ord.get::<_, i64>(7), 10);

        // Sequences in non-public and quoted schemas advanced accurately
        let inv_next: i64 = c
            .query_one("SELECT nextval('other.inv_seq')", &[])
            .await
            .expect("other.inv_seq nextval")
            .get(0);
        // START 500 INC 5: 2 manual (500, 505) + 2 order_lines (510, 515) => next is 520!
        assert_eq!(inv_next, 520);

        let app_seq_next: i64 = c
            .query_one(r#"SELECT nextval('"App Data"."My Orders_id_seq"')"#, &[])
            .await
            .expect("quoted schema serial seq")
            .get(0);
        assert_eq!(app_seq_next, 2);

        // OWNED BY dependency survived
        let owned_cnt: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_depend d \
                 JOIN pg_class s ON s.oid = d.objid \
                 JOIN pg_namespace sn ON sn.oid = s.relnamespace \
                 JOIN pg_class t ON t.oid = d.refobjid \
                 WHERE sn.nspname = 'other' AND s.relname = 'owned_seq' \
                   AND t.relname = 'orders' AND d.deptype = 'a'",
                &[],
            )
            .await
            .expect("owned_seq pg_depend")
            .get(0);
        assert_eq!(owned_cnt, 1, "ALTER SEQUENCE OWNED BY must survive restore");

        // Foreign table in `other` survived
        let ft_cnt: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = 'other' AND c.relname = 'ext_notes' AND c.relkind = 'f'",
                &[],
            )
            .await
            .expect("foreign table catalog check")
            .get(0);
        assert_eq!(ft_cnt, 1);

        // Cross-schema FKs enforced
        let fk1 = c
            .execute(
                "INSERT INTO analytics.order_lines (order_id, weight) VALUES (99999, 20)",
                &[],
            )
            .await
            .expect_err("cross-schema FK analytics -> other must be enforced");
        assert_eq!(sqlstate(&fk1), "23503");
        let fk2 = c
            .execute(
                r#"INSERT INTO "App Data"."My Orders" (ref_order, prio) VALUES (99999, 'low')"#,
                &[],
            )
            .await
            .expect_err("cross-schema FK App Data -> other must be enforced");
        assert_eq!(sqlstate(&fk2), "23503");

        // Cross-schema partition routing & attached index survived
        let ev25: i64 = c
            .query_one("SELECT count(*) FROM other.events_2025", &[])
            .await
            .expect("other.events_2025")
            .get(0);
        let ev26: i64 = c
            .query_one("SELECT count(*) FROM analytics.events_2026", &[])
            .await
            .expect("analytics.events_2026")
            .get(0);
        assert_eq!((ev25, ev26), (1, 1));
        c.execute(
            "INSERT INTO other.events VALUES (3, '2026-11-01', 'gamma')",
            &[],
        )
        .await
        .expect("route into analytics.events_2026");
        let ev26_after: i64 = c
            .query_one("SELECT count(*) FROM analytics.events_2026", &[])
            .await
            .expect("analytics.events_2026 after")
            .get(0);
        assert_eq!(ev26_after, 2);

        let attached_idx: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_inherits i \
                 JOIN pg_class p ON p.oid = i.inhparent \
                 JOIN pg_class ch ON ch.oid = i.inhrelid \
                 WHERE p.relname = 'idx_events_tag' AND ch.relname = 'idx_events_2026_tag'",
                &[],
            )
            .await
            .expect("attached partition index")
            .get(0);
        assert_eq!(attached_idx, 1);

        // Cross-schema INHERITS: parent ONLY row count == 1, total == 2 (zero duplication!)
        let parent_only: i64 = c
            .query_one("SELECT count(*) FROM ONLY other.base_log", &[])
            .await
            .expect("ONLY other.base_log")
            .get(0);
        let parent_all: i64 = c
            .query_one("SELECT count(*) FROM other.base_log", &[])
            .await
            .expect("other.base_log")
            .get(0);
        let child_cnt: i64 = c
            .query_one("SELECT count(*) FROM analytics.child_log", &[])
            .await
            .expect("analytics.child_log")
            .get(0);
        assert_eq!((parent_only, parent_all, child_cnt), (1, 2, 1));

        // Views (same-named + cross-schema + unqualified body) and matviews survived
        let pub_v: String = c
            .query_one("SELECT label FROM public.summary", &[])
            .await
            .expect("public.summary")
            .get(0);
        assert_eq!(pub_v, "pub-item");
        let oth_v: Vec<(i32, i32)> = c
            .query("SELECT id, bumped FROM other.summary ORDER BY id", &[])
            .await
            .expect("other.summary")
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(oth_v, vec![(100, 13), (101, 17)]);
        let unqual_cnt: i64 = c
            .query_one("SELECT count(*) FROM other.unqual_v", &[])
            .await
            .expect("other.unqual_v")
            .get(0);
        assert_eq!(unqual_cnt, 2);
        let full_v: Vec<(i32, String)> = c
            .query("SELECT id, tagged FROM analytics.full_summary ORDER BY id", &[])
            .await
            .expect("analytics.full_summary")
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(
            full_v,
            vec![(100, "[ORD-1]".to_owned()), (101, "[ORD-2]".to_owned())]
        );

        let mv_rows: Vec<(i32, i64)> = c
            .query(
                "SELECT order_id, line_cnt FROM analytics.mv_totals ORDER BY order_id",
                &[],
            )
            .await
            .expect("analytics.mv_totals")
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(mv_rows, vec![(100, 1), (101, 1)]);
        let unpop_err = c
            .query("SELECT * FROM other.mv_unpop", &[])
            .await
            .expect_err("other.mv_unpop must remain unpopulated");
        assert_eq!(sqlstate(&unpop_err), "55000");

        // Procedure in `other` survived
        c.batch_execute("CALL other.noop_proc(7)")
            .await
            .expect("call restored procedure in other");

        // Cross-schema trigger fires on new INSERT while disabled trigger stays disabled
        let trig_before: i64 = c
            .query_one("SELECT count(*) FROM other.trig_log", &[])
            .await
            .expect("trig_log before")
            .get(0);
        assert_eq!(trig_before, 2);
        c.execute(
            "INSERT INTO analytics.order_lines (order_id, weight) VALUES (100, 15)",
            &[],
        )
        .await
        .expect("trigger insert");
        let trig_after: i64 = c
            .query_one("SELECT count(*) FROM other.trig_log", &[])
            .await
            .expect("trig_log after")
            .get(0);
        assert_eq!(trig_after, 3, "enabled trigger fires, disabled trigger must not");

        // Rules (single-action & multi-action) survived and fire on INSERT
        c.execute("INSERT INTO other.multi_src VALUES (42)", &[])
            .await
            .expect("insert triggering multi-action rule");
        let rule_vals: Vec<i32> = c
            .query("SELECT val FROM other.rule_log ORDER BY val", &[])
            .await
            .expect("rule_log values")
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(rule_vals, vec![42, 1042]);

        // RLS & Grants across `other` and `"App Data"` enforced for `app_reader`
        c.batch_execute("SET ROLE app_reader")
            .await
            .expect("set role app_reader");
        let rls_other: Vec<String> = c
            .query("SELECT note FROM other.secret_docs ORDER BY id", &[])
            .await
            .expect("rls other.secret_docs")
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(rls_other, vec!["visible"]);
        let rls_quoted: Vec<String> = c
            .query(
                r#"SELECT val FROM "App Data"."Private Notes" ORDER BY id"#,
                &[],
            )
            .await
            .expect("rls App Data.Private Notes")
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(rls_quoted, vec!["secret-ok"]);
        let bumped: i32 = c
            .query_one("SELECT other.bump_val(5::other.pos_int)", &[])
            .await
            .expect("app_reader execute other.bump_val")
            .get(0);
        assert_eq!(bumped, 15);
        c.batch_execute("RESET ROLE").await.expect("reset role");

        // Ownership preserved
        let other_owner: String = c
            .query_one(
                "SELECT pg_get_userbyid(nspowner) FROM pg_namespace WHERE nspname = 'other'",
                &[],
            )
            .await
            .expect("other schema owner")
            .get(0);
        assert_eq!(other_owner, "schema_owner");
        let orders_owner: String = c
            .query_one(
                "SELECT pg_get_userbyid(c.relowner) FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = 'other' AND c.relname = 'orders'",
                &[],
            )
            .await
            .expect("other.orders owner")
            .get(0);
        assert_eq!(orders_owner, "schema_owner");

        // Comments across schemas preserved
        let sc_comment: String = c
            .query_one(
                "SELECT obj_description(oid, 'pg_namespace') FROM pg_namespace WHERE nspname = 'other'",
                &[],
            )
            .await
            .expect("other schema comment")
            .get(0);
        assert_eq!(sc_comment, "business schema");
        let qsc_comment: String = c
            .query_one(
                "SELECT obj_description(oid, 'pg_namespace') FROM pg_namespace WHERE nspname = 'App Data'",
                &[],
            )
            .await
            .expect("App Data schema comment")
            .get(0);
        assert_eq!(qsc_comment, "quoted app schema");
        let tbl_comment: String = c
            .query_one(
                "SELECT obj_description('other.orders'::regclass, 'pg_class')",
                &[],
            )
            .await
            .expect("other.orders comment")
            .get(0);
        assert_eq!(tbl_comment, "orders table");
        let col_comment: String = c
            .query_one(
                "SELECT col_description('other.orders'::regclass, 3)",
                &[],
            )
            .await
            .expect("other.orders.state comment")
            .get(0);
        assert_eq!(col_comment, "order lifecycle state");
    }

    // 4. Verify live PostgreSQL 18 loads the multi-schema dump cleanly (filtering only Bloodgres's
    //    built-in `memory_fdw` extension/server/mapping/foreign-table which is not shipped in PG 18).
    if let Some(pg) = EphemeralPg18::start().await {
        let admin = connect(&pg.url("postgres")).await;
        admin
            .batch_execute("CREATE DATABASE app")
            .await
            .expect("create app db on pg18");
        drop(admin);

        let mut pg18_sql = String::new();
        let mut skip_ft = false;
        for line in sql1.lines() {
            if line.starts_with("CREATE FOREIGN TABLE other.ext_notes") {
                skip_ft = true;
                continue;
            }
            if skip_ft {
                if line.contains("SERVER mem_srv") {
                    skip_ft = false;
                }
                continue;
            }
            if line.contains("memory_fdw") || line.contains("SERVER mem_srv") {
                continue;
            }
            pg18_sql.push_str(line);
            pg18_sql.push('\n');
        }

        pg.psql_load("app", &pg18_sql)
            .unwrap_or_else(|e| panic!("PG 18 psql failed on multi-schema dump: {e}\nSQL:\n{pg18_sql}"));

        let pg_c = connect(&pg.url("app")).await;
        let pg_ord: (String, i32) = {
            let r = pg_c
                .query_one(
                    "SELECT code::text, qty::integer FROM other.orders WHERE id = 100",
                    &[],
                )
                .await
                .expect("pg18 other.orders");
            (r.get(0), r.get(1))
        };
        assert_eq!(pg_ord, ("ORD-1".to_owned(), 3));

        let pg_only: i64 = pg_c
            .query_one("SELECT count(*) FROM ONLY other.base_log", &[])
            .await
            .expect("pg18 ONLY other.base_log")
            .get(0);
        let pg_all: i64 = pg_c
            .query_one("SELECT count(*) FROM other.base_log", &[])
            .await
            .expect("pg18 other.base_log")
            .get(0);
        assert_eq!((pg_only, pg_all), (1, 2));

        let pg_full: Vec<(i32, String)> = pg_c
            .query("SELECT id, tagged FROM analytics.full_summary ORDER BY id", &[])
            .await
            .expect("pg18 analytics.full_summary")
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(
            pg_full,
            vec![(100, "[ORD-1]".to_owned()), (101, "[ORD-2]".to_owned())]
        );

        let pg_inv: i64 = pg_c
            .query_one("SELECT nextval('other.inv_seq')", &[])
            .await
            .expect("pg18 other.inv_seq")
            .get(0);
        assert_eq!(pg_inv, 520);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_schema_schema_only_and_data_only() {
    let scratch = Scratch::new("schema-data-only");
    let src_dir = scratch.path("src");
    let dst_dir = scratch.path("dst");
    let schema_file = scratch.path("schema.sql");
    let data_file = scratch.path("data.sql");
    let combined_file = scratch.path("combined.sql");

    {
        let srv = Server::open(&src_dir).expect("open src");
        let c = connect(&srv.url("app")).await;
        c.batch_execute(
            r#"
            CREATE TABLE public.p_tbl (id serial PRIMARY KEY, v text NOT NULL);
            INSERT INTO public.p_tbl (v) VALUES ('p1'), ('p2');

            CREATE SCHEMA other;
            CREATE SEQUENCE other.o_seq START WITH 50;
            CREATE TABLE other.o_tbl (
                id bigint PRIMARY KEY DEFAULT nextval('other.o_seq'),
                v text NOT NULL
            );
            INSERT INTO other.o_tbl (v) VALUES ('o1'), ('o2');

            CREATE SCHEMA "App Data";
            CREATE TABLE "App Data"."q tbl" (id serial PRIMARY KEY, v text NOT NULL);
            INSERT INTO "App Data"."q tbl" (v) VALUES ('q1');
            "#,
        )
        .await
        .expect("seed schema/data-only db");
        srv.checkpoint().expect("checkpoint src");
    }

    let schema_sql = run_bloodgres_dump(&src_dir, "app", &["--schema-only"], &schema_file);
    assert!(schema_sql.contains("CREATE SCHEMA other;"), "{schema_sql}");
    assert!(schema_sql.contains("CREATE SCHEMA \"App Data\";"), "{schema_sql}");
    assert!(schema_sql.contains("CREATE TABLE public.p_tbl"), "{schema_sql}");
    assert!(schema_sql.contains("CREATE TABLE other.o_tbl"), "{schema_sql}");
    assert!(schema_sql.contains("CREATE TABLE \"App Data\".\"q tbl\""), "{schema_sql}");
    assert!(!schema_sql.contains("COPY "), "--schema-only must omit COPY:\n{schema_sql}");
    assert!(!schema_sql.contains("setval("), "--schema-only must omit setval:\n{schema_sql}");

    let data_sql = run_bloodgres_dump(&src_dir, "app", &["--data-only"], &data_file);
    assert!(!data_sql.contains("CREATE SCHEMA"), "--data-only must omit CREATE SCHEMA:\n{data_sql}");
    assert!(!data_sql.contains("CREATE TABLE"), "--data-only must omit CREATE TABLE:\n{data_sql}");
    assert!(data_sql.contains("COPY public.p_tbl"), "{data_sql}");
    assert!(data_sql.contains("COPY other.o_tbl"), "{data_sql}");
    assert!(data_sql.contains("COPY \"App Data\".\"q tbl\""), "{data_sql}");
    assert!(data_sql.contains("setval('public.p_tbl_id_seq'"), "{data_sql}");
    assert!(data_sql.contains("setval('other.o_seq'"), "{data_sql}");
    assert!(data_sql.contains("setval('\"App Data\".\"q tbl_id_seq\"'"), "{data_sql}");

    // Restoring `--schema-only` followed by `--data-only` must reproduce all schemas, rows, and sequences.
    fs::write(&combined_file, format!("{schema_sql}\n{data_sql}")).expect("write combined sql");
    run_bloodgres_restore_sql(&combined_file, &dst_dir, "app");

    {
        let srv = Server::open(&dst_dir).expect("open restored combined dst");
        let c = connect(&srv.url("app")).await;
        let p: Vec<String> = c
            .query("SELECT v FROM public.p_tbl ORDER BY id", &[])
            .await
            .expect("public.p_tbl")
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        let o: Vec<(i64, String)> = c
            .query("SELECT id, v FROM other.o_tbl ORDER BY id", &[])
            .await
            .expect("other.o_tbl")
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        let q: Vec<String> = c
            .query(r#"SELECT v FROM "App Data"."q tbl" ORDER BY id"#, &[])
            .await
            .expect("App Data.q tbl")
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(p, vec!["p1", "p2"]);
        assert_eq!(o, vec![(50, "o1".to_owned()), (51, "o2".to_owned())]);
        assert_eq!(q, vec!["q1"]);

        let next_o: i64 = c
            .query_one("SELECT nextval('other.o_seq')", &[])
            .await
            .expect("other.o_seq nextval")
            .get(0);
        assert_eq!(next_o, 52);
        let next_q: i64 = c
            .query_one(r#"SELECT nextval('"App Data"."q tbl_id_seq"')"#, &[])
            .await
            .expect("quoted seq nextval")
            .get(0);
        assert_eq!(next_q, 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_schema_edge_cases_and_verifier_regressions() {
    let scratch = Scratch::new("regressions");
    let src_dir = scratch.path("src");
    let dst_dir = scratch.path("dst");
    let dump1 = scratch.path("reg1.sql");
    let dump2 = scratch.path("reg2.sql");

    // Seed all regression scenarios:
    // 1. Domain defaults (`CURRENT_DATE`, numeric literal) vs enum bare defaults.
    // 2. Partitioned table with cross-schema FK + multi-level sub-partitioned table with FK.
    // 3. Interleaved materialized view -> view -> materialized view -> view chain.
    // 4. Functions referenced by domain CHECK (with transitive callee), table DEFAULT/CHECK/
    //    GENERATED, expression index, table-querying LANGUAGE sql, and view-querying LANGUAGE sql.
    // 5. Embedded double-quote schema/sequence/table identifiers (`"My ""Quoted"" Schema"`).
    {
        let srv = Server::open(&src_dir).expect("open src");
        let c = connect(&srv.url("app")).await;
        c.batch_execute(
            r#"
            CREATE SCHEMA other;
            CREATE SCHEMA analytics;
            CREATE SCHEMA "My ""Quoted"" Schema";

            -- (1) Domain defaults vs enum defaults
            CREATE DOMAIN other.my_date AS date;
            CREATE DOMAIN other.my_score AS integer CHECK (VALUE >= 0);
            CREATE TYPE other.status_t AS ENUM ('open', 'closed');

            CREATE TABLE other.dom_defs (
                id serial PRIMARY KEY,
                dt other.my_date NOT NULL DEFAULT CURRENT_DATE,
                sc other.my_score NOT NULL DEFAULT 7,
                st other.status_t NOT NULL DEFAULT 'open',
                tag text NOT NULL
            );
            INSERT INTO other.dom_defs (tag) VALUES ('  Hello World  '), ('  Second  ');

            -- (4a) Pre-domain functions (with transitive helper callee)
            CREATE FUNCTION other.str_len_ok(s text, min_len integer) RETURNS boolean
                LANGUAGE sql IMMUTABLE AS $$ SELECT length(s) >= min_len $$;
            CREATE FUNCTION other.ok_code(s text) RETURNS boolean
                LANGUAGE sql IMMUTABLE AS $$ SELECT other.str_len_ok(s, 3) $$;
            CREATE DOMAIN other.checked_code AS text CHECK (other.ok_code(VALUE));

            -- (4b) Pre-table functions (DEFAULT / CHECK / GENERATED)
            CREATE FUNCTION other.def_tag() RETURNS text
                LANGUAGE sql VOLATILE AS $$ SELECT 'auto-tag'::text $$;
            CREATE FUNCTION other.valid_n(x integer) RETURNS boolean
                LANGUAGE sql IMMUTABLE AS $$ SELECT x > 0 AND x < 1000 $$;
            CREATE FUNCTION other.dbl(x integer) RETURNS integer
                LANGUAGE sql IMMUTABLE AS $$ SELECT x * 2 $$;

            CREATE TABLE other.fn_tbl (
                id serial PRIMARY KEY,
                code other.checked_code NOT NULL,
                n integer NOT NULL CHECK (other.valid_n(n)),
                n2 integer GENERATED ALWAYS AS (other.dbl(n)) STORED,
                tag text NOT NULL DEFAULT other.def_tag()
            );
            INSERT INTO other.fn_tbl (code, n) VALUES ('ABC', 21);

            -- (4c) Expression index calling user function
            CREATE FUNCTION other.norm_str(s text) RETURNS text
                LANGUAGE sql IMMUTABLE AS $$ SELECT lower(trim(s)) $$;
            CREATE INDEX idx_dom_defs_norm_tag ON other.dom_defs ((other.norm_str(tag)));

            -- (2) Partitioned table + multi-level sub-partitioned table with cross-schema FKs
            CREATE TABLE other.ref_parent (
                id integer PRIMARY KEY,
                label text NOT NULL
            );
            INSERT INTO other.ref_parent VALUES (1, 'one'), (2, 'two');

            CREATE TABLE other.p_hash (
                id integer PRIMARY KEY,
                pid integer NOT NULL REFERENCES other.ref_parent(id)
            ) PARTITION BY HASH (id);
            CREATE TABLE other.p_hash_0 PARTITION OF other.p_hash
                FOR VALUES WITH (MODULUS 2, REMAINDER 0);
            CREATE TABLE analytics.p_hash_1 PARTITION OF other.p_hash
                FOR VALUES WITH (MODULUS 2, REMAINDER 1);
            INSERT INTO other.p_hash VALUES (1, 1), (2, 2), (3, 1), (4, 2);

            CREATE TABLE other.sub_root (
                id integer NOT NULL,
                grp integer NOT NULL,
                pid integer NOT NULL REFERENCES other.ref_parent(id),
                PRIMARY KEY (id, grp)
            ) PARTITION BY RANGE (grp);
            CREATE TABLE other.sub_mid PARTITION OF other.sub_root
                FOR VALUES FROM (0) TO (100) PARTITION BY LIST (id);
            CREATE TABLE analytics.sub_leaf PARTITION OF other.sub_mid
                FOR VALUES IN (1, 2);
            INSERT INTO other.sub_root VALUES (1, 10, 1), (2, 20, 2);

            -- (3) Interleaved matview -> view -> matview -> view chain
            CREATE MATERIALIZED VIEW analytics.mv_base AS
                SELECT id, label FROM other.ref_parent;
            CREATE VIEW other.v_on_mv AS
                SELECT id, upper(label) AS ulabel FROM analytics.mv_base;
            CREATE MATERIALIZED VIEW analytics.mv_on_v AS
                SELECT id, ulabel || '!' AS shout FROM other.v_on_mv;
            CREATE VIEW other.v_top AS
                SELECT id, shout FROM analytics.mv_on_v;

            -- (4d) LANGUAGE sql functions querying a table vs querying a view
            CREATE FUNCTION other.count_refs() RETURNS bigint
                LANGUAGE sql STABLE AS $$ SELECT count(*) FROM other.ref_parent $$;
            CREATE FUNCTION other.count_top_view() RETURNS bigint
                LANGUAGE sql STABLE AS $$ SELECT count(*) FROM other.v_top $$;

            -- (5) Embedded double-quote schema, sequence, table, and comment
            CREATE SEQUENCE "My ""Quoted"" Schema"."q""seq" START WITH 77;
            CREATE TABLE "My ""Quoted"" Schema"."t""1" (
                id bigint PRIMARY KEY DEFAULT nextval('"My ""Quoted"" Schema"."q""seq"'),
                val text NOT NULL
            );
            INSERT INTO "My ""Quoted"" Schema"."t""1" (val) VALUES ('embedded-quote-ok');
            COMMENT ON SCHEMA "My ""Quoted"" Schema" IS 'embedded double quotes';
            "#,
        )
        .await
        .expect("seed regression db");
        srv.checkpoint().expect("checkpoint src");
    }

    // 1. Dump deterministically and inspect critical DDL ordering & quoting.
    let sql1 = run_bloodgres_dump(&src_dir, "app", &[], &dump1);
    let sql2 = run_bloodgres_dump(&src_dir, "app", &[], &dump2);
    assert_eq!(sql1, sql2, "regression dump must be deterministic");

    // Bug #1: domain default must NOT be single-quoted into `'CURRENT_DATE'::other.my_date`
    assert!(
        !sql1.contains("'CURRENT_DATE'") && !sql1.contains("'current_date'"),
        "domain CURRENT_DATE default must not be single-quoted:\n{sql1}"
    );
    // Bug #2: child partitions must not emit duplicate inherited FK constraints
    assert!(
        !sql1.contains("ALTER TABLE analytics.p_hash_1 ADD CONSTRAINT"),
        "child partition analytics.p_hash_1 must not duplicate parent FK:\n{sql1}"
    );
    assert!(
        !sql1.contains("ALTER TABLE other.p_hash_0 ADD CONSTRAINT"),
        "child partition other.p_hash_0 must not duplicate parent FK:\n{sql1}"
    );
    assert!(
        !sql1.contains("ALTER TABLE analytics.sub_leaf ADD CONSTRAINT"),
        "sub-partition analytics.sub_leaf must not duplicate ancestor FK:\n{sql1}"
    );
    // Bug #3: interleaved matview -> view -> matview -> view emission order
    let pos_mv_base = sql1
        .find("CREATE MATERIALIZED VIEW analytics.mv_base")
        .expect("mv_base in dump");
    let pos_v_on_mv = sql1
        .find("CREATE VIEW other.v_on_mv")
        .expect("v_on_mv in dump");
    let pos_mv_on_v = sql1
        .find("CREATE MATERIALIZED VIEW analytics.mv_on_v")
        .expect("mv_on_v in dump");
    let pos_v_top = sql1
        .find("CREATE VIEW other.v_top")
        .expect("v_top in dump");
    assert!(
        pos_mv_base < pos_v_on_mv && pos_v_on_mv < pos_mv_on_v && pos_mv_on_v < pos_v_top,
        "views/matviews out of dependency order:\n{sql1}"
    );
    // Bug #4: function ordering (pre-domain, pre-table, pre-index, post-view)
    let pos_fn_len = sql1
        .find("CREATE OR REPLACE FUNCTION other.str_len_ok")
        .expect("str_len_ok in dump");
    let pos_fn_ok = sql1
        .find("CREATE OR REPLACE FUNCTION other.ok_code")
        .expect("ok_code in dump");
    let pos_dom_chk = sql1
        .find("CREATE DOMAIN other.checked_code")
        .expect("checked_code domain in dump");
    assert!(
        pos_fn_len < pos_fn_ok && pos_fn_ok < pos_dom_chk,
        "domain CHECK helper functions must precede CREATE DOMAIN:\n{sql1}"
    );
    let pos_fn_norm = sql1
        .find("CREATE OR REPLACE FUNCTION other.norm_str")
        .expect("norm_str in dump");
    let pos_idx_norm = sql1
        .find("CREATE INDEX idx_dom_defs_norm_tag")
        .expect("idx_dom_defs_norm_tag in dump");
    assert!(
        pos_fn_norm < pos_idx_norm,
        "expression index function must precede CREATE INDEX:\n{sql1}"
    );
    let pos_fn_top = sql1
        .find("CREATE OR REPLACE FUNCTION other.count_top_view")
        .expect("count_top_view in dump");
    assert!(
        pos_v_top < pos_fn_top,
        "view-querying SQL function must follow CREATE VIEW:\n{sql1}"
    );
    // Embedded double-quote schema DDL
    assert!(
        sql1.contains(r#"CREATE SCHEMA "My ""Quoted"" Schema";"#),
        "embedded double-quote schema missing:\n{sql1}"
    );

    // 2. Restore via `bloodgres restore --sql` and verify EVERY scenario!
    run_bloodgres_restore_sql(&dump1, &dst_dir, "app");
    {
        let srv = Server::open(&dst_dir).expect("open restored regression dst");
        let c = connect(&srv.url("app")).await;

        // Bug #1: insert using domain defaults & enum default on restored DB
        c.execute("INSERT INTO other.dom_defs (tag) VALUES ('  Third  ')", &[])
            .await
            .expect("insert with domain CURRENT_DATE default");
        let drow = c
            .query_one(
                "SELECT (dt::date = CURRENT_DATE), sc::integer, st::text \
                 FROM other.dom_defs WHERE other.norm_str(tag) = 'third'",
                &[],
            )
            .await
            .expect("query restored dom_defs");
        assert_eq!(
            (drow.get::<_, bool>(0), drow.get::<_, i32>(1), drow.get::<_, String>(2)),
            (true, 7, "open".to_owned())
        );

        // Bug #2: partitioned + sub-partitioned rows survived AND FKs are enforced
        let ph_cnt: i64 = c
            .query_one("SELECT count(*) FROM other.p_hash", &[])
            .await
            .expect("p_hash count")
            .get(0);
        assert_eq!(ph_cnt, 4);
        let fk_err1 = c
            .execute("INSERT INTO other.p_hash VALUES (99, 999)", &[])
            .await
            .expect_err("p_hash FK must be enforced");
        assert_eq!(sqlstate(&fk_err1), "23503");

        let sub_cnt: i64 = c
            .query_one("SELECT count(*) FROM other.sub_root", &[])
            .await
            .expect("sub_root count")
            .get(0);
        assert_eq!(sub_cnt, 2);
        let fk_err2 = c
            .execute("INSERT INTO other.sub_root VALUES (1, 30, 999)", &[])
            .await
            .expect_err("sub_root FK must be enforced");
        assert_eq!(sqlstate(&fk_err2), "23503");

        // Bug #3: interleaved matview -> view -> matview -> view returns exact rows
        let top_rows: Vec<(i32, String)> = c
            .query("SELECT id, shout FROM other.v_top ORDER BY id", &[])
            .await
            .expect("other.v_top")
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(
            top_rows,
            vec![(1, "ONE!".to_owned()), (2, "TWO!".to_owned())]
        );

        // Bug #4: domain CHECK fn, table DEFAULT/CHECK/GENERATED fns, SQL table & view fns
        c.execute("INSERT INTO other.fn_tbl (code, n) VALUES ('XYZ', 15)", &[])
            .await
            .expect("insert fn_tbl with defaults & generated");
        let bad_dom = c
            .execute("INSERT INTO other.fn_tbl (code, n) VALUES ('NO', 15)", &[])
            .await
            .expect_err("checked_code domain CHECK must reject len < 3");
        assert_eq!(sqlstate(&bad_dom), "23514");
        let fn_rows: Vec<(String, i32, i32, String)> = c
            .query(
                "SELECT code::text, n, n2, tag FROM other.fn_tbl ORDER BY id",
                &[],
            )
            .await
            .expect("other.fn_tbl")
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect();
        assert_eq!(
            fn_rows,
            vec![
                ("ABC".to_owned(), 21, 42, "auto-tag".to_owned()),
                ("XYZ".to_owned(), 15, 30, "auto-tag".to_owned()),
            ]
        );
        let ref_cnt: i64 = c
            .query_one("SELECT other.count_refs()", &[])
            .await
            .expect("other.count_refs()")
            .get(0);
        let top_cnt: i64 = c
            .query_one("SELECT other.count_top_view()", &[])
            .await
            .expect("other.count_top_view()")
            .get(0);
        assert_eq!((ref_cnt, top_cnt), (2, 2));

        // Embedded double-quote schema, table, sequence, and comment
        let qrow: (i64, String) = {
            let r = c
                .query_one(
                    r#"SELECT id, val FROM "My ""Quoted"" Schema"."t""1""#,
                    &[],
                )
                .await
                .expect("embedded quoted schema row");
            (r.get(0), r.get(1))
        };
        assert_eq!(qrow, (77, "embedded-quote-ok".to_owned()));
        let qnext: i64 = c
            .query_one(
                r#"SELECT nextval('"My ""Quoted"" Schema"."q""seq"')"#,
                &[],
            )
            .await
            .expect("embedded quoted schema nextval")
            .get(0);
        assert_eq!(qnext, 78);
        let qcmt: String = c
            .query_one(
                r#"SELECT obj_description(oid, 'pg_namespace') FROM pg_namespace WHERE nspname = 'My "Quoted" Schema'"#,
                &[],
            )
            .await
            .expect("embedded quoted schema comment")
            .get(0);
        assert_eq!(qcmt, "embedded double quotes");
    }

    // 3. Verify live PostgreSQL 18 loads the dump cleanly with 100% parity!
    //    (Route HASH-partition leaf COPY blocks through the partition root for PG 18, like
    //    `pg_dump --load-via-partition-root`, because Bloodgres's internal HASH partition hash
    //    function assigns different remainders than PostgreSQL's `hashint4extended`.)
    if let Some(pg) = EphemeralPg18::start().await {
        let admin = connect(&pg.url("postgres")).await;
        admin
            .batch_execute("CREATE DATABASE app")
            .await
            .expect("create app db on pg18");
        drop(admin);

        let pg18_sql = sql1
            .replace("COPY analytics.p_hash_1 ", "COPY other.p_hash ")
            .replace("COPY other.p_hash_0 ", "COPY other.p_hash ");
        pg.psql_load("app", &pg18_sql).unwrap_or_else(|e| {
            panic!("PG 18 psql failed on regression dump: {e}\nSQL:\n{pg18_sql}")
        });

        let pg_c = connect(&pg.url("app")).await;
        pg_c.execute("INSERT INTO other.dom_defs (tag) VALUES ('  PG18  ')", &[])
            .await
            .expect("pg18 insert domain CURRENT_DATE default");
        let pg_ph_cnt: i64 = pg_c
            .query_one("SELECT count(*) FROM other.p_hash", &[])
            .await
            .expect("pg18 p_hash count")
            .get(0);
        let pg_sub_cnt: i64 = pg_c
            .query_one("SELECT count(*) FROM other.sub_root", &[])
            .await
            .expect("pg18 sub_root count")
            .get(0);
        assert_eq!((pg_ph_cnt, pg_sub_cnt), (4, 2));
        let pg_fk_err1 = pg_c
            .execute("INSERT INTO other.p_hash VALUES (99, 999)", &[])
            .await
            .expect_err("pg18 p_hash FK enforced");
        assert_eq!(sqlstate(&pg_fk_err1), "23503");
        let pg_fk_err2 = pg_c
            .execute("INSERT INTO other.sub_root VALUES (1, 30, 999)", &[])
            .await
            .expect_err("pg18 sub_root FK enforced");
        assert_eq!(sqlstate(&pg_fk_err2), "23503");
        let pg_top: Vec<(i32, String)> = pg_c
            .query("SELECT id, shout FROM other.v_top ORDER BY id", &[])
            .await
            .expect("pg18 other.v_top")
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(
            pg_top,
            vec![(1, "ONE!".to_owned()), (2, "TWO!".to_owned())]
        );
        let pg_cnts: (i64, i64) = {
            let r = pg_c
                .query_one("SELECT other.count_refs(), other.count_top_view()", &[])
                .await
                .expect("pg18 sql funcs");
            (r.get(0), r.get(1))
        };
        assert_eq!(pg_cnts, (2, 2));
        let pg_q: (i64, String) = {
            let r = pg_c
                .query_one(
                    r#"SELECT id, val FROM "My ""Quoted"" Schema"."t""1""#,
                    &[],
                )
                .await
                .expect("pg18 embedded quoted schema");
            (r.get(0), r.get(1))
        };
        assert_eq!(pg_q, (77, "embedded-quote-ok".to_owned()));
        let pg_qnext: i64 = pg_c
            .query_one(
                r#"SELECT nextval('"My ""Quoted"" Schema"."q""seq"')"#,
                &[],
            )
            .await
            .expect("pg18 embedded quoted nextval")
            .get(0);
        assert_eq!(pg_qnext, 78);
    }
}
