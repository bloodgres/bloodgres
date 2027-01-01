//! v0.6.2: the server sends the final `ErrorResponse` of a refused session before closing (issue #20).
#![cfg(unix)]

mod common;

use bloodgres::{Engine, FeedStatus, Server};
use common::{Local, Raw, connect, error_field, query, refused, startup};

fn setup() -> Server {
    let engine = Engine::in_memory().expect("engine");
    Local::open(&engine).sql(
        "CREATE ROLE capped LOGIN PASSWORD 'p' CONNECTION LIMIT 1;
         CREATE ROLE nologin NOLOGIN PASSWORD 'p'",
    );
    Server::from_engine(engine).expect("server")
}

#[test]
fn refusals_reach_the_client_as_fatal_errors() {
    let server = setup();
    for (user, code) in [("nologin", "28000"), ("nobody", "28000")] {
        let hello = startup(&[("user", user), ("database", "postgres")]);
        let mut raw = Raw::unix(&server);
        raw.send(&hello);
        let (severity, got, message) = raw.expect_fatal();
        assert_eq!((severity.as_str(), got.as_str()), ("FATAL", code), "{message}");
        assert!(message.contains(user), "{message}");
        // Input the server never reads must not turn the error into a connection reset.
        for _ in 0..20 {
            let mut raw = Raw::unix(&server);
            raw.send(&[&hello[..], &query("SELECT 1").repeat(50)].concat());
            assert_eq!(raw.expect_fatal().1, code);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_limit_is_reported_as_53300() {
    let server = setup();
    let url = server.url_for_user("capped", "postgres");
    let first = connect(&url).await;
    assert_eq!(refused(&url).await, "53300");
    first.simple_query("SELECT 1").await.expect("first session unharmed");

    let mut raw = Raw::unix(&server);
    raw.send(&startup(&[("user", "capped"), ("database", "postgres")]));
    let (severity, code, message) = raw.expect_fatal();
    assert_eq!((severity.as_str(), code.as_str()), ("FATAL", "53300"), "{message}");
}

#[test]
fn results_sent_together_with_terminate_are_delivered() {
    let server = setup();
    let mut raw = Raw::unix(&server);
    raw.send(&startup(&[("user", "postgres"), ("database", "postgres")]));
    raw.read_until(b"Z");
    raw.send(&[&query("SELECT 7")[..], &[b'X', 0, 0, 0, 4]].concat());
    let reply = raw.read_until(b"Z");
    assert!(reply.iter().any(|(t, b)| *t == b'D' && b.ends_with(b"7")), "{reply:?}");
    assert!(raw.read().is_none());
}

#[test]
fn a_broken_frame_ends_the_session_with_an_error() {
    let server = setup();
    let mut raw = Raw::unix(&server);
    raw.send(&startup(&[("user", "postgres"), ("database", "postgres")]));
    raw.read_until(b"Z");
    raw.send(&[b'Q', 0, 0, 0, 1]);
    assert_eq!(raw.expect_fatal().0, "FATAL");
}

#[test]
fn embedded_sessions_expose_the_final_error() {
    let server = setup();
    let mut session = server.engine().open_session().expect("session");
    let mut out = Vec::new();
    let status = session
        .feed(&startup(&[("user", "nologin"), ("database", "postgres")]), &mut out)
        .expect("feed");
    assert_eq!(status, FeedStatus::Terminated);
    let reply = &out[..session.last_written()];
    assert_eq!(reply[0], b'E');
    assert_eq!(error_field(&reply[5..], b'C').as_deref(), Some("28000"));
}
