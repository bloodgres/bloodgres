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
    MAX_PARSED_SCRAM_ITERATIONS, base64_decode, base64_encode, csprng_bytes, ct_eq, hmac_sha256,
    pbkdf2_hmac_sha256, sha256, zeroize_bytes,
};
use crate::ffi::{Engine, Error, FeedStatus, PG_EPOCH_UNIX_MICROS, Result, Session};
use crate::server::{ClientTransport, deadline_after, shut_down_poisoned};

/// Maximum size of a Simple Query (`'Q'`) or control message accepted by the walsender.
const MAX_WALSENDER_MSG_BYTES: usize = 1024 * 1024;
/// Maximum size of a backend frame accepted by the standby WAL receiver (matches 64 MiB WAL read).
const MAX_WALRECV_FRAME_BYTES: usize = 64 * 1024 * 1024 + 4096;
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
/// Connect / auth handshake timeout for the standby WAL receiver.
const WALRECV_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// WAL v3 frame constants matching `blood/pkg/bloodgres/src/persist.blood` & `pitr13.blood`.
const WAL_V3_FRAME_MIN_BYTES: usize = 52;
const WAL_V3_FRAME_LSN_OFFSET: usize = 32;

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
    Denied,
    Failed,
}

/// Verify that `username` holds `rolsuper` or `rolreplication` in `pg_catalog.pg_roles`.
pub(crate) fn check_replication_privilege(
    engine: &Engine,
    username: &str,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<ReplPrivResult> {
    if username.is_empty() {
        return Ok(ReplPrivResult::Allowed);
    }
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
    if extract_pg_error(&startup_reply).is_some() {
        return Ok(ReplPrivResult::Failed);
    }

    let pipeline = build_param_query_pipeline(
        "SELECT rolsuper, rolreplication FROM pg_catalog.pg_roles WHERE rolname = $1",
        &[username],
        1,
    );
    let Some(query_reply) = exchange_internal(&mut session, &pipeline, deadline, shutdown)? else {
        return Ok(ReplPrivResult::Failed);
    };
    if let Some((code, _)) = extract_pg_error(&query_reply) {
        if code == "42P01" {
            return Ok(if username == "postgres" {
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
    if row.len() != 2 {
        return Ok(ReplPrivResult::Failed);
    }
    let is_super = row[0]
        .as_deref()
        .is_some_and(|v| v == "t" || v.eq_ignore_ascii_case("true"));
    let is_repl = row[1]
        .as_deref()
        .is_some_and(|v| v == "t" || v.eq_ignore_ascii_case("true"));
    if is_super || is_repl {
        Ok(ReplPrivResult::Allowed)
    } else {
        Ok(ReplPrivResult::Denied)
    }
}

/// Query `SELECT pg_is_in_recovery()` via an internal session.
pub(crate) fn query_is_in_recovery(engine: &Engine) -> bool {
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

/// Shared server-level metadata exposed to walsender connections.
pub(crate) struct WalsenderContext {
    pub(crate) system_id: Arc<str>,
    pub(crate) timeline: Arc<AtomicU32>,
}

/// Generate a stable 64-bit PostgreSQL-style decimal cluster system identifier.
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

/// Walk concatenated Blood WAL v3 frames and return the final frame's `lsn` (`offset 32`, LE).
fn scan_wal_v3_last_lsn(wal_bytes: &[u8]) -> Option<u64> {
    if wal_bytes.is_empty() {
        return None;
    }
    let mut at = 0usize;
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
        last_lsn = Some(lsn);
        at += flen;
    }
    last_lsn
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
    /// Privileged internal session (connected as bootstrap superuser on `database`) for catalog
    /// & replication metadata queries after the walsender privilege gate has succeeded.
    admin_session: Option<Session>,
    /// User-scoped internal SQL session (for `replication=database` normal SQL passthrough).
    sql_session: Option<Session>,
    /// Temporary replication slots created by this walsender, dropped on disconnect.
    temp_slots: Vec<String>,
}

impl<'a> WalsenderState<'a> {
    fn ensure_admin_session(&mut self) -> Result<&mut Session> {
        if self.admin_session.is_none() {
            let mut s = self.engine.open_session()?;
            let db = if self.database.is_empty() {
                "postgres"
            } else {
                &self.database
            };
            let startup = build_startup_frame("", db, None, None);
            let deadline = deadline_after(Duration::from_secs(5));
            let reply = exchange_internal(&mut s, &startup, deadline, self.shutdown)?;
            if reply.is_none()
                || reply
                    .as_deref()
                    .and_then(extract_pg_error)
                    .is_some()
            {
                return Err(io::Error::other("failed to initialize internal replication session").into());
            }
            self.admin_session = Some(s);
        }
        Ok(self.admin_session.as_mut().expect("admin session initialized"))
    }

    fn ensure_sql_session(&mut self) -> Result<std::result::Result<&mut Session, (String, String)>> {
        if self.sql_session.is_none() {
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
            self.sql_session = Some(s);
        }
        Ok(Ok(self.sql_session.as_mut().expect("sql session initialized")))
    }

    fn admin_simple_query(&mut self, sql: &str) -> Result<PgQueryOutcome> {
        let deadline = deadline_after(Duration::from_secs(10));
        let shutdown = self.shutdown;
        let session = self.ensure_admin_session()?;
        let frame = build_simple_query_frame(sql);
        let Some(reply) = exchange_internal(session, &frame, deadline, shutdown)? else {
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
        let session = self.ensure_admin_session()?;
        let pipeline = build_param_query_pipeline(sql, params, max_rows);
        let Some(reply) = exchange_internal(session, &pipeline, deadline, shutdown)? else {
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

    // Send standard PG v3.0 startup handshake: AuthenticationOk + ParameterStatus +
    // BackendKeyData + ReadyForQuery('I').
    let handshake = build_walsender_handshake();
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
            ClientFrame::Frame { tag, body }
                if state.mode == ReplicationMode::Database
                    && matches!(tag, b'P' | b'B' | b'D' | b'E' | b'C' | b'H' | b'S') =>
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
    let timeline = state.ctx.timeline.load(Ordering::Acquire).to_string();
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
    // CREATE_REPLICATION_SLOT <name> [TEMPORARY] {PHYSICAL | LOGICAL <plugin>} [...]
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
            let cur_tli = state.ctx.timeline.load(Ordering::Acquire);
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
                let Some(wal_end) = scan_wal_v3_last_lsn(&wal_bytes) else {
                    let _ = state.send_error_and_ready(
                        "XX001",
                        "corrupt WAL v3 frame header encountered while streaming",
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
                if handle_standby_copy_data(&mut state.io, &body, cursor_lsn, state.shutdown) {
                    last_keepalive = Instant::now();
                } else {
                    return Ok(WalsenderStep::Abort);
                }
            }
            ClientFrame::Frame { .. } => {}
        }
    }
}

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
    if init_reply.is_none() || init_reply.as_deref().and_then(extract_pg_error).is_some() {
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
    let mut last_keepalive = Instant::now();
    let get_changes_pipeline = build_param_query_pipeline(
        "SELECT lsn, xid, data FROM pg_logical_slot_get_changes($1, NULL, NULL)",
        &[slot_name],
        0,
    );

    loop {
        if state.shutdown.load(Ordering::Acquire) {
            return Ok(WalsenderStep::Abort);
        }
        if state.engine.is_poisoned() {
            shut_down_poisoned(state.shutdown, None);
            return Ok(WalsenderStep::Abort);
        }

        let mut sent_any = false;
        let deadline = deadline_after(Duration::from_secs(5));
        if let Some(reply) =
            exchange_internal(&mut slot_sess, &get_changes_pipeline, deadline, state.shutdown)?
        {
            if let Some((code, msg)) = extract_pg_error(&reply) {
                let _ = state.send_error_and_ready(&code, &msg);
                return Ok(WalsenderStep::Continue);
            }
            if let Some(rows) = parse_data_rows(&reply) {
                for row in rows {
                    let lsn = row
                        .first()
                        .and_then(|v| v.as_deref())
                        .and_then(parse_lsn_strict)
                        .unwrap_or(cursor_lsn);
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
                if handle_standby_copy_data(&mut state.io, &body, cursor_lsn, state.shutdown) {
                    last_keepalive = Instant::now();
                } else {
                    return Ok(WalsenderStep::Abort);
                }
            }
            ClientFrame::Frame { .. } => {}
        }
    }
}

/// Process a client `CopyData ('d')` payload during `CopyBoth`. Returns `false` if writing a
/// keepalive reply failed.
fn handle_standby_copy_data(
    io: &mut BufferedTransport<'_>,
    body: &[u8],
    wal_end: u64,
    shutdown: &AtomicBool,
) -> bool {
    // Standby status update ('r'): 34 bytes = [b'r'][write:8][flush:8][apply:8][time:8][reply:1]
    if body.len() >= 34 && body[0] == b'r' {
        let reply_requested = body[33];
        if reply_requested != 0 {
            let ka = build_keepalive_frame(wal_end, now_pg_micros(), false);
            return io.write_all_checked(&ka, shutdown);
        }
    }
    true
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
    fn password_str(&self) -> &str {
        self.password
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }
}

/// Parse a `postgres://` or `postgresql://` primary URL supporting loopback/remote TCP and
/// `?host=/path/to/socket_dir` Unix domain sockets.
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
            Some((u, p)) => (
                percent_decode(u)?,
                Some(percent_decode(p)?.into_bytes()),
            ),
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
                _ => {}
            }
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
    fn connect(addr: &PrimaryTransportAddr) -> io::Result<Self> {
        match addr {
            PrimaryTransportAddr::Tcp { host, port } => {
                let mut last_err = None;
                for sock in (host.as_str(), *port).to_socket_addrs()? {
                    match TcpStream::connect_timeout(&sock, WALRECV_CONNECT_TIMEOUT) {
                        Ok(s) => {
                            let _ = s.set_nodelay(true);
                            return Ok(Self::Tcp(s));
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(last_err.unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::AddrNotAvailable, "could not resolve primary host")
                }))
            }
            #[cfg(unix)]
            PrimaryTransportAddr::Unix { socket_path } => {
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

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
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

    fn read_frame(&mut self, wait: Duration, stop: &AtomicBool, shutdown: &AtomicBool) -> RecvFrame {
        if let Some(frame) = self.try_pop() {
            return frame;
        }
        let deadline = deadline_after(wait);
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

        let established =
            match run_wal_receiver_session(&engine, &endpoint, &stop, &shutdown) {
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
    let Ok(stream) = RecvStream::connect(&endpoint.addr) else {
        return Ok(false);
    };
    let _ = stream.set_write_timeout(Some(WALRECV_CONNECT_TIMEOUT));
    let mut client = RecvClient::new(stream);

    // 1. StartupMessage with replication=database
    let startup = build_startup_frame(
        &endpoint.user,
        &endpoint.database,
        Some("database"),
        Some(&endpoint.application_name),
    );
    if client.write_all(&startup).is_err() {
        return Ok(false);
    }

    // 2. Complete authentication (Trust / Cleartext / SCRAM-SHA-256) through ReadyForQuery
    if !complete_client_auth(&mut client, endpoint.password_str(), stop, shutdown) {
        return Ok(false);
    }

    // 3. IDENTIFY_SYSTEM
    if client
        .write_all(&build_simple_query_frame("IDENTIFY_SYSTEM"))
        .is_err()
    {
        return Ok(false);
    }
    if !drain_until_ready(&mut client, stop, shutdown) {
        return Ok(false);
    }

    // 4. Determine standby starting LSN and send START_REPLICATION <lsn>
    let mut current_lsn = query_standby_start_lsn(engine)?;
    let start_cmd = format!("START_REPLICATION {}", format_lsn(current_lsn));
    if client
        .write_all(&build_simple_query_frame(&start_cmd))
        .is_err()
    {
        return Ok(false);
    }

    // Wait for CopyBothResponse ('W')
    loop {
        match client.read_frame(WALRECV_CONNECT_TIMEOUT, stop, shutdown) {
            RecvFrame::Frame { tag: b'W', .. } => break,
            RecvFrame::Frame { tag: b'N' | b'S', .. } => continue,
            _ => return Ok(false),
        }
    }

    // Streaming established! Send an initial standby status update right away.
    let mut last_status = Instant::now();
    let init_status = build_standby_status_frame(current_lsn, now_pg_micros(), false);
    if client.write_all(&init_status).is_err() {
        return Ok(true);
    }

    // 5. Continuous streaming receive & atomic WAL apply loop
    while !stop.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
        match client.read_frame(Duration::from_millis(50), stop, shutdown) {
            RecvFrame::Timeout => {
                if last_status.elapsed() >= STANDBY_STATUS_INTERVAL {
                    let st = build_standby_status_frame(current_lsn, now_pg_micros(), false);
                    if client.write_all(&st).is_err() {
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
                                if client.write_all(&st).is_err() {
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
                        if client.write_all(&st).is_err() {
                            break;
                        }
                        last_status = Instant::now();
                    }
                }
            }
            RecvFrame::Frame { tag: b'c', .. } => {
                let _ = client.write_all(&copy_done_frame());
                break;
            }
            RecvFrame::Frame { tag: b'N' | b'S', .. } => {}
            _ => break,
        }
    }

    // Best-effort clean protocol shutdown when stopping or promoting.
    let mut bye = copy_done_frame();
    bye.extend_from_slice(&[b'X', 0, 0, 0, 4]);
    let _ = client.write_all(&bye);
    client.stream.shutdown();
    Ok(true)
}

fn complete_client_auth(
    client: &mut RecvClient,
    password: &str,
    stop: &AtomicBool,
    shutdown: &AtomicBool,
) -> bool {
    let mut expected_server_sig: Option<[u8; 32]> = None;
    let mut scram_client_first_bare = String::new();
    let mut scram_client_nonce = String::new();

    loop {
        match client.read_frame(WALRECV_CONNECT_TIMEOUT, stop, shutdown) {
            RecvFrame::Frame { tag: b'R', body } => {
                if body.len() < 4 {
                    return false;
                }
                let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                match code {
                    0 => {
                        // AuthenticationOk — if we ran SCRAM, server signature must have matched.
                        if expected_server_sig.is_some() {
                            return false;
                        }
                    }
                    3 => {
                        // AuthenticationCleartextPassword
                        let mut pw_body = Vec::with_capacity(password.len() + 1);
                        pw_body.extend_from_slice(password.as_bytes());
                        pw_body.push(0);
                        let frame = encode_frame(b'p', &pw_body);
                        zeroize_bytes(&mut pw_body);
                        if client.write_all(&frame).is_err() {
                            return false;
                        }
                    }
                    10 => {
                        // AuthenticationSASL
                        let mechs = &body[4..];
                        let has_scram = mechs
                            .split(|&b| b == 0)
                            .any(|m| m == b"SCRAM-SHA-256");
                        if !has_scram {
                            return false;
                        }
                        let mut nonce_raw = [0u8; 18];
                        if csprng_bytes(&mut nonce_raw).is_err() {
                            return false;
                        }
                        scram_client_nonce = base64_encode(&nonce_raw);
                        scram_client_first_bare = format!("n=,r={scram_client_nonce}");
                        let client_first = format!("n,,{scram_client_first_bare}");
                        let mut resp_body = Vec::with_capacity(32 + client_first.len());
                        resp_body.extend_from_slice(b"SCRAM-SHA-256\0");
                        resp_body.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
                        resp_body.extend_from_slice(client_first.as_bytes());
                        if client.write_all(&encode_frame(b'p', &resp_body)).is_err() {
                            return false;
                        }
                    }
                    11 => {
                        // AuthenticationSASLContinue
                        let Ok(server_first) = std::str::from_utf8(&body[4..]) else {
                            return false;
                        };
                        let Some((full_nonce, salt, iters)) =
                            parse_scram_server_first(server_first, &scram_client_nonce)
                        else {
                            return false;
                        };
                        let mut salted = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iters);
                        let mut client_key = hmac_sha256(&salted, b"Client Key");
                        let stored_key = sha256(&client_key);
                        let without_proof = format!("c=biws,r={full_nonce}");
                        let auth_msg =
                            format!("{scram_client_first_bare},{server_first},{without_proof}");
                        let mut client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
                        let mut proof = [0u8; 32];
                        for i in 0..32 {
                            proof[i] = client_key[i] ^ client_sig[i];
                        }
                        let mut server_key = hmac_sha256(&salted, b"Server Key");
                        let srv_sig = hmac_sha256(&server_key, auth_msg.as_bytes());
                        zeroize_bytes(&mut salted);
                        zeroize_bytes(&mut client_key);
                        zeroize_bytes(&mut client_sig);
                        zeroize_bytes(&mut server_key);
                        expected_server_sig = Some(srv_sig);

                        let client_final = format!("{without_proof},p={}", base64_encode(&proof));
                        if client
                            .write_all(&encode_frame(b'p', client_final.as_bytes()))
                            .is_err()
                        {
                            return false;
                        }
                    }
                    12 => {
                        // AuthenticationSASLFinal
                        let Some(expected) = expected_server_sig.take() else {
                            return false;
                        };
                        let Ok(server_final) = std::str::from_utf8(&body[4..]) else {
                            return false;
                        };
                        let Some(sig_b64) = server_final.strip_prefix("v=") else {
                            return false;
                        };
                        let Some(sig_bytes) = base64_decode(sig_b64) else {
                            return false;
                        };
                        if !ct_eq(&sig_bytes, &expected) {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            RecvFrame::Frame {
                tag: b'S' | b'K' | b'N',
                ..
            } => {}
            RecvFrame::Frame { tag: b'Z', .. } => return expected_server_sig.is_none(),
            _ => return false,
        }
    }
}

fn parse_scram_server_first(
    server_first: &str,
    client_nonce: &str,
) -> Option<(String, Vec<u8>, u32)> {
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
    if !(1..=MAX_PARSED_SCRAM_ITERATIONS).contains(&iters) {
        return None;
    }
    Some((full_nonce.to_owned(), salt, iters))
}

fn drain_until_ready(client: &mut RecvClient, stop: &AtomicBool, shutdown: &AtomicBool) -> bool {
    loop {
        match client.read_frame(WALRECV_CONNECT_TIMEOUT, stop, shutdown) {
            RecvFrame::Frame { tag: b'Z', .. } => return true,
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

fn build_walsender_handshake() -> Vec<u8> {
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
    let mut rand_bytes = [0u8; 8];
    let _ = csprng_bytes(&mut rand_bytes);
    let pid = (i32::from_be_bytes([rand_bytes[0], rand_bytes[1], rand_bytes[2], rand_bytes[3]])
        & 0x7FFF_FFFF)
        .max(1);
    let secret =
        i32::from_be_bytes([rand_bytes[4], rand_bytes[5], rand_bytes[6], rand_bytes[7]]);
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
        match session.feed(input, &mut scratch)? {
            FeedStatus::Ok(written) => {
                input = &[];
                if written == 0 {
                    return Ok(None);
                }
                reply.extend_from_slice(&scratch[..written]);
                if frames_have_ready_for_query(&reply) {
                    return Ok(Some(reply));
                }
            }
            FeedStatus::NeedMore | FeedStatus::Terminated => return Ok(None),
            FeedStatus::WouldBlock => {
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
        assert_eq!(
            parse_startup_info(&make(None)).unwrap().replication,
            None
        );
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
            assert_eq!(
                parse_startup_info(&make(Some(v))).unwrap().replication,
                None
            );
        }
        assert!(matches!(
            parse_startup_info(&make(Some("bogus"))),
            Err(StartupParseError::InvalidReplication(_))
        ));
    }

    #[test]
    fn primary_url_parsing_tcp_and_unix() {
        let tcp = parse_primary_url("postgresql://alice:p%40ss@127.0.0.1:54321/app?sslmode=disable")
            .unwrap();
        assert_eq!(tcp.user, "alice");
        assert_eq!(tcp.password_str(), "p@ss");
        assert_eq!(tcp.database, "app");
        assert!(matches!(
            tcp.addr,
            PrimaryTransportAddr::Tcp { ref host, port: 54321 } if host == "127.0.0.1"
        ));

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
