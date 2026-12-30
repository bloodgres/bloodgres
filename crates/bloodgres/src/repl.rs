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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::auth::{
    base64_decode, base64_encode, csprng_bytes, ct_eq, hmac_sha256,
    pbkdf2_hmac_sha256_interruptible, sha256, zeroize_bytes,
};
use crate::ffi::{Engine, Error, FeedStatus, PG_EPOCH_UNIX_MICROS, Result, Session};
use crate::server::{ClientTransport, deadline_after, shut_down_poisoned};

/// Maximum size of a Simple Query (`'Q'`) or control message accepted by the walsender.
const MAX_WALSENDER_MSG_BYTES: usize = 1024 * 1024;
/// Maximum size of a backend frame accepted by the standby WAL receiver (matches 64 MiB WAL read).
const MAX_WALRECV_FRAME_BYTES: usize = 64 * 1024 * 1024 + 4096;
/// Maximum SCRAM PBKDF2 iterations accepted by the WAL receiver client (caps DoS latency).
const MAX_CLIENT_SCRAM_ITERATIONS: u32 = 1_000_000;
/// Maximum rows peeked per logical streaming batch.
const LOGICAL_STREAM_BATCH_ROWS: usize = 256;
/// Maximum unacknowledged logical rows kept in flight before pausing for standby `'r'` acks.
const MAX_UNACKED_LOGICAL_ROWS: usize = 4096;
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

type PgRows = Vec<Vec<Option<String>>>;
type PgQueryOutcome = std::result::Result<PgRows, (String, String)>;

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
    pub(crate) database: String,
    pub(crate) replication: Option<ReplicationMode>,
}

/// Failure while parsing `StartupMessage` parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartupParseError {
    Malformed(&'static str),
    InvalidReplication(String),
}

/// Parse `user`, `database`, and `replication` from a PostgreSQL v3.0 `StartupMessage` frame.
pub(crate) fn parse_startup_info(
    startup_frame: &[u8],
) -> std::result::Result<StartupInfo, StartupParseError> {
    if startup_frame.len() < 9 {
        return Err(StartupParseError::Malformed("malformed StartupMessage"));
    }
    let body = &startup_frame[8..];
    let mut off = 0usize;
    let mut user: Option<String> = None;
    let mut database: Option<String> = None;
    let mut replication: Option<Option<ReplicationMode>> = None;

    while off < body.len() {
        if body[off] == 0 {
            if off + 1 != body.len() {
                return Err(StartupParseError::Malformed(
                    "trailing bytes after StartupMessage terminator",
                ));
            }
            let user_s = user.unwrap_or_default();
            let db_s = match database {
                Some(d) if !d.is_empty() => d,
                _ if !user_s.is_empty() => user_s.clone(),
                _ => "postgres".to_owned(),
            };
            return Ok(StartupInfo {
                user: user_s,
                database: db_s,
                replication: replication.flatten(),
            });
        }
        let Some(key_rel) = body[off..].iter().position(|&b| b == 0) else {
            return Err(StartupParseError::Malformed(
                "unterminated StartupMessage key",
            ));
        };
        let key = std::str::from_utf8(&body[off..off + key_rel])
            .map_err(|_| StartupParseError::Malformed("non-UTF-8 StartupMessage key"))?;
        off += key_rel + 1;
        if off >= body.len() {
            return Err(StartupParseError::Malformed(
                "missing StartupMessage parameter value",
            ));
        }
        let Some(val_rel) = body[off..].iter().position(|&b| b == 0) else {
            return Err(StartupParseError::Malformed(
                "unterminated StartupMessage value",
            ));
        };
        let val = std::str::from_utf8(&body[off..off + val_rel])
            .map_err(|_| StartupParseError::Malformed("non-UTF-8 StartupMessage value"))?;
        off += val_rel + 1;

        match key {
            "user" => {
                if user.is_some() {
                    return Err(StartupParseError::Malformed(
                        "duplicate user parameter in StartupMessage",
                    ));
                }
                user = Some(val.to_owned());
            }
            "database" => {
                if database.is_some() {
                    return Err(StartupParseError::Malformed(
                        "duplicate database parameter in StartupMessage",
                    ));
                }
                database = Some(val.to_owned());
            }
            "replication" => {
                if replication.is_some() {
                    return Err(StartupParseError::Malformed(
                        "duplicate replication parameter in StartupMessage",
                    ));
                }
                let parsed = parse_replication_param(val)?;
                replication = Some(parsed);
            }
            _ => {}
        }
    }

    Err(StartupParseError::Malformed(
        "missing StartupMessage terminator",
    ))
}

fn parse_replication_param(
    val: &str,
) -> std::result::Result<Option<ReplicationMode>, StartupParseError> {
    if val.eq_ignore_ascii_case("true")
        || val.eq_ignore_ascii_case("on")
        || val.eq_ignore_ascii_case("yes")
        || val == "1"
    {
        Ok(Some(ReplicationMode::Physical))
    } else if val.eq_ignore_ascii_case("database") {
        Ok(Some(ReplicationMode::Database))
    } else if val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("no")
        || val == "0"
    {
        Ok(None)
    } else {
        Err(StartupParseError::InvalidReplication(format!(
            "invalid value for parameter \"replication\": \"{val}\""
        )))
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
/// `pg_catalog.pg_roles` (checking `oid = 10` for empty bootstrap username rather than
/// short-circuiting).
pub(crate) fn check_replication_privilege(
    engine: &Engine,
    username: &str,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<ReplPrivResult> {
    if username.contains('\0') {
        return Ok(ReplPrivResult::Denied);
    }
    if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Ok(ReplPrivResult::Failed);
    }

    let mut session = engine.open_session()?;
    let startup = build_startup_frame("", "postgres", None, None);
    let Some(startup_reply) = exchange_internal(&mut session, &startup, deadline, shutdown)? else {
        return Ok(ReplPrivResult::Failed);
    };
    if let Some((code, _)) = extract_pg_error(&startup_reply) {
        if code == "28000" {
            if username.is_empty() {
                // Bootstrap superuser (oid 10) is NOLOGIN.
                return Ok(ReplPrivResult::CannotLogin);
            }
            // Bootstrap role (oid 10) may have been altered NOLOGIN while another SUPERUSER LOGIN
            // role is connecting; fall back to opening the session as `username` itself (pg_roles
            // is readable by any login role, and Blood's login_role checks rolcanlogin).
            session = engine.open_session()?;
            let user_startup = build_startup_frame(username, "postgres", None, None);
            let Some(user_reply) =
                exchange_internal(&mut session, &user_startup, deadline, shutdown)?
            else {
                return Ok(ReplPrivResult::Failed);
            };
            if let Some((ucode, _)) = extract_pg_error(&user_reply) {
                if ucode == "28000" {
                    return Ok(ReplPrivResult::CannotLogin);
                }
                return Ok(ReplPrivResult::Failed);
            }
        } else {
            return Ok(ReplPrivResult::Failed);
        }
    }

    let query_msg = if username.is_empty() {
        build_simple_query_frame(
            "SELECT rolcanlogin, rolsuper, rolreplication FROM pg_catalog.pg_roles WHERE oid = 10",
        )
    } else {
        build_param_query_pipeline(
            "SELECT rolcanlogin, rolsuper, rolreplication FROM pg_catalog.pg_roles WHERE rolname = $1",
            &[username],
            1,
        )
    };
    let Some(query_reply) = exchange_internal(&mut session, &query_msg, deadline, shutdown)? else {
        return Ok(ReplPrivResult::Failed);
    };
    if let Some((code, _)) = extract_pg_error(&query_reply) {
        if code == "42P01" {
            return Ok(if username.is_empty() || username == "postgres" {
                ReplPrivResult::Allowed
            } else {
                ReplPrivResult::Denied
            });
        }
        return Ok(ReplPrivResult::Failed);
    }

    let Some(rows) = parse_data_rows(&query_reply) else {
        return Ok(ReplPrivResult::Failed);
    };
    let Some(row) = rows.first() else {
        return Ok(ReplPrivResult::Denied);
    };
    if row.len() != 3 {
        return Ok(ReplPrivResult::Failed);
    }
    let parse_bool = |cell: &Option<String>| {
        cell.as_deref()
            .is_some_and(|v| v == "t" || v.eq_ignore_ascii_case("true"))
    };
    let can_login = parse_bool(&row[0]);
    let is_super = parse_bool(&row[1]);
    let is_repl = parse_bool(&row[2]);
    if !can_login {
        return Ok(ReplPrivResult::CannotLogin);
    }
    if is_super || is_repl {
        Ok(ReplPrivResult::Allowed)
    } else {
        Ok(ReplPrivResult::Denied)
    }
}

/// Query `SELECT pg_is_in_recovery()` directly from Blood via an internal session.
pub(crate) fn query_is_in_recovery(engine: &Engine) -> bool {
    if engine.is_poisoned() {
        return false;
    }
    let shutdown = AtomicBool::new(false);
    let deadline = deadline_after(Duration::from_secs(2));
    let Ok(mut session) = engine.open_session() else {
        return false;
    };
    let startup = build_startup_frame("", "postgres", None, None);
    let Ok(Some(startup_reply)) = exchange_internal(&mut session, &startup, deadline, &shutdown)
    else {
        return false;
    };
    if extract_pg_error(&startup_reply).is_some() {
        return false;
    }
    let query = build_simple_query_frame("SELECT pg_is_in_recovery()");
    let Ok(Some(reply)) = exchange_internal(&mut session, &query, deadline, &shutdown) else {
        return false;
    };
    parse_data_rows(&reply)
        .and_then(|rows| rows.into_iter().next())
        .and_then(|mut row| row.drain(..).next().flatten())
        .is_some_and(|v| v == "t" || v.eq_ignore_ascii_case("true"))
}

/// Query the real persisted WAL timeline of `engine` by inspecting the trailing `"BGRP"` section
/// of [`Engine::dump_image`], defaulting to `1` if no `"BGRP"` section is present.
pub(crate) fn query_engine_timeline(engine: &Engine) -> u32 {
    if engine.is_poisoned() {
        return 1;
    }
    match engine.dump_image() {
        Ok(img) => parse_bgrp_timeline(&img),
        Err(_) => 1,
    }
}

/// Strictly parse the trailing `"BGRP"` replication trailer from a `BGDB0001` snapshot image,
/// verifying exact end-of-body alignment at `image.len() - 4` before the CRC32C checksum.
pub(crate) fn parse_bgrp_timeline(image: &[u8]) -> u32 {
    // 40-byte BGDB0001 header + 4-byte trailing CRC32C.
    if image.len() < 44 || &image[0..8] != b"BGDB0001" {
        return 1;
    }
    let body = &image[40..image.len() - 4];
    if body.len() < 22 {
        return 1;
    }
    // Scan right-to-left for `"BGRP"` so table payloads containing the 4 bytes cannot spoof it,
    // and verify the entire section parses strictly to exact end-of-body.
    let mut pos = body.len() - 4;
    loop {
        if &body[pos..pos + 4] == b"BGRP"
            && let Some(tl) = validate_bgrp_at(&body[pos + 4..])
        {
            return tl;
        }
        if pos == 0 {
            break;
        }
        pos -= 1;
    }
    1
}

fn read_leb128_u64(data: &[u8], off: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    while shift < 64 {
        let b = *data.get(*off)?;
        *off += 1;
        v |= u64::from(b & 0x7F) << shift;
        if b < 0x80 {
            return Some(v);
        }
        shift += 7;
    }
    None
}

fn read_bgrp_str<'a>(data: &'a [u8], off: &mut usize) -> Option<&'a str> {
    let n = usize::try_from(read_leb128_u64(data, off)?).ok()?;
    let slice = data.get(*off..off.checked_add(n)?)?;
    *off += n;
    std::str::from_utf8(slice).ok()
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

/// Shared server-level metadata exposed to walsender connections.
pub(crate) struct WalsenderContext {
    pub(crate) system_id: Arc<str>,
    pub(crate) timeline: Arc<AtomicU32>,
    pub(crate) was_standby: Arc<AtomicBool>,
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

struct WalsenderState<'a> {
    io: BufferedTransport<'a>,
    engine: Engine,
    shutdown: &'a AtomicBool,
    ctx: &'a WalsenderContext,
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
    fn current_timeline(&self) -> u32 {
        // Refresh cached timeline if engine transitioned out of standby (e.g., direct `engine().promote()`).
        if self.ctx.was_standby.load(Ordering::Acquire) && !query_is_in_recovery(&self.engine) {
            let tl = query_engine_timeline(&self.engine);
            self.ctx.timeline.store(tl, Ordering::Release);
            self.ctx.was_standby.store(false, Ordering::Release);
        }
        self.ctx.timeline.load(Ordering::Acquire)
    }

    fn ensure_admin_session(&mut self) -> Result<&mut Session> {
        if self.admin_session.is_none() {
            let mut s = self.engine.open_session()?;
            // M1: Physical replication NEVER binds to or auto-creates `self.database`.
            let db = match self.mode {
                ReplicationMode::Physical => "postgres",
                ReplicationMode::Database => {
                    if self.database.is_empty() {
                        "postgres"
                    } else {
                        &self.database
                    }
                }
            };
            let startup = build_startup_frame("", db, None, None);
            let deadline = deadline_after(Duration::from_secs(5));
            let reply = exchange_internal(&mut s, &startup, deadline, self.shutdown)?;
            if reply
                .as_deref()
                .and_then(extract_pg_error)
                .is_some_and(|(c, _)| c == "28000")
                && !self.user.is_empty()
            {
                s = self.engine.open_session()?;
                let user_startup = build_startup_frame(&self.user, db, None, None);
                let user_reply =
                    exchange_internal(&mut s, &user_startup, deadline, self.shutdown)?;
                if user_reply.is_none()
                    || user_reply.as_deref().and_then(extract_pg_error).is_some()
                {
                    return Err(io::Error::other(
                        "failed to initialize internal replication session",
                    )
                    .into());
                }
            } else if reply.is_none() || reply.as_deref().and_then(extract_pg_error).is_some() {
                return Err(
                    io::Error::other("failed to initialize internal replication session").into(),
                );
            }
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
    ctx: &WalsenderContext,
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
        ctx,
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
                return;
            }
            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
                shut_down_poisoned(shutdown, Some(&e));
                return;
            }
            Err(e) => {
                let err = build_error_response("FATAL", "XX000", &e.to_string());
                let _ = state.io.write_all_checked(&err, shutdown);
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
            FeedStatus::Terminated => return Ok(false),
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
    let xlogpos = state.current_wal_lsn_str()?;
    let timeline = state.current_timeline().to_string();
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
        Some(state.ctx.system_id.as_ref()),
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
    let cur_tli = state.current_timeline();
    // L4: Timeline 1 has no history file (58P01); promoted/PITR timelines 2..=cur_tli return
    // standard PG 2-column history content (`filename`, `content`).
    if tli >= 2 && tli <= cur_tli {
        let filename = format!("{tli:08X}.history");
        let mut content = String::new();
        for prev in 1..tli {
            let _ = writeln!(content, "{prev}\t0/0\tpromoted");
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
            let cur_tli = state.current_timeline();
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

    // Verify physical slot if requested.
    if let Some(ref slot) = slot_name {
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
    }

    run_physical_streaming(state, start_lsn)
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
        match state.engine.wal_read_since(cursor_lsn) {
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

/// H3: Delivery-safe, bounded logical streaming:
/// - Peeks at most `LOGICAL_STREAM_BATCH_ROWS` (256) new rows per poll via
///   `pg_logical_slot_peek_changes` (capped at `MAX_UNACKED_LOGICAL_ROWS` in flight).
/// - Emits `XLogData ('w')` frames without prematurely advancing `confirmed_flush_lsn`.
/// - Advances the slot via `pg_logical_slot_get_changes($1, $2, NULL)` ONLY when the client
///   acknowledges `flush_lsn` via Standby Status Update (`'r'`), so disconnects before `'r'`
///   preserve unacknowledged events intact in the slot.
/// - Aborts cleanly on `exchange_internal` timeout so a desynchronized session is never reused.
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
    let mut slot_sess = state.engine.open_session()?;
    let startup = build_startup_frame("", &slot_db, None, None);
    let init_reply = exchange_internal(
        &mut slot_sess,
        &startup,
        deadline_after(Duration::from_secs(5)),
        state.shutdown,
    )?;
    let init_failed = if init_reply
        .as_deref()
        .and_then(extract_pg_error)
        .is_some_and(|(c, _)| c == "28000")
        && !state.user.is_empty()
    {
        slot_sess = state.engine.open_session()?;
        let user_startup = build_startup_frame(&state.user, &slot_db, None, None);
        let user_reply = exchange_internal(
            &mut slot_sess,
            &user_startup,
            deadline_after(Duration::from_secs(5)),
            state.shutdown,
        )?;
        user_reply.is_none() || user_reply.as_deref().and_then(extract_pg_error).is_some()
    } else {
        init_reply.is_none() || init_reply.as_deref().and_then(extract_pg_error).is_some()
    };
    if init_failed {
        return Ok(if state.send_error_and_ready(
            "XX000",
            "failed to open logical replication database session",
        ) {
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

    let mut cursor_lsn = start_lsn;
    let mut confirmed_lsn = 0u64;
    let mut sent_skip = 0usize;
    let mut last_keepalive = Instant::now();

    loop {
        if state.shutdown.load(Ordering::Acquire) {
            return Ok(WalsenderStep::Abort);
        }
        if state.engine.is_poisoned() {
            shut_down_poisoned(state.shutdown, None);
            return Ok(WalsenderStep::Abort);
        }

        let mut sent_any = false;
        if sent_skip < MAX_UNACKED_LOGICAL_ROWS {
            let limit = (sent_skip + LOGICAL_STREAM_BATCH_ROWS).min(MAX_UNACKED_LOGICAL_ROWS);
            let peek_sql = format!(
                "SELECT lsn, xid, data FROM pg_logical_slot_peek_changes($1, NULL, {limit})"
            );
            let peek_pipeline = build_param_query_pipeline(&peek_sql, &[slot_name], 0);
            let deadline = deadline_after(Duration::from_secs(5));
            let Some(reply) =
                exchange_internal(&mut slot_sess, &peek_pipeline, deadline, state.shutdown)?
            else {
                // H3: never reuse a timed-out/desynced internal session.
                return Ok(WalsenderStep::Abort);
            };
            if let Some((code, msg)) = extract_pg_error(&reply) {
                let _ = state.send_error_and_ready(&code, &msg);
                return Ok(WalsenderStep::Continue);
            }
            if let Some(rows) = parse_data_rows(&reply) {
                for row in rows.into_iter().skip(sent_skip) {
                    let lsn = row
                        .first()
                        .and_then(|v| v.as_deref())
                        .and_then(parse_lsn_strict)
                        .unwrap_or(cursor_lsn);
                    sent_skip += 1;
                    if start_lsn > 0 && lsn < start_lsn {
                        continue;
                    }
                    let data = row.get(2).and_then(|v| v.as_deref()).unwrap_or("");
                    let frame = build_xlog_data_frame(lsn, lsn, now_pg_micros(), data.as_bytes());
                    if !state.io.write_all_checked(&frame, state.shutdown) {
                        return Ok(WalsenderStep::Abort);
                    }
                    cursor_lsn = cursor_lsn.max(lsn);
                    last_keepalive = Instant::now();
                    sent_any = true;
                }
            }
        }

        if last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            let ka = build_keepalive_frame(cursor_lsn, now_pg_micros(), false);
            if !state.io.write_all_checked(&ka, state.shutdown) {
                return Ok(WalsenderStep::Abort);
            }
            last_keepalive = Instant::now();
        }

        let wait = if sent_any {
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
                    handle_standby_copy_data(&mut state.io, &body, cursor_lsn, state.shutdown)
                else {
                    return Ok(WalsenderStep::Abort);
                };
                if let Some(flush_lsn) = ack_opt {
                    if body.len() == 34 && body[33] != 0 {
                        last_keepalive = Instant::now();
                    }
                    let ack_lsn = flush_lsn.min(cursor_lsn);
                    if ack_lsn > confirmed_lsn {
                        let ack_str = format_lsn(ack_lsn);
                        let adv_pipeline = build_param_query_pipeline(
                            "SELECT lsn FROM pg_logical_slot_get_changes($1, $2, NULL)",
                            &[slot_name, &ack_str],
                            0,
                        );
                        let deadline = deadline_after(Duration::from_secs(5));
                        let Some(reply) = exchange_internal(
                            &mut slot_sess,
                            &adv_pipeline,
                            deadline,
                            state.shutdown,
                        )?
                        else {
                            return Ok(WalsenderStep::Abort);
                        };
                        if let Some((code, msg)) = extract_pg_error(&reply) {
                            let _ = state.send_error_and_ready(&code, &msg);
                            return Ok(WalsenderStep::Continue);
                        }
                        let consumed = parse_data_rows(&reply).map(|r| r.len()).unwrap_or(0);
                        confirmed_lsn = ack_lsn;
                        sent_skip = sent_skip.saturating_sub(consumed);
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
    while !stop.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
        if engine.is_poisoned() {
            shut_down_poisoned(&shutdown, None);
            break;
        }

        let established = match run_wal_receiver_session(&engine, &endpoint, &stop, &shutdown) {
            Ok(est) => est,
            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => {
                shut_down_poisoned(&shutdown, Some(&e));
                break;
            }
            Err(_) => false,
        };

        if stop.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
            break;
        }
        if established {
            backoff = WALRECV_INITIAL_BACKOFF;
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
    if let Ok(mut sess) = engine.open_session() {
        let startup = build_startup_frame("", "postgres", None, None);
        if let Ok(Some(s_reply)) = exchange_internal(&mut sess, &startup, deadline, &shutdown)
            && extract_pg_error(&s_reply).is_none()
        {
            let q = build_simple_query_frame(
                "SELECT COALESCE(pg_last_wal_replay_lsn(), pg_current_wal_lsn())",
            );
            if let Ok(Some(q_reply)) = exchange_internal(&mut sess, &q, deadline, &shutdown)
                && let Some(lsn) = parse_data_rows(&q_reply)
                    .and_then(|rows| rows.into_iter().next())
                    .and_then(|mut row| row.drain(..).next().flatten())
                    .and_then(|s| parse_lsn_strict(&s))
            {
                return Ok(lsn);
            }
        }
    }
    engine.apply_wal_frames(&[])
}

fn run_wal_receiver_session(
    engine: &Engine,
    endpoint: &PrimaryEndpoint,
    stop: &AtomicBool,
    shutdown: &AtomicBool,
) -> Result<bool> {
    // H2: One single absolute deadline covers connect + auth + IDENTIFY_SYSTEM + CopyBoth setup
    // so a malicious/trickling peer cannot reset timeouts indefinitely with 'N'/'S' frames.
    let handshake_deadline = deadline_after(WALRECV_CONNECT_TIMEOUT);

    let Ok(stream) = RecvStream::connect(&endpoint.addr, handshake_deadline, stop, shutdown) else {
        return Ok(false);
    };
    let mut client = RecvClient::new(stream);

    // 1. M1: Physical replication startup (`replication=true`)
    let startup = build_startup_frame(
        &endpoint.user,
        &endpoint.database,
        Some("true"),
        Some(&endpoint.application_name),
    );
    if client.write_all_by(&startup, handshake_deadline).is_err() {
        return Ok(false);
    }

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
        return Ok(false);
    }

    // 3. M1: IDENTIFY_SYSTEM with response validation (`systemid`, `timeline >= 1`, `xlogpos`)
    if client
        .write_all_by(
            &build_simple_query_frame("IDENTIFY_SYSTEM"),
            handshake_deadline,
        )
        .is_err()
    {
        return Ok(false);
    }
    if !read_and_validate_identify_system(&mut client, handshake_deadline, stop, shutdown) {
        return Ok(false);
    }

    // 4. Determine standby starting LSN and send START_REPLICATION <lsn>
    let mut current_lsn = query_standby_start_lsn(engine)?;
    let start_cmd = format!("START_REPLICATION {}", format_lsn(current_lsn));
    if client
        .write_all_by(&build_simple_query_frame(&start_cmd), handshake_deadline)
        .is_err()
    {
        return Ok(false);
    }

    // Wait for CopyBothResponse ('W') under the same handshake deadline.
    loop {
        match client.read_frame_until(handshake_deadline, stop, shutdown) {
            RecvFrame::Frame { tag: b'W', .. } => break,
            RecvFrame::Frame { tag: b'N' | b'S', .. } => continue,
            _ => return Ok(false),
        }
    }

    // Streaming established! Send an initial standby status update right away.
    let mut last_status = Instant::now();
    let init_status = build_standby_status_frame(current_lsn, now_pg_micros(), false);
    if client
        .write_all_by(&init_status, deadline_after(Duration::from_secs(2)))
        .is_err()
    {
        return Ok(true);
    }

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
                                    break;
                                }
                                last_status = Instant::now();
                            }
                            Err(e @ (Error::Trap { .. } | Error::Poisoned)) => return Err(e),
                            Err(_) => break,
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
            _ => break,
        }
    }

    // H2: Skip `bye` on forced shutdown, and bound it tightly (50ms) during promotion.
    if !shutdown.load(Ordering::Acquire) {
        let mut bye = copy_done_frame();
        bye.extend_from_slice(&[b'X', 0, 0, 0, 4]);
        let _ = client.write_all_by(&bye, deadline_after(WALRECV_BYE_TIMEOUT));
    }
    client.stream.shutdown();
    Ok(true)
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

/// M1 + H2: Read and validate the `IDENTIFY_SYSTEM` response under `deadline`: requires a
/// DataRow with valid decimal `systemid`, `timeline >= 1`, and valid `xlogpos` LSN.
fn read_and_validate_identify_system(
    client: &mut RecvClient,
    deadline: Instant,
    stop: &AtomicBool,
    shutdown: &AtomicBool,
) -> bool {
    let mut valid_row = false;
    loop {
        match client.read_frame_until(deadline, stop, shutdown) {
            RecvFrame::Frame { tag: b'D', body } => {
                let mut raw = Vec::with_capacity(5 + body.len());
                raw.push(b'D');
                raw.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
                raw.extend_from_slice(&body);
                if let Some(rows) = parse_data_rows(&raw)
                    && let Some(row) = rows.first()
                    && row.len() >= 3
                {
                    let sysid_ok = row[0]
                        .as_deref()
                        .is_some_and(|s| !s.is_empty() && s.parse::<u64>().is_ok());
                    let tl_ok = row[1]
                        .as_deref()
                        .and_then(|s| s.parse::<u32>().ok())
                        .is_some_and(|t| t >= 1);
                    let lsn_ok = row[2].as_deref().and_then(parse_lsn_strict).is_some();
                    valid_row = sysid_ok && tl_ok && lsn_ok;
                }
            }
            RecvFrame::Frame { tag: b'Z', .. } => return valid_row,
            RecvFrame::Frame { tag: b'E', .. } => return false,
            RecvFrame::Frame { .. } => {}
            _ => return false,
        }
    }
}

// ---------------------------------------------------------------------------
// PG v3.0 Wire Frame Builders & Parsers
// ---------------------------------------------------------------------------

fn encode_frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(tag);
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn build_startup_frame(
    user: &str,
    database: &str,
    replication: Option<&str>,
    application_name: Option<&str>,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(64 + user.len() + database.len());
    body.extend_from_slice(&196_608u32.to_be_bytes());
    body.extend_from_slice(b"user\0");
    body.extend_from_slice(user.as_bytes());
    body.push(0);
    body.extend_from_slice(b"database\0");
    body.extend_from_slice(database.as_bytes());
    body.push(0);
    if let Some(rep) = replication {
        body.extend_from_slice(b"replication\0");
        body.extend_from_slice(rep.as_bytes());
        body.push(0);
    }
    if let Some(app) = application_name {
        body.extend_from_slice(b"application_name\0");
        body.extend_from_slice(app.as_bytes());
        body.push(0);
    }
    body.push(0);

    let len = (body.len() + 4) as u32;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    frame
}

fn build_simple_query_frame(sql: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(sql.len() + 1);
    body.extend_from_slice(sql.as_bytes());
    body.push(0);
    encode_frame(b'Q', &body)
}

fn build_param_query_pipeline(sql: &str, params: &[&str], max_rows: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(128 + sql.len());

    // Parse ('P')
    let mut parse_body = Vec::with_capacity(1 + sql.len() + 1 + 2 + 4 * params.len());
    parse_body.push(0);
    parse_body.extend_from_slice(sql.as_bytes());
    parse_body.push(0);
    parse_body.extend_from_slice(&(params.len() as u16).to_be_bytes());
    for _ in params {
        parse_body.extend_from_slice(&PG_OID_TEXT.to_be_bytes());
    }
    out.extend_from_slice(&encode_frame(b'P', &parse_body));

    // Bind ('B')
    let mut bind_body = Vec::with_capacity(32);
    bind_body.push(0);
    bind_body.push(0);
    bind_body.extend_from_slice(&(params.len() as u16).to_be_bytes());
    for _ in params {
        bind_body.extend_from_slice(&0u16.to_be_bytes());
    }
    bind_body.extend_from_slice(&(params.len() as u16).to_be_bytes());
    for p in params {
        bind_body.extend_from_slice(&(p.len() as i32).to_be_bytes());
        bind_body.extend_from_slice(p.as_bytes());
    }
    bind_body.extend_from_slice(&1u16.to_be_bytes());
    bind_body.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&encode_frame(b'B', &bind_body));

    // Execute ('E')
    let mut exec_body = Vec::with_capacity(5);
    exec_body.push(0);
    exec_body.extend_from_slice(&max_rows.to_be_bytes());
    out.extend_from_slice(&encode_frame(b'E', &exec_body));

    // Sync ('S')
    out.extend_from_slice(&encode_frame(b'S', &[]));
    out
}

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

fn exchange_internal(
    session: &mut Session,
    message: &[u8],
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let mut input = message;
    let mut scratch = vec![0u8; 4096];
    let mut reply = Vec::new();
    loop {
        if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Ok(None);
        }
        match session.feed_inner(input, &mut scratch)? {
            (FeedStatus::Ok(written), _) => {
                input = &[];
                if written == 0 {
                    return Ok((!reply.is_empty()).then_some(reply));
                }
                reply.extend_from_slice(&scratch[..written]);
                if frames_have_ready_for_query(&reply) || extract_pg_error(&reply).is_some() {
                    return Ok(Some(reply));
                }
            }
            (FeedStatus::NeedMore, _) => return Ok(None),
            (FeedStatus::Terminated, written) => {
                if written > 0 {
                    reply.extend_from_slice(&scratch[..written]);
                }
                return Ok((!reply.is_empty()).then_some(reply));
            }
            (FeedStatus::WouldBlock, _) => {
                input = &[];
                if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
                    return Ok(None);
                }
                let rem = deadline
                    .checked_duration_since(Instant::now())
                    .unwrap_or(Duration::ZERO);
                if rem.is_zero() {
                    return Ok(None);
                }
                thread::sleep(rem.min(Duration::from_millis(1)));
            }
        }
    }
}

fn frames_have_ready_for_query(bytes: &[u8]) -> bool {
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
            return false;
        }
        if tag == b'Z' {
            return true;
        }
        pos += 1 + len;
    }
    false
}

fn extract_pg_error(bytes: &[u8]) -> Option<(String, String)> {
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
            return Some(("XX000".to_owned(), "malformed backend frame".to_owned()));
        }
        if tag == b'E' {
            let body = &bytes[pos + 5..pos + 1 + len];
            let mut code = String::from("XX000");
            let mut msg = String::new();
            let mut off = 0usize;
            while off < body.len() && body[off] != 0 {
                let ft = body[off];
                off += 1;
                let end = body[off..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| off + p)
                    .unwrap_or(body.len());
                let val = String::from_utf8_lossy(&body[off..end]);
                match ft {
                    b'C' => code = val.into_owned(),
                    b'M' => msg = val.into_owned(),
                    _ => {}
                }
                off = (end + 1).min(body.len());
            }
            if msg.is_empty() {
                let _ = write!(msg, "database error ({code})");
            }
            return Some((code, msg));
        }
        pos += 1 + len;
    }
    None
}

fn parse_data_rows(bytes: &[u8]) -> Option<PgRows> {
    let mut rows = Vec::new();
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
        if tag == b'D' {
            let body = &bytes[pos + 5..pos + 1 + len];
            if body.len() < 2 {
                return None;
            }
            let ncols = u16::from_be_bytes([body[0], body[1]]) as usize;
            let mut at = 2usize;
            let mut row = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                if at + 4 > body.len() {
                    return None;
                }
                let clen = i32::from_be_bytes([
                    body[at],
                    body[at + 1],
                    body[at + 2],
                    body[at + 3],
                ]);
                at += 4;
                if clen < 0 {
                    row.push(None);
                } else {
                    let ulen = clen as usize;
                    if at + ulen > body.len() {
                        return None;
                    }
                    let txt = std::str::from_utf8(&body[at..at + ulen]).ok()?.to_owned();
                    row.push(Some(txt));
                    at += ulen;
                }
            }
            rows.push(row);
        }
        pos += 1 + len;
    }
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(matches!(
            parse_startup_info(&make(Some("bogus"))),
            Err(StartupParseError::InvalidReplication(_))
        ));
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
