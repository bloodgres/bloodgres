//! Issue #3 over the wire: a bulk import that is rolled back leaves neither rows nor memory behind,
//! and sessions that write in bulk at the same time end up with what each of them was told.

use bloodgres::Server;
use tokio_postgres::{Client, NoTls};

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

const SCHEMA: &str = "
    create table firms (id bigint primary key);
    insert into firms select g from generate_series(1, 20) g;
    create table ledger (id bigserial primary key, firm_id bigint not null references firms,
        doc text not null, amount numeric(14, 2) not null, memo text, unique (firm_id, doc));
    create index ledger_memo on ledger (memo);
    insert into ledger (firm_id, doc, amount, memo)
        select 1 + g % 20, 'OLD' || g, g * 1.25, 'memo ' || g % 500 from generate_series(1, 20000) g;";

const REPORT: &str = "select count(*)::text || ' ' || sum(amount)::text || ' '
    || count(distinct doc)::text || ' ' || count(distinct memo)::text from ledger";

async fn one(client: &Client, sql: &str) -> String {
    client.query_one(sql, &[]).await.expect(sql).get(0)
}

fn import(tag: &str, rows: u32) -> String {
    format!(
        "insert into ledger (firm_id, doc, amount, memo)
         select 1 + g % 20, '{tag}' || g, 1, 'new ' || g from generate_series(1, {rows}) g"
    )
}

/// Resident memory of this process, where the server runs too, in MiB.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn resident_mib() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("status");
    let line = status
        .lines()
        .find(|l| l.starts_with("VmRSS:"))
        .expect("VmRSS");
    let kib: f64 = line
        .split_whitespace()
        .nth(1)
        .expect("size")
        .parse()
        .expect("number");
    kib / 1024.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue3_bulk_rollback_and_concurrent_imports() {
    let server = Server::in_memory().expect("server");
    let url = server.tcp_url("postgres");
    let client = connect(&url).await;
    client.batch_execute(SCHEMA).await.expect("schema");
    let before = one(&client, REPORT).await;

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let resident = resident_mib();
    for (round, rows) in [5_000, 100_000, 100_000].into_iter().enumerate() {
        client.batch_execute("begin").await.expect("begin");
        let sql = import(&format!("R{round}-"), rows);
        assert_eq!(
            client.execute(&sql, &[]).await.expect("import"),
            rows as u64
        );
        client.batch_execute("rollback").await.expect("rollback");
        assert_eq!(one(&client, REPORT).await, before);
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // The import took a multiple of what was there; what stays is within a quarter, and 16 MiB
        // for the tables of the allocator and the connection.
        let after = resident_mib();
        assert!(
            after <= resident * 1.25 + 16.0,
            "{resident:.0} MiB before the imports, {after:.0} MiB after their rollback"
        );
    }

    // Four sessions import at once; two commit, one rolls back, one fails on a row of its own.
    let mut sessions = Vec::new();
    for n in 0..4 {
        let url = url.clone();
        sessions.push(tokio::spawn(async move {
            let client = connect(&url).await;
            for round in 0..5 {
                client.batch_execute("begin").await.expect("begin");
                let sql = import(&format!("S{n}-{round}-"), 400);
                assert_eq!(client.execute(&sql, &[]).await.expect("import"), 400);
                let changed = client
                    .execute(
                        &format!("update ledger set amount = 2 where doc like 'S{n}-{round}-%'"),
                        &[],
                    )
                    .await
                    .expect("update");
                assert_eq!(changed, 400);
                match n {
                    0 | 1 => client.batch_execute("commit").await.expect("commit"),
                    2 => client.batch_execute("rollback").await.expect("rollback"),
                    _ => {
                        let again = client.execute(&sql, &[]).await.expect_err("duplicates");
                        assert_eq!(again.code().expect("code").code(), "23505");
                        client.batch_execute("rollback").await.expect("rollback");
                    }
                }
            }
        }));
    }
    for s in sessions {
        s.await.expect("session");
    }
    let new = one(
        &client,
        "select count(*)::text || ' ' || sum(amount)::text from ledger where memo like 'new %'",
    )
    .await;
    assert_eq!(new, "4000 8000.00");
    client
        .batch_execute("delete from ledger where memo like 'new %'")
        .await
        .expect("delete");
    assert_eq!(one(&client, REPORT).await, before);
}
