//! v0.6.2 regressions for issue #22: what a restore leaves behind, which locks it respects, and who may
//! write to a WAL archive.

mod common;

use std::fs;
use std::io;
use std::path::Path;

use bloodgres::{Engine, Error, PitrTarget, Server};
use common::*;

fn io_kind<T>(result: bloodgres::Result<T>) -> io::ErrorKind {
    match result {
        Err(Error::Io(e)) => e.kind(),
        Err(e) => panic!("unexpected error {e}"),
        Ok(_) => panic!("must fail"),
    }
}

fn image_with(value: i32) -> Vec<u8> {
    let engine = Engine::in_memory().expect("engine");
    Local::open(&engine).sql(&format!("CREATE TABLE t (v int); INSERT INTO t VALUES ({value})"));
    engine.dump_image().expect("image")
}

fn values(engine: &Engine) -> String {
    Local::open(engine).one("SELECT string_agg(v::text, ',' ORDER BY v) FROM t")
}

/// Bytes of the files in `dir` that contain `needle`.
fn files_containing(dir: &Path, needle: &[u8]) -> Vec<String> {
    entries(dir)
        .into_iter()
        .filter(|name| dir.join(name).is_file())
        .filter(|name| {
            let bytes = fs::read(dir.join(name)).expect("read");
            bytes.windows(needle.len()).any(|w| w == needle)
        })
        .collect()
}

#[test]
fn a_forced_restore_leaves_nothing_of_the_old_database() {
    let scratch = Scratch::new("force");
    let dir = scratch.join("db");
    const SECRET: &str = "OLD_SECRET_MARKER";
    {
        let server = Server::open(&dir).expect("server");
        let mut sql = Local::open(server.engine());
        let hex: String = SECRET.bytes().map(|b| format!("{b:02x}")).collect();
        // Out-of-line values go to toast.bg; each row starts with the marker, uncompressed.
        sql.sql(&format!(
            "CREATE TABLE old (v bytea);
             INSERT INTO old SELECT decode('{hex}' || string_agg(md5(g::text), ''), 'hex')
                 FROM generate_series(1, 4000) g"
        ));
        server.checkpoint().expect("checkpoint");
        sql.sql("CREATE TABLE in_wal_only (v int)");
    }
    assert!(dir.join("toast.bg").is_file(), "{:?}", entries(&dir));
    assert!(!files_containing(&dir, SECRET.as_bytes()).is_empty());
    let old_id = fs::read(dir.join("cluster.id")).expect("cluster.id");
    for stale in ["pages.bg", "pages.bg.tmp", "toast.bg.tmp", "endpoint.meta", "wal.bg.tmp"] {
        fs::write(dir.join(stale), SECRET).expect("stale file");
    }

    Engine::restore_image_to_dir_force(&image_with(7), &dir).expect("restore");
    assert_eq!(files_containing(&dir, SECRET.as_bytes()), Vec::<String>::new());
    assert_eq!(entries(&dir), ["db.bg", "owner.lock"]);

    let server = Server::open(&dir).expect("reopen");
    assert_eq!(values(server.engine()), "7");
    assert_eq!(
        Local::open(server.engine()).one("SELECT count(*) FROM pg_class WHERE relname = 'old'"),
        "0"
    );
    // Another database is another cluster.
    assert_ne!(fs::read(dir.join("cluster.id")).expect("cluster.id"), old_id);
}

#[test]
fn a_refused_restore_changes_nothing() {
    let scratch = Scratch::new("refused");
    let image = image_with(1);
    let unrelated = scratch.join("unrelated");
    fs::create_dir(&unrelated).expect("mkdir");
    fs::write(unrelated.join("notes.txt"), "mine").expect("write");
    let archive = scratch.join("archive");
    fs::create_dir(&archive).expect("mkdir");

    assert_eq!(
        io_kind(Engine::restore_image_to_dir(&image, &unrelated)),
        io::ErrorKind::AlreadyExists
    );
    let pitr = |dir: &Path, target| Engine::restore_pitr_to_dir(&image, &archive, dir, target, true);
    assert_eq!(io_kind(pitr(&unrelated, PitrTarget::Latest)), io::ErrorKind::AlreadyExists);
    assert_eq!(entries(&unrelated), ["notes.txt"]);

    // An unreachable target is found out after the directory was looked at.
    let empty = scratch.join("empty");
    fs::create_dir(&empty).expect("mkdir");
    for dir in [&empty, &scratch.join("not/yet/there")] {
        assert!(pitr(dir, PitrTarget::Xid(1_000_000)).is_err());
    }
    assert!(entries(&empty).is_empty());
    assert_eq!(entries(&scratch.0), ["archive", "empty", "unrelated"]);
}

#[test]
fn point_in_time_recovery_takes_the_owner_lock() {
    let scratch = Scratch::new("pitr-lock");
    let image = image_with(3);
    let archive = scratch.join("archive");
    fs::create_dir(&archive).expect("mkdir");
    let restore =
        |dir: &Path| Engine::restore_pitr_to_dir(&image, &archive, dir, PitrTarget::Latest, true);

    let dir = scratch.join("db");
    fs::create_dir(&dir).expect("mkdir");
    let lock = fs::File::create(dir.join("owner.lock")).expect("lock file");
    lock.try_lock().expect("lock");
    assert_eq!(io_kind(restore(&dir)), io::ErrorKind::WouldBlock);
    assert_eq!(entries(&dir), ["owner.lock"]);
    drop(lock);

    // A free lock file does not make a directory non-empty.
    restore(&dir).expect("restore");
    assert_eq!(values(&Engine::open_dir(&dir).expect("open")), "3");
    assert!(entries(&dir).iter().all(|name| !name.starts_with('.')), "{:?}", entries(&dir));
    assert_eq!(io_kind(restore(&dir)), io::ErrorKind::AlreadyExists);

    let nested = scratch.join("a/b/db");
    restore(&nested).expect("restore");
    assert_eq!(values(&Engine::open_dir(&nested).expect("open")), "3");
    assert_eq!(entries(&scratch.0), ["a", "archive", "db"]);
}

fn archive_row(engine: &Engine, value: i32) {
    Local::open(engine).sql(&format!("INSERT INTO t VALUES ({value})"));
    engine.checkpoint().expect("checkpoint");
}

fn segments(archive: &Path) -> Vec<(String, Vec<u8>)> {
    entries(archive)
        .into_iter()
        .filter(|name| name.ends_with(".bgwal"))
        .map(|name| {
            let bytes = fs::read(archive.join(&name)).expect("segment");
            (name, bytes)
        })
        .collect()
}

/// Two databases restored from the same backup both continue on timeline 2. In one archive, the
/// second used to overwrite the WAL of the first.
#[test]
fn two_restores_of_one_backup_cannot_overwrite_each_others_archive() {
    let scratch = Scratch::new("collision");
    let archive = scratch.join("archive");
    let primary = Engine::open_dir(scratch.join("primary")).expect("primary");
    primary.set_archive_dir(Some(&archive)).expect("archive");
    Local::open(&primary).sql("CREATE TABLE t (v int)");
    primary.checkpoint().expect("checkpoint");
    let backup = primary.dump_image().expect("backup");

    let restore = |name: &str| {
        let dir = scratch.join(name);
        Engine::restore_pitr_to_dir(&backup, &archive, &dir, PitrTarget::Latest, true)
            .expect("restore");
        Engine::open_dir(&dir).expect("open")
    };
    // Restored before either has archived anything: both are on timeline 2.
    let (a, b) = (restore("a"), restore("b"));
    a.set_archive_dir(Some(&archive)).expect("the first takes the timeline");
    assert_eq!(io_kind(b.set_archive_dir(Some(&archive))), io::ErrorKind::AlreadyExists);
    archive_row(&a, 10);
    let a_backup = a.dump_image().expect("backup of a");
    archive_row(&a, 11);
    let before = segments(&archive);
    archive_row(&b, 20);
    assert_eq!(segments(&archive), before, "b must not archive there");

    // Restored after: a timeline of its own, without being told.
    let c = restore("c");
    c.set_archive_dir(Some(&archive)).expect("timeline 3 is free");
    archive_row(&c, 30);
    let after = segments(&archive);
    assert_eq!(after[..before.len()], before[..]);
    assert!(after.len() > before.len());
    assert!(after[before.len()..].iter().all(|(name, _)| name.starts_with("00000003-")));

    // And a's history is intact.
    let dir = scratch.join("a-again");
    Engine::restore_pitr_to_dir(&a_backup, &archive, &dir, PitrTarget::Latest, true).expect("PITR");
    assert_eq!(values(&Engine::open_dir(&dir).expect("open")), "10,11");
}

#[test]
fn an_older_copy_of_a_database_cannot_archive_over_the_newer_one() {
    let scratch = Scratch::new("copy");
    let archive = scratch.join("archive");
    let (dir, copy) = (scratch.join("db"), scratch.join("copy"));
    {
        let engine = Engine::open_dir(&dir).expect("engine");
        engine.set_archive_dir(Some(&archive)).expect("archive");
        Local::open(&engine).sql("CREATE TABLE t (v int)");
    }
    // With the same cluster.id.
    fs::create_dir(&copy).expect("mkdir");
    for name in entries(&dir) {
        fs::copy(dir.join(&name), copy.join(&name)).expect("copy");
    }
    let snapshot = {
        let engine = Engine::open_dir(&dir).expect("engine");
        engine.set_archive_dir(Some(&archive)).expect("the owner may come back");
        let snapshot = engine.dump_image().expect("image");
        archive_row(&engine, 1);
        snapshot
    };
    let copy = Engine::open_dir(&copy).expect("copy");
    assert_eq!(io_kind(copy.set_archive_dir(Some(&archive))), io::ErrorKind::AlreadyExists);

    // Nor a plain restore of a snapshot, which stays on the same timeline.
    let restored = scratch.join("restored");
    Engine::restore_image_to_dir(&snapshot, &restored).expect("restore");
    let server = Server::open_builder(&restored).archive_dir(&archive).build();
    assert_eq!(io_kind(server), io::ErrorKind::AlreadyExists);
    // Elsewhere it may.
    let server = Server::open_builder(&restored)
        .archive_dir(scratch.join("archive2"))
        .build()
        .expect("another archive");
    archive_row(server.engine(), 2);
}

#[test]
fn a_promoted_standby_does_not_take_a_timeline_in_use() {
    let scratch = Scratch::new("promote-claim");
    let archive = scratch.join("archive");
    let image = image_with(1);
    let standby = |name: &str| {
        let dir = scratch.join(name);
        Engine::restore_image_to_dir(&image, &dir).expect("restore");
        let engine = Engine::open_dir(&dir).expect("engine");
        engine.set_standby(true).expect("standby");
        // A standby claims nothing: timeline 1 is the primary's.
        engine.set_archive_dir(Some(&archive)).expect("archive");
        engine
    };
    let (a, b) = (standby("a"), standby("b"));
    a.promote().expect("promote");
    archive_row(&a, 2);
    let before = segments(&archive);
    assert_eq!(io_kind(b.promote()), io::ErrorKind::AlreadyExists);
    assert!(Local::open(&b).try_sql("INSERT INTO t VALUES (3)").unwrap_err().starts_with("25006"));
    assert_eq!(segments(&archive), before);
    // Without that archive nothing stands in the way.
    b.set_archive_dir(None).expect("no archive");
    b.promote().expect("promote");
    archive_row(&b, 3);
    assert_eq!(segments(&archive), before);
}
