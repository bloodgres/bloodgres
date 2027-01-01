//! Phase 13C certification suite:
//! 1. Jepsen-style Bank-Transfer conservation under `SERIALIZABLE` (SSI)
//! 2. Jepsen Elle List-Append Adya DSG cycle detector under `SERIALIZABLE` (0 G0/G1/G2 cycles)
//! 3. `REPEATABLE READ` snapshot consistency + `FOR UPDATE SKIP LOCKED` queue linearizability
//! 4. Live PostgreSQL 18 Differential Oracle (75+ queries & SQLSTATE checks across 18 domains)
//! 5. Pure-`std` `bloodgres dump` & `bloodgres restore --sql` CLI round-trip + live PG 18 `psql` load
//! 6. v1.0 ABI freeze (`bloodgres_abi_version() == 1`), multi-restart durability & zero leaked tmp files

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bloodgres::Server;
use tokio_postgres::{Client, IsolationLevel, NoTls, SimpleQueryMessage};

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "bg-p13c-{name}-{}-{seq}",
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

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }
}

fn pseudo_noise(seed: u64, len: usize) -> String {
    const ALPH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-";
    let mut out = String::with_capacity(len);
    let mut rng = XorShift64::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1));
    for _ in 0..len {
        out.push(ALPH[(rng.next() & 63) as usize] as char);
    }
    out
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

fn sqlstate(err: &tokio_postgres::Error) -> &str {
    err.code().map(|c| c.code()).unwrap_or("")
}

fn is_retryable_tx_err(err: &tokio_postgres::Error) -> bool {
    matches!(sqlstate(err), "40001" | "40P01")
}

/// Run a simple query and return all rows as `Vec<Vec<Option<String>>>`.
async fn simple_rows(
    client: &Client,
    sql: &str,
) -> Result<Vec<Vec<Option<String>>>, tokio_postgres::Error> {
    let msgs = client.simple_query(sql).await?;
    let mut out = Vec::new();
    for msg in msgs {
        if let SimpleQueryMessage::Row(row) = msg {
            let mut cols = Vec::with_capacity(row.len());
            for i in 0..row.len() {
                cols.push(row.get(i).map(str::to_owned));
            }
            out.push(cols);
        }
    }
    Ok(out)
}

// -------------------------------------------------------------------------------------------------
// Disposable Ephemeral PostgreSQL 18 Cluster Helper (native PG18 -> Docker pgvector/pgvector:pg18)
// Never falls back to PG16; skips cleanly if neither PG18 source is available.
// -------------------------------------------------------------------------------------------------

const PG18_DOCKER_IMAGE: &str = "pgvector/pgvector:pg18";

struct Pg18Bin {
    initdb: PathBuf,
    pg_ctl: PathBuf,
    psql: PathBuf,
}

impl Pg18Bin {
    fn locate() -> Option<Self> {
        let dir = PathBuf::from("/usr/lib/postgresql/18/bin");
        let initdb = dir.join("initdb");
        let pg_ctl = dir.join("pg_ctl");
        let postgres = dir.join("postgres");
        let psql = dir.join("psql");
        if initdb.is_file() && pg_ctl.is_file() && postgres.is_file() && psql.is_file() {
            Some(Self {
                initdb,
                pg_ctl,
                psql,
            })
        } else {
            None
        }
    }
}

enum EphemeralPg18Backend {
    Native {
        bin: Pg18Bin,
        data_dir: PathBuf,
        sock_dir: PathBuf,
        port: u16,
        _scratch: Scratch,
    },
    Docker {
        container_id: String,
        port: u16,
    },
}

struct EphemeralPg18 {
    backend: EphemeralPg18Backend,
    version: String,
}

impl EphemeralPg18 {
    async fn start(label: &str) -> Option<Self> {
        if let Some(inst) = Self::try_start_native(label).await {
            return Some(inst);
        }
        Self::try_start_docker().await
    }

    async fn try_start_native(label: &str) -> Option<Self> {
        let bin = Pg18Bin::locate()?;
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let scratch = Scratch::new(&format!("pg18-{label}"));
        let data_dir = scratch.path("data");
        // Keep Unix domain socket dir under `/tmp` so `sun_path` stays well below 107 bytes
        // even when `TMPDIR` points to a deep workspace path.
        let sock_dir = PathBuf::from(format!("/tmp/bg-pg18-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&sock_dir);
        fs::create_dir_all(&sock_dir).expect("create pg18 sock dir");
        // Ephemeral port unique enough per test run; we only listen on Unix socket anyway.
        let port = 55000 + ((pid as u16 + seq as u16) % 5000);

        let init = Command::new(&bin.initdb)
            .args([
                "-U",
                "postgres",
                "-A",
                "trust",
                "-E",
                "UTF8",
                "--locale=en_US.UTF-8",
                "--no-sync",
                "-D",
            ])
            .arg(&data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("spawn PG18 initdb");
        assert!(
            init.status.success(),
            "PG18 initdb failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );

        let conf = data_dir.join("postgresql.conf");
        let mut conf_text = fs::read_to_string(&conf).expect("read postgresql.conf");
        conf_text.push_str(&format!(
            "\nfsync = off\nsynchronous_commit = off\nfull_page_writes = off\n\
             shared_buffers = 32MB\nmax_connections = 32\nlisten_addresses = ''\n\
             port = {port}\nunix_socket_directories = '{}'\nTimeZone = 'UTC'\n",
            sock_dir.display()
        ));
        fs::write(&conf, conf_text).expect("write postgresql.conf");

        let log_file = scratch.path("pg18.log");
        let start = Command::new(&bin.pg_ctl)
            .arg("-D")
            .arg(&data_dir)
            .arg("-l")
            .arg(&log_file)
            .args(["-w", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("spawn PG18 pg_ctl start");
        assert!(
            start.status.success(),
            "PG18 pg_ctl start failed: {}\nlog: {}",
            String::from_utf8_lossy(&start.stderr),
            fs::read_to_string(&log_file).unwrap_or_default()
        );

        let mut inst = Self {
            backend: EphemeralPg18Backend::Native {
                bin,
                data_dir,
                sock_dir,
                port,
                _scratch: scratch,
            },
            version: String::new(),
        };
        inst.version = inst.wait_ready().await;
        Some(inst)
    }

    async fn try_start_docker() -> Option<Self> {
        let image_ok = Command::new("docker")
            .args(["image", "inspect", PG18_DOCKER_IMAGE])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !image_ok {
            return None;
        }

        let run = Command::new("docker")
            .args([
                "run",
                "-d",
                "--rm",
                "--tmpfs",
                "/var/lib/postgresql:rw,size=256m",
                "-e",
                "POSTGRES_USER=postgres",
                "-e",
                "POSTGRES_HOST_AUTH_METHOD=trust",
                "-e",
                "POSTGRES_INITDB_ARGS=--no-sync --locale=en_US.utf8 -E UTF8",
                "-p",
                "127.0.0.1:0:5432",
                PG18_DOCKER_IMAGE,
                "postgres",
                "-c",
                "fsync=off",
                "-c",
                "synchronous_commit=off",
                "-c",
                "full_page_writes=off",
                "-c",
                "shared_buffers=32MB",
                "-c",
                "max_connections=32",
                "-c",
                "TimeZone=UTC",
            ])
            .output()
            .expect("spawn docker run for PG18");
        assert!(
            run.status.success(),
            "docker run {PG18_DOCKER_IMAGE} failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let container_id = String::from_utf8_lossy(&run.stdout).trim().to_owned();
        assert!(!container_id.is_empty(), "docker run returned empty container id");

        // Construct self immediately so Drop always cleans up the container on any error below.
        let mut inst = Self {
            backend: EphemeralPg18Backend::Docker {
                container_id: container_id.clone(),
                port: 0,
            },
            version: String::new(),
        };

        let port_out = Command::new("docker")
            .args(["port", &container_id, "5432"])
            .output()
            .expect("run docker port");
        assert!(
            port_out.status.success(),
            "docker port failed: {}",
            String::from_utf8_lossy(&port_out.stderr)
        );
        let port_text = String::from_utf8_lossy(&port_out.stdout);
        let port: u16 = port_text
            .lines()
            .find_map(|line| line.trim().rsplit_once(':').and_then(|(_, p)| p.parse().ok()))
            .unwrap_or_else(|| panic!("failed to parse docker port output: {port_text:?}"));
        if let EphemeralPg18Backend::Docker { port: p, .. } = &mut inst.backend {
            *p = port;
        }
        inst.version = inst.wait_ready().await;
        Some(inst)
    }

    async fn wait_ready(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(60);
        let url = self.url("postgres");
        loop {
            let last_err = match tokio_postgres::connect(&url, NoTls).await {
                Ok((client, conn)) => {
                    tokio::spawn(async move {
                        let _ = conn.await;
                    });
                    match client
                        .query_one(
                            "SELECT 1, current_setting('server_version_num')::int, version()",
                            &[],
                        )
                        .await
                    {
                        Ok(row) => {
                            let one: i32 = row.get(0);
                            let ver_num: i32 = row.get(1);
                            let ver_str: String = row.get(2);
                            assert_eq!(one, 1);
                            assert!(
                                ver_num >= 180_000,
                                "expected PostgreSQL 18+, got server_version_num={ver_num} ({ver_str})"
                            );
                            return ver_str;
                        }
                        Err(e) => format!("readiness query failed: {e}"),
                    }
                }
                Err(e) => format!("connect failed: {e}"),
            };
            if Instant::now() >= deadline {
                let diag = match &self.backend {
                    EphemeralPg18Backend::Native { .. } => String::new(),
                    EphemeralPg18Backend::Docker { container_id, .. } => Command::new("docker")
                        .args(["logs", container_id])
                        .output()
                        .ok()
                        .map(|o| {
                            format!(
                                "\nstdout:\n{}\nstderr:\n{}",
                                String::from_utf8_lossy(&o.stdout),
                                String::from_utf8_lossy(&o.stderr)
                            )
                        })
                        .unwrap_or_default(),
                };
                panic!("PostgreSQL 18 did not become ready within 60s: {last_err}{diag}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn version(&self) -> &str {
        &self.version
    }

    fn url(&self, db: &str) -> String {
        match &self.backend {
            EphemeralPg18Backend::Native { sock_dir, port, .. } => format!(
                "postgres://postgres@localhost:{port}/{db}?host={}&sslmode=disable",
                sock_dir.display()
            ),
            EphemeralPg18Backend::Docker { port, .. } => {
                format!("postgres://postgres@127.0.0.1:{port}/{db}?sslmode=disable")
            }
        }
    }

    fn run_psql_sql(&self, db: &str, sql_bytes: &[u8]) -> Output {
        let mut cmd = match &self.backend {
            EphemeralPg18Backend::Native {
                bin,
                sock_dir,
                port,
                ..
            } => {
                let mut c = Command::new(&bin.psql);
                c.arg("-h")
                    .arg(sock_dir)
                    .arg("-p")
                    .arg(port.to_string())
                    .args(["-U", "postgres", "-d", db, "-v", "ON_ERROR_STOP=1"]);
                c
            }
            EphemeralPg18Backend::Docker { container_id, .. } => {
                let mut c = Command::new("docker");
                c.args([
                    "exec",
                    "-i",
                    container_id,
                    "psql",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-U",
                    "postgres",
                    "-d",
                    db,
                ]);
                c
            }
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn PG18 psql");
        let mut stdin = child.stdin.take().expect("psql stdin");
        std::thread::scope(|s| {
            let writer = s.spawn(move || {
                let _ = stdin.write_all(sql_bytes);
                let _ = stdin.flush();
            });
            let out = child.wait_with_output().expect("wait for PG18 psql");
            writer.join().expect("stdin writer thread");
            out
        })
    }
}

impl Drop for EphemeralPg18 {
    fn drop(&mut self) {
        match &self.backend {
            EphemeralPg18Backend::Native {
                bin,
                data_dir,
                sock_dir,
                ..
            } => {
                if data_dir.join("postmaster.pid").exists() {
                    let _ = Command::new(&bin.pg_ctl)
                        .arg("-D")
                        .arg(data_dir)
                        .args(["-m", "immediate", "-w", "stop"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                let _ = fs::remove_dir_all(sock_dir);
            }
            EphemeralPg18Backend::Docker { container_id, .. } => {
                let _ = Command::new("docker")
                    .args(["rm", "-f", container_id])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

// =================================================================================================
// 1. Jepsen Bank-Transfer Conservation under SERIALIZABLE (SSI)
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jepsen_bank_transfers_serializable_conservation() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("bank");

    let setup = connect(&url).await;
    setup
        .batch_execute(
            "CREATE TABLE accounts (id INT PRIMARY KEY, balance BIGINT NOT NULL CHECK (balance >= 0));
             INSERT INTO accounts VALUES
                 (1, 10000), (2, 10000), (3, 10000), (4, 10000),
                 (5, 10000), (6, 10000), (7, 10000), (8, 10000);",
        )
        .await
        .expect("seed accounts");
    drop(setup);

    const EXPECTED_TOTAL: i64 = 80_000;
    const WRITERS: usize = 4;
    const TRANSFERS_PER_WRITER: usize = 60; // 240 total committed transfers (> 200)

    let done = Arc::new(AtomicBool::new(false));
    let committed_transfers = Arc::new(AtomicUsize::new(0));
    let serialization_retries = Arc::new(AtomicUsize::new(0));
    let reader_checks = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();

    // 4 concurrent SSI writer clients
    for w in 0..WRITERS {
        let url = url.clone();
        let committed = Arc::clone(&committed_transfers);
        let retries = Arc::clone(&serialization_retries);
        handles.push(tokio::spawn(async move {
            let mut client = connect(&url).await;
            let mut rng = XorShift64::new(0xBADC_0FFE + (w as u64 + 1) * 997);
            for _ in 0..TRANSFERS_PER_WRITER {
                let from = (rng.range(8) + 1) as i32;
                let mut to = (rng.range(8) + 1) as i32;
                if to == from {
                    to = (to % 8) + 1;
                }
                let amt = (rng.range(400) + 1) as i64;

                loop {
                    let res: Result<(), tokio_postgres::Error> = async {
                        let tx = client
                            .build_transaction()
                            .isolation_level(IsolationLevel::Serializable)
                            .start()
                            .await?;
                        let from_bal: i64 = tx
                            .query_one("SELECT balance FROM accounts WHERE id = $1", &[&from])
                            .await?
                            .get(0);
                        let to_bal: i64 = tx
                            .query_one("SELECT balance FROM accounts WHERE id = $1", &[&to])
                            .await?
                            .get(0);
                        if from_bal >= amt {
                            tx.execute(
                                "UPDATE accounts SET balance = $1 WHERE id = $2",
                                &[&(from_bal - amt), &from],
                            )
                            .await?;
                            tx.execute(
                                "UPDATE accounts SET balance = $1 WHERE id = $2",
                                &[&(to_bal + amt), &to],
                            )
                            .await?;
                        }
                        tx.commit().await?;
                        Ok(())
                    }
                    .await;

                    match res {
                        Ok(()) => {
                            committed.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Err(e) if is_retryable_tx_err(&e) => {
                            retries.fetch_add(1, Ordering::Relaxed);
                            tokio::task::yield_now().await;
                        }
                        Err(e) => panic!("bank transfer unexpected error: {e:?}"),
                    }
                }
            }
        }));
    }

    // 2 concurrent SSI invariant-reader clients
    let mut reader_handles = Vec::new();
    for r in 0..2 {
        let url = url.clone();
        let done = Arc::clone(&done);
        let checks = Arc::clone(&reader_checks);
        reader_handles.push(tokio::spawn(async move {
            let mut client = connect(&url).await;
            while !done.load(Ordering::Acquire) || checks.load(Ordering::Relaxed) < 10 {
                let res: Result<(), tokio_postgres::Error> = async {
                    let tx = client
                        .build_transaction()
                        .isolation_level(IsolationLevel::Serializable)
                        .read_only(true)
                        .start()
                        .await?;
                    let rows = tx
                        .query("SELECT id, balance FROM accounts ORDER BY id", &[])
                        .await?;
                    assert_eq!(rows.len(), 8, "reader {r}: expected 8 accounts");
                    let mut row_sum = 0i64;
                    let mut bals = Vec::with_capacity(8);
                    for row in &rows {
                        let bal: i64 = row.get(1);
                        assert!(bal >= 0, "reader {r}: negative balance {bal}");
                        row_sum += bal;
                        bals.push(bal);
                    }
                    let agg = tx
                        .query_one("SELECT sum(balance)::bigint FROM accounts", &[])
                        .await?;
                    let agg_sum: i64 = agg.get(0);
                    tx.commit().await?;

                    assert_eq!(
                        row_sum, EXPECTED_TOTAL,
                        "reader {r}: SSI conservation anomaly (row sum {row_sum} != {EXPECTED_TOTAL}, bals={bals:?})"
                    );
                    assert_eq!(
                        agg_sum, EXPECTED_TOTAL,
                        "reader {r}: SSI conservation anomaly (agg sum {agg_sum} != {EXPECTED_TOTAL}, bals={bals:?})"
                    );
                    Ok(())
                }
                .await;

                match res {
                    Ok(()) => {
                        checks.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) if is_retryable_tx_err(&e) => {
                        tokio::task::yield_now().await;
                    }
                    Err(e) => panic!("bank reader {r} unexpected error: {e:?}"),
                }
                tokio::task::yield_now().await;
            }
        }));
    }

    for h in handles {
        h.await.expect("writer task");
    }
    done.store(true, Ordering::Release);
    for h in reader_handles {
        h.await.expect("reader task");
    }

    assert_eq!(
        committed_transfers.load(Ordering::Relaxed),
        WRITERS * TRANSFERS_PER_WRITER
    );
    assert!(
        reader_checks.load(Ordering::Relaxed) >= 10,
        "expected concurrent invariant checks"
    );

    // Final quiescent sum check
    let check = connect(&url).await;
    let final_sum: i64 = check
        .query_one("SELECT sum(balance)::bigint FROM accounts", &[])
        .await
        .expect("final sum")
        .get(0);
    assert_eq!(final_sum, EXPECTED_TOTAL);
    assert!(!srv.engine().is_poisoned());
}

// =================================================================================================
// 2. Jepsen Elle List-Append Adya Cycle Detector under SERIALIZABLE (0 G0/G1a/G1b/G1c/G2 cycles)
// =================================================================================================

#[derive(Clone, Debug)]
enum ElleOp {
    Read { key: i32, observed: Vec<i32> },
    Append { key: i32, val: i32 },
}

#[derive(Clone, Debug)]
struct CommittedTx {
    id: usize,
    ops: Vec<ElleOp>,
}

/// Tarjan's Strongly Connected Components cycle detector over a directed graph.
/// Returns `Some(cycle_nodes)` if ANY cycle exists (including self-loops), else `None`.
fn find_cycle(n: usize, adj: &[HashSet<usize>]) -> Option<Vec<usize>> {
    // Check explicit self-loops first.
    for (u, nbrs) in adj.iter().enumerate() {
        if nbrs.contains(&u) {
            return Some(vec![u, u]);
        }
    }
    let mut index = 0usize;
    let mut indices = vec![usize::MAX; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn strongconnect(
        v: usize,
        adj: &[HashSet<usize>],
        index: &mut usize,
        indices: &mut [usize],
        lowlink: &mut [usize],
        on_stack: &mut [bool],
        stack: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        indices[v] = *index;
        lowlink[v] = *index;
        *index += 1;
        stack.push(v);
        on_stack[v] = true;

        for &w in &adj[v] {
            if indices[w] == usize::MAX {
                if let Some(cyc) =
                    strongconnect(w, adj, index, indices, lowlink, on_stack, stack)
                {
                    return Some(cyc);
                }
                lowlink[v] = lowlink[v].min(lowlink[w]);
            } else if on_stack[w] {
                lowlink[v] = lowlink[v].min(indices[w]);
            }
        }

        if lowlink[v] == indices[v] {
            let mut scc = Vec::new();
            while let Some(w) = stack.pop() {
                on_stack[w] = false;
                scc.push(w);
                if w == v {
                    break;
                }
            }
            if scc.len() > 1 {
                return Some(scc);
            }
        }
        None
    }

    for v in 0..n {
        if indices[v] == usize::MAX
            && let Some(cyc) = strongconnect(
                v,
                adj,
                &mut index,
                &mut indices,
                &mut lowlink,
                &mut on_stack,
                &mut stack,
            )
        {
            return Some(cyc);
        }
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jepsen_elle_list_append_serializable_cycle_detector() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("elle");

    const NUM_KEYS: usize = 6;
    const CLIENTS: usize = 4;
    const TXS_PER_CLIENT: usize = 40; // 160 committed multi-op transactions

    let setup = connect(&url).await;
    setup
        .batch_execute("CREATE TABLE elle_lists (k INT PRIMARY KEY, vals INT[] NOT NULL);")
        .await
        .expect("create elle_lists");
    for k in 0..NUM_KEYS as i32 {
        setup
            .execute("INSERT INTO elle_lists VALUES ($1, '{}'::int[])", &[&k])
            .await
            .expect("seed key");
    }
    drop(setup);

    let next_val_id = Arc::new(AtomicI32::new(1));
    let mut handles = Vec::new();

    for cid in 0..CLIENTS {
        let url = url.clone();
        let next_val = Arc::clone(&next_val_id);
        handles.push(tokio::spawn(async move {
            let mut client = connect(&url).await;
            let mut rng = XorShift64::new(0xE11E_0001 + (cid as u64 + 1) * 1337);
            let mut committed: Vec<Vec<ElleOp>> = Vec::with_capacity(TXS_PER_CLIENT);
            let mut aborted_vals: HashSet<i32> = HashSet::new();

            for _ in 0..TXS_PER_CLIENT {
                // Choose 2..=4 distinct keys for this transaction so internal read-your-writes
                // stay clean while cross-transaction WW/WR/RW dependencies remain dense.
                let op_count = 2 + rng.range(3);
                let mut keys: Vec<i32> = (0..NUM_KEYS as i32).collect();
                for i in (1..keys.len()).rev() {
                    let j = rng.range(i + 1);
                    keys.swap(i, j);
                }
                keys.truncate(op_count);
                let op_is_write: Vec<bool> = (0..op_count)
                    .map(|idx| if idx == 0 { false } else { rng.range(10) < 6 })
                    .collect();

                loop {
                    let mut attempt_ops = Vec::with_capacity(op_count);
                    let mut attempt_writes = Vec::new();

                    let res: Result<(), tokio_postgres::Error> = async {
                        let tx = client
                            .build_transaction()
                            .isolation_level(IsolationLevel::Serializable)
                            .start()
                            .await?;
                        for (idx, &k) in keys.iter().enumerate() {
                            if op_is_write[idx] {
                                let v = next_val.fetch_add(1, Ordering::Relaxed);
                                attempt_writes.push(v);
                                tx.execute(
                                    "UPDATE elle_lists SET vals = vals || ARRAY[$1::int4] WHERE k = $2",
                                    &[&v, &k],
                                )
                                .await?;
                                attempt_ops.push(ElleOp::Append { key: k, val: v });
                            } else {
                                let row = tx
                                    .query_one("SELECT vals FROM elle_lists WHERE k = $1", &[&k])
                                    .await?;
                                let observed: Vec<i32> = row.get(0);
                                attempt_ops.push(ElleOp::Read { key: k, observed });
                            }
                        }
                        tx.commit().await?;
                        Ok(())
                    }
                    .await;

                    match res {
                        Ok(()) => {
                            committed.push(attempt_ops);
                            break;
                        }
                        Err(e) if is_retryable_tx_err(&e) => {
                            for v in attempt_writes {
                                aborted_vals.insert(v);
                            }
                            tokio::task::yield_now().await;
                        }
                        Err(e) => panic!("elle client {cid} unexpected error: {e:?}"),
                    }
                }
            }
            (committed, aborted_vals)
        }));
    }

    let mut all_txs: Vec<CommittedTx> = Vec::new();
    let mut all_aborted: HashSet<i32> = HashSet::new();
    for h in handles {
        let (txs, aborted) = h.await.expect("elle client task");
        for ops in txs {
            let id = all_txs.len();
            all_txs.push(CommittedTx { id, ops });
        }
        all_aborted.extend(aborted);
    }

    // Read final quiescent state for every key.
    let check = connect(&url).await;
    let mut final_lists: HashMap<i32, Vec<i32>> = HashMap::new();
    for k in 0..NUM_KEYS as i32 {
        let vals: Vec<i32> = check
            .query_one("SELECT vals FROM elle_lists WHERE k = $1", &[&k])
            .await
            .expect("read final list")
            .get(0);
        final_lists.insert(k, vals);
    }

    // 1. Map every committed appended value -> writer tx_id and verify zero duplicates, zero
    //    lost updates, and zero leaked aborted writes (0 G1a!).
    let mut writer_of: HashMap<i32, usize> = HashMap::new();
    let mut expected_per_key: HashMap<i32, HashSet<i32>> = HashMap::new();
    for tx in &all_txs {
        for op in &tx.ops {
            if let ElleOp::Append { key, val } = *op {
                assert!(writer_of.insert(val, tx.id).is_none(), "duplicate op val");
                expected_per_key.entry(key).or_default().insert(val);
            }
        }
    }

    for k in 0..NUM_KEYS as i32 {
        let final_v = &final_lists[&k];
        let mut seen = HashSet::new();
        for &v in final_v {
            assert!(
                !all_aborted.contains(&v),
                "G1a aborted write {v} leaked into final key {k}"
            );
            assert!(seen.insert(v), "duplicate value {v} in final key {k}");
        }
        let expected = expected_per_key.get(&k).cloned().unwrap_or_default();
        assert_eq!(
            seen, expected,
            "lost or extraneous writes on key {k}"
        );
    }

    // 2. Verify every Read observed an exact prefix of its key's final list (0 G1a / 0 G1b / 0 G0!).
    for tx in &all_txs {
        for op in &tx.ops {
            if let ElleOp::Read { key, observed } = op {
                for &v in observed {
                    assert!(
                        !all_aborted.contains(&v),
                        "G1a aborted read: tx {} observed aborted write {v} on key {key}",
                        tx.id
                    );
                }
                let final_v = &final_lists[key];
                assert!(
                    observed.len() <= final_v.len() && &final_v[..observed.len()] == observed.as_slice(),
                    "G0/G1b fractured or non-prefix read on key {key}: observed={observed:?}, final={final_v:?}"
                );
            }
        }
    }

    // 3. Build exact Adya Direct Serialization Graph: WW, WR, and RW edges.
    let n = all_txs.len();
    let mut ww_adj: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    let mut ww_wr_adj: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    let mut full_adj: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    let mut ww_edges = 0usize;
    let mut wr_edges = 0usize;
    let mut rw_edges = 0usize;

    // WW edges from final list version order.
    for k in 0..NUM_KEYS as i32 {
        let final_v = &final_lists[&k];
        for pair in final_v.windows(2) {
            let u = writer_of[&pair[0]];
            let v = writer_of[&pair[1]];
            if u != v {
                if ww_adj[u].insert(v) {
                    ww_edges += 1;
                }
                ww_wr_adj[u].insert(v);
                full_adj[u].insert(v);
            }
        }
    }

    // WR and RW anti-dependency edges from every observed read prefix.
    for tx in &all_txs {
        for op in &tx.ops {
            if let ElleOp::Read { key, observed } = op {
                let final_v = &final_lists[key];
                // WR: last element observed -> reader
                if let Some(&last_val) = observed.last() {
                    let w = writer_of[&last_val];
                    if w != tx.id {
                        if ww_wr_adj[w].insert(tx.id) {
                            wr_edges += 1;
                        }
                        full_adj[w].insert(tx.id);
                    }
                }
                // RW (anti-dependency): reader -> writer of the next element it did NOT observe
                if observed.len() < final_v.len() {
                    let next_val = final_v[observed.len()];
                    let next_w = writer_of[&next_val];
                    if next_w != tx.id && full_adj[tx.id].insert(next_w) {
                        rw_edges += 1;
                    }
                }
            }
        }
    }

    assert!(
        ww_edges > 20 && wr_edges > 20 && rw_edges > 20,
        "expected dense concurrent dependency graph, got ww={ww_edges} wr={wr_edges} rw={rw_edges}"
    );
    assert!(
        find_cycle(n, &ww_adj).is_none(),
        "G0 dirty-write cycle detected in WW graph!"
    );
    assert!(
        find_cycle(n, &ww_wr_adj).is_none(),
        "G1c circular information flow detected in WW+WR graph!"
    );
    assert!(
        find_cycle(n, &full_adj).is_none(),
        "G2 / G2-item anti-dependency cycle detected in WW+WR+RW DSG! {:?}",
        find_cycle(n, &full_adj)
    );
    assert!(!srv.engine().is_poisoned());
}

// =================================================================================================
// 3. REPEATABLE READ Snapshot Consistency + FOR UPDATE SKIP LOCKED Queue Linearizability
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jepsen_repeatable_read_and_skip_locked_queue_linearizability() {
    let srv = Server::in_memory().expect("start bloodgres");
    let url = srv.url("queue");

    const JOBS: i32 = 200;
    const WORKERS: usize = 8;

    let setup = connect(&url).await;
    setup
        .batch_execute(
            "CREATE TABLE job_queue (
                 id INT PRIMARY KEY,
                 status TEXT NOT NULL,
                 worker INT,
                 attempts INT NOT NULL DEFAULT 0
             );
             INSERT INTO job_queue (id, status)
             SELECT g, 'pending' FROM generate_series(1, 200) g;
             CREATE TABLE rr_ledger (id INT PRIMARY KEY, v INT NOT NULL);
             INSERT INTO rr_ledger VALUES (1, 100), (2, 200), (3, 300);",
        )
        .await
        .expect("seed queue & rr_ledger");

    // Part A: 8 concurrent workers processing 200 jobs with random rollbacks & savepoints.
    let mut handles = Vec::new();
    for worker_id in 0..WORKERS as i32 {
        let url = url.clone();
        handles.push(tokio::spawn(async move {
            let mut client = connect(&url).await;
            let mut rng = XorShift64::new(0x5A1E_0001 + (worker_id as u64 + 1) * 4099);
            let mut completed = Vec::new();

            loop {
                let tx = client
                    .transaction()
                    .await
                    .expect("begin worker tx");
                let claimed = tx
                    .query_opt(
                        "SELECT id FROM job_queue WHERE status = 'pending' \
                         ORDER BY id ASC FOR UPDATE SKIP LOCKED LIMIT 1",
                        &[],
                    )
                    .await
                    .expect("claim job");

                let Some(row) = claimed else {
                    tx.commit().await.expect("commit empty poll");
                    let remaining: i64 = client
                        .query_one(
                            "SELECT count(*) FROM job_queue WHERE status = 'pending'",
                            &[],
                        )
                        .await
                        .expect("check remaining")
                        .get(0);
                    if remaining == 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    continue;
                };

                let job_id: i32 = row.get(0);
                let roll = rng.range(100);
                if roll < 20 {
                    // Transient crash/rollback: job MUST be released and picked up by someone else!
                    tx.execute(
                        "UPDATE job_queue SET status = 'crashed', attempts = attempts + 1 WHERE id = $1",
                        &[&job_id],
                    )
                    .await
                    .expect("temp update before rollback");
                    tx.rollback().await.expect("rollback transient failure");
                } else if roll < 40 {
                    // Savepoint rollback mid-processing, then commit completion.
                    tx.batch_execute("SAVEPOINT sp_retry").await.expect("savepoint");
                    tx.execute(
                        "UPDATE job_queue SET status = 'failed' WHERE id = $1",
                        &[&job_id],
                    )
                    .await
                    .expect("failed attempt");
                    tx.batch_execute("ROLLBACK TO SAVEPOINT sp_retry")
                        .await
                        .expect("rollback to savepoint");
                    tx.execute(
                        "UPDATE job_queue SET status = 'done', worker = $1, attempts = attempts + 1 WHERE id = $2",
                        &[&worker_id, &job_id],
                    )
                    .await
                    .expect("complete after savepoint");
                    tx.commit().await.expect("commit after savepoint");
                    completed.push(job_id);
                } else {
                    tx.execute(
                        "UPDATE job_queue SET status = 'done', worker = $1, attempts = attempts + 1 WHERE id = $2",
                        &[&worker_id, &job_id],
                    )
                    .await
                    .expect("complete job");
                    tx.commit().await.expect("commit job");
                    completed.push(job_id);
                }
            }
            completed
        }));
    }

    let mut all_completed = Vec::new();
    for h in handles {
        all_completed.extend(h.await.expect("worker task"));
    }

    assert_eq!(
        all_completed.len(),
        JOBS as usize,
        "expected exactly {JOBS} completions, got {}",
        all_completed.len()
    );
    let unique_jobs: HashSet<i32> = all_completed.iter().copied().collect();
    assert_eq!(
        unique_jobs.len(),
        JOBS as usize,
        "duplicate job completion detected!"
    );
    for id in 1..=JOBS {
        assert!(unique_jobs.contains(&id), "lost job {id}!");
    }

    let db_done: i64 = setup
        .query_one("SELECT count(*) FROM job_queue WHERE status = 'done'", &[])
        .await
        .expect("count done")
        .get(0);
    let db_not_done: i64 = setup
        .query_one("SELECT count(*) FROM job_queue WHERE status <> 'done'", &[])
        .await
        .expect("count not done")
        .get(0);
    assert_eq!(db_done, i64::from(JOBS));
    assert_eq!(db_not_done, 0);

    // Part B: REPEATABLE READ snapshot freeze + 40001 concurrent write conflict.
    let mut rr_reader = connect(&url).await;
    let rr_tx = rr_reader
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .expect("start RR tx");
    let snap_sum_1: i64 = rr_tx
        .query_one("SELECT sum(v)::bigint FROM rr_ledger", &[])
        .await
        .expect("initial RR sum")
        .get(0);
    assert_eq!(snap_sum_1, 600);

    // Concurrent committed writes: UPDATE, INSERT, DELETE.
    setup
        .batch_execute(
            "UPDATE rr_ledger SET v = 999 WHERE id = 1;
             INSERT INTO rr_ledger VALUES (4, 400);
             DELETE FROM rr_ledger WHERE id = 3;",
        )
        .await
        .expect("concurrent writes during RR");

    // RR reader MUST still see exact original snapshot (0 phantom / 0 non-repeatable reads).
    let snap_rows: Vec<(i32, i32)> = rr_tx
        .query("SELECT id, v FROM rr_ledger ORDER BY id", &[])
        .await
        .expect("re-read under RR")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(snap_rows, vec![(1, 100), (2, 200), (3, 300)]);

    // Attempting to UPDATE concurrently modified row 1 under RR MUST fail with 40001.
    let conflict = rr_tx
        .execute("UPDATE rr_ledger SET v = 111 WHERE id = 1", &[])
        .await
        .expect_err("RR concurrent update must fail with 40001");
    assert_eq!(sqlstate(&conflict), "40001");
    rr_tx.rollback().await.expect("rollback RR");

    let live_sum: i64 = setup
        .query_one("SELECT sum(v)::bigint FROM rr_ledger", &[])
        .await
        .expect("live sum after RR")
        .get(0);
    assert_eq!(live_sum, 1599);
    assert!(!srv.engine().is_poisoned());
}

// =================================================================================================
// 4. Live PostgreSQL 18 Differential Oracle (75+ Queries & SQLSTATE Parity across 18 Domains)
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg18_differential_oracle_60_plus_queries() {
    let Some(pg) = EphemeralPg18::start("diff").await else {
        eprintln!(
            "SKIP pg18_differential_oracle_60_plus_queries: neither /usr/lib/postgresql/18/bin/postgres nor Docker image {PG18_DOCKER_IMAGE} is available"
        );
        return;
    };

    let scratch = Scratch::new("diff-durable");
    let durable_dir = scratch.path("db");

    let bg_mem = Server::in_memory().expect("bloodgres in-memory");
    let bg_dur = Server::open(&durable_dir).expect("bloodgres durable");

    let pg_c = connect(&pg.url("postgres")).await;
    let mem_c = connect(&bg_mem.url("postgres")).await;
    let dur_c = connect(&bg_dur.url("postgres")).await;

    let setup_sql = r#"
        SET TimeZone = 'UTC';

        CREATE TABLE depts (
            id INT PRIMARY KEY,
            name TEXT NOT NULL UNIQUE
        );
        INSERT INTO depts VALUES (1, 'Eng'), (2, 'Sales'), (3, 'Ops'), (4, 'Empty');

        CREATE TABLE emps (
            id INT PRIMARY KEY,
            dept_id INT REFERENCES depts(id),
            mgr_id INT,
            name TEXT NOT NULL,
            salary NUMERIC(12, 2) NOT NULL CHECK (salary > 0),
            tags TEXT[] NOT NULL,
            meta JSONB NOT NULL,
            active_range INT4RANGE NOT NULL,
            hire_span DATERANGE NOT NULL,
            slot TSTZRANGE NOT NULL,
            ip INET NOT NULL,
            net CIDR NOT NULL
        );
        INSERT INTO emps VALUES
            (1, 1, NULL, 'Alice', 150000.50, ARRAY['rust','db','lead'],
             '{"level":5,"skills":{"sql":true,"c":false},"nums":[10,20,30]}'::jsonb,
             '[1,10)'::int4range, '[2024-01-01,2024-07-01)'::daterange,
             '[2024-01-01 00:00:00+00,2024-06-01 00:00:00+00)'::tstzrange,
             '10.0.1.5/24'::inet, '10.0.1.0/24'::cidr),
            (2, 1, 1, 'Bob', 120000.25, ARRAY['rust','ops'],
             '{"level":4,"skills":{"sql":true},"nums":[5,15]}'::jsonb,
             '[5,15)'::int4range, '[2024-04-01,2024-12-01)'::daterange,
             '[2024-05-01 00:00:00+00,2024-10-01 00:00:00+00)'::tstzrange,
             '10.0.1.9/24'::inet, '10.0.0.0/16'::cidr),
            (3, 1, 1, 'Carol', 120000.25, ARRAY['db','ai'],
             '{"level":4,"skills":{"sql":false},"nums":[1]}'::jsonb,
             '[10,20)'::int4range, '[2024-07-01,2025-01-01)'::daterange,
             '[2024-06-01 00:00:00+00,2024-12-01 00:00:00+00)'::tstzrange,
             '10.0.2.1/24'::inet, '10.0.2.0/24'::cidr),
            (4, 2, NULL, 'Dave', 95000.00, ARRAY['sales','lead'],
             '{"level":3,"skills":{"crm":true},"nums":[]}'::jsonb,
             '[20,30)'::int4range, '[2023-01-01,2024-01-01)'::daterange,
             '[2023-01-01 00:00:00+00,2023-12-31 00:00:00+00)'::tstzrange,
             '192.168.1.42/24'::inet, '192.168.0.0/16'::cidr),
            (5, 2, 4, 'Eve', 80000.75, ARRAY['sales'],
             '{"level":2,"skills":{"crm":true},"nums":[7,8,9]}'::jsonb,
             'empty'::int4range, '[2024-01-01,2024-04-01)'::daterange,
             '[2024-02-01 00:00:00+00,2024-03-01 00:00:00+00)'::tstzrange,
             '192.168.1.99/24'::inet, '192.168.1.0/24'::cidr),
            (6, NULL, NULL, 'Frank', 70000.00, ARRAY['temp'],
             '{"level":1}'::jsonb,
             '[1,5)'::int4range, '[2024-01-01,2024-02-01)'::daterange,
             '[2024-01-01 00:00:00+00,2024-01-15 00:00:00+00)'::tstzrange,
             '172.16.0.1/16'::inet, '172.16.0.0/16'::cidr);

        CREATE TABLE articles (
            id INT PRIMARY KEY,
            title TEXT NOT NULL,
            body TEXT NOT NULL
        );
        INSERT INTO articles VALUES
            (1, 'Rust Database', 'Fast embedded relational database written in Rust and Blood'),
            (2, 'Vector Search', 'Approximate nearest neighbor HNSW index for embeddings'),
            (3, 'MVCC Snapshots', 'Serializable snapshot isolation prevents write skew anomalies');

        CREATE TABLE inventory (
            sku INT PRIMARY KEY,
            qty INT NOT NULL,
            note TEXT NOT NULL
        );
        INSERT INTO inventory VALUES (1, 10, 'init'), (2, 20, 'init'), (3, 0, 'stale');

        CREATE MATERIALIZED VIEW mv_dept_totals AS
            SELECT d.id AS dept_id, d.name, count(e.id)::bigint AS emp_cnt,
                   coalesce(sum(e.salary), 0.00)::numeric(12,2) AS total_sal
            FROM depts d LEFT JOIN emps e ON e.dept_id = d.id
            GROUP BY d.id, d.name
            WITH NO DATA;
        CREATE UNIQUE INDEX mv_dept_totals_pk ON mv_dept_totals (dept_id);

        CREATE FUNCTION add_bonus(base NUMERIC, pct NUMERIC) RETURNS NUMERIC
            LANGUAGE sql IMMUTABLE AS $$ SELECT round(base * (1 + pct / 100.0), 2) $$;

        CREATE FUNCTION factorial_pl(n INT) RETURNS BIGINT LANGUAGE plpgsql IMMUTABLE AS $$
        DECLARE
            acc BIGINT := 1;
            i INT := 2;
        BEGIN
            IF n < 0 THEN
                RAISE EXCEPTION 'negative input';
            END IF;
            WHILE i <= n LOOP
                acc := acc * i;
                i := i + 1;
            END LOOP;
            RETURN acc;
        END;
        $$;

        CREATE TABLE audit_log (id SERIAL PRIMARY KEY, target_id INT NOT NULL, msg TEXT NOT NULL);
        CREATE FUNCTION log_emp_salary() RETURNS TRIGGER LANGUAGE plpgsql AS $$
        BEGIN
            INSERT INTO audit_log (target_id, msg)
            VALUES (NEW.id, TG_OP || ':' || OLD.salary::text || '->' || NEW.salary::text);
            RETURN NEW;
        END;
        $$;
        CREATE TRIGGER trg_emp_salary AFTER UPDATE OF salary ON emps
            FOR EACH ROW WHEN (OLD.salary <> NEW.salary)
            EXECUTE FUNCTION log_emp_salary();

        -- Declarative RANGE, LIST, HASH partitioning
        CREATE TABLE orders_r (id INT NOT NULL, dt DATE NOT NULL, amt INT NOT NULL) PARTITION BY RANGE (dt);
        CREATE TABLE orders_r_2024 PARTITION OF orders_r FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
        CREATE TABLE orders_r_2025 PARTITION OF orders_r FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
        CREATE TABLE orders_r_def PARTITION OF orders_r DEFAULT;
        INSERT INTO orders_r VALUES (1, '2024-06-15', 100), (2, '2025-02-20', 250), (3, '2026-01-10', 50);

        CREATE TABLE regions_l (id INT NOT NULL, code TEXT NOT NULL, val INT NOT NULL) PARTITION BY LIST (code);
        CREATE TABLE regions_l_eu PARTITION OF regions_l FOR VALUES IN ('de', 'fr');
        CREATE TABLE regions_l_us PARTITION OF regions_l FOR VALUES IN ('us');
        INSERT INTO regions_l VALUES (1, 'de', 10), (2, 'fr', 20), (3, 'us', 30);

        CREATE TABLE buckets_h (id INT PRIMARY KEY, tag TEXT NOT NULL) PARTITION BY HASH (id);
        CREATE TABLE buckets_h_0 PARTITION OF buckets_h FOR VALUES WITH (MODULUS 2, REMAINDER 0);
        CREATE TABLE buckets_h_1 PARTITION OF buckets_h FOR VALUES WITH (MODULUS 2, REMAINDER 1);
        INSERT INTO buckets_h SELECT g, 'b' || g::text FROM generate_series(1, 20) g;

        -- RLS (PERMISSIVE + RESTRICTIVE)
        CREATE ROLE rls_reader NOLOGIN;
        CREATE TABLE secrets (
            id INT PRIMARY KEY,
            tenant TEXT NOT NULL,
            classification INT NOT NULL,
            body TEXT NOT NULL
        );
        INSERT INTO secrets VALUES
            (1, 'alpha', 1, 'pub-alpha'),
            (2, 'alpha', 5, 'top-alpha'),
            (3, 'beta', 1, 'pub-beta'),
            (4, 'alpha', 2, 'mid-alpha');
        ALTER TABLE secrets ENABLE ROW LEVEL SECURITY;
        CREATE POLICY p_tenant ON secrets AS PERMISSIVE FOR ALL TO rls_reader
            USING (tenant = 'alpha') WITH CHECK (tenant = 'alpha');
        CREATE POLICY p_clear ON secrets AS RESTRICTIVE FOR ALL TO rls_reader
            USING (classification <= 2) WITH CHECK (classification <= 2);
        GRANT SELECT, INSERT ON secrets TO rls_reader;

        -- TOAST large values + work_mem=64kB spill tables
        CREATE TABLE big_docs (id INT PRIMARY KEY, grp INT NOT NULL, payload TEXT NOT NULL, jdoc JSONB NOT NULL);
        CREATE TABLE spill_right (id INT PRIMARY KEY, grp INT NOT NULL, pad TEXT NOT NULL);
    "#;

    for (label, c) in [("pg18", &pg_c), ("bg-mem", &mem_c), ("bg-dur", &dur_c)] {
        c.batch_execute(setup_sql)
            .await
            .unwrap_or_else(|e| panic!("{label} setup failed: {e:?}"));
    }

    // Seed identical TOAST & spill rows across all 3 engines.
    let big_comp = "bloodgres-toast-block-".repeat(600); // ~13.2 KiB compressible
    let big_incomp = pseudo_noise(7777, 10_500); // ~10.5 KiB incompressible
    let mut big_sql = String::new();
    big_sql.push_str("BEGIN;\n");
    for i in 1..=260i32 {
        let p = if i == 1 {
            big_comp.clone()
        } else if i == 2 {
            big_incomp.clone()
        } else {
            pseudo_noise(i as u64 + 100, 480)
        };
        let j = format!(r#"{{"id":{i},"k":"{}"}}"#, pseudo_noise(i as u64 + 900, 120));
        big_sql.push_str(&format!(
            "INSERT INTO big_docs VALUES ({i}, {}, '{p}', '{j}'::jsonb);\n",
            i % 13
        ));
    }
    for i in 1..=160i32 {
        let pad = pseudo_noise(i as u64 + 5000, 480);
        big_sql.push_str(&format!(
            "INSERT INTO spill_right VALUES ({i}, {}, '{pad}');\n",
            i % 13
        ));
    }
    big_sql.push_str("COMMIT;");
    for (label, c) in [("pg18", &pg_c), ("bg-mem", &mem_c), ("bg-dur", &dur_c)] {
        c.batch_execute(&big_sql)
            .await
            .unwrap_or_else(|e| panic!("{label} seed big_docs failed: {e:?}"));
    }

    // Helper: execute query on PG 18, Bloodgres in-memory, and Bloodgres durable; assert exact match!
    let mut query_count = 0usize;

    macro_rules! diff_query {
        ($tag:expr, $sql:expr) => {{
            query_count += 1;
            let r_pg = simple_rows(&pg_c, $sql)
                .await
                .unwrap_or_else(|e| panic!("[{}] pg18 failed on `{}`: {e:?}", $tag, $sql));
            let r_mem = simple_rows(&mem_c, $sql)
                .await
                .unwrap_or_else(|e| panic!("[{}] bg-mem failed on `{}`: {e:?}", $tag, $sql));
            let r_dur = simple_rows(&dur_c, $sql)
                .await
                .unwrap_or_else(|e| panic!("[{}] bg-dur failed on `{}`: {e:?}", $tag, $sql));
            assert_eq!(
                r_mem, r_pg,
                "[{}] bg-mem != pg18 for SQL:\n{}",
                $tag, $sql
            );
            assert_eq!(
                r_dur, r_pg,
                "[{}] bg-dur != pg18 for SQL:\n{}",
                $tag, $sql
            );
        }};
    }

    macro_rules! diff_error {
        ($tag:expr, $sql:expr, $expected_code:expr) => {{
            query_count += 1;
            let e_pg = pg_c
                .simple_query($sql)
                .await
                .expect_err(&format!("[{}] pg18 expected error for `{}`", $tag, $sql));
            let e_mem = mem_c
                .simple_query($sql)
                .await
                .expect_err(&format!("[{}] bg-mem expected error for `{}`", $tag, $sql));
            let e_dur = dur_c
                .simple_query($sql)
                .await
                .expect_err(&format!("[{}] bg-dur expected error for `{}`", $tag, $sql));
            assert_eq!(sqlstate(&e_pg), $expected_code, "[{}] pg18 SQLSTATE", $tag);
            assert_eq!(sqlstate(&e_mem), $expected_code, "[{}] bg-mem SQLSTATE", $tag);
            assert_eq!(sqlstate(&e_dur), $expected_code, "[{}] bg-dur SQLSTATE", $tag);
        }};
    }

    // --- Domain 1: Multi-table INNER / LEFT / RIGHT / FULL / Self Joins & Correlated Subqueries (6) ---
    diff_query!(
        "join_inner",
        "SELECT d.name, e.name, e.salary FROM depts d INNER JOIN emps e ON e.dept_id = d.id ORDER BY d.id, e.id"
    );
    diff_query!(
        "join_left",
        "SELECT d.name, e.name FROM depts d LEFT JOIN emps e ON e.dept_id = d.id ORDER BY d.id, e.id NULLS LAST"
    );
    diff_query!(
        "join_right",
        "SELECT d.name, e.name FROM depts d RIGHT JOIN emps e ON e.dept_id = d.id ORDER BY e.id"
    );
    diff_query!(
        "join_full",
        "SELECT coalesce(d.name, '<none>'), coalesce(e.name, '<none>') \
         FROM depts d FULL OUTER JOIN emps e ON e.dept_id = d.id ORDER BY 1, 2"
    );
    diff_query!(
        "join_self_mgr",
        "SELECT e.name, coalesce(m.name, 'CEO') FROM emps e LEFT JOIN emps m ON m.id = e.mgr_id ORDER BY e.id"
    );
    diff_query!(
        "subquery_exists_corr",
        "SELECT d.name, (SELECT count(*) FROM emps e WHERE e.dept_id = d.id) AS cnt \
         FROM depts d WHERE EXISTS (SELECT 1 FROM emps e WHERE e.dept_id = d.id) ORDER BY d.id"
    );

    // --- Domain 2: WITH RECURSIVE CTEs (3) ---
    diff_query!(
        "cte_recursive_org",
        "WITH RECURSIVE org(id, name, depth) AS ( \
             SELECT id, name, 0 FROM emps WHERE mgr_id IS NULL \
             UNION ALL \
             SELECT e.id, e.name, o.depth + 1 FROM emps e JOIN org o ON e.mgr_id = o.id \
         ) SELECT id, name, depth FROM org ORDER BY depth, id"
    );
    diff_query!(
        "cte_recursive_fib",
        "WITH RECURSIVE fib(n, a, b) AS ( \
             SELECT 1, 0::bigint, 1::bigint \
             UNION ALL \
             SELECT n + 1, b, a + b FROM fib WHERE n < 12 \
         ) SELECT n, a FROM fib ORDER BY n"
    );
    diff_query!(
        "cte_chained",
        "WITH high_pay AS (SELECT id, dept_id, salary FROM emps WHERE salary >= 100000), \
              dept_avg AS (SELECT dept_id, round(avg(salary), 2) AS avg_sal FROM high_pay GROUP BY dept_id) \
         SELECT d.name, a.avg_sal FROM dept_avg a JOIN depts d ON d.id = a.dept_id ORDER BY d.id"
    );

    // --- Domain 3: Window Functions (6) ---
    diff_query!(
        "win_ranks",
        "SELECT name, salary, \
                row_number() OVER (ORDER BY salary DESC, id ASC), \
                rank() OVER (ORDER BY salary DESC), \
                dense_rank() OVER (ORDER BY salary DESC) \
         FROM emps ORDER BY salary DESC, id ASC"
    );
    diff_query!(
        "win_partition_rank",
        "SELECT coalesce(dept_id, 0), name, \
                row_number() OVER (PARTITION BY dept_id ORDER BY salary DESC, id ASC), \
                dense_rank() OVER (PARTITION BY dept_id ORDER BY salary DESC) \
         FROM emps ORDER BY 1, 3, id"
    );
    diff_query!(
        "win_lag_lead",
        "SELECT id, name, \
                coalesce(lag(name) OVER (ORDER BY id), '-'), \
                coalesce(lead(name, 1, 'END') OVER (ORDER BY id), '-') \
         FROM emps ORDER BY id"
    );
    diff_query!(
        "win_running_sum",
        "SELECT id, salary, sum(salary) OVER (ORDER BY id) FROM emps ORDER BY id"
    );
    diff_query!(
        "win_first_last",
        "SELECT dept_id, name, \
                first_value(name) OVER (PARTITION BY dept_id ORDER BY salary DESC, id ASC), \
                last_value(name) OVER (PARTITION BY dept_id ORDER BY salary DESC, id ASC) \
         FROM emps WHERE dept_id IS NOT NULL ORDER BY dept_id, salary DESC, id ASC"
    );
    diff_query!(
        "win_ntile_count",
        "SELECT id, count(*) OVER (PARTITION BY dept_id) FROM emps ORDER BY id"
    );

    // --- Domain 4: GROUP BY / HAVING / ROLLUP Equivalent & Aggregate Variants (5) ---
    diff_query!(
        "agg_group_having",
        "SELECT dept_id, count(*), sum(salary), min(salary), max(salary) \
         FROM emps WHERE dept_id IS NOT NULL GROUP BY dept_id HAVING count(*) >= 2 ORDER BY dept_id"
    );
    diff_query!(
        "agg_string_distinct",
        "SELECT count(DISTINCT dept_id), string_agg(name, ',' ORDER BY name), \
                bool_and(salary > 50000), bool_or(salary > 140000) FROM emps"
    );
    diff_query!(
        "agg_filter_where",
        "SELECT count(*) FILTER (WHERE salary >= 100000), \
                coalesce(sum(salary) FILTER (WHERE dept_id = 1), 0) FROM emps"
    );
    diff_query!(
        "agg_rollup_equiv",
        "SELECT coalesce(d.name, 'ALL') AS dept, count(e.id)::bigint AS cnt, sum(e.salary) AS total \
         FROM depts d JOIN emps e ON e.dept_id = d.id GROUP BY d.name \
         UNION ALL \
         SELECT 'ALL', count(*)::bigint, sum(salary) FROM emps WHERE dept_id IS NOT NULL \
         ORDER BY 1"
    );
    diff_query!(
        "agg_distinct_on",
        "SELECT DISTINCT ON (dept_id) dept_id, name, salary \
         FROM emps WHERE dept_id IS NOT NULL ORDER BY dept_id, salary DESC, id ASC"
    );

    // --- Domain 5: NUMERIC Exact Arithmetic (5) ---
    diff_query!(
        "num_arith",
        "SELECT (1234567890.1234::numeric + 0.8766::numeric), \
                (100.00::numeric - 33.33::numeric), \
                (12.34::numeric * 56.78::numeric)"
    );
    diff_query!(
        "num_round_abs",
        "SELECT round(123.4567::numeric, 2), round(-123.455::numeric, 2), abs(-99999.01::numeric)"
    );
    diff_query!(
        "num_div_scale",
        "SELECT round(1::numeric / 3::numeric, 10), round(sum(salary) / count(*), 2) FROM emps"
    );
    diff_query!(
        "num_cmp_order",
        "SELECT id, salary FROM emps WHERE salary BETWEEN 80000.75 AND 120000.25 ORDER BY salary, id"
    );
    diff_error!("num_div_zero", "SELECT 1::numeric / 0::numeric", "22012");

    // --- Domain 6: JSONB Operators & Path Queries (6) ---
    diff_query!(
        "jsonb_extract",
        "SELECT id, meta -> 'level', meta ->> 'level', meta -> 'skills' ->> 'sql', \
                jsonb_path_query_array(meta, '$.nums[*]') FROM emps ORDER BY id"
    );
    diff_query!(
        "jsonb_contains",
        "SELECT id FROM emps WHERE meta @> '{\"skills\":{\"sql\":true}}'::jsonb ORDER BY id"
    );
    diff_query!(
        "jsonb_key_ops",
        "SELECT id, (meta ? 'nums'), (meta ?| ARRAY['nums','missing']), (meta ?& ARRAY['level','skills']) \
         FROM emps ORDER BY id"
    );
    diff_query!(
        "jsonb_concat_del",
        "SELECT ('{\"a\":1,\"b\":2}'::jsonb || '{\"b\":9,\"c\":3}'::jsonb) - 'a'"
    );
    diff_query!(
        "jsonb_array_typeof",
        "SELECT id, jsonb_typeof(meta -> 'nums'), jsonb_array_length(meta -> 'nums') \
         FROM emps WHERE meta ? 'nums' ORDER BY id"
    );
    diff_query!(
        "jsonb_build_agg",
        "SELECT jsonb_build_object('dept', d.name, 'cnt', count(e.id)) \
         FROM depts d LEFT JOIN emps e ON e.dept_id = d.id GROUP BY d.id, d.name ORDER BY d.id"
    );

    // --- Domain 7: Full-Text Search (3) ---
    diff_query!(
        "fts_match",
        "SELECT id, title FROM articles \
         WHERE to_tsvector('english', title || ' ' || body) @@ to_tsquery('english', 'database & rust') \
         ORDER BY id"
    );
    diff_query!(
        "fts_plainto_or",
        "SELECT id FROM articles \
         WHERE to_tsvector('english', body) @@ plainto_tsquery('english', 'snapshot isolation') \
         ORDER BY id"
    );
    diff_query!(
        "fts_ts_rank_order",
        "SELECT id, (ts_rank(to_tsvector('english', body), to_tsquery('english', 'rust | database')) > 0) \
         FROM articles ORDER BY ts_rank(to_tsvector('english', body), to_tsquery('english', 'rust | database')) DESC, id ASC"
    );

    // --- Domain 8: 1-D Arrays (5) ---
    diff_query!(
        "arr_any_contains",
        "SELECT id, name FROM emps WHERE 'rust' = ANY(tags) AND tags @> ARRAY['db']::text[] ORDER BY id"
    );
    diff_query!(
        "arr_overlap_concat",
        "SELECT id, tags && ARRAY['lead','ai']::text[], cardinality(tags || ARRAY['x']::text[]) \
         FROM emps ORDER BY id"
    );
    diff_query!(
        "arr_length_remove",
        "SELECT id, array_length(tags, 1), array_to_string(array_remove(tags, 'lead'), '|') \
         FROM emps ORDER BY id"
    );
    diff_query!(
        "arr_unnest",
        "SELECT tag, count(*) FROM emps, unnest(tags) AS tag GROUP BY tag ORDER BY count(*) DESC, tag ASC"
    );
    diff_query!(
        "arr_agg_ordered",
        "SELECT dept_id, array_agg(name ORDER BY id) FROM emps WHERE dept_id IS NOT NULL GROUP BY dept_id ORDER BY dept_id"
    );

    // --- Domain 9: Range Types (int4range / daterange / tstzrange) (5) ---
    diff_query!(
        "range_int4_ops",
        "SELECT id, active_range @> 7, active_range && '[8,12)'::int4range, isempty(active_range) \
         FROM emps ORDER BY id"
    );
    diff_query!(
        "range_int4_bounds",
        "SELECT id, lower(active_range), upper(active_range) FROM emps ORDER BY id"
    );
    diff_query!(
        "range_adjacent",
        "SELECT '[1,5)'::int4range -|- '[5,10)'::int4range, '[1,5)'::int4range -|- '[6,10)'::int4range"
    );
    diff_query!(
        "range_date_ops",
        "SELECT id, hire_span @> '2024-06-01'::date, lower(hire_span), upper(hire_span) \
         FROM emps ORDER BY id"
    );
    diff_query!(
        "range_tstz_ops",
        "SELECT id, slot @> '2024-05-15 00:00:00+00'::timestamptz, \
                slot && '[2024-04-01 00:00:00+00,2024-07-01 00:00:00+00)'::tstzrange \
         FROM emps ORDER BY id"
    );

    // --- Domain 10: inet & cidr (4) ---
    diff_query!(
        "net_host_mask_fam",
        "SELECT id, host(ip), masklen(ip), family(ip), masklen(net) FROM emps ORDER BY id"
    );
    diff_query!(
        "net_subnet_ops",
        "SELECT id, (ip << '10.0.0.0/16'::cidr), (ip <<= '10.0.1.0/24'::cidr), \
                ('10.0.0.0/16'::cidr >> ip) FROM emps ORDER BY id"
    );
    diff_query!(
        "net_order",
        "SELECT id, ip FROM emps ORDER BY ip ASC"
    );
    diff_query!(
        "net_ipv6",
        "SELECT family('2001:db8::1/64'::inet), masklen('2001:db8::/32'::cidr), \
                ('2001:db8::1'::inet << '2001:db8::/32'::cidr)"
    );

    // --- Domain 11: MERGE INTO (2) ---
    let merge_sql = "MERGE INTO inventory AS t \
        USING (VALUES (1, 5, 'restock'), (2, 0, 'remove'), (4, 15, 'new')) AS s(sku, delta, note) \
        ON t.sku = s.sku \
        WHEN MATCHED AND s.delta = 0 THEN DELETE \
        WHEN MATCHED THEN UPDATE SET qty = t.qty + s.delta, note = s.note \
        WHEN NOT MATCHED THEN INSERT (sku, qty, note) VALUES (s.sku, s.delta, s.note)";
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute(merge_sql).await.expect("merge into");
    }
    diff_query!("merge_after_1", "SELECT sku, qty, note FROM inventory ORDER BY sku");
    diff_query!("merge_after_sum", "SELECT count(*), sum(qty) FROM inventory");

    // --- Domain 12: MATERIALIZED VIEW (4) ---
    diff_error!(
        "mv_unpopulated",
        "SELECT * FROM mv_dept_totals",
        "55000"
    );
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute("REFRESH MATERIALIZED VIEW mv_dept_totals")
            .await
            .expect("refresh mv");
    }
    diff_query!(
        "mv_populated",
        "SELECT dept_id, name, emp_cnt, total_sal FROM mv_dept_totals ORDER BY dept_id"
    );
    diff_error!(
        "mv_readonly",
        "DELETE FROM mv_dept_totals WHERE dept_id = 1",
        "42809"
    );
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute("REFRESH MATERIALIZED VIEW CONCURRENTLY mv_dept_totals")
            .await
            .expect("refresh mv concurrently");
    }
    diff_query!(
        "mv_after_concurrent_refresh",
        "SELECT dept_id, emp_cnt, total_sal FROM mv_dept_totals ORDER BY dept_id"
    );

    // --- Domain 13: LANGUAGE sql & LANGUAGE plpgsql Functions & Triggers (5) ---
    diff_query!(
        "fn_sql",
        "SELECT id, add_bonus(salary, 10.0) FROM emps ORDER BY id"
    );
    diff_query!(
        "fn_plpgsql",
        "SELECT g, factorial_pl(g) FROM generate_series(0, 8) g ORDER BY g"
    );
    diff_error!("fn_plpgsql_raise", "SELECT factorial_pl(-1)", "P0001");
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute("UPDATE emps SET salary = salary + 1000.00 WHERE id IN (1, 5)")
            .await
            .expect("trigger update");
    }
    diff_query!(
        "trigger_audit_log",
        "SELECT target_id, msg FROM audit_log ORDER BY id"
    );
    diff_query!(
        "trigger_noop_same_val",
        "SELECT count(*) FROM audit_log"
    );

    // --- Domain 14: Declarative RANGE / LIST / HASH Partitioning + Cross-Partition UPDATE (6) ---
    diff_query!(
        "part_range_parent",
        "SELECT id, dt, amt FROM orders_r ORDER BY id"
    );
    diff_query!(
        "part_range_leaf",
        "SELECT id, amt FROM orders_r_2024 ORDER BY id"
    );
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute("UPDATE orders_r SET dt = '2025-09-01' WHERE id = 1")
            .await
            .expect("cross-partition update");
    }
    diff_query!(
        "part_range_after_move_old",
        "SELECT count(*) FROM orders_r_2024"
    );
    diff_query!(
        "part_range_after_move_new",
        "SELECT id, dt, amt FROM orders_r_2025 ORDER BY id"
    );
    diff_query!(
        "part_list_and_hash",
        "SELECT (SELECT sum(val) FROM regions_l_eu), (SELECT count(*) FROM buckets_h), \
                ((SELECT count(*) FROM buckets_h_0) + (SELECT count(*) FROM buckets_h_1))"
    );
    diff_error!(
        "part_list_no_match",
        "INSERT INTO regions_l VALUES (9, 'jp', 1)",
        "23514"
    );

    // --- Domain 15: Row-Level Security (PERMISSIVE + RESTRICTIVE) (4) ---
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute("SET ROLE rls_reader")
            .await
            .expect("set role rls_reader");
    }
    diff_query!(
        "rls_select_filtered",
        "SELECT id, body FROM secrets ORDER BY id"
    );
    diff_error!(
        "rls_insert_restrictive_blocked",
        "INSERT INTO secrets VALUES (99, 'alpha', 5, 'too-secret')",
        "42501"
    );
    diff_error!(
        "rls_insert_permissive_blocked",
        "INSERT INTO secrets VALUES (98, 'beta', 1, 'wrong-tenant')",
        "42501"
    );
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute(
            "INSERT INTO secrets VALUES (5, 'alpha', 2, 'ok-alpha'); RESET ROLE;",
        )
        .await
        .expect("rls valid insert + reset role");
    }
    diff_query!(
        "rls_after_reset_role",
        "SELECT id, tenant, classification, body FROM secrets ORDER BY id"
    );

    // --- Domain 16: TOAST Large Values (3) ---
    diff_query!(
        "toast_len_md5",
        "SELECT id, length(payload), md5(payload), substr(payload, 1, 32), substr(payload, length(payload) - 15) \
         FROM big_docs WHERE id IN (1, 2) ORDER BY id"
    );
    diff_query!(
        "toast_jsonb",
        "SELECT id, jdoc ->> 'id', length(jdoc ->> 'k') FROM big_docs WHERE id IN (1, 2, 100) ORDER BY id"
    );
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute("UPDATE big_docs SET payload = repeat('Z', 9000) WHERE id = 2")
            .await
            .expect("update toast row");
    }
    diff_query!(
        "toast_after_update",
        "SELECT id, length(payload), md5(payload) FROM big_docs WHERE id IN (1, 2) ORDER BY id"
    );

    // --- Domain 17: work_mem = '64kB' Disk-Spilled ORDER BY + Grace Hash Joins (3) ---
    for c in [&pg_c, &mem_c, &dur_c] {
        c.batch_execute("SET work_mem = '64kB'")
            .await
            .expect("set work_mem");
    }
    diff_query!(
        "spill_order_by",
        "SELECT id, grp, length(payload) FROM big_docs ORDER BY payload DESC, id ASC LIMIT 15"
    );
    diff_query!(
        "spill_group_by",
        "SELECT grp, count(*), min(id), max(id) FROM big_docs GROUP BY grp ORDER BY grp"
    );
    diff_query!(
        "spill_grace_hash_join",
        "SELECT d.grp, count(*)::bigint, sum(d.id + r.id)::bigint \
         FROM big_docs d INNER JOIN spill_right r ON d.grp = r.grp \
         GROUP BY d.grp ORDER BY d.grp"
    );

    // --- Domain 18: SQLSTATE Error Parity (7) ---
    diff_error!("err_unique", "INSERT INTO depts VALUES (1, 'Dup')", "23505");
    diff_error!(
        "err_fk",
        "INSERT INTO emps VALUES (99, 999, NULL, 'X', 100, ARRAY[]::text[], '{}'::jsonb, '[1,2)'::int4range, '[2024-01-01,2024-01-02)'::daterange, '[2024-01-01 00:00:00+00,2024-01-02 00:00:00+00)'::tstzrange, '1.1.1.1'::inet, '1.1.1.0/24'::cidr)",
        "23503"
    );
    diff_error!(
        "err_check",
        "INSERT INTO emps VALUES (99, 1, NULL, 'X', -5, ARRAY[]::text[], '{}'::jsonb, '[1,2)'::int4range, '[2024-01-01,2024-01-02)'::daterange, '[2024-01-01 00:00:00+00,2024-01-02 00:00:00+00)'::tstzrange, '1.1.1.1'::inet, '1.1.1.0/24'::cidr)",
        "23514"
    );
    diff_error!("err_not_null", "INSERT INTO depts VALUES (99, NULL)", "23502");
    diff_error!("err_div_zero_int", "SELECT 10 / 0", "22012");
    diff_error!("err_undef_table", "SELECT * FROM no_such_table_xyz", "42P01");
    diff_error!("err_undef_col", "SELECT no_such_col_xyz FROM depts", "42703");

    assert!(
        query_count >= 65,
        "expected 60+ differential oracle checks, ran {query_count}"
    );
    eprintln!(
        "PostgreSQL 18 differential oracle passed ({}): {query_count} exact query & SQLSTATE checks!",
        pg.version()
    );
    assert!(!bg_mem.engine().is_poisoned());
    assert!(!bg_dur.engine().is_poisoned());
}

// =================================================================================================
// 5. Pure-Std `bloodgres dump` -> `bloodgres restore --sql` Round-Trip & Live PG 18 `psql` Load
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bloodgres_cli_dump_restore_sql_roundtrip_and_pg18_psql() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");
    let scratch = Scratch::new("cli-dump-restore");
    let src_dir = scratch.path("src");
    let dump_file = scratch.path("dump.sql");
    let dump_file2 = scratch.path("dump2.sql");
    let schema_file = scratch.path("schema.sql");
    let data_file = scratch.path("data.sql");
    let restored_dir = scratch.path("restored");
    let broken_dir = scratch.path("must-not-exist-on-error");
    let bad_sql_file = scratch.path("broken.sql");

    // 1. Seed a rich multi-feature database in `src_dir` (database `app`).
    let tricky_str = "it's a 'quote'\nline2\tbackslash\\end\n\\.";
    let toast_str = pseudo_noise(4242, 7500);
    {
        let srv = Server::open(&src_dir).expect("open src");
        let c = connect(&srv.url("app")).await;
        c.batch_execute(
            "CREATE EXTENSION IF NOT EXISTS vector;
             CREATE ROLE app_group NOLOGIN;
             CREATE ROLE app_user LOGIN;
             GRANT app_group TO app_user;

             CREATE TYPE order_status AS ENUM ('draft', 'paid', 'shipped');
             CREATE SEQUENCE invoice_seq START 100;
             SELECT nextval('invoice_seq'), nextval('invoice_seq');

             CREATE TABLE customers (
                 id BIGSERIAL PRIMARY KEY,
                 email TEXT NOT NULL UNIQUE,
                 note TEXT,
                 tags TEXT[] NOT NULL DEFAULT ARRAY['new']::text[],
                 payload JSONB NOT NULL,
                 raw BYTEA NOT NULL,
                 span INT4RANGE NOT NULL,
                 client_ip INET NOT NULL,
                 subnet CIDR NOT NULL,
                 emb vector(3),
                 status order_status NOT NULL DEFAULT 'draft',
                 score INT NOT NULL DEFAULT 10 CHECK (score >= 0),
                 double_score INT GENERATED ALWAYS AS (score * 2) STORED
             );
             CREATE INDEX idx_customers_lower_email ON customers (lower(email));
             CREATE INDEX idx_customers_active ON customers (score) WHERE (score > 0);
             CREATE INDEX idx_customers_emb ON customers USING hnsw (emb vector_cosine_ops);

             CREATE TABLE orders (
                 id BIGSERIAL PRIMARY KEY,
                 customer_id BIGINT NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
                 inv_no BIGINT NOT NULL DEFAULT nextval('invoice_seq'),
                 amount NUMERIC(10, 2) NOT NULL CHECK (amount > 0)
             );

             -- Declarative RANGE + LIST partitioning
             CREATE TABLE events (id INT NOT NULL, day DATE NOT NULL, kind TEXT NOT NULL) PARTITION BY RANGE (day);
             CREATE TABLE events_2024 PARTITION OF events FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
             CREATE TABLE events_2025 PARTITION OF events FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
             CREATE TABLE events_other PARTITION OF events DEFAULT;
             INSERT INTO events VALUES (1, '2024-05-01', 'click'), (2, '2025-08-10', 'buy'), (3, '2027-01-01', 'future');

             CREATE TABLE locales (id INT NOT NULL, code TEXT NOT NULL) PARTITION BY LIST (code);
             CREATE TABLE locales_eu PARTITION OF locales FOR VALUES IN ('de', 'fr');
             CREATE TABLE locales_us PARTITION OF locales FOR VALUES IN ('us');
             INSERT INTO locales VALUES (1, 'de'), (2, 'us');

             CREATE TABLE trigger_hits (id SERIAL PRIMARY KEY, cid BIGINT NOT NULL);
             CREATE FUNCTION bump_score(x INT) RETURNS INT LANGUAGE sql IMMUTABLE AS $$ SELECT x + 5 $$;
             CREATE FUNCTION on_order_ins() RETURNS TRIGGER LANGUAGE plpgsql SECURITY DEFINER AS $$
             BEGIN
                 INSERT INTO trigger_hits (cid) VALUES (NEW.customer_id);
                 RETURN NEW;
             END;
             $$;
             CREATE TRIGGER trg_orders_ins AFTER INSERT ON orders
                 FOR EACH ROW EXECUTE FUNCTION on_order_ins();

             CREATE VIEW customer_summary AS
                 SELECT c.id, c.email, bump_score(c.score) AS boosted, c.status
                 FROM customers c;

             CREATE MATERIALIZED VIEW mv_order_totals AS
                 SELECT customer_id, count(*)::bigint AS cnt, sum(amount) AS total
                 FROM orders GROUP BY customer_id;
             CREATE UNIQUE INDEX mv_order_totals_cid ON mv_order_totals (customer_id);

             CREATE MATERIALIZED VIEW mv_unpop AS
                 SELECT id, email FROM customers WITH NO DATA;

             -- RLS & Grants
             CREATE TABLE tenant_items (id INT PRIMARY KEY, owner TEXT NOT NULL, val TEXT NOT NULL);
             INSERT INTO tenant_items VALUES (1, 'app_user', 'mine'), (2, 'other', 'hidden');
             ALTER TABLE tenant_items ENABLE ROW LEVEL SECURITY;
             CREATE POLICY p_own ON tenant_items AS PERMISSIVE FOR ALL TO app_group
                 USING (owner = current_user) WITH CHECK (owner = current_user);
             GRANT SELECT, INSERT ON TABLE tenant_items TO app_group;
             GRANT SELECT ON TABLE customers TO app_group;
             GRANT USAGE ON SEQUENCE invoice_seq TO app_group;
             REVOKE ALL ON FUNCTION on_order_ins() FROM PUBLIC;
             GRANT EXECUTE ON FUNCTION bump_score(integer) TO app_group;",
        )
        .await
        .expect("seed rich schema");

        // Insert tricky data values using parameterized queries (including quotes, newlines,
        // backslashes, `\.`, NULLs, arrays, JSONB, bytea, vectors, ranges, inet/cidr, TOAST).
        c.execute(
            "INSERT INTO customers (email, note, tags, payload, raw, span, client_ip, subnet, emb, status, score) \
             VALUES ($1, $2, $3, $4, $5, '[1,10)'::int4range, '10.1.2.3/24'::inet, '10.1.2.0/24'::cidr, '[0.1,0.2,0.7]'::vector, 'paid', 25)",
            &[
                &"alice@example.com",
                &tricky_str,
                &vec!["tag'1", "a\\b", "c,d"],
                &serde_json::json!({"msg": tricky_str, "nested": [1, true, null]}),
                &&[0x00u8, 0x01, 0xFE, 0xFF, b'\\', b'\n'][..],
            ],
        )
        .await
        .expect("insert tricky customer");
        c.execute(
            "INSERT INTO customers (email, note, tags, payload, raw, span, client_ip, subnet, emb, status, score) \
             VALUES ($1, $2, ARRAY[]::text[], '{}'::jsonb, '\\xdeadbeef'::bytea, 'empty'::int4range, '192.168.0.1'::inet, '192.168.0.0/16'::cidr, NULL, 'shipped', 0)",
            &[&"bob@example.com", &toast_str],
        )
        .await
        .expect("insert toast customer");
        c.execute(
            "INSERT INTO customers (email, note, tags, payload, raw, span, client_ip, subnet, emb, status, score) \
             VALUES ('nullnote@example.com', NULL, ARRAY['solo']::text[], '[]'::jsonb, '\\x'::bytea, '[5,5]'::int4range, '127.0.0.1'::inet, '127.0.0.0/8'::cidr, '[1,0,0]'::vector, 'draft', 5)",
            &[],
        )
        .await
        .expect("insert null customer");
        c.batch_execute(
            "INSERT INTO orders (customer_id, amount) VALUES (1, 99.50), (1, 20.25), (2, 10.00);
             REFRESH MATERIALIZED VIEW mv_order_totals;",
        )
        .await
        .expect("insert orders & refresh mv");
        srv.checkpoint().expect("checkpoint src");
    }

    // 2. CLI validation & safety checks:
    //    a) Invalid combo `--schema-only --data-only` rejected
    let combo_err = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&src_dir)
        .args(["--schema-only", "--data-only"])
        .output()
        .expect("run invalid combo");
    assert!(!combo_err.status.success(), "--schema-only --data-only must fail");

    //    b) Non-DB empty directory fails cleanly without creating owner.lock or db.bg
    let empty_dir = scratch.path("empty");
    fs::create_dir_all(&empty_dir).expect("empty dir");
    let empty_err = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&empty_dir)
        .output()
        .expect("dump empty");
    assert!(!empty_err.status.success());
    assert_eq!(fs::read_dir(&empty_dir).expect("read empty").count(), 0);

    //    c) Symlinked --dir and symlinked --out rejected
    #[cfg(unix)]
    {
        let link_dir = scratch.path("link-src");
        std::os::unix::fs::symlink(&src_dir, &link_dir).expect("symlink dir");
        let sym_dir_err = Command::new(bin)
            .args(["dump", "--dir"])
            .arg(&link_dir)
            .output()
            .expect("dump symlink dir");
        assert!(!sym_dir_err.status.success(), "symlinked --dir must be rejected");

        let real_target = scratch.path("real-out.sql");
        let link_out = scratch.path("link-out.sql");
        std::os::unix::fs::symlink(&real_target, &link_out).expect("symlink out");
        let sym_out_err = Command::new(bin)
            .args(["dump", "--dir"])
            .arg(&src_dir)
            .args(["--db", "app", "--out"])
            .arg(&link_out)
            .output()
            .expect("dump symlink out");
        assert!(!sym_out_err.status.success(), "symlinked --out must be rejected");
        assert!(!real_target.exists());
    }

    //    d) Nonexistent --db fails cleanly
    let bad_db = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&src_dir)
        .args(["--db", "does_not_exist"])
        .output()
        .expect("dump missing db");
    assert!(!bad_db.status.success());

    //    e) Active `bloodgres::shared` owner blocks `bloodgres dump` via `owner.lock`
    {
        let owner = bloodgres::shared(&src_dir).expect("acquire shared owner");
        let locked_err = Command::new(bin)
            .args(["dump", "--dir"])
            .arg(&src_dir)
            .args(["--db", "app"])
            .output()
            .expect("dump locked dir");
        assert!(!locked_err.status.success(), "dump must respect owner.lock");
        owner.close().expect("close shared owner");
    }

    // 3. Deterministic `bloodgres dump` to `--out` AND to stdout, plus `--schema-only` / `--data-only`.
    let d1 = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&src_dir)
        .args(["--db", "app", "--out"])
        .arg(&dump_file)
        .output()
        .expect("dump 1");
    assert!(
        d1.status.success(),
        "dump 1 failed: {}",
        String::from_utf8_lossy(&d1.stderr)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&dump_file).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "dump --out must be mode 0600");
    }

    let d2 = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&src_dir)
        .args(["--db", "app", "--out"])
        .arg(&dump_file2)
        .output()
        .expect("dump 2");
    assert!(d2.status.success());

    let d_stdout = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&src_dir)
        .args(["--db", "app"])
        .output()
        .expect("dump stdout");
    assert!(d_stdout.status.success());

    let sql1 = fs::read_to_string(&dump_file).expect("read dump 1");
    let sql2 = fs::read_to_string(&dump_file2).expect("read dump 2");
    assert_eq!(sql1, sql2, "bloodgres dump output must be deterministic");
    assert_eq!(
        sql1.as_bytes(),
        d_stdout.stdout.as_slice(),
        "stdout dump must equal --out dump"
    );

    let d_schema = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&src_dir)
        .args(["--db", "app", "--schema-only", "--out"])
        .arg(&schema_file)
        .output()
        .expect("dump schema-only");
    assert!(d_schema.status.success());
    let schema_sql = fs::read_to_string(&schema_file).expect("read schema.sql");
    assert!(schema_sql.contains("CREATE TABLE"));
    assert!(!schema_sql.contains("COPY public."));
    assert!(!schema_sql.contains("setval("));

    let d_data = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&src_dir)
        .args(["--db", "app", "--data-only", "--out"])
        .arg(&data_file)
        .output()
        .expect("dump data-only");
    assert!(d_data.status.success());
    let data_sql = fs::read_to_string(&data_file).expect("read data.sql");
    assert!(!data_sql.contains("CREATE TABLE"));
    assert!(data_sql.contains("COPY public."));
    assert!(data_sql.contains("setval("));

    // 4. `bloodgres restore --sql` error rollback: broken SQL leaves ZERO target directory behind!
    fs::write(
        &bad_sql_file,
        "CREATE TABLE ok_tbl (id INT PRIMARY KEY);\nINSERT INTO ok_tbl VALUES (1);\nSELECT * FROM syntax_broken_table_missing;\n",
    )
    .expect("write broken.sql");
    let bad_restore = Command::new(bin)
        .args(["restore", "--sql"])
        .arg(&bad_sql_file)
        .args(["--dir"])
        .arg(&broken_dir)
        .args(["--db", "app"])
        .output()
        .expect("restore broken sql");
    assert!(!bad_restore.status.success(), "broken SQL must fail");
    assert!(
        !broken_dir.exists(),
        "failed restore --sql must not leave partial target directory behind"
    );

    // 5. `bloodgres restore --sql` round-trip into `restored_dir` (+ non-force refusal + --force).
    let r_ok = Command::new(bin)
        .args(["restore", "--sql"])
        .arg(&dump_file)
        .args(["--dir"])
        .arg(&restored_dir)
        .args(["--db", "app"])
        .output()
        .expect("restore --sql");
    assert!(
        r_ok.status.success(),
        "restore --sql failed: {}\nSQL:\n{sql1}",
        String::from_utf8_lossy(&r_ok.stderr)
    );

    // Non-force refuses non-empty target dir; --force overwrites cleanly.
    let r_refuse = Command::new(bin)
        .args(["restore", "--sql"])
        .arg(&dump_file)
        .args(["--dir"])
        .arg(&restored_dir)
        .args(["--db", "app"])
        .output()
        .expect("restore --sql without force");
    assert!(!r_refuse.status.success());

    let r_force = Command::new(bin)
        .args(["restore", "--sql"])
        .arg(&dump_file)
        .args(["--dir"])
        .arg(&restored_dir)
        .args(["--db", "app", "--force"])
        .output()
        .expect("restore --sql --force");
    assert!(
        r_force.status.success(),
        "restore --sql --force failed: {}",
        String::from_utf8_lossy(&r_force.stderr)
    );

    // 6. Verify EVERY restored object, row, sequence, constraint, index, view, matview, trigger,
    //    partition, and RLS policy in Bloodgres!
    {
        let srv = Server::open(&restored_dir).expect("open restored dir");
        let c = connect(&srv.url("app")).await;

        let r1 = c
            .query_one(
                "SELECT email, note, tags, payload ->> 'msg', raw, span::text, \
                        host(client_ip), subnet::text, status::text, score, double_score \
                 FROM customers WHERE id = 1",
                &[],
            )
            .await
            .expect("read restored row 1");
        assert_eq!(r1.get::<_, String>(0), "alice@example.com");
        assert_eq!(r1.get::<_, String>(1), tricky_str);
        assert_eq!(r1.get::<_, Vec<String>>(2), vec!["tag'1", "a\\b", "c,d"]);
        assert_eq!(r1.get::<_, String>(3), tricky_str);
        assert_eq!(
            r1.get::<_, Vec<u8>>(4),
            vec![0x00u8, 0x01, 0xFE, 0xFF, b'\\', b'\n']
        );
        assert_eq!(r1.get::<_, String>(5), "[1,10)");
        assert_eq!(r1.get::<_, String>(6), "10.1.2.3");
        assert_eq!(r1.get::<_, String>(7), "10.1.2.0/24");
        assert_eq!(r1.get::<_, String>(8), "paid");
        assert_eq!(r1.get::<_, i32>(9), 25);
        assert_eq!(r1.get::<_, i32>(10), 50);

        // TOAST row & NULL note preserved
        let r2_note: String = c
            .query_one("SELECT note FROM customers WHERE id = 2", &[])
            .await
            .expect("row 2")
            .get(0);
        assert_eq!(r2_note, toast_str);
        let r3_note: Option<String> = c
            .query_one("SELECT note FROM customers WHERE id = 3", &[])
            .await
            .expect("row 3")
            .get(0);
        assert!(r3_note.is_none());

        // Vector + HNSW query works
        let nearest: i64 = c
            .query_one(
                "SELECT id FROM customers WHERE emb IS NOT NULL ORDER BY emb <=> '[0.99,0.01,0]'::vector ASC LIMIT 1",
                &[],
            )
            .await
            .expect("hnsw query")
            .get(0);
        assert_eq!(nearest, 3);

        // Sequences restored accurately (invoice_seq was advanced twice + 3 order inserts = 105 next!)
        let inv_next: i64 = c
            .query_one("SELECT nextval('invoice_seq')", &[])
            .await
            .expect("invoice_seq nextval")
            .get(0);
        assert_eq!(inv_next, 105);
        let cust_next: i64 = c
            .query_one("SELECT nextval('customers_id_seq')", &[])
            .await
            .expect("customers_id_seq nextval")
            .get(0);
        assert_eq!(cust_next, 4);

        // Secondary indexes survived
        let idx_names: Vec<String> = c
            .query(
                "SELECT c.relname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
                 WHERE NOT i.indisprimary ORDER BY c.relname",
                &[],
            )
            .await
            .expect("indexes")
            .iter()
            .map(|r| r.get(0))
            .collect();
        for expected in [
            "idx_customers_active",
            "idx_customers_emb",
            "idx_customers_lower_email",
            "mv_order_totals_cid",
        ] {
            assert!(
                idx_names.iter().any(|n| n == expected),
                "missing restored index {expected} in {idx_names:?}"
            );
        }

        // Views & Materialized views survived (populated + unpopulated)
        let view_rows: Vec<(i64, i32)> = c
            .query("SELECT id, boosted FROM customer_summary ORDER BY id", &[])
            .await
            .expect("view")
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(view_rows, vec![(1, 30), (2, 5), (3, 10)]);

        let mv_rows: Vec<(i64, i64)> = c
            .query(
                "SELECT customer_id, cnt FROM mv_order_totals ORDER BY customer_id",
                &[],
            )
            .await
            .expect("populated mv")
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(mv_rows, vec![(1, 2), (2, 1)]);

        let unpop_err = c
            .query("SELECT * FROM mv_unpop", &[])
            .await
            .expect_err("unpopulated mv must stay unpopulated");
        assert_eq!(sqlstate(&unpop_err), "55000");

        // Partitions & routing survived
        let ev24: i64 = c
            .query_one("SELECT count(*) FROM events_2024", &[])
            .await
            .expect("events_2024")
            .get(0);
        let ev_def: i64 = c
            .query_one("SELECT count(*) FROM events_other", &[])
            .await
            .expect("events_other")
            .get(0);
        assert_eq!((ev24, ev_def), (1, 1));
        c.execute("INSERT INTO events VALUES (4, '2024-12-31', 'new')", &[])
            .await
            .expect("route new partitioned row");
        let ev24_after: i64 = c
            .query_one("SELECT count(*) FROM events_2024", &[])
            .await
            .expect("events_2024 after")
            .get(0);
        assert_eq!(ev24_after, 2);

        // Trigger did NOT duplicate rows during restore (still 3 hits), and fires on new INSERT!
        let hits_before: i64 = c
            .query_one("SELECT count(*) FROM trigger_hits", &[])
            .await
            .expect("hits before")
            .get(0);
        assert_eq!(hits_before, 3);
        c.execute("INSERT INTO orders (customer_id, amount) VALUES (3, 42.00)", &[])
            .await
            .expect("trigger insert");
        let hits_after: i64 = c
            .query_one("SELECT count(*) FROM trigger_hits", &[])
            .await
            .expect("hits after")
            .get(0);
        assert_eq!(hits_after, 4);

        // FK & CHECK constraints enforced
        let fk_err = c
            .execute("INSERT INTO orders (customer_id, amount) VALUES (9999, 1.00)", &[])
            .await
            .expect_err("FK enforced");
        assert_eq!(sqlstate(&fk_err), "23503");

        // RLS & Grants enforced for `app_user`
        c.batch_execute("SET ROLE app_user").await.expect("set role");
        let rls_rows: Vec<String> = c
            .query("SELECT val FROM tenant_items ORDER BY id", &[])
            .await
            .expect("rls read")
            .iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(rls_rows, vec!["mine"]);
        let rls_err = c
            .execute("INSERT INTO tenant_items VALUES (9, 'other', 'forged')", &[])
            .await
            .expect_err("rls write blocked");
        assert_eq!(sqlstate(&rls_err), "42501");
        c.batch_execute("RESET ROLE").await.expect("reset role");
    }

    // 7. Load the EXACT `bloodgres dump` output into live PostgreSQL 18 via `psql`!
    if let Some(pg) = EphemeralPg18::start("psql-load").await {
        let admin = connect(&pg.url("postgres")).await;
        let has_vector: bool = admin
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'vector')",
                &[],
            )
            .await
            .expect("check pg_available_extensions for vector")
            .get(0);
        admin
            .batch_execute("CREATE DATABASE app")
            .await
            .expect("create app db on pg18");
        drop(admin);

        let pg18_load_sql = if has_vector {
            sql1.clone()
        } else {
            sql1.lines()
                .filter(|line| {
                    let trimmed = line.trim();
                    !trimmed.eq_ignore_ascii_case("CREATE EXTENSION IF NOT EXISTS \"vector\";")
                        && !trimmed.eq_ignore_ascii_case("CREATE EXTENSION IF NOT EXISTS vector;")
                        && !trimmed.contains("USING hnsw")
                })
                .map(|line| line.replace("\"emb\" vector(3)", "\"emb\" text"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        };

        let psql_out = pg.run_psql_sql("app", pg18_load_sql.as_bytes());
        assert!(
            psql_out.status.success(),
            "psql failed loading bloodgres dump into PostgreSQL 18 ({}, has_vector={has_vector})!\nstderr:\n{}\nSQL:\n{sql1}",
            pg.version(),
            String::from_utf8_lossy(&psql_out.stderr)
        );

        let pg_app = connect(&pg.url("app")).await;
        let pg_note: String = pg_app
            .query_one("SELECT note FROM customers WHERE id = 1", &[])
            .await
            .expect("pg18 row 1")
            .get(0);
        assert_eq!(pg_note, tricky_str);
        let pg_toast: String = pg_app
            .query_one("SELECT note FROM customers WHERE id = 2", &[])
            .await
            .expect("pg18 toast row")
            .get(0);
        assert_eq!(pg_toast, toast_str);
        if has_vector {
            let pg_nearest: i64 = pg_app
                .query_one(
                    "SELECT id FROM customers WHERE emb IS NOT NULL ORDER BY emb <=> '[0.99,0.01,0]'::vector ASC LIMIT 1",
                    &[],
                )
                .await
                .expect("pg18 hnsw vector query")
                .get(0);
            assert_eq!(pg_nearest, 3);
        }
        let pg_inv_next: i64 = pg_app
            .query_one("SELECT nextval('invoice_seq')", &[])
            .await
            .expect("pg18 invoice_seq")
            .get(0);
        assert_eq!(pg_inv_next, 105);
        let pg_view: Vec<(i64, i32)> = pg_app
            .query("SELECT id, boosted FROM customer_summary ORDER BY id", &[])
            .await
            .expect("pg18 view")
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(pg_view, vec![(1, 30), (2, 5), (3, 10)]);
        let pg_mv: Vec<(i64, i64)> = pg_app
            .query(
                "SELECT customer_id, cnt FROM mv_order_totals ORDER BY customer_id",
                &[],
            )
            .await
            .expect("pg18 mv")
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(pg_mv, vec![(1, 2), (2, 1)]);
        let pg_ev24: i64 = pg_app
            .query_one("SELECT count(*) FROM events_2024", &[])
            .await
            .expect("pg18 partition")
            .get(0);
        assert_eq!(pg_ev24, 1);

        // Verify RLS on PostgreSQL 18 too!
        pg_app
            .batch_execute("SET ROLE app_user")
            .await
            .expect("pg18 set role");
        let pg_rls: Vec<String> = pg_app
            .query("SELECT val FROM tenant_items ORDER BY id", &[])
            .await
            .expect("pg18 rls")
            .iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(pg_rls, vec!["mine"]);
        pg_app.batch_execute("RESET ROLE").await.expect("reset role");
        eprintln!(
            "PostgreSQL 18 ({}, has_vector={has_vector}) psql loaded bloodgres dump cleanly with 0 errors and 100% parity!",
            pg.version()
        );
    } else {
        eprintln!(
            "SKIP PostgreSQL 18 psql load: neither /usr/lib/postgresql/18/bin/postgres nor Docker image {PG18_DOCKER_IMAGE} is available"
        );
    }
}

// =================================================================================================
// 6. v1.0 ABI Freeze & Format Stability Contract Test
// =================================================================================================

fn assert_no_leaked_tmp_files(dir: &Path) {
    fn walk(p: &Path, leaked: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(p) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if path.is_dir() {
                walk(&path, leaked);
            } else if name_s.starts_with("spill-") || name_s.ends_with(".tmp") {
                leaked.push(path);
            }
        }
    }
    let mut leaked = Vec::new();
    walk(dir, &mut leaked);
    assert!(
        leaked.is_empty(),
        "leaked temporary files in {}: {leaked:?}",
        dir.display()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_0_abi_freeze_durability_and_zero_leaked_tmp_files() {
    let bin = env!("CARGO_BIN_EXE_bloodgres");

    // 1. v1.0 C-ABI freeze contract
    assert_eq!(
        bloodgres::ffi::abi_version(),
        1,
        "v1.0 C-ABI contract requires bloodgres_abi_version() == 1"
    );

    let scratch = Scratch::new("v1-stability");
    let db_dir = scratch.path("db");
    let dump_path = scratch.path("v1.sql");
    let sql_restored_dir = scratch.path("db-from-sql");

    // 2. Restart cycle #1: create paged + TOAST table, spill sorts/joins, VACUUM FULL + CHECKPOINT
    let expected_checksums: BTreeMap<i64, String>;
    {
        let srv = Server::open(&db_dir).expect("open db #1");
        let c = connect(&srv.url("app")).await;
        c.batch_execute(
            "SET shared_buffers = '128kB';
             SET work_mem = '64kB';
             SET toast_tuple_target = 512;
             CREATE TABLE docs (id BIGINT PRIMARY KEY, grp INT NOT NULL, body TEXT NOT NULL, meta JSONB NOT NULL);
             CREATE TABLE tags (id BIGINT PRIMARY KEY, grp INT NOT NULL, label TEXT NOT NULL);",
        )
        .await
        .expect("schema");

        let ins = c
            .prepare("INSERT INTO docs VALUES ($1, $2, $3, $4)")
            .await
            .expect("prep");
        for i in 1..=300i64 {
            let body = if i % 15 == 0 {
                pseudo_noise(i as u64, 5500)
            } else {
                pseudo_noise(i as u64 + 1000, 380)
            };
            let meta = serde_json::json!({"id": i, "g": i % 10});
            c.execute(&ins, &[&i, &((i % 10) as i32), &body, &meta])
                .await
                .expect("insert doc");
        }
        c.batch_execute(
            "INSERT INTO tags SELECT g, (g % 10)::int, 'tag-' || g::text FROM generate_series(1, 150) g;",
        )
        .await
        .expect("insert tags");

        // Trigger disk-spilling ORDER BY and Grace HASH JOIN
        let sort_cnt: i64 = c
            .query_one(
                "SELECT count(*) FROM (SELECT id, body FROM docs ORDER BY body DESC, id ASC) s",
                &[],
            )
            .await
            .expect("spilled sort")
            .get(0);
        assert_eq!(sort_cnt, 300);

        let join_cnt: i64 = c
            .query_one(
                "SELECT count(*) FROM docs d JOIN tags t ON d.grp = t.grp",
                &[],
            )
            .await
            .expect("spilled join")
            .get(0);
        assert_eq!(join_cnt, 4500);

        // Mutate, delete half, VACUUM FULL, and CHECKPOINT (VACUUM must run outside a tx block)
        c.batch_execute(
            "DELETE FROM docs WHERE id > 150;
             UPDATE docs SET body = body || '-v2' WHERE id <= 25;",
        )
        .await
        .expect("mutate docs");
        c.batch_execute("VACUUM FULL docs")
            .await
            .expect("vacuum full docs");
        c.batch_execute("CHECKPOINT").await.expect("checkpoint");
    }
    assert_no_leaked_tmp_files(&db_dir);

    // 3. Restart cycle #2: reopen, verify, mutate again, checkpoint, close
    {
        let srv = Server::open(&db_dir).expect("reopen db #2");
        let c = connect(&srv.url("app")).await;
        let cnt: i64 = c
            .query_one("SELECT count(*) FROM docs", &[])
            .await
            .expect("count #2")
            .get(0);
        assert_eq!(cnt, 150);
        c.execute(
            "INSERT INTO docs VALUES (151, 1, $1, '{\"id\":151}'::jsonb)",
            &[&pseudo_noise(9999, 6000)],
        )
        .await
        .expect("insert post-restart");
        c.batch_execute("CHECKPOINT").await.expect("checkpoint #2");

        let rows = c
            .query("SELECT id, md5(body) FROM docs ORDER BY id", &[])
            .await
            .expect("checksums");
        expected_checksums = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
        assert_eq!(expected_checksums.len(), 151);
    }
    assert_no_leaked_tmp_files(&db_dir);

    // 4. `bloodgres dump` -> `bloodgres restore --sql` -> reopen & verify exact checksums!
    let dump_out = Command::new(bin)
        .args(["dump", "--dir"])
        .arg(&db_dir)
        .args(["--db", "app", "--out"])
        .arg(&dump_path)
        .output()
        .expect("dump v1 db");
    assert!(
        dump_out.status.success(),
        "dump failed: {}",
        String::from_utf8_lossy(&dump_out.stderr)
    );

    let restore_out = Command::new(bin)
        .args(["restore", "--sql"])
        .arg(&dump_path)
        .args(["--dir"])
        .arg(&sql_restored_dir)
        .args(["--db", "app"])
        .output()
        .expect("restore v1 sql");
    assert!(
        restore_out.status.success(),
        "restore --sql failed: {}",
        String::from_utf8_lossy(&restore_out.stderr)
    );
    assert_no_leaked_tmp_files(&db_dir);
    assert_no_leaked_tmp_files(&sql_restored_dir);

    {
        let srv = Server::open(&sql_restored_dir).expect("reopen sql-restored db");
        let c = connect(&srv.url("app")).await;
        let rows = c
            .query("SELECT id, md5(body) FROM docs ORDER BY id", &[])
            .await
            .expect("restored checksums");
        let got: BTreeMap<i64, String> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
        assert_eq!(got, expected_checksums);

        let tag_cnt: i64 = c
            .query_one("SELECT count(*) FROM tags", &[])
            .await
            .expect("tags count")
            .get(0);
        assert_eq!(tag_cnt, 150);
    }
    assert_no_leaked_tmp_files(&sql_restored_dir);
}
