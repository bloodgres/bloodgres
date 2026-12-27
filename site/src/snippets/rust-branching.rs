use bloodgres::{Server, Snapshot};
use tokio::sync::OnceCell;
use tokio_postgres::{Client, NoTls};

static TEMPLATE: OnceCell<(Server, Snapshot)> = OnceCell::const_new();

async fn connect(url: &str) -> Client {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(conn);
    client
}

/// Migrate once per test binary, then give every test its own copy.
async fn test_db() -> (Server, Client) {
    let (base, snap) = TEMPLATE
        .get_or_init(|| async {
            let base = Server::in_memory().expect("start bloodgres");
            let client = connect(&base.url("app")).await;
            client
                .batch_execute(include_str!("../migrations/schema.sql"))
                .await
                .expect("migrate");
            let snap = base.snapshot().expect("snapshot");
            (base, snap)
        })
        .await;

    let branch = base.branch_server(*snap).expect("branch");
    let client = connect(&branch.url("app")).await;
    (branch, client)
}

#[tokio::test]
async fn deleting_users_stays_inside_this_test() {
    let (_db, client) = test_db().await;
    client.execute("DELETE FROM users", &[]).await.unwrap();
    let left: i64 = client.query_one("SELECT count(*) FROM users", &[]).await.unwrap().get(0);
    assert_eq!(left, 0);
}

#[tokio::test]
async fn every_test_starts_from_the_migrated_state() {
    let (_db, client) = test_db().await;
    let seeded: i64 = client.query_one("SELECT count(*) FROM users", &[]).await.unwrap().get(0);
    assert_eq!(seeded, 2);
}
