//! v0.6.2 regressions for issue #19: who may log in, with which password, to which database, and who
//! can keep others from connecting.

mod common;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bloodgres::{AuthMode, Server};
use common::*;

const MODES: [AuthMode; 2] = [AuthMode::Cleartext, AuthMode::ScramSha256];

fn server(mode: AuthMode) -> Server {
    Server::in_memory_builder()
        .auth_mode(mode)
        .role_auth(mode != AuthMode::Cleartext)
        .tcp_token("boot")
        .build()
        .expect("server")
}

fn url(server: &Server, user: &str, password: &str, db: &str) -> String {
    format!(
        "postgres://{user}:{password}@127.0.0.1:{}/{db}?sslmode=disable",
        server.port()
    )
}

/// SQLSTATE of a TCP login, or `connected as <current_user>`.
async fn login(server: &Server, user: &str, password: &str, db: &str) -> String {
    login_url(&url(server, user, password, db)).await
}

async fn login_url(url: &str) -> String {
    match try_connect(url).await {
        Ok(client) => {
            let row = client
                .query_one("SELECT current_user::text", &[])
                .await
                .expect("current_user");
            format!("connected as {}", row.get::<_, String>(0))
        }
        Err(e) => sqlstate(&e),
    }
}

#[test]
fn a_startup_without_a_user_is_refused_before_authentication() {
    for mode in MODES {
        let srv = server(mode);
        // Roles make the engine stricter with unknown names, but not with none.
        for with_roles in [false, true] {
            if with_roles {
                Local::open(srv.engine()).sql("CREATE ROLE someone LOGIN");
            }
            for params in [
                &[("database", "postgres")][..],
                &[("user", ""), ("database", "postgres")],
                &[],
                &[("user", ""), ("replication", "true")],
                &[("replication", "database"), ("database", "postgres")],
            ] {
                let packet = startup(params);
                let mut refusals = vec![{
                    let mut c = Raw::tcp(srv.port());
                    c.send(&packet);
                    c.expect_fatal()
                }];
                #[cfg(unix)]
                refusals.push({
                    let mut c = Raw::unix(&srv);
                    c.send(&packet);
                    c.expect_fatal()
                });
                for (severity, code, message) in refusals {
                    assert_eq!((&*severity, &*code), ("FATAL", "28000"), "{params:?}");
                    assert_eq!(message, "no PostgreSQL user name specified in startup packet");
                }
            }
        }
    }
}

#[tokio::test]
async fn an_unknown_role_is_not_the_superuser_on_a_fresh_server() {
    for mode in MODES {
        let srv = server(mode);
        #[cfg(unix)]
        for replication in [None, Some("true")] {
            let mut params = vec![("user", "ghost"), ("database", "postgres")];
            params.extend(replication.map(|r| ("replication", r)));
            let mut c = Raw::unix(&srv);
            c.send(&startup(&params));
            let (severity, code, message) = c.expect_fatal();
            assert_eq!((&*severity, &*code), ("FATAL", "28000"));
            assert_eq!(message, "role \"ghost\" does not exist");
        }
        // Without the right password, nothing tells that the role does not exist.
        assert_eq!(login(&srv, "ghost", "guess", "postgres").await, "28P01");
        let with_boot_password = match mode {
            AuthMode::Cleartext => "28000",
            _ => "28P01",
        };
        assert_eq!(login(&srv, "ghost", "boot", "postgres").await, with_boot_password);

        assert_eq!(login(&srv, "postgres", "boot", "postgres").await, "connected as postgres");
        assert_eq!(login(&srv, "postgres", "guess", "postgres").await, "28P01");
        #[cfg(unix)]
        assert_eq!(login_url(&srv.url("postgres")).await, "connected as postgres");
    }
}

#[tokio::test]
async fn every_role_has_its_own_password() {
    for mode in MODES {
        let srv = server(mode);
        Local::open(srv.engine()).sql(
            "CREATE ROLE alice LOGIN PASSWORD 'alice-pw';
             CREATE ROLE bare LOGIN;
             CREATE ROLE group_role NOLOGIN PASSWORD 'group-pw'",
        );
        assert_eq!(login(&srv, "alice", "alice-pw", "postgres").await, "connected as alice");
        for (user, password) in [
            ("alice", "boot"),
            ("alice", "nope"),
            ("bare", "boot"),
            ("bare", "x"),
            ("postgres", "alice-pw"),
            ("group_role", "boot"),
        ] {
            assert_eq!(login(&srv, user, password, "postgres").await, "28P01", "{user}/{password}");
        }
        assert_eq!(login(&srv, "group_role", "group-pw", "postgres").await, "28000");

        // A password of its own replaces the one the server was started with.
        let mut admin = Local::open(srv.engine());
        admin.sql("ALTER ROLE postgres PASSWORD 'pg-pw'");
        assert_eq!(login(&srv, "postgres", "pg-pw", "postgres").await, "connected as postgres");
        assert_eq!(login(&srv, "postgres", "boot", "postgres").await, "28P01");
    }
}

#[tokio::test]
async fn clearing_the_superuser_password_does_not_bring_the_boot_password_back() {
    for clear in ["NULL", "''"] {
        let clear = format!("ALTER ROLE postgres PASSWORD {clear}");
        // Also when the boot password is the only one there ever was, and in a branch.
        for set_first in [true, false] {
            let srv = server(AuthMode::ScramSha256);
            let mut admin = Local::open(srv.engine());
            assert_eq!(login(&srv, "postgres", "boot", "postgres").await, "connected as postgres");
            let before = srv.snapshot().expect("snapshot");
            if set_first {
                admin.sql("ALTER ROLE postgres PASSWORD 'explicit'");
                assert_eq!(login(&srv, "postgres", "boot", "postgres").await, "28P01");
            }
            admin.sql(&clear);
            let branches = [
                srv.branch_server(srv.snapshot().expect("snapshot")).expect("branch"),
                srv.branch_server(before).expect("branch"),
            ];
            for password in ["boot", "explicit"] {
                assert_eq!(login(&srv, "postgres", password, "postgres").await, "28P01");
                assert_eq!(login(&branches[0], "postgres", password, "postgres").await, "28P01");
            }
            assert_eq!(
                login(&branches[1], "postgres", "boot", "postgres").await,
                "connected as postgres"
            );
        }
    }

    // Under cleartext, where no password was asked for, the boot password stands in for none.
    let srv = server(AuthMode::Cleartext);
    let mut admin = Local::open(srv.engine());
    admin.sql("ALTER ROLE postgres PASSWORD 'explicit'; ALTER ROLE postgres PASSWORD NULL");
    assert_eq!(login(&srv, "postgres", "boot", "postgres").await, "connected as postgres");
}

#[tokio::test]
async fn a_database_directory_remembers_that_the_password_was_cleared() {
    let scratch = Scratch::new("cleared");
    let dir = scratch.join("db");
    let open = |mode: AuthMode, token: &str| {
        Server::open_builder(&dir)
            .auth_mode(mode)
            .role_auth(mode != AuthMode::Cleartext)
            .tcp_token(token)
            .build()
            .expect("server")
    };
    // Every start has a boot password of its own, whatever the mode was before.
    for (mode, token) in [
        (AuthMode::Cleartext, "one"),
        (AuthMode::ScramSha256, "two"),
        (AuthMode::ScramSha256, "three"),
        (AuthMode::Cleartext, "four"),
        (AuthMode::ScramSha256, "five"),
    ] {
        let srv = open(mode, token);
        assert_eq!(login(&srv, "postgres", token, "postgres").await, "connected as postgres");
        assert_eq!(login(&srv, "postgres", "zero", "postgres").await, "28P01");
    }
    {
        let srv = open(AuthMode::ScramSha256, "six");
        Local::open(srv.engine()).sql("ALTER ROLE postgres PASSWORD NULL");
        assert_eq!(login(&srv, "postgres", "six", "postgres").await, "28P01");
    }
    let srv = open(AuthMode::ScramSha256, "seven");
    assert_eq!(login(&srv, "postgres", "seven", "postgres").await, "28P01");
    // The Unix socket needs no password, so nobody is locked out.
    #[cfg(unix)]
    assert_eq!(login_url(&srv.url("postgres")).await, "connected as postgres");
}

#[tokio::test]
async fn nologin_on_the_superuser_only_affects_the_superuser() {
    for mode in MODES {
        for other_superuser in [true, false] {
            let srv = server(mode);
            let mut admin = Local::open(srv.engine());
            admin.sql(
                "CREATE ROLE alice LOGIN PASSWORD 'alice-pw';
                 CREATE ROLE gone NOLOGIN PASSWORD 'gone-pw';
                 CREATE DATABASE app",
            );
            if other_superuser {
                admin.sql("CREATE ROLE boss SUPERUSER LOGIN PASSWORD 'boss-pw'");
            }
            admin.sql("ALTER ROLE postgres NOLOGIN");

            assert!(!srv.is_standby());
            assert_eq!(login(&srv, "alice", "alice-pw", "app").await, "connected as alice");
            assert_eq!(login(&srv, "alice", "nope", "app").await, "28P01");
            assert_eq!(login(&srv, "alice", "alice-pw", "nowhere").await, "3D000");
            assert_eq!(login(&srv, "gone", "gone-pw", "app").await, "28000");
            assert_eq!(login(&srv, "ghost", "x", "app").await, "28P01");
            assert_eq!(login(&srv, "postgres", "boot", "app").await, "28000");
            #[cfg(unix)]
            {
                assert_eq!(login_url(&srv.url_for_user("alice", "app")).await, "connected as alice");
                assert_eq!(login_url(&srv.url("app")).await, "28000");
                assert_eq!(login_url(&srv.url_for_user("ghost", "app")).await, "28000");
            }
            if other_superuser {
                assert_eq!(login(&srv, "boss", "boss-pw", "app").await, "connected as boss");
                // Replication does not depend on it either.
                #[cfg(unix)]
                {
                    let mut c = Raw::unix(&srv);
                    c.send(&startup(&[("user", "boss"), ("replication", "true")]));
                    c.read_until(b"Z");
                    c.send(&query("IDENTIFY_SYSTEM"));
                    let frames = c.read_until(b"Z");
                    assert!(frames.iter().any(|(tag, _)| *tag == b'D'), "{frames:?}");
                }
            }

            admin.sql("ALTER ROLE postgres LOGIN");
            assert_eq!(login(&srv, "postgres", "boot", "app").await, "connected as postgres");
        }
    }
}

#[tokio::test]
async fn only_roles_that_may_create_databases_create_one_by_connecting() {
    for mode in MODES {
        let srv = server(mode);
        let mut admin = Local::open(srv.engine());
        admin.sql(
            "CREATE ROLE plain LOGIN PASSWORD 'pw';
             CREATE ROLE maker LOGIN CREATEDB PASSWORD 'pw';
             CREATE DATABASE there",
        );
        assert_eq!(login(&srv, "plain", "pw", "there").await, "connected as plain");
        assert_eq!(login(&srv, "plain", "pw", "nowhere").await, "3D000");
        #[cfg(unix)]
        for replication in [None, Some("database")] {
            let mut params = vec![("user", "plain"), ("database", "nowhere")];
            params.extend(replication.map(|r| ("replication", r)));
            let mut c = Raw::unix(&srv);
            c.send(&startup(&params));
            let (severity, code, message) = c.expect_fatal();
            assert_eq!((&*severity, &*code), ("FATAL", "3D000"));
            assert_eq!(message, "database \"nowhere\" does not exist");
        }
        let count = "SELECT count(*) FROM pg_database WHERE datname IN ('nowhere', 'plain')";
        assert_eq!(admin.one(count), "0", "a refused client must not leave a database behind");

        assert_eq!(login(&srv, "maker", "pw", "made").await, "connected as maker");
        assert_eq!(login(&srv, "postgres", "boot", "made_too").await, "connected as postgres");
        assert_eq!(login(&srv, "plain", "pw", "made").await, "connected as plain");
    }
}

/// Issue #39: the database belonged to `postgres`, and the role could create nothing in it.
#[tokio::test]
async fn a_database_made_by_connecting_belongs_to_the_role_that_connected() {
    for mode in MODES {
        let srv = server(mode);
        let mut admin = Local::open(srv.engine());
        admin.sql("CREATE ROLE \"app user\" LOGIN CREATEDB PASSWORD 'pw'");
        for db in ["slot_1", "Slot \"2\""] {
            let encoded = db.replace(' ', "%20").replace('"', "%22");
            let client = try_connect(&url(&srv, "app%20user", "pw", &encoded))
                .await
                .expect("connect");
            client
                .batch_execute(
                    "CREATE TABLE migrations (id serial PRIMARY KEY, migration varchar(255) NOT NULL);
                     INSERT INTO migrations (migration) VALUES ('first')",
                )
                .await
                .expect("the owner of a database may create tables in public");
            let owner = format!(
                "SELECT pg_get_userbyid(datdba) FROM pg_database WHERE datname = '{db}'"
            );
            assert_eq!(admin.one(&owner), "app user");
        }
    }
}

#[tokio::test]
async fn a_url_for_another_role_never_carries_the_superuser_password() {
    for mode in MODES {
        let srv = server(mode);
        Local::open(srv.engine()).sql("CREATE ROLE \"app user\" LOGIN");
        assert!(!srv.tcp_url_for_user("app user", "postgres").contains("boot"));
        assert!(srv.issue_role_password("postgres").is_err());
        assert!(srv.issue_role_password("nobody").is_err());

        srv.issue_role_password("app user").expect("password");
        let app_url = srv.tcp_url_for_user("app user", "postgres");
        assert_eq!(login_url(&app_url).await, "connected as app user");
        let as_postgres = app_url.replace("app%20user", "postgres");
        assert_ne!(as_postgres, app_url);
        assert_eq!(login_url(&as_postgres).await, "28P01");
        assert_eq!(login(&srv, "app%20user", "boot", "postgres").await, "28P01");
        assert_eq!(login_url(&srv.tcp_url("postgres")).await, "connected as postgres");

        let branch = srv
            .branch_server(srv.snapshot().expect("snapshot"))
            .expect("branch");
        let url = branch.tcp_url_for_user("app user", "postgres");
        assert_eq!(login_url(&url).await, "connected as app user");
    }
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(scratch: &Scratch, name: &str, args: &[&str]) -> (KillOnDrop, Vec<(String, String)>) {
    let ready = scratch.join(name);
    let child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_bloodgres"))
            .arg("serve")
            .args(args)
            .arg("--ready-file")
            .arg(&ready)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn"),
    );
    wait_until("the server is ready", Duration::from_secs(60), || ready.is_file());
    let text = std::fs::read_to_string(&ready).expect("ready file");
    let vars = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    (child, vars)
}

#[tokio::test]
async fn serve_user_hands_out_a_password_for_that_role_only() {
    let scratch = Scratch::new("serve-user");
    let dir = scratch.join("db");
    let dir = dir.to_str().expect("UTF-8");
    for (i, auth) in ["--auth=cleartext", "--auth=scram-sha-256", "--auth=cleartext"]
        .into_iter()
        .enumerate()
    {
        // The directory is reused: a restart gets the role a new password.
        let args = ["--dir", dir, "--db", "app", "--user", "alice", auth];
        let (mut child, vars) = serve(&scratch, &format!("ready{i}"), &args);
        let var = |name: &str| &vars.iter().find(|(k, _)| k == name).expect("variable").1;
        let tcp = var("TCP_URL");
        assert!(tcp.starts_with("postgres://alice:"), "{tcp}");
        assert_eq!(login_url(tcp).await, "connected as alice");
        #[cfg(unix)]
        assert_eq!(login_url(var("UDS_URL")).await, "connected as alice");
        let stolen = tcp.replacen("alice", "postgres", 1);
        assert_eq!(login_url(&stolen).await, "28P01", "{auth}");
        #[cfg(unix)]
        {
            let status = Command::new("kill")
                .arg(child.0.id().to_string())
                .status()
                .expect("kill");
            assert!(status.success());
            assert!(child.0.wait().expect("exit").success());
        }
    }
}

/// With every session slot taken and the cancel headroom held by silent connections, a cancel request
/// still goes through, and so does a new client once a slot is free.
#[test]
fn silent_connections_cannot_keep_a_cancel_request_out() {
    let srv = Server::in_memory_builder()
        .max_sessions(2)
        .tcp_token("boot")
        .build()
        .expect("server");
    let log_in = || {
        let mut c = Raw::tcp(srv.port());
        c.send(&startup(&[("user", "postgres"), ("database", "postgres")]));
        c.password("boot");
        let key = c
            .read_until(b"Z")
            .into_iter()
            .find(|(tag, _)| *tag == b'K')
            .expect("BackendKeyData")
            .1;
        (c, key)
    };
    let (mut busy, key) = log_in();
    let (other, _) = log_in();
    busy.send(&query("SELECT pg_sleep(30)"));

    /// Ends the flood also when an assertion fails.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }
    let flooding = AtomicBool::new(true);
    std::thread::scope(|scope| {
        let _stop = Stop(&flooding);
        scope.spawn(|| {
            let mut idle = VecDeque::new();
            while flooding.load(Ordering::Relaxed) {
                idle.extend(TcpStream::connect(("127.0.0.1", srv.port())));
                if idle.len() > 60 {
                    idle.pop_front();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        std::thread::sleep(Duration::from_millis(400));

        let mut cancel = TcpStream::connect(("127.0.0.1", srv.port())).expect("connect");
        let mut packet = 16u32.to_be_bytes().to_vec();
        packet.extend_from_slice(&80_877_102u32.to_be_bytes());
        packet.extend_from_slice(&key);
        cancel.write_all(&packet).expect("cancel request");
        let mut reply = Vec::new();
        let _ = cancel.read_to_end(&mut reply);
        assert!(reply.is_empty(), "refused: {}", String::from_utf8_lossy(&reply));
        let start = Instant::now();
        let frames = busy.read_until(b"Z");
        let error = frames.iter().find(|(tag, _)| *tag == b'E').expect("canceled");
        assert_eq!(error_field(&error.1, b'C').as_deref(), Some("57014"));
        assert!(start.elapsed() < Duration::from_secs(5));

        drop(other);
        std::thread::sleep(Duration::from_millis(200));
        let (mut client, _) = log_in();
        client.send(&query("SELECT 1"));
        client.read_until(b"Z");
    });
}
