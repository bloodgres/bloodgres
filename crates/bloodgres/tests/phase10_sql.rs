//! Phase 10 end-to-end `tokio-postgres` wire-protocol integration tests:
//! - Real-time cross-connection async `LISTEN` / `NOTIFY` / `UNLISTEN` / `pg_notify` over UDS & TCP
//! - Idle `COPY FROM STDIN` `statement_timeout` (`57014`) wakeup over UDS & TCP
//! - `tokio_postgres` `copy_in` & `copy_out` (text, CSV, binary `PGCOPY`, and `CopyFail` abort rollback)
//! - Multi-session `SERIALIZABLE` (SSI) write-skew (`40001`) and `REPEATABLE READ` concurrent update (`40001`)
//! - `MERGE INTO` (`MERGE N`, `RETURNING`, `21000` cardinality violation)
//! - `MATERIALIZED VIEW` (`WITH NO DATA` `55000`, `42809` read-only guard, `REFRESH`, `REFRESH CONCURRENTLY`)
//! - Range types (`int4range`, `daterange`) + `EXCLUDE USING` (`23P01`, concurrent MVCC) + `inet`/`cidr`
//! - PL/pgSQL cursors (`SCROLL`, `REFCURSOR`, `FOR IN cur`), `OUT`/`INOUT`/`VARIADIC`, and `FOREACH`

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::pin::pin;
use std::time::{Duration, Instant};

use bloodgres::Server;
use bytes::{BufMut, Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_postgres::binary_copy::{BinaryCopyInWriter, BinaryCopyOutStream};
use tokio_postgres::types::{FromSql, IsNull, ToSql, Type};
use tokio_postgres::{AsyncMessage, Client, IsolationLevel, NoTls, Notification};

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

async fn connect_with_notifications(url: &str) -> (Client, mpsc::UnboundedReceiver<Notification>) {
    let (client, mut connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(msg) = std::future::poll_fn(|cx| connection.poll_message(cx)).await {
            match msg {
                Ok(AsyncMessage::Notification(n)) => {
                    let _ = tx.send(n);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
    (client, rx)
}

fn sqlstate(err: &tokio_postgres::Error) -> &str {
    err.code()
        .map(|c| c.code())
        .unwrap_or("<missing SQLSTATE>")
}

/// Binary PostgreSQL `int4range` wire codec (`OID 3904`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PgInt4Range {
    Empty,
    Bounded {
        lo: Option<(i32, bool)>,
        hi: Option<(i32, bool)>,
    },
}

const RANGE_EMPTY: u8 = 0x01;
const RANGE_LB_INC: u8 = 0x02;
const RANGE_UB_INC: u8 = 0x04;
const RANGE_LB_INF: u8 = 0x08;
const RANGE_UB_INF: u8 = 0x10;

impl ToSql for PgInt4Range {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match *self {
            PgInt4Range::Empty => {
                out.put_u8(RANGE_EMPTY);
            }
            PgInt4Range::Bounded { lo, hi } => {
                let mut flags = 0u8;
                match lo {
                    Some((_, true)) => flags |= RANGE_LB_INC,
                    Some((_, false)) => {}
                    None => flags |= RANGE_LB_INF,
                }
                match hi {
                    Some((_, true)) => flags |= RANGE_UB_INC,
                    Some((_, false)) => {}
                    None => flags |= RANGE_UB_INF,
                }
                out.put_u8(flags);
                if let Some((v, _)) = lo {
                    out.put_i32(4);
                    out.put_i32(v);
                }
                if let Some((v, _)) = hi {
                    out.put_i32(4);
                    out.put_i32(v);
                }
            }
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INT4_RANGE
    }

    tokio_postgres::types::to_sql_checked!();
}

impl<'a> FromSql<'a> for PgInt4Range {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.is_empty() {
            return Err("empty int4range binary payload".into());
        }
        let flags = raw[0];
        if (flags & RANGE_EMPTY) != 0 {
            return Ok(PgInt4Range::Empty);
        }
        let mut pos = 1usize;
        let lo = if (flags & RANGE_LB_INF) != 0 {
            None
        } else {
            let len = i32::from_be_bytes(raw[pos..pos + 4].try_into()?) as usize;
            pos += 4;
            if len != 4 || pos + 4 > raw.len() {
                return Err("invalid int4range lower bound length".into());
            }
            let v = i32::from_be_bytes(raw[pos..pos + 4].try_into()?);
            pos += 4;
            Some((v, (flags & RANGE_LB_INC) != 0))
        };
        let hi = if (flags & RANGE_UB_INF) != 0 {
            None
        } else {
            let len = i32::from_be_bytes(raw[pos..pos + 4].try_into()?) as usize;
            pos += 4;
            if len != 4 || pos + 4 > raw.len() {
                return Err("invalid int4range upper bound length".into());
            }
            let v = i32::from_be_bytes(raw[pos..pos + 4].try_into()?);
            pos += 4;
            Some((v, (flags & RANGE_UB_INC) != 0))
        };
        if pos != raw.len() {
            return Err("trailing bytes in int4range binary payload".into());
        }
        Ok(PgInt4Range::Bounded { lo, hi })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INT4_RANGE
    }
}

/// Binary PostgreSQL `inet` (`OID 869`) / `cidr` (`OID 650`) wire codec.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PgNetAddr {
    V4 {
        addr: Ipv4Addr,
        prefix: u8,
        is_cidr: bool,
    },
    V6 {
        addr: Ipv6Addr,
        prefix: u8,
        is_cidr: bool,
    },
}

impl ToSql for PgNetAddr {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match *self {
            PgNetAddr::V4 {
                addr,
                prefix,
                is_cidr,
            } => {
                out.put_u8(2); // PGSQL_AF_INET
                out.put_u8(prefix);
                out.put_u8(u8::from(is_cidr));
                out.put_u8(4);
                out.put_slice(&addr.octets());
            }
            PgNetAddr::V6 {
                addr,
                prefix,
                is_cidr,
            } => {
                out.put_u8(3); // PGSQL_AF_INET6
                out.put_u8(prefix);
                out.put_u8(u8::from(is_cidr));
                out.put_u8(16);
                out.put_slice(&addr.octets());
            }
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INET || *ty == Type::CIDR
    }

    tokio_postgres::types::to_sql_checked!();
}

impl<'a> FromSql<'a> for PgNetAddr {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err("truncated inet/cidr binary payload".into());
        }
        let family = raw[0];
        let prefix = raw[1];
        let is_cidr = raw[2] != 0;
        let len = raw[3] as usize;
        let payload = &raw[4..];
        if payload.len() != len {
            return Err("inet/cidr length mismatch".into());
        }
        match (family, len) {
            (2, 4) => {
                let octets: [u8; 4] = payload.try_into()?;
                Ok(PgNetAddr::V4 {
                    addr: Ipv4Addr::from(octets),
                    prefix,
                    is_cidr,
                })
            }
            (3, 16) => {
                let octets: [u8; 16] = payload.try_into()?;
                Ok(PgNetAddr::V6 {
                    addr: Ipv6Addr::from(octets),
                    prefix,
                    is_cidr,
                })
            }
            _ => Err(format!("unsupported inet family={family} len={len}").into()),
        }
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INET || *ty == Type::CIDR
    }
}

// ============================================================================
// 1. Real-Time Async LISTEN / NOTIFY (UDS & TCP)
// ============================================================================

async fn assert_async_listen_notify_over(url: &str, label: &str) {
    let (listener_a, mut rx_a) = connect_with_notifications(url).await;
    let (listener_b, mut rx_b) = connect_with_notifications(url).await;
    let sender = connect(url).await;

    listener_a
        .batch_execute("LISTEN events; LISTEN broadcast;")
        .await
        .expect("listener A LISTEN");
    listener_b
        .batch_execute("LISTEN broadcast;")
        .await
        .expect("listener B LISTEN");

    // 1. Idle listener A receives direct NOTIFY without sending any query (< 200ms).
    let t0 = Instant::now();
    sender
        .batch_execute("NOTIFY events, 'hello'")
        .await
        .expect("direct NOTIFY");
    let n1 = tokio::time::timeout(Duration::from_millis(200), rx_a.recv())
        .await
        .unwrap_or_else(|_| panic!("{label}: idle listener missed NOTIFY 'hello' within 200ms"))
        .expect("notification channel open");
    assert_eq!(n1.channel(), "events");
    assert_eq!(n1.payload(), "hello");
    assert!(n1.process_id() > 0);
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "{label}: notification latency too high: {:?}",
        t0.elapsed()
    );

    // 2. Transactional pg_notify is NOT delivered before COMMIT, and arrives < 200ms after COMMIT.
    sender
        .batch_execute("BEGIN; SELECT pg_notify('events', 'tx');")
        .await
        .expect("uncommitted pg_notify");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), rx_a.recv())
            .await
            .is_err(),
        "{label}: uncommitted pg_notify must not be delivered before COMMIT"
    );
    let t1 = Instant::now();
    sender.batch_execute("COMMIT").await.expect("COMMIT pg_notify");
    let n2 = tokio::time::timeout(Duration::from_millis(200), rx_a.recv())
        .await
        .unwrap_or_else(|_| panic!("{label}: idle listener missed committed 'tx' within 200ms"))
        .expect("notification channel open");
    assert_eq!(n2.channel(), "events");
    assert_eq!(n2.payload(), "tx");
    assert!(t1.elapsed() < Duration::from_millis(200));

    // 3. Rolled-back NOTIFY is NEVER delivered; the very next notification is the sentinel.
    sender
        .batch_execute("BEGIN; NOTIFY events, 'rolled_back'; ROLLBACK;")
        .await
        .expect("rolled-back NOTIFY");
    assert!(
        tokio::time::timeout(Duration::from_millis(60), rx_a.recv())
            .await
            .is_err(),
        "{label}: rolled-back NOTIFY must never be delivered"
    );
    sender
        .batch_execute("NOTIFY events, 'after_rollback'")
        .await
        .expect("sentinel NOTIFY");
    let n3 = tokio::time::timeout(Duration::from_millis(200), rx_a.recv())
        .await
        .unwrap_or_else(|_| panic!("{label}: missed sentinel notification"))
        .expect("notification channel open");
    assert_eq!(n3.channel(), "events");
    assert_eq!(n3.payload(), "after_rollback");

    // 4. Multi-listener fanout reaches both idle listeners concurrently.
    sender
        .batch_execute("NOTIFY broadcast, 'fanout'")
        .await
        .expect("broadcast NOTIFY");
    let fa = tokio::time::timeout(Duration::from_millis(200), rx_a.recv())
        .await
        .unwrap_or_else(|_| panic!("{label}: listener A missed broadcast"))
        .expect("channel A open");
    let fb = tokio::time::timeout(Duration::from_millis(200), rx_b.recv())
        .await
        .unwrap_or_else(|_| panic!("{label}: listener B missed broadcast"))
        .expect("channel B open");
    assert_eq!((fa.channel(), fa.payload()), ("broadcast", "fanout"));
    assert_eq!((fb.channel(), fb.payload()), ("broadcast", "fanout"));

    // 5. UNLISTEN stops further delivery on the unlistened channel.
    listener_a
        .batch_execute("UNLISTEN events")
        .await
        .expect("UNLISTEN events");
    sender
        .batch_execute("NOTIFY events, 'ignored'; NOTIFY broadcast, 'still_here';")
        .await
        .expect("post-UNLISTEN notifies");
    let n4 = tokio::time::timeout(Duration::from_millis(200), rx_a.recv())
        .await
        .unwrap_or_else(|_| panic!("{label}: listener A missed post-UNLISTEN broadcast"))
        .expect("channel A open");
    assert_eq!(
        (n4.channel(), n4.payload()),
        ("broadcast", "still_here"),
        "{label}: unlistened channel must not deliver 'ignored'"
    );
    let _ = tokio::time::timeout(Duration::from_millis(200), rx_b.recv()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_async_listen_notify_uds_and_tcp() {
    let srv = Server::in_memory().expect("start bloodgres");
    assert_async_listen_notify_over(&srv.url("app"), "uds").await;
    assert_async_listen_notify_over(&srv.tcp_url("app"), "tcp").await;

    // Also verify async delivery on a durable (group-commit) disk-backed engine.
    let dir = std::env::temp_dir().join(format!("bloodgres-p10-notify-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let durable = Server::open(&dir).expect("open durable server");
    let (listener, mut rx) = connect_with_notifications(&durable.url("app")).await;
    let writer = connect(&durable.url("app")).await;
    writer
        .batch_execute("CREATE TABLE nlog (id INT PRIMARY KEY)")
        .await
        .expect("create nlog");
    listener
        .batch_execute("LISTEN durable_ev")
        .await
        .expect("LISTEN durable_ev");
    writer
        .batch_execute("BEGIN; INSERT INTO nlog VALUES (1); NOTIFY durable_ev, 'committed'; COMMIT;")
        .await
        .expect("durable commit + notify");
    let n = tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .expect("durable group-commit NOTIFY delivered within 200ms")
        .expect("durable notification channel open");
    assert_eq!((n.channel(), n.payload()), ("durable_ev", "committed"));
    drop(listener);
    drop(writer);
    drop(durable);
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// 2. Idle COPY FROM STDIN `statement_timeout` Wakeup (UDS & TCP)
// ============================================================================

fn read_pg_frame(stream: &mut impl Read) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).expect("read frame header");
    let len = u32::from_be_bytes(hdr[1..].try_into().unwrap()) as usize;
    let mut body = vec![0u8; len - 4];
    stream.read_exact(&mut body).expect("read frame body");
    (hdr[0], body)
}

fn pg_startup_packet() -> Vec<u8> {
    let body = b"\0\x03\0\0user\0postgres\0database\0app\0\0";
    let mut pkt = Vec::with_capacity(4 + body.len());
    pkt.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    pkt.extend_from_slice(body);
    pkt
}

fn pg_password_packet(token: &str) -> Vec<u8> {
    let len = (token.len() + 1 + 4) as u32;
    let mut pkt = Vec::with_capacity(1 + len as usize);
    pkt.push(b'p');
    pkt.extend_from_slice(&len.to_be_bytes());
    pkt.extend_from_slice(token.as_bytes());
    pkt.push(0);
    pkt
}

fn pg_query_packet(sql: &str) -> Vec<u8> {
    let len = (sql.len() + 1 + 4) as u32;
    let mut pkt = Vec::with_capacity(1 + len as usize);
    pkt.push(b'Q');
    pkt.extend_from_slice(&len.to_be_bytes());
    pkt.extend_from_slice(sql.as_bytes());
    pkt.push(0);
    pkt
}

fn drain_until_ready(stream: &mut impl Read) {
    loop {
        let (tag, _) = read_pg_frame(stream);
        if tag == b'Z' {
            break;
        }
    }
}

fn assert_raw_idle_copy_times_out(stream: &mut (impl Read + Write), label: &str) {
    stream
        .write_all(&pg_query_packet("SET statement_timeout = '80ms'"))
        .expect("set statement_timeout");
    drain_until_ready(stream);

    // Begin COPY FROM STDIN and then send ZERO further bytes.
    let started = Instant::now();
    stream
        .write_all(&pg_query_packet("COPY idle_copy_tbl FROM STDIN"))
        .expect("send COPY");
    let (tag, _) = read_pg_frame(stream);
    assert_eq!(tag, b'G', "{label}: expected CopyInResponse ('G')");

    // Without sending any bytes, server.rs's idle poll must wake and push ErrorResponse (57014).
    let mut saw_57014 = false;
    loop {
        let (tag, body) = read_pg_frame(stream);
        if tag == b'E' && body.split(|&b| b == 0).any(|f| f == b"C57014") {
            saw_57014 = true;
        }
        if tag == b'Z' {
            break;
        }
    }
    assert!(
        saw_57014,
        "{label}: idle COPY FROM STDIN must fail with SQLSTATE 57014"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{label}: idle COPY timeout took {:?}",
        started.elapsed()
    );

    // Session stays completely healthy after timeout.
    stream
        .write_all(&pg_query_packet("SET statement_timeout = 0; SELECT 1"))
        .expect("post-timeout query");
    let mut saw_row = false;
    loop {
        let (tag, _) = read_pg_frame(stream);
        if tag == b'D' {
            saw_row = true;
        }
        if tag == b'Z' {
            break;
        }
    }
    assert!(saw_row, "{label}: session must remain usable after idle COPY timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_idle_copy_from_stdin_statement_timeout_uds_and_tcp() {
    let srv = Server::in_memory().expect("start bloodgres");
    let setup = connect(&srv.url("app")).await;
    setup
        .batch_execute("CREATE TABLE idle_copy_tbl (id INT PRIMARY KEY)")
        .await
        .expect("create table");

    // 1. Raw wire idle COPY timeout over TCP (zero frontend bytes sent after CopyInResponse).
    let tcp_url = srv.tcp_url("app");
    let token = tcp_url
        .strip_prefix("postgres://postgres:")
        .expect("token prefix")
        .split_once('@')
        .expect("token split")
        .0
        .to_owned();
    let port = srv.port();
    #[cfg(unix)]
    let sock_path = srv.socket_dir().join(format!(".s.PGSQL.{port}"));

    tokio::task::spawn_blocking(move || {
        let mut tcp = TcpStream::connect(("127.0.0.1", port)).expect("connect tcp");
        tcp.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("tcp timeout");
        tcp.write_all(&pg_startup_packet()).expect("tcp startup");
        assert_eq!(read_pg_frame(&mut tcp), (b'R', vec![0, 0, 0, 3]));
        tcp.write_all(&pg_password_packet(&token))
            .expect("tcp password");
        drain_until_ready(&mut tcp);
        assert_raw_idle_copy_times_out(&mut tcp, "tcp");

        #[cfg(unix)]
        {
            let mut uds = UnixStream::connect(&sock_path).expect("connect uds");
            uds.set_read_timeout(Some(Duration::from_secs(3)))
                .expect("uds timeout");
            uds.write_all(&pg_startup_packet()).expect("uds startup");
            drain_until_ready(&mut uds);
            assert_raw_idle_copy_times_out(&mut uds, "uds");
        }
    })
    .await
    .expect("raw idle COPY timeout check");

    // 2. End-to-end `tokio-postgres` `copy_in` idling past `statement_timeout`.
    let client = connect(&srv.url("app")).await;
    client
        .batch_execute("SET statement_timeout = '60ms'")
        .await
        .expect("set timeout");
    let sink: tokio_postgres::CopyInSink<Bytes> = client
        .copy_in("COPY idle_copy_tbl FROM STDIN")
        .await
        .expect("open copy_in");
    tokio::time::sleep(Duration::from_millis(160)).await;
    let err = pin!(sink)
        .finish()
        .await
        .expect_err("idle tokio-postgres copy_in must fail with 57014");
    assert_eq!(sqlstate(&err), "57014", "expected 57014, got {err:?}");

    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .expect("reset timeout");
    let count: i64 = client
        .query_one("SELECT count(*) FROM idle_copy_tbl", &[])
        .await
        .expect("healthy after timeout")
        .get(0);
    assert_eq!(count, 0);
}

// ============================================================================
// 3. `tokio-postgres` `copy_in` & `copy_out` (Text, CSV, Binary, CopyFail)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_copy_in_and_copy_out_text_csv_binary_and_abort() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect(&srv.url("app")).await;

    client
        .batch_execute(
            "CREATE TABLE copy_items (
                 id INT PRIMARY KEY,
                 name TEXT,
                 active BOOL NOT NULL,
                 score FLOAT8
             );",
        )
        .await
        .expect("create copy_items");

    // 1. Text COPY FROM STDIN (multi-chunk, escapes, \N NULLs) & COPY TO STDOUT.
    {
        let sink = client
            .copy_in("COPY copy_items (id, name, active, score) FROM STDIN")
            .await
            .expect("text copy_in");
        let mut sink = pin!(sink);
        sink.send(Bytes::from_static(b"1\talpha\\tbeta\tt\t1.5\n"))
            .await
            .expect("send chunk 1");
        sink.send(Bytes::from_static(
            b"2\tline1\\nline2\\\\end\tf\t\\N\n3\t\\N\tt\t-4.25\n",
        ))
        .await
        .expect("send chunk 2");
        let n = sink.finish().await.expect("finish text copy_in");
        assert_eq!(n, 3);
    }

    let rows = client
        .query(
            "SELECT id, name, active, score FROM copy_items ORDER BY id",
            &[],
        )
        .await
        .expect("verify text copy");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].get::<_, i32>(0), 1);
    assert_eq!(rows[0].get::<_, Option<String>>(1).as_deref(), Some("alpha\tbeta"));
    assert!(rows[0].get::<_, bool>(2));
    assert_eq!(rows[0].get::<_, Option<f64>>(3), Some(1.5));
    assert_eq!(
        rows[1].get::<_, Option<String>>(1).as_deref(),
        Some("line1\nline2\\end")
    );
    assert!(!rows[1].get::<_, bool>(2));
    assert_eq!(rows[1].get::<_, Option<f64>>(3), None);
    assert_eq!(rows[2].get::<_, Option<String>>(1), None);
    assert_eq!(rows[2].get::<_, Option<f64>>(3), Some(-4.25));

    {
        let stream = client
            .copy_out("COPY (SELECT id, name, active, score FROM copy_items ORDER BY id) TO STDOUT")
            .await
            .expect("text copy_out");
        let mut stream = pin!(stream);
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk.expect("text copy_out chunk"));
        }
        let text = String::from_utf8(out).expect("utf8 text copy_out");
        assert_eq!(
            text,
            "1\talpha\\tbeta\tt\t1.5\n2\tline1\\nline2\\\\end\tf\t\\N\n3\t\\N\tt\t-4.25\n"
        );
    }

    // 2. CSV COPY FROM STDIN (HEADER, quotes, doubled quotes, NULL vs empty) & COPY TO STDOUT.
    {
        let sink = client
            .copy_in("COPY copy_items (id, name, active, score) FROM STDIN (FORMAT csv, HEADER true)")
            .await
            .expect("csv copy_in");
        let mut sink = pin!(sink);
        sink.send(Bytes::from_static(
            b"id,name,active,score\n10,\"hello, \"\"world\"\"\",true,9.5\n11,\"\",false,\n",
        ))
        .await
        .expect("send csv");
        let n = sink.finish().await.expect("finish csv copy_in");
        assert_eq!(n, 2);
    }

    let csv_rows = client
        .query(
            "SELECT id, name, active, score FROM copy_items WHERE id >= 10 ORDER BY id",
            &[],
        )
        .await
        .expect("verify csv rows");
    assert_eq!(csv_rows.len(), 2);
    assert_eq!(
        csv_rows[0].get::<_, Option<String>>(1).as_deref(),
        Some("hello, \"world\"")
    );
    assert_eq!(csv_rows[1].get::<_, Option<String>>(1).as_deref(), Some(""));
    assert_eq!(csv_rows[1].get::<_, Option<f64>>(3), None);

    {
        let stream = client
            .copy_out(
                "COPY (SELECT id, name, active, score FROM copy_items WHERE id >= 10 ORDER BY id) TO STDOUT (FORMAT csv, HEADER true)",
            )
            .await
            .expect("csv copy_out");
        let mut stream = pin!(stream);
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk.expect("csv copy_out chunk"));
        }
        let csv = String::from_utf8(out).expect("utf8 csv copy_out");
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "id,name,active,score");
        assert_eq!(lines[1], "10,\"hello, \"\"world\"\"\",t,9.5");
        assert_eq!(lines[2], "11,\"\",f,");
    }

    // 3. Binary COPY (`PGCOPY`) via `BinaryCopyInWriter` & `BinaryCopyOutStream`.
    let col_types = [Type::INT4, Type::TEXT, Type::BOOL, Type::FLOAT8];
    {
        let sink = client
            .copy_in("COPY copy_items (id, name, active, score) FROM STDIN (FORMAT binary)")
            .await
            .expect("binary copy_in");
        let writer = BinaryCopyInWriter::new(sink, &col_types);
        let mut writer = pin!(writer);
        writer
            .as_mut()
            .write(&[&100_i32, &Some("bin-one"), &true, &Some(42.5_f64)])
            .await
            .expect("write bin row 1");
        writer
            .as_mut()
            .write(&[&101_i32, &None::<&str>, &false, &None::<f64>])
            .await
            .expect("write bin row 2");
        let n = writer.finish().await.expect("finish binary copy_in");
        assert_eq!(n, 2);
    }

    {
        let stream = client
            .copy_out(
                "COPY (SELECT id, name, active, score FROM copy_items WHERE id >= 100 ORDER BY id) TO STDOUT (FORMAT binary)",
            )
            .await
            .expect("binary copy_out");
        let reader = BinaryCopyOutStream::new(stream, &col_types);
        let mut reader = pin!(reader);
        let r1 = reader
            .next()
            .await
            .expect("bin row 1 present")
            .expect("bin row 1 ok");
        assert_eq!(r1.get::<i32>(0), 100);
        assert_eq!(r1.get::<Option<String>>(1).as_deref(), Some("bin-one"));
        assert!(r1.get::<bool>(2));
        assert_eq!(r1.get::<Option<f64>>(3), Some(42.5));

        let r2 = reader
            .next()
            .await
            .expect("bin row 2 present")
            .expect("bin row 2 ok");
        assert_eq!(r2.get::<i32>(0), 101);
        assert_eq!(r2.get::<Option<String>>(1), None);
        assert!(!r2.get::<bool>(2));
        assert_eq!(r2.get::<Option<f64>>(3), None);

        assert!(reader.next().await.is_none(), "binary copy_out EOF");
    }

    // 4. `CopyFail` / abort rollback: dropping `CopyInSink` without `finish()` sends `CopyFail ('f')`.
    {
        let sink = client
            .copy_in("COPY copy_items (id, name, active, score) FROM STDIN")
            .await
            .expect("abort copy_in");
        let mut sink = pin!(sink);
        sink.send(Bytes::from_static(b"200\taborted\tt\t1.0\n"))
            .await
            .expect("send partial");
        sink.flush().await.expect("flush partial");
        // Scope exits without calling `finish()`, dropping `CopyInSink` and sending `CopyFail ('f')`.
    }
    let aborted_count: i64 = client
        .query_one("SELECT count(*) FROM copy_items WHERE id = 200", &[])
        .await
        .expect("session healthy after autocommit CopyFail")
        .get(0);
    assert_eq!(aborted_count, 0, "aborted COPY must leave zero rows");

    // Inside an explicit transaction, CopyFail aborts the transaction (25P02) and ROLLBACK cleans all prior writes.
    client
        .batch_execute("BEGIN; INSERT INTO copy_items VALUES (300, 'pre-copy', true, 1.0);")
        .await
        .expect("begin + insert");
    {
        let sink = client
            .copy_in("COPY copy_items (id, name, active, score) FROM STDIN")
            .await
            .expect("tx abort copy_in");
        let mut sink = pin!(sink);
        sink.send(Bytes::from_static(b"301\tpartial-tx\tt\t2.0\n"))
            .await
            .expect("send tx partial");
        sink.flush().await.expect("flush tx partial");
        // Dropping `CopyInSink` without `finish()` sends `CopyFail ('f')` inside the transaction.
    }
    let tx_err = client
        .query_one("SELECT 1", &[])
        .await
        .expect_err("CopyFail inside tx must mark tx aborted");
    assert_eq!(sqlstate(&tx_err), "25P02");
    client.batch_execute("ROLLBACK").await.expect("ROLLBACK aborted tx");

    let tx_rows: i64 = client
        .query_one("SELECT count(*) FROM copy_items WHERE id >= 300", &[])
        .await
        .expect("verify tx rollback")
        .get(0);
    assert_eq!(tx_rows, 0, "rolled-back tx must remove pre-COPY insert and partial COPY rows");
}

// ============================================================================
// 4. Multi-Session SERIALIZABLE (SSI) & REPEATABLE READ (40001)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_serializable_write_skew_and_repeatable_read_40001() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");

    let mut c1 = connect(&url).await;
    let mut c2 = connect(&url).await;

    c1.batch_execute(
        "CREATE TABLE doctors (id INT PRIMARY KEY, on_call BOOL NOT NULL);
         INSERT INTO doctors VALUES (1, true), (2, true);
         CREATE TABLE shift_a (id INT PRIMARY KEY);
         CREATE TABLE shift_b (id INT PRIMARY KEY);
         CREATE TABLE accounts (id INT PRIMARY KEY, balance INT NOT NULL);
         INSERT INTO accounts VALUES (1, 100);",
    )
    .await
    .expect("setup SSI/RR tables");

    // 1. Classic two-doctor SERIALIZABLE write-skew -> second COMMIT fails 40001.
    let tx1 = c1
        .build_transaction()
        .isolation_level(IsolationLevel::Serializable)
        .start()
        .await
        .expect("start serializable tx1");
    let tx2 = c2
        .build_transaction()
        .isolation_level(IsolationLevel::Serializable)
        .start()
        .await
        .expect("start serializable tx2");

    let cnt1: i64 = tx1
        .query_one("SELECT count(*) FROM doctors WHERE on_call = true", &[])
        .await
        .expect("tx1 read")
        .get(0);
    let cnt2: i64 = tx2
        .query_one("SELECT count(*) FROM doctors WHERE on_call = true", &[])
        .await
        .expect("tx2 read")
        .get(0);
    assert_eq!((cnt1, cnt2), (2, 2));

    tx1.execute("UPDATE doctors SET on_call = false WHERE id = 1", &[])
        .await
        .expect("tx1 update");
    tx2.execute("UPDATE doctors SET on_call = false WHERE id = 2", &[])
        .await
        .expect("tx2 update");

    tx1.commit().await.expect("tx1 commit succeeds");
    let err2 = tx2
        .commit()
        .await
        .expect_err("tx2 commit must fail with 40001 write-skew");
    assert_eq!(sqlstate(&err2), "40001", "expected 40001, got {err2:?}");

    let remaining_on_call: i64 = c1
        .query_one("SELECT count(*) FROM doctors WHERE on_call = true", &[])
        .await
        .expect("verify invariant")
        .get(0);
    assert_eq!(remaining_on_call, 1, "SSI must preserve at least one on-call doctor");

    // 2. Cross-table phantom INSERT write-skew in SERIALIZABLE -> 40001.
    let p1 = c1
        .build_transaction()
        .isolation_level(IsolationLevel::Serializable)
        .start()
        .await
        .expect("start p1");
    let p2 = c2
        .build_transaction()
        .isolation_level(IsolationLevel::Serializable)
        .start()
        .await
        .expect("start p2");

    let a1: i64 = p1.query_one("SELECT count(*) FROM shift_b", &[]).await.unwrap().get(0);
    let b2: i64 = p2.query_one("SELECT count(*) FROM shift_a", &[]).await.unwrap().get(0);
    assert_eq!((a1, b2), (0, 0));

    p1.execute("INSERT INTO shift_a VALUES (1)", &[]).await.unwrap();
    p2.execute("INSERT INTO shift_b VALUES (1)", &[]).await.unwrap();

    p1.commit().await.expect("p1 commit succeeds");
    let perr = p2
        .commit()
        .await
        .expect_err("cross-table phantom write-skew must fail 40001");
    assert_eq!(sqlstate(&perr), "40001", "expected 40001, got {perr:?}");

    // 3. REPEATABLE READ concurrent update on same row -> 40001.
    let rr1 = c1
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .expect("start rr1");
    let rr2 = c2
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .expect("start rr2");

    let bal1: i32 = rr1
        .query_one("SELECT balance FROM accounts WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    let bal2: i32 = rr2
        .query_one("SELECT balance FROM accounts WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!((bal1, bal2), (100, 100));

    rr1.execute("UPDATE accounts SET balance = 200 WHERE id = 1", &[])
        .await
        .expect("rr1 update");
    rr1.commit().await.expect("rr1 commit");

    let rr_err = rr2
        .execute("UPDATE accounts SET balance = 300 WHERE id = 1", &[])
        .await
        .expect_err("REPEATABLE READ concurrent update must fail 40001");
    assert_eq!(sqlstate(&rr_err), "40001", "expected 40001, got {rr_err:?}");
    rr2.rollback().await.expect("rr2 rollback");

    let final_bal: i32 = c1
        .query_one("SELECT balance FROM accounts WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(final_bal, 200);
}

// ============================================================================
// 5. MERGE INTO over Live Wire
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_merge_into_over_wire() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect(&srv.url("app")).await;

    client
        .batch_execute(
            "CREATE TABLE inv (
                 id INT PRIMARY KEY,
                 qty INT NOT NULL CHECK (qty >= 0),
                 note TEXT DEFAULT 'ok',
                 doubled INT GENERATED ALWAYS AS (qty * 2) STORED
             );
             INSERT INTO inv (id, qty, note) VALUES (1, 10, 'a'), (2, 5, 'b'), (3, 20, 'c');
             CREATE TABLE delta (id INT, diff INT, lbl TEXT);
             INSERT INTO delta VALUES
                 (1, 4, 'up'),
                 (2, -5, 'zero'),
                 (3, 0, 'skip'),
                 (4, 7, 'new'),
                 (5, 0, 'ignore');",
        )
        .await
        .expect("setup merge tables");

    let affected = client
        .execute(
            "MERGE INTO inv t USING delta d ON t.id = d.id
             WHEN MATCHED AND t.qty + d.diff <= 0 THEN DELETE
             WHEN MATCHED AND d.diff = 0 THEN DO NOTHING
             WHEN MATCHED THEN UPDATE SET qty = t.qty + d.diff, note = d.lbl
             WHEN NOT MATCHED AND d.diff > 0 THEN INSERT (id, qty, note) VALUES (d.id, d.diff, d.lbl)
             WHEN NOT MATCHED THEN DO NOTHING",
            &[],
        )
        .await
        .expect("execute MERGE");
    assert_eq!(affected, 3);

    let rows = client
        .query("SELECT id, qty, note, doubled FROM inv ORDER BY id", &[])
        .await
        .expect("read post-merge");
    let got: Vec<(i32, i32, String, i32)> = rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    assert_eq!(
        got,
        vec![
            (1, 14, "up".to_owned(), 28),
            (3, 20, "c".to_owned(), 40),
            (4, 7, "new".to_owned(), 14),
        ]
    );

    // Binary parameterized MERGE ... RETURNING.
    let ret = client
        .query(
            "WITH src(id, q) AS (VALUES ($1::int, $2::int), ($3::int, $4::int))
             MERGE INTO inv t USING src s ON t.id = s.id
             WHEN MATCHED THEN UPDATE SET qty = s.q
             WHEN NOT MATCHED THEN INSERT (id, qty) VALUES (s.id, s.q)
             RETURNING t.id, t.qty, t.doubled",
            &[&1_i32, &50_i32, &6_i32, &9_i32],
        )
        .await
        .expect("MERGE RETURNING");
    let ret_vals: Vec<(i32, i32, i32)> = ret
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(ret_vals, vec![(1, 50, 100), (6, 9, 18)]);

    // Duplicate target row modification -> 21000 cardinality_violation.
    let dup_err = client
        .execute(
            "MERGE INTO inv t USING (VALUES (1, 1), (1, 2)) AS s(id, dv) ON t.id = s.id
             WHEN MATCHED THEN UPDATE SET qty = t.qty + s.dv",
            &[],
        )
        .await
        .expect_err("duplicate target row update must fail 21000");
    assert_eq!(sqlstate(&dup_err), "21000");
}

// ============================================================================
// 6. MATERIALIZED VIEW over Live Wire
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_materialized_view_over_wire() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect(&srv.url("app")).await;

    client
        .batch_execute(
            "CREATE TABLE mv_sales (id INT PRIMARY KEY, dept TEXT NOT NULL, amt INT NOT NULL);
             INSERT INTO mv_sales VALUES (1, 'eng', 100), (2, 'eng', 50), (3, 'ops', 80);",
        )
        .await
        .expect("setup mv_sales");

    // 1. WITH NO DATA -> querying fails with 55000.
    client
        .batch_execute("CREATE MATERIALIZED VIEW mv_empty AS SELECT id, amt FROM mv_sales WITH NO DATA")
        .await
        .expect("create mv_empty");
    let unpop_err = client
        .query("SELECT * FROM mv_empty", &[])
        .await
        .expect_err("unpopulated matview must fail 55000");
    assert_eq!(sqlstate(&unpop_err), "55000");

    // Catalog exposure: pg_class.relkind = 'm' & pg_matviews.ispopulated = false.
    let relkind: i8 = client
        .query_one("SELECT relkind FROM pg_class WHERE relname = 'mv_empty'", &[])
        .await
        .expect("pg_class relkind")
        .get(0);
    assert_eq!(relkind, b'm' as i8);
    let ispop: bool = client
        .query_one(
            "SELECT ispopulated FROM pg_catalog.pg_matviews WHERE matviewname = 'mv_empty'",
            &[],
        )
        .await
        .expect("pg_matviews ispopulated")
        .get(0);
    assert!(!ispop);

    // 2. REFRESH populates WITH NO DATA matview.
    client
        .batch_execute("REFRESH MATERIALIZED VIEW mv_empty")
        .await
        .expect("refresh mv_empty");
    let cnt: i64 = client
        .query_one("SELECT count(*) FROM mv_empty", &[])
        .await
        .expect("query populated mv_empty")
        .get(0);
    assert_eq!(cnt, 3);

    // 3. Populated matview + read-only DML guard (42809) + UNIQUE INDEX + REFRESH CONCURRENTLY.
    client
        .batch_execute(
            "CREATE MATERIALIZED VIEW mv_dept (dept_name, total_amt) AS
                 SELECT dept, sum(amt) FROM mv_sales GROUP BY dept;
             CREATE UNIQUE INDEX mv_dept_pk ON mv_dept (dept_name);",
        )
        .await
        .expect("create mv_dept + unique index");

    for dml in [
        "INSERT INTO mv_dept VALUES ('hr', 10)",
        "UPDATE mv_dept SET total_amt = 0",
        "DELETE FROM mv_dept",
    ] {
        let err = client
            .execute(dml, &[])
            .await
            .expect_err("DML on matview must fail 42809");
        assert_eq!(sqlstate(&err), "42809", "expected 42809 for `{dml}`, got {err:?}");
    }

    client
        .batch_execute("INSERT INTO mv_sales VALUES (4, 'eng', 25), (5, 'hr', 40);")
        .await
        .expect("insert base sales");

    // Snapshot stays stale until REFRESH CONCURRENTLY.
    let stale: i64 = client
        .query_one("SELECT total_amt FROM mv_dept WHERE dept_name = $1", &[&"eng"])
        .await
        .expect("stale query")
        .get(0);
    assert_eq!(stale, 150);

    client
        .batch_execute("REFRESH MATERIALIZED VIEW CONCURRENTLY mv_dept")
        .await
        .expect("refresh concurrently");

    let refreshed: Vec<(String, i64)> = client
        .query("SELECT dept_name, total_amt FROM mv_dept ORDER BY dept_name", &[])
        .await
        .expect("refreshed query")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(
        refreshed,
        vec![
            ("eng".to_owned(), 175),
            ("hr".to_owned(), 40),
            ("ops".to_owned(), 80),
        ]
    );

    // REFRESH WITH NO DATA makes it unpopulated (55000) again.
    client
        .batch_execute("REFRESH MATERIALIZED VIEW mv_dept WITH NO DATA")
        .await
        .expect("refresh with no data");
    let err_again = client
        .query("SELECT * FROM mv_dept", &[])
        .await
        .expect_err("must fail 55000 after WITH NO DATA");
    assert_eq!(sqlstate(&err_again), "55000");

    client
        .batch_execute("DROP MATERIALIZED VIEW mv_dept; DROP MATERIALIZED VIEW mv_empty;")
        .await
        .expect("drop matviews");
}

// ============================================================================
// 7. Range Types + EXCLUDE USING (23P01) + `inet`/`cidr` over Live Binary/Text Wire
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ranges_exclude_using_and_inet_cidr_over_wire() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("app");
    let client = connect(&url).await;

    // 1. Live binary wire round-trip for `int4range` (bounded, unbounded, empty).
    client
        .batch_execute("CREATE TABLE range_t (id INT PRIMARY KEY, r int4range NOT NULL)")
        .await
        .expect("create range_t");

    let ins_r = client
        .prepare("INSERT INTO range_t (id, r) VALUES ($1, $2) RETURNING r")
        .await
        .expect("prepare int4range insert");
    assert_eq!(ins_r.params()[1], Type::INT4_RANGE);

    let r_bounded = PgInt4Range::Bounded {
        lo: Some((1, true)),
        hi: Some((10, false)),
    };
    let r_unbounded = PgInt4Range::Bounded {
        lo: None,
        hi: Some((5, false)),
    };
    let r_empty = PgInt4Range::Empty;

    for (id, r) in [(1_i32, &r_bounded), (2, &r_unbounded), (3, &r_empty)] {
        let got: PgInt4Range = client
            .query_one(&ins_r, &[&id, r])
            .await
            .expect("binary int4range round-trip")
            .get(0);
        assert_eq!(&got, r);
    }

    // Range operators & functions over wire.
    let ops = client
        .query_one(
            "SELECT '[1,10)'::int4range @> 5,
                    '[1,5)'::int4range && '[4,8)'::int4range,
                    '[1,5)'::int4range -|- '[5,8)'::int4range,
                    lower('[2,9)'::int4range),
                    upper('[2,9)'::int4range),
                    isempty('empty'::int4range),
                    ('[1,5)'::int4range + '[5,8)'::int4range)::text",
            &[],
        )
        .await
        .expect("range ops & functions");
    assert!(ops.get::<_, bool>(0));
    assert!(ops.get::<_, bool>(1));
    assert!(ops.get::<_, bool>(2));
    assert_eq!(ops.get::<_, i32>(3), 2);
    assert_eq!(ops.get::<_, i32>(4), 9);
    assert!(ops.get::<_, bool>(5));
    assert_eq!(ops.get::<_, String>(6), "[1,8)");

    // 2. EXCLUDE USING gist (room_id WITH =, during WITH &&) WHERE (active) -> 23P01 + MVCC concurrency.
    client
        .batch_execute(
            "CREATE TABLE bookings (
                 id SERIAL PRIMARY KEY,
                 room_id INT NOT NULL,
                 during daterange NOT NULL,
                 active BOOL NOT NULL DEFAULT true,
                 CONSTRAINT no_double_book EXCLUDE USING gist (room_id WITH =, during WITH &&) WHERE (active)
             );
             INSERT INTO bookings (room_id, during) VALUES
                 (101, '[2026-05-01,2026-05-05)'),
                 (101, '[2026-05-05,2026-05-10)'),
                 (102, '[2026-05-01,2026-05-05)');",
        )
        .await
        .expect("setup bookings");

    let overlap_err = client
        .execute(
            "INSERT INTO bookings (room_id, during) VALUES (101, '[2026-05-04,2026-05-06)')",
            &[],
        )
        .await
        .expect_err("overlapping booking must fail 23P01");
    assert_eq!(sqlstate(&overlap_err), "23P01");

    // Partial WHERE (active): inactive overlapping row succeeds.
    client
        .execute(
            "INSERT INTO bookings (room_id, during, active) VALUES (101, '[2026-05-04,2026-05-06)', false)",
            &[],
        )
        .await
        .expect("inactive row bypasses partial EXCLUDE");

    // Concurrent two-session EXCLUDE race: s1 holds uncommitted booking, s2 blocks then fails 23P01 on s1 COMMIT.
    let c2 = connect(&url).await;
    client
        .batch_execute(
            "BEGIN; INSERT INTO bookings (room_id, during) VALUES (101, '[2026-06-01,2026-06-10)');",
        )
        .await
        .expect("s1 uncommitted booking");
    let mut waiter = tokio::spawn(async move {
        c2.execute(
            "INSERT INTO bookings (room_id, during) VALUES (101, '[2026-06-05,2026-06-15)')",
            &[],
        )
        .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut waiter)
            .await
            .is_err(),
        "s2 overlapping insert must wait on s1's uncommitted booking"
    );
    client.batch_execute("COMMIT").await.expect("s1 commit");
    let race_err = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("s2 finishes after s1 commit")
        .expect("s2 task joined")
        .expect_err("s2 must fail 23P01 once s1 commits");
    assert_eq!(sqlstate(&race_err), "23P01");

    // 3. `inet` & `cidr` live binary wire round-trip + IPv4/IPv6 operators & functions.
    client
        .batch_execute("CREATE TABLE hosts (id INT PRIMARY KEY, ip inet NOT NULL, net cidr NOT NULL)")
        .await
        .expect("create hosts");

    let ins_net = client
        .prepare("INSERT INTO hosts (id, ip, net) VALUES ($1, $2, $3) RETURNING ip, net")
        .await
        .expect("prepare inet/cidr insert");
    assert_eq!(ins_net.params()[1], Type::INET);
    assert_eq!(ins_net.params()[2], Type::CIDR);

    let v4_ip = PgNetAddr::V4 {
        addr: Ipv4Addr::new(192, 168, 1, 5),
        prefix: 24,
        is_cidr: false,
    };
    let v4_net = PgNetAddr::V4 {
        addr: Ipv4Addr::new(192, 168, 1, 0),
        prefix: 24,
        is_cidr: true,
    };
    let r4 = client
        .query_one(&ins_net, &[&1_i32, &v4_ip, &v4_net])
        .await
        .expect("binary ipv4 inet/cidr round-trip");
    assert_eq!(r4.get::<_, PgNetAddr>(0), v4_ip);
    assert_eq!(r4.get::<_, PgNetAddr>(1), v4_net);

    let v6_ip = PgNetAddr::V6 {
        addr: "2001:db8::1".parse().unwrap(),
        prefix: 64,
        is_cidr: false,
    };
    let v6_net = PgNetAddr::V6 {
        addr: "2001:db8::".parse().unwrap(),
        prefix: 32,
        is_cidr: true,
    };
    let r6 = client
        .query_one(&ins_net, &[&2_i32, &v6_ip, &v6_net])
        .await
        .expect("binary ipv6 inet/cidr round-trip");
    assert_eq!(r6.get::<_, PgNetAddr>(0), v6_ip);
    assert_eq!(r6.get::<_, PgNetAddr>(1), v6_net);

    // Strict cidr host-bits rejection (22P02).
    let bad_cidr = client
        .query_one("SELECT '192.168.1.5/24'::cidr", &[])
        .await
        .expect_err("cidr with host bits must fail 22P02");
    assert_eq!(sqlstate(&bad_cidr), "22P02");

    // Subnet operators & functions.
    let net_row = client
        .query_one(
            "SELECT '192.168.1.5'::inet << '192.168.1.0/24'::cidr,
                    '2001:db8:1::42'::inet << '2001:db8::/32'::cidr,
                    host('192.168.1.5/24'::inet),
                    network('192.168.1.5/24'::inet)::text,
                    masklen('192.168.1.5/24'::inet),
                    family('2001:db8::1/64'::inet),
                    abbrev('192.168.1.0/24'::cidr)",
            &[],
        )
        .await
        .expect("inet/cidr ops & functions");
    assert!(net_row.get::<_, bool>(0));
    assert!(net_row.get::<_, bool>(1));
    assert_eq!(net_row.get::<_, String>(2), "192.168.1.5");
    assert_eq!(net_row.get::<_, String>(3), "192.168.1.0/24");
    assert_eq!(net_row.get::<_, i32>(4), 24);
    assert_eq!(net_row.get::<_, i32>(5), 6);
    assert_eq!(net_row.get::<_, String>(6), "192.168.1/24");
}

// ============================================================================
// 8. PL/pgSQL Cursors, OUT / INOUT / VARIADIC & FOREACH over Live Wire
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_plpgsql_cursors_out_inout_variadic_foreach_over_wire() {
    let srv = Server::in_memory().expect("start bloodgres");
    let client = connect(&srv.url("app")).await;

    client
        .batch_execute(
            "CREATE TABLE cur_items (id INT PRIMARY KEY, name TEXT NOT NULL, price INT NOT NULL);
             INSERT INTO cur_items VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30), (4, 'd', 40);

             CREATE FUNCTION sum_arr(a INT[]) RETURNS INT LANGUAGE plpgsql AS $$
             DECLARE
                 x INT;
                 total INT := 0;
             BEGIN
                 FOREACH x SLICE 0 IN ARRAY a LOOP
                     IF x < 0 THEN CONTINUE; END IF;
                     IF x = 999 THEN EXIT; END IF;
                     total := total + x;
                 END LOOP;
                 RETURN total;
             END;
             $$;

             CREATE FUNCTION dbl(INOUT x INT) LANGUAGE plpgsql AS $$
             BEGIN
                 x := x * 2;
             END;
             $$;

             CREATE FUNCTION sum_diff(a INT, b INT, OUT total INT, OUT diff INT) LANGUAGE sql AS $$
                 SELECT a + b, a - b
             $$;

             CREATE FUNCTION squares(n INT, OUT k INT, OUT sq INT) RETURNS SETOF record LANGUAGE sql AS $$
                 SELECT i, i * i FROM generate_series(1, n) AS i
             $$;

             CREATE FUNCTION add_all(VARIADIC nums INT[]) RETURNS INT LANGUAGE plpgsql AS $$
             DECLARE
                 s INT := 0;
                 x INT;
             BEGIN
                 FOREACH x IN ARRAY nums LOOP
                     s := s + coalesce(x, 0);
                 END LOOP;
                 RETURN s;
             END;
             $$;

             CREATE FUNCTION cur_demo(min_p INT) RETURNS TEXT LANGUAGE plpgsql AS $$
             DECLARE
                 c SCROLL CURSOR (lo INT) FOR SELECT id, name FROM cur_items WHERE price >= lo ORDER BY id;
                 r RECORD;
                 rc INT;
                 out_txt TEXT := '';
             BEGIN
                 OPEN c (lo := min_p);
                 FETCH NEXT FROM c INTO r;
                 out_txt := out_txt || r.name;
                 FETCH LAST FROM c INTO r;
                 out_txt := out_txt || ',' || r.name;
                 FETCH PRIOR FROM c INTO r;
                 out_txt := out_txt || ',' || r.name;
                 FETCH FIRST FROM c INTO r;
                 out_txt := out_txt || ',' || r.name;
                 MOVE FORWARD 2 FROM c;
                 GET DIAGNOSTICS rc = ROW_COUNT;
                 out_txt := out_txt || ',mv=' || rc::text;
                 CLOSE c;
                 RETURN out_txt;
             END;
             $$;

             CREATE FUNCTION ref_demo(lim INT) RETURNS TEXT LANGUAGE plpgsql AS $$
             DECLARE
                 rc REFCURSOR;
                 k INT;
                 nm TEXT;
                 res TEXT := '';
             BEGIN
                 OPEN rc FOR EXECUTE 'SELECT id, name FROM cur_items ORDER BY id LIMIT $1' USING lim;
                 LOOP
                     FETCH rc INTO k, nm;
                     EXIT WHEN NOT FOUND;
                     IF res <> '' THEN res := res || ','; END IF;
                     res := res || k::text || ':' || nm;
                 END LOOP;
                 CLOSE rc;
                 RETURN res;
             END;
             $$;

             CREATE FUNCTION for_cur_demo(lo INT, stop_id INT) RETURNS TEXT LANGUAGE plpgsql AS $$
             DECLARE
                 c CURSOR (p INT) FOR SELECT id, name FROM cur_items WHERE price >= p ORDER BY id;
                 r RECORD;
                 acc TEXT := '';
             BEGIN
                 FOR r IN c(lo) LOOP
                     acc := acc || r.name;
                     EXIT WHEN r.id = stop_id;
                 END LOOP;
                 RETURN acc || ':' || FOUND::text;
             END;
             $$;",
        )
        .await
        .expect("create PL/pgSQL functions");

    // 1. FOREACH with binary Vec<i32> param (non-empty and empty).
    let s1: i32 = client
        .query_one("SELECT sum_arr($1)", &[&vec![1_i32, -5, 2, 3, 999, 100]])
        .await
        .expect("sum_arr non-empty")
        .get(0);
    assert_eq!(s1, 6);
    let s_empty: i32 = client
        .query_one("SELECT sum_arr($1)", &[&Vec::<i32>::new()])
        .await
        .expect("sum_arr empty")
        .get(0);
    assert_eq!(s_empty, 0);
    let null_arr_err = client
        .query_one("SELECT sum_arr(NULL::int[])", &[])
        .await
        .expect_err("FOREACH on NULL array must fail 22004");
    assert_eq!(sqlstate(&null_arr_err), "22004");

    // 2. Single INOUT & multi-OUT composite & SETOF record over binary wire.
    let doubled: i32 = client
        .query_one("SELECT dbl($1)", &[&21_i32])
        .await
        .expect("dbl INOUT")
        .get(0);
    assert_eq!(doubled, 42);

    let sd = client
        .query_one("SELECT total, diff FROM sum_diff($1, $2)", &[&10_i32, &3_i32])
        .await
        .expect("sum_diff multi-OUT");
    assert_eq!((sd.get::<_, i32>(0), sd.get::<_, i32>(1)), (13, 7));

    let sqs: Vec<(i32, i32)> = client
        .query("SELECT k, sq FROM squares($1) ORDER BY k", &[&3_i32])
        .await
        .expect("squares SETOF record")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(sqs, vec![(1, 1), (2, 4), (3, 9)]);

    // 3. VARIADIC: positional args and explicit VARIADIC binary Vec<i32>.
    let v_pos: i32 = client
        .query_one("SELECT add_all($1, $2, $3)", &[&2_i32, &4_i32, &6_i32])
        .await
        .expect("VARIADIC positional")
        .get(0);
    assert_eq!(v_pos, 12);
    let v_arr: i32 = client
        .query_one("SELECT add_all(VARIADIC $1)", &[&vec![10_i32, 20, 30]])
        .await
        .expect("VARIADIC array")
        .get(0);
    assert_eq!(v_arr, 60);

    // 4. PL/pgSQL cursors: SCROLL + MOVE + REFCURSOR EXECUTE USING + FOR IN cur + error codes.
    let cur_res: String = client
        .query_one("SELECT cur_demo($1)", &[&20_i32])
        .await
        .expect("cur_demo")
        .get(0);
    assert_eq!(cur_res, "b,d,c,b,mv=2");

    let ref_res: String = client
        .query_one("SELECT ref_demo($1)", &[&3_i32])
        .await
        .expect("ref_demo")
        .get(0);
    assert_eq!(ref_res, "1:a,2:b,3:c");

    let for_res: String = client
        .query_one("SELECT for_cur_demo($1, $2)", &[&10_i32, &2_i32])
        .await
        .expect("for_cur_demo")
        .get(0);
    assert_eq!(for_res, "ab:true");

    let closed_err = client
        .batch_execute("DO $$ DECLARE c REFCURSOR; x INT; BEGIN FETCH c INTO x; END; $$")
        .await
        .expect_err("FETCH from a cursor variable that is null must fail 22004");
    assert_eq!(sqlstate(&closed_err), "22004");

    let dup_open_err = client
        .batch_execute("DO $$ DECLARE c CURSOR FOR SELECT 1; BEGIN OPEN c; OPEN c; END; $$")
        .await
        .expect_err("double OPEN must fail 42P03");
    assert_eq!(sqlstate(&dup_open_err), "42P03");
}
