//! Phase 1 types and waits as an unmodified `tokio-postgres` client sees them.

use std::time::Duration;

use bloodgres::Server;
use tokio_postgres::types::{FromSql, Kind, ToSql, Type};
use tokio_postgres::{Client, NoTls};

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// An enum label, sent and received the way client libraries do it: as text of the enum's type.
#[derive(Debug, PartialEq)]
struct Label(String);

impl ToSql for Label {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut bytes::BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        assert_eq!(ty.name(), "status");
        self.0.as_str().to_sql(&Type::TEXT, out)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Enum(_))
    }

    tokio_postgres::types::to_sql_checked!();
}

impl<'a> FromSql<'a> for Label {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Label(std::str::from_utf8(raw)?.to_owned()))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Enum(_))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enums_arrays_json_and_rank_round_trip_in_binary() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect(&srv.url("app")).await;
    client
        .batch_execute(
            "CREATE TYPE status AS ENUM ('pending', 'done', 'archived');
             CREATE TABLE tasks (id BIGSERIAL PRIMARY KEY, state status NOT NULL, tags TEXT[], sizes INT[], meta JSONB)",
        )
        .await
        .expect("schema");

    // Preparing resolves the enum through pg_type and pg_enum.
    let insert = client
        .prepare("INSERT INTO tasks (state, tags, sizes, meta) VALUES ($1, $2, $3, $4) RETURNING state, tags, sizes, meta->'a'")
        .await
        .expect("prepare");
    let Kind::Enum(labels) = insert.params()[0].kind() else {
        panic!("expected an enum parameter, got {:?}", insert.params()[0]);
    };
    assert_eq!(labels, &["pending", "done", "archived"]);
    assert_eq!(insert.params()[1..], [Type::TEXT_ARRAY, Type::INT4_ARRAY, Type::JSONB]);

    let tags = vec![Some("a,b".to_owned()), None, Some("\"q\"".to_owned())];
    let row = client
        .query_one(
            &insert,
            &[&Label("done".into()), &tags, &vec![1_i32, -2], &serde_json::json!({ "a": [1, null] })],
        )
        .await
        .expect("insert");
    assert_eq!(row.get::<_, Label>(0), Label("done".into()));
    assert_eq!(row.get::<_, Vec<Option<String>>>(1), tags);
    assert_eq!(row.get::<_, Vec<i32>>(2), vec![1, -2]);
    assert_eq!(row.get::<_, serde_json::Value>(3), serde_json::json!([1, null]));

    let err = client.query_one(&insert, &[&Label("nope".into()), &tags, &vec![1_i32], &serde_json::json!(1)]).await.unwrap_err();
    assert_eq!(err.code().unwrap().code(), "22P02");

    // 'archived' sorts after 'done' only by declaration order.
    let later = client
        .query_one("SELECT count(*) FROM tasks WHERE state < $1 AND id = ANY($2)", &[&Label("archived".into()), &vec![1_i64, 9]])
        .await
        .expect("compare");
    assert_eq!(later.get::<_, i64>(0), 1);

    let rank = client
        .query_one("SELECT ts_rank(to_tsvector('english', $1), plainto_tsquery('english', $2))", &[&"query planners", &"planner"])
        .await
        .expect("rank");
    assert!(rank.get::<_, f32>(0) > 0.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writers_wait_for_an_open_alter_and_keep_their_rows() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let owner = connect(&url).await;
    let writer = connect(&url).await;
    owner
        .batch_execute("CREATE TABLE t (id BIGSERIAL PRIMARY KEY, n INT); CREATE INDEX t_n ON t (n); INSERT INTO t (n) VALUES (1)")
        .await
        .expect("schema");

    owner.batch_execute("BEGIN; ALTER TABLE t ALTER COLUMN n TYPE BIGINT").await.expect("alter");
    let mut write = tokio::spawn(async move {
        writer.batch_execute("INSERT INTO t (n) VALUES (7)").await.expect("insert");
        writer
    });
    assert!(tokio::time::timeout(Duration::from_millis(100), &mut write).await.is_err(), "the insert must wait");
    owner.batch_execute("ROLLBACK").await.expect("rollback");
    let writer = tokio::time::timeout(Duration::from_secs(5), write).await.expect("woken").expect("joined");

    let rows = writer.query("SELECT id FROM t WHERE n = 7", &[]).await.expect("lookup");
    assert_eq!(rows.len(), 1, "exactly one row, found through the index");
}

/// `write` waits while `owner` holds an uncommitted ALTER and finishes after its ROLLBACK.
async fn blocked_until_rollback<F>(owner: &Client, alter: &str, write: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    owner.batch_execute(&format!("BEGIN; {alter}")).await.expect("alter");
    let mut write = tokio::spawn(write);
    assert!(tokio::time::timeout(Duration::from_millis(100), &mut write).await.is_err(), "must wait for: {alter}");
    owner.batch_execute("ROLLBACK").await.expect("rollback");
    tokio::time::timeout(Duration::from_secs(5), write).await.expect("woken").expect("write failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_batch_runs_each_statement_once_and_prepared_writes_wait_too() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let owner = connect(&url).await;
    owner
        .batch_execute("CREATE TABLE log (id BIGSERIAL PRIMARY KEY); CREATE TABLE t (id BIGSERIAL PRIMARY KEY, n INT)")
        .await
        .expect("schema");

    let writer = connect(&url).await;
    blocked_until_rollback(&owner, "ALTER TABLE t RENAME COLUMN n TO m", async move {
        let replies = writer
            .simple_query("INSERT INTO log DEFAULT VALUES; INSERT INTO t (n) VALUES (1); SELECT count(*) FROM log")
            .await
            .expect("batch");
        assert_eq!(replies.iter().filter(|m| matches!(m, tokio_postgres::SimpleQueryMessage::CommandComplete(_))).count(), 3);
    })
    .await;
    let count = |sql: &'static str| async { owner.query_one(sql, &[]).await.expect(sql).get::<_, i64>(0) };
    assert_eq!(count("SELECT count(*) FROM log").await, 1, "statements before the wait must run once");
    assert_eq!(count("SELECT count(*) FROM t").await, 1);

    // Parse waits, and so does Bind of a statement prepared before the ALTER.
    let writer = connect(&url).await;
    let cached = writer.prepare("INSERT INTO t (n) VALUES ($1)").await.expect("prepare");
    let fresh = connect(&url).await;
    blocked_until_rollback(&owner, "ALTER TABLE t RENAME COLUMN n TO m", async move {
        fresh.execute("INSERT INTO t (n) VALUES ($1)", &[&2_i32]).await.expect("fresh statement");
    })
    .await;
    blocked_until_rollback(&owner, "ALTER TABLE t DROP COLUMN n", async move {
        writer.execute(&cached, &[&3_i32]).await.expect("cached statement");
    })
    .await;
    assert_eq!(count("SELECT count(*) FROM t WHERE n IS NOT NULL").await, 3);
}

// --- Regression tests of the Phase 1 review findings ---

fn code(err: &tokio_postgres::Error) -> String {
    err.code().map_or_else(|| format!("no SQLSTATE: {err}"), |c| c.code().to_owned())
}

/// SQLSTATE of a statement that must fail.
async fn fails(client: &Client, sql: &str) -> String {
    match client.batch_execute(sql).await {
        Ok(()) => panic!("must fail: {}", &sql[..sql.len().min(120)]),
        Err(err) => code(&err),
    }
}

/// Rows of a simple query, cells joined by `|`.
async fn rows(client: &Client, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    for msg in client.simple_query(sql).await.unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
        if let tokio_postgres::SimpleQueryMessage::Row(row) = msg {
            let cells: Vec<&str> = (0..row.len()).map(|i| row.get(i).unwrap_or("NULL")).collect();
            out.push(cells.join("|"));
        }
    }
    out
}

/// Start `sql` on its own task and check that it waits.
async fn waits(client: Client, sql: &str) -> tokio::task::JoinHandle<(Client, Result<(), tokio_postgres::Error>)> {
    let statement = sql.to_owned();
    let mut task = tokio::spawn(async move {
        let result = client.batch_execute(&statement).await;
        (client, result)
    });
    assert!(tokio::time::timeout(Duration::from_millis(80), &mut task).await.is_err(), "must wait: {sql}");
    task
}

async fn finish(
    task: tokio::task::JoinHandle<(Client, Result<(), tokio_postgres::Error>)>,
) -> (Client, Result<(), tokio_postgres::Error>) {
    tokio::time::timeout(Duration::from_secs(5), task).await.expect("still waiting").expect("joined")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c1_c2_c3_hostile_statements_fail_cleanly_and_the_server_lives_on() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect(&srv.url("app")).await;
    assert_eq!(fails(&client, &format!("SELECT 1::{}int4", "_".repeat(8000))).await, "42704");
    assert_eq!(fails(&client, &format!("SELECT 1::\"int4{}\"", "[]".repeat(8000))).await, "42704");

    let depth = 3000;
    let open: String = (0..depth).map(|i| format!("WITH a{i} AS (")).collect();
    assert_eq!(fails(&client, &format!("{open}SELECT 1{}", ") SELECT 1".repeat(depth))).await, "54000");
    for (head, open, tail, close) in [
        ("SELECT ", "(", "1", ")"),
        ("", "(", "SELECT 1", ")"),
        ("", "SELECT (", "SELECT 1", ")"),
        ("", "SELECT * FROM (", "SELECT 1", ") x"),
    ] {
        let sql = format!("{head}{}{tail}{}", open.repeat(depth), close.repeat(depth));
        assert_eq!(fails(&client, &sql).await, "54000", "nested {open}");
    }

    let doc = "lorem ".repeat(70_000) + "zebra";
    let vector = client.query_one("SELECT to_tsvector('simple', $1)::text", &[&doc]).await.expect("index a large document");
    assert!(vector.get::<_, String>(0).ends_with("'zebra':16383"));
    assert_eq!(rows(&client, "SELECT 1").await, ["1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c4_h1_rolled_back_ddl_touches_nobody_else() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let (a, b) = (connect(&url).await, connect(&url).await);
    a.batch_execute(
        "CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE t (id INT PRIMARY KEY, k INT);
         CREATE UNIQUE INDEX t_k ON t (k); CREATE INDEX t_plain ON t (k); INSERT INTO t VALUES (1, 10)",
    )
    .await
    .expect("schema");
    a.batch_execute("BEGIN; CREATE TABLE side (id INT); SAVEPOINT s; CREATE TABLE side2 (id INT)").await.expect("own DDL");
    b.batch_execute("ALTER TYPE mood ADD VALUE 'happy'; CREATE EXTENSION vector; DROP INDEX t_plain").await.expect("their DDL");
    a.batch_execute("ROLLBACK TO SAVEPOINT s; COMMIT").await.expect("rollback to savepoint");
    assert_eq!(rows(&a, "SELECT 'happy'::mood").await, ["happy"]);
    assert_eq!(rows(&a, "SELECT extname FROM pg_extension WHERE extname <> 'plpgsql'").await, ["vector"]);
    assert_eq!(rows(&a, "SELECT relname FROM pg_class WHERE relname IN ('t_plain', 'side', 'side2')").await, ["side"]);

    a.batch_execute("BEGIN; DROP INDEX t_k").await.expect("drop index");
    let task = waits(b, "INSERT INTO t VALUES (2, 10)").await;
    a.batch_execute("ROLLBACK").await.expect("rollback");
    let (b, result) = finish(task).await;
    assert_eq!(code(&result.unwrap_err()), "23505");
    b.batch_execute("INSERT INTO t VALUES (2, 11)").await.expect("the index is intact");
    assert_eq!(rows(&b, "SELECT id FROM t WHERE k = 11").await, ["2"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h2_readers_wait_for_an_open_alter() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let owner = connect(&url).await;
    owner.batch_execute("CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 2)").await.expect("schema");
    let reader = connect(&url).await;
    let cached = reader.prepare("SELECT n FROM t WHERE id = $1").await.expect("prepare");

    owner.batch_execute("BEGIN; ALTER TABLE t ADD COLUMN extra INT DEFAULT 9").await.expect("alter");
    let task = waits(connect(&url).await, "SELECT * FROM t").await;
    let mut fresh = {
        let client = connect(&url).await;
        tokio::spawn(async move { client.query_one("SELECT * FROM t WHERE id = $1", &[&1_i32]).await.map(|r| r.len()) })
    };
    let mut again = tokio::spawn(async move { reader.query_one(&cached, &[&1_i32]).await.map(|r| r.get::<_, i32>(0)) });
    assert!(tokio::time::timeout(Duration::from_millis(80), &mut fresh).await.is_err(), "Parse must wait");
    assert!(tokio::time::timeout(Duration::from_millis(20), &mut again).await.is_err(), "Bind must wait");
    owner.batch_execute("ROLLBACK").await.expect("rollback");
    finish(task).await.1.expect("simple query");
    assert_eq!(fresh.await.expect("joined").expect("fresh"), 2, "the column that was rolled back was never seen");
    assert_eq!(again.await.expect("joined").expect("cached"), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h3_a_waiting_upsert_applies_once() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let owner = connect(&url).await;
    owner
        .batch_execute("CREATE TABLE c (id INT PRIMARY KEY, n INT, tag INT UNIQUE); INSERT INTO c VALUES (1, 0, 1), (2, 0, 2)")
        .await
        .expect("schema");
    owner.batch_execute("BEGIN; INSERT INTO c VALUES (9, 0, 99)").await.expect("block tag 99");
    let writer = connect(&url).await;
    writer.batch_execute("BEGIN").await.expect("begin");
    let task = waits(
        writer,
        "INSERT INTO c VALUES (1, 0, 1), (2, 0, 2) ON CONFLICT (id) DO UPDATE
         SET n = c.n + 1, tag = CASE WHEN c.id = 2 THEN 99 ELSE c.tag END",
    )
    .await;
    owner.batch_execute("ROLLBACK").await.expect("rollback");
    let (writer, result) = finish(task).await;
    result.expect("upsert");
    writer.batch_execute("COMMIT").await.expect("commit");
    assert_eq!(rows(&owner, "SELECT id, n, tag FROM c ORDER BY id").await, ["1|1|1", "2|1|99"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h4_a_deadlock_ends_in_40p01_and_the_other_session_goes_on() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let (a, b) = (connect(&url).await, connect(&url).await);
    a.batch_execute("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0), (2, 0)").await.expect("schema");
    a.batch_execute("BEGIN; UPDATE t SET v = 1 WHERE id = 1").await.expect("a holds 1");
    b.batch_execute("BEGIN; UPDATE t SET v = 2 WHERE id = 2").await.expect("b holds 2");
    let task = waits(a, "UPDATE t SET v = 1 WHERE id = 2").await;
    assert_eq!(fails(&b, "UPDATE t SET v = 2 WHERE id = 1").await, "40P01");
    b.batch_execute("ROLLBACK").await.expect("rollback");
    let (a, result) = finish(task).await;
    result.expect("the survivor gets the lock");
    a.batch_execute("COMMIT").await.expect("commit");
    assert_eq!(rows(&b, "SELECT v FROM t").await, ["1", "1"]);

    // The wait may also begin while a statement is parsed: each reads the table the other alters.
    a.batch_execute("CREATE TABLE x (id INT); CREATE TABLE y (id INT)").await.expect("schema");
    a.batch_execute("BEGIN; ALTER TABLE x ADD COLUMN n INT").await.expect("a alters x");
    b.batch_execute("BEGIN; ALTER TABLE y ADD COLUMN n INT").await.expect("b alters y");
    let mut parsing = tokio::spawn(async move {
        let result = a.query("SELECT * FROM y", &[]).await.map(|r| r.len());
        (a, result)
    });
    assert!(tokio::time::timeout(Duration::from_millis(80), &mut parsing).await.is_err(), "Parse must wait");
    let err = tokio::time::timeout(Duration::from_secs(2), b.query("SELECT * FROM x", &[])).await.expect("no hang").unwrap_err();
    assert_eq!(code(&err), "40P01");
    b.batch_execute("ROLLBACK").await.expect("rollback");
    let (a, result) = tokio::time::timeout(Duration::from_secs(5), parsing).await.expect("still waiting").expect("joined");
    assert_eq!(result.expect("the survivor reads y"), 0);
    a.batch_execute("COMMIT").await.expect("commit");

    // Session-level advisory locks belong to no transaction and still count, also in autocommit.
    a.batch_execute("SELECT pg_advisory_lock(1)").await.expect("lock 1");
    b.batch_execute("SELECT pg_advisory_lock(2)").await.expect("lock 2");
    let task = waits(a, "SELECT pg_advisory_lock(2)").await;
    assert_eq!(fails(&b, "SELECT pg_advisory_lock(1)").await, "40P01");
    drop(b);
    finish(task).await.1.expect("a closed session frees its locks");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h5_stale_locks_fail_and_shared_locks_coexist() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let (a, b) = (connect(&url).await, connect(&url).await);
    a.batch_execute("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0)").await.expect("schema");
    a.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ").await.expect("begin");
    assert_eq!(rows(&a, "SELECT v FROM t").await, ["0"]);
    b.batch_execute("UPDATE t SET v = 1").await.expect("update");
    assert_eq!(fails(&a, "SELECT v FROM t FOR UPDATE").await, "40001");
    a.batch_execute("ROLLBACK; BEGIN").await.expect("restart");
    b.batch_execute("BEGIN").await.expect("begin");
    for reader in [&a, &b] {
        let read = tokio::time::timeout(Duration::from_secs(1), rows(reader, "SELECT v FROM t FOR SHARE")).await;
        assert_eq!(read.expect("shared locks must not wait"), ["1"]);
    }
    let task = waits(connect(&url).await, "UPDATE t SET v = 2").await;
    a.batch_execute("COMMIT").await.expect("commit");
    assert!(!task.is_finished());
    b.batch_execute("COMMIT").await.expect("commit");
    finish(task).await.1.expect("update after both");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h6_a_multi_statement_simple_query_is_atomic() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let (a, b) = (connect(&url).await, connect(&url).await);
    a.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); CREATE TABLE log (id INT)").await.expect("schema");
    assert_eq!(fails(&a, "INSERT INTO t VALUES (1); SELECT 1/0").await, "22012");
    assert_eq!(rows(&b, "SELECT count(*) FROM t").await, ["0"]);
    a.batch_execute("INSERT INTO t VALUES (2)").await.expect("the session is not left in a failed transaction");
    assert_eq!(fails(&a, "CREATE TABLE gone (id INT); INSERT INTO nowhere VALUES (1)").await, "42P01");
    assert_eq!(fails(&a, "SELECT * FROM gone").await, "42P01");

    // A batch that waits half-way keeps what it did, but nobody sees it before the end.
    b.batch_execute("BEGIN; INSERT INTO t VALUES (3)").await.expect("hold 3");
    let task = waits(a, "INSERT INTO log VALUES (1); INSERT INTO t VALUES (3); INSERT INTO log VALUES (2)").await;
    assert_eq!(rows(&b, "SELECT count(*) FROM log").await, ["0"]);
    b.batch_execute("COMMIT").await.expect("commit");
    let (a, result) = finish(task).await;
    assert_eq!(code(&result.unwrap_err()), "23505");
    assert_eq!(rows(&a, "SELECT count(*) FROM log").await, ["0"], "the duplicate undoes the whole batch");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h7_to_h12_values_defaults_and_settings() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect(&srv.url("app")).await;
    client
        .batch_execute(
            "CREATE TABLE e (id SERIAL PRIMARY KEY, sum INT DEFAULT (1 + 2), x TEXT, s SMALLINT, at TIMESTAMPTZ DEFAULT now(),
                             d DATE, name VARCHAR(3))",
        )
        .await
        .expect("schema");
    client.batch_execute("INSERT INTO e (x, d) VALUES ('a', '2029-12-31')").await.expect("insert");
    assert_eq!(rows(&client, "SELECT sum, x, d FROM e").await, ["3|a|2029-12-31"]);

    // now() is the time of the wall clock, in ISO 8601.
    let at = rows(&client, "SELECT at FROM e").await.remove(0);
    assert!(at.len() >= 22 && &at[4..5] == "-" && &at[10..11] == " " && at.ends_with("+00"), "{at}");
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_secs() as i64;
    let days = rows(&client, "SELECT now()::date").await.remove(0);
    let year: i64 = days[..4].parse().expect("year");
    assert!((year - 1970 - unix / 31_556_952).abs() <= 1, "{days}");
    tokio::time::sleep(Duration::from_millis(5)).await;
    client.batch_execute("INSERT INTO e (x, d) VALUES ('b', '2030-01-02')").await.expect("insert");
    assert_eq!(rows(&client, "SELECT count(DISTINCT at) FROM e").await, ["2"], "DEFAULT now() is evaluated by each INSERT");

    client
        .batch_execute(
            "CREATE TABLE tokens (id UUID PRIMARY KEY DEFAULT gen_random_uuid(), \
             expires_at TIMESTAMPTZ DEFAULT (now() + interval '10 minutes'));
             INSERT INTO tokens DEFAULT VALUES; INSERT INTO tokens DEFAULT VALUES",
        )
        .await
        .expect("DEFAULT expressions");
    assert_eq!(
        rows(&client, "SELECT count(DISTINCT id), min(expires_at) > now() FROM tokens").await,
        ["2|t"]
    );
    for (sql, want) in [
        ("INSERT INTO e (s) VALUES (32768)", "22003"),
        ("INSERT INTO e (sum) VALUES (2147483648)", "22003"),
        ("SELECT 'NaN'::float8::bigint", "22003"),
        ("SELECT '-Infinity'::float8::int4", "22003"),
        ("INSERT INTO e (name) VALUES ('four')", "22001"),
        ("CREATE TABLE z (a INT, b INT DEFAULT a + 1)", "0A000"),
        ("CREATE TABLE z (at TIMESTAMPTZ DEFAULT gen_random_uuid())", "42804"),
        ("CREATE INDEX z ON e USING hash (x, name)", "0A000"),
        ("ALTER TABLE e ALTER COLUMN x TYPE INT USING (SELECT 1)", "0A000"),
        ("SELECT 'open", "42601"),
        ("SELECT 1 /* open", "42601"),
    ] {
        assert_eq!(fails(&client, sql).await, want, "{sql}");
    }
    assert_eq!(rows(&client, "SELECT 2.7::float8::bigint, (-2.5)::float8::int4").await, ["3|-3"]);

    client.batch_execute("ALTER SEQUENCE e_id_seq RESTART WITH 40").await.expect("restart");
    assert_eq!(rows(&client, "INSERT INTO e (x) VALUES ('c') RETURNING id").await, ["40"]);
    client.batch_execute("BEGIN; SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").await.expect("set");
    assert_eq!(rows(&client, "SHOW transaction_isolation").await, ["serializable"]);
    client.batch_execute("COMMIT").await.expect("commit");
    assert_eq!(rows(&client, "SHOW transaction_isolation").await, ["read committed"]);
}

/// A parameter in text format, which the driver itself never sends for these types.
#[derive(Debug)]
struct AsText(&'static str);

impl ToSql for AsText {
    fn to_sql(
        &self,
        _: &Type,
        out: &mut bytes::BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.extend_from_slice(self.0.as_bytes());
        Ok(tokio_postgres::types::IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> tokio_postgres::types::Format {
        tokio_postgres::types::Format::Text
    }

    tokio_postgres::types::to_sql_checked!();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h8_text_format_dates_and_times_compare_as_such() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect(&srv.url("app")).await;
    client
        .batch_execute(
            "CREATE TABLE e (id INT PRIMARY KEY, at TIMESTAMPTZ, plain TIMESTAMP, d DATE);
             INSERT INTO e VALUES (1, '2029-12-31 23:59:59', '2029-12-31 23:59:59', '2029-12-31'), (2, '2030-01-01 00:00:01', '2030-01-01 00:00:01', '2030-01-01')",
        )
        .await
        .expect("schema");
    for (sql, param, want) in [
        ("SELECT id FROM e WHERE at > $1", "2030-01-01 00:00:00", 2),
        ("SELECT id FROM e WHERE at < $1", "2030-01-01 02:00:00+02", 1),
        ("SELECT id FROM e WHERE plain > $1", "2030-01-01 00:00:00", 2),
        ("SELECT id FROM e WHERE d = $1", "2029-12-31", 1),
    ] {
        let found = client.query(sql, &[&AsText(param)]).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(found.iter().map(|r| r.get::<_, i32>(0)).collect::<Vec<_>>(), [want], "{sql}");
    }
    for bad in ["soon", "2030-13-01"] {
        let err = client.query("SELECT id FROM e WHERE at > $1", &[&AsText(bad)]).await.unwrap_err();
        assert!(matches!(code(&err).as_str(), "22P02" | "22007" | "22008"), "{bad}: {}", code(&err));
    }
}
