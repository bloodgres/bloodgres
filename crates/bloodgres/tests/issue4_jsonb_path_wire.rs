//! `#>`, `#>>` and `#-` (issue #4) over a real connection: PostgreSQL 18's recorded answers to
//! `issue4_jsonb_path_probes.jsonl`, and the extended protocol with text and binary values.

use bloodgres::Server;
use serde_json::{Value, json};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::{FromSql, Type};
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

/// One statement per line with what PostgreSQL 18 answered: `rows` as text, or `error` as
/// `[SQLSTATE, message]`. They run in order on one connection; later ones use earlier tables.
const PROBES: &str = include_str!("issue4_jsonb_path_probes.jsonl");

async fn connect(server: &Server) -> Client {
    let (client, conn) = tokio_postgres::connect(&server.tcp_url("postgres"), NoTls)
        .await
        .expect("connect");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

/// A value's bytes as they came over the wire.
struct Raw(Vec<u8>);

impl<'a> FromSql<'a> for Raw {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Raw(raw.to_vec()))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

async fn answer(client: &Client, sql: &str) -> Value {
    match client.simple_query(sql).await {
        Ok(messages) => {
            let rows: Vec<Vec<Option<&str>>> = messages
                .iter()
                .filter_map(|m| match m {
                    SimpleQueryMessage::Row(row) => {
                        Some((0..row.len()).map(|i| row.get(i)).collect())
                    }
                    _ => None,
                })
                .collect();
            json!({ "sql": sql, "rows": rows })
        }
        Err(e) => {
            let db = e.as_db_error().unwrap_or_else(|| panic!("{sql}: {e:?}"));
            json!({ "sql": sql, "error": [db.code().code(), db.message()] })
        }
    }
}

#[tokio::test]
async fn issue4_answers_match_postgresql_18() {
    let server = Server::in_memory().expect("boot server");
    let client = connect(&server).await;
    let mut wrong = Vec::new();
    let mut count = 0;
    for line in PROBES.lines() {
        let want: Value = serde_json::from_str(line).expect("probe");
        let got = answer(&client, want["sql"].as_str().expect("sql")).await;
        count += 1;
        if got != want {
            wrong.push(format!("want {want}\n got {got}"));
        }
    }
    assert!(count >= 60, "only {count} probes");
    assert!(
        wrong.is_empty(),
        "{} of {count} differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

#[tokio::test]
async fn issue4_extended_protocol_types_and_binary_values() {
    let server = Server::in_memory().expect("boot server");
    let client = connect(&server).await;
    client
        .batch_execute(
            r#"CREATE TABLE t (id INT PRIMARY KEY, data JSONB, raw JSON);
               INSERT INTO t VALUES (1, '{"a":{"b":[1,"two",null]},"z":0}', '{"a" : {"b" : [1 , "two"]}}')"#,
        )
        .await
        .expect("seed");

    // The path is an OID-0 parameter: text[] in ParameterDescription, and binary on the way in.
    let stmt = client
        .prepare("SELECT data #> $1, data #>> $1, data #- $1, raw #> $1, raw #>> $1 FROM t WHERE data #>> $2 = $3")
        .await
        .expect("prepare");
    assert_eq!(
        stmt.params(),
        [Type::TEXT_ARRAY, Type::TEXT_ARRAY, Type::TEXT]
    );
    let types: Vec<&Type> = stmt.columns().iter().map(|c| c.type_()).collect();
    assert_eq!(
        types,
        [
            &Type::JSONB,
            &Type::TEXT,
            &Type::JSONB,
            &Type::JSON,
            &Type::TEXT
        ]
    );
    let row = client
        .query_one(&stmt, &[&vec!["a", "b"], &vec!["z"], &"0"])
        .await
        .expect("query");
    assert_eq!(row.get::<_, Value>(0), json!([1, "two", null]));
    assert_eq!(row.get::<_, &str>(1), r#"[1, "two", null]"#);
    assert_eq!(row.get::<_, Value>(2), json!({"a": {}, "z": 0}));
    assert_eq!(row.get::<_, Value>(3), json!([1, "two"]));
    // Binary jsonb has a version byte before its text; json is its text, as it was written.
    assert_eq!(row.get::<_, Raw>(0).0, b"\x01[1, \"two\", null]");
    assert_eq!(row.get::<_, Raw>(3).0, b"[1 , \"two\"]");
    assert_eq!(row.get::<_, &str>(4), r#"[1 , "two"]"#);

    // json stays json on the wire, also when the parameter that makes it one is NULL.
    let stmt = client
        .prepare_typed(
            r#"SELECT coalesce($1, '{"a":[1,2]}') #> '{a}'"#,
            &[Type::JSON],
        )
        .await
        .expect("prepare json");
    assert_eq!(stmt.columns()[0].type_(), &Type::JSON);
    for (doc, want) in [(None, json!([1, 2])), (Some(json!({"a": [3]})), json!([3]))] {
        let row = client.query_one(&stmt, &[&doc]).await.expect("json");
        assert_eq!(row.get::<_, Value>(0), want);
        assert_eq!(row.get::<_, Raw>(0).0[0], b'[');
    }

    // No path, a NULL in the path, a missing key.
    for path in [
        None,
        Some(vec![Some("a"), None]),
        Some(vec![Some("a"), Some("x")]),
    ] {
        let row = client
            .query_one("SELECT data #> $1, data #>> $1 FROM t", &[&path])
            .await
            .expect("null path");
        assert_eq!(row.get::<_, Option<Value>>(0), None, "{path:?}");
        assert_eq!(row.get::<_, Option<&str>>(1), None, "{path:?}");
    }

    // The document is a parameter: jsonb by inference for #-, declared for the others.
    let stmt = client.prepare("SELECT $1 #- $2").await.expect("prepare #-");
    assert_eq!(stmt.params(), [Type::JSONB, Type::TEXT_ARRAY]);
    let row = client
        .query_one(&stmt, &[&json!({"b": 1, "a": [1, 2]}), &vec!["a", "-1"]])
        .await
        .expect("#-");
    assert_eq!(row.get::<_, Value>(0), json!({"a": [1], "b": 1}));

    let err = client
        .prepare("SELECT $1 #> $2")
        .await
        .expect_err("json or jsonb?");
    assert_eq!(err.code(), Some(&SqlState::AMBIGUOUS_FUNCTION));

    for (ty, raw) in [
        (Type::JSONB, &b"\x01{\"b\": 2}"[..]),
        (Type::JSON, &b"{\"b\":2}"[..]),
    ] {
        let stmt = client
            .prepare_typed(
                "SELECT $1 #> $2, $1 #>> $2, $1 -> 'a' #>> '{b}'",
                std::slice::from_ref(&ty),
            )
            .await
            .expect("prepare typed");
        assert_eq!(stmt.params(), [ty.clone(), Type::TEXT_ARRAY]);
        assert_eq!(stmt.columns()[0].type_(), &ty);
        let row = client
            .query_one(&stmt, &[&json!({"a": {"b": 2}}), &vec!["a"]])
            .await
            .expect("typed document");
        assert_eq!(row.get::<_, Raw>(0).0, raw);
        assert_eq!(row.get::<_, &str>(2), "2");
    }

    let stmt = client
        .prepare("SELECT jsonb_extract_path_text(data, 'a', $1, $2) FROM t")
        .await
        .expect("prepare function");
    assert_eq!(stmt.params(), [Type::TEXT, Type::TEXT]);
    let row = client.query_one(&stmt, &[&"b", &"-2"]).await.expect("call");
    assert_eq!(row.get::<_, &str>(0), "two");

    // An error at run time leaves the connection usable.
    let err = client
        .query_one("SELECT data #- $1 FROM t", &[&vec!["a", "b", "x"]])
        .await
        .expect_err("not an index");
    let db = err.as_db_error().expect("db error");
    assert_eq!(db.code(), &SqlState::INVALID_TEXT_REPRESENTATION);
    assert_eq!(
        db.message(),
        "path element at position 3 is not an integer: \"x\""
    );
    client.query_one("SELECT 1", &[]).await.expect("still up");
}
