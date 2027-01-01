//! Phase 13D comprehensive integration tests:
//! 1. Continuous WAL archiving & Point-in-Time Recovery (Latest, XID incl/excl, Timestamp incl/excl, TOAST)
//! 2. Live streaming physical replica over TCP (Cleartext + SCRAM-SHA-256) & Unix socket, read-only 25006, promote()
//! 3. PostgreSQL Streaming Replication Wire Protocol (`IDENTIFY_SYSTEM`, `TIMELINE_HISTORY`,
//!    `CREATE/DROP_REPLICATION_SLOT`, `START_REPLICATION` physical & logical, `'k'`/`'r'`, auth & privilege gate)
//! 4. Logical CDC (`test_decoding` + `pgoutput`), `pg_replication_slots`, `pg_stat_replication` over `tokio-postgres`
//! 5. End-to-end `bloodgres` CLI tests (`serve --archive-dir`, `serve --replica-of`, `serve --auth=scram-sha-256`
//!    per-role login, `restore --wal-archive --pitr-xid --pitr-time --exclusive`, `--force` failure safety)

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bloodgres::{AuthMode, Engine, PitrTarget, Server, ServerConfig};
use tokio_postgres::NoTls;

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let id = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "bloodgres-p13d-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn connect(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .unwrap_or_else(|e| panic!("failed to connect to {url}: {e}"));
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

fn unix_micros_now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_micros(),
    )
    .expect("unix micros fit i64")
}

fn format_rfc3339_utc(unix_micros: i64) -> String {
    let total_secs = unix_micros.div_euclid(1_000_000);
    let micros = unix_micros.rem_euclid(1_000_000);
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;

    // Civil from days since 1970-01-01 (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{micros:06}Z")
}

fn parse_env_file(path: &Path) -> HashMap<String, String> {
    let text = fs::read_to_string(path).expect("read ready file");
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

async fn wait_for_ready_file(child: &mut Child, ready_file: &Path) -> HashMap<String, String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready_file.is_file() {
        if let Some(status) = child.try_wait().expect("try_wait") {
            let mut stderr = String::new();
            if let Some(mut s) = child.stderr.take() {
                let _ = s.read_to_string(&mut stderr);
            }
            panic!("bloodgres serve exited early ({status}): {stderr}");
        }
        assert!(Instant::now() < deadline, "timed out waiting for ready file");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    parse_env_file(ready_file)
}

#[cfg(unix)]
fn stop_process_sigterm(child: &mut Child) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let pid = child.id() as i32;
    let rc = unsafe { kill(pid, 15) };
    assert_eq!(rc, 0, "SIGTERM failed");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            assert!(status.success(), "server exited with failure: {status}");
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for SIGTERM exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------------------
// 1. Continuous WAL Archiving & PITR (Latest, Xid, TimestampUs, TOAST)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pitr_archive_latest_xid_time_and_toast() {
    let scratch = Scratch::new("pitr");
    let db_dir = scratch.path("pri");
    let arch_dir = scratch.path("archive");

    let big_toast = "T".repeat(6144); // > 4 KiB external TOAST payload
    let base_img: Vec<u8>;
    let xid_2: u64;
    let tx2_exact_pg_us: i64;
    let ts_after_2_us: i64;

    {
        let srv = Server::open_builder(&db_dir)
            .archive_dir(&arch_dir)
            .build()
            .expect("start primary with archive_dir");
        let c = connect(&srv.url("postgres")).await;

        let mode: String = c.query_one("SHOW archive_mode", &[]).await.unwrap().get(0);
        assert_eq!(mode, "on");

        c.batch_execute(
            "SET toast_tuple_target = 512;
             CREATE TABLE events (id INT8 PRIMARY KEY, tag TEXT NOT NULL, payload TEXT NOT NULL);
             INSERT INTO events VALUES (1, 'base', 'seed');",
        )
        .await
        .expect("base setup");
        c.batch_execute("CHECKPOINT").await.expect("base checkpoint");

        base_img = srv.engine().dump_image().expect("dump base image");

        // Tx #1: insert >4 KiB TOAST value
        c.execute(
            "INSERT INTO events VALUES (2, 'tx1_toast', $1)",
            &[&big_toast],
        )
        .await
        .expect("insert toast");
        let lsn_after_1_str: String = c
            .query_one("SELECT pg_current_wal_lsn()", &[])
            .await
            .unwrap()
            .get(0);
        let (hi, lo) = lsn_after_1_str.split_once('/').unwrap();
        let lsn_after_1 =
            (u64::from_str_radix(hi, 16).unwrap() << 32) | u64::from_str_radix(lo, 16).unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;

        // Tx #2: insert row 3 and capture its XID and exact WAL v3 commit timestamp
        let x2_i64: i64 = c
            .query_one(
                "INSERT INTO events VALUES (3, 'tx2_mid', 'mid') RETURNING xmin::text::bigint",
                &[],
            )
            .await
            .expect("insert tx2")
            .get(0);
        xid_2 = u64::try_from(x2_i64).expect("positive xid");
        let tx2_frame = srv
            .engine()
            .wal_read_since(lsn_after_1)
            .expect("read tx2 WAL frame");
        assert!(tx2_frame.len() >= 52, "WAL v3 frame must be at least 52 bytes");
        // WAL v3 header offset 40..48 stores commit_ts_pg_us (i64 LE)
        tx2_exact_pg_us = i64::from_le_bytes(tx2_frame[40..48].try_into().unwrap());
        tokio::time::sleep(Duration::from_millis(25)).await;
        ts_after_2_us = unix_micros_now();
        tokio::time::sleep(Duration::from_millis(25)).await;

        // Archive first segment explicitly via pg_switch_wal()
        let _: String = c
            .query_one("SELECT pg_switch_wal()", &[])
            .await
            .expect("pg_switch_wal")
            .get(0);

        // Tx #3: update row 1 and insert row 4
        c.batch_execute(
            "BEGIN;
             UPDATE events SET tag = 'base_updated' WHERE id = 1;
             INSERT INTO events VALUES (4, 'tx3_final', 'end');
             COMMIT;",
        )
        .await
        .expect("tx3");
        c.batch_execute("CHECKPOINT").await.expect("final checkpoint");
    }

    // 1. PITR Latest -> all rows + 6 KiB TOAST readable verbatim
    let out_latest = scratch.path("pitr_latest");
    let lsn_latest =
        Engine::restore_pitr_to_dir(&base_img, &arch_dir, &out_latest, PitrTarget::Latest, true)
            .expect("restore PITR latest");
    assert!(lsn_latest > 0);
    {
        let srv = Server::open(&out_latest).expect("open pitr_latest");
        let c = connect(&srv.url("postgres")).await;
        let rows = c
            .query("SELECT id, tag, payload FROM events ORDER BY id", &[])
            .await
            .expect("select latest");
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].get::<_, String>(1), "base_updated");
        assert_eq!(rows[1].get::<_, String>(1), "tx1_toast");
        assert_eq!(rows[1].get::<_, String>(2), big_toast);
        assert_eq!(rows[2].get::<_, String>(1), "tx2_mid");
        assert_eq!(rows[3].get::<_, String>(1), "tx3_final");
    }

    // 2. PITR Xid inclusive -> includes tx2_mid, excludes tx3_final
    let out_xinc = scratch.path("pitr_xinc");
    Engine::restore_pitr_to_dir(
        &base_img,
        &arch_dir,
        &out_xinc,
        PitrTarget::Xid(xid_2),
        true,
    )
    .expect("restore PITR xid inclusive");
    {
        let srv = Server::open(&out_xinc).expect("open pitr_xinc");
        let c = connect(&srv.url("postgres")).await;
        let ids: Vec<i64> = c
            .query("SELECT id FROM events ORDER BY id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
        let tag1: String = c
            .query_one("SELECT tag FROM events WHERE id = 1", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(tag1, "base");
    }

    // 3. PITR Xid exclusive -> excludes tx2_mid, preserves tx1_toast verbatim
    let out_xexc = scratch.path("pitr_xexc");
    Engine::restore_pitr_to_dir(
        &base_img,
        &arch_dir,
        &out_xexc,
        PitrTarget::Xid(xid_2),
        false,
    )
    .expect("restore PITR xid exclusive");
    {
        let srv = Server::open(&out_xexc).expect("open pitr_xexc");
        let c = connect(&srv.url("postgres")).await;
        let rows = c
            .query("SELECT id, payload FROM events ORDER BY id", &[])
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get::<_, i64>(0), 1);
        assert_eq!(rows[1].get::<_, i64>(0), 2);
        assert_eq!(rows[1].get::<_, String>(1), big_toast);
    }

    // 4. PITR TimestampUs: exact commit timestamp boundary (inclusive vs exclusive) + wall-clock
    //    PitrTarget::from_unix_micros
    let out_tinc = scratch.path("pitr_tinc");
    Engine::restore_pitr_to_dir(
        &base_img,
        &arch_dir,
        &out_tinc,
        PitrTarget::TimestampUs(tx2_exact_pg_us),
        true,
    )
    .expect("restore PITR exact time inclusive");
    {
        let srv = Server::open(&out_tinc).expect("open pitr_tinc");
        let c = connect(&srv.url("postgres")).await;
        let ids: Vec<i64> = c
            .query("SELECT id FROM events ORDER BY id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(ids, vec![1, 2, 3], "inclusive exact tx2 timestamp must include tx2");
    }

    let out_texc = scratch.path("pitr_texc");
    Engine::restore_pitr_to_dir(
        &base_img,
        &arch_dir,
        &out_texc,
        PitrTarget::TimestampUs(tx2_exact_pg_us),
        false,
    )
    .expect("restore PITR exact time exclusive");
    {
        let srv = Server::open(&out_texc).expect("open pitr_texc");
        let c = connect(&srv.url("postgres")).await;
        let ids: Vec<i64> = c
            .query("SELECT id FROM events ORDER BY id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(ids, vec![1, 2], "exclusive exact tx2 timestamp must exclude tx2");
    }

    let target_wall = PitrTarget::from_unix_micros(ts_after_2_us).expect("pg micros");
    let out_twall = scratch.path("pitr_twall");
    Engine::restore_pitr_to_dir(&base_img, &arch_dir, &out_twall, target_wall, true)
        .expect("restore PITR wall clock");
    {
        let srv = Server::open(&out_twall).expect("open pitr_twall");
        let c = connect(&srv.url("postgres")).await;
        let ids: Vec<i64> = c
            .query("SELECT id FROM events ORDER BY id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    // 5. Symlink rejection on target_dir & archive_dir
    #[cfg(unix)]
    {
        let real_dir = scratch.path("real_dir");
        fs::create_dir_all(&real_dir).unwrap();
        let sym = scratch.path("sym_dir");
        std::os::unix::fs::symlink(&real_dir, &sym).unwrap();
        assert!(
            Engine::restore_pitr_to_dir(&base_img, &arch_dir, &sym, PitrTarget::Latest, true)
                .is_err(),
            "symlinked target_dir must be rejected"
        );
        assert!(
            Engine::restore_pitr_to_dir(
                &base_img,
                &sym,
                &scratch.path("out_sym_arch"),
                PitrTarget::Latest,
                true
            )
            .is_err(),
            "symlinked archive_dir must be rejected"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Live Streaming Physical Standby (TCP SCRAM + Unix Socket), 25006, Promote
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streaming_replica_live_failover_and_readonly() {
    let scratch = Scratch::new("stream-replica");
    let pri_dir = scratch.path("pri");
    let arch_dir = scratch.path("arch");
    let stby_tcp_dir = scratch.path("stby_tcp");
    #[cfg(unix)]
    let stby_uds_dir = scratch.path("stby_uds");

    // Primary with SCRAM-SHA-256 over TCP AND WAL archiving
    let primary = Server::open_builder(&pri_dir)
        .archive_dir(&arch_dir)
        .auth_mode(AuthMode::ScramSha256)
        .role_auth(true)
        .build()
        .expect("start primary");

    let pri_client = connect(&primary.tcp_url("postgres")).await;
    pri_client
        .batch_execute(
            "SET toast_tuple_target = 512;
             CREATE TABLE accounts (id INT8 PRIMARY KEY, owner TEXT NOT NULL, bio TEXT NOT NULL);
             INSERT INTO accounts VALUES (1, 'genesis', 'initial');",
        )
        .await
        .expect("seed primary");
    pri_client
        .batch_execute("CHECKPOINT")
        .await
        .expect("seed checkpoint");

    // Take base backup image to seed both standbys
    let base_img = primary.engine().dump_image().expect("dump base image");
    Engine::restore_image_to_dir(&base_img, &stby_tcp_dir).expect("seed tcp standby dir");
    #[cfg(unix)]
    Engine::restore_image_to_dir(&base_img, &stby_uds_dir).expect("seed uds standby dir");

    // Start TCP standby using ServerConfig::with_replica_of (authenticates via SCRAM-SHA-256!)
    let stby_tcp_cfg = ServerConfig::new().with_replica_of(primary.tcp_url("postgres"));
    let stby_tcp = Server::open_builder(&stby_tcp_dir)
        .config(stby_tcp_cfg)
        .build()
        .expect("start tcp standby");
    assert!(stby_tcp.is_standby());

    // Start Unix-socket standby (authenticates via peer trust!)
    #[cfg(unix)]
    let stby_uds = Server::open_builder(&stby_uds_dir)
        .replica_of(primary.url("postgres"))
        .build()
        .expect("start uds standby");
    #[cfg(unix)]
    assert!(stby_uds.is_standby());

    let tcp_client = connect(&stby_tcp.url("postgres")).await;
    let in_rec: bool = tcp_client
        .query_one("SELECT pg_is_in_recovery()", &[])
        .await
        .unwrap()
        .get(0);
    assert!(in_rec);

    // Standby rejects DML and DDL with SQLSTATE 25006
    let ins_err = tcp_client
        .execute("INSERT INTO accounts VALUES (99, 'bad', 'no')", &[])
        .await
        .expect_err("standby must reject INSERT");
    assert_eq!(ins_err.code().map(|c| c.code()), Some("25006"));
    let ddl_err = tcp_client
        .batch_execute("CREATE TABLE nope (id INT PRIMARY KEY)")
        .await
        .expect_err("standby must reject DDL");
    assert_eq!(ddl_err.code().map(|c| c.code()), Some("25006"));

    // Write DDL + DML + >4 KiB TOAST on Primary
    let big_bio = "B".repeat(5200);
    pri_client
        .batch_execute(
            "CREATE TABLE audit_log (id INT8 PRIMARY KEY, note TEXT NOT NULL);
             INSERT INTO audit_log VALUES (10, 'ddl_replicated');",
        )
        .await
        .expect("ddl on primary");
    pri_client
        .execute(
            "INSERT INTO accounts VALUES (2, 'alice', $1)",
            &[&big_bio],
        )
        .await
        .expect("insert toast on primary");
    pri_client
        .execute("UPDATE accounts SET owner = 'genesis_v2' WHERE id = 1", &[])
        .await
        .expect("update on primary");

    // Wait for TCP standby to reflect all live writes including TOAST + DDL
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(rows) = tcp_client
            .query("SELECT id, owner, bio FROM accounts ORDER BY id", &[])
            .await
            && rows.len() == 2
            && rows[0].get::<_, String>(1) == "genesis_v2"
            && rows[1].get::<_, String>(2) == big_bio
        {
            break;
        }
        assert!(Instant::now() < deadline, "TCP standby did not catch up in time");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let audit_note: String = tcp_client
        .query_one("SELECT note FROM audit_log WHERE id = 10", &[])
        .await
        .expect("ddl replicated on tcp standby")
        .get(0);
    assert_eq!(audit_note, "ddl_replicated");

    // Verify Unix-socket standby also reflects live writes
    #[cfg(unix)]
    {
        let uds_client = connect(&stby_uds.url("postgres")).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(rows) = uds_client
                .query("SELECT id, owner, bio FROM accounts ORDER BY id", &[])
                .await
                && rows.len() == 2
                && rows[0].get::<_, String>(1) == "genesis_v2"
                && rows[1].get::<_, String>(2) == big_bio
            {
                break;
            }
            assert!(Instant::now() < deadline, "UDS standby did not catch up in time");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(uds_client);
        drop(stby_uds);
    }

    // Verify primary reports streaming replica in pg_stat_replication
    let stat_rows = pri_client
        .query("SELECT state, sync_state FROM pg_stat_replication", &[])
        .await
        .expect("query pg_stat_replication");
    assert!(!stat_rows.is_empty());
    assert_eq!(stat_rows[0].get::<_, String>(0), "streaming");

    // Promote TCP standby -> accepts writes cleanly!
    stby_tcp.promote().expect("promote standby");
    assert!(!stby_tcp.is_standby());
    let in_rec_after: bool = tcp_client
        .query_one("SELECT pg_is_in_recovery()", &[])
        .await
        .unwrap()
        .get(0);
    assert!(!in_rec_after);

    tcp_client
        .execute(
            "INSERT INTO accounts VALUES (3, 'promoted_writer', 'ok')",
            &[],
        )
        .await
        .expect("promoted standby must accept writes");
    let cnt: i64 = tcp_client
        .query_one("SELECT count(*) FROM accounts", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(cnt, 3);
}

// ---------------------------------------------------------------------------
// 3. Raw Wire Replication Protocol & Auth / Privilege Gate
// ---------------------------------------------------------------------------

fn build_startup(params: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608u32.to_be_bytes());
    for (k, v) in params {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    frame
}

fn pg_frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(tag);
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn query_frame(sql: &str) -> Vec<u8> {
    let mut b = Vec::with_capacity(sql.len() + 1);
    b.extend_from_slice(sql.as_bytes());
    b.push(0);
    pg_frame(b'Q', &b)
}

fn read_frame(stream: &mut impl Read) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).expect("read pg frame hdr");
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    stream.read_exact(&mut body).expect("read pg frame body");
    (hdr[0], body)
}

fn extract_err_sqlstate(body: &[u8]) -> Option<String> {
    let mut i = 0usize;
    while i < body.len() && body[i] != 0 {
        let tag = body[i];
        i += 1;
        let end = body[i..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| i + p)
            .unwrap_or(body.len());
        if tag == b'C' {
            return Some(String::from_utf8_lossy(&body[i..end]).into_owned());
        }
        i = (end + 1).min(body.len());
    }
    None
}

fn decode_row_cells(body: &[u8]) -> Vec<Option<String>> {
    let ncols = u16::from_be_bytes([body[0], body[1]]) as usize;
    let mut at = 2usize;
    let mut out = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let len = i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
        at += 4;
        if len < 0 {
            out.push(None);
        } else {
            let n = len as usize;
            out.push(Some(
                String::from_utf8(body[at..at + n].to_vec()).expect("utf8 cell"),
            ));
            at += n;
        }
    }
    out
}

fn scram_auth_tcp(stream: &mut TcpStream, password: &str) -> Result<(), String> {
    let (tag, body) = read_frame(stream);
    assert_eq!(tag, b'R');
    assert_eq!(&body[..4], &10u32.to_be_bytes(), "expected AuthenticationSASL");

    let client_nonce = "p13dClientNonce123456";
    let bare = format!("n=,r={client_nonce}");
    let client_first = format!("n,,{bare}");
    let mut init = Vec::new();
    init.extend_from_slice(b"SCRAM-SHA-256\0");
    init.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
    init.extend_from_slice(client_first.as_bytes());
    stream.write_all(&pg_frame(b'p', &init)).unwrap();

    let (tag, body) = read_frame(stream);
    if tag == b'E' {
        return Err(extract_err_sqlstate(&body).unwrap_or_default());
    }
    assert_eq!(tag, b'R');
    assert_eq!(&body[..4], &11u32.to_be_bytes());
    let server_first = std::str::from_utf8(&body[4..]).unwrap().to_owned();
    let mut r_val = "";
    let mut s_val = "";
    let mut i_val = 0u32;
    for part in server_first.split(',') {
        if let Some(v) = part.strip_prefix("r=") {
            r_val = v;
        } else if let Some(v) = part.strip_prefix("s=") {
            s_val = v;
        } else if let Some(v) = part.strip_prefix("i=") {
            i_val = v.parse().unwrap();
        }
    }
    let salt = bloodgres::auth::base64_decode(s_val).unwrap();
    let salted = bloodgres::auth::pbkdf2_hmac_sha256(password.as_bytes(), &salt, i_val);
    let client_key = bloodgres::auth::hmac_sha256(&salted, b"Client Key");
    let stored_key = bloodgres::auth::sha256(&client_key);
    let without_proof = format!("c=biws,r={r_val}");
    let auth_msg = format!("{bare},{server_first},{without_proof}");
    let client_sig = bloodgres::auth::hmac_sha256(&stored_key, auth_msg.as_bytes());
    let mut proof = [0u8; 32];
    for idx in 0..32 {
        proof[idx] = client_key[idx] ^ client_sig[idx];
    }
    let client_final = format!("{without_proof},p={}", bloodgres::auth::base64_encode(&proof));
    stream
        .write_all(&pg_frame(b'p', client_final.as_bytes()))
        .unwrap();

    loop {
        let (tag, body) = read_frame(stream);
        match tag {
            b'E' => return Err(extract_err_sqlstate(&body).unwrap_or_default()),
            b'Z' => return Ok(()),
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wire_replication_protocol_and_auth_gate() {
    let srv = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .role_auth(true)
        .tcp_token("super-secret-token")
        .build()
        .expect("start scram server");
    let port = srv.port();

    // Create a regular non-superuser role + test table
    let sql_client = connect(&srv.tcp_url("postgres")).await;
    sql_client
        .batch_execute(
            "CREATE ROLE lowly LOGIN PASSWORD 'lowly-pass';
             CREATE TABLE wire_tbl (id INT8 PRIMARY KEY, v TEXT NOT NULL);",
        )
        .await
        .expect("setup role and table");

    // 1. Unauthenticated / wrong password over TCP -> 28P01
    {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&build_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
            ("replication", "true"),
        ]))
        .unwrap();
        let err = scram_auth_tcp(&mut s, "wrong-password").expect_err("wrong pw must fail");
        assert_eq!(err, "28P01");
    }

    // 2. Non-superuser role (`lowly`) with valid SCRAM password -> rejected with 42501!
    {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&build_startup(&[
            ("user", "lowly"),
            ("database", "postgres"),
            ("replication", "database"),
        ]))
        .unwrap();
        let err = scram_auth_tcp(&mut s, "lowly-pass").expect_err("non-repl role must fail");
        assert_eq!(err, "42501");
    }

    // 3. Non-superuser role (`lowly`) over Unix socket -> ALSO rejected with 42501!
    #[cfg(unix)]
    {
        let sock = srv.socket_dir().join(format!(".s.PGSQL.{port}"));
        let mut u = UnixStream::connect(&sock).unwrap();
        u.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        u.write_all(&build_startup(&[
            ("user", "lowly"),
            ("database", "postgres"),
            ("replication", "true"),
        ]))
        .unwrap();
        let (tag, body) = read_frame(&mut u);
        assert_eq!(tag, b'E');
        assert_eq!(extract_err_sqlstate(&body).as_deref(), Some("42501"));
    }

    // 4. Invalid `replication=bogus` value -> rejected with 22023!
    {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&build_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
            ("replication", "bogus"),
        ]))
        .unwrap();
        let err = scram_auth_tcp(&mut s, "super-secret-token").expect_err("bogus repl must fail");
        assert_eq!(err, "22023");
    }

    // 5. Physical replication (`replication=true`): IDENTIFY_SYSTEM (dbname=NULL), TIMELINE_HISTORY 1 (58P01),
    //    CREATE_REPLICATION_SLOT PHYSICAL, START_REPLICATION PHYSICAL, XLogData, 'r'->'k', CopyDone, DROP
    {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&build_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
            ("replication", "true"),
        ]))
        .unwrap();
        scram_auth_tcp(&mut s, "super-secret-token").expect("postgres auth");

        // IDENTIFY_SYSTEM
        s.write_all(&query_frame("IDENTIFY_SYSTEM")).unwrap();
        let mut ident_row = None;
        let mut cmd_tag = String::new();
        loop {
            let (tag, body) = read_frame(&mut s);
            match tag {
                b'D' => ident_row = Some(decode_row_cells(&body)),
                b'C' => cmd_tag = String::from_utf8_lossy(&body[..body.len() - 1]).into_owned(),
                b'Z' => break,
                _ => {}
            }
        }
        let cells = ident_row.expect("IDENTIFY_SYSTEM row");
        assert_eq!(cells.len(), 4);
        assert!(cells[0].as_deref().unwrap().parse::<u64>().is_ok());
        assert_eq!(cells[1].as_deref(), Some("1"));
        let start_lsn = cells[2].clone().unwrap();
        assert!(start_lsn.contains('/'));
        assert_eq!(cells[3], None, "physical replication dbname must be NULL");
        assert_eq!(cmd_tag, "IDENTIFY_SYSTEM");

        // TIMELINE_HISTORY 1 -> 58P01
        s.write_all(&query_frame("TIMELINE_HISTORY 1")).unwrap();
        let mut tl_err = None;
        loop {
            let (tag, body) = read_frame(&mut s);
            if tag == b'E' {
                tl_err = extract_err_sqlstate(&body);
            } else if tag == b'Z' {
                break;
            }
        }
        assert_eq!(tl_err.as_deref(), Some("58P01"));

        // CREATE_REPLICATION_SLOT phys_wire PHYSICAL
        s.write_all(&query_frame("CREATE_REPLICATION_SLOT phys_wire PHYSICAL"))
            .unwrap();
        let mut slot_row = None;
        loop {
            let (tag, body) = read_frame(&mut s);
            if tag == b'D' {
                slot_row = Some(decode_row_cells(&body));
            } else if tag == b'Z' {
                break;
            }
        }
        let scells = slot_row.expect("slot row");
        assert_eq!(scells[0].as_deref(), Some("phys_wire"));
        assert!(scells[1].as_deref().unwrap().contains('/'));
        assert_eq!(scells[2], None);
        assert_eq!(scells[3], None);

        // START_REPLICATION SLOT phys_wire PHYSICAL <start_lsn>
        s.write_all(&query_frame(&format!(
            "START_REPLICATION SLOT phys_wire PHYSICAL {start_lsn}"
        )))
        .unwrap();
        let (tag, body) = read_frame(&mut s);
        assert_eq!(tag, b'W', "expected CopyBothResponse");
        assert_eq!(body, vec![0, 0, 0]);

        // Commit a write via normal SQL session -> receive XLogData ('w')!
        sql_client
            .execute("INSERT INTO wire_tbl VALUES (1, 'from_primary')", &[])
            .await
            .expect("insert on primary");

        let mut got_xlog = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !got_xlog && Instant::now() < deadline {
            let (tag, body) = read_frame(&mut s);
            if tag == b'd' && body.first() == Some(&b'w') {
                assert!(body.len() > 25, "XLogData must contain raw WAL v3 frame");
                let wal_start = u64::from_be_bytes(body[1..9].try_into().unwrap());
                let wal_end = u64::from_be_bytes(body[9..17].try_into().unwrap());
                assert!(wal_end > wal_start);
                got_xlog = true;
            }
        }
        assert!(got_xlog, "expected XLogData frame after primary INSERT");

        // Send Standby Status Update ('r') with reply_requested=1 -> receive Keepalive ('k')!
        let mut status = [0u8; 34];
        status[0] = b'r';
        status[33] = 1;
        s.write_all(&pg_frame(b'd', &status)).unwrap();

        let mut got_keepalive = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !got_keepalive && Instant::now() < deadline {
            let (tag, body) = read_frame(&mut s);
            if tag == b'd' && body.first() == Some(&b'k') {
                assert_eq!(body.len(), 18);
                got_keepalive = true;
            }
        }
        assert!(got_keepalive, "expected immediate keepalive 'k' reply");

        // Send CopyDone ('c') -> receive CopyDone + CommandComplete + ReadyForQuery
        s.write_all(&pg_frame(b'c', &[])).unwrap();
        let mut saw_copy_done = false;
        let mut saw_cmd_done = false;
        loop {
            let (tag, body) = read_frame(&mut s);
            match tag {
                b'c' => saw_copy_done = true,
                b'C' => {
                    if body.starts_with(b"START_REPLICATION") {
                        saw_cmd_done = true;
                    }
                }
                b'Z' => break,
                _ => {}
            }
        }
        assert!(saw_copy_done && saw_cmd_done);

        // DROP_REPLICATION_SLOT phys_wire
        s.write_all(&query_frame("DROP_REPLICATION_SLOT phys_wire"))
            .unwrap();
        let mut dropped = false;
        loop {
            let (tag, body) = read_frame(&mut s);
            if tag == b'C' && body.starts_with(b"DROP_REPLICATION_SLOT") {
                dropped = true;
            } else if tag == b'Z' {
                break;
            }
        }
        assert!(dropped);
        s.write_all(&pg_frame(b'X', &[])).unwrap();
    }

    // 6. Database replication (`replication=database`): IDENTIFY_SYSTEM (dbname="postgres"),
    //    CREATE_REPLICATION_SLOT LOGICAL, START_REPLICATION LOGICAL, SQL passthrough, DROP
    {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&build_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
            ("replication", "database"),
        ]))
        .unwrap();
        scram_auth_tcp(&mut s, "super-secret-token").expect("postgres db repl auth");

        // IDENTIFY_SYSTEM has dbname = "postgres"
        s.write_all(&query_frame("IDENTIFY_SYSTEM")).unwrap();
        let mut dbname = None;
        loop {
            let (tag, body) = read_frame(&mut s);
            if tag == b'D' {
                dbname = decode_row_cells(&body)[3].clone();
            } else if tag == b'Z' {
                break;
            }
        }
        assert_eq!(dbname.as_deref(), Some("postgres"));

        // Normal SQL passthrough in replication=database mode
        s.write_all(&query_frame("SELECT 42")).unwrap();
        let mut val42 = None;
        loop {
            let (tag, body) = read_frame(&mut s);
            if tag == b'D' {
                val42 = decode_row_cells(&body)[0].clone();
            } else if tag == b'Z' {
                break;
            }
        }
        assert_eq!(val42.as_deref(), Some("42"));

        // CREATE_REPLICATION_SLOT log_wire LOGICAL test_decoding
        s.write_all(&query_frame(
            "CREATE_REPLICATION_SLOT log_wire LOGICAL test_decoding",
        ))
        .unwrap();
        let mut plugin = None;
        loop {
            let (tag, body) = read_frame(&mut s);
            if tag == b'D' {
                plugin = decode_row_cells(&body)[3].clone();
            } else if tag == b'Z' {
                break;
            }
        }
        assert_eq!(plugin.as_deref(), Some("test_decoding"));

        // START_REPLICATION SLOT log_wire LOGICAL 0/0
        s.write_all(&query_frame("START_REPLICATION SLOT log_wire LOGICAL 0/0"))
            .unwrap();
        let (tag, _) = read_frame(&mut s);
        assert_eq!(tag, b'W');

        sql_client
            .execute("INSERT INTO wire_tbl VALUES (2, 'logical_cdc_msg')", &[])
            .await
            .expect("insert for logical wire");

        let mut payloads = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let (tag, body) = read_frame(&mut s);
            if tag == b'd' && body.first() == Some(&b'w') {
                let text = String::from_utf8_lossy(&body[25..]).into_owned();
                let done = text.starts_with("COMMIT");
                payloads.push(text);
                if done {
                    break;
                }
            }
        }
        assert!(
            payloads.iter().any(|p| p.contains("logical_cdc_msg")),
            "expected logical CDC payload, got {payloads:?}"
        );

        s.write_all(&pg_frame(b'c', &[])).unwrap();
        loop {
            let (tag, _) = read_frame(&mut s);
            if tag == b'Z' {
                break;
            }
        }
        s.write_all(&query_frame("DROP_REPLICATION_SLOT log_wire"))
            .unwrap();
        loop {
            let (tag, _) = read_frame(&mut s);
            if tag == b'Z' {
                break;
            }
        }
        s.write_all(&pg_frame(b'X', &[])).unwrap();
    }

    // 7. When require_tls is enabled, unencrypted replication connections are rejected with 28000!
    #[cfg(feature = "tls")]
    {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let tls_cfg = bloodgres::TlsConfig::from_pem_bytes(
            cert.cert.pem().as_bytes(),
            cert.signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        let tls_srv = Server::in_memory_builder()
            .tls(tls_cfg)
            .require_tls(true)
            .build()
            .expect("start require_tls server");
        let mut s = TcpStream::connect(("127.0.0.1", tls_srv.port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&build_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
            ("replication", "true"),
        ]))
        .unwrap();
        let (tag, body) = read_frame(&mut s);
        assert_eq!(tag, b'E');
        assert_eq!(extract_err_sqlstate(&body).as_deref(), Some("28000"));
    }
}

// ---------------------------------------------------------------------------
// 4. Logical CDC over tokio-postgres (`test_decoding`, `pgoutput`, catalogs)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logical_cdc_over_tokio_postgres() {
    let srv = Server::in_memory().expect("start server");
    let c = connect(&srv.url("postgres")).await;

    // Create logical slots with both plugins
    let td_slot = c
        .query_one(
            "SELECT slot_name, lsn FROM pg_create_logical_replication_slot('td_slot', 'test_decoding')",
            &[],
        )
        .await
        .expect("create test_decoding slot");
    assert_eq!(td_slot.get::<_, String>(0), "td_slot");

    let pgo_slot = c
        .query_one(
            "SELECT slot_name, lsn FROM pg_create_logical_replication_slot('pgo_slot', 'pgoutput')",
            &[],
        )
        .await
        .expect("create pgoutput slot");
    assert_eq!(pgo_slot.get::<_, String>(0), "pgo_slot");

    // Verify pg_replication_slots catalog
    let slots = c
        .query(
            "SELECT slot_name, plugin, slot_type, database FROM pg_replication_slots ORDER BY slot_name",
            &[],
        )
        .await
        .expect("pg_replication_slots");
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0].get::<_, String>(0), "pgo_slot");
    assert_eq!(slots[0].get::<_, String>(1), "pgoutput");
    assert_eq!(slots[0].get::<_, String>(2), "logical");
    assert_eq!(slots[0].get::<_, String>(3), "postgres");
    assert_eq!(slots[1].get::<_, String>(0), "td_slot");
    assert_eq!(slots[1].get::<_, String>(1), "test_decoding");

    // Run DDL + DML + TRUNCATE transactions
    c.batch_execute(
        "CREATE TABLE orders (id INT8 PRIMARY KEY, item TEXT NOT NULL);
         INSERT INTO orders VALUES (1, 'coffee');
         UPDATE orders SET item = 'espresso' WHERE id = 1;
         DELETE FROM orders WHERE id = 1;
         TRUNCATE orders;",
    )
    .await
    .expect("dml");

    // Peek does NOT advance confirmed_flush_lsn
    let peek1: Vec<String> = c
        .query(
            "SELECT data FROM pg_logical_slot_peek_changes('td_slot', NULL, NULL)",
            &[],
        )
        .await
        .expect("peek 1")
        .into_iter()
        .map(|r| r.get(0))
        .collect();
    let peek2: Vec<String> = c
        .query(
            "SELECT data FROM pg_logical_slot_peek_changes('td_slot', NULL, NULL)",
            &[],
        )
        .await
        .expect("peek 2")
        .into_iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(peek1, peek2);
    assert!(peek1.iter().any(|d| d.contains("INSERT:") && d.contains("coffee")));
    assert!(peek1.iter().any(|d| d.contains("UPDATE:") && d.contains("espresso")));
    assert!(peek1.iter().any(|d| d.contains("DELETE:")));
    assert!(peek1.iter().any(|d| d.contains("TRUNCATE:")));

    // Get advances confirmed_flush_lsn so a subsequent get returns empty
    let got: Vec<(String, i64, String)> = c
        .query(
            "SELECT lsn, xid, data FROM pg_logical_slot_get_changes('td_slot', NULL, NULL)",
            &[],
        )
        .await
        .expect("get td")
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(got.len(), peek1.len());
    assert!(got.iter().all(|(lsn, xid, _)| lsn.contains('/') && *xid > 0));

    let got_empty = c
        .query(
            "SELECT data FROM pg_logical_slot_get_changes('td_slot', NULL, NULL)",
            &[],
        )
        .await
        .expect("get td again");
    assert!(got_empty.is_empty());

    // pgoutput slot emits B, R, I, U, D, T, C lines
    let pgo_data: Vec<String> = c
        .query(
            "SELECT data FROM pg_logical_slot_get_changes('pgo_slot', NULL, NULL)",
            &[],
        )
        .await
        .expect("get pgo")
        .into_iter()
        .map(|r| r.get(0))
        .collect();
    assert!(pgo_data.iter().any(|d| d.starts_with("B ")));
    assert!(pgo_data.iter().any(|d| d.starts_with("R ") && d.contains("public.orders")));
    assert!(pgo_data.iter().any(|d| d.starts_with("I ") && d.contains("coffee")));
    assert!(pgo_data.iter().any(|d| d.starts_with("U ") && d.contains("espresso")));
    assert!(pgo_data.iter().any(|d| d.starts_with("D ")));
    assert!(pgo_data.iter().any(|d| d.starts_with("T ")));
    assert!(pgo_data.iter().any(|d| d.starts_with("C ")));

    // pg_stat_replication is queryable cleanly
    let stat = c
        .query("SELECT pid, usename, state FROM pg_stat_replication", &[])
        .await
        .expect("pg_stat_replication");
    assert!(stat.is_empty());

    // Drop slots
    c.query_one("SELECT pg_drop_replication_slot('td_slot')", &[])
        .await
        .expect("drop td_slot");
    c.query_one("SELECT pg_drop_replication_slot('pgo_slot')", &[])
        .await
        .expect("drop pgo_slot");
    let remaining: i64 = c
        .query_one("SELECT count(*) FROM pg_replication_slots", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(remaining, 0);
}

// ---------------------------------------------------------------------------
// 5. End-to-End CLI Tests: PITR, Live Replica, and SCRAM Per-Role Auth
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_pitr_replica_and_scram_role_auth() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let scratch = Scratch::new("cli-p13d");

    // --- (a) CLI PITR workflow + validation + --force safety ---
    let pri_dir = scratch.path("pitr_pri");
    let arch_dir = scratch.path("pitr_arch");
    let ready_file = scratch.path("pitr_ready.env");
    let base_snap = scratch.path("base.bg");

    // Phase 1: Start primary with --archive-dir, seed base state, stop, take snapshot
    {
        let mut child = KillOnDrop(
            Command::new(bin)
                .args(["serve", "--dir"])
                .arg(&pri_dir)
                .arg("--archive-dir")
                .arg(&arch_dir)
                .arg("--ready-file")
                .arg(&ready_file)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn serve #1"),
        );
        let env_map = wait_for_ready_file(&mut child.0, &ready_file).await;
        let c = connect(env_map.get("UDS_URL").unwrap()).await;
        c.batch_execute(
            "CREATE TABLE items (id INT8 PRIMARY KEY, label TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'base');",
        )
        .await
        .expect("seed base");
        c.batch_execute("CHECKPOINT").await.expect("base checkpoint");
        drop(c);
        stop_process_sigterm(&mut child.0);
    }

    let snap_out = Command::new(bin)
        .args(["snapshot", "--dir"])
        .arg(&pri_dir)
        .arg("--out")
        .arg(&base_snap)
        .output()
        .expect("run snapshot");
    assert!(
        snap_out.status.success(),
        "snapshot failed: {}",
        String::from_utf8_lossy(&snap_out.stderr)
    );

    // Phase 2: Restart primary with --archive-dir, commit tx1, tx2, tx3 with distinct XIDs & timestamps
    let xid2: i64;
    let rfc3339_between_1_and_2: String;
    {
        let mut child = KillOnDrop(
            Command::new(bin)
                .args(["serve", "--dir"])
                .arg(&pri_dir)
                .arg("--archive-dir")
                .arg(&arch_dir)
                .arg("--ready-file")
                .arg(&ready_file)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn serve #2"),
        );
        let env_map = wait_for_ready_file(&mut child.0, &ready_file).await;
        let c = connect(env_map.get("UDS_URL").unwrap()).await;

        c.execute("INSERT INTO items VALUES (2, 'tx1')", &[])
            .await
            .expect("tx1");
        tokio::time::sleep(Duration::from_millis(35)).await;
        rfc3339_between_1_and_2 = format_rfc3339_utc(unix_micros_now());
        tokio::time::sleep(Duration::from_millis(35)).await;

        xid2 = c
            .query_one(
                "INSERT INTO items VALUES (3, 'tx2') RETURNING xmin::text::bigint",
                &[],
            )
            .await
            .expect("tx2")
            .get(0);
        tokio::time::sleep(Duration::from_millis(35)).await;

        c.execute("INSERT INTO items VALUES (4, 'tx3')", &[])
            .await
            .expect("tx3");
        let _: String = c
            .query_one("SELECT pg_switch_wal()", &[])
            .await
            .expect("switch wal")
            .get(0);
        c.batch_execute("CHECKPOINT").await.expect("checkpoint");
        drop(c);
        stop_process_sigterm(&mut child.0);
    }

    // CLI mutual exclusion checks
    let bad_both = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&base_snap)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--pitr-xid", "1", "--pitr-time", &rfc3339_between_1_and_2, "--dir"])
        .arg(scratch.path("bad1"))
        .output()
        .unwrap();
    assert!(!bad_both.status.success());

    let bad_no_arch = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&base_snap)
        .args(["--pitr-xid", "1", "--dir"])
        .arg(scratch.path("bad2"))
        .output()
        .unwrap();
    assert!(!bad_no_arch.status.success());

    // Restore Latest
    let out_latest = scratch.path("cli_pitr_latest");
    let r = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&base_snap)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .arg("--dir")
        .arg(&out_latest)
        .output()
        .unwrap();
    assert!(r.status.success(), "latest failed: {}", String::from_utf8_lossy(&r.stderr));
    {
        let srv = Server::open(&out_latest).unwrap();
        let c = connect(&srv.url("postgres")).await;
        let ids: Vec<i64> = c
            .query("SELECT id FROM items ORDER BY id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
    }

    // Restore --pitr-xid inclusive & --exclusive
    let out_xinc = scratch.path("cli_pitr_xinc");
    let r = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&base_snap)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--pitr-xid", &xid2.to_string(), "--dir"])
        .arg(&out_xinc)
        .output()
        .unwrap();
    assert!(r.status.success(), "xinc failed: {}", String::from_utf8_lossy(&r.stderr));
    {
        let srv = Server::open(&out_xinc).unwrap();
        let c = connect(&srv.url("postgres")).await;
        let ids: Vec<i64> = c
            .query("SELECT id FROM items ORDER BY id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    let out_xexc = scratch.path("cli_pitr_xexc");
    let r = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&base_snap)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--pitr-xid", &xid2.to_string(), "--exclusive", "--dir"])
        .arg(&out_xexc)
        .output()
        .unwrap();
    assert!(r.status.success(), "xexc failed: {}", String::from_utf8_lossy(&r.stderr));
    {
        let srv = Server::open(&out_xexc).unwrap();
        let c = connect(&srv.url("postgres")).await;
        let ids: Vec<i64> = c
            .query("SELECT id FROM items ORDER BY id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(ids, vec![1, 2]);
    }

    // Restore --pitr-time RFC3339
    let out_time = scratch.path("cli_pitr_time");
    let r = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&base_snap)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--pitr-time", &rfc3339_between_1_and_2, "--dir"])
        .arg(&out_time)
        .output()
        .unwrap();
    assert!(r.status.success(), "time failed: {}", String::from_utf8_lossy(&r.stderr));
    {
        let srv = Server::open(&out_time).unwrap();
        let c = connect(&srv.url("postgres")).await;
        let ids: Vec<i64> = c
            .query("SELECT id FROM items ORDER BY id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(ids, vec![1, 2]);
    }

    // --force failure safety: existing DB MUST remain 100% intact if PITR target fails!
    let existing_dir = scratch.path("existing_safe");
    {
        let srv = Server::open(&existing_dir).unwrap();
        let c = connect(&srv.url("postgres")).await;
        c.batch_execute("CREATE TABLE keep (v TEXT PRIMARY KEY); INSERT INTO keep VALUES ('intact');")
            .await
            .unwrap();
        c.batch_execute("CHECKPOINT").await.unwrap();
    }
    let failed_force = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&base_snap)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--pitr-xid", "999999999", "--force", "--dir"])
        .arg(&existing_dir)
        .output()
        .unwrap();
    assert!(!failed_force.status.success(), "unreached XID must fail");
    {
        let srv = Server::open(&existing_dir).unwrap();
        let c = connect(&srv.url("postgres")).await;
        let kept: String = c
            .query_one("SELECT v FROM keep", &[])
            .await
            .expect("existing DB must still be intact after failed --force PITR")
            .get(0);
        assert_eq!(kept, "intact");
    }

    // Now valid --force PITR succeeds and overwrites cleanly
    let ok_force = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&base_snap)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--force", "--dir"])
        .arg(&existing_dir)
        .output()
        .unwrap();
    assert!(
        ok_force.status.success(),
        "valid --force PITR must succeed: {}",
        String::from_utf8_lossy(&ok_force.stderr)
    );
    {
        let srv = Server::open(&existing_dir).unwrap();
        let c = connect(&srv.url("postgres")).await;
        let cnt: i64 = c
            .query_one("SELECT count(*) FROM items", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(cnt, 4);
    }

    // --- (b) CLI `serve --replica-of` ---
    let rep_pri_dir = scratch.path("rep_pri");
    let rep_stby_dir = scratch.path("rep_stby");
    let rep_pri_ready = scratch.path("rep_pri.env");
    let rep_stby_ready = scratch.path("rep_stby.env");

    {
        let mut pri_child = KillOnDrop(
            Command::new(bin)
                .args(["serve", "--dir"])
                .arg(&rep_pri_dir)
                .arg("--ready-file")
                .arg(&rep_pri_ready)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn rep primary"),
        );
        let pri_env = wait_for_ready_file(&mut pri_child.0, &rep_pri_ready).await;
        let pri_tcp_url = pri_env.get("TCP_URL").unwrap().clone();

        let mut stby_child = KillOnDrop(
            Command::new(bin)
                .args(["serve", "--dir"])
                .arg(&rep_stby_dir)
                .arg("--replica-of")
                .arg(&pri_tcp_url)
                .arg("--ready-file")
                .arg(&rep_stby_ready)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn rep standby"),
        );
        let stby_env = wait_for_ready_file(&mut stby_child.0, &rep_stby_ready).await;

        let pri_c = connect(&pri_tcp_url).await;
        pri_c
            .batch_execute(
                "CREATE TABLE rep_t (id INT8 PRIMARY KEY, msg TEXT);
                 INSERT INTO rep_t VALUES (1, 'hello_replica');",
            )
            .await
            .expect("write on cli primary");

        let stby_c = connect(stby_env.get("UDS_URL").unwrap()).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(row) = stby_c
                .query_one("SELECT msg FROM rep_t WHERE id = 1", &[])
                .await
                && row.get::<_, String>(0) == "hello_replica"
            {
                break;
            }
            assert!(Instant::now() < deadline, "CLI standby never received replicated row");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let ro_err = stby_c
            .execute("INSERT INTO rep_t VALUES (2, 'no')", &[])
            .await
            .expect_err("CLI standby must reject writes");
        assert_eq!(ro_err.code().map(|c| c.code()), Some("25006"));

        drop(pri_c);
        drop(stby_c);
        stop_process_sigterm(&mut stby_child.0);
        stop_process_sigterm(&mut pri_child.0);
    }

    // --- (c) CLI `serve --auth=scram-sha-256` per-role auth ---
    let scram_ready = scratch.path("scram_ready.env");
    {
        let mut child = KillOnDrop(
            Command::new(bin)
                .args(["serve", "--memory", "--auth=scram-sha-256", "--ready-file"])
                .arg(&scram_ready)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn scram serve"),
        );
        let env_map = wait_for_ready_file(&mut child.0, &scram_ready).await;
        let tcp_url = env_map.get("TCP_URL").unwrap();
        let port: u16 = env_map.get("PORT").unwrap().parse().unwrap();

        let admin = connect(tcp_url).await;
        admin
            .batch_execute(
                "CREATE ROLE alice LOGIN PASSWORD 'alice-secret-pw';
                 CREATE TABLE secrets (id INT PRIMARY KEY, body TEXT);
                 GRANT SELECT, INSERT ON secrets TO alice;",
            )
            .await
            .expect("create alice role");

        // Log in over TCP via SCRAM-SHA-256 as `alice`!
        let alice_url = format!("postgres://alice:alice-secret-pw@127.0.0.1:{port}/postgres?sslmode=disable");
        let alice = connect(&alice_url).await;
        let who: String = alice
            .query_one("SELECT current_user", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(who, "alice");
        alice
            .execute("INSERT INTO secrets VALUES (1, 'from_alice')", &[])
            .await
            .expect("alice insert");

        // Wrong password for `alice` fails with 28P01
        let bad_alice_url =
            format!("postgres://alice:wrong-pw@127.0.0.1:{port}/postgres?sslmode=disable");
        let err = tokio_postgres::connect(&bad_alice_url, NoTls)
            .await
            .err()
            .expect("wrong password for alice must fail");
        assert_eq!(err.code().map(|c| c.code()), Some("28P01"));

        drop(alice);
        drop(admin);
        stop_process_sigterm(&mut child.0);
    }
}

// ---------------------------------------------------------------------------
// 6. Audit Regressions: C1 (No TLS downgrade), C2 (SCRAM MITM state machine),
//    H2 (Interruptible PBKDF2 / bounded connect & promote latency)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audit_c1_c2_h2_walrecv_tls_mitm_and_pbkdf2_interrupt() {
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering as AOrd},
    };

    // --- C1: TLS sslmode & channel_binding=require MUST fail closed with ZERO bytes sent ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        for q in [
            "sslmode=require",
            "sslmode=verify-ca",
            "sslmode=verify-full",
            "sslmode=prefer",
            "sslmode=disable&channel_binding=require",
        ] {
            let url = format!("postgres://postgres:topsecret@127.0.0.1:{port}/postgres?{q}");
            let res = Server::in_memory_builder().replica_of(url).build();
            assert!(res.is_err(), "C1: must fail closed for {q}");
        }
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "C1: failed-closed URL must never open a cleartext TCP socket"
        );
    }

    // --- C2: Mock primary MITM attacks MUST be rejected by complete_client_auth ---
    for attack in ["skip_scram_11_12", "trust_when_pw_set", "unsolicited_11"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let saw_identify = Arc::new(AtomicBool::new(false));
        let saw_identify_t = Arc::clone(&saw_identify);
        let saw_attempt = Arc::new(AtomicBool::new(false));
        let saw_attempt_t = Arc::clone(&saw_attempt);
        let attack_name = attack.to_owned();

        let mock = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(false);
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                // Read StartupMessage
                let mut len_b = [0u8; 4];
                if s.read_exact(&mut len_b).is_err() {
                    return;
                }
                let len = u32::from_be_bytes(len_b) as usize;
                let mut body = vec![0u8; len.saturating_sub(4)];
                if s.read_exact(&mut body).is_err() {
                    return;
                }
                saw_attempt_t.store(true, AOrd::Release);

                match attack_name.as_str() {
                    "skip_scram_11_12" => {
                        // Send R(10) AuthenticationSASL, read client 'p', then skip 11 & 12 and send R(0) + Z('I')!
                        let mut sasl = Vec::new();
                        sasl.extend_from_slice(&10u32.to_be_bytes());
                        sasl.extend_from_slice(b"SCRAM-SHA-256\0\0");
                        let _ = s.write_all(&pg_frame(b'R', &sasl));
                        let mut hdr = [0u8; 5];
                        if s.read_exact(&mut hdr).is_err() {
                            return;
                        }
                        let plen = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                        let mut pbody = vec![0u8; plen.saturating_sub(4)];
                        if s.read_exact(&mut pbody).is_err() {
                            return;
                        }
                        let _ = s.write_all(&pg_frame(b'R', &0u32.to_be_bytes()));
                        let _ = s.write_all(&pg_frame(b'Z', b"I"));
                    }
                    "trust_when_pw_set" => {
                        // Skip auth completely with R(0) + Z('I') even though client has a password over TCP
                        let _ = s.write_all(&pg_frame(b'R', &0u32.to_be_bytes()));
                        let _ = s.write_all(&pg_frame(b'Z', b"I"));
                    }
                    "unsolicited_11" => {
                        // Send R(11) without prior R(10)
                        let mut cont = Vec::new();
                        cont.extend_from_slice(&11u32.to_be_bytes());
                        cont.extend_from_slice(b"r=fake,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096");
                        let _ = s.write_all(&pg_frame(b'R', &cont));
                    }
                    _ => {}
                }

                // Wait briefly to see if walrecv sends IDENTIFY_SYSTEM (it MUST NOT!)
                let _ = s.set_read_timeout(Some(Duration::from_millis(250)));
                let mut probe = [0u8; 64];
                if let Ok(n) = s.read(&mut probe)
                    && n > 0
                {
                    saw_identify_t.store(true, AOrd::Release);
                }
            }
        });

        let url = format!("postgres://postgres:realpass@127.0.0.1:{port}/postgres?sslmode=disable");
        let stby = Server::in_memory_builder()
            .replica_of(url)
            .build()
            .expect("start standby");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !saw_attempt.load(AOrd::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(saw_attempt.load(AOrd::Acquire), "C2({attack}): standby never connected");
        let _ = mock.join();
        drop(stby);
        assert!(
            !saw_identify.load(AOrd::Acquire),
            "C2({attack}): MITM auth bypass must NEVER proceed to IDENTIFY_SYSTEM"
        );
    }

    // --- H2: High-iteration SCRAM PBKDF2 is interruptible on promote() (< 1s, never hangs!) ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent_challenge = Arc::new(AtomicBool::new(false));
        let sent_challenge_t = Arc::clone(&sent_challenge);

        let mock = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut len_b = [0u8; 4];
                if s.read_exact(&mut len_b).is_err() {
                    return;
                }
                let len = u32::from_be_bytes(len_b) as usize;
                let mut body = vec![0u8; len.saturating_sub(4)];
                if s.read_exact(&mut body).is_err() {
                    return;
                }
                let mut sasl = Vec::new();
                sasl.extend_from_slice(&10u32.to_be_bytes());
                sasl.extend_from_slice(b"SCRAM-SHA-256\0\0");
                let _ = s.write_all(&pg_frame(b'R', &sasl));

                // Read SASLInitialResponse and extract client nonce
                let mut hdr = [0u8; 5];
                if s.read_exact(&mut hdr).is_err() {
                    return;
                }
                let plen = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                let mut pbody = vec![0u8; plen.saturating_sub(4)];
                if s.read_exact(&mut pbody).is_err() {
                    return;
                }
                let text = String::from_utf8_lossy(&pbody);
                let cnonce = text
                    .split("r=")
                    .nth(1)
                    .unwrap_or("x")
                    .split(',')
                    .next()
                    .unwrap_or("x");
                // Send 900,000 iterations (within 1M cap, takes several seconds if uninterruptible)
                let server_first =
                    format!("r={cnonce}srvnonce,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=900000");
                let mut cont = Vec::new();
                cont.extend_from_slice(&11u32.to_be_bytes());
                cont.extend_from_slice(server_first.as_bytes());
                let _ = s.write_all(&pg_frame(b'R', &cont));
                sent_challenge_t.store(true, AOrd::Release);
                std::thread::sleep(Duration::from_millis(400));
            }
        });

        let url = format!("postgres://postgres:realpass@127.0.0.1:{port}/postgres?sslmode=disable");
        let stby = Server::in_memory_builder()
            .replica_of(url)
            .build()
            .expect("start standby for H2");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !sent_challenge.load(AOrd::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sent_challenge.load(AOrd::Acquire));
        tokio::time::sleep(Duration::from_millis(20)).await;

        let t0 = Instant::now();
        stby.promote().expect("promote during PBKDF2");
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "H2: promote() must interrupt client PBKDF2 promptly, took {elapsed:?}"
        );
        let _ = mock.join();
    }
}

// ---------------------------------------------------------------------------
// 7. Audit Regressions: H1 (NOLOGIN/empty user), H3 (Logical delivery safety),
//    H4 (Persisted timeline + systemid + live is_standby), M1, M2, L3, L4
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audit_h1_h3_h4_m1_m2_l3_l4_walsender_security_and_fidelity() {
    let scratch = Scratch::new("audit-walsender");

    // --- H1: NOLOGIN superuser & empty username after ALTER ROLE postgres NOLOGIN ---
    #[cfg(unix)]
    {
        let srv = Server::in_memory().expect("start h1 server");
        let port = srv.port();
        let sock = srv.socket_dir().join(format!(".s.PGSQL.{port}"));
        let c = connect(&srv.url("postgres")).await;
        c.batch_execute("CREATE ROLE dba_group SUPERUSER NOLOGIN;")
            .await
            .expect("create nologin superuser");

        // dba_group (SUPERUSER NOLOGIN) MUST be rejected with 28000!
        let mut u = UnixStream::connect(&sock).unwrap();
        u.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        u.write_all(&build_startup(&[
            ("user", "dba_group"),
            ("database", "postgres"),
            ("replication", "true"),
        ]))
        .unwrap();
        let (tag, body) = read_frame(&mut u);
        assert_eq!(tag, b'E');
        assert_eq!(
            extract_err_sqlstate(&body).as_deref(),
            Some("28000"),
            "H1: SUPERUSER NOLOGIN must be rejected with 28000"
        );

        // ALTER ROLE postgres NOLOGIN -> empty username `user=""` MUST ALSO be rejected with 28000!
        c.batch_execute("ALTER ROLE postgres NOLOGIN;")
            .await
            .expect("alter postgres nologin");
        let mut u2 = UnixStream::connect(&sock).unwrap();
        u2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        u2.write_all(&build_startup(&[
            ("user", ""),
            ("database", "postgres"),
            ("replication", "true"),
        ]))
        .unwrap();
        let (tag2, body2) = read_frame(&mut u2);
        assert_eq!(tag2, b'E');
        assert_eq!(
            extract_err_sqlstate(&body2).as_deref(),
            Some("28000"),
            "H1: empty username must check oid=10 rolcanlogin and reject with 28000"
        );
    }

    // --- H3 (delivery-safe logical streaming), M1, M2, L3 (COPY + real CancelRequest), L4 ---
    {
        let srv = Server::in_memory().expect("start walsender server");
        let port = srv.port();
        let token = srv.tcp_url("postgres");
        let pw = token
            .strip_prefix("postgres://postgres:")
            .unwrap()
            .split('@')
            .next()
            .unwrap()
            .to_owned();
        let c = connect(&srv.url("postgres")).await;
        c.batch_execute(
            "CREATE TABLE l3_copy (id INT8 PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE h3_tbl (id INT8 PRIMARY KEY, v TEXT NOT NULL);",
        )
        .await
        .expect("create tables");

        // M1 + M2: Physical mode with unknown DB does NOT auto-create it; rejects LOGICAL slot;
        //          rejects future LSN; rejects invalid trailing options.
        {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(&build_startup(&[
                ("user", "postgres"),
                ("database", "ghost_phys_db"),
                ("replication", "true"),
            ]))
            .unwrap();
            // Cleartext auth
            let (tag, _) = read_frame(&mut s);
            assert_eq!(tag, b'R');
            let mut pwb = pw.as_bytes().to_vec();
            pwb.push(0);
            s.write_all(&pg_frame(b'p', &pwb)).unwrap();
            loop {
                let (tag, _) = read_frame(&mut s);
                if tag == b'Z' {
                    break;
                }
            }

            // IDENTIFY_SYSTEM must NOT create ghost_phys_db
            s.write_all(&query_frame("IDENTIFY_SYSTEM")).unwrap();
            loop {
                let (tag, _) = read_frame(&mut s);
                if tag == b'Z' {
                    break;
                }
            }
            let ghost_cnt: i64 = c
                .query_one(
                    "SELECT count(*) FROM pg_database WHERE datname = 'ghost_phys_db'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(ghost_cnt, 0, "M1: physical mode must not auto-create DB");

            // M1: CREATE_REPLICATION_SLOT ... LOGICAL rejected in physical mode with 0A000
            s.write_all(&query_frame(
                "CREATE_REPLICATION_SLOT bad_log LOGICAL test_decoding",
            ))
            .unwrap();
            let mut code = None;
            loop {
                let (tag, body) = read_frame(&mut s);
                if tag == b'E' {
                    code = extract_err_sqlstate(&body);
                } else if tag == b'Z' {
                    break;
                }
            }
            assert_eq!(code.as_deref(), Some("0A000"));

            // M2: Future LSN rejected with 22023
            s.write_all(&query_frame("START_REPLICATION FFFFFFFF/0"))
                .unwrap();
            let mut code = None;
            loop {
                let (tag, body) = read_frame(&mut s);
                if tag == b'E' {
                    code = extract_err_sqlstate(&body);
                } else if tag == b'Z' {
                    break;
                }
            }
            assert_eq!(code.as_deref(), Some("22023"));

            // M2: Invalid trailing option in CREATE_REPLICATION_SLOT rejected with 42601
            s.write_all(&query_frame(
                "CREATE_REPLICATION_SLOT p_bad PHYSICAL NONSENSE_OPT",
            ))
            .unwrap();
            let mut code = None;
            loop {
                let (tag, body) = read_frame(&mut s);
                if tag == b'E' {
                    code = extract_err_sqlstate(&body);
                } else if tag == b'Z' {
                    break;
                }
            }
            assert_eq!(code.as_deref(), Some("42601"));
            s.write_all(&pg_frame(b'X', &[])).unwrap();
        }

        // H3: Disconnect before standby status 'r' MUST preserve logical CDC events;
        //     sending 'r' with flush_lsn advances confirmed_flush_lsn cleanly!
        c.query_one(
            "SELECT slot_name, lsn FROM pg_create_logical_replication_slot('h3_slot', 'test_decoding')",
            &[],
        )
        .await
        .expect("create h3_slot");
        c.execute("INSERT INTO h3_tbl VALUES (1, 'must_not_lose')", &[])
            .await
            .expect("insert h3 row");

        // Session 1: read first XLogData frame and disconnect WITHOUT sending 'r'
        {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(&build_startup(&[
                ("user", "postgres"),
                ("database", "postgres"),
                ("replication", "database"),
            ]))
            .unwrap();
            let _ = read_frame(&mut s);
            let mut pwb = pw.as_bytes().to_vec();
            pwb.push(0);
            s.write_all(&pg_frame(b'p', &pwb)).unwrap();
            loop {
                let (tag, _) = read_frame(&mut s);
                if tag == b'Z' {
                    break;
                }
            }
            s.write_all(&query_frame("START_REPLICATION SLOT h3_slot LOGICAL 0/0"))
                .unwrap();
            assert_eq!(read_frame(&mut s).0, b'W');
            // Read only first frame (BEGIN) then abruptly close socket!
            let (tag, body) = read_frame(&mut s);
            assert_eq!(tag, b'd');
            assert_eq!(body[0], b'w');
            drop(s);
        }

        // Unacknowledged rows MUST still be present in pg_logical_slot_peek_changes!
        let still_there: Vec<String> = c
            .query(
                "SELECT data FROM pg_logical_slot_peek_changes('h3_slot', NULL, NULL)",
                &[],
            )
            .await
            .expect("peek after abrupt disconnect")
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert!(
            still_there.iter().any(|d| d.contains("must_not_lose")),
            "H3: unacknowledged CDC event was lost on disconnect: {still_there:?}"
        );

        // Session 2: read all frames through COMMIT, acknowledge via 'r', verify slot advances!
        // Also test L3 (COPY FROM stdin + real BackendKeyData query cancellation) on the same DB connection!
        {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(&build_startup(&[
                ("user", "postgres"),
                ("database", "postgres"),
                ("replication", "database"),
            ]))
            .unwrap();
            let _ = read_frame(&mut s);
            let mut pwb = pw.as_bytes().to_vec();
            pwb.push(0);
            s.write_all(&pg_frame(b'p', &pwb)).unwrap();
            let mut bkd_pid = 0i32;
            let mut bkd_secret = 0i32;
            loop {
                let (tag, body) = read_frame(&mut s);
                if tag == b'K' && body.len() == 8 {
                    bkd_pid = i32::from_be_bytes(body[0..4].try_into().unwrap());
                    bkd_secret = i32::from_be_bytes(body[4..8].try_into().unwrap());
                } else if tag == b'Z' {
                    break;
                }
            }
            assert!(bkd_pid > 0);

            // M2: Invalid trailing option on START_REPLICATION LOGICAL rejected with 42601
            s.write_all(&query_frame(
                "START_REPLICATION SLOT h3_slot LOGICAL 0/0 GARBAGE",
            ))
            .unwrap();
            let mut err_c = None;
            loop {
                let (tag, body) = read_frame(&mut s);
                if tag == b'E' {
                    err_c = extract_err_sqlstate(&body);
                } else if tag == b'Z' {
                    break;
                }
            }
            assert_eq!(err_c.as_deref(), Some("42601"));

            // H3: Stream logical changes and ACK via 34-byte Standby Status Update 'r'
            s.write_all(&query_frame("START_REPLICATION SLOT h3_slot LOGICAL 0/0"))
                .unwrap();
            assert_eq!(read_frame(&mut s).0, b'W');
            let commit_lsn = loop {
                let (tag, body) = read_frame(&mut s);
                if tag == b'd' && body.first() == Some(&b'w') {
                    let lsn = u64::from_be_bytes(body[9..17].try_into().unwrap());
                    let text = String::from_utf8_lossy(&body[25..]);
                    if text.starts_with("COMMIT") {
                        break lsn;
                    }
                }
            };
            assert!(commit_lsn > 0);
            // Send 34-byte 'r' with flush_lsn = commit_lsn and reply_requested = 1
            let mut status = [0u8; 34];
            status[0] = b'r';
            status[1..9].copy_from_slice(&commit_lsn.to_be_bytes());
            status[9..17].copy_from_slice(&commit_lsn.to_be_bytes());
            status[17..25].copy_from_slice(&commit_lsn.to_be_bytes());
            status[33] = 1;
            s.write_all(&pg_frame(b'd', &status)).unwrap();
            // Wait for Keepalive 'k' confirming status was processed
            loop {
                let (tag, body) = read_frame(&mut s);
                if tag == b'd' && body.first() == Some(&b'k') {
                    break;
                }
            }
            s.write_all(&pg_frame(b'c', &[])).unwrap();
            loop {
                let (tag, _) = read_frame(&mut s);
                if tag == b'Z' {
                    break;
                }
            }

            let after_ack = c
                .query(
                    "SELECT data FROM pg_logical_slot_peek_changes('h3_slot', NULL, NULL)",
                    &[],
                )
                .await
                .expect("peek after ack");
            assert!(after_ack.is_empty(), "H3: slot must advance after standby 'r' ACK");

            // L3: COPY FROM STDIN over replication=database
            s.write_all(&query_frame("COPY l3_copy (id, v) FROM stdin"))
                .unwrap();
            assert_eq!(read_frame(&mut s).0, b'G', "L3: expected CopyInResponse");
            s.write_all(&pg_frame(b'd', b"7\tcopied_ok\n")).unwrap();
            s.write_all(&pg_frame(b'c', &[])).unwrap();
            loop {
                let (tag, _) = read_frame(&mut s);
                if tag == b'Z' {
                    break;
                }
            }
            let copied_v: String = c
                .query_one("SELECT v FROM l3_copy WHERE id = 7", &[])
                .await
                .expect("L3: COPY row must exist")
                .get(0);
            assert_eq!(copied_v, "copied_ok");

            // L3: Real BackendKeyData cancellation over replication=database
            s.write_all(&query_frame(
                "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b",
            ))
            .unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
            let mut cancel = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let mut pkt = [0u8; 16];
            pkt[0..4].copy_from_slice(&16u32.to_be_bytes());
            pkt[4..8].copy_from_slice(&80_877_102u32.to_be_bytes());
            pkt[8..12].copy_from_slice(&bkd_pid.to_be_bytes());
            pkt[12..16].copy_from_slice(&bkd_secret.to_be_bytes());
            cancel.write_all(&pkt).unwrap();
            drop(cancel);

            let mut saw_57014 = false;
            loop {
                let (tag, body) = read_frame(&mut s);
                if tag == b'E' && extract_err_sqlstate(&body).as_deref() == Some("57014") {
                    saw_57014 = true;
                } else if tag == b'Z' {
                    break;
                }
            }
            assert!(saw_57014, "L3: CancelRequest using walsender BKD must cancel sql_session");
            s.write_all(&pg_frame(b'X', &[])).unwrap();
        }
    }

    // --- H4 + L4: Persisted timeline & cluster.id across restarts, TIMELINE_HISTORY 2, live is_standby() ---
    #[cfg(unix)]
    {
        let h4_dir = scratch.path("h4_persist");
        let sysid_before: String;
        {
            let srv = Server::open(&h4_dir).expect("open h4 #1");
            assert!(!srv.is_standby());
            // Direct engine().set_standby(true) is reflected live by Server::is_standby()!
            srv.engine().set_standby(true).expect("direct set_standby");
            assert!(srv.is_standby(), "H4: is_standby() must reflect direct engine toggle");

            // Promote via Server::promote() -> bumps persisted timeline to 2
            srv.promote().expect("promote h4");
            assert!(!srv.is_standby());

            // Check IDENTIFY_SYSTEM & TIMELINE_HISTORY 2 via UDS
            let sock = srv.socket_dir().join(format!(".s.PGSQL.{}", srv.port()));
            let mut u = UnixStream::connect(&sock).unwrap();
            u.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            u.write_all(&build_startup(&[
                ("user", "postgres"),
                ("database", "postgres"),
                ("replication", "true"),
            ]))
            .unwrap();
            loop {
                if read_frame(&mut u).0 == b'Z' {
                    break;
                }
            }
            u.write_all(&query_frame("IDENTIFY_SYSTEM")).unwrap();
            let mut cells = Vec::new();
            loop {
                let (tag, body) = read_frame(&mut u);
                if tag == b'D' {
                    cells = decode_row_cells(&body);
                } else if tag == b'Z' {
                    break;
                }
            }
            sysid_before = cells[0].clone().unwrap();
            assert_eq!(cells[1].as_deref(), Some("2"), "H4: promoted timeline must be 2");

            // L4: TIMELINE_HISTORY 2 returns 00000002.history!
            u.write_all(&query_frame("TIMELINE_HISTORY 2")).unwrap();
            let mut hist_cells = Vec::new();
            loop {
                let (tag, body) = read_frame(&mut u);
                if tag == b'D' {
                    hist_cells = decode_row_cells(&body);
                } else if tag == b'Z' {
                    break;
                }
            }
            assert_eq!(hist_cells.len(), 2);
            assert_eq!(hist_cells[0].as_deref(), Some("00000002.history"));
            assert!(hist_cells[1].as_deref().unwrap().contains("promoted"));
            srv.checkpoint().expect("checkpoint h4");
        }

        // Reopen on the SAME directory -> IDENTIFY_SYSTEM MUST return SAME systemid & timeline 2!
        {
            let srv = Server::open(&h4_dir).expect("reopen h4 #2");
            let sock = srv.socket_dir().join(format!(".s.PGSQL.{}", srv.port()));
            let mut u = UnixStream::connect(&sock).unwrap();
            u.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            u.write_all(&build_startup(&[
                ("user", "postgres"),
                ("database", "postgres"),
                ("replication", "true"),
            ]))
            .unwrap();
            loop {
                if read_frame(&mut u).0 == b'Z' {
                    break;
                }
            }
            u.write_all(&query_frame("IDENTIFY_SYSTEM")).unwrap();
            let mut cells = Vec::new();
            loop {
                let (tag, body) = read_frame(&mut u);
                if tag == b'D' {
                    cells = decode_row_cells(&body);
                } else if tag == b'Z' {
                    break;
                }
            }
            assert_eq!(
                cells[0].as_deref(),
                Some(sysid_before.as_str()),
                "H4: cluster systemid must remain stable across restarts"
            );
            assert_eq!(
                cells[1].as_deref(),
                Some("2"),
                "H4: persisted timeline=2 must survive restart"
            );

            // START_REPLICATION 0/0 TIMELINE 2 must succeed!
            u.write_all(&query_frame("START_REPLICATION 0/0 TIMELINE 2"))
                .unwrap();
            let (tag, _) = read_frame(&mut u);
            assert_eq!(tag, b'W', "H4: START_REPLICATION TIMELINE 2 must succeed after reopen");
            u.write_all(&pg_frame(b'c', &[])).unwrap();
            loop {
                if read_frame(&mut u).0 == b'Z' {
                    break;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 8. Audit Regressions: M3, M4, M5, L1, L2 (FFI & CLI hygiene)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_m3_m4_m5_l1_l2_ffi_and_cli_hygiene() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let scratch = Scratch::new("audit-cli");

    // Seed a valid base snapshot & archive dir
    let pri_dir = scratch.path("pri");
    let arch_dir = scratch.path("arch");
    let base_img: Vec<u8>;
    {
        let srv = Server::open_builder(&pri_dir)
            .archive_dir(&arch_dir)
            .build()
            .unwrap();
        let c = connect(&srv.url("postgres")).await;
        c.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1);")
            .await
            .unwrap();
        c.batch_execute("CHECKPOINT").await.unwrap();
        base_img = srv.engine().dump_image().unwrap();
        c.execute("INSERT INTO t VALUES (2)", &[]).await.unwrap();
        c.batch_execute("CHECKPOINT").await.unwrap();
    }
    let snap_path = scratch.path("base.bg");
    fs::write(&snap_path, &base_img).unwrap();

    // --- M3: Empty archive_dir rejected in FFI and CLI; bare --exclusive rejected ---
    assert!(
        Engine::restore_pitr_to_dir(
            &base_img,
            Path::new(""),
            &scratch.path("m3_out"),
            PitrTarget::Latest,
            true,
        )
        .is_err(),
        "M3: empty archive_dir must be rejected"
    );
    let m3_empty_cli = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&snap_path)
        .args(["--wal-archive", "", "--dir"])
        .arg(scratch.path("m3_cli_empty"))
        .output()
        .unwrap();
    assert!(!m3_empty_cli.status.success(), "M3: empty --wal-archive must fail");

    let m3_bare_excl = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&snap_path)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--exclusive", "--dir"])
        .arg(scratch.path("m3_cli_excl"))
        .output()
        .unwrap();
    assert!(
        !m3_bare_excl.status.success(),
        "M3: --exclusive without --pitr-xid or --pitr-time must fail"
    );

    // --- M4: Obstructing DB filename as subdirectory rejected without leaking .pitr-bak-* ---
    let m4_dir = scratch.path("m4_target");
    fs::create_dir_all(m4_dir.join("wal.bg")).unwrap();
    let m4_out = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&snap_path)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--force", "--dir"])
        .arg(&m4_dir)
        .output()
        .unwrap();
    assert!(!m4_out.status.success(), "M4: subdirectory at wal.bg must fail");
    assert!(m4_dir.join("wal.bg").is_dir(), "M4: original wal.bg dir must remain untouched");
    for entry in fs::read_dir(&m4_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".pitr-bak-"),
            "M4: must not leak backup directory {name}"
        );
    }

    // --- M5: In-memory ServerBuilder::archive_dir must NOT leak directory on disk;
    //         unbracketed IPv6 rejected ---
    let m5_no_leak = scratch.path("must_not_be_created");
    assert!(
        Server::in_memory_builder()
            .archive_dir(&m5_no_leak)
            .build()
            .is_err()
    );
    assert!(
        !m5_no_leak.exists(),
        "M5: in-memory set_archive_dir must not create directory on disk"
    );
    assert!(
        Server::in_memory_builder()
            .replica_of("postgres://::1/postgres")
            .build()
            .is_err(),
        "M5: unbracketed IPv6 must be rejected"
    );

    // --- L1: Non-force PITR on non-empty unrelated dir must NOT leave owner.lock behind;
    //         failed PITR with missing parent must NOT create parent ---
    let l1_unrelated = scratch.path("l1_unrelated");
    fs::create_dir_all(&l1_unrelated).unwrap();
    fs::write(l1_unrelated.join("README.txt"), b"keep").unwrap();
    let l1_res = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&snap_path)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .arg("--dir")
        .arg(&l1_unrelated)
        .output()
        .unwrap();
    assert!(!l1_res.status.success());
    assert!(
        !l1_unrelated.join("owner.lock").exists(),
        "L1: rejected non-empty dir must not have owner.lock created"
    );

    let l1_missing_parent = scratch.path("l1_nonexistent_parent");
    let l1_fail_parent = Command::new(bin)
        .args(["restore", "--in"])
        .arg(&snap_path)
        .arg("--wal-archive")
        .arg(&arch_dir)
        .args(["--pitr-xid", "999999999", "--dir"])
        .arg(l1_missing_parent.join("child"))
        .output()
        .unwrap();
    assert!(!l1_fail_parent.status.success());
    assert!(
        !l1_missing_parent.exists(),
        "L1: failed PITR must not create nonexistent parent directory"
    );

    // --- L2: `bloodgres serve --replica-of ... --db ...` rejected ---
    let l2_res = Command::new(bin)
        .args([
            "serve",
            "--memory",
            "--replica-of",
            "postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable",
            "--db",
            "app",
        ])
        .output()
        .unwrap();
    assert!(
        !l2_res.status.success(),
        "L2: --db with --replica-of must be rejected"
    );
}

#[cfg(unix)]
const PG18_DOCKER_IMAGE: &str = "pgvector/pgvector:pg18";

#[cfg(unix)]
#[derive(Clone)]
enum Pg18Tools {
    Native {
        pg_dump: PathBuf,
        pg_restore: PathBuf,
        psql: PathBuf,
    },
    Docker,
}

#[cfg(unix)]
fn is_pg18_binary(path: &Path) -> bool {
    path.is_file()
        && Command::new(path)
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("(PostgreSQL) 18."))
            .unwrap_or(false)
}

#[cfg(unix)]
fn find_pg18_native(name: &str) -> Option<PathBuf> {
    let pg18_bin = Path::new("/usr/lib/postgresql/18/bin").join(name);
    if is_pg18_binary(&pg18_bin) {
        return Some(pg18_bin);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(name);
            if is_pg18_binary(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(unix)]
impl Pg18Tools {
    fn detect() -> Option<Self> {
        if let (Some(pg_dump), Some(pg_restore), Some(psql)) = (
            find_pg18_native("pg_dump"),
            find_pg18_native("pg_restore"),
            find_pg18_native("psql"),
        ) {
            return Some(Self::Native {
                pg_dump,
                pg_restore,
                psql,
            });
        }
        let has_image = Command::new("docker")
            .args(["image", "inspect", PG18_DOCKER_IMAGE])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if has_image {
            return Some(Self::Docker);
        }
        None
    }

    fn run_blocking(
        &self,
        tool: &str,
        args: &[String],
        stdin_bytes: Option<Vec<u8>>,
    ) -> std::process::Output {
        let mut cmd = match self {
            Self::Native {
                pg_dump,
                pg_restore,
                psql,
            } => {
                let bin = match tool {
                    "pg_dump" => pg_dump,
                    "pg_restore" => pg_restore,
                    "psql" => psql,
                    other => panic!("unexpected PG18 tool: {other}"),
                };
                let mut c = Command::new(bin);
                c.args(args);
                c
            }
            Self::Docker => {
                let mut c = Command::new("docker");
                c.arg("run").arg("--rm");
                if stdin_bytes.is_some() {
                    c.arg("-i");
                }
                c.args(["--network", "host", PG18_DOCKER_IMAGE, tool]);
                c.args(args);
                c
            }
        };
        if let Some(payload) = stdin_bytes {
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|e| panic!("spawn PG 18 {tool}: {e}"));
            let mut stdin = child.stdin.take().expect("child stdin pipe");
            let writer = std::thread::spawn(move || {
                let _ = stdin.write_all(&payload);
                drop(stdin);
            });
            let out = child
                .wait_with_output()
                .unwrap_or_else(|e| panic!("wait PG 18 {tool}: {e}"));
            let _ = writer.join();
            out
        } else {
            cmd.output()
                .unwrap_or_else(|e| panic!("run PG 18 {tool}: {e}"))
        }
    }

    async fn run(
        &self,
        tool: &'static str,
        args: Vec<String>,
        stdin_bytes: Option<Vec<u8>>,
    ) -> std::process::Output {
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.run_blocking(tool, &args, stdin_bytes))
            .await
            .expect("join PG 18 tool task")
    }

    async fn roundtrip_dir_format(
        &self,
        src_tcp_url: String,
        dst_tcp_url: String,
        host_dir: PathBuf,
    ) -> std::process::Output {
        let me = self.clone();
        tokio::task::spawn_blocking(move || match me {
            Self::Native {
                pg_dump,
                pg_restore,
                ..
            } => {
                let dump_out = Command::new(&pg_dump)
                    .args(["-Fd", "-d", &src_tcp_url, "-f"])
                    .arg(&host_dir)
                    .output()
                    .expect("run native PG 18 pg_dump -Fd");
                if !dump_out.status.success() {
                    return dump_out;
                }
                Command::new(&pg_restore)
                    .args(["-d", &dst_tcp_url, "--exit-on-error"])
                    .arg(&host_dir)
                    .output()
                    .expect("run native PG 18 pg_restore -Fd")
            }
            Self::Docker => Command::new("docker")
                .args([
                    "run",
                    "--rm",
                    "--network",
                    "host",
                    PG18_DOCKER_IMAGE,
                    "sh",
                    "-eu",
                    "-c",
                    r#"pg_dump -Fd -d "$1" -f /tmp/bgdump && pg_restore -d "$2" --exit-on-error /tmp/bgdump"#,
                    "_",
                    &src_tcp_url,
                    &dst_tcp_url,
                ])
                .output()
                .expect("run docker PG 18 pg_dump -Fd / pg_restore"),
        })
        .await
        .expect("join PG 18 -Fd task")
    }
}

#[cfg(unix)]
#[tokio::test]
async fn live_pg_dump_and_pg_restore_roundtrip() {
    let Some(pg18) = Pg18Tools::detect() else {
        eprintln!(
            "skipping live_pg_dump_and_pg_restore_roundtrip: PostgreSQL 18 tools not found (install PG 18 or pull {PG18_DOCKER_IMAGE})"
        );
        return;
    };

    let scratch = Scratch::new("pgdump-13b");
    let src_dir = scratch.path("src");
    let src_srv = Server::open(&src_dir).expect("start src server");
    let src = connect(&src_srv.url("postgres")).await;

    src.batch_execute(
        r#"
        CREATE ROLE "a=b/c" LOGIN;
        CREATE ROLE reader LOGIN;
        CREATE SCHEMA app;
        CREATE EXTENSION IF NOT EXISTS vector;
        CREATE EXTENSION IF NOT EXISTS citext;
        CREATE EXTENSION IF NOT EXISTS hstore;
        CREATE EXTENSION IF NOT EXISTS ltree;
        CREATE EXTENSION IF NOT EXISTS pg_trgm;
        CREATE TYPE "über" AS ENUM ('draft', 'paid');
        CREATE DOMAIN email_dom AS text NOT NULL DEFAULT 'a@b' CHECK (VALUE LIKE '%@%');
        CREATE TYPE addr_t AS (city text, zip int);
        CREATE TYPE float8_rng AS RANGE (SUBTYPE = float8);
        CREATE SEQUENCE seq_owned START WITH 50;
        CREATE TABLE plain_parent (
            id SERIAL PRIMARY KEY,
            label TEXT NOT NULL,
            state "über" NOT NULL DEFAULT 'draft',
            email email_dom,
            ci citext,
            hs hstore,
            lt ltree,
            rng float8_rng
        );
        CREATE TABLE plain_child (
            id BIGSERIAL PRIMARY KEY,
            parent_id INT NOT NULL REFERENCES plain_parent(id) ON DELETE CASCADE,
            note TEXT
        );
        CREATE TABLE t_seq_own (
            id BIGINT PRIMARY KEY DEFAULT nextval('seq_owned'),
            val TEXT NOT NULL
        );
        ALTER SEQUENCE seq_owned OWNED BY t_seq_own.id;
        CREATE TABLE "a.b" (id SERIAL PRIMARY KEY, v TEXT NOT NULL);
        CREATE TABLE inh_parent (id INT, name TEXT);
        CREATE TABLE inh_child (extra INT) INHERITS (inh_parent);
        CREATE TABLE zzz_part (id INT NOT NULL, y INT NOT NULL) PARTITION BY RANGE (y);
        CREATE TABLE aaa_part_2025 PARTITION OF zzz_part FOR VALUES FROM (2025) TO (2026);
        CREATE TABLE aaa_part_def PARTITION OF zzz_part DEFAULT;
        CREATE INDEX zzz_part_y_idx ON zzz_part (y);
        CREATE TABLE app.rls_tbl (id INT PRIMARY KEY, owner TEXT NOT NULL);
        ALTER TABLE app.rls_tbl ENABLE ROW LEVEL SECURITY;
        CREATE POLICY pol_pub ON app.rls_tbl FOR SELECT USING (owner = current_user);
        CREATE TABLE app.jobs (id SERIAL PRIMARY KEY, st "über" NOT NULL DEFAULT 'draft');
        CREATE TABLE rule_src (id INT PRIMARY KEY, v TEXT);
        CREATE RULE r_no_del AS ON DELETE TO rule_src DO INSTEAD NOTHING;
        CREATE INDEX idx_parent_label ON plain_parent (label);
        CREATE VIEW paid_parents AS SELECT id, label FROM plain_parent WHERE state = 'paid';
        CREATE MATERIALIZED VIEW mv_parents AS SELECT state, count(*) AS cnt FROM plain_parent GROUP BY state;
        CREATE FUNCTION app.fn_double(x INT) RETURNS INT LANGUAGE sql IMMUTABLE STRICT AS $$SELECT x * 2$$;
        CREATE FUNCTION app.trg_noop() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END;$$;
        CREATE TRIGGER trg_parent_upd BEFORE UPDATE OF label ON plain_parent FOR EACH ROW EXECUTE FUNCTION app.trg_noop();
        COMMENT ON TABLE plain_parent IS 'parent table comment';
        COMMENT ON COLUMN plain_parent.label IS 'label column comment';
        GRANT USAGE ON SCHEMA app TO reader;
        GRANT SELECT ON plain_parent TO "a=b/c";
        INSERT INTO plain_parent (label, state, email, ci, hs, lt, rng) VALUES
            ('one', 'paid', 'one@example.com', 'AbC', 'a=>1', 'top.a', '[1.5,2.5)'),
            ('two', 'draft', DEFAULT, 'dEf', 'b=>2', 'top.b', '[3.0,4.0]');
        INSERT INTO plain_child (parent_id, note) VALUES (1, 'child-1');
        INSERT INTO t_seq_own (val) VALUES ('first'), ('second');
        INSERT INTO "a.b" (v) VALUES ('dot-1'), ('dot-2');
        INSERT INTO inh_parent VALUES (1, 'p');
        INSERT INTO inh_child VALUES (2, 'c', 99);
        INSERT INTO zzz_part VALUES (1, 2025), (2, 2030);
        INSERT INTO app.rls_tbl VALUES (1, 'postgres');
        INSERT INTO app.jobs DEFAULT VALUES;
        INSERT INTO rule_src VALUES (1, 'r1');
        REFRESH MATERIALIZED VIEW mv_parents;
        CHECKPOINT;
        "#,
    )
    .await
    .expect("seed pg_dump schema");

    let src_url = src_srv.tcp_url("postgres");

    // 1. Plain SQL pg_dump (PG 18)
    let out = pg18
        .run("pg_dump", vec!["-d".into(), src_url.clone()], None)
        .await;
    assert!(
        out.status.success(),
        "PG 18 pg_dump plain failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dumped_sql = String::from_utf8(out.stdout.clone()).expect("utf8 plain dump");
    assert!(
        dumped_sql.contains("Dumped by pg_dump version 18."),
        "expected PG 18 pg_dump banner:\n{dumped_sql}"
    );
    assert!(dumped_sql.contains("FOREIGN KEY"), "plain FK missing:\n{dumped_sql}");
    assert!(dumped_sql.contains("COMMENT ON TABLE"), "table comment missing:\n{dumped_sql}");
    assert!(dumped_sql.contains("OWNED BY"), "sequence ownership missing:\n{dumped_sql}");
    assert!(
        !dumped_sql.contains("CREATE TYPE public.citext"),
        "extension type citext must not be dumped as user base type:\n{dumped_sql}"
    );

    // 2. Schema-only (-s), data-only (-a), --no-owner, and filtered -t '"a.b"'
    for (label, extra_args) in [
        ("-s", vec!["-s", "-d", &src_url]),
        ("-a", vec!["-a", "-d", &src_url]),
        ("--no-owner", vec!["--no-owner", "--no-privileges", "-d", &src_url]),
        ("-t \"a.b\"", vec!["-t", "\"a.b\"", "-d", &src_url]),
    ] {
        let res = pg18
            .run(
                "pg_dump",
                extra_args.into_iter().map(str::to_owned).collect(),
                None,
            )
            .await;
        assert!(
            res.status.success(),
            "PG 18 pg_dump {label} failed: {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }

    // 3. Custom-format pg_dump -Fc (PG 18)
    let out_fc = pg18
        .run("pg_dump", vec!["-Fc".into(), "-d".into(), src_url.clone()], None)
        .await;
    assert!(
        out_fc.status.success(),
        "PG 18 pg_dump -Fc failed: {}",
        String::from_utf8_lossy(&out_fc.stderr)
    );
    let custom_fc_bytes = out_fc.stdout;
    assert!(
        custom_fc_bytes.starts_with(b"PGDMP"),
        "expected PGDMP custom archive header"
    );

    // 4. Restore plain SQL via PG 18 psql -v ON_ERROR_STOP=1 into a fresh Bloodgres server
    let dst_plain_srv = Server::in_memory().expect("dst plain server");
    let dst_plain_admin = connect(&dst_plain_srv.url("postgres")).await;
    dst_plain_admin
        .batch_execute(r#"CREATE ROLE "a=b/c" LOGIN; CREATE ROLE reader LOGIN;"#)
        .await
        .expect("precreate roles for plain restore");
    let psql_out = pg18
        .run(
            "psql",
            vec![
                "-d".into(),
                dst_plain_srv.tcp_url("postgres"),
                "-v".into(),
                "ON_ERROR_STOP=1".into(),
            ],
            Some(dumped_sql.into_bytes()),
        )
        .await;
    assert!(
        psql_out.status.success(),
        "PG 18 psql restore failed:\nstderr: {}\nstdout: {}",
        String::from_utf8_lossy(&psql_out.stderr),
        String::from_utf8_lossy(&psql_out.stdout)
    );

    // 5. Restore custom-format -Fc via PG 18 pg_restore --exit-on-error into a second fresh Bloodgres server
    let dst_fc_srv = Server::in_memory().expect("dst fc server");
    let dst_fc_admin = connect(&dst_fc_srv.url("postgres")).await;
    dst_fc_admin
        .batch_execute(r#"CREATE ROLE "a=b/c" LOGIN; CREATE ROLE reader LOGIN;"#)
        .await
        .expect("precreate roles for fc restore");
    let rest_out = pg18
        .run(
            "pg_restore",
            vec![
                "-d".into(),
                dst_fc_srv.tcp_url("postgres"),
                "--exit-on-error".into(),
            ],
            Some(custom_fc_bytes),
        )
        .await;
    assert!(
        rest_out.status.success(),
        "PG 18 pg_restore -Fc failed:\nstderr: {}",
        String::from_utf8_lossy(&rest_out.stderr)
    );

    // 6. Directory-format -Fd roundtrip via PG 18 pg_dump -Fd + pg_restore --exit-on-error
    let dst_fd_srv = Server::in_memory().expect("dst fd server");
    let dst_fd_admin = connect(&dst_fd_srv.url("postgres")).await;
    dst_fd_admin
        .batch_execute(r#"CREATE ROLE "a=b/c" LOGIN; CREATE ROLE reader LOGIN;"#)
        .await
        .expect("precreate roles for fd restore");
    let fd_out = pg18
        .roundtrip_dir_format(
            src_url,
            dst_fd_srv.tcp_url("postgres"),
            scratch.path("dump_fd"),
        )
        .await;
    assert!(
        fd_out.status.success(),
        "PG 18 pg_dump -Fd / pg_restore failed:\nstderr: {}",
        String::from_utf8_lossy(&fd_out.stderr)
    );

    // 7. Verify 100% parity on ALL THREE restored servers (plain, -Fc, -Fd)
    for (label, client) in [
        ("psql-plain", &dst_plain_admin),
        ("pg_restore-Fc", &dst_fc_admin),
        ("pg_restore-Fd", &dst_fd_admin),
    ] {
        let paid: Vec<(i32, String)> = client
            .query("SELECT id, label FROM paid_parents ORDER BY id", &[])
            .await
            .expect(label)
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(paid, vec![(1, "one".to_owned())], "{label}: view mismatch");

        let mv_cnt: i64 = client
            .query_one("SELECT count(*) FROM mv_parents", &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!(mv_cnt, 2, "{label}: matview rows");

        let inh_all: i64 = client
            .query_one("SELECT count(*) FROM inh_parent", &[])
            .await
            .expect(label)
            .get(0);
        let inh_only: i64 = client
            .query_one("SELECT count(*) FROM ONLY inh_parent", &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!((inh_all, inh_only), (2, 1), "{label}: inheritance rows");

        let part_cnt: i64 = client
            .query_one("SELECT count(*) FROM zzz_part", &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!(part_cnt, 2, "{label}: partition rows");

        let fn_res: i32 = client
            .query_one("SELECT app.fn_double(21)", &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!(fn_res, 42, "{label}: function result");

        let def_email: String = client
            .query_one(
                "SELECT email::text FROM plain_parent WHERE label = 'two'",
                &[],
            )
            .await
            .expect(label)
            .get(0);
        assert_eq!(def_email, "a@b", "{label}: domain default preserved");

        let tbl_cmt: Option<String> = client
            .query_one("SELECT obj_description('public.plain_parent'::regclass, 'pg_class')", &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!(tbl_cmt.as_deref(), Some("parent table comment"), "{label}: table comment");

        let col_cmt: Option<String> = client
            .query_one("SELECT col_description('public.plain_parent'::regclass, 2)", &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!(col_cmt.as_deref(), Some("label column comment"), "{label}: col comment");

        let next_own: i64 = client
            .query_one("SELECT nextval('seq_owned')", &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!(next_own, 52, "{label}: owned sequence position");

        let next_dot: i64 = client
            .query_one(r#"SELECT nextval('"a.b_id_seq"')"#, &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!(next_dot, 3, "{label}: dotted serial sequence position");

        let app_job_id: i32 = client
            .query_one("INSERT INTO app.jobs DEFAULT VALUES RETURNING id", &[])
            .await
            .expect(label)
            .get(0);
        assert_eq!(app_job_id, 2, "{label}: non-public schema SERIAL + ENUM default");

        let fk_err = client
            .execute("INSERT INTO plain_child (parent_id, note) VALUES (999, 'orphan')", &[])
            .await
            .expect_err("FK must be enforced after pg_dump restore");
        assert_eq!(fk_err.code().map(|c| c.code()), Some("23503"), "{label}: FK SQLSTATE");
    }
}
