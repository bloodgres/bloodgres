//! Helpers shared by the v0.6.2 regression tests: scratch directories, an in-process SQL session, and
//! a raw PostgreSQL v3.0 wire client that shows exactly which frames the server sent.
#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bloodgres::{Engine, FeedStatus, Session};
use tokio_postgres::NoTls;

/// A scratch directory, removed on drop.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("bg062-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch dir");
        Self(root)
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Names in `dir`, sorted.
pub fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub async fn connect(url: &str) -> tokio_postgres::Client {
    try_connect(url)
        .await
        .unwrap_or_else(|e| panic!("connect: {e:?}"))
}

pub async fn try_connect(url: &str) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

/// SQLSTATE of a failed connection attempt or statement.
pub fn sqlstate(err: &tokio_postgres::Error) -> String {
    err.code()
        .map(|c| c.code().to_owned())
        .unwrap_or_else(|| format!("no SQLSTATE: {err:?}"))
}

/// The SQLSTATE a connection attempt is refused with.
pub async fn refused(url: &str) -> String {
    match try_connect(url).await {
        Ok(_) => "connected".to_owned(),
        Err(e) => sqlstate(&e),
    }
}

pub fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < limit, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// --- Frames ---

pub fn startup(params: &[(&str, &str)]) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec();
    for (k, v) in params {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut out = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(&body);
    out
}

pub fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

pub fn query(sql: &str) -> Vec<u8> {
    let mut body = sql.as_bytes().to_vec();
    body.push(0);
    frame(b'Q', &body)
}

/// Field `tag` of an `ErrorResponse` body.
pub fn error_field(body: &[u8], tag: u8) -> Option<String> {
    body.split(|&b| b == 0)
        .find(|f| f.first() == Some(&tag))
        .map(|f| String::from_utf8_lossy(&f[1..]).into_owned())
}

pub fn row_cells(body: &[u8]) -> Vec<Option<String>> {
    let n = u16::from_be_bytes([body[0], body[1]]) as usize;
    let mut at = 2;
    (0..n)
        .map(|_| {
            let len = i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
            at += 4;
            (len >= 0).then(|| {
                let cell = &body[at..at + len as usize];
                at += len as usize;
                String::from_utf8_lossy(cell).into_owned()
            })
        })
        .collect()
}

/// A raw client connection.
pub struct Raw<S: Read + Write>(pub S);

impl Raw<TcpStream> {
    pub fn tcp(port: u16) -> Self {
        let s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.set_nodelay(true).unwrap();
        Self(s)
    }
}

#[cfg(unix)]
impl Raw<std::os::unix::net::UnixStream> {
    pub fn unix(server: &bloodgres::Server) -> Self {
        let path = server
            .socket_dir()
            .join(format!(".s.PGSQL.{}", server.port()));
        let s = std::os::unix::net::UnixStream::connect(path).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        Self(s)
    }
}

impl<S: Read + Write> Raw<S> {
    pub fn send(&mut self, bytes: &[u8]) {
        self.0.write_all(bytes).expect("send");
    }

    /// The next frame, or `None` once the server has closed the connection.
    pub fn read(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut head = [0u8; 5];
        let mut got = 0;
        while got < 5 {
            match self.0.read(&mut head[got..]) {
                Ok(0) => {
                    assert_eq!(got, 0, "connection closed inside a frame header");
                    return None;
                }
                Ok(n) => got += n,
                Err(e) => panic!("read: {e}"),
            }
        }
        let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len - 4];
        self.0.read_exact(&mut body).expect("frame body");
        Some((head[0], body))
    }

    /// Frames up to and including the first with a tag in `until`.
    pub fn read_until(&mut self, until: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        loop {
            let (tag, body) = self
                .read()
                .unwrap_or_else(|| panic!("closed before {until:?}; got {out:?}"));
            out.push((tag, body));
            if until.contains(&tag) {
                return out;
            }
        }
    }

    /// Answer a cleartext password request.
    pub fn password(&mut self, password: &str) {
        let (tag, body) = self.read().expect("password request");
        assert_eq!((tag, &body[..]), (b'R', &[0, 0, 0, 3][..]), "{body:?}");
        let mut p = password.as_bytes().to_vec();
        p.push(0);
        self.send(&frame(b'p', &p));
    }

    /// Expect an `ErrorResponse` and then a closed connection: `(severity, sqlstate, message)`.
    pub fn expect_fatal(&mut self) -> (String, String, String) {
        let (tag, body) = self.read().expect("closed without an ErrorResponse");
        assert_eq!(tag, b'E', "expected ErrorResponse, got {:?}", tag as char);
        let field = |t| error_field(&body, t).unwrap_or_default();
        let out = (field(b'S'), field(b'C'), field(b'M'));
        assert!(self.read().is_none(), "connection stays open after {out:?}");
        out
    }
}

// --- In-process sessions ---

/// A `postgres` session on `engine`, without a server.
pub struct Local(pub Session);

impl Local {
    pub fn open(engine: &Engine) -> Self {
        Self::open_db(engine, "postgres")
    }

    pub fn open_db(engine: &Engine, db: &str) -> Self {
        let mut s = Self(engine.open_session().expect("session"));
        let reply = s.exchange(&startup(&[("user", "postgres"), ("database", db)]));
        assert!(reply.iter().all(|(t, _)| *t != b'E'), "startup: {reply:?}");
        s
    }

    pub fn exchange(&mut self, msg: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut input = msg;
        let mut buf = vec![0u8; 8192];
        let mut all = Vec::new();
        loop {
            match self.0.feed(input, &mut buf).expect("feed") {
                FeedStatus::Ok(n) => {
                    all.extend_from_slice(&buf[..n]);
                    let frames = split(&all);
                    if frames.last().is_some_and(|(t, _)| *t == b'Z') {
                        return frames;
                    }
                    assert!(n > 0, "no reply");
                }
                FeedStatus::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
                other => panic!("unexpected {other:?}"),
            }
            input = &[];
        }
    }

    /// Run `sql` and return its rows; panics on an error.
    pub fn sql(&mut self, sql: &str) -> Vec<Vec<Option<String>>> {
        self.try_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    /// Run `sql` and return its rows or the SQLSTATE and message it failed with.
    pub fn try_sql(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
        let reply = self.exchange(&query(sql));
        if let Some((_, body)) = reply.iter().find(|(t, _)| *t == b'E') {
            return Err(format!(
                "{} {}",
                error_field(body, b'C').unwrap_or_default(),
                error_field(body, b'M').unwrap_or_default()
            ));
        }
        Ok(reply
            .iter()
            .filter(|(t, _)| *t == b'D')
            .map(|(_, b)| row_cells(b))
            .collect())
    }

    /// The single value `sql` returns.
    pub fn one(&mut self, sql: &str) -> String {
        self.sql(sql)[0][0].clone().expect("not null")
    }
}

fn split(bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 5 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[at + 1..at + 5].try_into().unwrap()) as usize;
        if at + 1 + len > bytes.len() {
            break;
        }
        out.push((bytes[at], bytes[at + 5..at + 1 + len].to_vec()));
        at += 1 + len;
    }
    out
}
