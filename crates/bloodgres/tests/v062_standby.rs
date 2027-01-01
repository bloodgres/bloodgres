//! v0.6.2: a standby stays one until it is promoted, and only follows a primary whose WAL continues
//! its own (issue #22).
#![cfg(unix)]

mod common;

use std::fs;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use bloodgres::{Engine, Error, Server};
use common::{Local, Raw, Scratch, entries, frame, query, row_cells, startup, wait_until};

const LIMIT: Duration = Duration::from_secs(20);

fn primary() -> Server {
    let server = Server::from_engine(Engine::in_memory().expect("engine")).expect("server");
    Local::open(server.engine()).sql("CREATE TABLE t (v int)");
    server
}

fn replica(dir: &Path, of: &Server) -> Server {
    Server::open_builder(dir)
        .replica_of(of.url("postgres"))
        .build()
        .expect("standby")
}

fn insert(server: &Server, v: i32) {
    Local::open(server.engine()).sql(&format!("INSERT INTO t VALUES ({v})"));
}

/// The values in `t`, or the error.
fn values(server: &Server) -> String {
    Local::open(server.engine())
        .try_sql("SELECT coalesce(string_agg(v::text, ',' ORDER BY v), '') FROM t")
        .map_or_else(|e| e, |rows| rows[0][0].clone().unwrap())
}

fn wait_for(server: &Server, want: &str) {
    wait_until(&format!("the rows {want}"), LIMIT, || values(server) == want);
}

/// Long enough for several attempts to stream.
fn expect_no_stream(server: &Server, want: &str) {
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(values(server), want);
}

fn is_read_only(engine: &Engine) -> bool {
    match Local::open(engine).try_sql("INSERT INTO t VALUES (-1)") {
        Ok(_) => false,
        Err(e) => {
            assert!(e.starts_with("25006"), "{e}");
            true
        }
    }
}

/// System identifier and timeline, or the SQLSTATE of the refusal.
fn identify(server: &Server) -> Result<(String, u32), String> {
    let mut raw = Raw::unix(server);
    raw.send(&startup(&[("user", "postgres"), ("replication", "true")]));
    raw.read_until(b"Z");
    raw.send(&query("IDENTIFY_SYSTEM"));
    let reply = raw.read_until(b"Z");
    if let Some((_, body)) = reply.iter().find(|(tag, _)| *tag == b'E') {
        return Err(common::error_field(body, b'C').unwrap());
    }
    let (_, row) = reply.iter().find(|(tag, _)| *tag == b'D').expect("row");
    let cells = row_cells(row);
    Ok((cells[0].clone().unwrap(), cells[1].as_ref().unwrap().parse().unwrap()))
}

#[test]
fn a_standby_directory_stays_read_only_until_promoted() {
    let scratch = Scratch::new("stays");
    let dir = scratch.join("standby");
    let primary = primary();
    insert(&primary, 1);
    let (system_id, _) = identify(&primary).unwrap();
    {
        let standby = replica(&dir, &primary);
        wait_for(&standby, "1");
        assert_eq!(identify(&standby), Ok((system_id.clone(), 1)));
    }
    let marker = fs::read_to_string(dir.join("standby.signal")).expect("marker");
    assert_eq!(marker, format!("system_id = {system_id}\ntimeline = 1\n"));

    // However it is opened, and as often as it is.
    for _ in 0..2 {
        let engine = Engine::open_dir(&dir).expect("engine");
        assert!(is_read_only(&engine));
        assert_eq!(Local::open(&engine).one("SELECT pg_is_in_recovery()"), "t");
        drop(engine);
        let server = Server::open(&dir).expect("server");
        assert!(server.is_standby() && is_read_only(server.engine()));
        assert_eq!(identify(&server), Ok((system_id.clone(), 1)));
    }
    // It goes on where it was.
    {
        let standby = replica(&dir, &primary);
        insert(&primary, 2);
        wait_for(&standby, "1,2");
    }

    Engine::open_dir(&dir).expect("engine").promote().expect("promote");
    assert!(!dir.join("standby.signal").exists());
    let server = Server::open(&dir).expect("server");
    assert!(!server.is_standby() && !is_read_only(server.engine()));
    assert_eq!(identify(&server), Ok((system_id, 2)));
}

/// Standbys of v0.6.1 have an identifier of their own and no marker.
#[test]
fn a_standby_of_an_earlier_version_adopts_its_primary() {
    let scratch = Scratch::new("adopts");
    let dir = scratch.join("standby");
    let primary = primary();
    insert(&primary, 1);
    wait_for(&replica(&dir, &primary), "1");
    fs::remove_file(dir.join("standby.signal")).expect("remove");
    fs::write(dir.join("cluster.id"), "4711\n").expect("write");

    insert(&primary, 2);
    let standby = replica(&dir, &primary);
    wait_for(&standby, "1,2");
    assert_eq!(identify(&standby), identify(&primary));
    drop(standby);
    assert!(is_read_only(&Engine::open_dir(&dir).expect("engine")));
}

#[test]
fn a_directory_is_marked_once_it_streams() {
    let scratch = Scratch::new("marked");
    let dir = scratch.join("standby");
    let primary = primary();
    let url = primary.url("postgres");
    drop(primary);
    {
        let standby = Server::open_builder(&dir).replica_of(&url).build().expect("standby");
        // Nobody is to follow an identity that is about to change.
        assert_eq!(identify(&standby), Err("57P03".to_owned()));
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(!entries(&dir).iter().any(|n| n == "standby.signal"), "{:?}", entries(&dir));
}

#[test]
fn a_standby_refuses_the_wal_of_another_cluster() {
    let scratch = Scratch::new("foreign");
    let dir = scratch.join("standby");
    let (ours, theirs) = (primary(), primary());
    for server in [&ours, &theirs] {
        insert(server, 1);
    }
    wait_for(&replica(&dir, &ours), "1");
    // Its WAL has a place that looks just like the end of ours.
    insert(&theirs, 99);
    expect_no_stream(&replica(&dir, &theirs), "1");
    insert(&ours, 2);
    wait_for(&replica(&dir, &ours), "1,2");
}

#[test]
fn a_promoted_database_does_not_go_back_to_the_timeline_it_left() {
    let scratch = Scratch::new("back");
    let dir = scratch.join("standby");
    let primary = primary();
    insert(&primary, 1);
    {
        let standby = replica(&dir, &primary);
        wait_for(&standby, "1");
        standby.promote().expect("promote");
        insert(&standby, 10);
    }
    insert(&primary, 2);
    let standby = replica(&dir, &primary);
    expect_no_stream(&standby, "1,10");
    assert_eq!(identify(&standby).unwrap_err(), "57P03");
    drop(standby);
    // It did not become that primary's standby by trying.
    assert!(!is_read_only(&Engine::open_dir(&dir).expect("engine")));
}

#[test]
fn standbys_follow_a_promoted_one_if_they_are_not_ahead_of_it() {
    let scratch = Scratch::new("failover");
    let (a, b, c) = (scratch.join("a"), scratch.join("b"), scratch.join("c"));
    let primary = primary();
    insert(&primary, 1);
    for dir in [&a, &b, &c] {
        wait_for(&replica(dir, &primary), "1");
    }
    // Only c gets this.
    insert(&primary, 2);
    wait_for(&replica(&c, &primary), "1,2");
    let (system_id, _) = identify(&primary).unwrap();
    drop(primary);

    let new = Server::open(&a).expect("server");
    new.promote().expect("promote");
    insert(&new, 3);
    assert_eq!(identify(&new), Ok((system_id.clone(), 2)));
    expect_no_stream(&replica(&c, &new), "1,2");
    {
        let b = replica(&b, &new);
        wait_for(&b, "1,3");
        assert_eq!(identify(&b), Ok((system_id.clone(), 2)));
    }
    // Also after a restart, and its own timeline comes after the one it followed.
    let b = Server::open(&b).expect("server");
    assert_eq!(identify(&b), Ok((system_id.clone(), 2)));
    b.promote().expect("promote");
    assert_eq!(identify(&b), Ok((system_id, 3)));
    insert(&b, 4);
    assert_eq!(values(&b), "1,3,4");
}

#[test]
fn a_standby_of_a_standby_follows_its_promotion() {
    let scratch = Scratch::new("cascade");
    let primary = primary();
    insert(&primary, 1);
    let middle = replica(&scratch.join("middle"), &primary);
    wait_for(&middle, "1");
    let last = replica(&scratch.join("last"), &middle);
    wait_for(&last, "1");
    middle.promote().expect("promote");
    insert(&middle, 2);
    wait_for(&last, "1,2");
    assert_eq!(identify(&last), identify(&middle));
    assert_eq!(identify(&last).unwrap().1, 2);
    // What the old primary does no longer matters.
    insert(&primary, 9);
    expect_no_stream(&last, "1,2");
}

#[test]
fn a_new_standby_of_a_late_timeline_is_promoted_past_it() {
    let scratch = Scratch::new("late");
    let first = primary();
    insert(&first, 1);
    for _ in 0..3 {
        first.engine().set_standby(true).expect("standby");
        first.promote().expect("promote");
    }
    insert(&first, 2);
    let (system_id, timeline) = identify(&first).unwrap();
    assert_eq!(timeline, 4);

    let archive = scratch.join("archive");
    let dir = scratch.join("standby");
    let standby = Server::open_builder(&dir)
        .replica_of(first.url("postgres"))
        .archive_dir(&archive)
        .build()
        .expect("standby");
    wait_for(&standby, "1,2");
    standby.promote().expect("promote");
    insert(&standby, 3);
    standby.engine().checkpoint().expect("checkpoint");
    assert_eq!(identify(&standby), Ok((system_id.clone(), 5)));
    let archived = entries(&archive);
    assert!(archived.len() >= 2, "{archived:?}");
    assert!(archived.iter().all(|n| n.starts_with("00000005")), "{archived:?}");
    drop(standby);
    let server = Server::open(&dir).expect("server");
    assert_eq!((values(&server).as_str(), identify(&server)), ("1,2,3", Ok((system_id, 5))));
}

#[test]
fn two_promoted_standbys_of_one_primary_do_not_share_an_archived_timeline() {
    let scratch = Scratch::new("siblings");
    let primary = primary();
    insert(&primary, 1);
    let [a, b] = ["a", "b"].map(|name| {
        let standby = Server::open_builder(scratch.join(name))
            .replica_of(primary.url("postgres"))
            .archive_dir(scratch.join("archive"))
            .build()
            .expect("standby");
        wait_for(&standby, "1");
        standby
    });
    a.promote().expect("promote");
    match b.promote() {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}"),
        other => panic!("{other:?}"),
    }
    // It stays a working standby.
    insert(&primary, 2);
    wait_for(&b, "1,2");
}

#[test]
fn start_replication_names_the_timeline() {
    let scratch = Scratch::new("mock");
    let listener = UnixListener::bind(scratch.join(".s.PGSQL.5432")).expect("bind");
    let url = format!("postgres://postgres@localhost:5432/postgres?host={}", scratch.0.display());
    let standby = Server::in_memory_builder().replica_of(url).build().expect("standby");
    let (stream, _) = listener.accept().expect("accept");
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    let mut peer = Raw(stream);
    let ready = frame(b'Z', b"I");

    let mut head = [0u8; 4];
    io::Read::read_exact(&mut peer.0, &mut head).expect("startup");
    let mut rest = vec![0u8; u32::from_be_bytes(head) as usize - 4];
    io::Read::read_exact(&mut peer.0, &mut rest).expect("startup");
    peer.send(&[frame(b'R', &[0; 4]), ready.clone()].concat());

    let mut expect = |command: &str| {
        let (tag, body) = peer.read().expect("command");
        assert_eq!((tag, String::from_utf8_lossy(&body)), (b'Q', format!("{command}\0").into()));
        let row = |cells: &[&str]| {
            let mut body = (cells.len() as u16).to_be_bytes().to_vec();
            for cell in cells {
                body.extend_from_slice(&(cell.len() as u32).to_be_bytes());
                body.extend_from_slice(cell.as_bytes());
            }
            [frame(b'D', &body), ready.clone()].concat()
        };
        match command.split(' ').next().unwrap() {
            "IDENTIFY_SYSTEM" => peer.send(&row(&["4711", "7", "0/0"])),
            "TIMELINE_HISTORY" => peer.send(&row(&["00000007.history", "1\t0/0\tx\n"])),
            _ => {}
        }
    };
    expect("IDENTIFY_SYSTEM");
    expect("TIMELINE_HISTORY 7");
    expect("START_REPLICATION 0/0 TIMELINE 7");
    drop(peer);
    drop(standby);
}

#[test]
fn serve_opens_a_standby_directory_only_as_one_or_to_promote_it() {
    let scratch = Scratch::new("serve");
    let dir = scratch.join("standby");
    let primary = primary();
    insert(&primary, 1);
    wait_for(&replica(&dir, &primary), "1");

    let serve = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bloodgres"));
        command.arg("serve").args(args).stdout(Stdio::null()).stderr(Stdio::piped());
        command
    };
    let path = dir.to_str().unwrap();
    for (args, want) in [
        (&["--dir", path][..], "belongs to a standby"),
        (&["--dir", path, "--promote", "--replica-of", "postgres://x/y"], "cannot be used together"),
        (&["--promote"], "requires --dir"),
    ] {
        let out = serve(args).output().expect("run");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && said.contains(want), "{args:?}: {said}");
    }
    assert!(is_read_only(&Engine::open_dir(&dir).expect("engine")));

    // Promoting what is a primary already changes nothing.
    for (i, args) in [&["--promote"][..], &["--promote"], &[]].into_iter().enumerate() {
        let ready = scratch.join(&format!("ready{i}"));
        let mut child = serve(&["--dir", path, "--ready-file", ready.to_str().unwrap()])
            .args(args)
            .spawn()
            .expect("spawn");
        wait_until("the server is ready", LIMIT, || {
            assert!(child.try_wait().expect("wait").is_none(), "serve {args:?} ended");
            ready.is_file()
        });
        let _ = Command::new("kill").arg(child.id().to_string()).status();
        assert!(child.wait().expect("wait").success());
    }
    let server = Server::open(&dir).expect("server");
    assert_eq!(identify(&server).unwrap().1, 2);
    insert(&server, 2);
    assert_eq!(values(&server), "1,2");
}
