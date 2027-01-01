//! PostgreSQL Streaming Replication Wire Protocol (Walsender) and Live Standby WAL Receiver.
//!
//! Zero `unsafe` code and zero external dependencies beyond `std` and existing crate primitives.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::auth::{
    base64_decode, base64_encode, csprng_bytes, ct_eq, hmac_sha256,
    pbkdf2_hmac_sha256_interruptible, sha256, zeroize_bytes,
};
use crate::datadir::{History, Upstream, parse_history};
use crate::ffi::{Engine, Error, FeedStatus, PG_EPOCH_UNIX_MICROS, Result, Session};
use crate::internal::{
    Admin, PgQueryOutcome, build_param_query_pipeline, build_simple_query_frame,
    build_startup_frame, encode_frame, exchange_internal, extract_pg_error, open_admin, parse_bool,
    parse_data_rows, query_rows, read_bgrp_str, read_leb128_u64,
};
use crate::server::{
    ClientTransport, LINGER_TIMEOUT, deadline_after, final_error_as_fatal, shut_down_poisoned,
};

/// Maximum size of a Simple Query (`'Q'`) or control message accepted by the walsender.
const MAX_WALSENDER_MSG_BYTES: usize = 1024 * 1024;
/// Maximum size of a backend frame accepted by the standby WAL receiver (matches 64 MiB WAL read).
const MAX_WALRECV_FRAME_BYTES: usize = 64 * 1024 * 1024 + 4096;
/// Maximum SCRAM PBKDF2 iterations accepted by the WAL receiver client (caps DoS latency).
const MAX_CLIENT_SCRAM_ITERATIONS: u32 = 1_000_000;
/// How many timelines a primary may be ahead of a standby that starts to follow it.
const MAX_TIMELINE_STEP: u32 = 10_000;
/// Rows of a logical slot that the first peek asks for. Later ones ask for more; see
/// [`LogicalCursor`].
const LOGICAL_STREAM_BATCH_ROWS: usize = 256;
/// Bytes of logical changes gathered into one write.
const LOGICAL_WRITE_BATCH_BYTES: usize = 64 * 1024;
/// How long reading or advancing a logical slot may take. A transaction with very many changes
/// takes a while, and the slot may be locked.
const LOGICAL_SLOT_TIMEOUT: Duration = Duration::from_secs(30);
/// Look at a logical slot this often even if the WAL has not grown.
const LOGICAL_RECHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Interval between idle Primary Keepalive (`'k'`) messages sent by the walsender.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
/// Interval between periodic Standby Status Updates (`'r'`) sent by the WAL receiver when idle.
const STANDBY_STATUS_INTERVAL: Duration = Duration::from_secs(2);
/// Poll interval while idle in walsender CopyBoth streaming mode.
const WALSENDER_IDLE_POLL: Duration = Duration::from_millis(10);
/// Poll interval while reading client commands between streaming sessions.
const WALSENDER_CMD_POLL: Duration = Duration::from_millis(20);
/// Write stall limit on replication streams.
const REPL_WRITE_STALL_LIMIT: Duration = Duration::from_secs(10);
/// Initial reconnect backoff for the standby WAL receiver.
const WALRECV_INITIAL_BACKOFF: Duration = Duration::from_millis(50);
/// Maximum reconnect backoff for the standby WAL receiver.
const WALRECV_MAX_BACKOFF: Duration = Duration::from_secs(1);
/// Overall handshake deadline for a standby WAL receiver connection attempt.
const WALRECV_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Per-address TCP connect step timeout so blackholed endpoints never stall `promote()`/`Drop`.
const WALRECV_CONNECT_STEP_TIMEOUT: Duration = Duration::from_millis(250);
/// Bounded timeout for sending clean disconnect (`CopyDone` + `Terminate`) on stop/promote.
const WALRECV_BYE_TIMEOUT: Duration = Duration::from_millis(50);
/// WAL v3 frame constants matching `blood/pkg/bloodgres/src/persist.blood` & `pitr13.blood`.
const WAL_V3_FRAME_MIN_BYTES: usize = 52;
const WAL_V3_FRAME_LSN_OFFSET: usize = 32;
/// XID/LSN limit matching `persist.blood`.
const BLOOD_XID_LIMIT: u64 = 4_611_686_018_427_387_904;

const PG_OID_INT4: u32 = 23;
const PG_OID_TEXT: u32 = 25;

/// Replication startup mode parsed from the PostgreSQL `StartupMessage` `replication` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplicationMode {
    /// Physical replication (`replication=true|on|yes|1`).
    Physical,
    /// Logical/database-scoped replication (`replication=database`).
    Database,
}

/// Parsed startup parameters needed by admission and walsender dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartupInfo {
    pub(crate) user: String,
    /// The database of a walsender: as in PostgreSQL, the user name unless given.
    pub(crate) database: String,
    /// The database of a SQL session: what the engine opens, which is `postgres` unless given.
    pub(crate) sql_database: String,
    pub(crate) replication: Option<ReplicationMode>,
    /// A value of `replication` that is none, to be refused once the client is authenticated.
    pub(crate) invalid_replication: Option<String>,
}

/// Parse `user`, `database`, and `replication` from a PostgreSQL v3.0 `StartupMessage` frame, or
/// tell what is malformed.
pub(crate) fn parse_startup_info(
    startup_frame: &[u8],
) -> std::result::Result<StartupInfo, &'static str> {
    if startup_frame.len() < 9 {
        return Err("malformed StartupMessage");
    }
    let body = &startup_frame[8..];
    let mut off = 0usize;
    let mut user: Option<String> = None;
    let mut database: Option<String> = None;
    let mut replication: Option<std::result::Result<Option<ReplicationMode>, String>> = None;

    while off < body.len() {
        if body[off] == 0 {
            if off + 1 != body.len() {
                return Err("trailing bytes after StartupMessage terminator");
            }
            let user_s = user.unwrap_or_default();
            let database = database.filter(|d| !d.is_empty());
            let (replication, invalid_replication) = match replication {
                Some(Ok(mode)) => (mode, None),
                Some(Err(value)) => (None, Some(value)),
                None => (None, None),
            };
            return Ok(StartupInfo {
                sql_database: database.clone().unwrap_or_else(|| "postgres".to_owned()),
                database: database.unwrap_or_else(|| user_s.clone()),
                user: user_s,
                replication,
                invalid_replication,
            });
        }
        let Some(key_rel) = body[off..].iter().position(|&b| b == 0) else {
            return Err("unterminated StartupMessage key");
        };
        let key = std::str::from_utf8(&body[off..off + key_rel])
            .map_err(|_| "non-UTF-8 StartupMessage key")?;
        off += key_rel + 1;
        if off >= body.len() {
            return Err("missing StartupMessage parameter value");
        }
        let Some(val_rel) = body[off..].iter().position(|&b| b == 0) else {
            return Err("unterminated StartupMessage value");
        };
        let val = std::str::from_utf8(&body[off..off + val_rel])
            .map_err(|_| "non-UTF-8 StartupMessage value")?;
        off += val_rel + 1;

        match key {
            "user" => {
                if user.is_some() {
                    return Err("duplicate user parameter in StartupMessage");
                }
                user = Some(val.to_owned());
            }
            "database" => {
                if database.is_some() {
                    return Err("duplicate database parameter in StartupMessage");
                }
                database = Some(val.to_owned());
            }
            "replication" => {
                if replication.is_some() {
                    return Err("duplicate replication parameter in StartupMessage");
                }
                replication = Some(parse_replication_param(val).ok_or_else(|| val.to_owned()));
            }
            _ => {}
        }
    }

    Err("missing StartupMessage terminator")
}

/// `None` if `val` is not a value of `replication`.
fn parse_replication_param(val: &str) -> Option<Option<ReplicationMode>> {
    if val.eq_ignore_ascii_case("true")
        || val.eq_ignore_ascii_case("on")
        || val.eq_ignore_ascii_case("yes")
        || val == "1"
    {
        Some(Some(ReplicationMode::Physical))
    } else if val.eq_ignore_ascii_case("database") {
        Some(Some(ReplicationMode::Database))
    } else if val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("no")
        || val == "0"
    {
        Some(None)
    } else {
        None
    }
}

/// Outcome of verifying whether an authenticated role may start a walsender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplPrivResult {
    Allowed,
    CannotLogin,
    Denied,
    Failed,
}

/// Verify that `username` holds `rolcanlogin && (rolsuper || rolreplication)` in
/// `pg_catalog.pg_roles`.
pub(crate) fn check_replication_privilege(
    engine: &Engine,
    username: &str,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<ReplPrivResult> {
    if username.is_empty() || username.contains('\0') {
        return Ok(ReplPrivResult::Denied);
    }
    if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Ok(ReplPrivResult::Failed);
    }

    let mut session = match open_admin(engine, "postgres", deadline, shutdown)? {
        Admin::Session(session) => session,
        Admin::NoLogin(roles) => {
            // No superuser may log in, so `username` is none. `pg_roles` is readable by every role
            // that may.
            if !roles.iter().any(|r| r.name == username && r.can_login) {
                return Ok(ReplPrivResult::CannotLogin);
            }
            let mut session = engine.open_session()?;
            let startup = build_startup_frame(username, "postgres", None, None);
            let reply = exchange_internal(&mut session, &startup, deadline, shutdown)?;
            if reply.is_none_or(|r| extract_pg_error(&r).is_some()) {
                return Ok(ReplPrivResult::Failed);
            }
            session
        }
        Admin::Failed => return Ok(ReplPrivResult::Failed),
    };

    let query = build_param_query_pipeline(
        "SELECT rolcanlogin, rolsuper, rolreplication FROM pg_catalog.pg_roles WHERE rolname = $1",
        &[username],
        1,
    );
    let rows = match query_rows(&mut session, &query, deadline, shutdown)? {
        Some(Ok(rows)) => rows,
        Some(Err(_)) | None => return Ok(ReplPrivResult::Failed),
    };
    let Some(row) = rows.first() else {
        return Ok(ReplPrivResult::Denied);
    };
    let [can_login, is_super, is_repl] = row.as_slice() else {
        return Ok(ReplPrivResult::Failed);
    };
    let holds = |cell: &Option<String>| cell.as_deref().is_some_and(parse_bool);
    Ok(if !holds(can_login) {
        ReplPrivResult::CannotLogin
    } else if holds(is_super) || holds(is_repl) {
        ReplPrivResult::Allowed
    } else {
        ReplPrivResult::Denied
    })
}

/// Timeline in the trailing `"BGRP"` section of a `BGDB0001` image, or 1 without one.
pub(crate) fn parse_bgrp_timeline(image: &[u8]) -> u32 {
    if image.len() < 44 || &image[0..8] != b"BGDB0001" {
        return 1;
    }
    timeline_in_tail(&image[40..]).unwrap_or(1)
}

/// Strictly parse the `"BGRP"` replication section in `tail`, the end of a `BGDB0001` image,
/// verifying exact end-of-body alignment before the trailing CRC32C checksum.
pub(crate) fn timeline_in_tail(tail: &[u8]) -> Option<u32> {
    let body = &tail[..tail.len().checked_sub(4)?];
    // Scan right-to-left for `"BGRP"` so table payloads containing the 4 bytes cannot spoof it,
    // and verify the entire section parses strictly to exact end-of-body.
    (0..body.len().checked_sub(21)?)
        .rev()
        .filter(|&pos| body[pos..].starts_with(b"BGRP"))
        .find_map(|pos| validate_bgrp_at(&body[pos + 4..]))
}

/// How far `engine` has written or replayed its WAL. `None` if nobody may ask.
pub(crate) fn query_wal_lsn(engine: &Engine) -> Result<Option<u64>> {
    let shutdown = AtomicBool::new(false);
    let deadline = deadline_after(Duration::from_secs(10));
    let Admin::Session(mut session) = open_admin(engine, "postgres", deadline, &shutdown)? else {
        return Ok(None);
    };
    let query = build_simple_query_frame(WAL_POSITION_SQL);
    Ok(query_rows(&mut session, &query, deadline, &shutdown)?
        .and_then(std::result::Result::ok)
        .and_then(|rows| first_lsn(&rows)))
}

/// How far the WAL was written, or replayed on a standby.
const WAL_POSITION_SQL: &str = "SELECT CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END";

fn first_lsn(rows: &[Vec<Option<String>>]) -> Option<u64> {
    parse_lsn_strict(rows.first()?.first()?.as_deref()?)
}

/// A row of `SELECT lsn, data`.
fn logical_row(row: Vec<Option<String>>) -> Option<LogicalRow> {
    let mut cells = row.into_iter();
    let lsn = parse_lsn_strict(cells.next()??.as_str())?;
    Some((lsn, cells.next()?.unwrap_or_default()))
}

fn validate_bgrp_at(tail: &[u8]) -> Option<u32> {
    // Minimum: ver(1) + timeline(4) + wal_lsn(8) + archived_lsn(8) + slot_count(1) = 22 bytes.
    if tail.len() < 22 || tail[0] != 1 {
        return None;
    }
    let timeline = u32::from_le_bytes(tail[1..5].try_into().ok()?);
    if timeline == 0 || timeline >= 0x7FFF_FFFF {
        return None;
    }
    let wal_lsn = u64::from_le_bytes(tail[5..13].try_into().ok()?);
    let archived_lsn = u64::from_le_bytes(tail[13..21].try_into().ok()?);
    if wal_lsn >= BLOOD_XID_LIMIT || archived_lsn > wal_lsn {
        return None;
    }
    let mut off = 21usize;
    let slot_count = read_leb128_u64(tail, &mut off)?;
    if slot_count > 256 {
        return None;
    }
    for _ in 0..slot_count {
        let name = read_bgrp_str(tail, &mut off)?;
        if name.is_empty() || name.len() > 63 {
            return None;
        }
        let plugin = read_bgrp_str(tail, &mut off)?;
        let stype = *tail.get(off)?;
        off += 1;
        if stype > 1 {
            return None;
        }
        let is_log = stype == 1;
        if is_log && plugin != "test_decoding" && plugin != "pgoutput" {
            return None;
        }
        if !is_log && !plugin.is_empty() {
            return None;
        }
        let db = read_bgrp_str(tail, &mut off)?;
        if is_log && db.is_empty() {
            return None;
        }
        if !is_log && !db.is_empty() {
            return None;
        }
        let restart_lsn = u64::from_le_bytes(tail.get(off..off + 8)?.try_into().ok()?);
        off += 8;
        let confirmed_lsn = u64::from_le_bytes(tail.get(off..off + 8)?.try_into().ok()?);
        off += 8;
        if restart_lsn >= BLOOD_XID_LIMIT || confirmed_lsn >= BLOOD_XID_LIMIT {
            return None;
        }
    }
    // Must end at end of body before the 4-byte CRC32C, or immediately before a known trailing
    // section from legacy pre-v0.6.0 images where BGCM/BGNS followed BGRP.
    let valid_end = off == tail.len()
        || matches!(
            tail.get(off..off + 4),
            Some(b"BGCM" | b"BGNS" | b"BGRL" | b"BGCL" | b"BGFD" | b"BG2P")
        );
    valid_end.then_some(timeline)
}

/// Generate a 64-bit PostgreSQL-style decimal cluster system identifier.
pub(crate) fn generate_system_id() -> io::Result<Arc<str>> {
    let mut bytes = [0u8; 8];
    csprng_bytes(&mut bytes)?;
    let id = (u64::from_be_bytes(bytes) & 0x3FFF_FFFF_FFFF_FFFF) | 0x4000_0000_0000_0000;
    Ok(Arc::from(id.to_string()))
}

// ---------------------------------------------------------------------------
// LSN & PostgreSQL Epoch Helpers
// ---------------------------------------------------------------------------

/// Format a 64-bit LSN in PostgreSQL's canonical uppercase `X/Y` hex format.
pub(crate) fn format_lsn(lsn: u64) -> String {
    format!("{:X}/{:X}", lsn >> 32, lsn & 0xFFFF_FFFF)
}

/// Strictly parse a PostgreSQL `X/Y` hexadecimal LSN (`1..=8` hex digits on each side).
pub(crate) fn parse_lsn_strict(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let (hi_s, lo_s) = s.split_once('/')?;
    if hi_s.is_empty()
        || hi_s.len() > 8
        || lo_s.is_empty()
        || lo_s.len() > 8
        || !hi_s.bytes().all(|b| b.is_ascii_hexdigit())
        || !lo_s.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let hi = u32::from_str_radix(hi_s, 16).ok()?;
    let lo = u32::from_str_radix(lo_s, 16).ok()?;
    Some((u64::from(hi) << 32) | u64::from(lo))
}

/// Current wall-clock timestamp in PostgreSQL epoch microseconds (since `2000-01-01T00:00:00Z`).
pub(crate) fn now_pg_micros() -> i64 {
    let unix_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    unix_us.saturating_sub(PG_EPOCH_UNIX_MICROS)
}

/// Walk concatenated Blood WAL v3 frames, enforcing strict monotonic `lsn > prev_lsn` starting
/// from `cursor_lsn`, and return the final frame's `lsn` (`offset 32`, LE).
fn scan_wal_v3_last_lsn(wal_bytes: &[u8], cursor_lsn: u64) -> Option<u64> {
    if wal_bytes.is_empty() {
        return None;
    }
    let mut at = 0usize;
    let mut prev_lsn = cursor_lsn;
    let mut last_lsn = None;
    while at < wal_bytes.len() {
        if wal_bytes.len() - at < WAL_V3_FRAME_MIN_BYTES {
            return None;
        }
        let flen = u32::from_le_bytes(wal_bytes[at..at + 4].try_into().ok()?) as usize;
        if flen < WAL_V3_FRAME_MIN_BYTES || flen > wal_bytes.len() - at {
            return None;
        }
        let lsn = u64::from_le_bytes(
            wal_bytes[at + WAL_V3_FRAME_LSN_OFFSET..at + WAL_V3_FRAME_LSN_OFFSET + 8]
                .try_into()
                .ok()?,
        );
        if lsn <= prev_lsn {
            return None;
        }
        prev_lsn = lsn;
        last_lsn = Some(lsn);
        at += flen;
    }
    last_lsn.filter(|&end| end > cursor_lsn)
}

// ---------------------------------------------------------------------------
// Walsender Wire Protocol Implementation
// ---------------------------------------------------------------------------

struct BufferedTransport<'a> {
    transport: &'a mut ClientTransport,
    rx_buf: Vec<u8>,
}

enum ClientFrame {
    Frame { tag: u8, body: Vec<u8> },
    Timeout,
    Eof,
    Error(&'static str),
}

impl<'a> BufferedTransport<'a> {
    fn new(transport: &'a mut ClientTransport) -> Self {
        Self {
            transport,
            rx_buf: Vec::with_capacity(4096),
        }
    }

    fn write_all_checked(&mut self, data: &[u8], shutdown: &AtomicBool) -> bool {
        self.transport
            .write_all_checked(data, shutdown, REPL_WRITE_STALL_LIMIT)
    }

    fn shutdown_write(&mut self) {
        self.transport.shutdown_write();
    }

    /// Let the client read a final error before the connection goes away.
    fn linger_close(&mut self) {
        self.transport.linger_close(deadline_after(LINGER_TIMEOUT));
    }

    fn try_pop_frame(&mut self, max_len: usize) -> Option<ClientFrame> {
        if self.rx_buf.len() < 5 {
            return None;
        }
        let tag = self.rx_buf[0];
        let len = u32::from_be_bytes([
            self.rx_buf[1],
            self.rx_buf[2],
            self.rx_buf[3],
            self.rx_buf[4],
        ]) as usize;
        if len < 4 || len > max_len {
            return Some(ClientFrame::Error("invalid frontend message length"));
        }
        let total = 1 + len;
        if self.rx_buf.len() < total {
            return None;
        }
        let body = self.rx_buf[5..total].to_vec();
        self.rx_buf.drain(..total);
        // L4: reclaim peak capacity once drained so one large message does not stick forever.
        if self.rx_buf.is_empty() && self.rx_buf.capacity() > 64 * 1024 {
            self.rx_buf.shrink_to(4096);
        }
        Some(ClientFrame::Frame { tag, body })
    }

    /// Poll for the next complete PG frontend message up to `wait` duration.
    fn next_frame(
        &mut self,
        max_len: usize,
        wait: Duration,
        shutdown: &AtomicBool,
    ) -> ClientFrame {
        if let Some(frame) = self.try_pop_frame(max_len) {
            return frame;
        }
        let deadline = deadline_after(wait);
        let mut tmp = [0u8; 4096];
        loop {
            if shutdown.load(Ordering::Acquire) {
                return ClientFrame::Eof;
            }
            if Instant::now() >= deadline {
                return ClientFrame::Timeout;
            }
            self.transport.set_read_deadline(Some(deadline));
            let res = self.transport.read(&mut tmp);
            self.transport.set_read_deadline(None);
            match res {
                Ok(0) => return ClientFrame::Eof,
                Ok(n) => {
                    self.rx_buf.extend_from_slice(&tmp[..n]);
                    if let Some(frame) = self.try_pop_frame(max_len) {
                        return frame;
                    }
                    if self.rx_buf.len() > max_len + 5 {
                        return ClientFrame::Error("frontend message exceeds maximum allowed size");
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    return ClientFrame::Timeout;
                }
                Err(_) => return ClientFrame::Eof,
            }
        }
    }
}

/// A session for catalog and slot queries on behalf of the admitted walsender `user`: with superuser
/// rights if any superuser may log in, and otherwise as `user` itself, which holds `REPLICATION`.
fn open_repl_session(
    engine: &Engine,
    user: &str,
    db: &str,
    shutdown: &AtomicBool,
) -> Result<Session> {
    let deadline = deadline_after(Duration::from_secs(5));
    match open_admin(engine, db, deadline, shutdown)? {
        Admin::Session(session) => return Ok(session),
        Admin::NoLogin(_) => {
            let mut session = engine.open_session()?;
            let startup = build_startup_frame(user, db, None, None);
            let reply = exchange_internal(&mut session, &startup, deadline, shutdown)?;
            if reply.is_some_and(|r| extract_pg_error(&r).is_none()) {
                return Ok(session);
            }
        }
        Admin::Failed => {}
    }
    Err(io::Error::other("failed to initialize internal replication session").into())
}

struct WalsenderState<'a> {
    io: BufferedTransport<'a>,
    engine: Engine,
    shutdown: &'a AtomicBool,
    mode: ReplicationMode,
    user: String,
    database: String,
    /// Privileged internal session for catalog & replication metadata queries after the walsender
    /// privilege gate succeeded. Always connects to `"postgres"` in Physical mode so unknown
    /// database names are never auto-created (M1).
    admin_session: Option<Session>,
    /// User-scoped internal SQL session (for `replication=database` normal SQL & COPY passthrough).
    sql_session: Option<Session>,
    /// Temporary replication slots created by this walsender, dropped on disconnect.
    temp_slots: Vec<String>,
}

impl<'a> WalsenderState<'a> {
    fn ensure_admin_session(&mut self) -> Result<&mut Session> {
        if self.admin_session.is_none() {
            // M1: Physical replication NEVER binds to or auto-creates `self.database`. In Database
            // mode, admission has checked that it exists.
            let db = match self.mode {
                ReplicationMode::Database if !self.database.is_empty() => &self.database,
                _ => "postgres",
            };
            let s = open_repl_session(&self.engine, &self.user, db, self.shutdown)?;
            self.admin_session = Some(s);
        }
        Ok(self.admin_session.as_mut().expect("admin session initialized"))
    }

    /// Open `sql_session` for `replication=database` and return its real `(pid, secret)`
    /// `BackendKeyData` so `CancelRequest` cancels queries running on this session (L3).
    fn init_sql_session(
        &mut self,
    ) -> Result<std::result::Result<(i32, i32), (String, String)>> {
        let mut s = self.engine.open_session()?;
        let db = if self.database.is_empty() {
            "postgres"
        } else {
            &self.database
        };
        let startup = build_startup_frame(&self.user, db, None, None);
        let deadline = deadline_after(Duration::from_secs(5));
        let Some(reply) = exchange_internal(&mut s, &startup, deadline, self.shutdown)? else {
            return Ok(Err((
                "XX000".to_owned(),
                "failed to initialize database session".to_owned(),
            )));
        };
        if let Some((code, msg)) = extract_pg_error(&reply) {
            return Ok(Err((code, msg)));
        }
        let bkd = extract_backend_key_data(&reply).unwrap_or_else(random_backend_key_data);
        self.sql_session = Some(s);
        Ok(Ok(bkd))
    }

    fn ensure_sql_session(
        &mut self,
    ) -> Result<std::result::Result<&mut Session, (String, String)>> {
        if self.sql_session.is_none()
            && let Err(e) = self.init_sql_session()?
        {
            return Ok(Err(e));
        }
        Ok(Ok(self.sql_session.as_mut().expect("sql session initialized")))
    }

    fn admin_simple_query(&mut self, sql: &str) -> Result<PgQueryOutcome> {
        let deadline = deadline_after(Duration::from_secs(10));
        let shutdown = self.shutdown;
        let frame = build_simple_query_frame(sql);
        let reply_opt = {
            let session = self.ensure_admin_session()?;
            exchange_internal(session, &frame, deadline, shutdown)?
        };
        let Some(reply) = reply_opt else {
            // H3: never reuse a session that timed out mid-response!
            self.admin_session = None;
            return Ok(Err((
                "XX000".to_owned(),
                "internal replication query timed out or aborted".to_owned(),
            )));
        };
        if let Some((code, msg)) = extract_pg_error(&reply) {
            return Ok(Err((code, msg)));
        }
        let rows = parse_data_rows(&reply).unwrap_or_default();
        Ok(Ok(rows))
    }

    fn admin_param_query(
        &mut self,
        sql: &str,
        params: &[&str],
        max_rows: u32,
    ) -> Result<PgQueryOutcome> {
        let deadline = deadline_after(Duration::from_secs(10));
        let shutdown = self.shutdown;
        let pipeline = build_param_query_pipeline(sql, params, max_rows);
        let reply_opt = {
            let session = self.ensure_admin_session()?;
            exchange_internal(session, &pipeline, deadline, shutdown)?
        };
        let Some(reply) = reply_opt else {
            // H3: never reuse a session that timed out mid-response!
            self.admin_session = None;
            return Ok(Err((
                "XX000".to_owned(),
                "internal replication query timed out or aborted".to_owned(),
            )));
        };
        if let Some((code, msg)) = extract_pg_error(&reply) {
            return Ok(Err((code, msg)));
        }
        let rows = parse_data_rows(&reply).unwrap_or_default();
        Ok(Ok(rows))
    }

    fn current_wal_lsn_str(&mut self) -> Result<String> {
        match self.admin_simple_query("SELECT pg_current_wal_lsn()")? {
            Ok(rows) => Ok(rows
                .first()
                .and_then(|r| r.first())
                .and_then(|v| v.clone())
                .unwrap_or_else(|| "0/0".to_owned())),
            Err(_) => Ok("0/0".to_owned()),
        }
    }

    fn send_error_and_ready(&mut self, sqlstate: &str, message: &str) -> bool {
        let mut out = build_error_response("ERROR", sqlstate, message);
        out.extend_from_slice(&ready_for_query_frame(b'I'));
        self.io.write_all_checked(&out, self.shutdown)
    }

    fn cleanup_temp_slots(&mut self) {
        let slots = std::mem::take(&mut self.temp_slots);
        if slots.is_empty() || self.engine.is_poisoned() {
            return;
        }
        for name in slots {
            let _ = self.admin_param_query("SELECT pg_drop_replication_slot($1)", &[&name], 0);
        }
    }
}

/// Serve a PostgreSQL Streaming Replication (`walsender`) connection after auth & privilege check.
pub(crate) fn run_walsender(
    transport: &mut ClientTransport,
    engine: Engine,
    shutdown: &AtomicBool,
    mode: ReplicationMode,
    user: &str,
    database: &str,
) {
    if shutdown.load(Ordering::Acquire) {
        return;
    }

    let mut state = WalsenderState {
        io: BufferedTransport::new(transport),
        engine,
        shutdown,
        mode,
        user: user.to_owned(),
        database: database.to_owned(),
        admin_session: None,
        sql_session: None,
        temp_slots: Vec::new(),
    };

    // L3: For `replication=database`, eagerly initialize `sql_session` and emit its real
    // `BackendKeyData` (pid, secret) so `CancelRequest` cancels active SQL queries.
    let bkd = match mode {
        ReplicationMode::Database => match state.init_sql_session() {
            Ok(Ok(bkd)) => bkd,
            Ok(Err((code, msg))) => {
                let err = build_error_response("FATAL", &code, &msg);
                let _ = state.io.write_all_checked(&err, shutdown);
                state.io.linger_close();
                return;
            }
            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
                shut_down_poisoned(shutdown, Some(&e));
                return;
            }
            Err(e) => {
                let err = build_error_response("FATAL", "XX000", &e.to_string());
                let _ = state.io.write_all_checked(&err, shutdown);
                state.io.linger_close();
                return;
            }
        },
        ReplicationMode::Physical => random_backend_key_data(),
    };

    // Send standard PG v3.0 startup handshake: AuthenticationOk + ParameterStatus +
    // BackendKeyData + ReadyForQuery('I').
    let handshake = build_walsender_handshake(bkd);
    if !state.io.write_all_checked(&handshake, shutdown) {
        return;
    }

    let mut clean_close = false;
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if state.engine.is_poisoned() {
            shut_down_poisoned(shutdown, None);
            break;
        }

        match state
            .io
            .next_frame(MAX_WALSENDER_MSG_BYTES, WALSENDER_CMD_POLL, shutdown)
        {
            ClientFrame::Timeout => continue,
            ClientFrame::Eof => {
                clean_close = true;
                break;
            }
            ClientFrame::Error(msg) => {
                let err = build_error_response("FATAL", "08P01", msg);
                let _ = state.io.write_all_checked(&err, shutdown);
                state.io.linger_close();
                break;
            }
            ClientFrame::Frame { tag: b'X', .. } => {
                clean_close = true;
                break;
            }
            ClientFrame::Frame { tag: b'Q', body } => {
                let Some(sql) = extract_cstr_body(&body) else {
                    if !state.send_error_and_ready("08P01", "malformed Simple Query message") {
                        break;
                    }
                    continue;
                };
                match handle_walsender_query(&mut state, sql, &body) {
                    Ok(WalsenderStep::Continue) => {}
                    Ok(WalsenderStep::Terminate) => {
                        clean_close = true;
                        break;
                    }
                    Ok(WalsenderStep::Abort) => break,
                    Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
                        shut_down_poisoned(shutdown, Some(&e));
                        break;
                    }
                    Err(e) => {
                        let _ = state.send_error_and_ready("XX000", &e.to_string());
                        break;
                    }
                }
            }
            // L3: Forward Extended Query AND COPY FROM STDIN frames to `sql_session` in Database mode.
            ClientFrame::Frame { tag, body }
                if state.mode == ReplicationMode::Database
                    && matches!(
                        tag,
                        b'P' | b'B' | b'D' | b'E' | b'C' | b'H' | b'S' | b'd' | b'c' | b'f'
                    ) =>
            {
                let mut raw = Vec::with_capacity(5 + body.len());
                raw.push(tag);
                raw.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
                raw.extend_from_slice(&body);
                match forward_sql_bytes(&mut state, &raw) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
                        shut_down_poisoned(shutdown, Some(&e));
                        break;
                    }
                    Err(_) => break,
                }
            }
            ClientFrame::Frame { .. } => {
                let err = build_error_response(
                    "FATAL",
                    "08P01",
                    "unsupported frontend message in replication connection",
                );
                let _ = state.io.write_all_checked(&err, shutdown);
                state.io.linger_close();
                break;
            }
        }
    }

    state.cleanup_temp_slots();
    if clean_close && !shutdown.load(Ordering::Acquire) {
        state.io.shutdown_write();
    }
}

enum WalsenderStep {
    Continue,
    Terminate,
    Abort,
}

fn handle_walsender_query(
    state: &mut WalsenderState<'_>,
    sql: &str,
    raw_query_body: &[u8],
) -> Result<WalsenderStep> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        let mut out = encode_frame(b'I', &[]);
        out.extend_from_slice(&ready_for_query_frame(b'I'));
        return Ok(if state.io.write_all_checked(&out, state.shutdown) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    }

    let tokens = match tokenize_repl_cmd(trimmed) {
        Ok(t) => t,
        Err(msg) => {
            if state.mode == ReplicationMode::Database {
                let mut raw = Vec::with_capacity(5 + raw_query_body.len());
                raw.push(b'Q');
                raw.extend_from_slice(&((raw_query_body.len() + 4) as u32).to_be_bytes());
                raw.extend_from_slice(raw_query_body);
                return Ok(if forward_sql_bytes(state, &raw)? {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                });
            }
            return Ok(if state.send_error_and_ready("42601", msg) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
    };

    let first_kw = match tokens.first() {
        Some(ReplToken::Word(w)) => w.to_ascii_uppercase(),
        _ => String::new(),
    };

    match first_kw.as_str() {
        "IDENTIFY_SYSTEM" => handle_identify_system(state, &tokens),
        "TIMELINE_HISTORY" => handle_timeline_history(state, &tokens),
        "CREATE_REPLICATION_SLOT" => handle_create_slot(state, &tokens),
        "DROP_REPLICATION_SLOT" => handle_drop_slot(state, &tokens),
        "START_REPLICATION" => handle_start_replication(state, &tokens),
        _ => {
            if state.mode == ReplicationMode::Database {
                let mut raw = Vec::with_capacity(5 + raw_query_body.len());
                raw.push(b'Q');
                raw.extend_from_slice(&((raw_query_body.len() + 4) as u32).to_be_bytes());
                raw.extend_from_slice(raw_query_body);
                Ok(if forward_sql_bytes(state, &raw)? {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                })
            } else {
                Ok(
                    if state.send_error_and_ready(
                        "42601",
                        "cannot execute SQL queries in physical replication mode",
                    ) {
                        WalsenderStep::Continue
                    } else {
                        WalsenderStep::Abort
                    },
                )
            }
        }
    }
}

fn forward_sql_bytes(state: &mut WalsenderState<'_>, raw_frame: &[u8]) -> Result<bool> {
    let shutdown = state.shutdown;
    let session = match state.ensure_sql_session()? {
        Ok(s) => s,
        Err((code, msg)) => return Ok(state.send_error_and_ready(&code, &msg)),
    };
    let mut input = raw_frame;
    let mut tx = vec![0u8; 8192];
    loop {
        match session.feed(input, &mut tx)? {
            FeedStatus::Ok(written) => {
                if written > 0 && !state.io.write_all_checked(&tx[..written], shutdown) {
                    return Ok(false);
                }
                return Ok(true);
            }
            FeedStatus::NeedMore => return Ok(true),
            FeedStatus::WouldBlock => {
                input = &[];
                if shutdown.load(Ordering::Acquire) {
                    return Ok(false);
                }
                thread::sleep(Duration::from_millis(1));
            }
            FeedStatus::Terminated => {
                // The session's last words: why it ended.
                let output = &tx[..session.last_written()];
                let error = final_error_as_fatal(output);
                let sent = state
                    .io
                    .write_all_checked(error.as_deref().unwrap_or(output), shutdown);
                if sent && error.is_some() {
                    state.io.linger_close();
                }
                return Ok(false);
            }
        }
    }
}

fn handle_identify_system(
    state: &mut WalsenderState<'_>,
    tokens: &[ReplToken],
) -> Result<WalsenderStep> {
    if tokens.len() != 1 {
        return Ok(
            if state.send_error_and_ready("42601", "syntax error in IDENTIFY_SYSTEM") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    }
    let system_id = match state.engine.system_id() {
        Ok(id) => id,
        Err(e) => {
            return Ok(if state.send_error_and_ready("57P03", &e.to_string()) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
    };
    let xlogpos = state.current_wal_lsn_str()?;
    let timeline = state.engine.settled_timeline().to_string();
    let dbname = match state.mode {
        ReplicationMode::Physical => None,
        ReplicationMode::Database => Some(state.database.as_str()),
    };
    let mut out = build_row_description(&[
        ("systemid", PG_OID_TEXT, -1),
        ("timeline", PG_OID_INT4, 4),
        ("xlogpos", PG_OID_TEXT, -1),
        ("dbname", PG_OID_TEXT, -1),
    ]);
    out.extend_from_slice(&build_data_row(&[
        Some(system_id.as_ref()),
        Some(timeline.as_str()),
        Some(xlogpos.as_str()),
        dbname,
    ]));
    out.extend_from_slice(&command_complete_frame("IDENTIFY_SYSTEM"));
    out.extend_from_slice(&ready_for_query_frame(b'I'));
    Ok(if state.io.write_all_checked(&out, state.shutdown) {
        WalsenderStep::Continue
    } else {
        WalsenderStep::Abort
    })
}

fn handle_timeline_history(
    state: &mut WalsenderState<'_>,
    tokens: &[ReplToken],
) -> Result<WalsenderStep> {
    if tokens.len() != 2 {
        return Ok(
            if state.send_error_and_ready("42601", "syntax error in TIMELINE_HISTORY") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    }
    let Some(tli) = tokens[1]
        .as_word()
        .and_then(|w| w.parse::<u32>().ok())
        .filter(|&v| v > 0)
    else {
        return Ok(
            if state.send_error_and_ready("42601", "invalid timeline ID in TIMELINE_HISTORY") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    };
    let cur_tli = state.engine.settled_timeline();
    // L4: Timeline 1 has no history file (58P01); promoted/PITR timelines 2..=cur_tli return
    // standard PG 2-column history content (`filename`, `content`).
    if tli >= 2 && tli <= cur_tli {
        let filename = format!("{tli:08X}.history");
        let history = state.engine.history();
        let mut content = String::new();
        for prev in 1..tli {
            // 0/0 if nobody knows, as for timelines from before this was recorded.
            let lsn = history.iter().find(|(tl, _)| *tl == prev).map_or(0, |(_, lsn)| *lsn);
            let _ = writeln!(content, "{prev}\t{}\tpromoted", format_lsn(lsn));
        }
        let mut out = build_row_description(&[
            ("filename", PG_OID_TEXT, -1),
            ("content", PG_OID_TEXT, -1),
        ]);
        out.extend_from_slice(&build_data_row(&[
            Some(filename.as_str()),
            Some(content.as_str()),
        ]));
        out.extend_from_slice(&command_complete_frame("TIMELINE_HISTORY"));
        out.extend_from_slice(&ready_for_query_frame(b'I'));
        return Ok(if state.io.write_all_checked(&out, state.shutdown) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    }

    let msg = format!(
        "could not open file \"{tli:08X}.history\": No such file or directory"
    );
    Ok(if state.send_error_and_ready("58P01", &msg) {
        WalsenderStep::Continue
    } else {
        WalsenderStep::Abort
    })
}

fn handle_create_slot(
    state: &mut WalsenderState<'_>,
    tokens: &[ReplToken],
) -> Result<WalsenderStep> {
    // CREATE_REPLICATION_SLOT <name> [TEMPORARY] {PHYSICAL | LOGICAL <plugin>} [options]
    if tokens.len() < 3 {
        return Ok(
            if state.send_error_and_ready("42601", "syntax error in CREATE_REPLICATION_SLOT") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    }
    let Some(slot_name) = tokens[1].as_ident() else {
        return Ok(
            if state.send_error_and_ready("42601", "expected slot name in CREATE_REPLICATION_SLOT")
            {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    };
    if slot_name.is_empty() || slot_name.len() > 63 || slot_name.contains('\0') {
        return Ok(
            if state.send_error_and_ready("22023", "invalid replication slot name") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    }

    let mut idx = 2usize;
    let mut temporary = false;
    if tokens
        .get(idx)
        .and_then(ReplToken::as_word)
        .is_some_and(|w| w.eq_ignore_ascii_case("TEMPORARY"))
    {
        temporary = true;
        idx += 1;
    }

    let Some(kind) = tokens.get(idx).and_then(ReplToken::as_word) else {
        return Ok(if state.send_error_and_ready(
            "42601",
            "expected PHYSICAL or LOGICAL in CREATE_REPLICATION_SLOT",
        ) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    };
    idx += 1;

    let (is_logical, plugin) = if kind.eq_ignore_ascii_case("PHYSICAL") {
        (false, None)
    } else if kind.eq_ignore_ascii_case("LOGICAL") {
        // M1: Logical slot creation requires a database connection (`replication=database`).
        if state.mode == ReplicationMode::Physical {
            return Ok(if state.send_error_and_ready(
                "0A000",
                "logical decoding requires a database connection",
            ) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
        let Some(p) = tokens.get(idx).and_then(ReplToken::as_ident) else {
            return Ok(if state.send_error_and_ready(
                "42601",
                "expected output plugin name after LOGICAL",
            ) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        };
        idx += 1;
        if p.is_empty() || p.contains('\0') {
            return Ok(
                if state.send_error_and_ready("22023", "invalid output plugin name") {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                },
            );
        }
        (true, Some(p.to_owned()))
    } else {
        return Ok(if state.send_error_and_ready(
            "42601",
            "expected PHYSICAL or LOGICAL in CREATE_REPLICATION_SLOT",
        ) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    };

    // M2: Strictly validate trailing options in CREATE_REPLICATION_SLOT.
    if let Err((code, msg)) = validate_create_slot_options(&tokens[idx..], is_logical) {
        return Ok(if state.send_error_and_ready(code, msg) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    }

    let res = if is_logical {
        let p = plugin.as_deref().unwrap_or("");
        state.admin_param_query(
            "SELECT slot_name, lsn FROM pg_create_logical_replication_slot($1, $2)",
            &[slot_name, p],
            1,
        )?
    } else {
        state.admin_param_query(
            "SELECT slot_name, lsn FROM pg_create_physical_replication_slot($1)",
            &[slot_name],
            1,
        )?
    };

    let rows = match res {
        Ok(r) => r,
        Err((code, msg)) => {
            return Ok(if state.send_error_and_ready(&code, &msg) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
    };

    let created_name = rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.as_deref())
        .unwrap_or(slot_name);
    let consistent_point = rows
        .first()
        .and_then(|r| r.get(1))
        .and_then(|v| v.as_deref())
        .unwrap_or("0/0");

    if temporary {
        state.temp_slots.push(created_name.to_owned());
    }

    let mut out = build_row_description(&[
        ("slot_name", PG_OID_TEXT, -1),
        ("consistent_point", PG_OID_TEXT, -1),
        ("snapshot_name", PG_OID_TEXT, -1),
        ("output_plugin", PG_OID_TEXT, -1),
    ]);
    out.extend_from_slice(&build_data_row(&[
        Some(created_name),
        Some(consistent_point),
        None,
        plugin.as_deref(),
    ]));
    out.extend_from_slice(&command_complete_frame("CREATE_REPLICATION_SLOT"));
    out.extend_from_slice(&ready_for_query_frame(b'I'));
    Ok(if state.io.write_all_checked(&out, state.shutdown) {
        WalsenderStep::Continue
    } else {
        WalsenderStep::Abort
    })
}

fn validate_create_slot_options(
    rest: &[ReplToken],
    is_logical: bool,
) -> std::result::Result<(), (&'static str, &'static str)> {
    if rest.is_empty() {
        return Ok(());
    }
    if rest[0] == ReplToken::LParen {
        return validate_parenthesized_options(rest, |opt| {
            if is_logical {
                opt.eq_ignore_ascii_case("SNAPSHOT")
                    || opt.eq_ignore_ascii_case("TWO_PHASE")
                    || opt.eq_ignore_ascii_case("FAILOVER")
            } else {
                opt.eq_ignore_ascii_case("RESERVE_WAL")
            }
        });
    }
    for tok in rest {
        let Some(w) = tok.as_word() else {
            return Err(("42601", "unexpected option token in CREATE_REPLICATION_SLOT"));
        };
        let allowed = if is_logical {
            w.eq_ignore_ascii_case("EXPORT_SNAPSHOT")
                || w.eq_ignore_ascii_case("NOEXPORT_SNAPSHOT")
                || w.eq_ignore_ascii_case("USE_SNAPSHOT")
                || w.eq_ignore_ascii_case("TWO_PHASE")
        } else {
            w.eq_ignore_ascii_case("RESERVE_WAL")
        };
        if !allowed {
            return Err(("42601", "unsupported option in CREATE_REPLICATION_SLOT"));
        }
    }
    Ok(())
}

fn validate_parenthesized_options(
    tokens: &[ReplToken],
    allow_key: impl Fn(&str) -> bool,
) -> std::result::Result<(), (&'static str, &'static str)> {
    if tokens.len() < 2 || tokens.first() != Some(&ReplToken::LParen) {
        return Err(("42601", "expected parenthesized option list"));
    }
    if tokens.last() != Some(&ReplToken::RParen) {
        return Err(("42601", "unexpected tokens after option list"));
    }
    let inner = &tokens[1..tokens.len() - 1];
    if inner.is_empty() {
        return Ok(());
    }
    let mut i = 0usize;
    while i < inner.len() {
        let Some(key) = inner[i].as_ident() else {
            return Err(("42601", "expected option name in option list"));
        };
        if !allow_key(key) {
            return Err(("42601", "unsupported replication option"));
        }
        i += 1;
        if i < inner.len() && inner[i] != ReplToken::Comma {
            match &inner[i] {
                ReplToken::QuotedLit(_) | ReplToken::Word(_) => i += 1,
                _ => return Err(("42601", "invalid option value in option list")),
            }
        }
        if i < inner.len() {
            if inner[i] != ReplToken::Comma || i + 1 == inner.len() {
                return Err(("42601", "malformed comma separator in option list"));
            }
            i += 1;
        }
    }
    Ok(())
}

fn handle_drop_slot(
    state: &mut WalsenderState<'_>,
    tokens: &[ReplToken],
) -> Result<WalsenderStep> {
    // DROP_REPLICATION_SLOT <name> [WAIT]
    if tokens.len() < 2 || tokens.len() > 3 {
        return Ok(
            if state.send_error_and_ready("42601", "syntax error in DROP_REPLICATION_SLOT") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    }
    let Some(slot_name) = tokens[1].as_ident() else {
        return Ok(
            if state.send_error_and_ready("42601", "expected slot name in DROP_REPLICATION_SLOT") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    };
    if let Some(opt) = tokens.get(2)
        && !opt
            .as_word()
            .is_some_and(|w| w.eq_ignore_ascii_case("WAIT"))
    {
        return Ok(
            if state.send_error_and_ready("42601", "unexpected option in DROP_REPLICATION_SLOT") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    }

    match state.admin_param_query("SELECT pg_drop_replication_slot($1)", &[slot_name], 1)? {
        Ok(_) => {
            state.temp_slots.retain(|s| s != slot_name);
            let mut out = command_complete_frame("DROP_REPLICATION_SLOT");
            out.extend_from_slice(&ready_for_query_frame(b'I'));
            Ok(if state.io.write_all_checked(&out, state.shutdown) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            })
        }
        Err((code, msg)) => Ok(if state.send_error_and_ready(&code, &msg) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        }),
    }
}

fn handle_start_replication(
    state: &mut WalsenderState<'_>,
    tokens: &[ReplToken],
) -> Result<WalsenderStep> {
    // Physical: START_REPLICATION [SLOT <name>] [PHYSICAL] <X/Y> [TIMELINE <tli>]
    // Logical:  START_REPLICATION SLOT <name> LOGICAL <X/Y> [(options...)]
    let mut idx = 1usize;
    let mut slot_name: Option<String> = None;

    if tokens
        .get(idx)
        .and_then(ReplToken::as_word)
        .is_some_and(|w| w.eq_ignore_ascii_case("SLOT"))
    {
        idx += 1;
        let Some(name) = tokens.get(idx).and_then(ReplToken::as_ident) else {
            return Ok(if state.send_error_and_ready(
                "42601",
                "expected slot name after SLOT in START_REPLICATION",
            ) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        };
        slot_name = Some(name.to_owned());
        idx += 1;
    }

    let mut is_logical = false;
    if let Some(kw) = tokens.get(idx).and_then(ReplToken::as_word) {
        if kw.eq_ignore_ascii_case("LOGICAL") {
            is_logical = true;
            idx += 1;
        } else if kw.eq_ignore_ascii_case("PHYSICAL") {
            idx += 1;
        }
    }

    let Some(lsn_tok) = tokens.get(idx).and_then(ReplToken::as_word) else {
        return Ok(
            if state.send_error_and_ready("42601", "expected WAL LSN in START_REPLICATION") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            },
        );
    };
    let Some(start_lsn) = parse_lsn_strict(lsn_tok) else {
        return Ok(if state.send_error_and_ready(
            "22P02",
            &format!("invalid input syntax for type pg_lsn: \"{lsn_tok}\""),
        ) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    };
    idx += 1;

    if is_logical {
        if state.mode == ReplicationMode::Physical {
            return Ok(if state.send_error_and_ready(
                "0A000",
                "logical decoding requires a database connection",
            ) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
        let Some(slot) = slot_name else {
            return Ok(if state.send_error_and_ready(
                "42601",
                "START_REPLICATION LOGICAL requires a SLOT name",
            ) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        };
        // M2: Validate trailing options for logical replication cleanly.
        if idx < tokens.len()
            && let Err((code, msg)) = validate_parenthesized_options(&tokens[idx..], |k| !k.is_empty())
        {
            return Ok(if state.send_error_and_ready(code, msg) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
        return run_logical_streaming(state, &slot, start_lsn);
    }

    // Optional TIMELINE <tli> for physical replication
    let cur_tli = state.engine.settled_timeline();
    if let Some(tok) = tokens.get(idx) {
        if tok
            .as_word()
            .is_some_and(|w| w.eq_ignore_ascii_case("TIMELINE"))
        {
            idx += 1;
            let Some(tli) = tokens
                .get(idx)
                .and_then(ReplToken::as_word)
                .and_then(|w| w.parse::<u32>().ok())
                .filter(|&v| v > 0)
            else {
                return Ok(if state.send_error_and_ready(
                    "42601",
                    "invalid TIMELINE value in START_REPLICATION",
                ) {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                });
            };
            idx += 1;
            if tli != cur_tli {
                return Ok(if state.send_error_and_ready(
                    "22023",
                    &format!("requested timeline {tli} does not match current timeline {cur_tli}"),
                ) {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                });
            }
        }
        if idx != tokens.len() {
            return Ok(if state.send_error_and_ready(
                "42601",
                "unexpected trailing tokens in START_REPLICATION",
            ) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
    }

    // M2: Reject starting LSN strictly ahead of primary's current WAL LSN (`22023`).
    let cur_lsn_str = state.current_wal_lsn_str()?;
    let cur_lsn = parse_lsn_strict(&cur_lsn_str).unwrap_or(0);
    if start_lsn > cur_lsn {
        return Ok(if state.send_error_and_ready(
            "22023",
            &format!(
                "requested starting LSN {} is ahead of current WAL LSN {}",
                format_lsn(start_lsn),
                format_lsn(cur_lsn)
            ),
        ) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    }

    // Verify and acquire physical slot if requested (held until the streaming session ends).
    let _phys_slot_sess = if let Some(ref slot) = slot_name {
        match verify_slot_type(state, slot, "physical")? {
            Ok(_) => {}
            Err((code, msg)) => {
                return Ok(if state.send_error_and_ready(&code, &msg) {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                });
            }
        }
        let mut sess = match open_repl_session(
            &state.engine,
            &state.user,
            &state.database,
            state.shutdown,
        ) {
            Ok(session) => session,
            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => return Err(e),
            Err(_) => {
                return Ok(if state.send_error_and_ready(
                    "XX000",
                    "failed to open physical replication slot session",
                ) {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                });
            }
        };
        let acq = build_param_query_pipeline("SELECT bg_replication_slot_acquire($1)", &[slot], 1);
        let Some(reply) = exchange_internal(
            &mut sess,
            &acq,
            deadline_after(Duration::from_secs(10)),
            state.shutdown,
        )? else {
            return Ok(if state.send_error_and_ready("XX000", "timed out acquiring replication slot") {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        };
        if let Some((code, msg)) = extract_pg_error(&reply) {
            return Ok(if state.send_error_and_ready(&code, &msg) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
        Some(sess)
    } else {
        None
    };

    run_physical_streaming(state, start_lsn, cur_tli)
}

/// Verify a replication slot exists with the expected `slot_type` (`"physical"` or `"logical"`).
/// Returns the slot's database name (if logical) on success.
fn verify_slot_type(
    state: &mut WalsenderState<'_>,
    slot_name: &str,
    expected_type: &str,
) -> Result<std::result::Result<Option<String>, (String, String)>> {
    let rows = match state.admin_param_query(
        "SELECT slot_type, database FROM pg_catalog.pg_replication_slots WHERE slot_name = $1",
        &[slot_name],
        1,
    )? {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let Some(row) = rows.first() else {
        return Ok(Err((
            "42704".to_owned(),
            format!("replication slot \"{slot_name}\" does not exist"),
        )));
    };
    let slot_type = row.first().and_then(|v| v.as_deref()).unwrap_or("");
    if slot_type != expected_type {
        return Ok(Err((
            "42809".to_owned(),
            format!("replication slot \"{slot_name}\" is not a {expected_type} replication slot"),
        )));
    }
    let db = row.get(1).and_then(|v| v.clone());
    Ok(Ok(db))
}

fn run_physical_streaming(
    state: &mut WalsenderState<'_>,
    start_lsn: u64,
    timeline: u32,
) -> Result<WalsenderStep> {
    if !state
        .io
        .write_all_checked(&copy_both_response_frame(), state.shutdown)
    {
        return Ok(WalsenderStep::Abort);
    }

    let mut cursor_lsn = start_lsn;
    let mut last_keepalive = Instant::now();

    loop {
        if state.shutdown.load(Ordering::Acquire) {
            return Ok(WalsenderStep::Abort);
        }
        if state.engine.is_poisoned() {
            shut_down_poisoned(state.shutdown, None);
            return Ok(WalsenderStep::Abort);
        }

        // Poll Blood for committed WAL v3 frames after `cursor_lsn`.
        let mut sent_wal = false;
        let wal = state.engine.wal_read_since(cursor_lsn);
        // After a promotion, which may have been before that, the client has to look up how the
        // timelines connect and ask for the new one.
        if state.engine.settled_timeline() != timeline {
            return Ok(end_physical_stream(state));
        }
        match wal {
            Ok(wal_bytes) if !wal_bytes.is_empty() => {
                let Some(wal_end) = scan_wal_v3_last_lsn(&wal_bytes, cursor_lsn) else {
                    let _ = state.send_error_and_ready(
                        "XX001",
                        "corrupt or non-monotonic WAL v3 frame header encountered while streaming",
                    );
                    return Ok(WalsenderStep::Abort);
                };
                let frame = build_xlog_data_frame(cursor_lsn, wal_end, now_pg_micros(), &wal_bytes);
                if !state.io.write_all_checked(&frame, state.shutdown) {
                    return Ok(WalsenderStep::Abort);
                }
                cursor_lsn = wal_end;
                last_keepalive = Instant::now();
                sent_wal = true;
            }
            Ok(_) => {}
            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => return Err(e),
            Err(e) => {
                let _ = state.send_error_and_ready(
                    "58030",
                    &format!("failed to read WAL stream at {}: {e}", format_lsn(cursor_lsn)),
                );
                return Ok(WalsenderStep::Continue);
            }
        }

        if last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            let ka = build_keepalive_frame(cursor_lsn, now_pg_micros(), false);
            if !state.io.write_all_checked(&ka, state.shutdown) {
                return Ok(WalsenderStep::Abort);
            }
            last_keepalive = Instant::now();
        }

        let wait = if sent_wal {
            Duration::from_millis(1)
        } else {
            WALSENDER_IDLE_POLL
        };
        match state
            .io
            .next_frame(MAX_WALSENDER_MSG_BYTES, wait, state.shutdown)
        {
            ClientFrame::Timeout => {}
            ClientFrame::Eof => return Ok(WalsenderStep::Terminate),
            ClientFrame::Error(_) => return Ok(WalsenderStep::Abort),
            ClientFrame::Frame { tag: b'X', .. } => return Ok(WalsenderStep::Terminate),
            ClientFrame::Frame { tag: b'c', .. } => {
                let mut out = copy_done_frame();
                out.extend_from_slice(&command_complete_frame("START_REPLICATION"));
                out.extend_from_slice(&ready_for_query_frame(b'I'));
                return Ok(if state.io.write_all_checked(&out, state.shutdown) {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                });
            }
            ClientFrame::Frame { tag: b'd', body } => {
                let Some(_flush_lsn) =
                    handle_standby_copy_data(&mut state.io, &body, cursor_lsn, state.shutdown)
                else {
                    return Ok(WalsenderStep::Abort);
                };
                if body.len() == 34 && body[0] == b'r' && body[33] != 0 {
                    last_keepalive = Instant::now();
                }
            }
            ClientFrame::Frame { .. } => {}
        }
    }
}

/// End a stream on a timeline that is over.
fn end_physical_stream(state: &mut WalsenderState<'_>) -> WalsenderStep {
    if !state.io.write_all_checked(&copy_done_frame(), state.shutdown) {
        return WalsenderStep::Abort;
    }
    let deadline = deadline_after(REPL_WRITE_STALL_LIMIT);
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        match state.io.next_frame(MAX_WALSENDER_MSG_BYTES, wait, state.shutdown) {
            ClientFrame::Frame { tag: b'c', .. } => break,
            ClientFrame::Frame { tag: b'X', .. } | ClientFrame::Eof => {
                return WalsenderStep::Terminate;
            }
            ClientFrame::Frame { .. } => {}
            ClientFrame::Timeout | ClientFrame::Error(_) => return WalsenderStep::Abort,
        }
    }
    let mut out = command_complete_frame("START_REPLICATION");
    out.extend_from_slice(&ready_for_query_frame(b'I'));
    if state.io.write_all_checked(&out, state.shutdown) {
        WalsenderStep::Continue
    } else {
        WalsenderStep::Abort
    }
}

/// One change of a logical slot: the commit LSN of its transaction, and the decoded text.
type LogicalRow = (u64, String);

/// What a logical walsender has done with the changes of its slot.
///
/// Changes stay in the slot until the client acknowledges them, so every peek returns those that
/// were sent already again. They are told apart by LSN and not by counting them: another consumer
/// or the size limit of the slot may have removed some meanwhile. All changes of a transaction
/// have the LSN of its commit, which is why an LSN is only ever sent, and may only be
/// acknowledged, as a whole.
struct LogicalCursor {
    /// The client has everything before this and does not want it again.
    start_lsn: u64,
    /// All changes up to this LSN were sent or skipped.
    done_lsn: u64,
    confirmed_lsn: u64,
    /// How many rows to peek at.
    limit: usize,
}

impl LogicalCursor {
    fn new(start_lsn: u64) -> Self {
        Self {
            start_lsn,
            done_lsn: 0,
            confirmed_lsn: 0,
            limit: LOGICAL_STREAM_BATCH_ROWS,
        }
    }

    /// The changes to send now out of `rows`, which a peek at `self.limit` rows returned, and
    /// whether the slot has more.
    fn take(&mut self, mut rows: Vec<LogicalRow>) -> (Vec<LogicalRow>, bool) {
        let seen = rows.len();
        let more = seen >= self.limit;
        if more {
            // The limit may have cut off the last transaction. Leave it for the next peek.
            let last = rows.last().map_or(0, |row| row.0);
            while rows.last().is_some_and(|row| row.0 == last) {
                rows.pop();
            }
        }
        // Growing in proportion keeps the cost of peeking at the same changes again linear, and
        // gets past a transaction of any size.
        self.limit = (seen * 2 + LOGICAL_STREAM_BATCH_ROWS).min(i32::MAX as usize);
        let done = self.done_lsn;
        if let Some(row) = rows.last() {
            self.done_lsn = done.max(row.0);
        }
        rows.retain(|row| row.0 > done && row.0 >= self.start_lsn);
        (rows, more)
    }

    /// Where the client is told the stream is.
    fn position(&self) -> u64 {
        self.done_lsn.max(self.start_lsn)
    }

    /// How far to advance the slot now that the client has flushed up to `flush_lsn`: never past
    /// changes it has not been sent.
    fn acknowledge(&self, flush_lsn: u64) -> Option<u64> {
        let lsn = flush_lsn.min(self.done_lsn);
        (lsn > self.confirmed_lsn).then_some(lsn)
    }
}

/// Stream the changes of a logical slot, whole transactions at a time and without waiting for
/// acknowledgements, as PostgreSQL does. What limits a fast stream is how fast the client reads.
///
/// The slot advances only when the client reports in a Standby Status Update (`'r'`) that it has
/// flushed something, so that whatever it has not is sent again after a disconnect. The stream
/// ends if the slot does not answer in time, because its session cannot be used afterwards.
fn run_logical_streaming(
    state: &mut WalsenderState<'_>,
    slot_name: &str,
    start_lsn: u64,
) -> Result<WalsenderStep> {
    let slot_db = match verify_slot_type(state, slot_name, "logical")? {
        Ok(db) => db.unwrap_or_else(|| "postgres".to_owned()),
        Err((code, msg)) => {
            return Ok(if state.send_error_and_ready(&code, &msg) {
                WalsenderStep::Continue
            } else {
                WalsenderStep::Abort
            });
        }
    };
    if state.mode == ReplicationMode::Database && slot_db != state.database {
        return Ok(if state.send_error_and_ready(
            "55000",
            &format!(
                "logical replication slot \"{slot_name}\" cannot be accessed from database \"{}\"",
                state.database
            ),
        ) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    }

    // Open a dedicated internal session connected to `slot_db` so logical changes match the slot's DB.
    let mut slot_sess =
        match open_repl_session(&state.engine, &state.user, &slot_db, state.shutdown) {
            Ok(session) => session,
            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => return Err(e),
            Err(_) => {
                return Ok(if state.send_error_and_ready(
                    "XX000",
                    "failed to open logical replication database session",
                ) {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                });
            }
        };

    // Mark the slot active in the engine for the lifetime of `slot_sess` (`55006` if already active).
    let acquire =
        build_param_query_pipeline("SELECT bg_replication_slot_acquire($1)", &[slot_name], 1);
    let Some(acq_reply) = exchange_internal(
        &mut slot_sess,
        &acquire,
        deadline_after(Duration::from_secs(10)),
        state.shutdown,
    )? else {
        return Ok(if state.send_error_and_ready("XX000", "timed out acquiring logical replication slot") {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    };
    if let Some((code, msg)) = extract_pg_error(&acq_reply) {
        return Ok(if state.send_error_and_ready(&code, &msg) {
            WalsenderStep::Continue
        } else {
            WalsenderStep::Abort
        });
    }

    if !state
        .io
        .write_all_checked(&copy_both_response_frame(), state.shutdown)
    {
        return Ok(WalsenderStep::Abort);
    }

    let mut cursor = LogicalCursor::new(start_lsn);
    let mut last_keepalive = Instant::now();
    // The position of the WAL before the last peek that returned everything, and its time.
    let mut peeked: Option<(u64, Instant)> = None;

    loop {
        if state.shutdown.load(Ordering::Acquire) {
            return Ok(WalsenderStep::Abort);
        }
        if state.engine.is_poisoned() {
            shut_down_poisoned(state.shutdown, None);
            return Ok(WalsenderStep::Abort);
        }

        // Without a new commit there is nothing new in the slot, and the unacknowledged changes in
        // it may be many.
        let deadline = deadline_after(LOGICAL_SLOT_TIMEOUT);
        let position = build_simple_query_frame(WAL_POSITION_SQL);
        let wal_lsn = match query_rows(&mut slot_sess, &position, deadline, state.shutdown)? {
            Some(Ok(rows)) => first_lsn(&rows),
            Some(Err((code, msg))) => {
                let _ = state.send_error_and_ready(&code, &msg);
                return Ok(WalsenderStep::Continue);
            }
            None => return Ok(WalsenderStep::Abort),
        };
        let idle = peeked.is_some_and(|(lsn, at)| {
            Some(lsn) == wal_lsn && at.elapsed() < LOGICAL_RECHECK_INTERVAL
        });
        let mut more = false;
        if !idle {
            let peek = build_param_query_pipeline(
                &format!(
                    "SELECT lsn, data FROM pg_logical_slot_peek_changes($1, NULL, {})",
                    cursor.limit
                ),
                &[slot_name],
                0,
            );
            let rows = match query_rows(&mut slot_sess, &peek, deadline, state.shutdown)? {
                Some(Ok(rows)) => rows,
                Some(Err((code, msg))) => {
                    let _ = state.send_error_and_ready(&code, &msg);
                    return Ok(WalsenderStep::Continue);
                }
                None => return Ok(WalsenderStep::Abort),
            };
            let Some(rows) = rows.into_iter().map(logical_row).collect() else {
                let _ = state.send_error_and_ready("XX000", "unexpected change in logical slot");
                return Ok(WalsenderStep::Continue);
            };
            let (changes, rest) = cursor.take(rows);
            more = rest;
            peeked = wal_lsn.filter(|_| !more).map(|lsn| (lsn, Instant::now()));

            let mut out = Vec::new();
            for (i, (lsn, data)) in changes.iter().enumerate() {
                let frame = build_xlog_data_frame(*lsn, *lsn, now_pg_micros(), data.as_bytes());
                out.extend_from_slice(&frame);
                if out.len() >= LOGICAL_WRITE_BATCH_BYTES || i + 1 == changes.len() {
                    if !state.io.write_all_checked(&out, state.shutdown) {
                        return Ok(WalsenderStep::Abort);
                    }
                    out.clear();
                    last_keepalive = Instant::now();
                }
            }
        }

        if last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            let ka = build_keepalive_frame(cursor.position(), now_pg_micros(), false);
            if !state.io.write_all_checked(&ka, state.shutdown) {
                return Ok(WalsenderStep::Abort);
            }
            last_keepalive = Instant::now();
        }

        let wait = if more {
            Duration::from_millis(1)
        } else {
            WALSENDER_IDLE_POLL
        };
        match state
            .io
            .next_frame(MAX_WALSENDER_MSG_BYTES, wait, state.shutdown)
        {
            ClientFrame::Timeout => {}
            ClientFrame::Eof => return Ok(WalsenderStep::Terminate),
            ClientFrame::Error(_) => return Ok(WalsenderStep::Abort),
            ClientFrame::Frame { tag: b'X', .. } => return Ok(WalsenderStep::Terminate),
            ClientFrame::Frame { tag: b'c', .. } => {
                let mut out = copy_done_frame();
                out.extend_from_slice(&command_complete_frame("START_REPLICATION"));
                out.extend_from_slice(&ready_for_query_frame(b'I'));
                return Ok(if state.io.write_all_checked(&out, state.shutdown) {
                    WalsenderStep::Continue
                } else {
                    WalsenderStep::Abort
                });
            }
            ClientFrame::Frame { tag: b'd', body } => {
                let Some(ack_opt) =
                    handle_standby_copy_data(&mut state.io, &body, cursor.position(), state.shutdown)
                else {
                    return Ok(WalsenderStep::Abort);
                };
                if let Some(flush_lsn) = ack_opt {
                    if body.len() == 34 && body[33] != 0 {
                        last_keepalive = Instant::now();
                    }
                    if let Some(lsn) = cursor.acknowledge(flush_lsn) {
                        let advance = build_param_query_pipeline(
                            "SELECT count(*) FROM pg_logical_slot_get_changes($1, $2, NULL)",
                            &[slot_name, &format_lsn(lsn)],
                            0,
                        );
                        let deadline = deadline_after(LOGICAL_SLOT_TIMEOUT);
                        match query_rows(&mut slot_sess, &advance, deadline, state.shutdown)? {
                            Some(Ok(_)) => cursor.confirmed_lsn = lsn,
                            Some(Err((code, msg))) => {
                                let _ = state.send_error_and_ready(&code, &msg);
                                return Ok(WalsenderStep::Continue);
                            }
                            None => return Ok(WalsenderStep::Abort),
                        }
                    }
                }
            }
            ClientFrame::Frame { .. } => {}
        }
    }
}

/// Process a client `CopyData ('d')` payload during `CopyBoth`.
/// Returns `None` if writing a keepalive reply failed, `Some(Some(flush_lsn))` for a valid
/// 34-byte Standby Status Update (`'r'`), or `Some(None)` for other CopyData frames.
fn handle_standby_copy_data(
    io: &mut BufferedTransport<'_>,
    body: &[u8],
    wal_end: u64,
    shutdown: &AtomicBool,
) -> Option<Option<u64>> {
    // L4: Standby status update ('r') is strictly 34 bytes:
    // [b'r'][write:8][flush:8][apply:8][time:8][reply:1]
    if body.len() == 34 && body[0] == b'r' {
        let flush_lsn = u64::from_be_bytes(body[9..17].try_into().ok()?);
        let reply_requested = body[33];
        if reply_requested != 0 {
            let ka = build_keepalive_frame(wal_end, now_pg_micros(), false);
            if !io.write_all_checked(&ka, shutdown) {
                return None;
            }
        }
        return Some(Some(flush_lsn));
    }
    Some(None)
}

// ---------------------------------------------------------------------------
// Replication Command Tokenizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReplToken {
    Word(String),
    QuotedIdent(String),
    QuotedLit(String),
    LParen,
    RParen,
    Comma,
}

impl ReplToken {
    fn as_word(&self) -> Option<&str> {
        match self {
            Self::Word(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_ident(&self) -> Option<&str> {
        match self {
            Self::Word(s) | Self::QuotedIdent(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

fn tokenize_repl_cmd(input: &str) -> std::result::Result<Vec<ReplToken>, &'static str> {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < n {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        match bytes[i] {
            b'(' => {
                out.push(ReplToken::LParen);
                i += 1;
            }
            b')' => {
                out.push(ReplToken::RParen);
                i += 1;
            }
            b',' => {
                out.push(ReplToken::Comma);
                i += 1;
            }
            b'"' => {
                i += 1;
                let mut ident = String::new();
                let mut closed = false;
                while i < n {
                    if bytes[i] == b'"' {
                        if i + 1 < n && bytes[i + 1] == b'"' {
                            ident.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = input[i..].chars().next().ok_or("invalid UTF-8")?;
                        ident.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err("unterminated quoted identifier in replication command");
                }
                out.push(ReplToken::QuotedIdent(ident));
            }
            b'\'' => {
                i += 1;
                let mut lit = String::new();
                let mut closed = false;
                while i < n {
                    if bytes[i] == b'\'' {
                        if i + 1 < n && bytes[i + 1] == b'\'' {
                            lit.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = input[i..].chars().next().ok_or("invalid UTF-8")?;
                        lit.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err("unterminated string literal in replication command");
                }
                out.push(ReplToken::QuotedLit(lit));
            }
            _ => {
                let start = i;
                while i < n
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'(' | b')' | b',' | b'"' | b'\'' | b';')
                {
                    i += 1;
                }
                if i == start {
                    return Err("unexpected character in replication command");
                }
                out.push(ReplToken::Word(input[start..i].to_owned()));
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Primary URL Parser & Live Standby WAL Receiver
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) enum PrimaryTransportAddr {
    Tcp { host: String, port: u16 },
    #[cfg(unix)]
    Unix { socket_path: PathBuf },
}

impl std::fmt::Display for PrimaryTransportAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp { host, port } => write!(f, "{host}:{port}"),
            #[cfg(unix)]
            Self::Unix { socket_path } => write!(f, "{}", socket_path.display()),
        }
    }
}

/// Parsed primary connection details for [`ServerConfig::with_replica_of`](crate::ServerConfig::with_replica_of).
#[derive(Clone)]
pub(crate) struct PrimaryEndpoint {
    pub(crate) addr: PrimaryTransportAddr,
    pub(crate) user: String,
    password: Option<Vec<u8>>,
    pub(crate) database: String,
    pub(crate) application_name: String,
}

impl Drop for PrimaryEndpoint {
    fn drop(&mut self) {
        if let Some(ref mut pw) = self.password {
            zeroize_bytes(pw);
        }
    }
}

impl PrimaryEndpoint {
    fn has_password(&self) -> bool {
        self.password.is_some()
    }

    fn password_str(&self) -> &str {
        self.password
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }

    fn is_tcp(&self) -> bool {
        matches!(self.addr, PrimaryTransportAddr::Tcp { .. })
    }
}

/// Parse a `postgres://` or `postgresql://` primary URL supporting loopback/remote TCP and
/// `?host=/path/to/socket_dir` Unix domain sockets.
///
/// C1: Explicitly parses `sslmode` and `channel_binding` and fails closed whenever TLS
/// (`sslmode=prefer|require|verify-ca|verify-full`) or `channel_binding=require` is requested,
/// guaranteeing zero silent downgrade to cleartext TCP.
pub(crate) fn parse_primary_url(raw: &str) -> io::Result<PrimaryEndpoint> {
    if raw.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "replica_of URL must not contain NUL bytes",
        ));
    }
    let rest = raw
        .strip_prefix("postgresql://")
        .or_else(|| raw.strip_prefix("postgres://"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "replica_of URL must start with postgres:// or postgresql://",
            )
        })?;

    let (before_query, query_str) = match rest.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let (authority, path_part) = match before_query.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (before_query, None),
    };

    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, hp)) => (Some(u), hp),
        None => (None, authority),
    };

    let (user, password) = match userinfo {
        Some(ui) => match ui.split_once(':') {
            Some((u, p)) => (percent_decode(u)?, Some(percent_decode(p)?.into_bytes())),
            None => (percent_decode(ui)?, None),
        },
        None => ("postgres".to_owned(), None),
    };
    let user = if user.is_empty() {
        "postgres".to_owned()
    } else {
        user
    };

    let (auth_host, auth_port) = parse_host_port(hostport)?;

    let mut query_host: Option<String> = None;
    let mut query_port: Option<u16> = None;
    let mut app_name = "bloodgres_walreceiver".to_owned();
    let mut sslmode: Option<String> = None;
    let mut channel_binding: Option<String> = None;

    if let Some(q) = query_str {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_decode(k)?;
            let val = percent_decode(v)?;
            match key.as_str() {
                "host" if !val.is_empty() => query_host = Some(val),
                "port" if !val.is_empty() => {
                    let p: u16 = val.parse().map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "invalid port in replica_of URL")
                    })?;
                    if p == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "port must be non-zero in replica_of URL",
                        ));
                    }
                    query_port = Some(p);
                }
                "application_name" if !val.is_empty() => app_name = val,
                "sslmode" if !val.is_empty() => sslmode = Some(val),
                "channel_binding" if !val.is_empty() => channel_binding = Some(val),
                _ => {}
            }
        }
    }

    // C1: Fail closed on any TLS-requesting sslmode or channel_binding=require so credentials
    // and WAL frames can NEVER silently downgrade to cleartext TCP.
    if let Some(ref mode) = sslmode {
        if mode.eq_ignore_ascii_case("disable") || mode.eq_ignore_ascii_case("allow") {
            // Allowed plaintext / UDS modes.
        } else if mode.eq_ignore_ascii_case("prefer")
            || mode.eq_ignore_ascii_case("require")
            || mode.eq_ignore_ascii_case("verify-ca")
            || mode.eq_ignore_ascii_case("verify-full")
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "replica_of sslmode='{mode}' requires TLS, which is not supported by the WAL receiver (refusing silent cleartext downgrade; use sslmode=disable on loopback or a Unix domain socket)"
                ),
            ));
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid sslmode '{mode}' in replica_of URL"),
            ));
        }
    }
    if let Some(ref cb) = channel_binding {
        if cb.eq_ignore_ascii_case("require") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "replica_of channel_binding=require requires TLS, which is not supported by the WAL receiver",
            ));
        } else if !cb.eq_ignore_ascii_case("disable") && !cb.eq_ignore_ascii_case("prefer") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid channel_binding '{cb}' in replica_of URL"),
            ));
        }
    }

    let port = query_port.or(auth_port).unwrap_or(5432);
    let database = match path_part {
        Some(p) if !p.is_empty() => percent_decode(p)?,
        _ => "postgres".to_owned(),
    };

    let effective_host = query_host.unwrap_or(auth_host);
    if effective_host.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing host in replica_of URL",
        ));
    }

    let addr = if effective_host.starts_with('/') {
        #[cfg(unix)]
        {
            let dir = PathBuf::from(&effective_host);
            let socket_path = if effective_host.contains(".s.PGSQL.") {
                dir
            } else {
                dir.join(format!(".s.PGSQL.{port}"))
            };
            PrimaryTransportAddr::Unix { socket_path }
        }
        #[cfg(not(unix))]
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix domain socket replica_of URLs are only supported on Unix",
            ));
        }
    } else {
        PrimaryTransportAddr::Tcp {
            host: effective_host,
            port,
        }
    };

    Ok(PrimaryEndpoint {
        addr,
        user,
        password,
        database,
        application_name: app_name,
    })
}

fn parse_host_port(hostport: &str) -> io::Result<(String, Option<u16>)> {
    if hostport.is_empty() {
        return Ok((String::new(), None));
    }
    if let Some(rest) = hostport.strip_prefix('[') {
        let Some((ipv6, after)) = rest.split_once(']') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unclosed IPv6 bracket in replica_of URL",
            ));
        };
        if ipv6.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty IPv6 host in replica_of URL",
            ));
        }
        let port = if let Some(p_str) = after.strip_prefix(':') {
            let p: u16 = p_str.parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid port in replica_of URL")
            })?;
            if p == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "port must be non-zero in replica_of URL",
                ));
            }
            Some(p)
        } else if after.is_empty() {
            None
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid authority in replica_of URL",
            ));
        };
        return Ok((ipv6.to_owned(), port));
    }
    if let Some((host, p_str)) = hostport.rsplit_once(':') {
        // M5: Reject unbracketed IPv6 addresses such as `postgres://::1/postgres`.
        if host.contains(':') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPv6 host in replica_of URL must be enclosed in brackets (e.g. [::1])",
            ));
        }
        if host.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing host before port in replica_of URL",
            ));
        }
        let p: u16 = p_str.parse().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid port in replica_of URL")
        })?;
        if p == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "port must be non-zero in replica_of URL",
            ));
        }
        Ok((percent_decode(host)?, Some(p)))
    } else {
        Ok((percent_decode(hostport)?, None))
    }
}

fn percent_decode(s: &str) -> io::Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "truncated percent-encoding in URL",
                ));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid hex in URL")
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid hex in URL")
            })?;
            let b = (hi << 4) | lo;
            if b == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL byte in percent-encoded URL",
                ));
            }
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "non-UTF-8 percent-encoded URL component",
        )
    })
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

enum RecvStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl RecvStream {
    fn connect(
        addr: &PrimaryTransportAddr,
        deadline: Instant,
        stop: &AtomicBool,
        shutdown: &AtomicBool,
    ) -> io::Result<Self> {
        match addr {
            PrimaryTransportAddr::Tcp { host, port } => {
                let mut last_err = None;
                for sock in (host.as_str(), *port).to_socket_addrs()? {
                    if stop.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "WAL receiver stopped during connect",
                        ));
                    }
                    let Some(rem) = deadline
                        .checked_duration_since(Instant::now())
                        .filter(|d| !d.is_zero())
                    else {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "WAL receiver connect deadline exceeded",
                        ));
                    };
                    // H2: bound each connect attempt so blackholed IPs never stall promote()/Drop.
                    let step = rem.min(WALRECV_CONNECT_STEP_TIMEOUT);
                    match TcpStream::connect_timeout(&sock, step) {
                        Ok(s) => {
                            let _ = s.set_nodelay(true);
                            return Ok(Self::Tcp(s));
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(last_err.unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        "could not resolve primary host",
                    )
                }))
            }
            #[cfg(unix)]
            PrimaryTransportAddr::Unix { socket_path } => {
                if stop.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "WAL receiver stopped during connect",
                    ));
                }
                let s = UnixStream::connect(socket_path)?;
                Ok(Self::Unix(s))
            }
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(timeout),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(timeout),
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(timeout),
        }
    }

    fn shutdown(&self) {
        match self {
            Self::Tcp(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }
}

impl Read for RecvStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for RecvStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

struct RecvClient {
    stream: RecvStream,
    rx_buf: Vec<u8>,
}

enum RecvFrame {
    Frame { tag: u8, body: Vec<u8> },
    Timeout,
    Closed,
    ProtocolError,
}

impl RecvClient {
    fn new(stream: RecvStream) -> Self {
        Self {
            stream,
            rx_buf: Vec::with_capacity(8192),
        }
    }

    fn write_all_by(&mut self, data: &[u8], deadline: Instant) -> io::Result<()> {
        let Some(rem) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "WAL receiver write deadline exceeded",
            ));
        };
        let _ = self.stream.set_write_timeout(Some(rem));
        self.stream.write_all(data)?;
        self.stream.flush()
    }

    fn try_pop(&mut self) -> Option<RecvFrame> {
        if self.rx_buf.len() < 5 {
            return None;
        }
        let tag = self.rx_buf[0];
        let len = u32::from_be_bytes([
            self.rx_buf[1],
            self.rx_buf[2],
            self.rx_buf[3],
            self.rx_buf[4],
        ]) as usize;
        if !(4..=MAX_WALRECV_FRAME_BYTES).contains(&len) {
            return Some(RecvFrame::ProtocolError);
        }
        let total = 1 + len;
        if self.rx_buf.len() < total {
            return None;
        }
        let body = self.rx_buf[5..total].to_vec();
        self.rx_buf.drain(..total);
        Some(RecvFrame::Frame { tag, body })
    }

    /// The rows of a replication command.
    fn query(
        &mut self,
        command: &str,
        deadline: Instant,
        stop: &AtomicBool,
        shutdown: &AtomicBool,
    ) -> Result<Vec<Vec<Option<String>>>> {
        self.write_all_by(&build_simple_query_frame(command), deadline)?;
        let mut reply = Vec::new();
        loop {
            match self.read_frame_until(deadline, stop, shutdown) {
                RecvFrame::Frame { tag: b'E', body } => return Err(server_error(&body)),
                RecvFrame::Frame { tag: b'Z', .. } => break,
                RecvFrame::Frame { tag: b'D', body } => {
                    if reply.len() + body.len() > MAX_WALRECV_FRAME_BYTES {
                        return Err(lost(format!("the reply to {command} is too long")));
                    }
                    reply.extend_from_slice(&encode_frame(b'D', &body));
                }
                RecvFrame::Frame { .. } => {}
                _ => return Err(lost(format!("no reply to {command}"))),
            }
        }
        if reply.is_empty() {
            return Ok(Vec::new());
        }
        parse_data_rows(&reply).ok_or_else(|| lost(format!("invalid reply to {command}")))
    }

    fn read_frame_until(
        &mut self,
        deadline: Instant,
        stop: &AtomicBool,
        shutdown: &AtomicBool,
    ) -> RecvFrame {
        if let Some(frame) = self.try_pop() {
            return frame;
        }
        let mut tmp = [0u8; 8192];
        loop {
            if stop.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
                return RecvFrame::Closed;
            }
            let Some(rem) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return RecvFrame::Timeout;
            };
            let _ = self
                .stream
                .set_read_timeout(Some(rem.min(Duration::from_millis(50))));
            match self.stream.read(&mut tmp) {
                Ok(0) => return RecvFrame::Closed,
                Ok(n) => {
                    self.rx_buf.extend_from_slice(&tmp[..n]);
                    if let Some(frame) = self.try_pop() {
                        return frame;
                    }
                    if self.rx_buf.len() > MAX_WALRECV_FRAME_BYTES + 5 {
                        return RecvFrame::ProtocolError;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    if Instant::now() >= deadline {
                        return RecvFrame::Timeout;
                    }
                }
                Err(_) => return RecvFrame::Closed,
            }
        }
    }
}

/// Background standby WAL receiver loop (`bloodgres-walrecv` thread).
///
/// Streams committed WAL v3 frames from `endpoint` via `START_REPLICATION`, replays them
/// atomically onto `engine`, sends Standby Status Updates (`'r'`), and reconnects with bounded
/// backoff until `stop` (promotion) or `shutdown` (server drop) is signaled.
pub(crate) fn run_wal_receiver(
    engine: Engine,
    endpoint: PrimaryEndpoint,
    stop: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    let mut backoff = WALRECV_INITIAL_BACKOFF;
    let mut reported = String::new();
    while !stop.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
        if engine.is_poisoned() {
            shut_down_poisoned(&shutdown, None);
            break;
        }

        let mut streamed = false;
        let end = run_wal_receiver_session(&engine, &endpoint, &stop, &shutdown, &mut streamed);
        if let Err(e @ (Error::Trap { .. } | Error::Poisoned)) = &end {
            shut_down_poisoned(&shutdown, Some(e));
            break;
        }
        if stop.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
            break;
        }
        if streamed {
            backoff = WALRECV_INITIAL_BACKOFF;
            reported.clear();
        }
        // Once, and not on every attempt.
        let message = match end {
            Ok(()) => "the primary ended the stream".to_owned(),
            Err(Error::Io(e)) => e.to_string(),
            Err(e) => e.to_string(),
        };
        if message != reported {
            eprintln!("bloodgres: standby of {}: {message}; will keep trying", endpoint.addr);
            reported = message;
        }
        sleep_interruptible(backoff, &stop, &shutdown);
        backoff = (backoff * 2).min(WALRECV_MAX_BACKOFF);
    }
}

fn sleep_interruptible(dur: Duration, stop: &AtomicBool, shutdown: &AtomicBool) {
    let end = deadline_after(dur);
    while Instant::now() < end {
        if stop.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
            return;
        }
        let rem = end.saturating_duration_since(Instant::now());
        thread::sleep(rem.min(Duration::from_millis(25)));
    }
}

fn query_standby_start_lsn(engine: &Engine) -> Result<u64> {
    let shutdown = AtomicBool::new(false);
    let deadline = deadline_after(Duration::from_secs(2));
    if let Admin::Session(mut session) = open_admin(engine, "postgres", deadline, &shutdown)? {
        let query = build_simple_query_frame(
            "SELECT COALESCE(pg_last_wal_replay_lsn(), pg_current_wal_lsn())",
        );
        if let Some(Ok(rows)) = query_rows(&mut session, &query, deadline, &shutdown)?
            && let Some(lsn) = rows
                .first()
                .and_then(|row| row.first()?.as_deref())
                .and_then(parse_lsn_strict)
        {
            return Ok(lsn);
        }
    }
    engine.apply_wal_frames(&[])
}

/// Why a stream cannot be had, or is over.
fn lost(why: impl Into<String>) -> Error {
    io::Error::other(why.into()).into()
}

/// Whether a standby on `timeline` that has replayed up to `lsn` can go on with the WAL of `primary`,
/// whose earlier timelines are `history`. `known` is the primary it has followed until now.
fn check_primary(
    known: Option<&Upstream>,
    timeline: u32,
    lsn: u64,
    primary: &Upstream,
    history: &History,
) -> std::result::Result<(), String> {
    if let Some(known) = known
        && known.system_id != primary.system_id
    {
        return Err(format!(
            "it belongs to another cluster: its system identifier is {}, this standby's is {}",
            primary.system_id, known.system_id
        ));
    }
    if primary.timeline == timeline {
        return Ok(());
    }
    if primary.timeline < timeline {
        return Err(format!(
            "it is on timeline {}, and this standby already on timeline {timeline}",
            primary.timeline
        ));
    }
    // An implausible one would take as many steps to get past when this standby is promoted.
    if primary.timeline - timeline > MAX_TIMELINE_STEP {
        return Err(format!("implausible timeline {}", primary.timeline));
    }
    let left = history.iter().find(|(tl, _)| *tl == timeline).map(|(_, lsn)| *lsn);
    match left {
        // An empty database is the beginning of every timeline.
        _ if lsn == 0 => Ok(()),
        Some(left) if lsn <= left => Ok(()),
        Some(left) => Err(format!(
            "it left timeline {timeline} at {} for timeline {}, and this standby is already at {}; \
             create the standby again from a snapshot of it",
            format_lsn(left),
            primary.timeline,
            format_lsn(lsn)
        )),
        None => Err(format!(
            "it is on timeline {} and does not know where it left timeline {timeline}, which this \
             standby is on; create the standby again from a snapshot of it",
            primary.timeline
        )),
    }
}

/// Stream from the primary until `stop`, `shutdown` or an error. Sets `streamed` once it has
/// started.
fn run_wal_receiver_session(
    engine: &Engine,
    endpoint: &PrimaryEndpoint,
    stop: &AtomicBool,
    shutdown: &AtomicBool,
    streamed: &mut bool,
) -> Result<()> {
    // H2: One single absolute deadline covers connect + auth + IDENTIFY_SYSTEM + CopyBoth setup
    // so a malicious/trickling peer cannot reset timeouts indefinitely with 'N'/'S' frames.
    let handshake_deadline = deadline_after(WALRECV_CONNECT_TIMEOUT);

    let stream = RecvStream::connect(&endpoint.addr, handshake_deadline, stop, shutdown)
        .map_err(|e| lost(format!("cannot connect: {e}")))?;
    let mut client = RecvClient::new(stream);

    // 1. M1: Physical replication startup (`replication=true`)
    let startup = build_startup_frame(
        &endpoint.user,
        &endpoint.database,
        Some("true"),
        Some(&endpoint.application_name),
    );
    client.write_all_by(&startup, handshake_deadline)?;

    // 2. C2: Strict mutual-auth client state machine (Peer-trust / Cleartext / SCRAM-SHA-256)
    if !complete_client_auth(
        &mut client,
        endpoint.is_tcp(),
        endpoint.has_password(),
        endpoint.password_str(),
        handshake_deadline,
        stop,
        shutdown,
    ) {
        return Err(lost("authentication failed"));
    }

    // 3. Is this our primary, and does its WAL continue ours?
    let mut ask = |command: &str| client.query(command, handshake_deadline, stop, shutdown);
    let invalid = || lost("invalid reply to IDENTIFY_SYSTEM");
    let rows = ask("IDENTIFY_SYSTEM")?;
    let [Some(system_id), Some(timeline), Some(lsn), ..] =
        rows.first().map(Vec::as_slice).ok_or_else(invalid)?
    else {
        return Err(invalid());
    };
    if system_id.parse::<u64>().is_err() || parse_lsn_strict(lsn).is_none() {
        return Err(invalid());
    }
    let primary = Upstream {
        system_id: Arc::from(system_id.as_str()),
        timeline: timeline.parse().ok().filter(|tl| *tl >= 1).ok_or_else(invalid)?,
    };
    let history = match primary.timeline {
        1 => History::new(),
        // The first column is the name of the file.
        tl => ask(&format!("TIMELINE_HISTORY {tl}"))?
            .first()
            .and_then(|row| row.get(1)?.as_deref())
            .map(parse_history)
            .unwrap_or_default()
            .into_iter()
            .filter(|(earlier, _)| *earlier < tl)
            .collect(),
    };
    let mut current_lsn = query_standby_start_lsn(engine)?;
    let known = engine.upstream();
    check_primary(known.as_ref(), engine.timeline(), current_lsn, &primary, &history)
        .map_err(|why| lost(format!("refusing to follow this primary: {why}")))?;

    // 4. Ask for the WAL of that timeline, so that the primary refuses if it has just left it.
    let start = format!(
        "START_REPLICATION {} TIMELINE {}",
        format_lsn(current_lsn),
        primary.timeline
    );
    client.write_all_by(&build_simple_query_frame(&start), handshake_deadline)?;
    // Wait for CopyBothResponse ('W') under the same handshake deadline.
    loop {
        match client.read_frame_until(handshake_deadline, stop, shutdown) {
            RecvFrame::Frame { tag: b'W', .. } => break,
            RecvFrame::Frame { tag: b'N' | b'S', .. } => {}
            RecvFrame::Frame { tag: b'E', body } => return Err(server_error(&body)),
            _ => return Err(lost("no reply to START_REPLICATION")),
        }
    }
    engine.follow(primary, history)?;
    *streamed = true;

    // Streaming established! Send an initial standby status update right away.
    let mut last_status = Instant::now();
    let init_status = build_standby_status_frame(current_lsn, now_pg_micros(), false);
    client.write_all_by(&init_status, deadline_after(Duration::from_secs(2)))?;

    let mut end = Ok(());
    // 5. Continuous streaming receive & atomic WAL apply loop
    while !stop.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
        match client.read_frame_until(deadline_after(Duration::from_millis(50)), stop, shutdown) {
            RecvFrame::Timeout => {
                if last_status.elapsed() >= STANDBY_STATUS_INTERVAL {
                    let st = build_standby_status_frame(current_lsn, now_pg_micros(), false);
                    if client
                        .write_all_by(&st, deadline_after(Duration::from_secs(2)))
                        .is_err()
                    {
                        end = Err(lost("connection lost"));
                        break;
                    }
                    last_status = Instant::now();
                }
            }
            RecvFrame::Frame { tag: b'd', body } => {
                if body.len() >= 25 && body[0] == b'w' {
                    if stop.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let wal_payload = &body[25..];
                    if !wal_payload.is_empty() {
                        match engine.apply_wal_frames(wal_payload) {
                            Ok(applied_lsn) => {
                                current_lsn = applied_lsn;
                                let st = build_standby_status_frame(
                                    current_lsn,
                                    now_pg_micros(),
                                    false,
                                );
                                if client
                                    .write_all_by(&st, deadline_after(Duration::from_secs(2)))
                                    .is_err()
                                {
                                    end = Err(lost("connection lost"));
                                    break;
                                }
                                last_status = Instant::now();
                            }
                            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => return Err(e),
                            Err(e) => {
                                end = Err(lost(format!(
                                    "cannot apply its WAL after {}: {e}",
                                    format_lsn(current_lsn)
                                )));
                                break;
                            }
                        }
                    }
                } else if body.len() >= 18 && body[0] == b'k' {
                    let reply_requested = body[17] != 0;
                    if reply_requested || last_status.elapsed() >= STANDBY_STATUS_INTERVAL {
                        let st = build_standby_status_frame(current_lsn, now_pg_micros(), false);
                        if client
                            .write_all_by(&st, deadline_after(Duration::from_secs(2)))
                            .is_err()
                        {
                            end = Err(lost("connection lost"));
                            break;
                        }
                        last_status = Instant::now();
                    }
                }
            }
            RecvFrame::Frame { tag: b'c', .. } => {
                let _ = client.write_all_by(&copy_done_frame(), deadline_after(WALRECV_BYE_TIMEOUT));
                break;
            }
            RecvFrame::Frame { tag: b'N' | b'S', .. } => {}
            RecvFrame::Frame { tag: b'E', body } => {
                end = Err(server_error(&body));
                break;
            }
            RecvFrame::Closed => {
                end = Err(lost("connection closed"));
                break;
            }
            _ => {
                end = Err(lost("protocol violation"));
                break;
            }
        }
    }

    // H2: Skip `bye` on forced shutdown, and bound it tightly (50ms) during promotion.
    if !shutdown.load(Ordering::Acquire) {
        let mut bye = copy_done_frame();
        bye.extend_from_slice(&[b'X', 0, 0, 0, 4]);
        let _ = client.write_all_by(&bye, deadline_after(WALRECV_BYE_TIMEOUT));
    }
    client.stream.shutdown();
    end
}

enum ClientAuthState {
    Init,
    SentCleartext,
    SentScramFirst {
        client_nonce: String,
        client_first_bare: String,
    },
    SentScramFinal {
        expected_server_sig: [u8; 32],
    },
    VerifiedScram,
    Authed,
}

/// C2 + H2: Explicit mutual-auth client state machine with SCRAM `ServerSignature` enforcement,
/// interruptible/bounded PBKDF2, zeroization of secrets, and single absolute handshake deadline.
fn complete_client_auth(
    client: &mut RecvClient,
    is_tcp: bool,
    has_password: bool,
    password: &str,
    deadline: Instant,
    stop: &AtomicBool,
    shutdown: &AtomicBool,
) -> bool {
    let mut state = ClientAuthState::Init;

    loop {
        match client.read_frame_until(deadline, stop, shutdown) {
            RecvFrame::Frame { tag: b'R', body } => {
                if body.len() < 4 {
                    return false;
                }
                let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                match code {
                    0 => {
                        // AuthenticationOk: strictly permitted ONLY from VerifiedScram,
                        // SentCleartext, or Init (only on UDS / passwordless connections).
                        let ok = match &state {
                            ClientAuthState::Init => !is_tcp || !has_password,
                            ClientAuthState::SentCleartext | ClientAuthState::VerifiedScram => true,
                            ClientAuthState::SentScramFirst { .. }
                            | ClientAuthState::SentScramFinal { .. }
                            | ClientAuthState::Authed => false,
                        };
                        if !ok {
                            return false;
                        }
                        state = ClientAuthState::Authed;
                    }
                    3 => {
                        // AuthenticationCleartextPassword: only valid from Init.
                        if !matches!(state, ClientAuthState::Init) {
                            return false;
                        }
                        let mut pw_body = Vec::with_capacity(password.len() + 1);
                        pw_body.extend_from_slice(password.as_bytes());
                        pw_body.push(0);
                        let mut frame = encode_frame(b'p', &pw_body);
                        zeroize_bytes(&mut pw_body);
                        let write_res = client.write_all_by(&frame, deadline);
                        zeroize_bytes(&mut frame);
                        if write_res.is_err() {
                            return false;
                        }
                        state = ClientAuthState::SentCleartext;
                    }
                    10 => {
                        // AuthenticationSASL: only valid from Init.
                        if !matches!(state, ClientAuthState::Init) {
                            return false;
                        }
                        let mechs = &body[4..];
                        let has_scram = mechs.split(|&b| b == 0).any(|m| m == b"SCRAM-SHA-256");
                        if !has_scram {
                            return false;
                        }
                        let mut nonce_raw = [0u8; 18];
                        if csprng_bytes(&mut nonce_raw).is_err() {
                            return false;
                        }
                        let client_nonce = base64_encode(&nonce_raw);
                        zeroize_bytes(&mut nonce_raw);
                        let client_first_bare = format!("n=,r={client_nonce}");
                        let client_first = format!("n,,{client_first_bare}");
                        let mut resp_body = Vec::with_capacity(32 + client_first.len());
                        resp_body.extend_from_slice(b"SCRAM-SHA-256\0");
                        resp_body.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
                        resp_body.extend_from_slice(client_first.as_bytes());
                        if client
                            .write_all_by(&encode_frame(b'p', &resp_body), deadline)
                            .is_err()
                        {
                            return false;
                        }
                        state = ClientAuthState::SentScramFirst {
                            client_nonce,
                            client_first_bare,
                        };
                    }
                    11 => {
                        // AuthenticationSASLContinue: strictly only from SentScramFirst.
                        let ClientAuthState::SentScramFirst {
                            client_nonce,
                            client_first_bare,
                        } = state
                        else {
                            return false;
                        };
                        let Ok(server_first) = std::str::from_utf8(&body[4..]) else {
                            return false;
                        };
                        let Some((full_nonce, salt, iters)) =
                            parse_scram_server_first(server_first, &client_nonce)
                        else {
                            return false;
                        };
                        let Some(mut salted) = pbkdf2_hmac_sha256_interruptible(
                            password.as_bytes(),
                            &salt,
                            iters,
                            deadline,
                            stop,
                            shutdown,
                        ) else {
                            return false;
                        };
                        let mut client_key = hmac_sha256(&salted, b"Client Key");
                        let mut stored_key = sha256(&client_key);
                        let without_proof = format!("c=biws,r={full_nonce}");
                        let auth_msg =
                            format!("{client_first_bare},{server_first},{without_proof}");
                        let mut client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
                        let mut proof = [0u8; 32];
                        for i in 0..32 {
                            proof[i] = client_key[i] ^ client_sig[i];
                        }
                        let mut server_key = hmac_sha256(&salted, b"Server Key");
                        let srv_sig = hmac_sha256(&server_key, auth_msg.as_bytes());

                        let mut client_final =
                            format!("{without_proof},p={}", base64_encode(&proof)).into_bytes();
                        let mut final_frame = encode_frame(b'p', &client_final);
                        zeroize_bytes(&mut salted);
                        zeroize_bytes(&mut client_key);
                        zeroize_bytes(&mut stored_key);
                        zeroize_bytes(&mut client_sig);
                        zeroize_bytes(&mut proof);
                        zeroize_bytes(&mut server_key);
                        zeroize_bytes(&mut client_final);

                        let write_res = client.write_all_by(&final_frame, deadline);
                        zeroize_bytes(&mut final_frame);
                        if write_res.is_err() {
                            return false;
                        }
                        state = ClientAuthState::SentScramFinal {
                            expected_server_sig: srv_sig,
                        };
                    }
                    12 => {
                        // AuthenticationSASLFinal: strictly only from SentScramFinal.
                        let ClientAuthState::SentScramFinal {
                            mut expected_server_sig,
                        } = state
                        else {
                            return false;
                        };
                        let Ok(server_final) = std::str::from_utf8(&body[4..]) else {
                            zeroize_bytes(&mut expected_server_sig);
                            return false;
                        };
                        let Some(sig_b64) = server_final.strip_prefix("v=") else {
                            zeroize_bytes(&mut expected_server_sig);
                            return false;
                        };
                        let Some(mut sig_bytes) = base64_decode(sig_b64) else {
                            zeroize_bytes(&mut expected_server_sig);
                            return false;
                        };
                        let ok = ct_eq(&sig_bytes, &expected_server_sig);
                        zeroize_bytes(&mut sig_bytes);
                        zeroize_bytes(&mut expected_server_sig);
                        if !ok {
                            return false;
                        }
                        state = ClientAuthState::VerifiedScram;
                    }
                    _ => return false,
                }
            }
            RecvFrame::Frame {
                tag: b'S' | b'K' | b'N',
                ..
            } => {}
            RecvFrame::Frame { tag: b'Z', .. } => return matches!(state, ClientAuthState::Authed),
            _ => return false,
        }
    }
}

fn parse_scram_server_first(
    server_first: &str,
    client_nonce: &str,
) -> Option<(String, Vec<u8>, u32)> {
    if client_nonce.is_empty() {
        return None;
    }
    let mut r_val: Option<&str> = None;
    let mut s_val: Option<&str> = None;
    let mut i_val: Option<&str> = None;
    for part in server_first.split(',') {
        if let Some(v) = part.strip_prefix("r=") {
            r_val = Some(v);
        } else if let Some(v) = part.strip_prefix("s=") {
            s_val = Some(v);
        } else if let Some(v) = part.strip_prefix("i=") {
            i_val = Some(v);
        }
    }
    let full_nonce = r_val?;
    if !full_nonce.starts_with(client_nonce) || full_nonce.len() <= client_nonce.len() {
        return None;
    }
    let salt = base64_decode(s_val?)?;
    if salt.is_empty() || salt.len() > 128 {
        return None;
    }
    let iters: u32 = i_val?.parse().ok()?;
    // H2: Cap client PBKDF2 iterations so an adversarial primary cannot DoS CPU/promote().
    if !(1..=MAX_CLIENT_SCRAM_ITERATIONS).contains(&iters) {
        return None;
    }
    Some((full_nonce.to_owned(), salt, iters))
}

/// The `ErrorResponse` with the body `body`.
fn server_error(body: &[u8]) -> Error {
    let (code, message) = extract_pg_error(&encode_frame(b'E', body)).unwrap_or_default();
    lost(format!("it reports: {message} ({code})"))
}

// ---------------------------------------------------------------------------
// PG v3.0 Wire Frame Builders & Parsers
// ---------------------------------------------------------------------------

fn random_backend_key_data() -> (i32, i32) {
    let mut rand_bytes = [0u8; 8];
    let _ = csprng_bytes(&mut rand_bytes);
    let pid = (i32::from_be_bytes([rand_bytes[0], rand_bytes[1], rand_bytes[2], rand_bytes[3]])
        & 0x7FFF_FFFF)
        .max(1);
    let secret = i32::from_be_bytes([rand_bytes[4], rand_bytes[5], rand_bytes[6], rand_bytes[7]]);
    (pid, secret)
}

fn extract_backend_key_data(bytes: &[u8]) -> Option<(i32, i32)> {
    let mut pos = 0usize;
    while pos + 5 <= bytes.len() {
        let tag = bytes[pos];
        let len = u32::from_be_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
        ]) as usize;
        if len < 4 || pos + 1 + len > bytes.len() {
            return None;
        }
        if tag == b'K' && len == 12 {
            let body = &bytes[pos + 5..pos + 13];
            let pid = i32::from_be_bytes(body[0..4].try_into().ok()?);
            let secret = i32::from_be_bytes(body[4..8].try_into().ok()?);
            return Some((pid, secret));
        }
        pos += 1 + len;
    }
    None
}

fn build_walsender_handshake((pid, secret): (i32, i32)) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    // AuthenticationOk
    out.extend_from_slice(&encode_frame(b'R', &0u32.to_be_bytes()));
    for (k, v) in [
        ("server_version", "16.0 (Bloodgres)"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("TimeZone", "UTC"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
    ] {
        let mut body = Vec::with_capacity(k.len() + v.len() + 2);
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
        out.extend_from_slice(&encode_frame(b'S', &body));
    }
    let mut bkd = [0u8; 8];
    bkd[0..4].copy_from_slice(&pid.to_be_bytes());
    bkd[4..8].copy_from_slice(&secret.to_be_bytes());
    out.extend_from_slice(&encode_frame(b'K', &bkd));
    out.extend_from_slice(&ready_for_query_frame(b'I'));
    out
}

fn build_row_description(cols: &[(&str, u32, i16)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(2 + cols.len() * 28);
    body.extend_from_slice(&(cols.len() as u16).to_be_bytes());
    for &(name, type_oid, type_size) in cols {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0u32.to_be_bytes()); // table OID
        body.extend_from_slice(&0i16.to_be_bytes()); // attr num
        body.extend_from_slice(&type_oid.to_be_bytes());
        body.extend_from_slice(&type_size.to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes()); // type mod
        body.extend_from_slice(&0i16.to_be_bytes()); // text format
    }
    encode_frame(b'T', &body)
}

fn build_data_row(values: &[Option<&str>]) -> Vec<u8> {
    let mut body = Vec::with_capacity(2 + values.len() * 16);
    body.extend_from_slice(&(values.len() as u16).to_be_bytes());
    for val in values {
        match val {
            Some(s) => {
                body.extend_from_slice(&(s.len() as i32).to_be_bytes());
                body.extend_from_slice(s.as_bytes());
            }
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    encode_frame(b'D', &body)
}

fn command_complete_frame(tag: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(tag.len() + 1);
    body.extend_from_slice(tag.as_bytes());
    body.push(0);
    encode_frame(b'C', &body)
}

fn ready_for_query_frame(status: u8) -> Vec<u8> {
    encode_frame(b'Z', &[status])
}

fn copy_both_response_frame() -> Vec<u8> {
    // CopyBothResponse ('W'): format=0 (overall text), ncols=0
    encode_frame(b'W', &[0, 0, 0])
}

fn copy_done_frame() -> Vec<u8> {
    encode_frame(b'c', &[])
}

fn build_xlog_data_frame(
    wal_start: u64,
    wal_end: u64,
    server_time_pg_us: i64,
    payload: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(25 + payload.len());
    body.push(b'w');
    body.extend_from_slice(&wal_start.to_be_bytes());
    body.extend_from_slice(&wal_end.to_be_bytes());
    body.extend_from_slice(&server_time_pg_us.to_be_bytes());
    body.extend_from_slice(payload);
    encode_frame(b'd', &body)
}

fn build_keepalive_frame(
    wal_end: u64,
    server_time_pg_us: i64,
    reply_requested: bool,
) -> Vec<u8> {
    let mut body = [0u8; 18];
    body[0] = b'k';
    body[1..9].copy_from_slice(&wal_end.to_be_bytes());
    body[9..17].copy_from_slice(&server_time_pg_us.to_be_bytes());
    body[17] = u8::from(reply_requested);
    encode_frame(b'd', &body)
}

fn build_standby_status_frame(
    lsn: u64,
    client_time_pg_us: i64,
    reply_requested: bool,
) -> Vec<u8> {
    let mut body = [0u8; 34];
    body[0] = b'r';
    body[1..9].copy_from_slice(&lsn.to_be_bytes());
    body[9..17].copy_from_slice(&lsn.to_be_bytes());
    body[17..25].copy_from_slice(&lsn.to_be_bytes());
    body[25..33].copy_from_slice(&client_time_pg_us.to_be_bytes());
    body[33] = u8::from(reply_requested);
    encode_frame(b'd', &body)
}

fn build_error_response(severity: &str, sqlstate: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(32 + sqlstate.len() + message.len());
    for (tag, val) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', sqlstate),
        (b'M', message),
    ] {
        body.push(tag);
        body.extend_from_slice(val.as_bytes());
        body.push(0);
    }
    body.push(0);
    encode_frame(b'E', &body)
}

fn extract_cstr_body(body: &[u8]) -> Option<&str> {
    let s = body.strip_suffix(&[0])?;
    if s.contains(&0) {
        return None;
    }
    std::str::from_utf8(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed a cursor peeks at a slot holding `slot`, and return all it sends.
    fn drain(cursor: &mut LogicalCursor, slot: &[LogicalRow], whole_transactions: bool) -> Vec<LogicalRow> {
        let mut sent = Vec::new();
        for _ in 0..64 {
            let mut n = cursor.limit.min(slot.len());
            // PostgreSQL checks the limit only after a transaction.
            while whole_transactions && n > 0 && n < slot.len() && slot[n].0 == slot[n - 1].0 {
                n += 1;
            }
            let (rows, more) = cursor.take(slot[..n].to_vec());
            sent.extend(rows);
            if !more {
                return sent;
            }
        }
        panic!("no end");
    }

    #[test]
    fn logical_cursor_sends_every_transaction_once_and_whole() {
        let tx = |lsn: u64, rows: usize| (0..rows).map(move |i| (lsn, format!("{lsn}/{i}")));
        let batch = LOGICAL_STREAM_BATCH_ROWS;
        for whole in [false, true] {
            for sizes in [
                vec![3],
                vec![batch],
                vec![batch - 3, 3, 3],
                vec![batch - 1, 2, 3],
                vec![5000, 3, 20_000, 3],
                vec![3; 3000],
            ] {
                let slot: Vec<LogicalRow> = sizes
                    .iter()
                    .enumerate()
                    .flat_map(|(i, rows)| tx(i as u64 * 10 + 10, *rows))
                    .collect();
                let mut cursor = LogicalCursor::new(0);
                assert_eq!(drain(&mut cursor, &slot, whole), slot);
                let last = slot.last().unwrap().0;
                assert_eq!(cursor.position(), last);
                // Still in the slot, but sent.
                assert_eq!(drain(&mut cursor, &slot, whole), []);
                assert_eq!(cursor.acknowledge(u64::MAX), Some(last));
                assert_eq!(cursor.acknowledge(5), Some(5));
                cursor.confirmed_lsn = last;
                assert_eq!(cursor.acknowledge(u64::MAX), None);
            }
        }

        // Nothing is confirmed that was not seen, however far ahead the client starts or claims to be.
        let mut cursor = LogicalCursor::new(25);
        assert_eq!(cursor.acknowledge(25), None);
        let slot: Vec<LogicalRow> = tx(10, 9000).chain(tx(20, 3)).chain(tx(25, 2)).chain(tx(30, 3)).collect();
        assert_eq!(drain(&mut cursor, &slot, false), slot[9003..]);
        assert_eq!(cursor.acknowledge(22), Some(22));
    }

    #[test]
    fn a_primary_is_followed_only_if_its_wal_continues_ours() {
        let at = |id: &str, timeline| Upstream {
            system_id: id.into(),
            timeline,
        };
        let history = parse_history("1\t0/50\tx\n2\t0/0\tx\n\nx\n3\t0/90\ty z\n");
        assert_eq!(history, [(1, 0x50), (3, 0x90)]);
        let (a1, a4, b1) = (at("7", 1), at("7", 4), at("8", 1));
        for (known, timeline, lsn, primary, ok) in [
            (None, 1, 5, &a1, true),
            (Some(&a1), 1, 5, &a1, true),
            (Some(&a1), 1, 0, &b1, false),
            (Some(&a1), 2, 5, &a1, false),
            (None, 2, 0, &a1, false),
            (Some(&a1), 1, 0x50, &a4, true),
            (Some(&a1), 1, 0x51, &a4, false),
            (Some(&a1), 2, 5, &a4, false),
            (None, 2, 0, &a4, true),
            (None, 3, 0x90, &a4, true),
            (None, 1, 0, &at("7", u32::MAX), false),
        ] {
            let result = check_primary(known, timeline, lsn, primary, &history);
            assert_eq!(result.is_ok(), ok, "{timeline} {lsn:x} {primary:?}: {result:?}");
        }
    }

    #[test]
    fn lsn_format_and_strict_parse() {
        assert_eq!(format_lsn(0), "0/0");
        assert_eq!(format_lsn(0x1_0000_0042), "1/42");
        assert_eq!(parse_lsn_strict("0/0"), Some(0));
        assert_eq!(parse_lsn_strict("1/42"), Some(0x1_0000_0042));
        assert_eq!(parse_lsn_strict("ffffffff/ffffffff"), Some(u64::MAX));
        assert_eq!(parse_lsn_strict("0/1A0"), Some(0x1A0));
        for bad in ["", "0", "/0", "0/", "123456789/0", "0/123456789", "0/G", "0/1/2"] {
            assert_eq!(parse_lsn_strict(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn startup_info_replication_modes_and_rejections() {
        let make = |rep: Option<&str>| build_startup_frame("postgres", "app", rep, None);
        assert_eq!(parse_startup_info(&make(None)).unwrap().replication, None);
        for v in ["true", "TRUE", "on", "ON", "yes", "1"] {
            assert_eq!(
                parse_startup_info(&make(Some(v))).unwrap().replication,
                Some(ReplicationMode::Physical),
                "value {v}"
            );
        }
        assert_eq!(
            parse_startup_info(&make(Some("database")))
                .unwrap()
                .replication,
            Some(ReplicationMode::Database)
        );
        for v in ["false", "off", "no", "0"] {
            assert_eq!(parse_startup_info(&make(Some(v))).unwrap().replication, None);
        }
        let info = parse_startup_info(&make(Some("bogus"))).unwrap();
        assert_eq!(info.invalid_replication.as_deref(), Some("bogus"));
        assert_eq!(info.replication, None);

        // The engine and admission must never disagree on who or what was asked for.
        let raw = |params: &[u8]| {
            let mut frame = (params.len() as u32 + 8).to_be_bytes().to_vec();
            frame.extend_from_slice(&196_608u32.to_be_bytes());
            frame.extend_from_slice(params);
            parse_startup_info(&frame)
        };
        for twice in [
            &b"user\0alice\0user\0postgres\0\0"[..],
            b"user\0alice\0database\0a\0database\0b\0\0",
        ] {
            assert!(raw(twice).is_err());
        }
        let info = raw(b"user\0alice\0\0").unwrap();
        assert_eq!((&*info.database, &*info.sql_database), ("alice", "postgres"));
        let info = raw(b"user\0alice\0database\0app\0\0").unwrap();
        assert_eq!((&*info.database, &*info.sql_database), ("app", "app"));
        assert_eq!(raw(b"database\0app\0\0").unwrap().user, "");
    }

    #[test]
    fn primary_url_parsing_tls_fail_closed_and_ipv6() {
        let tcp = parse_primary_url("postgresql://alice:p%40ss@127.0.0.1:54321/app?sslmode=disable")
            .unwrap();
        assert_eq!(tcp.user, "alice");
        assert_eq!(tcp.password_str(), "p@ss");
        assert_eq!(tcp.database, "app");
        assert!(matches!(
            tcp.addr,
            PrimaryTransportAddr::Tcp { ref host, port: 54321 } if host == "127.0.0.1"
        ));

        // Bracketed IPv6 accepted
        let v6 = parse_primary_url("postgres://[::1]:54321/postgres?sslmode=disable").unwrap();
        assert!(matches!(
            v6.addr,
            PrimaryTransportAddr::Tcp { ref host, port: 54321 } if host == "::1"
        ));

        // M5: Unbracketed IPv6 rejected
        assert!(parse_primary_url("postgres://::1/postgres").is_err());
        assert!(parse_primary_url("postgres://2001:db8::1/postgres").is_err());

        // C1: TLS sslmode & channel_binding=require fail closed
        for bad_tls in [
            "postgres://postgres:pw@127.0.0.1:5432/postgres?sslmode=require",
            "postgres://postgres:pw@127.0.0.1:5432/postgres?sslmode=verify-ca",
            "postgres://postgres:pw@127.0.0.1:5432/postgres?sslmode=verify-full",
            "postgres://postgres:pw@127.0.0.1:5432/postgres?sslmode=prefer",
            "postgres://postgres:pw@127.0.0.1:5432/postgres?sslmode=disable&channel_binding=require",
            "postgres://postgres:pw@127.0.0.1:5432/postgres?sslmode=bogus",
        ] {
            assert!(
                parse_primary_url(bad_tls).is_err(),
                "must fail closed on {bad_tls}"
            );
        }

        #[cfg(unix)]
        {
            let uds = parse_primary_url(
                "postgres://postgres@localhost:54321/mydb?host=/tmp/bg-123-abcd&sslmode=disable",
            )
            .unwrap();
            assert_eq!(uds.user, "postgres");
            assert_eq!(uds.database, "mydb");
            assert!(matches!(
                uds.addr,
                PrimaryTransportAddr::Unix { ref socket_path }
                    if socket_path == &PathBuf::from("/tmp/bg-123-abcd/.s.PGSQL.54321")
            ));
        }

        assert!(parse_primary_url("http://127.0.0.1:5432").is_err());
        assert!(parse_primary_url("postgres://127.0.0.1:0/db").is_err());
    }

    #[test]
    fn parse_bgrp_timeline_validates_trailing_trailer_and_ignores_embedded_magic() {
        // Fake image with "BGRP" embedded inside body (does not end at body.len()) -> default 1
        let mut img = vec![0u8; 40];
        img[0..8].copy_from_slice(b"BGDB0001");
        img.extend_from_slice(b"BGRP");
        img.push(1);
        img.extend_from_slice(&9u32.to_le_bytes());
        img.extend_from_slice(&100u64.to_le_bytes());
        img.extend_from_slice(&100u64.to_le_bytes());
        img.push(0); // 0 slots
        img.extend_from_slice(b"extra-row-bytes");
        img.extend_from_slice(&0u32.to_le_bytes()); // crc
        assert_eq!(parse_bgrp_timeline(&img), 1);

        // Real trailing BGRP with timeline = 4 right before 4-byte CRC
        let mut real = vec![0u8; 40];
        real[0..8].copy_from_slice(b"BGDB0001");
        real.extend_from_slice(b"some table data containing BGRP bytes");
        real.extend_from_slice(b"BGRP");
        real.push(1);
        real.extend_from_slice(&4u32.to_le_bytes());
        real.extend_from_slice(&512u64.to_le_bytes());
        real.extend_from_slice(&256u64.to_le_bytes());
        real.push(0); // 0 slots
        real.extend_from_slice(&0u32.to_le_bytes()); // crc
        assert_eq!(parse_bgrp_timeline(&real), 4);
    }

    #[test]
    fn repl_command_tokenizer_handles_quotes_and_options() {
        let toks = tokenize_repl_cmd(
            "CREATE_REPLICATION_SLOT \"my\"\"slot\" TEMPORARY LOGICAL test_decoding (SNAPSHOT 'nothing')",
        )
        .unwrap();
        assert_eq!(
            toks,
            vec![
                ReplToken::Word("CREATE_REPLICATION_SLOT".into()),
                ReplToken::QuotedIdent("my\"slot".into()),
                ReplToken::Word("TEMPORARY".into()),
                ReplToken::Word("LOGICAL".into()),
                ReplToken::Word("test_decoding".into()),
                ReplToken::LParen,
                ReplToken::Word("SNAPSHOT".into()),
                ReplToken::QuotedLit("nothing".into()),
                ReplToken::RParen,
            ]
        );
    }
}
