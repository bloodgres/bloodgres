//! Phases 11A, 11B and 11C together, over the wire: roles that the engine keeps, logging in with
//! SCRAM-SHA-256-PLUS over TLS 1.3 and held to their privileges and row security, on partitioned
//! tables too.
//!
//! Channel binding is required by the client and TLS 1.3 is all it speaks, so a connection that
//! succeeds has used both.
#![cfg(feature = "tls")]

use std::sync::Arc;
use std::time::Duration;

use bloodgres::{AuthMode, Engine, RoleLookup, Server, TlsConfig};
use tokio_postgres::config::{ChannelBinding, SslMode};
use tokio_postgres::{Client, Config, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

const DB: &str = "app";

struct Tls {
    server: TlsConfig,
    client: MakeRustlsConnect,
}

impl Tls {
    fn new() -> Self {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("P-256 key");
        let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .expect("certificate parameters")
            .self_signed(&key)
            .expect("self-signed certificate");
        let server =
            TlsConfig::from_pem_bytes(cert.pem().as_bytes(), key.serialize_pem().as_bytes())
                .expect("server TLS configuration");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der().clone()).expect("add root certificate");
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            server,
            client: MakeRustlsConnect::new(client),
        }
    }

    fn serve(&self) -> Server {
        Server::builder(Engine::in_memory().expect("engine"))
            .auth_mode(AuthMode::ScramSha256Plus)
            .tls(self.server.clone())
            .require_tls(true)
            .role_lookup(RoleLookup::EnginePgAuthid)
            .build()
            .expect("server with TLS, SCRAM and roles")
    }

    async fn login(
        &self,
        srv: &Server,
        user: &str,
        password: &str,
    ) -> Result<Client, tokio_postgres::Error> {
        let (client, connection) = Config::new()
            .host("127.0.0.1")
            .port(srv.port())
            .dbname(DB)
            .user(user)
            .password(password)
            .ssl_mode(SslMode::Require)
            .channel_binding(ChannelBinding::Require)
            .connect(self.client.clone())
            .await?;
        tokio::spawn(connection);
        Ok(client)
    }

    /// The SQLSTATE a login is refused with.
    async fn refusal(&self, srv: &Server, user: &str, password: &str) -> String {
        match self.login(srv, user, password).await {
            Ok(_) => panic!("{user:?} must not be let in"),
            Err(e) => sqlstate(&e),
        }
    }
}

/// The password `postgres` has until it is given one in SQL.
fn boot_token(srv: &Server) -> String {
    let url = srv.tls_url(DB);
    let rest = url
        .strip_prefix("postgres://postgres:")
        .expect("password in URL");
    rest.split_once('@').expect("host in URL").0.to_owned()
}

fn sqlstate(e: &tokio_postgres::Error) -> String {
    match e.code() {
        Some(code) => code.code().to_owned(),
        None => panic!("not an error of the server: {e:?}"),
    }
}

async fn run(c: &Client, sql: &str) {
    if let Err(e) = c.batch_execute(sql).await {
        panic!("{sql}: {e:?}");
    }
}

async fn fails(c: &Client, sql: &str) -> String {
    match c.batch_execute(sql).await {
        Ok(()) => panic!("{sql}: must fail"),
        Err(e) => sqlstate(&e),
    }
}

/// The first column of all rows, by way of a prepared statement.
async fn texts(c: &Client, sql: &str) -> Vec<String> {
    match c.query(sql, &[]).await {
        Ok(rows) => rows.iter().map(|r| r.get(0)).collect(),
        Err(e) => panic!("{sql}: {e:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn roles_log_in_with_scram_plus_and_see_their_own_rows() {
    let tls = Tls::new();
    let srv = tls.serve();
    let token = boot_token(&srv);
    let boss = tls.login(&srv, "postgres", &token).await.expect("postgres");

    run(
        &boss,
        "CREATE USER alice PASSWORD 'alice_pass';
         CREATE USER bob PASSWORD 'bob_pass';
         CREATE ROLE readonly NOLOGIN;
         CREATE ROLE tenants NOLOGIN;
         GRANT tenants TO alice, bob;
         CREATE TABLE invoices (id int PRIMARY KEY, tenant text NOT NULL, item text NOT NULL, amount int NOT NULL);
         INSERT INTO invoices VALUES
             (1, 'alice', 'anvil', 10), (2, 'alice', 'apple', 20),
             (3, 'bob', 'brick', 300), (4, 'bob', 'broom', 400), (5, 'carol', 'cable', 5000);
         ALTER TABLE invoices ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own_rows ON invoices USING (tenant = current_user) WITH CHECK (tenant = current_user);
         GRANT SELECT, INSERT, UPDATE, DELETE ON invoices TO tenants;
         CREATE FUNCTION invoice_total() RETURNS bigint LANGUAGE sql SECURITY DEFINER
             AS 'SELECT sum(amount) FROM invoices';
         CREATE FUNCTION who_am_i() RETURNS text LANGUAGE sql SECURITY DEFINER
             AS 'SELECT current_user || ''/'' || session_user';
         REVOKE EXECUTE ON FUNCTION invoice_total() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION invoice_total() TO tenants",
    )
    .await;

    // Who gets in, and that being refused does not tell which names there are.
    let alice = tls.login(&srv, "alice", "alice_pass").await.expect("alice");
    let bob = tls.login(&srv, "bob", "bob_pass").await.expect("bob");
    for (user, password) in [
        ("alice", "wrong"),
        ("alice", "bob_pass"),
        ("alice", token.as_str()),
        ("Alice", "alice_pass"),
        ("postgres", "alice_pass"),
        ("readonly", "alice_pass"),
        ("readonly", token.as_str()),
        ("ghost", "alice_pass"),
        ("ghost", token.as_str()),
    ] {
        assert_eq!(tls.refusal(&srv, user, password).await, "28P01", "{user}");
    }
    // One with a password that may not log in is told so once it has proven to know it.
    run(&boss, "ALTER ROLE readonly PASSWORD 'readonly_pass'").await;
    assert_eq!(tls.refusal(&srv, "readonly", "wrong").await, "28P01");
    assert_eq!(
        tls.refusal(&srv, "readonly", "readonly_pass").await,
        "28000"
    );
    // Nor does anybody without TLS.
    let plain = Config::new()
        .host("127.0.0.1")
        .port(srv.port())
        .dbname(DB)
        .user("alice")
        .password("alice_pass")
        .ssl_mode(SslMode::Disable)
        .connect(NoTls)
        .await;
    match plain {
        Ok(_) => panic!("plain TCP must be refused"),
        Err(e) => assert_eq!(sqlstate(&e), "28000"),
    }

    // Everybody has rows of their own.
    let items = "SELECT item FROM invoices ORDER BY id";
    assert_eq!(texts(&alice, items).await, ["anvil", "apple"]);
    assert_eq!(texts(&bob, items).await, ["brick", "broom"]);
    assert_eq!(texts(&boss, items).await.len(), 5);
    let by_key = alice
        .prepare("SELECT item FROM invoices WHERE id = $1")
        .await
        .expect("prepare");
    for (id, seen) in [(1i32, 1usize), (3, 0), (5, 0)] {
        let rows = alice.query(&by_key, &[&id]).await.expect("look-up by key");
        assert_eq!(rows.len(), seen, "row {id}");
    }
    let changed = alice
        .execute("UPDATE invoices SET amount = amount + 1", &[])
        .await
        .expect("update");
    assert_eq!(changed, 2);
    let gone = alice
        .execute("DELETE FROM invoices WHERE id = 3", &[])
        .await
        .expect("delete");
    assert_eq!(gone, 0);
    for sql in [
        "INSERT INTO invoices VALUES (6, 'bob', 'forged', 1)",
        "UPDATE invoices SET tenant = 'bob'",
        // Neither whether the condition holds for a hidden row nor that it fails may show.
        "INSERT INTO invoices VALUES (3, 'alice', 'x', 1) ON CONFLICT (id) DO UPDATE SET amount = 0 WHERE invoices.item LIKE 'z%'",
        "INSERT INTO invoices VALUES (3, 'alice', 'x', 1) ON CONFLICT (id) DO UPDATE SET amount = 0 WHERE 1 / (invoices.amount - 300) = 0",
    ] {
        assert_eq!(fails(&alice, sql).await, "42501", "{sql}");
    }

    // What is not alice's to do.
    for sql in [
        "SELECT rolpassword FROM pg_authid",
        "SELECT * FROM pg_catalog.pg_authid",
        "ALTER TABLE invoices DISABLE ROW LEVEL SECURITY",
        "DROP POLICY own_rows ON invoices",
        "ALTER ROLE alice SUPERUSER",
        "ALTER ROLE bob PASSWORD 'mine'",
        "CREATE ROLE helper",
        "DROP ROLE bob",
        "SET ROLE postgres",
        "SET \"role\" = 'postgres'",
        "SET LOCAL \"role\" = 'postgres'",
        "SET ROLE bob",
        "SET SESSION AUTHORIZATION postgres",
        "SET \"session_authorization\" = 'postgres'",
    ] {
        assert_eq!(fails(&alice, sql).await, "42501", "{sql}");
    }
    // An OID is no name: 10 is that of postgres, but no role is called "10".
    for sql in [
        "SET \"role\" = '10'",
        "SET LOCAL \"role\" = '10'",
        "SET \"session_authorization\" = '10'",
        "BEGIN; SET LOCAL \"session_authorization\" = '10'",
    ] {
        assert_eq!(fails(&alice, sql).await, "22023", "{sql}");
        run(&alice, "ROLLBACK").await;
    }
    let me = "SELECT current_user || '/' || session_user";
    assert_eq!(texts(&alice, me).await, ["alice/alice"]);
    assert_eq!(texts(&alice, items).await, ["anvil", "apple"]);

    // With a function of postgres she sees the sum of all, and it ends with the function.
    let total = alice
        .query_one("SELECT invoice_total()", &[])
        .await
        .expect("SECURITY DEFINER function");
    assert_eq!(total.get::<_, i64>(0), 5732);
    assert_eq!(texts(&alice, "SELECT who_am_i()").await, ["postgres/alice"]);
    assert_eq!(texts(&alice, me).await, ["alice/alice"]);
    run(
        &boss,
        "REVOKE EXECUTE ON FUNCTION invoice_total() FROM tenants",
    )
    .await;
    assert_eq!(fails(&alice, "SELECT invoice_total()").await, "42501");

    // What the statistics say of all that.
    let stats = boss
        .query_one(
            "SELECT n_tup_ins, n_tup_upd, n_tup_del, seq_scan + idx_scan FROM pg_stat_user_tables WHERE relname = 'invoices'",
            &[],
        )
        .await
        .expect("pg_stat_user_tables");
    assert_eq!(
        [0, 1, 2].map(|i| stats.get::<_, i64>(i)),
        [5, 2, 0],
        "rows inserted, updated and deleted"
    );
    assert!(stats.get::<_, i64>(3) > 0);
    let sessions = "SELECT usename::text || ' ' || datname::text || ' ' || coalesce(state, '-') || ' ' || query
        FROM pg_stat_activity WHERE usename IN ('alice', 'bob') ORDER BY 1";
    let bobs = format!("bob app idle {items}");
    let seen = texts(&boss, sessions).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].starts_with("alice app idle "), "{seen:?}");
    assert_eq!(seen[1], bobs);
    let seen = texts(&alice, sessions).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].starts_with("alice app active "), "{seen:?}");
    assert_eq!(seen[1], "bob app - <insufficient privilege>");

    // A role in use stays. Once it is gone its name opens nothing, least of all as postgres.
    assert_eq!(fails(&boss, "DROP ROLE bob").await, "55006");
    drop(bob);
    let mut left = 100;
    while let Err(e) = boss.batch_execute("DROP ROLE bob").await {
        assert_eq!(sqlstate(&e), "55006");
        left -= 1;
        assert!(left > 0, "the session of bob does not end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for password in ["bob_pass", token.as_str()] {
        assert_eq!(tls.refusal(&srv, "bob", password).await, "28P01");
    }
    assert_eq!(texts(&alice, items).await, ["anvil", "apple"]);
    assert!(!srv.engine().is_poisoned());
}

/// The engine is asked for passwords by a session of the superuser, whatever its name is by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logins_work_after_postgres_is_renamed() {
    let tls = Tls::new();
    let srv = tls.serve();
    let token = boot_token(&srv);
    let boss = tls.login(&srv, "postgres", &token).await.expect("postgres");
    run(
        &boss,
        "CREATE USER chief SUPERUSER PASSWORD 'chief_pass'; CREATE USER alice PASSWORD 'alice_pass'",
    )
    .await;
    let chief = tls.login(&srv, "chief", "chief_pass").await.expect("chief");
    run(&chief, "ALTER ROLE postgres RENAME TO root").await;

    let alice = tls.login(&srv, "alice", "alice_pass").await.expect("alice");
    assert_eq!(texts(&alice, "SELECT current_user::text").await, ["alice"]);
    assert_eq!(tls.refusal(&srv, "alice", "wrong").await, "28P01");
    assert_eq!(tls.refusal(&srv, "postgres", &token).await, "28P01");
    run(&chief, "ALTER ROLE root PASSWORD 'root_pass'").await;
    let root = tls.login(&srv, "root", "root_pass").await.expect("root");
    assert_eq!(texts(&root, "SELECT current_user::text").await, ["root"]);
}

/// The lines of a plan.
async fn plan(c: &Client, sql: &str) -> String {
    texts(c, &format!("EXPLAIN {sql}")).await.join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partitioned_tables_route_prune_and_move_rows() {
    let tls = Tls::new();
    let srv = tls.serve();
    let token = boot_token(&srv);
    let boss = tls.login(&srv, "postgres", &token).await.expect("postgres");
    run(
        &boss,
        "CREATE TABLE sales (id int NOT NULL, day date NOT NULL, item text) PARTITION BY RANGE (day);
         CREATE TABLE sales_2024 PARTITION OF sales FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
         CREATE TABLE sales_2025 PARTITION OF sales FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
         CREATE TABLE people (id int, land text) PARTITION BY LIST (land);
         CREATE TABLE people_eu PARTITION OF people FOR VALUES IN ('de', 'fr');
         CREATE TABLE people_us PARTITION OF people FOR VALUES IN ('us');
         CREATE TABLE people_other PARTITION OF people DEFAULT;
         CREATE TABLE events (id int PRIMARY KEY, body text) PARTITION BY HASH (id);
         CREATE TABLE events_0 PARTITION OF events FOR VALUES WITH (MODULUS 2, REMAINDER 0);
         CREATE TABLE events_1 PARTITION OF events FOR VALUES WITH (MODULUS 2, REMAINDER 1);
         INSERT INTO sales VALUES (1, '2024-03-01', 'anvil'), (2, '2025-03-01', 'brick'), (3, '2025-12-31', 'cable');
         INSERT INTO people VALUES (1, 'de'), (2, 'us'), (3, 'jp'), (4, NULL);
         INSERT INTO events SELECT x, 'e' || x FROM generate_series(1, 50) x",
    )
    .await;

    // Where the rows are.
    for (sql, ids) in [
        ("SELECT item FROM sales_2024", vec!["anvil"]),
        (
            "SELECT item FROM sales_2025 ORDER BY id",
            vec!["brick", "cable"],
        ),
        ("SELECT land FROM people_eu", vec!["de"]),
        ("SELECT land FROM people_us", vec!["us"]),
        (
            "SELECT id::text FROM people_other ORDER BY id",
            vec!["3", "4"],
        ),
        ("SELECT count(*)::text FROM events", vec!["50"]),
        (
            "SELECT ((SELECT count(*) FROM events_0) + (SELECT count(*) FROM events_1))::text",
            vec!["50"],
        ),
    ] {
        assert_eq!(texts(&boss, sql).await, ids, "{sql}");
    }
    assert_eq!(
        fails(&boss, "INSERT INTO sales VALUES (9, '2030-01-01', 'x')").await,
        "23514"
    );

    // Only partitions that can hold the row are read.
    for (sql, read, left) in [
        (
            "SELECT * FROM sales WHERE day = '2025-03-01'",
            "sales_2025",
            "sales_2024",
        ),
        (
            "SELECT * FROM sales WHERE day < '2024-06-01'",
            "sales_2024",
            "sales_2025",
        ),
        (
            "SELECT * FROM people WHERE land = 'fr'",
            "people_eu",
            "people_us",
        ),
    ] {
        let p = plan(&boss, sql).await;
        assert!(p.contains(read) && !p.contains(left), "{sql}: {p}");
    }
    let p = plan(&boss, "SELECT * FROM events WHERE id = 7").await;
    assert!(p.contains("events_0") != p.contains("events_1"), "{p}");

    // A look-up by key with a parameter.
    let by_key = boss
        .prepare("SELECT body FROM events WHERE id = $1")
        .await
        .expect("prepare");
    for id in 1..=50i32 {
        let row = boss.query_one(&by_key, &[&id]).await.expect("event");
        assert_eq!(row.get::<_, String>(0), format!("e{id}"));
    }

    // A row goes where its key says.
    let moved = boss
        .execute(
            "UPDATE sales SET day = '2025-07-01' WHERE id = $1",
            &[&1i32],
        )
        .await
        .expect("update that moves a row");
    assert_eq!(moved, 1);
    assert_eq!(texts(&boss, "SELECT item FROM sales_2024").await.len(), 0);
    assert_eq!(
        texts(&boss, "SELECT item FROM sales_2025 ORDER BY id").await,
        ["anvil", "brick", "cable"]
    );

    // ATTACH looks at what is there, and DETACH leaves a table of its own.
    run(
        &boss,
        "CREATE TABLE sales_2026 (id int NOT NULL, day date NOT NULL, item text);
         INSERT INTO sales_2026 VALUES (4, '2026-02-01', 'drill'), (5, '2020-01-01', 'early')",
    )
    .await;
    let attach = "ALTER TABLE sales ATTACH PARTITION sales_2026 FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')";
    assert_eq!(fails(&boss, attach).await, "23514");
    run(&boss, "DELETE FROM sales_2026 WHERE id = 5").await;
    run(&boss, attach).await;
    let items = "SELECT item FROM sales ORDER BY id";
    assert_eq!(
        texts(&boss, items).await,
        ["anvil", "brick", "cable", "drill"]
    );
    run(&boss, "ALTER TABLE sales DETACH PARTITION sales_2025").await;
    assert_eq!(texts(&boss, items).await, ["drill"]);
    assert_eq!(
        texts(&boss, "SELECT count(*)::text FROM sales_2025").await,
        ["3"]
    );
    assert!(!srv.engine().is_poisoned());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn row_security_of_a_partitioned_table_holds_in_all_partitions() {
    let tls = Tls::new();
    let srv = tls.serve();
    let token = boot_token(&srv);
    let boss = tls.login(&srv, "postgres", &token).await.expect("postgres");
    run(
        &boss,
        "CREATE USER alice PASSWORD 'alice_pass';
         CREATE USER bob PASSWORD 'bob_pass';
         CREATE TABLE docs (id int PRIMARY KEY, tenant text NOT NULL, body text) PARTITION BY RANGE (id);
         CREATE TABLE docs_lo PARTITION OF docs FOR VALUES FROM (0) TO (100);
         CREATE TABLE docs_hi PARTITION OF docs FOR VALUES FROM (100) TO (200);
         INSERT INTO docs VALUES (1, 'alice', 'a1'), (2, 'bob', 'b1'), (101, 'alice', 'a2'), (102, 'bob', 'b2');
         ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON docs USING (tenant = current_user) WITH CHECK (tenant = current_user);
         GRANT SELECT, INSERT, UPDATE, DELETE ON docs TO alice, bob;
         GRANT CREATE ON SCHEMA public TO alice",
    )
    .await;
    let alice = tls.login(&srv, "alice", "alice_pass").await.expect("alice");
    let bob = tls.login(&srv, "bob", "bob_pass").await.expect("bob");

    let bodies = "SELECT body FROM docs ORDER BY id";
    assert_eq!(texts(&alice, bodies).await, ["a1", "a2"]);
    assert_eq!(texts(&bob, bodies).await, ["b1", "b2"]);
    assert_eq!(texts(&boss, bodies).await, ["a1", "b1", "a2", "b2"]);
    let by_key = alice
        .prepare("SELECT body FROM docs WHERE id = $1")
        .await
        .expect("prepare");
    for (id, seen) in [(1i32, 1usize), (2, 0), (101, 1), (102, 0)] {
        let rows = alice.query(&by_key, &[&id]).await.expect("look-up by key");
        assert_eq!(rows.len(), seen, "row {id}");
    }

    // The partitions are not hers to name, nor are they hers to change.
    for sql in [
        "SELECT * FROM docs_lo",
        "INSERT INTO docs_hi VALUES (150, 'alice', 'x')",
        "UPDATE docs_lo SET body = 'x'",
        "DELETE FROM docs_hi",
        "TRUNCATE docs",
        "ALTER TABLE docs DETACH PARTITION docs_lo",
        "CREATE TABLE docs_x PARTITION OF docs FOR VALUES FROM (200) TO (300)",
        "ALTER TABLE docs DISABLE ROW LEVEL SECURITY",
        // What she writes must be her own, wherever it goes.
        "INSERT INTO docs VALUES (150, 'bob', 'forged')",
        "UPDATE docs SET tenant = 'bob' WHERE id = 1",
        "UPDATE docs SET id = 150, tenant = 'bob' WHERE id = 1",
        "INSERT INTO docs VALUES (2, 'alice', 'x') ON CONFLICT (id) DO UPDATE SET body = 'x' WHERE 1 / (docs.id - 2) = 0",
        "INSERT INTO docs VALUES (102, 'alice', 'x') ON CONFLICT (id) DO UPDATE SET body = 'x' WHERE docs.body = 'no'",
        "MERGE INTO docs USING (VALUES (150)) s(x) ON docs.id = s.x WHEN NOT MATCHED THEN INSERT VALUES (s.x, 'bob', 'forged')",
    ] {
        assert_eq!(fails(&alice, sql).await, "42501", "{sql}");
    }
    run(
        &alice,
        "CREATE TABLE mine (id int NOT NULL, tenant text NOT NULL, body text)",
    )
    .await;
    assert_eq!(
        fails(
            &alice,
            "ALTER TABLE docs ATTACH PARTITION mine FOR VALUES FROM (200) TO (300)"
        )
        .await,
        "42501"
    );

    // Her own rows move between them, and those of others stay.
    for (sql, rows) in [
        ("UPDATE docs SET id = 150 WHERE id = 1", 1u64),
        ("UPDATE docs SET id = 151 WHERE id = 2", 0),
        ("UPDATE docs SET body = body || '!'", 2),
        ("DELETE FROM docs WHERE id IN (2, 102)", 0),
        (
            "INSERT INTO docs VALUES (3, 'alice', 'a3'), (103, 'alice', 'a4')",
            2,
        ),
        ("DELETE FROM docs WHERE id = 101", 1),
    ] {
        let n = alice
            .execute(sql, &[])
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(n, rows, "{sql}");
    }
    assert_eq!(texts(&alice, bodies).await, ["a3", "a4", "a1!"]);
    assert_eq!(texts(&bob, bodies).await, ["b1", "b2"]);
    assert_eq!(
        texts(&boss, "SELECT body FROM docs_hi ORDER BY id").await,
        ["b2", "a4", "a1!"]
    );
    let counts = "SELECT relname || ' ' || n_tup_ins || ' ' || n_tup_upd || ' ' || n_tup_del
        FROM pg_stat_user_tables WHERE relname IN ('docs_lo', 'docs_hi') ORDER BY 1";
    assert_eq!(
        texts(&boss, counts).await,
        ["docs_hi 4 2 1", "docs_lo 3 0 1"]
    );
    assert!(!srv.engine().is_poisoned());
}
