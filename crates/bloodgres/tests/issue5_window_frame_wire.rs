//! Window frame clauses (issue #5): the probes of `fixtures/issue5_window_frames.txt`, whose
//! expected results come from PostgreSQL 18, plus parameters, EXPLAIN, and views through pg_dump.
//! Those of `fixtures/issue5_window_order.txt` are about the order in which the rows come back.
//!
//! In the fixture `> sql` starts a probe, `| a | b` is a row it returns and `! 42P20 text` its
//! error. A probe that starts with `~ ` compares only the SQLSTATE, where the wording of the engine
//! differs outside of window functions too. To record the fixture again:
//! `BLOODGRES_ORACLE_URL=postgres://... cargo test --test issue5_window_frame_wire`, which also
//! runs the parameter test there.

use std::fmt::Write as _;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bloodgres::Server;
use bytes::BytesMut;
use tokio_postgres::types::{Format, IsNull, ToSql, Type};
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

async fn connect(url: &str) -> Client {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

async fn answer(client: &Client, sql: &str) -> String {
    let mut out = String::new();
    match client.simple_query(sql).await {
        Ok(msgs) => {
            for msg in msgs {
                if let SimpleQueryMessage::Row(row) = msg {
                    for i in 0..row.len() {
                        let _ = write!(out, "| {} ", row.get(i).unwrap_or("NULL"));
                    }
                    out.truncate(out.trim_end().len());
                    out.push('\n');
                }
            }
        }
        Err(e) => {
            let db = e.as_db_error().unwrap_or_else(|| panic!("{sql}: {e}"));
            let _ = writeln!(out, "! {} {}", db.code().code(), db.message());
        }
    }
    out
}

/// The `(probe, expected)` pairs of the fixture.
fn probes(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if let Some(sql) = line.strip_prefix("> ") {
            out.push((sql.to_string(), String::new()));
        } else if let Some((_, want)) = out.last_mut() {
            want.push_str(line);
            want.push('\n');
        }
    }
    out
}

#[tokio::test]
async fn probes_answer_as_postgresql_18() {
    replay("issue5_window_frames.txt", 300).await;
}

#[tokio::test]
async fn rows_come_in_the_order_of_postgresql_18() {
    replay("issue5_window_order.txt", 150).await;
}

/// Run the probes of a fixture, which has more than `least`, in a server of their own.
async fn replay(name: &str, least: usize) {
    let text = std::fs::read_to_string(fixture(name)).expect("fixture");
    let probes = probes(&text);
    if let Ok(url) = std::env::var("BLOODGRES_ORACLE_URL") {
        let pg = connect(&url).await;
        let mut out = String::new();
        for (sql, _) in &probes {
            let got = answer(&pg, sql.trim_start_matches("~ ")).await;
            let _ = write!(out, "> {sql}\n{got}");
        }
        std::fs::write(fixture(name), out).expect("write fixture");
        return;
    }
    assert!(probes.len() > least, "only {} probes", probes.len());
    let srv = Server::in_memory().expect("start server");
    let c = connect(&srv.url("postgres")).await;
    let mut wrong = String::new();
    for (sql, want) in &probes {
        let sql_text = sql.trim_start_matches("~ ");
        let mut got = answer(&c, sql_text).await;
        let mut want = want.clone();
        if sql.starts_with("~ ") {
            got.truncate(7);
            want.truncate(7);
        }
        if got != want {
            let _ = write!(wrong, "{sql_text}\n want {want} got  {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// A parameter in text format, for any type.
#[derive(Debug)]
struct Text(&'static str);

impl ToSql for Text {
    fn to_sql(
        &self,
        _: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }
    tokio_postgres::types::to_sql_checked!();
}

#[tokio::test]
async fn offsets_are_typed_and_bound_as_parameters() {
    let srv = Server::in_memory().expect("start server");
    let c = connect(&std::env::var("BLOODGRES_ORACLE_URL").unwrap_or_else(|_| srv.url("postgres"))).await;
    c.batch_execute(
        "CREATE TEMP TABLE p (id int PRIMARY KEY, b bigint, n numeric, f float8, r real, d date, ts timestamptz);
         INSERT INTO p SELECT x, x, x / 2.0, x, x, date '2024-01-01' + x, timestamptz '2024-01-01 00:00+00' + x * interval '1 hour' FROM generate_series(1, 6) x",
    )
    .await
    .unwrap();
    // (window, parameter type, value, the counts PostgreSQL 18 gives)
    let cases = [
        ("ORDER BY id ROWS $1 PRECEDING", Type::INT8, "2", "1 2 3 3 3 3"),
        ("ORDER BY id GROUPS BETWEEN CURRENT ROW AND $1 FOLLOWING", Type::INT8, "1", "2 2 2 2 2 1"),
        ("ORDER BY id RANGE $1 PRECEDING", Type::INT4, "3", "1 2 3 4 4 4"),
        ("ORDER BY b RANGE $1 PRECEDING", Type::INT8, "1", "1 2 2 2 2 2"),
        ("ORDER BY n RANGE $1 PRECEDING", Type::NUMERIC, "0.5", "1 2 2 2 2 2"),
        ("ORDER BY f RANGE $1 PRECEDING", Type::FLOAT8, "1.5", "1 2 2 2 2 2"),
        ("ORDER BY r RANGE $1 PRECEDING", Type::FLOAT8, "2", "1 2 3 3 3 3"),
        ("ORDER BY d RANGE $1 PRECEDING", Type::INTERVAL, "2 days", "1 2 3 3 3 3"),
        ("ORDER BY ts DESC RANGE $1 PRECEDING", Type::INTERVAL, "90 minutes", "2 2 2 2 2 1"),
    ];
    for (window, ty, value, want) in cases {
        let sql = format!(
            "SELECT string_agg(c::text, ' ' ORDER BY id) FROM (SELECT id, count(*) OVER ({window}) AS c FROM p) q"
        );
        let stmt = c.prepare(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(stmt.params(), std::slice::from_ref(&ty), "{sql}");
        let row = c.query_one(&stmt, &[&Text(value)]).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(row.get::<_, &str>(0), want, "{sql}");
    }
    let stmt = c
        .prepare("SELECT nth_value(id, $1) OVER (ORDER BY id ROWS BETWEEN $2 PRECEDING AND $3 FOLLOWING) FROM p ORDER BY id")
        .await
        .unwrap();
    assert_eq!(stmt.params(), [Type::INT4, Type::INT8, Type::INT8]);
    let rows = c.query(&stmt, &[&2i32, &1i64, &0i64]).await.unwrap();
    let got: Vec<Option<i32>> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(got, [None, Some(2), Some(3), Some(4), Some(5), Some(6)]);
    for (bad, code) in [(Some(-1i64), "22013"), (None, "22004")] {
        let e = c.query(&stmt, &[&2i32, &bad, &0i64]).await.unwrap_err();
        assert_eq!(e.code().unwrap().code(), code);
    }
}

#[tokio::test]
async fn moving_frames_do_not_go_over_every_row_of_the_frame() {
    let srv = Server::in_memory().expect("start server");
    let c = connect(&srv.url("postgres")).await;
    let began = Instant::now();
    // 20,000 frames of 5,000 rows: 100,000,000 rows if each were read again, over the engine's limit.
    let row = c
        .query_one(
            "SELECT sum(s)::text, sum(m)::text, sum(b)::text, sum(e)::text FROM (SELECT sum(x) OVER w AS s, min(x) OVER w AS m, max(x % 7) OVER w AS b,
                 count(*) OVER (ORDER BY x ROWS 4999 PRECEDING EXCLUDE CURRENT ROW) AS e
               FROM generate_series(1, 20000) x WINDOW w AS (ORDER BY x ROWS 4999 PRECEDING)) q",
            &[],
        )
        .await
        .unwrap();
    let got: Vec<&str> = (0..4).map(|i| row.get(i)).collect();
    assert_eq!(got, ["770920835000", "112527500", "119985", "87482500"]);
    assert!(began.elapsed() < Duration::from_secs(30), "{:?}", began.elapsed());
    // What has to read its frames again stops at the statement timeout.
    c.batch_execute("SET statement_timeout = '100ms'").await.unwrap();
    for sql in [
        "SELECT max(s) FROM (SELECT sum(x::float8) OVER (ORDER BY x ROWS 19999 PRECEDING) AS s FROM generate_series(1, 200000) x) q",
        "SELECT sum(length(s)) FROM (SELECT string_agg('x', ',') OVER (ORDER BY x ROWS 999 PRECEDING) AS s FROM generate_series(1, 100000) x) q",
    ] {
        assert_eq!(c.simple_query(sql).await.unwrap_err().code().unwrap().code(), "57014", "{sql}");
    }
}

#[cfg(unix)]
const PG18_DOCKER_IMAGE: &str = "pgvector/pgvector:pg18";

#[cfg(unix)]
enum Pg18Client {
    Native(PathBuf),
    Docker,
}

#[cfg(unix)]
fn is_pg18_binary(path: &Path) -> bool {
    path.is_file()
        && Command::new(path)
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("(PostgreSQL) 18."))
            .unwrap_or(false)
}

#[cfg(unix)]
fn find_pg18_tool(name: &str) -> Option<Pg18Client> {
    let pg18_bin = PathBuf::from("/usr/lib/postgresql/18/bin").join(name);
    if is_pg18_binary(&pg18_bin) {
        return Some(Pg18Client::Native(pg18_bin));
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(name);
            if is_pg18_binary(&candidate) {
                return Some(Pg18Client::Native(candidate));
            }
        }
    }
    let has_docker_pg18 = Command::new("docker")
        .args(["image", "inspect", PG18_DOCKER_IMAGE])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if has_docker_pg18 {
        return Some(Pg18Client::Docker);
    }
    None
}

#[cfg(unix)]
#[tokio::test]
async fn views_with_frames_explain_and_survive_pg_dump() {
    let srv = Server::in_memory().expect("start server");
    let c = connect(&srv.url("postgres")).await;
    c.batch_execute(
        "CREATE TABLE w (id int PRIMARY KEY, g text, v int, ts timestamp);
         CREATE VIEW f1 AS SELECT id, sum(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE TIES) AS s,
             count(*) OVER (ORDER BY ts RANGE BETWEEN interval '1 month' PRECEDING AND '3 days' FOLLOWING) AS c FROM w;
         CREATE VIEW f2 AS SELECT id, nth_value(v, 2) OVER \"My Win\" AS n, first_value(v) OVER (\"My Win\" GROUPS BETWEEN UNBOUNDED PRECEDING AND 1 FOLLOWING EXCLUDE NO OTHERS) AS f
             FROM w WINDOW \"My Win\" AS (ORDER BY id DESC)",
    )
    .await
    .unwrap();
    const ROWS: &str = "INSERT INTO public.w VALUES (1, 'a', 10, '2024-01-31'), (2, 'a', 20, '2024-02-01'), (3, 'b', 30, '2024-02-29'), (4, 'b', 40, NULL)";
    c.batch_execute(ROWS).await.unwrap();
    for sql in ["EXPLAIN SELECT * FROM f1", "EXPLAIN ANALYZE SELECT * FROM f2", "EXPLAIN (FORMAT JSON) SELECT sum(v) OVER (ORDER BY id ROWS 1 PRECEDING) FROM w"] {
        let plan = answer(&c, sql).await;
        assert!(plan.contains("WindowAgg"), "{sql}: {plan}");
    }
    const VIEWS: [(&str, &str); 2] = [
        ("SELECT * FROM f1 ORDER BY id", "| 1 | 10 | 2\n| 2 | 30 | 2\n| 3 | 30 | 3\n| 4 | 70 | 1\n"),
        ("SELECT * FROM f2 ORDER BY id", "| 1 | 30 | 40\n| 2 | 30 | 40\n| 3 | 30 | 40\n| 4 | NULL | 40\n"),
    ];
    for (sql, want) in VIEWS {
        assert_eq!(answer(&c, sql).await, want, "{sql}");
    }
    let Some(pg_dump) = find_pg18_tool("pg_dump") else {
        eprintln!("skipping the pg_dump round trip: PostgreSQL 18 pg_dump not found (install PG 18 or pull {PG18_DOCKER_IMAGE})");
        return;
    };
    let url = srv.tcp_url("postgres");
    let out = tokio::task::spawn_blocking(move || match pg_dump {
        Pg18Client::Native(bin) => Command::new(bin).arg("--schema-only").arg(&url).output(),
        Pg18Client::Docker => Command::new("docker")
            .args(["run", "--rm", "--network", "host", PG18_DOCKER_IMAGE, "pg_dump", "--schema-only"])
            .arg(&url)
            .output(),
    })
    .await
    .unwrap()
    .expect("run PostgreSQL 18 pg_dump");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(
        raw.contains("Dumped by pg_dump version 18."),
        "expected PostgreSQL 18 pg_dump output:\n{raw}"
    );
    let dump: String = raw
        .lines()
        .filter(|l| !l.starts_with('\\'))
        .map(|l| format!("{l}\n"))
        .collect();
    let copy = Server::in_memory().expect("start server");
    connect(&copy.url("postgres")).await.batch_execute(&dump).await.unwrap_or_else(|e| panic!("{e:?}\n{dump}"));
    let c = connect(&copy.url("postgres")).await;
    c.batch_execute(ROWS).await.unwrap();
    for (sql, want) in VIEWS {
        assert_eq!(answer(&c, sql).await, want, "restored: {sql}");
    }
}
