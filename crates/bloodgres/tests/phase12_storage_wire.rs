//! Phase 12 end-to-end wire integration tests over live `tokio-postgres`:
//! - TOAST inline LZ4 compression (`pg_column_size`) + external `toast.bg`
//! - Disk-spilling `ORDER BY`, `GROUP BY`, and Grace `HASH JOIN` (`EXPLAIN ANALYZE`)
//! - Beyond-RAM `shared_buffers = '128kB'` spilling into `pages.bg` + `pg_statio_user_tables`
//! - Prepared PK point lookups over cold toasted rows
//! - `VACUUM`, `VACUUM ANALYZE`, `VACUUM FULL` (and `25001` inside transactions)
//! - Durable restart + `Engine::dump_image` / `Engine::from_image` + COW `snapshot` / `branch`

use std::fs;
use std::path::PathBuf;

use bloodgres::{Engine, Server};
use tokio_postgres::{Client, NoTls};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("bloodgres-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create scratch dir");
        Self(root)
    }

    fn db(&self) -> PathBuf {
        self.0.join("db")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

fn pseudo_noise(seed: u64, len: usize) -> String {
    const ALPH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-";
    let mut out = String::with_capacity(len);
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
    for _ in 0..len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let idx = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 58) as usize;
        out.push(ALPH[idx & 63] as char);
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phase12_toast_spill_bufpool_vacuum_restart_and_image() {
    let scratch = Scratch::new("phase12-wire");
    let db_dir = scratch.db();

    let mut sample_42_txt = String::new();
    let mut sample_42_json = String::new();
    let mut sample_1_txt = String::new();

    {
        let srv = Server::open(&db_dir).expect("open durable server");
        let client = connect(&srv.url("app")).await;

        client
            .batch_execute(
                "SET shared_buffers = '128kB';
                 SET work_mem = '64kB';
                 SET toast_tuple_target = 512;
                 SET autovacuum = off;
                 CREATE TABLE items (
                     id BIGINT PRIMARY KEY,
                     grp INT4 NOT NULL,
                     pad TEXT NOT NULL,
                     compressible TEXT NOT NULL,
                     big_txt TEXT NOT NULL,
                     big_json JSONB NOT NULL
                 );
                 CREATE TABLE labels (
                     id BIGINT PRIMARY KEY,
                     grp INT4 NOT NULL,
                     tag TEXT NOT NULL,
                     filler TEXT NOT NULL
                 );",
            )
            .await
            .expect("schema");

        // 1. Insert 450 rows: compressible column hits inline LZ4 (~60 B), incompressible big_txt/big_json
        //    externalize into toast.bg (20 B ptrs), and 350 B inline pad stays under toast_tuple_target=512
        //    so total table exceeds shared_buffers=128kB (~220 KiB, ~28 pages > 16 frames) -> spills to pages.bg!
        let ins = client
            .prepare("INSERT INTO items VALUES ($1, $2, $3, $4, $5, $6)")
            .await
            .expect("prepare insert");
        let comp = "bloodgres-lz4-compressible-block-".repeat(200); // ~6,600 B -> compresses to < 100 B!
        for i in 1_i64..=450 {
            let pad = pseudo_noise((i as u64) + 1000, 350);
            let txt = pseudo_noise(i as u64, if i % 10 == 0 { 10_000 } else { 4_200 });
            let jblob = pseudo_noise((i as u64) + 5000, 4_000);
            let jval = serde_json::json!({ "id": i, "blob": jblob });
            if i == 1 {
                sample_1_txt = txt.clone();
            }
            if i == 42 {
                sample_42_txt = txt.clone();
                sample_42_json = jblob;
            }
            client
                .execute(&ins, &[&i, &((i % 14) as i32), &pad, &comp, &txt, &jval])
                .await
                .expect("insert item");
        }

        let filler = pseudo_noise(999, 410);
        client
            .execute(
                "INSERT INTO labels SELECT g, (g % 14)::int4, 'lbl-' || (g % 14)::text, $1 || g::text FROM generate_series(1, 280) g",
                &[&filler],
            )
            .await
            .expect("insert labels");

        // Verify both toast.bg and pages.bg materialized on disk!
        assert!(db_dir.join("toast.bg").exists(), "toast.bg should exist");
        assert!(db_dir.join("pages.bg").exists(), "pages.bg should exist");

        // 2. Verify inline LZ4 pg_column_size << raw length & external TOAST pg_column_size!
        let sz_row = client
            .query_one(
                "SELECT pg_column_size(compressible)::int8, length(compressible)::int8,
                        pg_column_size(big_txt)::int8, length(big_txt)::int8
                 FROM items WHERE id = 42",
                &[],
            )
            .await
            .expect("pg_column_size");
        let comp_stored: i64 = sz_row.get(0);
        let comp_len: i64 = sz_row.get(1);
        let ext_stored: i64 = sz_row.get(2);
        let ext_len: i64 = sz_row.get(3);
        assert!(
            comp_stored < 256 && comp_len == comp.len() as i64,
            "inline LZ4 should compress: stored={comp_stored}, raw={comp_len}"
        );
        assert_eq!(ext_stored, 4_200);
        assert_eq!(ext_len, 4_200);

        // 3. Prepared PK point lookup (execute_point) over cold toasted row!
        let pt = client
            .prepare("SELECT id, compressible, big_txt, big_json FROM items WHERE id = $1")
            .await
            .expect("prepare point");
        let pt_row = client.query_one(&pt, &[&42_i64]).await.expect("point row");
        assert_eq!(pt_row.get::<_, i64>(0), 42);
        assert_eq!(pt_row.get::<_, String>(1), comp);
        assert_eq!(pt_row.get::<_, String>(2), sample_42_txt);
        let got_json: serde_json::Value = pt_row.get(3);
        assert_eq!(got_json["blob"], sample_42_json);

        // 4. Verify pg_statio_user_tables reports real buffer pool reads & hits!
        let _ = client
            .query_one("SELECT count(*) FROM items", &[])
            .await
            .expect("seq scan");
        let _ = client
            .query_one("SELECT id FROM items WHERE id = 42", &[])
            .await
            .expect("second lookup");
        let io_row = client
            .query_one(
                "SELECT heap_blks_read, heap_blks_hit FROM pg_statio_user_tables WHERE relname = 'items'",
                &[],
            )
            .await
            .expect("pg_statio_user_tables");
        let heap_read: i64 = io_row.get(0);
        let heap_hit: i64 = io_row.get(1);
        assert!(heap_read > 0, "expected heap_blks_read > 0, got {heap_read}");
        assert!(heap_hit > 0, "expected heap_blks_hit > 0, got {heap_hit}");

        // 5. Disk-spilling ORDER BY, GROUP BY, and Grace HASH JOIN (EXPLAIN ANALYZE)!
        let sort_plan: String = client
            .query(
                "EXPLAIN ANALYZE SELECT id, length(big_txt) FROM items ORDER BY big_txt DESC, id ASC",
                &[],
            )
            .await
            .expect("explain sort")
            .iter()
            .map(|r| r.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            sort_plan.contains("external merge"),
            "expected external merge in plan:\n{sort_plan}"
        );

        let grp_row = client
            .query_one(
                "SELECT count(*)::int8, sum(cnt)::int8 FROM (SELECT grp, count(*) AS cnt FROM items GROUP BY grp) g",
                &[],
            )
            .await
            .expect("spilled group by");
        assert_eq!(grp_row.get::<_, i64>(0), 14);
        assert_eq!(grp_row.get::<_, i64>(1), 450);

        let join_plan: String = client
            .query(
                "EXPLAIN ANALYZE SELECT i.id, length(i.pad), length(l.filler) FROM items i JOIN labels l ON i.grp = l.grp",
                &[],
            )
            .await
            .expect("explain join")
            .iter()
            .map(|r| r.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            join_plan.contains("Hash Batches:"),
            "expected Hash Batches in plan:\n{join_plan}"
        );

        // 6. VACUUM cannot run inside a transaction block (25001), works cleanly outside!
        client.batch_execute("BEGIN").await.expect("begin");
        let vac_err = client
            .batch_execute("VACUUM items")
            .await
            .expect_err("VACUUM inside tx must fail");
        assert_eq!(vac_err.code().map(|c| c.code()), Some("25001"));
        client.batch_execute("ROLLBACK").await.expect("rollback");

        // Update + delete cold toasted rows, then VACUUM FULL ANALYZE + CHECKPOINT!
        let new_42_txt = pseudo_noise(42_4242, 6_000);
        client
            .execute("UPDATE items SET big_txt = $1 WHERE id = 42", &[&new_42_txt])
            .await
            .expect("update cold toasted");
        client
            .execute("DELETE FROM items WHERE id > 100", &[])
            .await
            .expect("delete cold toasted");
        client
            .batch_execute("VACUUM FULL ANALYZE items")
            .await
            .expect("vacuum full analyze");
        client
            .batch_execute("CHECKPOINT")
            .await
            .expect("checkpoint");
        sample_42_txt = new_42_txt;
    }

    // 7. Reopen durable DB from disk and verify every toasted & paged row survived restart!
    let image = {
        let srv2 = Server::open(&db_dir).expect("reopen durable server");
        let client = connect(&srv2.url("app")).await;
        let cnt: i64 = client
            .query_one("SELECT count(*) FROM items", &[])
            .await
            .expect("count after restart")
            .get(0);
        assert_eq!(cnt, 100);
        let r42 = client
            .query_one(
                "SELECT big_txt, big_json ->> 'blob' FROM items WHERE id = 42",
                &[],
            )
            .await
            .expect("row 42 after restart");
        assert_eq!(r42.get::<_, String>(0), sample_42_txt);
        assert_eq!(r42.get::<_, String>(1), sample_42_json);
        let r1: String = client
            .query_one("SELECT big_txt FROM items WHERE id = 1", &[])
            .await
            .expect("row 1 after restart")
            .get(0);
        assert_eq!(r1, sample_1_txt);

        // Verify COW snapshot + branch stays independent after parent deletes everything!
        let snap = srv2.snapshot().expect("snapshot");
        let branch_srv = srv2.branch_server(snap).expect("branch");
        let img = srv2.engine().dump_image().expect("dump_image");

        client
            .batch_execute("DELETE FROM items")
            .await
            .expect("delete parent");
        client
            .batch_execute("VACUUM FULL")
            .await
            .expect("vacuum full parent");
        client
            .batch_execute("CHECKPOINT")
            .await
            .expect("checkpoint parent");
        let parent_cnt: i64 = client
            .query_one("SELECT count(*) FROM items", &[])
            .await
            .expect("parent count")
            .get(0);
        assert_eq!(parent_cnt, 0);

        let bclient = connect(&branch_srv.url("app")).await;
        let b42: String = bclient
            .query_one("SELECT big_txt FROM items WHERE id = 42", &[])
            .await
            .expect("branch row 42")
            .get(0);
        assert_eq!(b42, sample_42_txt);
        img
    };

    // 8. Delete the entire durable directory, then load the self-contained image via Engine::from_image!
    fs::remove_dir_all(&db_dir).expect("remove source db dir");
    let loaded_engine = Engine::from_image(&image).expect("Engine::from_image");
    let srv3 = Server::from_engine(loaded_engine).expect("serve loaded image");
    let client3 = connect(&srv3.url("app")).await;
    let cnt3: i64 = client3
        .query_one("SELECT count(*) FROM items", &[])
        .await
        .expect("count from image")
        .get(0);
    assert_eq!(cnt3, 100);
    let r42_img = client3
        .query_one(
            "SELECT big_txt, big_json ->> 'blob' FROM items WHERE id = 42",
            &[],
        )
        .await
        .expect("row 42 from image");
    assert_eq!(r42_img.get::<_, String>(0), sample_42_txt);
    assert_eq!(r42_img.get::<_, String>(1), sample_42_json);
}
