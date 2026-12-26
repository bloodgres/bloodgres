//! Minimal standalone Bloodgres PostgreSQL v3.0 server for `psql` and external Laravel/app testing.
//!
//! Usage:
//!   cargo run --release --example serve_bloodgres -- [--memory | --dir /path/to/data] \
//!       [--db actaz] [--ready-file /tmp/bloodgres.env]

use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use bloodgres::Server;

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("serve_bloodgres: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut data_dir: Option<PathBuf> = None;
    let mut dbs: Vec<String> = Vec::new();
    let mut ready_file: Option<PathBuf> = None;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--memory" => data_dir = None,
            "--dir" => {
                let p = args.next().ok_or("--dir requires a path")?;
                data_dir = Some(PathBuf::from(p));
            }
            "--db" => {
                let name = args.next().ok_or("--db requires a database name")?;
                dbs.push(name);
            }
            "--ready-file" => {
                let p = args.next().ok_or("--ready-file requires a path")?;
                ready_file = Some(PathBuf::from(p));
            }
            "-h" | "--help" => {
                println!(
                    "Usage: serve_bloodgres [--memory | --dir PATH] [--db NAME ...] [--ready-file PATH]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    let server = match &data_dir {
        Some(dir) => Server::open(dir)?,
        None => Server::in_memory()?,
    };

    // Pre-create requested databases on startup (ignoring 42P04 already-exists on durable reopen).
    if !dbs.is_empty() {
        let admin_url = server.tcp_url("postgres");
        let (client, conn) = tokio_postgres::connect(&admin_url, tokio_postgres::NoTls).await?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        for db in &dbs {
            if db == "postgres" {
                continue;
            }
            let sql = format!("CREATE DATABASE {}", quote_ident(db));
            match client.batch_execute(&sql).await {
                Ok(()) => {}
                Err(e) if e.code().map(|c| c.code()) == Some("42P04") => {}
                Err(e) => return Err(format!("CREATE DATABASE {db}: {e}").into()),
            }
        }
        drop(client);
        let _ = conn_task.await;
    }

    let primary_db = dbs.first().map(String::as_str).unwrap_or("postgres");
    let uds_url = server.url(primary_db);
    let tcp_url = server.tcp_url(primary_db);
    let port = server.port();

    let payload = format!(
        "UDS_URL={uds_url}\nTCP_URL={tcp_url}\nDATABASE_URL={uds_url}\nPORT={port}\n"
    );
    if let Some(path) = &ready_file {
        let tmp = path.with_extension("tmp");
        let mut f = fs::File::create(&tmp)?;
        f.write_all(payload.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
    }
    print!("{payload}");
    std::io::stdout().flush()?;

    wait_for_shutdown().await;

    if data_dir.is_some() {
        let _ = server.checkpoint();
    }
    drop(server);
    Ok(())
}

#[cfg(unix)]
async fn wait_for_shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}
