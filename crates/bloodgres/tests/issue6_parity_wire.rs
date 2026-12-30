//! Issue #6 over the wire: `age()`, the fields of errors and notices, generated constraint names, `\.` in
//! COPY CSV, the text of `real` and `vector`, and which extensions exist. Expected values come from
//! PostgreSQL 18 (pgvector/pgvector:pg18). The bulk of them are the transcript `PG18` in
//! `blood/pkg/bloodgres/src/issue6_parity_test.blood`, whose head describes its format.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bloodgres::Server;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, stream};
use tokio_postgres::error::DbError;
use tokio_postgres::types::{FromSql, Type};
use tokio_postgres::{AsyncMessage, Client, NoTls, SimpleQueryMessage};

// ---- The transcript ----

/// A connection that shows messages as the transcript writes them.
struct Raw(TcpStream);

impl Raw {
    fn connect(server: &Server, database: &str) -> Self {
        let url = server.tcp_url(database);
        let token = url
            .split_once("postgres:")
            .and_then(|(_, rest)| rest.trim_start_matches("//postgres:").split_once('@'))
            .expect("token in URL")
            .0
            .to_owned();
        let stream = TcpStream::connect(("127.0.0.1", server.port())).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("read timeout");
        let mut raw = Raw(stream);
        let mut startup = 196_608u32.to_be_bytes().to_vec();
        startup.extend_from_slice(b"user\0postgres\0database\0");
        startup.extend_from_slice(database.as_bytes());
        startup.extend_from_slice(b"\0\0");
        let len = u32::try_from(startup.len() + 4).unwrap();
        raw.0.write_all(&len.to_be_bytes()).expect("startup length");
        raw.0.write_all(&startup).expect("startup");
        loop {
            match raw.receive() {
                (b'R', body) if body == [0, 0, 0, 3] => {
                    raw.send(b'p', &[token.as_bytes(), b"\0"].concat())
                }
                (b'E', body) => panic!("cannot connect: {}", String::from_utf8_lossy(&body)),
                (b'Z', _) => return raw,
                _ => {}
            }
        }
    }

    fn send(&mut self, tag: u8, body: &[u8]) {
        let mut out = vec![tag];
        out.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_be_bytes());
        out.extend_from_slice(body);
        self.0.write_all(&out).expect("send");
    }

    fn receive(&mut self) -> (u8, Vec<u8>) {
        let mut head = [0u8; 5];
        self.0.read_exact(&mut head).expect("message head");
        let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len - 4];
        self.0.read_exact(&mut body).expect("message body");
        (head[0], body)
    }

    fn ask(&mut self, sql: &str, copy: &str) -> String {
        self.send(b'Q', &[sql.as_bytes(), b"\0"].concat());
        let mut notices = String::new();
        let mut rest: Vec<String> = Vec::new();
        let mut failed = false;
        loop {
            let (tag, body) = self.receive();
            match tag {
                b'Z' => break,
                b'G' => {
                    self.send(b'd', copy.as_bytes());
                    self.send(b'c', b"");
                }
                b'N' | b'E' => {
                    let mut fields: Vec<_> = body
                        .split(|b| *b == 0)
                        .filter(|f| !f.is_empty() && !b"FLRVpqP".contains(&f[0]))
                        .map(String::from_utf8_lossy)
                        .collect();
                    fields.sort_by_key(|f| f.as_bytes()[0]);
                    let line = format!("=> {} {}\n", tag as char, escape(&fields.join(" | ")));
                    if tag == b'N' {
                        notices.push_str(&line);
                    } else {
                        failed = true;
                        rest.push(line);
                    }
                }
                b'T' => {
                    let mut line = String::from("=> T");
                    let mut at = 2;
                    while at < body.len() {
                        at += body[at..].iter().position(|b| *b == 0).unwrap() + 1;
                        let oid = u32::from_be_bytes(body[at + 6..at + 10].try_into().unwrap());
                        if oid >= 16_384 {
                            line.push_str(" x");
                        } else {
                            line.push_str(&format!(" {oid}"));
                        }
                        at += 18;
                    }
                    rest.push(line + "\n");
                }
                b'D' => {
                    let mut cells = Vec::new();
                    let mut at = 2;
                    while at < body.len() {
                        let len = i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
                        at += 4;
                        match usize::try_from(len) {
                            Ok(len) => {
                                cells.push(String::from_utf8_lossy(&body[at..at + len]).into_owned());
                                at += len;
                            }
                            Err(_) => cells.push("NULL".to_owned()),
                        }
                    }
                    rest.push(format!("=> D {}\n", escape(&cells.join(" ¦ "))));
                }
                b'C' => rest.push(format!(
                    "=> C {}\n",
                    String::from_utf8_lossy(&body[..body.len() - 1])
                )),
                b'd' => rest.push(format!("=> d {}\n", escape(&String::from_utf8_lossy(&body)))),
                _ => {}
            }
        }
        if failed {
            rest.retain(|line| !line.starts_with("=> T"));
        }
        notices + &rest.concat()
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => match chars.next().expect("escaped character") {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                other => other,
            },
            c => c,
        });
    }
    out
}

struct Step {
    section: String,
    sql: String,
    copy: String,
    want: String,
}

fn transcript() -> Vec<Step> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../blood/pkg/bloodgres/src/issue6_parity_test.blood");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let text = text
        .split_once("const PG18: str = r#\"\n")
        .and_then(|(_, rest)| rest.split_once("\n\"#\n"))
        .expect("PG18")
        .0;
    let mut steps: Vec<Step> = Vec::new();
    let mut section = "";
    let mut open = false;
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("-- section ") {
            section = name;
            open = false;
        } else if let Some(data) = line.strip_prefix("<= ") {
            steps.last_mut().unwrap().copy = unescape(data);
        } else if line.starts_with("=> ") {
            let want = &mut steps.last_mut().unwrap().want;
            want.push_str(line);
            want.push('\n');
            open = false;
        } else if open {
            let sql = &mut steps.last_mut().unwrap().sql;
            sql.push('\n');
            sql.push_str(line);
        } else if !line.is_empty() {
            steps.push(Step {
                section: section.to_owned(),
                sql: line.to_owned(),
                copy: String::new(),
                want: String::new(),
            });
            open = true;
        }
    }
    steps
}

#[test]
fn every_statement_of_the_transcript_gets_the_answer_of_postgresql() {
    let server = Server::in_memory().expect("start server");
    let mut admin = Raw::connect(&server, "postgres");
    let mut conn: Option<(String, Raw)> = None;
    let mut wrong = String::new();
    let steps = transcript();
    assert!(steps.len() > 700, "only {} statements read", steps.len());
    for step in &steps {
        if conn.as_ref().is_none_or(|(name, _)| *name != step.section) {
            let database = format!("i6_{}", step.section);
            admin.ask(&format!("create database {database}"), "");
            conn = Some((step.section.clone(), Raw::connect(&server, &database)));
        }
        let got = conn.as_mut().unwrap().1.ask(&step.sql, &step.copy);
        if got != step.want {
            wrong.push_str(&format!(
                "[{}] {}\nPostgreSQL 18:\n{}Bloodgres:\n{got}\n",
                step.section, step.sql, step.want
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

// ---- tokio-postgres ----

/// A client, and the notices that it gets.
async fn connect(url: &str) -> (Client, mpsc::Receiver<DbError>) {
    let (client, mut conn) = tokio_postgres::connect(url, NoTls)
        .await
        .unwrap_or_else(|e| panic!("connect failed for {url}: {e:?}"));
    let (tx, rx) = mpsc::channel();
    tokio::spawn(async move {
        let mut messages = stream::poll_fn(move |cx| conn.poll_message(cx));
        while let Some(Ok(message)) = messages.next().await {
            if let AsyncMessage::Notice(notice) = message {
                let _ = tx.send(notice);
            }
        }
    });
    (client, rx)
}

async fn failure(client: &Client, sql: &str) -> DbError {
    let error = client.batch_execute(sql).await.expect_err(sql);
    error.as_db_error().unwrap_or_else(|| panic!("{sql}: {error:?}")).clone()
}

/// The rows of a simple query, cells joined by `|`.
async fn texts(client: &Client, sql: &str) -> Vec<String> {
    let messages = client.simple_query(sql).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    messages
        .iter()
        .filter_map(|m| match m {
            SimpleQueryMessage::Row(row) => Some(
                (0..row.len())
                    .map(|i| row.get(i).unwrap_or("NULL"))
                    .collect::<Vec<_>>()
                    .join("|"),
            ),
            _ => None,
        })
        .collect()
}

/// A value as it is on the wire.
struct Wire(Vec<u8>);

impl<'a> FromSql<'a> for Wire {
    fn from_sql(
        _: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Wire(raw.to_vec()))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

#[tokio::test]
async fn clients_see_the_fields_of_errors_and_notices() {
    let server = Server::in_memory().expect("start server");
    let (client, notices) = connect(&server.url("app")).await;
    client
        .batch_execute(
            "create table firm (firm_id int, k text, n int check (n > 0), primary key (firm_id, k)); \
             insert into firm values (1, 'a', 1); \
             create table person (id int primary key, firm_id int, k text, \
                 foreign key (firm_id, k) references firm); \
             create function refuse() returns trigger language plpgsql as $$ begin \
                 raise exception 'no % for you', tg_table_name using errcode = 'P0777', detail = 'the detail', \
                     hint = 'the hint', column = 'c', constraint = 'k', datatype = 'd', table = 't', schema = 's'; \
             end $$; \
             create table refused (a int); \
             create trigger r before insert on refused for each row execute function refuse()",
        )
        .await
        .expect("setup");

    let e = failure(&client, "insert into firm values (1, 'a', 2)").await;
    assert_eq!(e.code().code(), "23505");
    assert_eq!(
        e.message(),
        "duplicate key value violates unique constraint \"firm_pkey\""
    );
    assert_eq!(e.detail(), Some("Key (firm_id, k)=(1, a) already exists."));
    assert_eq!((e.schema(), e.table()), (Some("public"), Some("firm")));
    assert_eq!((e.constraint(), e.column()), (Some("firm_pkey"), None));
    assert_eq!((e.hint(), e.where_()), (None, None));

    let e = failure(&client, "insert into firm values (2, null, 2)").await;
    assert_eq!(e.code().code(), "23502");
    assert_eq!(e.detail(), Some("Failing row contains (2, null, 2)."));
    assert_eq!((e.table(), e.column(), e.constraint()), (Some("firm"), Some("k"), None));

    let e = failure(&client, "insert into firm values (2, 'b', 0)").await;
    assert_eq!(e.code().code(), "23514");
    assert_eq!(e.detail(), Some("Failing row contains (2, b, 0)."));
    assert_eq!((e.table(), e.constraint()), (Some("firm"), Some("firm_n_check")));

    let e = failure(&client, "insert into person values (1, 9, 'z')").await;
    assert_eq!(e.code().code(), "23503");
    assert_eq!(e.detail(), Some("Key (firm_id, k)=(9, z) is not present in table \"firm\"."));
    assert_eq!((e.table(), e.constraint()), (Some("person"), Some("person_firm_id_k_fkey")));

    let e = failure(&client, "insert into refused values (1)").await;
    assert_eq!((e.code().code(), e.message()), ("P0777", "no refused for you"));
    assert_eq!((e.detail(), e.hint()), (Some("the detail"), Some("the hint")));
    assert_eq!((e.schema(), e.table(), e.column()), (Some("s"), Some("t"), Some("c")));
    assert_eq!((e.datatype(), e.constraint()), (Some("d"), Some("k")));
    assert_eq!(e.where_(), Some("PL/pgSQL function refuse() line 1 at RAISE"));

    // The extended protocol has them too.
    let error = client
        .execute("insert into firm values (1, 'a', $1)", &[&3i32])
        .await
        .expect_err("duplicate");
    let e = error.as_db_error().expect("database error");
    assert_eq!(e.detail(), Some("Key (firm_id, k)=(1, a) already exists."));

    // GET STACKED DIAGNOSTICS, and an error raised again keeps all of it.
    client
        .batch_execute(
            "do $$ declare a text; b text; c text; d text; begin insert into refused values (1); \
             exception when others then \
                 get stacked diagnostics a = pg_exception_detail, b = pg_exception_hint, c = constraint_name, d = message_text; \
                 raise warning '% / % / % / %', a, b, c, sqlerrm = d using hint = 'noted'; \
             end $$",
        )
        .await
        .expect("caught");
    let notice = notices.recv_timeout(Duration::from_secs(5)).expect("notice");
    assert_eq!((notice.severity(), notice.code().code()), ("WARNING", "01000"));
    assert_eq!(notice.message(), "the detail / the hint / k / t");
    assert_eq!(notice.hint(), Some("noted"));

    let e = failure(
        &client,
        "do $$ begin insert into refused values (1); exception when others then raise; end $$",
    )
    .await;
    assert_eq!((e.code().code(), e.message()), ("P0777", "no refused for you"));
    assert_eq!((e.detail(), e.constraint()), (Some("the detail"), Some("k")));
}

#[tokio::test]
async fn age_rank_and_real_have_the_types_and_bytes_of_postgresql() {
    let server = Server::in_memory().expect("start server");
    let (client, _notices) = connect(&server.url("app")).await;

    let row = client
        .query_one(
            "select age(timestamp '2024-03-31 01:02:03.5', timestamp '2023-02-28'), \
                    ts_rank(to_tsvector('english', 'quick brown fox'), to_tsquery('english', 'fox')), \
                    ts_rank_cd(to_tsvector('english', 'quick brown fox'), to_tsquery('english', 'fox'))",
            &[],
        )
        .await
        .expect("typed row");
    let types: Vec<_> = row.columns().iter().map(|c| c.type_().clone()).collect();
    assert_eq!(types, [Type::INTERVAL, Type::FLOAT4, Type::FLOAT4]);
    let Wire(age) = row.get(0);
    // 01:02:03.5 in microseconds, 3 days, 13 months.
    assert_eq!(
        age,
        [0, 0, 0, 0, 0xdd, 0xf0, 0x19, 0xe0, 0, 0, 0, 3, 0, 0, 0, 13]
    );
    let Wire(rank) = row.get(1);
    assert_eq!(rank, [0x3d, 0x79, 0x01, 0xc7]);
    assert_eq!(row.get::<_, f32>(2), 0.1);
}

// ---- COPY ----

async fn copy_in(client: &Client, sql: &str, data: &'static [u8]) -> Result<u64, Box<DbError>> {
    let sink = client.copy_in::<_, Bytes>(sql).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let mut sink = pin!(sink);
    let sent = sink.send(Bytes::from_static(data)).await;
    let done = match sent {
        Ok(()) => sink.finish().await,
        Err(e) => Err(e),
    };
    done.map_err(|e| Box::new(e.as_db_error().unwrap_or_else(|| panic!("{sql}: {e:?}")).clone()))
}

async fn copy_out(client: &Client, sql: &str) -> String {
    let stream = client.copy_out(sql).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let mut stream = pin!(stream);
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.expect("copy data"));
    }
    String::from_utf8(out).expect("UTF-8")
}

#[tokio::test]
async fn a_backslash_and_a_dot_are_data_in_csv_and_the_end_in_text() {
    let server = Server::in_memory().expect("start server");
    let (client, _notices) = connect(&server.url("app")).await;
    client.batch_execute("create table one (a text); create table two (a int, b text)").await.unwrap();

    const CSV_ONE: &str = "copy one from stdin with (format csv)";
    const CSV_TWO: &str = "copy two from stdin with (format csv)";
    // Alone on its line, with more data after it; quoted; within a quoted value.
    assert_eq!(copy_in(&client, CSV_ONE, b"a\n\\.\nb\n").await.unwrap(), 3);
    assert_eq!(copy_in(&client, CSV_ONE, b"\"\\.\"\n\"x\n\\.\ny\"\nz\n").await.unwrap(), 3);
    assert_eq!(
        copy_out(&client, "copy one to stdout with (format csv)").await,
        "a\n\"\\.\"\nb\n\"\\.\"\n\"x\n\\.\ny\"\nz\n"
    );
    // One value of several, bare and quoted.
    assert_eq!(copy_in(&client, CSV_TWO, b"1,\\.\n2,\"\\.\"\n3,c\n").await.unwrap(), 3);
    assert_eq!(
        copy_out(&client, "copy two to stdout with (format csv)").await,
        "1,\\.\n2,\\.\n3,c\n"
    );
    // It is a value like any other, so too few of them are an error that says where.
    let e = copy_in(&client, CSV_TWO, b"4,d\n\\.\n5,e\n").await.expect_err("one value");
    assert_eq!(e.code().code(), "22P02");
    assert_eq!(e.where_(), Some("COPY two, line 2, column a: \"\\.\""));

    // In text it ends the data, and what follows is not read.
    client.batch_execute("truncate two").await.unwrap();
    let text = "copy two from stdin";
    assert_eq!(copy_in(&client, text, b"1\ta\n\\.\n2\tb\n").await.unwrap(), 1);
    assert_eq!(copy_in(&client, text, b"3\t\\\\.\n").await.unwrap(), 1);
    assert_eq!(texts(&client, "select * from two").await, ["1|a", "3|\\."]);
}

// ---- The command line ----

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn temp_path(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("bg-i6-{name}-{}-{nanos}", std::process::id()))
}

fn wait_for_ready_file(path: &Path) -> HashMap<String, String> {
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
        assert!(Instant::now() < deadline, "no ready file {}", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn serve_refuses_an_extension_that_does_not_exist_before_it_serves() {
    for name in ["postgis", "nosuch"] {
        let ready = temp_path("ready");
        let dir = temp_path("data");
        let mut child = Command::new(env!("CARGO_BIN_EXE_bloodgres"))
            .args(["serve", "--extension", "vector", "--extension", name, "--ready-file"])
            .arg(&ready)
            .arg("--dir")
            .arg(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bloodgres serve");
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait") {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("serve --extension {name} keeps running");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut said = String::new();
        child.stderr.take().unwrap().read_to_string(&mut said).expect("stderr");
        assert!(!status.success(), "{status}");
        assert!(
            said.contains("0A000") && said.contains(&format!("extension \"{name}\" is not available")),
            "{said}"
        );
        assert!(!ready.exists() && !dir.exists(), "nothing was opened");
    }
}

#[tokio::test]
async fn serve_installs_the_supported_extensions_for_every_database() {
    let ready = temp_path("ready");
    let mut command = Command::new(env!("CARGO_BIN_EXE_bloodgres"));
    command.args(["serve", "--memory", "--db", "app_test", "--user", "app_user"]);
    for name in ["vector", "unaccent", "pg_trgm"] {
        command.args(["--extension", name]);
    }
    let child = command
        .arg("--ready-file")
        .arg(&ready)
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn bloodgres serve");
    let _guard = ChildGuard(child);
    let url = wait_for_ready_file(&ready)["TCP_URL"].clone();
    let (client, _notices) = connect(&url).await;
    client.batch_execute("create database another").await.expect("create database");
    let (another, _more) = connect(&url.replace("/app_test?", "/another?")).await;
    for c in [&client, &another] {
        assert_eq!(
            texts(c, "select extname from pg_extension where extname <> 'plpgsql' order by extname").await,
            ["pg_trgm", "unaccent", "vector"]
        );
        assert_eq!(
            texts(c, "select '[1,0.5,-2]'::vector, unaccent('é'), similarity('abc', 'abc')").await,
            ["[1,0.5,-2]|e|1"]
        );
        // One that exists is skipped with IF NOT EXISTS, one that does not is refused all the same.
        c.batch_execute("create extension if not exists vector").await.expect("exists");
        let e = failure(c, "create extension if not exists nosuch").await;
        assert_eq!(e.code().code(), "0A000");
    }
    let _ = fs::remove_file(&ready);
}
