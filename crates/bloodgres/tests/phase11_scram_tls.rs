//! Phase 11C integration & adversarial test suite:
//! - Pure-Rust RFC 5802 / RFC 7677 `SCRAM-SHA-256` & `SCRAM-SHA-256-PLUS` over TCP and TLS 1.3
//! - Real TLS 1.3 (`SSLRequest` -> `'S'`), RFC 5929 `tls-server-end-point` (P-256 SHA-256,
//!   P-384 SHA-384, and Ed25519 no-PLUS fallback), `require_tls` (`28000`), and plaintext + TLS
//!   `CancelRequest`
//! - `RoleLookup::Static` and `RoleLookup::EnginePgAuthid` (SQL-injection safety, unknown-role
//!   deterministic mock-salt persistence across restarts, custom iteration count)
//! - Adversarial raw-socket tests: slow-drip TLS handshake, post-handshake TLS auth slow-drip,
//!   authenticated TLS slow-drip + `LISTEN`/`NOTIFY`, GS2/downgrade/wrong-cbind/oversized/bad-proof/
//!   nested-SSL/duplicate-startup-user/clean-`close_notify`
//! - `shared_with_config` with custom non-32-hex tokens & `SharedHandle::tls_url`
//! - `bloodgres serve --auth=... --tls-cert=... --tls-key=... --require-tls` CLI end-to-end tests

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
#[cfg(feature = "tls")]
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
#[cfg(feature = "tls")]
use std::time::Instant;

use bloodgres::auth::{base64_decode, base64_encode, hmac_sha256, pbkdf2_hmac_sha256, sha256};
use bloodgres::{AuthMode, RoleLookup, ScramVerifier, Server, ServerConfig, shared_with_config};
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

#[cfg(feature = "tls")]
use std::sync::Arc;
#[cfg(feature = "tls")]
use bloodgres::TlsConfig;
#[cfg(feature = "tls")]
use tokio_postgres_rustls::MakeRustlsConnect;

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "bloodgres-p11c-{name}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create scratch dir");
        Self(root)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sqlstate(err: &tokio_postgres::Error) -> &str {
    err.code()
        .map(|c| c.code())
        .unwrap_or("<missing SQLSTATE>")
}

fn token_of(url: &str) -> &str {
    let rest = url
        .strip_prefix("postgres://postgres:")
        .expect("password in URL");
    rest.split_once('@').expect("authority").0
}

fn pg_startup(user: &str, database: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608u32.to_be_bytes());
    body.extend_from_slice(b"user\0");
    body.extend_from_slice(user.as_bytes());
    body.push(0);
    body.extend_from_slice(b"database\0");
    body.extend_from_slice(database.as_bytes());
    body.push(0);
    body.push(0);
    let mut pkt = Vec::with_capacity(4 + body.len());
    pkt.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    pkt.extend_from_slice(&body);
    pkt
}

fn pg_frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(tag);
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn sasl_initial_frame(mechanism: &str, client_first: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(mechanism.as_bytes());
    body.push(0);
    body.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
    body.extend_from_slice(client_first);
    pg_frame(b'p', &body)
}

fn read_pg_frame(stream: &mut impl Read) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).expect("read PG frame header");
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    stream.read_exact(&mut body).expect("read PG frame body");
    (hdr[0], body)
}

fn extract_error_code(body: &[u8]) -> Option<String> {
    body.split(|&b| b == 0)
        .find_map(|field| field.strip_prefix(b"C"))
        .map(|s| String::from_utf8_lossy(s).into_owned())
}

fn assert_eof(stream: &mut impl Read) {
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest);
    assert!(rest.is_empty(), "expected clean close, got trailing {rest:?}");
}

/// Build a valid client-final-message for raw SCRAM testing.
fn build_scram_client_final(
    password: &str,
    gs2_header: &str,
    cbind_data: &[u8],
    client_first_bare: &str,
    server_first: &str,
) -> (String, String) {
    let mut parts = server_first.split(',');
    let full_nonce = parts
        .next()
        .and_then(|p| p.strip_prefix("r="))
        .expect("server r=");
    let salt_b64 = parts
        .next()
        .and_then(|p| p.strip_prefix("s="))
        .expect("server s=");
    let iterations: u32 = parts
        .next()
        .and_then(|p| p.strip_prefix("i="))
        .expect("server i=")
        .parse()
        .expect("server iter");

    let salt = base64_decode(salt_b64).expect("decode salt");
    let salted = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = sha256(&client_key);
    let server_key = hmac_sha256(&salted, b"Server Key");

    let mut cbind_input = Vec::with_capacity(gs2_header.len() + cbind_data.len());
    cbind_input.extend_from_slice(gs2_header.as_bytes());
    cbind_input.extend_from_slice(cbind_data);
    let without_proof = format!("c={},r={full_nonce}", base64_encode(&cbind_input));
    let auth_msg = format!("{client_first_bare},{server_first},{without_proof}");

    let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
    let mut proof = [0u8; 32];
    for i in 0..32 {
        proof[i] = client_key[i] ^ client_sig[i];
    }
    let server_sig = hmac_sha256(&server_key, auth_msg.as_bytes());

    (
        format!("{without_proof},p={}", base64_encode(&proof)),
        format!("v={}", base64_encode(&server_sig)),
    )
}

#[cfg(feature = "tls")]
struct TestCert {
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
    cert_der: Vec<u8>,
    tls_config: TlsConfig,
}

#[cfg(feature = "tls")]
impl TestCert {
    fn p256() -> Self {
        let key =
            rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("P-256 key");
        let params =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("cert params");
        let cert = params.self_signed(&key).expect("self-sign P-256");
        let cert_pem = cert.pem().into_bytes();
        let key_pem = key.serialize_pem().into_bytes();
        let cert_der = cert.der().as_ref().to_vec();
        let tls_config = TlsConfig::from_pem_bytes(&cert_pem, &key_pem).expect("load TlsConfig");
        assert_eq!(tls_config.channel_binding_hash().map(|h| h.len()), Some(32));
        Self {
            cert_pem,
            key_pem,
            cert_der,
            tls_config,
        }
    }

    fn p384() -> Self {
        let ck = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .expect("generate P-384 self-signed cert");
        let cert_pem = ck.cert.pem().into_bytes();
        let key_pem = ck.signing_key.serialize_pem().into_bytes();
        let cert_der = ck.cert.der().as_ref().to_vec();
        let tls_config =
            TlsConfig::from_pem_bytes(&cert_pem, &key_pem).expect("load P-384 TlsConfig");
        assert_eq!(tls_config.channel_binding_hash().map(|h| h.len()), Some(48));
        Self {
            cert_pem,
            key_pem,
            cert_der,
            tls_config,
        }
    }

    fn ed25519() -> Self {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("Ed25519 key");
        let params =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("cert params");
        let cert = params.self_signed(&key).expect("self-sign Ed25519");
        let cert_pem = cert.pem().into_bytes();
        let key_pem = key.serialize_pem().into_bytes();
        let cert_der = cert.der().as_ref().to_vec();
        let tls_config =
            TlsConfig::from_pem_bytes(&cert_pem, &key_pem).expect("load Ed25519 TlsConfig");
        assert_eq!(tls_config.channel_binding_hash(), None);
        Self {
            cert_pem,
            key_pem,
            cert_der,
            tls_config,
        }
    }

    fn client_config(&self) -> rustls::ClientConfig {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(
                self.cert_der.clone(),
            ))
            .expect("add root cert");
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("client TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth()
    }

    fn make_rustls_connect(&self) -> MakeRustlsConnect {
        MakeRustlsConnect::new(self.client_config())
    }
}

#[cfg(feature = "tls")]
fn open_raw_tls_stream(
    port: u16,
    cert: &TestCert,
) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).expect("connect tcp");
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    tcp.set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    tcp.write_all(&[0, 0, 0, 8, 4, 210, 22, 47])
        .expect("send SSLRequest");
    let mut reply = [0u8; 1];
    tcp.read_exact(&mut reply).expect("read SSL reply");
    assert_eq!(&reply, b"S", "server must accept SSLRequest with 'S'");

    let server_name = rustls::pki_types::ServerName::try_from("127.0.0.1").expect("server name");
    let mut conn =
        rustls::ClientConnection::new(Arc::new(cert.client_config()), server_name).expect("conn");
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp).expect("TLS 1.3 handshake");
    }
    assert_eq!(
        conn.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3),
        "must negotiate TLS 1.3"
    );
    rustls::StreamOwned::new(conn, tcp)
}

#[cfg(feature = "tls")]
fn authenticate_raw_tls_scram_plus(
    tls_raw: &mut rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    cert: &TestCert,
    user: &str,
    database: &str,
    password: &str,
) -> (i32, i32) {
    tls_raw
        .write_all(&pg_startup(user, database))
        .expect("startup");
    tls_raw.flush().expect("flush");
    let (tag, body) = read_pg_frame(tls_raw);
    assert_eq!(tag, b'R');
    assert_eq!(&body[..4], &10u32.to_be_bytes());
    let bare = "n=,r=rawtlscramnonce123";
    let init = format!("p=tls-server-end-point,,{bare}");
    tls_raw
        .write_all(&sasl_initial_frame("SCRAM-SHA-256-PLUS", init.as_bytes()))
        .expect("sasl init");
    tls_raw.flush().expect("flush");
    let (tag, body) = read_pg_frame(tls_raw);
    assert_eq!(tag, b'R');
    assert_eq!(&body[..4], &11u32.to_be_bytes());
    let server_first = std::str::from_utf8(&body[4..]).unwrap();
    let (client_final, expected_v) = build_scram_client_final(
        password,
        "p=tls-server-end-point,,",
        cert.tls_config
            .channel_binding_hash()
            .expect("cert cbind hash"),
        bare,
        server_first,
    );
    tls_raw
        .write_all(&pg_frame(b'p', client_final.as_bytes()))
        .expect("sasl final");
    tls_raw.flush().expect("flush");
    let (tag, body) = read_pg_frame(tls_raw);
    assert_eq!(tag, b'R');
    assert_eq!(&body[..4], &12u32.to_be_bytes());
    assert_eq!(std::str::from_utf8(&body[4..]).unwrap(), expected_v);

    let mut pid = 0i32;
    let mut secret = 0i32;
    loop {
        let (tag, body) = read_pg_frame(tls_raw);
        if tag == b'K' && body.len() == 8 {
            pid = i32::from_be_bytes(body[0..4].try_into().unwrap());
            secret = i32::from_be_bytes(body[4..8].try_into().unwrap());
        } else if tag == b'Z' {
            break;
        }
    }
    assert_ne!(pid, 0);
    assert_ne!(secret, 0);
    (pid, secret)
}

// ---------------------------------------------------------------------------
// 1. Real tokio-postgres SCRAM-SHA-256 over plaintext TCP
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_scram_sha256_tcp_auth_queries_notify_and_cancel() {
    let srv = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .build()
        .expect("start SCRAM server");
    assert_eq!(srv.auth_mode(), AuthMode::ScramSha256);
    assert!(!srv.has_tls());
    assert!(srv.tls_url("app").ends_with("?sslmode=disable"));

    // L3: database name percent-encoded so `?`/`&` cannot inject URL query parameters.
    let encoded_url = srv.tcp_url("app?sslmode=require&x=1");
    assert!(
        encoded_url.contains("/app%3Fsslmode%3Drequire%26x%3D1?sslmode=disable"),
        "database name must be percent-encoded: {encoded_url}"
    );

    let port = srv.port();
    let url = srv.tcp_url("app");

    // 1. Valid password succeeds with tokio-postgres SCRAM-SHA-256!
    let (client, connection) = tokio_postgres::connect(&url, NoTls)
        .await
        .expect("SCRAM-SHA-256 connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    client
        .batch_execute(
            "CREATE TABLE scram_items (id BIGSERIAL PRIMARY KEY, label TEXT NOT NULL);
             INSERT INTO scram_items (label) VALUES ('alpha'), ('beta');",
        )
        .await
        .expect("DDL/DML over SCRAM");

    for expected in ["alpha", "beta"] {
        let row = client
            .query_one(
                "SELECT label FROM scram_items WHERE label = $1",
                &[&expected],
            )
            .await
            .expect("repeated parameterized query");
        assert_eq!(row.get::<_, &str>(0), expected);
    }

    // 2. Wrong password -> 28P01
    let wrong_url = format!("postgres://postgres:wrongpass@127.0.0.1:{port}/app?sslmode=disable");
    let wrong_err = tokio_postgres::connect(&wrong_url, NoTls)
        .await
        .err()
        .expect("wrong password must fail");
    assert_eq!(
        wrong_err.code(),
        Some(&SqlState::INVALID_PASSWORD),
        "expected 28P01, got {wrong_err:?}"
    );

    // 3. Empty password -> 28P01
    let empty_url = format!("postgres://postgres:@127.0.0.1:{port}/app?sslmode=disable");
    let empty_err = tokio_postgres::connect(&empty_url, NoTls)
        .await
        .err()
        .expect("empty password must fail");
    assert_eq!(
        empty_err.code(),
        Some(&SqlState::INVALID_PASSWORD),
        "empty password expected 28P01, got {empty_err:?}"
    );

    // 4. LISTEN / NOTIFY over SCRAM-authenticated TCP connection
    let (listener, mut listener_conn) = tokio_postgres::connect(&url, NoTls)
        .await
        .expect("connect listener");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        use futures_util::future;
        let _ = future::poll_fn(|cx| {
            while let std::task::Poll::Ready(Some(msg)) = listener_conn.poll_message(cx) {
                match msg {
                    Ok(tokio_postgres::AsyncMessage::Notification(n)) => {
                        let _ = tx.send((n.channel().to_owned(), n.payload().to_owned()));
                    }
                    Ok(_) => {}
                    Err(_) => return std::task::Poll::Ready(()),
                }
            }
            std::task::Poll::Pending
        })
        .await;
    });
    listener
        .batch_execute("LISTEN scram_events")
        .await
        .expect("LISTEN");
    client
        .batch_execute("NOTIFY scram_events, 'hello-scram'")
        .await
        .expect("NOTIFY");
    let (ch, payload) = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("notify timeout")
        .expect("notify message");
    assert_eq!(ch, "scram_events");
    assert_eq!(payload, "hello-scram");

    // 5. CancelRequest works over SCRAM-authenticated TCP connection
    let cancel_token = client.cancel_token();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel_token.cancel_query(NoTls).await.expect("cancel");
    });
    let slow_err = tokio::time::timeout(
        Duration::from_secs(5),
        client.query_one(
            "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b",
            &[],
        ),
    )
    .await
    .expect("cancel did not time out")
    .expect_err("slow query must fail with 57014");
    cancel_task.await.expect("cancel task");
    assert_eq!(sqlstate(&slow_err), "57014");

    let ok: i64 = client
        .query_one("SELECT 99", &[])
        .await
        .expect("healthy after cancel")
        .get(0);
    assert_eq!(ok, 99);
}

// ---------------------------------------------------------------------------
// 2. Real TLS 1.3 + SCRAM-SHA-256-PLUS / SCRAM-SHA-256 + require_tls
// ---------------------------------------------------------------------------

#[cfg(feature = "tls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_tls13_scram_plus_and_non_plus_large_payload_and_cancel() {
    let cert = TestCert::p256();
    let srv = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .tls(cert.tls_config.clone())
        .require_tls(true)
        .build()
        .expect("start TLS 1.3 + SCRAM server");
    assert!(srv.has_tls());
    assert!(srv.tls_url("app").ends_with("?sslmode=require"));
    assert!(
        srv.tls_url("app?sslmode=disable")
            .contains("/app%3Fsslmode%3Ddisable?sslmode=require")
    );

    // 1. Verify raw TLS 1.3 protocol version negotiated over SSLRequest -> 'S'.
    {
        let tls_raw = open_raw_tls_stream(srv.port(), &cert);
        assert_eq!(
            tls_raw.conn.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        drop(tls_raw);
    }

    // 2. Plaintext TCP rejected with SQLSTATE 28000 when require_tls = true.
    let plain_err = tokio_postgres::connect(&srv.tcp_url("app"), NoTls)
        .await
        .err()
        .expect("plaintext TCP must be rejected");
    assert_eq!(
        plain_err.code(),
        Some(&SqlState::INVALID_AUTHORIZATION_SPECIFICATION),
        "expected 28000, got {plain_err:?}"
    );
    assert!(
        plain_err.to_string().contains("no encryption")
            || plain_err
                .as_db_error()
                .is_some_and(|e| e.message().contains("no encryption")),
        "unexpected error: {plain_err:?}"
    );

    // 3. SCRAM-SHA-256-PLUS with channel_binding=require over TLS 1.3!
    let plus_url = format!("{}&channel_binding=require", srv.tls_url("app"));
    let (client, conn) = tokio_postgres::connect(&plus_url, cert.make_rustls_connect())
        .await
        .expect("TLS 1.3 + SCRAM-SHA-256-PLUS connect");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    // Queries + 300 KiB payload over TLS 1.3 (multi-record encrypted transport).
    let large = "Z".repeat(300 * 1024);
    client
        .batch_execute("CREATE TABLE tls_blobs (id BIGSERIAL PRIMARY KEY, payload TEXT NOT NULL)")
        .await
        .expect("create table");
    client
        .execute("INSERT INTO tls_blobs (payload) VALUES ($1)", &[&large])
        .await
        .expect("insert 300 KiB payload over TLS 1.3");
    let got: String = client
        .query_one("SELECT payload FROM tls_blobs", &[])
        .await
        .expect("read 300 KiB payload over TLS 1.3")
        .get(0);
    assert_eq!(got.len(), 300 * 1024);
    assert_eq!(got, large);

    // 4. SCRAM-SHA-256 (non-PLUS, channel_binding=disable -> `n,,`) over TLS 1.3!
    let non_plus_url = format!("{}&channel_binding=disable", srv.tls_url("app"));
    let (c_non_plus, conn_np) = tokio_postgres::connect(&non_plus_url, cert.make_rustls_connect())
        .await
        .expect("TLS 1.3 + SCRAM-SHA-256 (n,,) connect");
    tokio::spawn(async move {
        let _ = conn_np.await;
    });
    let cnt: i64 = c_non_plus
        .query_one("SELECT count(*) FROM tls_blobs", &[])
        .await
        .expect("query over non-PLUS TLS")
        .get(0);
    assert_eq!(cnt, 1);

    // 5. CancelRequest works BOTH over TLS (tokio-postgres CancelToken with rustls) AND over raw
    //    plaintext TCP even while require_tls = true!
    let cancel_token = client.cancel_token();
    let tls_for_cancel = cert.make_rustls_connect();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel_token
            .cancel_query(tls_for_cancel)
            .await
            .expect("TLS cancel_query");
    });
    let err1 = tokio::time::timeout(
        Duration::from_secs(5),
        client.query_one(
            "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b",
            &[],
        ),
    )
    .await
    .expect("TLS cancel timeout")
    .expect_err("must cancel with 57014");
    cancel_task.await.expect("join cancel task");
    assert_eq!(sqlstate(&err1), "57014");

    // Plaintext CancelRequest while require_tls = true + clean TLS close_notify on 'X' (L2)!
    let mut tls_raw = open_raw_tls_stream(srv.port(), &cert);
    let (pid, secret) = authenticate_raw_tls_scram_plus(
        &mut tls_raw,
        &cert,
        "postgres",
        "app",
        token_of(&srv.tls_url("app")),
    );

    let slow_sql =
        "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b\0";
    tls_raw
        .write_all(&pg_frame(b'Q', slow_sql.as_bytes()))
        .expect("send slow query");
    tls_raw.flush().expect("flush");
    std::thread::sleep(Duration::from_millis(25));

    let mut plain_cancel = TcpStream::connect(("127.0.0.1", srv.port())).expect("connect cancel");
    plain_cancel
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let mut cancel_pkt = [0u8; 16];
    cancel_pkt[0..4].copy_from_slice(&16u32.to_be_bytes());
    cancel_pkt[4..8].copy_from_slice(&80_877_102u32.to_be_bytes());
    cancel_pkt[8..12].copy_from_slice(&pid.to_be_bytes());
    cancel_pkt[12..16].copy_from_slice(&secret.to_be_bytes());
    plain_cancel
        .write_all(&cancel_pkt)
        .expect("send plaintext cancel");
    assert_eof(&mut plain_cancel);

    let mut saw_57014 = false;
    loop {
        let (tag, body) = read_pg_frame(&mut tls_raw);
        if tag == b'E' && extract_error_code(&body).as_deref() == Some("57014") {
            saw_57014 = true;
        }
        if tag == b'Z' {
            break;
        }
    }
    assert!(
        saw_57014,
        "plaintext CancelRequest must cancel TLS query even with require_tls=true"
    );

    // L2: send PG Terminate ('X') and verify clean TLS close_notify (Ok(0), NOT UnexpectedEof!).
    tls_raw.write_all(&[b'X', 0, 0, 0, 4]).expect("send X");
    tls_raw.flush().expect("flush X");
    let mut eof_buf = [0u8; 16];
    let n = tls_raw
        .read(&mut eof_buf)
        .expect("clean TLS close_notify must return Ok(0), not UnexpectedEof");
    assert_eq!(n, 0);
}

#[cfg(feature = "tls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_tls13_scram_plus_strict_mode_p384_and_ed25519_fallback() {
    // 1. ECDSA P-384 (SHA-384) -> 48-byte RFC 5929 channel binding + strict SCRAM-SHA-256-PLUS!
    let cert = TestCert::p384();
    assert_eq!(cert.tls_config.channel_binding_hash().map(|h| h.len()), Some(48));

    let srv = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256Plus)
        .tls(cert.tls_config.clone())
        .require_tls(true)
        .build()
        .expect("start strict SCRAM-SHA-256-PLUS server");

    let plus_url = format!("{}&channel_binding=require", srv.tls_url("app"));
    let (client, conn) = tokio_postgres::connect(&plus_url, cert.make_rustls_connect())
        .await
        .expect("P-384 SHA-384 SCRAM-SHA-256-PLUS must succeed");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let v: i64 = client
        .query_one("SELECT 1384", &[])
        .await
        .expect("query")
        .get(0);
    assert_eq!(v, 1384);

    let no_cb_url = format!("{}&channel_binding=disable", srv.tls_url("app"));
    assert!(
        tokio_postgres::connect(&no_cb_url, cert.make_rustls_connect())
            .await
            .is_err(),
        "ScramSha256Plus must reject client with channel_binding=disable"
    );

    // 2. LISTEN/NOTIFY works cleanly over TLS 1.3.
    let (listener, mut listener_conn) =
        tokio_postgres::connect(&plus_url, cert.make_rustls_connect())
            .await
            .expect("TLS listener connect");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        use futures_util::future;
        let _ = future::poll_fn(|cx| {
            while let std::task::Poll::Ready(Some(msg)) = listener_conn.poll_message(cx) {
                match msg {
                    Ok(tokio_postgres::AsyncMessage::Notification(n)) => {
                        let _ = tx.send((n.channel().to_owned(), n.payload().to_owned()));
                    }
                    Ok(_) => {}
                    Err(_) => return std::task::Poll::Ready(()),
                }
            }
            std::task::Poll::Pending
        })
        .await;
    });
    listener
        .batch_execute("LISTEN tls_events")
        .await
        .expect("TLS LISTEN");
    client
        .batch_execute("NOTIFY tls_events, 'hello-tls13'")
        .await
        .expect("TLS NOTIFY");
    let (ch, payload) = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("TLS notify timeout")
        .expect("TLS notify message");
    assert_eq!(ch, "tls_events");
    assert_eq!(payload, "hello-tls13");

    // 3. M4: Ed25519 certificate has NO RFC 5929 channel-binding digest:
    //    - ScramSha256Plus MUST fail validation in build()
    //    - ScramSha256 MUST advertise ONLY SCRAM-SHA-256 (NOT -PLUS) and succeed cleanly!
    let ed_cert = TestCert::ed25519();
    assert!(
        Server::in_memory_builder()
            .auth_mode(AuthMode::ScramSha256Plus)
            .tls(ed_cert.tls_config.clone())
            .build()
            .is_err(),
        "ScramSha256Plus must reject Ed25519 certificate without RFC 5929 digest"
    );
    let srv_ed = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .tls(ed_cert.tls_config.clone())
        .require_tls(true)
        .build()
        .expect("Ed25519 TLS 1.3 + SCRAM-SHA-256 server");

    // Verify wire AuthenticationSASL advertises ONLY SCRAM-SHA-256 (no -PLUS!).
    {
        let mut raw = open_raw_tls_stream(srv_ed.port(), &ed_cert);
        raw.write_all(&pg_startup("postgres", "app")).expect("startup");
        raw.flush().expect("flush");
        let (tag, body) = read_pg_frame(&mut raw);
        assert_eq!(tag, b'R');
        assert_eq!(&body[..4], &10u32.to_be_bytes());
        assert_eq!(
            &body[4..],
            b"SCRAM-SHA-256\0\0",
            "Ed25519 cert must NOT advertise SCRAM-SHA-256-PLUS"
        );
    }

    // Real tokio-postgres + tokio-postgres-rustls connects cleanly over TLS 1.3 with Ed25519!
    let (ed_client, ed_conn) =
        tokio_postgres::connect(&srv_ed.tls_url("app"), ed_cert.make_rustls_connect())
            .await
            .expect("Ed25519 TLS 1.3 + SCRAM-SHA-256 connect");
    tokio::spawn(async move {
        let _ = ed_conn.await;
    });
    assert_eq!(
        ed_client
            .query_one("SELECT 25519", &[])
            .await
            .expect("ed query")
            .get::<_, i64>(0),
        25519
    );

    // 4. TlsConfig::from_server_config + fast Server::drop with stalled TLS handshake.
    let srv_custom = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .tls(
            TlsConfig::from_server_config(
                Arc::clone(cert.tls_config.server_config()),
                cert.cert_der.clone(),
            )
            .expect("from_server_config"),
        )
        .require_tls(true)
        .build()
        .expect("custom server config");
    let mut stalled = TcpStream::connect(("127.0.0.1", srv_custom.port())).expect("connect");
    stalled
        .write_all(&[0, 0, 0, 8, 4, 210, 22, 47])
        .expect("SSLRequest");
    let mut s_reply = [0u8; 1];
    stalled.read_exact(&mut s_reply).expect("read S");
    assert_eq!(&s_reply, b"S");
    let drop_start = Instant::now();
    drop(srv_custom);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "Server::drop must unblock stalled TLS handshake immediately, took {:?}",
        drop_start.elapsed()
    );
}

// ---------------------------------------------------------------------------
// 3. RoleLookup::Static, RoleLookup::EnginePgAuthid, M8 mock salt persistence
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_role_lookup_static_and_engine_pg_authid_and_mock_salt() {
    let mut roles = HashMap::new();
    roles.insert(
        "alice".to_owned(),
        ScramVerifier::from_password("alice-secret-123").expect("alice verifier"),
    );
    roles.insert(
        "bob".to_owned(),
        ScramVerifier::from_password("bob-secret-456").expect("bob verifier"),
    );
    roles.insert(
        "emptypw".to_owned(),
        ScramVerifier::from_password("").expect("empty verifier"),
    );

    let srv = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .role_lookup(RoleLookup::Static(roles))
        .build()
        .expect("start server with Static RoleLookup");
    // The map holds passwords; the roles themselves must exist.
    let (admin, conn) = tokio_postgres::connect(&srv.tcp_url("app"), NoTls)
        .await
        .expect("postgres login");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    admin
        .batch_execute("CREATE ROLE alice LOGIN; CREATE ROLE bob LOGIN; CREATE ROLE emptypw LOGIN")
        .await
        .expect("create the roles");
    drop(admin);
    let port = srv.port();

    for (user, pass) in [
        ("alice", "alice-secret-123"),
        ("bob", "bob-secret-456"),
        ("emptypw", ""),
        ("postgres", token_of(&srv.tcp_url("app"))),
    ] {
        let url = format!("postgres://{user}:{pass}@127.0.0.1:{port}/app?sslmode=disable");
        let (c, conn) = tokio_postgres::connect(&url, NoTls)
            .await
            .unwrap_or_else(|e| panic!("role {user} login failed: {e:?}"));
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let val: i64 = c.query_one("SELECT 7", &[]).await.expect("query").get(0);
        assert_eq!(val, 7);
    }

    let bad_alice = format!("postgres://alice:wrong@127.0.0.1:{port}/app?sslmode=disable");
    let err = tokio_postgres::connect(&bad_alice, NoTls)
        .await
        .err()
        .expect("wrong alice password");
    assert_eq!(err.code(), Some(&SqlState::INVALID_PASSWORD));

    let unknown = format!("postgres://mallory:guess@127.0.0.1:{port}/app?sslmode=disable");
    let err = tokio_postgres::connect(&unknown, NoTls)
        .await
        .err()
        .expect("unknown user must fail");
    assert_eq!(err.code(), Some(&SqlState::INVALID_PASSWORD));

    // Enumeration resistance + M8 custom iterations & persistent mock salt across disk restart!
    let probe_challenge = |port: u16, user: &str| -> (String, u32) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        s.write_all(&pg_startup(user, "app")).expect("startup");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'R');
        assert_eq!(&body[..4], &10u32.to_be_bytes());
        let bare = "n=,r=probenonce123";
        s.write_all(&sasl_initial_frame(
            "SCRAM-SHA-256",
            format!("n,,{bare}").as_bytes(),
        ))
        .expect("init");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'R', "unknown role must still receive SASLContinue");
        assert_eq!(&body[..4], &11u32.to_be_bytes());
        let server_first = std::str::from_utf8(&body[4..]).unwrap().to_owned();
        let (client_final, _) =
            build_scram_client_final("anypass", "n,,", b"", bare, &server_first);
        s.write_all(&pg_frame(b'p', client_final.as_bytes()))
            .expect("client final");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'E', "unknown role must fail after client-final");
        assert_eq!(extract_error_code(&body).as_deref(), Some("28P01"));
        assert_eof(&mut s);
        let salt = server_first
            .split(',')
            .find_map(|p| p.strip_prefix("s="))
            .expect("salt")
            .to_owned();
        let iters: u32 = server_first
            .split(',')
            .find_map(|p| p.strip_prefix("i="))
            .expect("iters")
            .parse()
            .expect("parse iters");
        (salt, iters)
    };

    let (s1, i1) = probe_challenge(port, "ghost_user");
    let (s2, i2) = probe_challenge(port, "ghost_user");
    let (s3, _) = probe_challenge(port, "other_ghost");
    assert_eq!(s1, s2, "mock salt must be deterministic for the same unknown role");
    assert_eq!((i1, i2), (4096, 4096));
    assert_ne!(s1, s3, "mock salt must differ across distinct unknown roles");

    // M8: Disk-backed SCRAM server persists mock salt key across restarts & matches custom iterations.
    let scratch = Scratch::new("mock-salt-disk");
    let db_dir = scratch.path("db");
    let (disk_salt1, disk_iters1) = {
        let disk_srv = Server::open_builder(&db_dir)
            .auth_mode(AuthMode::ScramSha256)
            .scram_iterations(8192)
            .build()
            .expect("open disk SCRAM server 1");
        probe_challenge(disk_srv.port(), "ghost_disk")
    };
    let (disk_salt2, disk_iters2) = {
        let disk_srv = Server::open_builder(&db_dir)
            .auth_mode(AuthMode::ScramSha256)
            .scram_iterations(8192)
            .build()
            .expect("open disk SCRAM server 2");
        probe_challenge(disk_srv.port(), "ghost_disk")
    };
    assert_eq!(disk_salt1, disk_salt2, "mock salt must persist across disk restart");
    assert_eq!((disk_iters1, disk_iters2), (8192, 8192));

    // RoleLookup::EnginePgAuthid when pg_authid doesn't exist yet (42P01 CatalogMissing):
    // - postgres still works via tcp_token
    // - unknown role & SQL-injection username fail cleanly with 28P01 without crashing!
    let srv_pg = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .role_auth(true)
        .build()
        .expect("start server with EnginePgAuthid");
    let (c, conn) = tokio_postgres::connect(&srv_pg.tcp_url("app"), NoTls)
        .await
        .expect("postgres fallback works when pg_authid absent");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    assert_eq!(
        c.query_one("SELECT 1", &[]).await.expect("q").get::<_, i64>(0),
        1
    );

    let sqli_user = "postgres' OR '1'='1; DROP TABLE users; --";
    let mut cfg = tokio_postgres::Config::new();
    cfg.host("127.0.0.1")
        .port(srv_pg.port())
        .user(sqli_user)
        .password(token_of(&srv_pg.tcp_url("app")))
        .dbname("app");
    let err = cfg
        .connect(NoTls)
        .await
        .err()
        .expect("SQLi username must be rejected");
    assert_eq!(err.code(), Some(&SqlState::INVALID_PASSWORD));
    assert!(!srv_pg.engine().is_poisoned());
    assert_eq!(
        c.query_one("SELECT 2", &[]).await.expect("still healthy").get::<_, i64>(0),
        2
    );

    // L8: postgres_verifier without explicit tcp_token omits password in URL, and login works!
    let custom_v = ScramVerifier::from_password("verifier-only-secret").expect("verifier");
    let srv_v = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .postgres_verifier(custom_v)
        .build()
        .expect("verifier-only server");
    let v_url = srv_v.tcp_url("app");
    assert!(
        v_url.starts_with("postgres://postgres@127.0.0.1:"),
        "verifier-only server must omit misleading random password from URL: {v_url}"
    );
    let authed_url = format!(
        "postgres://postgres:verifier-only-secret@127.0.0.1:{}/app?sslmode=disable",
        srv_v.port()
    );
    let (vc, vconn) = tokio_postgres::connect(&authed_url, NoTls)
        .await
        .expect("connect with verifier password");
    tokio::spawn(async move {
        let _ = vconn.await;
    });
    assert_eq!(vc.query_one("SELECT 42", &[]).await.unwrap().get::<_, i64>(0), 42);
}

// ---------------------------------------------------------------------------
// 4. Adversarial Raw-Socket Tests (including H1 slow-drip tests!)
// ---------------------------------------------------------------------------

#[test]
fn test_adversarial_raw_scram_plaintext() {
    let srv = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .tcp_token("super-secret-token")
        .build()
        .expect("start SCRAM server");
    let port = srv.port();

    // H3: duplicate `user` key in StartupMessage rejected cleanly with 08P01!
    {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let body = b"\0\x03\0\0user\0alice\0user\0postgres\0database\0app\0\0";
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        pkt.extend_from_slice(body);
        s.write_all(&pkt).expect("send dup user startup");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'E');
        assert_eq!(extract_error_code(&body).as_deref(), Some("08P01"));
        assert_eof(&mut s);
    }

    let open_to_sasl = || -> TcpStream {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        s.write_all(&pg_startup("postgres", "app")).expect("startup");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'R');
        assert_eq!(&body[..4], &10u32.to_be_bytes());
        assert_eq!(&body[4..], b"SCRAM-SHA-256\0\0");
        s
    };

    for (label, frame) in [
        ("bad gs2 flag", sasl_initial_frame("SCRAM-SHA-256", b"x,,n=,r=abc")),
        ("authzid forbidden", sasl_initial_frame("SCRAM-SHA-256", b"n,a=postgres,n=,r=abc")),
        ("missing comma", sasl_initial_frame("SCRAM-SHA-256", b"n,n=,r=abc")),
        ("p= without plus", sasl_initial_frame("SCRAM-SHA-256", b"p=tls-server-end-point,,n=,r=abc")),
        ("plus on plaintext", sasl_initial_frame("SCRAM-SHA-256-PLUS", b"p=tls-server-end-point,,n=,r=abc")),
        ("unknown mech", sasl_initial_frame("PLAIN", b"\0postgres\0pass")),
        ("mandatory ext m=", sasl_initial_frame("SCRAM-SHA-256", b"n,,m=foo,n=,r=abc")),
        ("empty nonce", sasl_initial_frame("SCRAM-SHA-256", b"n,,n=,r=")),
        ("bad saslname esc", sasl_initial_frame("SCRAM-SHA-256", b"n,,n=a=99,r=abc")),
        ("wrong tag Q", pg_frame(b'Q', b"SELECT 1\0")),
        ("truncated resp len", pg_frame(b'p', b"SCRAM-SHA-256\0\x00\x00")),
        ("negative resp len", pg_frame(b'p', b"SCRAM-SHA-256\0\xff\xff\xff\xff")),
        ("mismatched resp len", pg_frame(b'p', b"SCRAM-SHA-256\0\x00\x00\x00\x20short")),
    ] {
        let mut s = open_to_sasl();
        s.write_all(&frame).expect("send bad frame");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'E', "{label}: expected ErrorResponse");
        assert_eq!(
            extract_error_code(&body).as_deref(),
            Some("08P01"),
            "{label}: expected 08P01, got {body:?}"
        );
        assert_eof(&mut s);
    }

    // Oversized SASL message header (len = 1_000_000) -> 08P01
    {
        let mut s = open_to_sasl();
        let mut oversized = vec![b'p'];
        oversized.extend_from_slice(&1_000_000u32.to_be_bytes());
        s.write_all(&oversized).expect("send oversized header");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'E');
        assert_eq!(extract_error_code(&body).as_deref(), Some("08P01"));
        assert_eof(&mut s);
    }

    // Wrong client proof -> 28P01
    {
        let mut s = open_to_sasl();
        let bare = "n=,r=prooftestnonce";
        s.write_all(&sasl_initial_frame(
            "SCRAM-SHA-256",
            format!("n,,{bare}").as_bytes(),
        ))
        .expect("init");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'R');
        assert_eq!(&body[..4], &11u32.to_be_bytes());
        let server_first = std::str::from_utf8(&body[4..]).unwrap();
        let (client_final, _) =
            build_scram_client_final("super-secret-token", "n,,", b"", bare, server_first);
        let (without_p, proof_b64) = client_final.rsplit_once(",p=").unwrap();
        let mut proof_bytes = base64_decode(proof_b64).unwrap();
        proof_bytes[0] ^= 0x01;
        let bad_final = format!("{without_p},p={}", base64_encode(&proof_bytes));
        s.write_all(&pg_frame(b'p', bad_final.as_bytes()))
            .expect("send tampered proof");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'E');
        assert_eq!(extract_error_code(&body).as_deref(), Some("28P01"));
        assert_eof(&mut s);
    }

    // Wrong nonce in client-final -> 08P01
    {
        let mut s = open_to_sasl();
        let bare = "n=,r=noncetest1";
        s.write_all(&sasl_initial_frame(
            "SCRAM-SHA-256",
            format!("n,,{bare}").as_bytes(),
        ))
        .expect("init");
        let _ = read_pg_frame(&mut s);
        let bad_final = format!("c=biws,r=wrongnonce,p={}", base64_encode(&[0u8; 32]));
        s.write_all(&pg_frame(b'p', bad_final.as_bytes()))
            .expect("send bad nonce");
        let (tag, body) = read_pg_frame(&mut s);
        assert_eq!(tag, b'E');
        assert_eq!(extract_error_code(&body).as_deref(), Some("08P01"));
        assert_eof(&mut s);
    }
}

#[cfg(feature = "tls")]
#[test]
fn test_adversarial_tls_downgrade_wrong_cbind_nested_ssl_timeout_and_slow_drip() {
    let cert = TestCert::p256();
    let srv = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .tls(cert.tls_config.clone())
        .require_tls(true)
        .tcp_token("tls-secret-token")
        .auth_timeout(Duration::from_millis(350))
        .build()
        .expect("start TLS server");
    let port = srv.port();

    // 1. RFC 5802 §6 Downgrade attack: server offers SCRAM-SHA-256-PLUS, client sends `y,,`!
    {
        let mut tls = open_raw_tls_stream(port, &cert);
        tls.write_all(&pg_startup("postgres", "app")).expect("startup");
        tls.flush().expect("flush");
        let (tag, body) = read_pg_frame(&mut tls);
        assert_eq!(tag, b'R');
        assert_eq!(&body[..4], &10u32.to_be_bytes());
        assert_eq!(&body[4..], b"SCRAM-SHA-256-PLUS\0SCRAM-SHA-256\0\0");

        tls.write_all(&sasl_initial_frame(
            "SCRAM-SHA-256",
            b"y,,n=,r=downgradenonce",
        ))
        .expect("send downgrade y,,");
        tls.flush().expect("flush");
        let (tag, body) = read_pg_frame(&mut tls);
        assert_eq!(tag, b'E', "y,, downgrade MUST be rejected");
        assert_eq!(extract_error_code(&body).as_deref(), Some("08P01"));
        assert_eof(&mut tls);
    }

    // 2. Wrong channel-binding data in SCRAM-SHA-256-PLUS client-final -> 08P01!
    {
        let mut tls = open_raw_tls_stream(port, &cert);
        tls.write_all(&pg_startup("postgres", "app")).expect("startup");
        tls.flush().expect("flush");
        let _ = read_pg_frame(&mut tls);

        let bare = "n=,r=badcbindnonce";
        tls.write_all(&sasl_initial_frame(
            "SCRAM-SHA-256-PLUS",
            format!("p=tls-server-end-point,,{bare}").as_bytes(),
        ))
        .expect("init plus");
        tls.flush().expect("flush");
        let (tag, body) = read_pg_frame(&mut tls);
        assert_eq!(tag, b'R');
        assert_eq!(&body[..4], &11u32.to_be_bytes());
        let server_first = std::str::from_utf8(&body[4..]).unwrap();

        let mut wrong_cbind = cert
            .tls_config
            .channel_binding_hash()
            .expect("cbind")
            .to_vec();
        wrong_cbind[0] ^= 0xff;
        let (bad_final, _) = build_scram_client_final(
            "tls-secret-token",
            "p=tls-server-end-point,,",
            &wrong_cbind,
            bare,
            server_first,
        );
        tls.write_all(&pg_frame(b'p', bad_final.as_bytes()))
            .expect("send wrong cbind");
        tls.flush().expect("flush");
        let (tag, body) = read_pg_frame(&mut tls);
        assert_eq!(tag, b'E', "wrong channel-binding hash MUST be rejected");
        assert_eq!(extract_error_code(&body).as_deref(), Some("08P01"));
        assert_eof(&mut tls);
    }

    // 3. Nested SSLRequest inside an already-encrypted TLS 1.3 stream -> 0A000!
    {
        let mut tls = open_raw_tls_stream(port, &cert);
        tls.write_all(&[0, 0, 0, 8, 4, 210, 22, 47])
            .expect("send nested SSLRequest");
        tls.flush().expect("flush");
        let (tag, body) = read_pg_frame(&mut tls);
        assert_eq!(tag, b'E', "nested SSLRequest MUST be rejected");
        assert_eq!(extract_error_code(&body).as_deref(), Some("0A000"));
        assert_eof(&mut tls);
    }

    // 4. TLS handshake idle timeout
    {
        let mut stall = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stall
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        stall
            .write_all(&[0, 0, 0, 8, 4, 210, 22, 47])
            .expect("send SSLRequest");
        let mut reply = [0u8; 1];
        stall.read_exact(&mut reply).expect("read S");
        assert_eq!(&reply, b"S");

        let t0 = Instant::now();
        let mut buf = [0u8; 16];
        match stall.read(&mut buf) {
            Ok(0) | Err(_) => {}
            Ok(n) => panic!("unexpected bytes from stalled TLS server: {:?}", &buf[..n]),
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(2),
            "TLS handshake timeout took unexpected {elapsed:?}"
        );
    }

    // 5. H1 regression: TLS handshake slow-drip (1 byte every 40ms of a partial TLS record).
    //    Without absolute deadlines inside SharedTcp, SO_RCVTIMEO resets on each byte and hangs!
    {
        let mut drip = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        drip.set_nodelay(true).expect("nodelay");
        drip.set_read_timeout(Some(Duration::from_millis(20)))
            .expect("read timeout");
        drip.write_all(&[0, 0, 0, 8, 4, 210, 22, 47])
            .expect("SSLRequest");
        let mut reply = [0u8; 1];
        drip.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        drip.read_exact(&mut reply).expect("read S");
        assert_eq!(&reply, b"S");

        // Partial TLS 1.3 record header announcing a 500-byte handshake record, dripped 1 byte/40ms.
        let mut partial_record = vec![0x16u8, 0x03, 0x01, 0x01, 0xf4];
        partial_record.extend(std::iter::repeat_n(0x01u8, 100));
        drip.set_nonblocking(true).expect("nonblocking");
        let t0 = Instant::now();
        let mut closed = false;
        for &byte in &partial_record {
            if drip.write(&[byte]).is_err() {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
            let mut probe = [0u8; 16];
            match drip.read(&mut probe) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Err(e)
                    if e.kind() != std::io::ErrorKind::WouldBlock
                        && e.kind() != std::io::ErrorKind::TimedOut =>
                {
                    closed = true;
                    break;
                }
                _ => {}
            }
            if t0.elapsed() > Duration::from_secs(2) {
                break;
            }
        }
        assert!(
            closed && t0.elapsed() < Duration::from_secs(2),
            "H1: TLS handshake slow-drip was NOT cut off at auth_timeout (closed={closed}, elapsed={:?})",
            t0.elapsed()
        );
    }

    // 6. H1 regression: Post-handshake TLS auth slow-drip (complete TLS 1.3 handshake, then drip
    //    1 byte every 40ms of a partial encrypted application-data record during StartupMessage!).
    {
        let tls = open_raw_tls_stream(port, &cert);
        // Drop the TLS state and drip raw bytes of an incomplete TLS 1.3 application record (0x17)
        // onto the underlying TCP socket!
        let (_conn, mut tcp) = tls.into_parts();
        tcp.set_nodelay(true).expect("nodelay");
        tcp.set_nonblocking(true).expect("nonblocking");

        let mut partial_app = vec![0x17u8, 0x03, 0x03, 0x02, 0x00];
        partial_app.extend(std::iter::repeat_n(0xAAu8, 100));
        let t0 = Instant::now();
        let mut closed = false;
        for &byte in &partial_app {
            if tcp.write(&[byte]).is_err() {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
            let mut probe = [0u8; 16];
            match tcp.read(&mut probe) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Err(e)
                    if e.kind() != std::io::ErrorKind::WouldBlock
                        && e.kind() != std::io::ErrorKind::TimedOut =>
                {
                    closed = true;
                    break;
                }
                _ => {}
            }
            if t0.elapsed() > Duration::from_secs(2) {
                break;
            }
        }
        assert!(
            closed && t0.elapsed() < Duration::from_secs(2),
            "H1: post-handshake TLS auth slow-drip was NOT cut off at auth_timeout (closed={closed}, elapsed={:?})",
            t0.elapsed()
        );
    }

    // 7. Server remains completely healthy after all adversarial probes!
    let mut good = open_raw_tls_stream(port, &cert);
    good.write_all(&pg_startup("postgres", "app")).expect("startup");
    good.flush().expect("flush");
    let (tag, body) = read_pg_frame(&mut good);
    assert_eq!(tag, b'R');
    assert_eq!(&body[..4], &10u32.to_be_bytes());
}

#[cfg(feature = "tls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_h1_authenticated_tls_slow_drip_does_not_starve_notify() {
    let cert = TestCert::p256();
    let srv = Server::in_memory_builder()
        .auth_mode(AuthMode::ScramSha256)
        .tls(cert.tls_config.clone())
        .require_tls(true)
        .tcp_token("notify-drip-secret")
        .build()
        .expect("start TLS server");
    let port = srv.port();

    // Connect a raw TLS 1.3 listener session and run LISTEN drip_chan.
    let mut tls_listener = open_raw_tls_stream(port, &cert);
    authenticate_raw_tls_scram_plus(&mut tls_listener, &cert, "postgres", "app", "notify-drip-secret");
    tls_listener
        .write_all(&pg_frame(b'Q', b"LISTEN drip_chan\0"))
        .expect("LISTEN");
    tls_listener.flush().expect("flush LISTEN");
    loop {
        let (tag, _) = read_pg_frame(&mut tls_listener);
        if tag == b'Z' {
            break;
        }
    }

    // Now split off the underlying TCP socket and drip 1 byte every 5ms of a partial TLS record
    // header (never finishing the record while checking for incoming encrypted NotificationResponse
    // records from the server!).
    let (mut client_conn, mut raw_tcp) = tls_listener.into_parts();
    raw_tcp.set_nodelay(true).expect("nodelay");
    raw_tcp.set_nonblocking(true).expect("nonblocking");

    // Send NOTIFY from a second real tokio-postgres TLS client.
    let (sender, sender_conn) =
        tokio_postgres::connect(&srv.tls_url("app"), cert.make_rustls_connect())
            .await
            .expect("sender connect");
    tokio::spawn(async move {
        let _ = sender_conn.await;
    });
    sender
        .batch_execute("NOTIFY drip_chan, 'unstarved'")
        .await
        .expect("NOTIFY");

    // Drip 1 byte every 5ms of an incomplete TLS record while polling for the server's encrypted
    // NotificationResponse ('A'). With H1's 20ms absolute deadline in run_session, the server wakes
    // up and flushes the NotificationResponse promptly (< 1s)!
    let drip_bytes = [0x17u8, 0x03, 0x03, 0x04, 0x00];
    let mut drip_idx = 0usize;
    let mut decrypted = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got_notify = false;

    while Instant::now() < deadline {
        if drip_idx < drip_bytes.len() {
            let _ = raw_tcp.write(&[drip_bytes[drip_idx]]);
            drip_idx += 1;
        } else {
            let _ = raw_tcp.write(&[0x00]);
        }
        // Read any encrypted bytes sent by the server and decrypt them with our ClientConnection.
        match client_conn.read_tls(&mut raw_tcp) {
            Ok(n) if n > 0 => {
                let _ = client_conn.process_new_packets();
                let mut buf = [0u8; 256];
                while let Ok(k) = client_conn.reader().read(&mut buf) {
                    if k == 0 {
                        break;
                    }
                    decrypted.extend_from_slice(&buf[..k]);
                }
                if decrypted.windows(9).any(|w| w == b"unstarved") {
                    got_notify = true;
                    break;
                }
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    assert!(
        got_notify,
        "H1: authenticated TLS slow-drip starved LISTEN/NOTIFY delivery! decrypted={decrypted:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. M2 + M5: shared_with_config with custom token & SharedHandle::tls_url
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_shared_with_config_custom_token_scram_tcp() {
    let scratch = Scratch::new("shared-custom-tcp");
    let dir = scratch.path("db");
    let custom_token = "custom-p@ss:word/123!";

    let cfg = ServerConfig::new()
        .with_auth_mode(AuthMode::ScramSha256)
        .with_tcp_token(custom_token);

    let owner = shared_with_config(&dir, cfg).expect("own shared SCRAM dir");
    assert!(owner.is_owner());
    assert!(owner.tls_url("app").is_none());

    let client_handle = bloodgres::shared(&dir).expect("attach to shared custom-token owner");
    assert!(!client_handle.is_owner());
    assert!(client_handle.tls_url("app").is_none());
    assert_eq!(client_handle.tcp_url("app"), owner.tcp_url("app"));

    let (c, conn) = tokio_postgres::connect(&client_handle.tcp_url("app"), NoTls)
        .await
        .expect("connect via attached shared SCRAM TCP URL with custom token");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    assert_eq!(c.query_one("SELECT 555", &[]).await.unwrap().get::<_, i64>(0), 555);
    drop(c);
    drop(client_handle);
    owner.close().expect("close owner");
}

#[cfg(feature = "tls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_shared_with_config_custom_token_and_tls_url() {
    let scratch = Scratch::new("shared-custom-tls");
    let dir = scratch.path("db");
    let cert = TestCert::p256();
    let custom_token = "custom-p@ss:word/123!";

    let cfg = ServerConfig::new()
        .with_auth_mode(AuthMode::ScramSha256)
        .with_tls(cert.tls_config.clone())
        .with_require_tls(true)
        .with_tcp_token(custom_token);

    let owner = shared_with_config(&dir, cfg).expect("own shared TLS dir");
    assert!(owner.is_owner());
    let owner_tls_url = owner.tls_url("app").expect("owner tls_url");
    assert!(owner_tls_url.ends_with("?sslmode=require"));

    // Attach a second SharedHandle client: must decode `tcp_token_hex` and `tls=1` cleanly!
    let client_handle = bloodgres::shared(&dir).expect("attach to shared TLS owner");
    assert!(!client_handle.is_owner());
    let client_tls_url = client_handle
        .tls_url("app")
        .expect("attached handle must expose tls_url");
    assert_eq!(client_tls_url, owner_tls_url);

    // Connect using attached handle's tls_url with SCRAM-SHA-256-PLUS over TLS 1.3!
    let plus_url = format!("{client_tls_url}&channel_binding=require");
    let (c, conn) = tokio_postgres::connect(&plus_url, cert.make_rustls_connect())
        .await
        .expect("connect via attached shared TLS URL with custom token");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let n: i64 = c.query_one("SELECT 777", &[]).await.expect("query").get(0);
    assert_eq!(n, 777);

    // Plaintext tcp_url still rejected because require_tls = true.
    let err = tokio_postgres::connect(&client_handle.tcp_url("app"), NoTls)
        .await
        .err()
        .expect("plaintext must be rejected");
    assert_eq!(
        err.code(),
        Some(&SqlState::INVALID_AUTHORIZATION_SPECIFICATION)
    );

    drop(c);
    drop(client_handle);
    owner.close().expect("close owner");
}

// ---------------------------------------------------------------------------
// 6. ServerBuilder / ServerConfig validation & CLI `bloodgres serve` flags
// ---------------------------------------------------------------------------

#[test]
fn test_builder_and_cli_flag_validation() {
    // TLS requirements
    assert!(Server::in_memory_builder().require_tls(true).build().is_err());
    assert!(
        Server::in_memory_builder()
            .auth_mode(AuthMode::ScramSha256Plus)
            .build()
            .is_err()
    );

    // M3: role_auth / role_lookup / postgres_verifier rejected in Cleartext mode
    assert!(
        Server::in_memory_builder()
            .auth_mode(AuthMode::Cleartext)
            .role_auth(true)
            .build()
            .is_err()
    );
    let v = ScramVerifier::from_password("abc").unwrap();
    assert!(
        Server::in_memory_builder()
            .auth_mode(AuthMode::Cleartext)
            .postgres_verifier(v)
            .build()
            .is_err()
    );

    // M2, M6, M7: invalid tcp_token values rejected
    assert!(Server::in_memory_builder().tcp_token("").build().is_err());
    assert!(
        Server::in_memory_builder()
            .tcp_token("bad\ntoken")
            .build()
            .is_err()
    );
    assert!(
        Server::in_memory_builder()
            .auth_mode(AuthMode::Cleartext)
            .tcp_token("x".repeat(1020))
            .build()
            .is_err()
    );
    assert!(
        Server::in_memory_builder()
            .auth_mode(AuthMode::ScramSha256)
            .tcp_token("\u{2168}")
            .build()
            .is_err()
    );

    // L1 & L4: invalid auth_timeout (Duration::MAX) and low scram_iterations rejected
    assert!(
        Server::in_memory_builder()
            .auth_timeout(Duration::MAX)
            .build()
            .is_err()
    );
    assert!(
        Server::in_memory_builder()
            .auth_mode(AuthMode::ScramSha256)
            .scram_iterations(1000)
            .build()
            .is_err()
    );

    // CLI flag validation
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    for (label, args) in [
        ("require-tls without cert+key", vec!["serve", "--memory", "--require-tls"]),
        ("tls-cert without tls-key", vec!["serve", "--memory", "--tls-cert=/tmp/nope.pem"]),
        ("tls-key without tls-cert", vec!["serve", "--memory", "--tls-key=/tmp/nope.key"]),
        ("scram-plus without cert+key", vec!["serve", "--memory", "--auth=scram-sha-256-plus"]),
        ("invalid auth mode", vec!["serve", "--memory", "--auth=md5"]),
    ] {
        let out = Command::new(bin)
            .args(&args)
            .output()
            .expect("run bloodgres CLI");
        assert!(
            !out.status.success(),
            "{label}: CLI must reject invalid flags, stdout={}, stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}

#[cfg(feature = "tls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_cli_serve_scram_tls_require_tls_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let scratch = Scratch::new("cli-scram-tls");
    let cert = TestCert::p256();
    let cert_path = scratch.path("server.crt");
    let key_path = scratch.path("server.key");
    let data_dir = scratch.path("data");
    let ready_file = scratch.path("ready.env");
    fs::write(&cert_path, &cert.cert_pem).expect("write cert");
    fs::write(&key_path, &cert.key_pem).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // L5: private key must be owner-only (0600).
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut child = KillOnDrop(
        Command::new(bin)
            .args(["serve", "--dir"])
            .arg(&data_dir)
            .args(["--db", "app", "--auth=scram-sha-256"])
            .arg(format!("--tls-cert={}", cert_path.display()))
            .arg(format!("--tls-key={}", key_path.display()))
            .arg("--require-tls")
            .arg("--ready-file")
            .arg(&ready_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bloodgres serve"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready_file.is_file() {
        if let Some(status) = child.0.try_wait().expect("try_wait") {
            let mut stderr = String::new();
            let _ = child.0.stderr.take().unwrap().read_to_string(&mut stderr);
            panic!("bloodgres serve exited early ({status}): {stderr}");
        }
        assert!(Instant::now() < deadline, "timed out waiting for ready file");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let env_text = fs::read_to_string(&ready_file).expect("read ready file");
    let env_map: HashMap<String, String> = env_text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    // M5: plaintext TCP_URL is omitted when --require-tls is set!
    assert!(
        !env_map.contains_key("TCP_URL"),
        "TCP_URL must be omitted when --require-tls is set: {env_text}"
    );
    let tls_url = env_map.get("TLS_URL").expect("TLS_URL in ready file");
    assert!(tls_url.ends_with("?sslmode=require"), "tls_url={tls_url}");

    // 1. Plaintext connection attempt to the same port must be rejected with 28000.
    let plain_url = tls_url.replace("?sslmode=require", "?sslmode=disable");
    let plain_err = tokio_postgres::connect(&plain_url, NoTls)
        .await
        .err()
        .expect("plaintext must fail under --require-tls");
    assert_eq!(
        plain_err.code(),
        Some(&SqlState::INVALID_AUTHORIZATION_SPECIFICATION)
    );

    // 2. Encrypted TLS_URL with channel_binding=require (SCRAM-SHA-256-PLUS over TLS 1.3) succeeds!
    let plus_url = format!("{tls_url}&channel_binding=require");
    let (client, conn) = tokio_postgres::connect(&plus_url, cert.make_rustls_connect())
        .await
        .expect("CLI serve TLS 1.3 + SCRAM-SHA-256-PLUS connect");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
        .batch_execute(
            "CREATE TABLE cli_tls (id BIGSERIAL PRIMARY KEY, msg TEXT NOT NULL);
             INSERT INTO cli_tls (msg) VALUES ('encrypted-and-scrammed');",
        )
        .await
        .expect("write via CLI TLS");
    let msg: String = client
        .query_one("SELECT msg FROM cli_tls", &[])
        .await
        .expect("read via CLI TLS")
        .get(0);
    assert_eq!(msg, "encrypted-and-scrammed");
    drop(client);

    // 3. Graceful SIGTERM shutdown on Unix persists data and removes ready file.
    #[cfg(unix)]
    {
        let pid = child.0.id().to_string();
        let status = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("send SIGTERM");
        assert!(status.success());
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            if let Some(st) = child.0.try_wait().expect("try_wait") {
                break st;
            }
            assert!(Instant::now() < wait_deadline, "serve hung on SIGTERM");
            tokio::time::sleep(Duration::from_millis(15)).await;
        };
        assert!(exit.success(), "expected clean exit 0, got {exit}");
        assert!(!ready_file.exists());
    }
}
