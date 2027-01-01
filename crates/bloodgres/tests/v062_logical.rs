//! v0.6.2: logical walsenders stream transactions of any size completely, without waiting for
//! acknowledgements and without losing or skipping changes (issue #22).
#![cfg(unix)]

mod common;

use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use bloodgres::{Engine, Server};
use common::{Local, Raw, error_field, frame, query, startup, wait_until};

struct Stream(Raw<UnixStream>);

impl Stream {
    fn start(server: &Server, slot: &str, lsn: &str) -> Self {
        let mut raw = Raw::unix(server);
        raw.send(&startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
            ("replication", "database"),
        ]));
        raw.read_until(b"Z");
        raw.send(&query(&format!("START_REPLICATION SLOT {slot} LOGICAL {lsn}")));
        let (tag, body) = raw.read().expect("reply");
        assert_eq!(tag, b'W', "{:?}", error_field(&body, b'M'));
        Self(raw)
    }

    /// The next change: its LSN and text.
    fn next(&mut self) -> (u64, String) {
        loop {
            let (tag, body) = self.0.read().expect("stream ended");
            assert_eq!(tag, b'd', "{:?}", error_field(&body, b'M'));
            if body[0] == b'w' {
                let lsn = u64::from_be_bytes(body[1..9].try_into().unwrap());
                return (lsn, String::from_utf8(body[25..].to_vec()).unwrap());
            }
        }
    }

    /// The changes of the next transaction, and its LSN.
    fn transaction(&mut self) -> (u64, Vec<String>) {
        let (lsn, begin) = self.next();
        assert!(begin.starts_with("BEGIN"), "{begin}");
        let mut changes = Vec::new();
        loop {
            let (at, change) = self.next();
            assert_eq!(at, lsn, "{change}");
            if change.starts_with("COMMIT") {
                return (lsn, changes);
            }
            changes.push(change);
        }
    }

    /// Report everything up to `lsn` as flushed.
    fn acknowledge(&mut self, lsn: u64) {
        let mut status = vec![b'r'];
        for _ in 0..3 {
            status.extend_from_slice(&lsn.to_be_bytes());
        }
        status.extend_from_slice(&[0; 9]);
        self.0.send(&frame(b'd', &status));
    }

    /// Nothing but keepalives comes for a while.
    fn expect_quiet(&mut self) {
        let end = Instant::now() + Duration::from_millis(300);
        self.0.0.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        while Instant::now() < end {
            let mut head = [0u8; 1];
            use std::io::Read;
            if self.0.0.read(&mut head).is_ok() {
                panic!("unexpected frame {head:?}");
            }
        }
        self.0.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    }
}

fn setup(slot: &str) -> (Server, Local) {
    let server = Server::from_engine(Engine::in_memory().expect("engine")).expect("server");
    let mut db = Local::open(server.engine());
    db.sql("CREATE TABLE t (id int PRIMARY KEY, v text)");
    db.sql(&format!(
        "SELECT * FROM pg_create_logical_replication_slot('{slot}', 'test_decoding')"
    ));
    (server, db)
}

fn pending(db: &mut Local, slot: &str) -> usize {
    db.one(&format!(
        "SELECT count(*) FROM pg_logical_slot_peek_changes('{slot}', NULL, NULL)"
    ))
    .parse()
    .unwrap()
}

fn assert_ids(changes: &[String], ids: std::ops::RangeInclusive<usize>) {
    assert_eq!(changes.len(), ids.clone().count());
    for (change, id) in changes.iter().zip(ids) {
        assert!(change.contains(&format!("id[integer]:{id} ")), "want {id}: {change}");
    }
}

#[test]
fn a_large_transaction_arrives_whole_before_any_acknowledgement() {
    let (server, mut db) = setup("big");
    db.sql("INSERT INTO t SELECT g, 'row' || g FROM generate_series(1, 6000) g");
    db.sql("INSERT INTO t VALUES (6001, 'next')");

    // Like a consumer that only acknowledges what it has committed.
    let mut s = Stream::start(&server, "big", "0/0");
    assert_ids(&s.transaction().1, 1..=6000);
    assert_ids(&s.transaction().1, 6001..=6001);
    drop(s);
    assert_eq!(pending(&mut db, "big"), 6005, "nothing was acknowledged");

    // All of it comes again. An acknowledgement in the middle of a transaction loses nothing.
    let mut s = Stream::start(&server, "big", "0/0");
    let (lsn, begin) = s.next();
    assert!(begin.starts_with("BEGIN"));
    s.acknowledge(lsn);
    let rows: Vec<String> = (0..6000).map(|_| s.next().1).collect();
    assert_ids(&rows, 1..=6000);
    assert!(s.next().1.starts_with("COMMIT"));
    assert_ids(&s.transaction().1, 6001..=6001);
    wait_until("the slot to advance", Duration::from_secs(10), || {
        pending(&mut db, "big") == 3
    });

    // The stream goes on, also for the next large one.
    db.sql("INSERT INTO t SELECT g, 'more' FROM generate_series(6002, 12001) g");
    let (lsn, changes) = s.transaction();
    assert_ids(&changes, 6002..=12001);
    s.acknowledge(lsn);
    wait_until("the slot to advance", Duration::from_secs(10), || {
        pending(&mut db, "big") == 0
    });
    s.expect_quiet();
}

#[test]
fn an_acknowledgement_ahead_of_the_stream_does_not_drop_what_follows() {
    let (server, mut db) = setup("ahead");
    let mut s = Stream::start(&server, "ahead", "0/0");
    s.acknowledge(u64::MAX / 2);
    db.sql("INSERT INTO t VALUES (1, 'a')");
    assert_ids(&s.transaction().1, 1..=1);
    drop(s);
    assert_eq!(pending(&mut db, "ahead"), 3);
}

#[test]
fn a_start_lsn_skips_any_number_of_changes() {
    let (server, mut db) = setup("skip");
    db.sql("INSERT INTO t SELECT g, 'skipped' FROM generate_series(1, 4500) g");
    let lsn = db.one("SELECT pg_current_wal_lsn()");
    let (hi, lo) = lsn.split_once('/').unwrap();
    let after = format!("{hi}/{:X}", u32::from_str_radix(lo, 16).unwrap() + 1);
    db.sql("INSERT INTO t VALUES (9999, 'wanted')");

    let mut s = Stream::start(&server, "skip", &after);
    let (lsn, changes) = s.transaction();
    assert_ids(&changes, 9999..=9999);
    db.sql("INSERT INTO t VALUES (10000, 'later')");
    assert_ids(&s.transaction().1, 10000..=10000);
    // Acknowledging the first also lets go of what was skipped.
    s.acknowledge(lsn);
    wait_until("the slot to advance", Duration::from_secs(10), || {
        pending(&mut db, "skip") == 3
    });
}

#[test]
fn many_unacknowledged_transactions_arrive_once_and_in_order() {
    let (server, mut db) = setup("many");
    let mut s = Stream::start(&server, "many", "0/0");
    // 6000 rows in the slot, more than were ever allowed in flight.
    for id in 1..=2000 {
        db.sql(&format!("INSERT INTO t VALUES ({id}, 'x')"));
    }
    for id in 1..=2000 {
        assert_ids(&s.transaction().1, id..=id);
    }
    s.expect_quiet();
    assert_eq!(pending(&mut db, "many"), 6000);
}

#[test]
fn changes_consumed_by_somebody_else_do_not_make_the_stream_skip_later_ones() {
    let (server, mut db) = setup("shared");
    let mut s = Stream::start(&server, "shared", "0/0");
    for id in 1..=2 {
        db.sql(&format!("INSERT INTO t VALUES ({id}, 'x')"));
        assert_ids(&s.transaction().1, id..=id);
    }
    db.sql("SELECT count(*) FROM pg_logical_slot_get_changes('shared', NULL, NULL)");
    for id in 3..=5 {
        db.sql(&format!("INSERT INTO t VALUES ({id}, 'x')"));
    }
    for id in 3..=5 {
        assert_ids(&s.transaction().1, id..=id);
    }
}
