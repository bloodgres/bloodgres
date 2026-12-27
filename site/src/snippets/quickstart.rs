use bloodgres::Server;
use tokio_postgres::NoTls;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Starts in about a millisecond. No daemon, no Docker, no port to pick.
    let server = Server::in_memory()?;

    // A normal PostgreSQL URL: any driver that speaks the v3.0 protocol can use it.
    let (client, conn) = tokio_postgres::connect(&server.url("app"), NoTls).await?;
    tokio::spawn(conn);

    client
        .batch_execute("CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL)")
        .await?;
    client
        .execute("INSERT INTO notes (body) VALUES ($1)", &[&"hello from Bloodgres"])
        .await?;

    let row = client.query_one("SELECT count(*) FROM notes", &[]).await?;
    println!("{} note(s)", row.get::<_, i64>(0));
    Ok(())
}
