//! In-process sessions the server itself uses to read the catalogs: role credentials, privileges,
//! databases, and WAL positions.
//!
//! These must keep working whatever happens to the role `postgres`. It can be renamed or set
//! `NOLOGIN`, and the engine then refuses a session under that name. [`open_admin`] moves on to
//! another superuser, and if none may log in, to the roles recorded in a database image.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::auth::zeroize_bytes;
use crate::ffi::{Engine, FeedStatus, Result, Session};

const PG_OID_TEXT: u32 = 25;
/// `pg_authid.oid` of the bootstrap superuser, whatever it is called.
pub(crate) const BOOTSTRAP_ROLE_OID: u32 = 10;

pub(crate) type PgRows = Vec<Vec<Option<String>>>;
pub(crate) type PgQueryOutcome = std::result::Result<PgRows, (String, String)>;

/// A role as stored in the `"BGSC"` section of a database image.
pub(crate) struct RoleRecord {
    pub(crate) oid: u32,
    pub(crate) name: String,
    pub(crate) is_superuser: bool,
    pub(crate) can_create_db: bool,
    pub(crate) can_login: bool,
    /// `None` is SQL `NULL`.
    pub(crate) password: Option<String>,
}

impl Drop for RoleRecord {
    fn drop(&mut self) {
        if let Some(p) = self.password.take() {
            zeroize_bytes(&mut p.into_bytes());
        }
    }
}

/// Roles, with the amount of WAL written and the time when they were read.
type CachedRoles = (u64, Instant, Arc<Vec<RoleRecord>>);

/// What [`open_admin`] remembers about an engine between calls.
#[derive(Default)]
pub(crate) struct AdminCache {
    /// A superuser that could log in when the bootstrap role could not.
    stand_in: Mutex<Option<String>>,
    /// Roles read from an image, when, and [`Engine::wal_bytes_written`] before it was taken. Role
    /// changes are WAL-logged, so that number tells of them, but possibly a moment before they can be
    /// seen, which [`ROLES_MAX_AGE`] covers.
    roles: Mutex<Option<CachedRoles>>,
}

const ROLES_MAX_AGE: Duration = Duration::from_secs(1);

/// Outcome of [`open_admin`].
pub(crate) enum Admin {
    /// A session with superuser rights.
    Session(Session),
    /// No superuser may log in. All roles, for callers that can do with those.
    NoLogin(Arc<Vec<RoleRecord>>),
    /// Timed out, shut down, or refused for an unrelated reason.
    Failed,
}

/// Open a session with superuser rights in database `db`, which must exist: the engine creates
/// databases on first use.
pub(crate) fn open_admin(
    engine: &Engine,
    db: &str,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<Admin> {
    enum Try {
        Opened(Session),
        Refused,
        Failed,
    }
    let open_as = |user: &str| -> Result<Try> {
        let mut session = engine.open_session()?;
        let startup = build_startup_frame(user, db, None, None);
        let Some(reply) = exchange_internal(&mut session, &startup, deadline, shutdown)? else {
            return Ok(Try::Failed);
        };
        Ok(match extract_pg_error(&reply) {
            None => Try::Opened(session),
            Some((code, _)) if code == "28000" => Try::Refused,
            Some(_) => Try::Failed,
        })
    };
    let cache = engine.admin_cache();
    let stand_in = lock(&cache.stand_in).clone();

    // No name stands for the bootstrap superuser, which may have been renamed.
    for user in stand_in.as_deref().into_iter().chain(["", "postgres"]) {
        // The role `postgres` need not be the bootstrap superuser any more.
        match open_as(user)? {
            Try::Opened(mut session) => {
                if user.is_empty() || is_superuser(&mut session, deadline, shutdown)? {
                    return Ok(Admin::Session(session));
                }
            }
            Try::Refused => {}
            Try::Failed => return Ok(Admin::Failed),
        }
    }

    let Some(roles) = image_roles(engine, cache)? else {
        return Ok(Admin::Failed);
    };
    for role in roles.iter().filter(|r| r.is_superuser && r.can_login) {
        match open_as(&role.name)? {
            Try::Opened(session) => {
                *lock(&cache.stand_in) = Some(role.name.clone());
                return Ok(Admin::Session(session));
            }
            Try::Refused => {}
            Try::Failed => return Ok(Admin::Failed),
        }
    }
    Ok(Admin::NoLogin(roles))
}

/// Create database `database` with `owner` as its owner. It is no error if it exists by now.
pub(crate) fn create_database_for(
    engine: &Engine,
    owner: &str,
    database: &str,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> std::result::Result<(), ()> {
    let Ok(Admin::Session(mut session)) = open_admin(engine, "postgres", deadline, shutdown) else {
        return Err(());
    };
    let sql = format!(
        "CREATE DATABASE {} OWNER {}",
        quote_identifier(database),
        quote_identifier(owner)
    );
    match query_rows(&mut session, &build_simple_query_frame(&sql), deadline, shutdown) {
        Ok(Some(Ok(_))) => Ok(()),
        Ok(Some(Err((code, _)))) if code == "42P04" => Ok(()),
        _ => Err(()),
    }
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_superuser(
    session: &mut Session,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<bool> {
    let query = build_simple_query_frame(
        "SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user",
    );
    Ok(query_rows(session, &query, deadline, shutdown)?
        .and_then(std::result::Result::ok)
        .and_then(|rows| rows.first()?.first()?.as_deref().map(parse_bool))
        .unwrap_or(false))
}

pub(crate) fn parse_bool(text: &str) -> bool {
    text == "t" || text.eq_ignore_ascii_case("true")
}

/// Run an already encoded query. `None` if it timed out, was aborted, or the reply is malformed; the
/// session must not be used again after that.
pub(crate) fn query_rows(
    session: &mut Session,
    query: &[u8],
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<Option<PgQueryOutcome>> {
    let Some(reply) = exchange_internal(session, query, deadline, shutdown)? else {
        return Ok(None);
    };
    if let Some(err) = extract_pg_error(&reply) {
        return Ok(Some(Err(err)));
    }
    Ok(parse_data_rows(&reply).map(Ok))
}

/// Every role, read from a database image, or `None` if there is no usable image (it may exceed the
/// size limit).
///
/// Taking an image is expensive and this can be reached before authentication, so the lock is held
/// throughout: simultaneous callers share one image instead of each taking their own.
fn image_roles(engine: &Engine, cache: &AdminCache) -> Result<Option<Arc<Vec<RoleRecord>>>> {
    let mut cached = lock(&cache.roles);
    let wal = engine.wal_bytes_written();
    if let Some((at, taken, roles)) = cached.as_ref()
        && *at == wal
        && taken.elapsed() < ROLES_MAX_AGE
    {
        return Ok(Some(Arc::clone(roles)));
    }
    let taken = Instant::now();
    let image = match engine.dump_image() {
        Ok(image) => image,
        Err(e @ (crate::Error::Trap { .. } | crate::Error::Poisoned)) => return Err(e),
        Err(_) => return Ok(None),
    };
    let Some(roles) = parse_bgsc_roles(&image) else {
        return Ok(None);
    };
    let roles = Arc::new(roles);
    *cached = Some((wal, taken, Arc::clone(&roles)));
    Ok(Some(roles))
}

/// Roles in the `"BGSC"` security section of a `BGDB0001` image, or `None` if there is no section in
/// a known version.
///
/// The section follows the table data and is searched from the end, so bytes in a table cannot stand
/// in for it. What follows it is SQL text, which cannot contain the zero bytes that the required
/// bootstrap role record is made of.
fn parse_bgsc_roles(image: &[u8]) -> Option<Vec<RoleRecord>> {
    if image.len() < 48 || &image[..8] != b"BGDB0001" {
        return None;
    }
    let body = &image[40..image.len() - 4];
    (0..body.len() - 3)
        .rev()
        .filter(|&at| &body[at..at + 4] == b"BGSC")
        .find_map(|at| parse_roles_at(&body[at + 4..]))
}

fn parse_roles_at(data: &[u8]) -> Option<Vec<RoleRecord>> {
    let mut off = 1usize;
    let has_configs = match data.first()? {
        1 => false,
        2 => true,
        _ => return None,
    };
    let u32_at = |off: &mut usize| -> Option<u32> {
        let bytes = data.get(*off..off.checked_add(4)?)?;
        *off += 4;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let count = read_leb128_u64(data, &mut off)?;
    let mut roles: Vec<RoleRecord> = Vec::new();
    for _ in 0..count {
        let oid = u32_at(&mut off)?;
        let name = read_bgrp_str(data, &mut off)?.to_owned();
        let flags = *data.get(off)?;
        off += 1;
        if oid == 0 || name.is_empty() || flags & 0xC0 != 0 {
            return None;
        }
        u32_at(&mut off)?; // connection limit
        let password = read_bgrp_str(data, &mut off)?;
        for _ in 0..2 {
            // member_of, admin_of
            for _ in 0..read_leb128_u64(data, &mut off)? {
                u32_at(&mut off)?;
            }
        }
        if has_configs {
            for _ in 0..read_leb128_u64(data, &mut off)?.checked_mul(3)? {
                read_bgrp_str(data, &mut off)?;
            }
        }
        if roles.iter().any(|r| r.oid == oid || r.name == name) {
            return None;
        }
        roles.push(RoleRecord {
            oid,
            name,
            is_superuser: flags & 1 != 0,
            can_create_db: flags & 8 != 0,
            can_login: flags & 16 != 0,
            password: (!password.is_empty()).then(|| password.to_owned()),
        });
    }
    roles
        .iter()
        .any(|r| r.oid == BOOTSTRAP_ROLE_OID)
        .then_some(roles)
}

pub(crate) fn encode_frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(tag);
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

pub(crate) fn build_startup_frame(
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

pub(crate) fn build_simple_query_frame(sql: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(sql.len() + 1);
    body.extend_from_slice(sql.as_bytes());
    body.push(0);
    encode_frame(b'Q', &body)
}

pub(crate) fn build_param_query_pipeline(sql: &str, params: &[&str], max_rows: u32) -> Vec<u8> {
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

pub(crate) fn exchange_internal(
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

pub(crate) fn frames_have_ready_for_query(bytes: &[u8]) -> bool {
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

pub(crate) fn extract_pg_error(bytes: &[u8]) -> Option<(String, String)> {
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

pub(crate) fn parse_data_rows(bytes: &[u8]) -> Option<PgRows> {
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

pub(crate) fn read_leb128_u64(data: &[u8], off: &mut usize) -> Option<u64> {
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

pub(crate) fn read_bgrp_str<'a>(data: &'a [u8], off: &mut usize) -> Option<&'a str> {
    let n = usize::try_from(read_leb128_u64(data, off)?).ok()?;
    let slice = data.get(*off..off.checked_add(n)?)?;
    *off += n;
    std::str::from_utf8(slice).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::deadline_after;

    fn sql(session: &mut Session, sql: &str) -> PgRows {
        query_rows(
            session,
            &build_simple_query_frame(sql),
            deadline_after(Duration::from_secs(5)),
            &AtomicBool::new(false),
        )
        .expect("engine")
        .expect("reply")
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn admin(engine: &Engine) -> Admin {
        open_admin(
            engine,
            "postgres",
            deadline_after(Duration::from_secs(5)),
            &AtomicBool::new(false),
        )
        .expect("engine")
    }

    fn session(engine: &Engine) -> Session {
        match admin(engine) {
            Admin::Session(s) => s,
            _ => panic!("no admin session"),
        }
    }

    #[test]
    fn admin_sessions_survive_a_bootstrap_role_that_cannot_log_in() {
        let engine = Engine::in_memory().expect("engine");
        let mut keep = session(&engine);
        sql(
            &mut keep,
            "CREATE ROLE plain LOGIN PASSWORD 'plain-pw';
             CREATE ROLE boss SUPERUSER LOGIN;
             ALTER ROLE plain SET work_mem = '8MB';
             ALTER ROLE postgres NOLOGIN",
        );
        // Another superuser stands in.
        let mut s = session(&engine);
        assert_eq!(sql(&mut s, "SELECT current_user")[0][0].as_deref(), Some("boss"));
        // Without one, the image still tells the roles, and follows changes.
        sql(&mut keep, "ALTER ROLE boss NOLOGIN");
        let Admin::NoLogin(roles) = admin(&engine) else {
            panic!("nobody may log in");
        };
        let role = |roles: &[RoleRecord], name: &str| {
            let r = roles.iter().find(|r| r.name == name).expect("role");
            (r.is_superuser, r.can_login, r.password.clone())
        };
        let stored = sql(&mut keep, "SELECT rolpassword FROM pg_authid WHERE rolname = 'plain'");
        assert!(stored[0][0].as_deref().expect("password").starts_with("SCRAM-SHA-256$"));
        assert_eq!(role(&roles, "plain"), (false, true, stored[0][0].clone()));
        assert_eq!(role(&roles, "postgres"), (true, false, None));
        assert_eq!(role(&roles, "boss"), (true, false, None));
        sql(&mut keep, "ALTER ROLE plain PASSWORD NULL");
        let Admin::NoLogin(roles) = admin(&engine) else {
            panic!("nobody may log in");
        };
        assert_eq!(role(&roles, "plain"), (false, true, None));
        // And back.
        sql(&mut keep, "ALTER ROLE postgres LOGIN");
        let mut s = session(&engine);
        assert_eq!(sql(&mut s, "SELECT current_user")[0][0].as_deref(), Some("postgres"));
    }

    #[test]
    fn a_renamed_bootstrap_role_and_an_impostor_are_told_apart() {
        let engine = Engine::in_memory().expect("engine");
        sql(&mut session(&engine), "CREATE ROLE boss SUPERUSER LOGIN");
        let mut boss = engine.open_session().expect("session");
        let reply = exchange_internal(
            &mut boss,
            &build_startup_frame("boss", "postgres", None, None),
            deadline_after(Duration::from_secs(5)),
            &AtomicBool::new(false),
        );
        assert!(reply.expect("engine").is_some_and(|r| extract_pg_error(&r).is_none()));
        sql(
            &mut boss,
            "ALTER ROLE postgres RENAME TO root; CREATE ROLE postgres LOGIN;
             ALTER ROLE root NOLOGIN",
        );
        let mut s = session(&engine);
        assert_eq!(sql(&mut s, "SELECT current_user")[0][0].as_deref(), Some("boss"));
    }

    #[test]
    fn table_data_cannot_pose_as_the_security_section() {
        let engine = Engine::in_memory().expect("engine");
        let mut keep = session(&engine);
        // A complete section naming only a bootstrap role with a password.
        let mut fake = b"BGSC\x01\x01\x0a\x00\x00\x00\x08postgres\x17\xff\xff\xff\xff\x04fake".to_vec();
        fake.extend_from_slice(&[0, 0]);
        assert!(parse_roles_at(&fake[4..]).is_some(), "the decoy itself is well formed");
        let hex: String = fake.iter().map(|b| format!("{b:02x}")).collect();
        sql(
            &mut keep,
            &format!(
                "CREATE TABLE t (b bytea); INSERT INTO t VALUES ('\\x{hex}'); CREATE ROLE x LOGIN"
            ),
        );
        let roles = parse_bgsc_roles(&engine.dump_image().expect("image")).expect("roles");
        assert!(roles.iter().all(|r| r.password.is_none()));
        assert!(roles.iter().any(|r| r.name == "x"));
    }
}
