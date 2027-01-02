//! Issue #30 over the wire: responses and values of 64 MiB and more arrive whole and leave the
//! session usable, and what they took of memory and of disk goes back.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use bloodgres::Server;
use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _, future::poll_fn, pin_mut};
use tokio_postgres::{AsyncMessage, Client, NoTls, SimpleQueryMessage};

const MIB: usize = 1024 * 1024;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("bloodgres-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create scratch dir");
        Self(root)
    }

    fn db(&self) -> PathBuf {
        self.0.join("db")
    }

    /// Size of a file of the database, in bytes; 0 if there is none.
    fn size(&self, file: &str) -> u64 {
        fs::metadata(self.db().join(file)).map_or(0, |m| m.len())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `len` characters that do not compress.
fn noise(len: usize) -> String {
    let mut x = len as u64 | 1;
    let digit = |_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-"[(x >> 58) as usize]
            as char
    };
    (0..len).map(digit).collect()
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

async fn run(client: &Client, sql: &str) {
    client.batch_execute(sql).await.expect(sql);
}

async fn number(client: &Client, sql: &str) -> i64 {
    client.query_one(sql, &[]).await.expect(sql).get(0)
}

/// Resident memory of this process, where the server runs too, in MiB.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn resident_mib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("status");
    let line = status.lines().find(|l| l.starts_with("VmRSS:"));
    let kib = line.and_then(|l| l.split_whitespace().nth(1));
    kib.expect("VmRSS").parse::<u64>().expect("number") / 1024
}

/// Wait until the server is down to `most` MiB, which it may be a moment after the last byte was
/// sent.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
async fn settles_below(most: u64) {
    for _ in 0..50 {
        if resident_mib() <= most {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{} MiB stay resident, want {most} or less", resident_mib());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v070_select_and_copy_of_more_than_64_mib() {
    let server = Server::in_memory().expect("server");
    let client = connect(&server.tcp_url("postgres")).await;
    run(
        &client,
        "CREATE TABLE wide (id INT PRIMARY KEY, body TEXT);
         INSERT INTO wide SELECT g, repeat(substr('ABCDEFGHIJKLMNOPQRSTUVWXYZ', 1 + g % 26, 1), 1000) FROM generate_series(1, 400) g",
    )
    .await;
    run(&client, "SELECT 1").await;
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let resident = resident_mib();

    // 80,000 rows of 1,000 bytes, by the extended protocol.
    let wide = "SELECT a.id, a.body FROM wide a CROSS JOIN generate_series(1, 200) n";
    let rows = client.query_raw(wide, &[] as &[i32]).await.expect("query");
    pin_mut!(rows);
    let (mut count, mut bytes) = (0, 0);
    while let Some(row) = rows.next().await {
        let row = row.expect("row");
        let (id, body): (i32, &str) = (row.get(0), row.get(1));
        assert_eq!(body.as_bytes()[999], b'A' + (id % 26) as u8);
        count += 1;
        bytes += body.len();
    }
    assert_eq!((count, bytes), (80_000, 80_000_000));
    assert!(bytes > 64 * MIB);
    assert_eq!(number(&client, "SELECT count(*) FROM wide").await, 400);

    // And by the simple protocol, with a statement after it.
    let messages = client
        .simple_query(&format!("{wide}; SELECT 'done' AS word"))
        .await
        .expect("simple query");
    let last = messages.iter().rev().find_map(|m| match m {
        SimpleQueryMessage::Row(row) => row.get(0),
        _ => None,
    });
    assert_eq!(last, Some("done"));
    drop(messages);

    let out = client
        .copy_out(&format!("COPY ({wide}) TO STDOUT"))
        .await
        .expect("copy");
    pin_mut!(out);
    let (mut lines, mut bytes) = (0, 0);
    while let Some(chunk) = out.next().await {
        let chunk = chunk.expect("chunk");
        lines += chunk.iter().filter(|b| **b == b'\n').count();
        bytes += chunk.len();
    }
    assert_eq!(lines, 80_000);
    assert!(bytes > 64 * MIB);
    assert_eq!(number(&client, "SELECT count(*) FROM wide").await, 400);

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    settles_below(resident + 48).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v070_values_of_64_mib_and_more_are_toasted_and_their_space_returns() {
    let scratch = Scratch::new("v070-toast");
    {
        let server = Server::open(scratch.db()).expect("server");
        let client = connect(&server.url("postgres")).await;
        run(
            &client,
            "CREATE TABLE big (id INT PRIMARY KEY, body TEXT);
             CREATE TABLE small (id INT PRIMARY KEY, body TEXT);
             INSERT INTO small SELECT 1, string_agg(md5(g::text), '') FROM generate_series(1, 300) g",
        )
        .await;
        // The first is 64 MiB to the byte.
        let values = [noise(64 * MIB), noise(80 * MIB)];
        let copy = client.copy_in("COPY big FROM STDIN").await.expect("copy");
        pin_mut!(copy);
        for (n, value) in values.iter().enumerate() {
            let line = Bytes::from(format!("{}\t{value}\n", n + 1));
            for at in (0..line.len()).step_by(MIB) {
                let piece = line.slice(at..line.len().min(at + MIB));
                copy.send(piece).await.expect("piece");
            }
        }
        assert_eq!(copy.finish().await.expect("copied"), 2);
        for (n, value) in values.iter().enumerate() {
            let row = client
                .query_one("SELECT body FROM big WHERE id = $1", &[&(n as i32 + 1)])
                .await
                .expect("value");
            assert!(row.get::<_, &str>(0) == value, "value {n} is another");
        }
        assert!(scratch.size("toast.bg") > 128 * MIB as u64);
        // The rows themselves hold only pointers.
        run(&client, "CHECKPOINT").await;
        assert!(scratch.size("db.bg") < 8 * MIB as u64);
    }

    let server = Server::open(scratch.db()).expect("open again");
    let client = connect(&server.url("postgres")).await;
    let long = "SELECT sum(length(body))::bigint FROM big";
    assert_eq!(number(&client, long).await, 150_994_944);
    run(&client, "DROP TABLE big; CHECKPOINT").await;
    assert!(scratch.size("toast.bg") < MIB as u64);
    let small = "SELECT length(body)::bigint FROM small";
    assert_eq!(number(&client, small).await, 9_600);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v070_paged_tables_return_their_space() {
    let scratch = Scratch::new("v070-pages");
    let server = Server::open(scratch.db()).expect("server");
    let client = connect(&server.url("postgres")).await;
    run(
        &client,
        "SET shared_buffers = '128kB';
         CREATE TABLE keep (id INT PRIMARY KEY, pad TEXT);
         CREATE TABLE gone (id INT PRIMARY KEY, pad TEXT);
         INSERT INTO keep SELECT g, repeat('k', 700) FROM generate_series(1, 2000) g;
         INSERT INTO gone SELECT g, repeat('g', 700) FROM generate_series(1, 20000) g;
         CHECKPOINT",
    )
    .await;
    let full = scratch.size("pages.bg");
    assert!(full > 12 * MIB as u64, "{full} bytes of pages");
    run(&client, "DROP TABLE gone; CHECKPOINT").await;
    let left = scratch.size("pages.bg");
    assert!(left < full / 4, "{left} of {full} bytes stay");
    let sum = "SELECT sum(length(pad))::bigint FROM keep";
    assert_eq!(number(&client, sum).await, 1_400_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v070_a_listener_gets_every_one_of_many_long_notifications() {
    let server = Server::in_memory().expect("server");
    let url = server.tcp_url("postgres");
    let (listener, mut connection) = tokio_postgres::connect(&url, NoTls).await.expect("connect");
    let (tell, mut told) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(message) = poll_fn(|cx| connection.poll_message(cx)).await {
            if let Ok(AsyncMessage::Notification(n)) = message {
                let _ = tell.send(n.payload().to_owned());
            }
        }
    });
    run(&listener, "LISTEN news").await;

    let sender = connect(&url).await;
    let notify = "SELECT count(pg_notify('news', g || repeat('n', 7000)))
        FROM generate_series(1, 4000) g";
    assert_eq!(number(&sender, notify).await, 4000);
    for n in 1..=4000 {
        let payload = tokio::time::timeout(Duration::from_secs(60), told.recv())
            .await
            .expect("in time")
            .expect("notification");
        assert!(payload.starts_with(&format!("{n}n")) && payload.len() > 7000);
    }
    assert_eq!(number(&listener, "SELECT 1::bigint").await, 1);
}

/// The result of a sort through files is that of the sort in memory, whichever kind of server it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v070_sorts_with_little_work_mem_go_through_files() {
    let scratch = Scratch::new("v070-sort");
    let servers = [
        Server::in_memory().expect("server"),
        Server::open(scratch.db()).expect("server"),
    ];
    for server in &servers {
        let client = connect(&server.url("postgres")).await;
        run(
            &client,
            "CREATE TABLE s (k INT, b TEXT);
             INSERT INTO s SELECT g, md5(g::text) FROM generate_series(1, 30000) g",
        )
        .await;
        let sorted = "SELECT md5(string_agg(k::text, ',')) FROM (SELECT k FROM s ORDER BY b) q";
        let mut seen = Vec::new();
        for (mem, by_file) in [("64MB", false), ("64kB", true)] {
            run(&client, &format!("SET work_mem = '{mem}'")).await;
            let plan = client
                .query(
                    "EXPLAIN (ANALYZE, COSTS OFF) SELECT k FROM s ORDER BY b",
                    &[],
                )
                .await
                .expect("plan");
            let plan: Vec<String> = plan.iter().map(|r| r.get(0)).collect();
            assert_eq!(
                plan.join("\n").contains("external merge"),
                by_file,
                "{plan:?}"
            );
            let hash: String = client.query_one(sorted, &[]).await.expect("hash").get(0);
            seen.push(hash);
        }
        assert_eq!(seen[0], seen[1]);
    }
}
