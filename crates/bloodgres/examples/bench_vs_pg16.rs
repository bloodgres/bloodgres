//! Live head-to-head: Bloodgres (`:memory:` and durable) vs. PostgreSQL + `pgvector`.
//!
//! ```bash
//! cargo run --release --example bench_vs_pg16
//! ```
//!
//! Needs `initdb`, `pg_ctl`, `postgres` and the `pgvector` extension installed, and Linux (memory
//! is read from `/proc`). It starts a private cluster in `/tmp/bg-pg-bench-<pid>` with `fsync=on`,
//! reachable only through `/tmp/bg-pg-sock-<pid>`, and removes both on exit, panic, Ctrl-C or
//! `SIGTERM`. Every engine gets the same SQL, the same data and the same `tokio-postgres` client
//! over a Unix domain socket.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("bench_vs_pg16 reads /proc and runs on Linux only");
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    bench::main()
}

#[cfg(target_os = "linux")]
mod bench {
    use std::collections::HashSet;
    use std::fmt::Write as _;
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitCode, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use bloodgres::Server;
    use bytes::BufMut;
    use tokio_postgres::types::{Format, IsNull, ToSql, Type};
    use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Result<T> = std::result::Result<T, Error>;

    const PG_PORT: u16 = 5432;
    const BOOT_SAMPLES_PG: usize = 3;
    const BOOT_SAMPLES_BG: usize = 9;
    const BRANCH_SAMPLES: usize = 7;
    const SESSIONS: usize = 50;
    const ITEMS: i64 = 2000;
    const LOOKUP_WARMUP: usize = 200;
    const LOOKUPS: usize = 2000;
    const ACCOUNTS: i64 = 1000;
    const UPDATES: i64 = 1000;
    const BIO_BYTES: usize = 200;
    const JOBS: i64 = 500;
    const WORKERS: usize = 8;
    const QUEUE_ROUNDS: usize = 3;
    const DIM: usize = 64;
    const VECTORS: usize = 2000;
    const VECTOR_WARMUP: usize = 5;
    const VECTOR_QUERIES: usize = 50;
    const TOP_K: usize = 10;
    /// The beam Bloodgres searches with for `LIMIT 10` (`KNN_MIN_BEAM` in `query.blood`).
    const MATCHED_EF_SEARCH: u32 = 128;

    const DEQUEUE_SQL: &str = "UPDATE jobs SET status='running' WHERE id = (SELECT id FROM jobs \
         WHERE status='pending' ORDER BY id ASC FOR UPDATE SKIP LOCKED LIMIT 1) RETURNING id";
    const KNN_SQL: &str = "SELECT id FROM docs ORDER BY embedding <=> $1::vector ASC LIMIT 10";

    pub fn main() -> ExitCode {
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).map(String::as_str) == Some("--host") {
            return match host(args.get(2).map_or(":memory:", String::as_str)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("host: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(WORKERS)
            .enable_all()
            .build()
            .expect("tokio runtime");
        // Dropping `run` on a signal drops its guards, which stop the cluster.
        let outcome = runtime.block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            tokio::select! {
                result = run() => result,
                _ = interrupt.recv() => Err(Error::from("interrupted")),
                _ = terminate.recv() => Err(Error::from("terminated")),
            }
        });
        match outcome {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("bench failed: {e}");
                ExitCode::FAILURE
            }
        }
    }

    /// Helper process: nothing but a Bloodgres server, so that its `VmRSS` is the database's alone.
    /// Prints the connection URL and serves until stdin closes.
    fn host(path: &str) -> Result<()> {
        let server = if path == ":memory:" {
            Server::in_memory()?
        } else {
            Server::open(path)?
        };
        let mut stdout = std::io::stdout();
        writeln!(stdout, "{}", server.url("app"))?;
        stdout.flush()?;
        std::io::stdin().read_to_end(&mut Vec::new())?;
        Ok(())
    }

    // ---------------------------------------------------------------------------------------------
    // Engines
    // ---------------------------------------------------------------------------------------------

    /// A directory this process created, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        /// Fails rather than adopting (and later deleting) a directory that already exists.
        fn create(path: PathBuf) -> Result<Self> {
            fs::create_dir(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
            Ok(Self(path))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct HostProcess {
        child: Child,
        url: String,
    }

    impl HostProcess {
        fn spawn(path: &str) -> Result<Self> {
            let child = Command::new(std::env::current_exe()?)
                .args(["--host", path])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            let mut host = Self {
                child,
                url: String::new(),
            };
            let stdout = host.child.stdout.take().ok_or("host has no stdout")?;
            BufReader::new(stdout).read_line(&mut host.url)?;
            host.url.truncate(host.url.trim_end().len());
            if host.url.is_empty() {
                return Err("host process printed no URL".into());
            }
            Ok(host)
        }
    }

    impl Drop for HostProcess {
        fn drop(&mut self) {
            // EOF lets the server close its engine and remove its socket directory.
            drop(self.child.stdin.take());
            let _ = self.child.wait();
        }
    }

    struct PgBin {
        initdb: PathBuf,
        pg_ctl: PathBuf,
    }

    impl PgBin {
        fn locate() -> Result<Self> {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let dirs = ["16", "17", "15"]
                .iter()
                .map(|v| PathBuf::from(format!("/usr/lib/postgresql/{v}/bin")))
                .chain(std::env::split_paths(&path));
            for dir in dirs {
                if ["initdb", "pg_ctl", "postgres"]
                    .iter()
                    .all(|b| dir.join(b).is_file())
                {
                    return Ok(Self {
                        initdb: dir.join("initdb"),
                        pg_ctl: dir.join("pg_ctl"),
                    });
                }
            }
            Err("initdb, pg_ctl and postgres not found".into())
        }
    }

    /// A private PostgreSQL cluster. Dropping it stops the postmaster and deletes its directories.
    struct PgCluster<'a> {
        bin: &'a PgBin,
        // `Drop` stops the server before these fields are dropped.
        data: Scratch,
        sock: Scratch,
    }

    impl<'a> PgCluster<'a> {
        fn init(bin: &'a PgBin) -> Result<Self> {
            let pid = std::process::id();
            let data = Scratch::create(PathBuf::from(format!("/tmp/bg-pg-bench-{pid}")))?;
            let sock = Scratch::create(PathBuf::from(format!("/tmp/bg-pg-sock-{pid}")))?;
            let cluster = Self { bin, data, sock };
            run_quiet(
                Command::new(&bin.initdb)
                    .args([
                        "-U",
                        "postgres",
                        "-A",
                        "trust",
                        "-E",
                        "UTF8",
                        "--locale=C",
                        "-D",
                    ])
                    .arg(&cluster.data.0),
                "initdb",
            )?;
            let conf = cluster.data.0.join("postgresql.conf");
            let mut file = fs::OpenOptions::new().append(true).open(conf)?;
            write!(
                file,
                "\nshared_buffers = 128MB\nfsync = on\nsynchronous_commit = on\n\
                 max_connections = 100\nlisten_addresses = ''\nport = {PG_PORT}\n\
                 unix_socket_directories = '{}'\n",
                cluster.sock.0.display()
            )?;
            Ok(cluster)
        }

        /// `start` or `restart`, without `pg_ctl`'s own readiness poll (its interval is coarse).
        fn launch(&self, action: &str) -> Result<()> {
            run_quiet(
                Command::new(&self.bin.pg_ctl)
                    .arg("-D")
                    .arg(&self.data.0)
                    .arg("-l")
                    .arg(self.data.0.join("bench.log"))
                    .args(["-W", "-m", "fast", action]),
                action,
            )
        }

        fn url(&self, database: &str) -> String {
            format!(
                "postgres://postgres@localhost:{PG_PORT}/{database}?host={}&sslmode=disable",
                self.sock.0.display()
            )
        }

        fn postmaster_pid(&self) -> Result<u32> {
            let text = fs::read_to_string(self.data.0.join("postmaster.pid"))?;
            Ok(text
                .lines()
                .next()
                .ok_or("empty postmaster.pid")?
                .trim()
                .parse()?)
        }

        /// The postmaster and every process it forked.
        fn pids(&self) -> Result<Vec<u32>> {
            let postmaster = self.postmaster_pid()?;
            let mut pids = vec![postmaster];
            for entry in fs::read_dir("/proc")? {
                let name = entry?.file_name();
                let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
                    continue;
                };
                if proc_kb(pid, "status", "PPid:") == Some(u64::from(postmaster)) {
                    pids.push(pid);
                }
            }
            Ok(pids)
        }
    }

    impl Drop for PgCluster<'_> {
        fn drop(&mut self) {
            if self.data.0.join("postmaster.pid").exists() {
                let stopped = run_quiet(
                    Command::new(&self.bin.pg_ctl)
                        .arg("-D")
                        .arg(&self.data.0)
                        .args(["-m", "immediate", "-w", "stop"]),
                    "stop",
                );
                if let Err(e) = stopped {
                    eprintln!("could not stop the benchmark cluster: {e}");
                }
            }
        }
    }

    /// Run a PostgreSQL tool with no pipes: a started postmaster would inherit and hold them open.
    fn run_quiet(command: &mut Command, what: &str) -> Result<()> {
        let status = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .status()?;
        if !status.success() {
            return Err(format!("{what} failed: {status}").into());
        }
        Ok(())
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Memory,
        Durable,
    }

    /// A Bloodgres server of its own. Field order matters: the server closes before its files go.
    struct Bg {
        server: Server,
        dir: Option<PathBuf>,
        _scratch: Option<Scratch>,
    }

    impl Bg {
        fn new(mode: Mode, name: &str) -> Result<Self> {
            if mode == Mode::Memory {
                return Ok(Self {
                    server: Server::in_memory()?,
                    dir: None,
                    _scratch: None,
                });
            }
            let scratch = Scratch::create(bg_scratch_path(name))?;
            let dir = scratch.0.join("db");
            Ok(Self {
                server: Server::open(&dir)?,
                dir: Some(dir),
                _scratch: Some(scratch),
            })
        }
    }

    fn bg_scratch_path(name: &str) -> PathBuf {
        PathBuf::from(format!("/tmp/bg-bench-{}-{name}", std::process::id()))
    }

    enum Db {
        Bg(Box<Bg>),
        /// A fresh database in the shared cluster.
        Pg(String),
    }

    impl Db {
        fn url(&self) -> String {
            match self {
                Db::Bg(bg) => bg.server.url("app"),
                Db::Pg(url) => url.clone(),
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Target<'a> {
        Bloodgres(Mode),
        Postgres(&'a PgCluster<'a>),
    }

    impl Target<'_> {
        async fn database(self, name: &str) -> Result<Db> {
            match self {
                Target::Bloodgres(mode) => Ok(Db::Bg(Box::new(Bg::new(mode, name)?))),
                Target::Postgres(pg) => {
                    let admin = connect(&pg.url("postgres")).await?;
                    admin
                        .batch_execute(&format!("CREATE DATABASE {name}"))
                        .await?;
                    Ok(Db::Pg(pg.url(name)))
                }
            }
        }
    }

    async fn connect(url: &str) -> Result<Client> {
        let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(client)
    }

    /// The first column of the first row, through the simple protocol so that the engines may
    /// type it differently.
    async fn scalar(client: &Client, sql: &str) -> Result<String> {
        for message in client.simple_query(sql).await? {
            if let SimpleQueryMessage::Row(row) = message {
                return Ok(row.get(0).ok_or("NULL result")?.to_owned());
            }
        }
        Err(format!("no rows from {sql}").into())
    }

    /// Connect and answer `SELECT 1`, retrying every millisecond until the server is up.
    async fn first_answer(url: &str) -> Result<Client> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let attempt = async {
                let client = connect(url).await?;
                scalar(&client, "SELECT 1").await?;
                Ok::<_, Error>(client)
            };
            match attempt.await {
                Ok(client) => return Ok(client),
                Err(e) if Instant::now() >= deadline => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        }
    }

    // ---------------------------------------------------------------------------------------------
    // 1. Cold boot
    // ---------------------------------------------------------------------------------------------

    struct BgBoot {
        /// New database, in this process.
        fresh_ms: f64,
        /// New database in a new OS process, as `initdb` + `pg_ctl start` is.
        process_ms: f64,
        /// Close and reopen (durable only), as `pg_ctl restart` is.
        restart_ms: Option<f64>,
    }

    async fn boot_bloodgres(mode: Mode) -> Result<BgBoot> {
        let mut fresh = Vec::new();
        let mut process = Vec::new();
        let mut restart = Vec::new();
        for sample in 0..BOOT_SAMPLES_BG {
            let t = Instant::now();
            let bg = Bg::new(mode, &format!("boot{sample}"))?;
            let client = first_answer(&bg.server.url("app")).await?;
            fresh.push(ms(t));
            drop(client);

            if let Some(dir) = bg.dir.clone() {
                let Bg {
                    server, _scratch, ..
                } = bg;
                let t = Instant::now();
                drop(server);
                let server = Server::open(&dir)?;
                first_answer(&server.url("app")).await?;
                restart.push(ms(t));
            }

            let scratch;
            let path = if mode == Mode::Memory {
                ":memory:".to_owned()
            } else {
                scratch = Scratch::create(bg_scratch_path(&format!("proc{sample}")))?;
                scratch.0.join("db").to_string_lossy().into_owned()
            };
            let t = Instant::now();
            let host = HostProcess::spawn(&path)?;
            first_answer(&host.url).await?;
            process.push(ms(t));
        }
        Ok(BgBoot {
            fresh_ms: median(&mut fresh),
            process_ms: median(&mut process),
            restart_ms: (mode == Mode::Durable).then(|| median(&mut restart)),
        })
    }

    struct PgBoot {
        initdb_ms: f64,
        fresh_ms: f64,
        restart_ms: f64,
    }

    /// Returns the last of the sample clusters, still running, for the other workloads.
    async fn boot_postgres(bin: &PgBin) -> Result<(PgBoot, PgCluster<'_>)> {
        let mut initdb = Vec::new();
        let mut fresh = Vec::new();
        let mut kept = None;
        for _ in 0..BOOT_SAMPLES_PG {
            drop(kept.take());
            let t = Instant::now();
            let pg = PgCluster::init(bin)?;
            initdb.push(ms(t));
            pg.launch("start")?;
            first_answer(&pg.url("postgres")).await?;
            fresh.push(ms(t));
            kept = Some(pg);
        }
        let pg = kept.ok_or("no cluster")?;
        let mut restart = Vec::new();
        for _ in 0..BOOT_SAMPLES_PG {
            let before = pg.postmaster_pid()?;
            let t = Instant::now();
            pg.launch("restart")?;
            first_answer(&pg.url("postgres")).await?;
            restart.push(ms(t));
            assert_ne!(
                before,
                pg.postmaster_pid()?,
                "the postmaster was not restarted"
            );
        }
        let boot = PgBoot {
            initdb_ms: median(&mut initdb),
            fresh_ms: median(&mut fresh),
            restart_ms: median(&mut restart),
        };
        Ok((boot, pg))
    }

    // ---------------------------------------------------------------------------------------------
    // 2. Test database branch
    // ---------------------------------------------------------------------------------------------

    struct Branch {
        create_ms: f64,
        /// Create, connect and count the rows.
        ready_ms: f64,
    }

    async fn seed_items(client: &Client) -> Result<()> {
        client
            .batch_execute(
                "CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL, score INT8 NOT NULL)",
            )
            .await?;
        let ids: Vec<i64> = (1..=ITEMS).collect();
        client.batch_execute("BEGIN").await?;
        for chunk in ids.chunks(500) {
            let mut sql = String::from("INSERT INTO items (name, score) VALUES ");
            for (n, i) in chunk.iter().enumerate() {
                let sep = if n == 0 { "" } else { "," };
                write!(sql, "{sep}('item-{i}',{})", i * 7 % 1000)?;
            }
            client.batch_execute(&sql).await?;
        }
        client.batch_execute("COMMIT").await?;
        Ok(())
    }

    async fn count_items(client: &Client) -> Result<i64> {
        Ok(scalar(client, "SELECT count(*) FROM items")
            .await?
            .parse()?)
    }

    async fn branch_bloodgres(mode: Mode) -> Result<Branch> {
        let bg = Bg::new(mode, "branch")?;
        let parent = connect(&bg.server.url("app")).await?;
        seed_items(&parent).await?;
        let (mut create, mut ready) = (Vec::new(), Vec::new());
        for _ in 0..BRANCH_SAMPLES {
            let t = Instant::now();
            let snapshot = bg.server.snapshot()?;
            let child = bg.server.branch_server(snapshot)?;
            create.push(ms(t));
            let client = connect(&child.url("app")).await?;
            assert_eq!(count_items(&client).await?, ITEMS);
            ready.push(ms(t));
            client
                .batch_execute("INSERT INTO items (name, score) VALUES ('only-here', 0)")
                .await?;
            assert_eq!(count_items(&parent).await?, ITEMS, "branch is not isolated");
        }
        Ok(Branch {
            create_ms: median(&mut create),
            ready_ms: median(&mut ready),
        })
    }

    async fn branch_postgres(pg: &PgCluster<'_>) -> Result<Branch> {
        let Db::Pg(template_url) = Target::Postgres(pg).database("branch_template").await? else {
            return Err("not a PostgreSQL database".into());
        };
        let parent = connect(&template_url).await?;
        seed_items(&parent).await?;
        drop(parent);
        let admin = connect(&pg.url("postgres")).await?;
        // `TEMPLATE` refuses a database that anyone is connected to.
        while scalar(
            &admin,
            "SELECT count(*) FROM pg_stat_activity WHERE datname = 'branch_template'",
        )
        .await?
            != "0"
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (mut create, mut ready) = (Vec::new(), Vec::new());
        for sample in 0..BRANCH_SAMPLES {
            let name = format!("branch_{sample}");
            let t = Instant::now();
            admin
                .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE branch_template"))
                .await?;
            create.push(ms(t));
            let client = connect(&pg.url(&name)).await?;
            assert_eq!(count_items(&client).await?, ITEMS);
            ready.push(ms(t));
            drop(client);
            admin
                .batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))
                .await?;
        }
        Ok(Branch {
            create_ms: median(&mut create),
            ready_ms: median(&mut ready),
        })
    }

    // ---------------------------------------------------------------------------------------------
    // 3. Memory with 50 live sessions
    // ---------------------------------------------------------------------------------------------

    struct Memory {
        processes: usize,
        idle_rss_mb: f64,
        rss_mb: f64,
        /// Proportional set size: shared pages are divided between the processes sharing them.
        pss_mb: f64,
    }

    /// A field such as `VmRSS:` of `/proc/<pid>/<file>`.
    fn proc_kb(pid: u32, file: &str, field: &str) -> Option<u64> {
        fs::read_to_string(format!("/proc/{pid}/{file}"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix(field))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }

    fn sum_mb(pids: &[u32], file: &str, field: &str) -> Result<f64> {
        let mut total = 0u64;
        for &pid in pids {
            total += proc_kb(pid, file, field)
                .ok_or_else(|| format!("cannot read {field} of process {pid}"))?;
        }
        Ok(total as f64 / 1024.0)
    }

    async fn live_sessions(url: &str) -> Result<Vec<Arc<Client>>> {
        let mut clients = Vec::with_capacity(SESSIONS);
        for _ in 0..SESSIONS {
            clients.push(Arc::new(connect(url).await?));
        }
        let queries: Vec<_> = clients
            .iter()
            .map(|client| {
                let client = Arc::clone(client);
                tokio::spawn(async move { scalar(&client, "SELECT 1").await })
            })
            .collect();
        for query in queries {
            assert_eq!(query.await??, "1");
        }
        // Let the sessions settle into idle.
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(clients)
    }

    async fn memory_bloodgres(mode: Mode) -> Result<Memory> {
        let scratch;
        let path = if mode == Mode::Memory {
            ":memory:".to_owned()
        } else {
            scratch = Scratch::create(bg_scratch_path("rss"))?;
            scratch.0.join("db").to_string_lossy().into_owned()
        };
        let host = HostProcess::spawn(&path)?;
        let pids = [host.child.id()];
        let idle_rss_mb = sum_mb(&pids, "status", "VmRSS:")?;
        let clients = live_sessions(&host.url).await?;
        let memory = Memory {
            processes: 1,
            idle_rss_mb,
            rss_mb: sum_mb(&pids, "status", "VmRSS:")?,
            pss_mb: sum_mb(&pids, "smaps_rollup", "Pss:")?,
        };
        drop(clients);
        Ok(memory)
    }

    async fn memory_postgres(pg: &PgCluster<'_>) -> Result<Memory> {
        // Restarted so that no earlier work is left in shared buffers or in caches.
        pg.launch("restart")?;
        drop(first_answer(&pg.url("postgres")).await?);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let idle_rss_mb = sum_mb(&pg.pids()?, "status", "VmRSS:")?;
        let clients = live_sessions(&pg.url("postgres")).await?;
        let pids = pg.pids()?;
        assert!(
            pids.len() > SESSIONS,
            "backends are missing from the process list"
        );
        let memory = Memory {
            processes: pids.len(),
            idle_rss_mb,
            rss_mb: sum_mb(&pids, "status", "VmRSS:")?,
            pss_mb: sum_mb(&pids, "smaps_rollup", "Pss:")?,
        };
        drop(clients);
        Ok(memory)
    }

    // ---------------------------------------------------------------------------------------------
    // 4. Primary-key lookups
    // ---------------------------------------------------------------------------------------------

    struct Latency {
        p50: f64,
        p99: f64,
    }

    async fn lookup(target: Target<'_>) -> Result<Latency> {
        let db = target.database("lookup").await?;
        let client = connect(&db.url()).await?;
        seed_items(&client).await?;
        if matches!(target, Target::Postgres(_)) {
            client.batch_execute("ANALYZE items").await?;
        }
        let select = client
            .prepare("SELECT name, score FROM items WHERE id = $1")
            .await?;
        let mut rng = Rng(1);
        let mut micros = Vec::with_capacity(LOOKUPS);
        for n in 0..LOOKUP_WARMUP + LOOKUPS {
            let id = 1 + (rng.next() % ITEMS as u64) as i64;
            let t = Instant::now();
            let row = client.query_one(&select, &[&id]).await?;
            let elapsed = t.elapsed().as_nanos() as f64 / 1000.0;
            let name: &str = row.try_get(0)?;
            let score: i64 = row.try_get(1)?;
            assert!(name.ends_with(&format!("-{id}")) && score == id * 7 % 1000);
            if n >= LOOKUP_WARMUP {
                micros.push(elapsed);
            }
        }
        Ok(latency(&mut micros))
    }

    // ---------------------------------------------------------------------------------------------
    // 5. WAL volume of indexed updates
    // ---------------------------------------------------------------------------------------------

    struct Wal {
        /// Bytes per update, continuing the log the seed rows are in.
        per_update: f64,
        /// The same right after a checkpoint, when PostgreSQL logs whole pages again.
        after_checkpoint: Option<f64>,
        /// One client, one commit at a time: mostly the cost of a durable commit.
        update_ms: f64,
    }

    /// The log position the engine reports. For durable Bloodgres, the size of `wal.bg` on disk.
    async fn wal_position(db: &Db, client: &Client) -> Result<u64> {
        Ok(match db {
            Db::Bg(bg) => match &bg.dir {
                Some(dir) => fs::metadata(dir.join("wal.bg"))?.len(),
                None => bg.server.engine().wal_bytes_written(),
            },
            Db::Pg(_) => scalar(
                client,
                "SELECT pg_wal_lsn_diff(pg_current_wal_lsn(), '0/0')::int8",
            )
            .await?
            .parse()?,
        })
    }

    /// Returns log bytes and milliseconds, both per update.
    async fn update_round(db: &Db, client: &Client, round: i64) -> Result<(f64, f64)> {
        let update = client
            .prepare("UPDATE accounts SET score = $1, bio = $2 WHERE id = $3")
            .await?;
        let counted = match db {
            Db::Bg(bg) => Some(bg.server.engine().wal_bytes_written()),
            Db::Pg(_) => None,
        };
        let before = wal_position(db, client).await?;
        let mut rng = Rng(100 + round as u64);
        let t = Instant::now();
        for id in 1..=UPDATES {
            let bio = rng.text(BIO_BYTES);
            let score = id + round * UPDATES;
            assert_eq!(client.execute(&update, &[&score, &bio, &id]).await?, 1);
        }
        let millis = ms(t) / UPDATES as f64;
        let logged = wal_position(db, client).await? - before;
        if let (Db::Bg(bg), Some(counted)) = (db, counted) {
            // Catches a checkpoint having truncated `wal.bg` in the middle of the measurement.
            assert_eq!(logged, bg.server.engine().wal_bytes_written() - counted);
        }
        Ok((logged as f64 / UPDATES as f64, millis))
    }

    async fn wal(target: Target<'_>) -> Result<Wal> {
        let db = target.database("wal").await?;
        let client = connect(&db.url()).await?;
        client
            .batch_execute(
                "CREATE TABLE accounts (id BIGSERIAL PRIMARY KEY, email TEXT NOT NULL, \
                 score INT8 NOT NULL, bio TEXT NOT NULL);
                 CREATE INDEX accounts_email_idx ON accounts (email)",
            )
            .await?;
        let insert = client
            .prepare("INSERT INTO accounts (email, score, bio) VALUES ($1, $2, $3)")
            .await?;
        let mut rng = Rng(2);
        client.batch_execute("BEGIN").await?;
        for i in 1..=ACCOUNTS {
            let email = format!("user{i}@example.test");
            client
                .execute(&insert, &[&email, &i, &rng.text(BIO_BYTES)])
                .await?;
        }
        client.batch_execute("COMMIT").await?;

        let (per_update, update_ms) = update_round(&db, &client, 1).await?;
        let after_checkpoint = match &db {
            Db::Bg(bg) if bg.dir.is_none() => None,
            Db::Bg(bg) => {
                bg.server.checkpoint()?;
                Some(update_round(&db, &client, 2).await?.0)
            }
            Db::Pg(_) => {
                client.batch_execute("CHECKPOINT").await?;
                Some(update_round(&db, &client, 2).await?.0)
            }
        };
        Ok(Wal {
            per_update,
            after_checkpoint,
            update_ms,
        })
    }

    // ---------------------------------------------------------------------------------------------
    // 6. Queue
    // ---------------------------------------------------------------------------------------------

    struct Queue {
        total_ms: f64,
        jobs_per_sec: f64,
    }

    async fn queue_round(target: Target<'_>, round: usize) -> Result<f64> {
        let db = target.database(&format!("queue{round}")).await?;
        let setup = connect(&db.url()).await?;
        setup
            .batch_execute("CREATE TABLE jobs (id BIGSERIAL PRIMARY KEY, status TEXT NOT NULL)")
            .await?;
        let values = vec!["('pending')"; JOBS as usize].join(",");
        setup
            .batch_execute(&format!("INSERT INTO jobs (status) VALUES {values}"))
            .await?;

        let barrier = Arc::new(tokio::sync::Barrier::new(WORKERS + 1));
        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let client = connect(&db.url()).await?;
            let dequeue = client.prepare(DEQUEUE_SQL).await?;
            let barrier = Arc::clone(&barrier);
            workers.push(tokio::spawn(async move {
                barrier.wait().await;
                let mut taken = Vec::new();
                loop {
                    if let Some(row) = client.query_opt(&dequeue, &[]).await? {
                        taken.push(row.try_get::<_, i64>(0)?);
                    } else if scalar(&client, "SELECT count(*) FROM jobs WHERE status='pending'")
                        .await?
                        == "0"
                    {
                        break;
                    }
                }
                Ok::<_, Error>(taken)
            }));
        }
        barrier.wait().await;
        let t = Instant::now();
        let mut taken = Vec::new();
        for worker in workers {
            taken.extend(worker.await??);
        }
        let elapsed = ms(t);
        let unique: HashSet<i64> = taken.iter().copied().collect();
        assert_eq!(taken.len(), JOBS as usize, "jobs lost or dequeued twice");
        assert_eq!(unique.len(), JOBS as usize, "a job was dequeued twice");
        Ok(elapsed)
    }

    async fn queue(target: Target<'_>) -> Result<Queue> {
        let mut totals = Vec::new();
        for round in 0..QUEUE_ROUNDS {
            totals.push(queue_round(target, round).await?);
        }
        let total_ms = median(&mut totals);
        Ok(Queue {
            total_ms,
            jobs_per_sec: JOBS as f64 / (total_ms / 1000.0),
        })
    }

    // ---------------------------------------------------------------------------------------------
    // 7. Vector search
    // ---------------------------------------------------------------------------------------------

    /// Binary `pgvector` wire encoding.
    #[derive(Debug)]
    struct PgVector(Vec<f32>);

    impl ToSql for PgVector {
        fn to_sql(
            &self,
            _ty: &Type,
            out: &mut bytes::BytesMut,
        ) -> std::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
            out.put_u16(self.0.len() as u16);
            out.put_u16(0);
            for &v in &self.0 {
                out.put_f32(v);
            }
            Ok(IsNull::No)
        }

        fn accepts(ty: &Type) -> bool {
            ty.name() == "vector"
        }

        fn encode_format(&self, _ty: &Type) -> Format {
            Format::Binary
        }

        tokio_postgres::types::to_sql_checked!();
    }

    struct Corpus {
        rows: Vec<Vec<f32>>,
        queries: Vec<Vec<f32>>,
        /// The exact nearest `TOP_K` ids of each query.
        truth: Vec<HashSet<i64>>,
    }

    impl Corpus {
        /// Unit vectors uniformly distributed on the sphere (no clusters to help the index).
        fn generate() -> Self {
            let mut rng = Rng(3);
            let rows: Vec<Vec<f32>> = (0..VECTORS).map(|_| rng.unit_vector()).collect();
            let queries: Vec<Vec<f32>> = (0..VECTOR_WARMUP + VECTOR_QUERIES)
                .map(|_| rng.unit_vector())
                .collect();
            let truth = queries
                .iter()
                .map(|q| {
                    let mut scored: Vec<(f64, i64)> = rows
                        .iter()
                        .zip(1i64..)
                        .map(|(row, id)| (cosine_distance(q, row), id))
                        .collect();
                    scored.sort_by(|a, b| a.0.total_cmp(&b.0));
                    scored.iter().take(TOP_K).map(|&(_, id)| id).collect()
                })
                .collect();
            Self {
                rows,
                queries,
                truth,
            }
        }
    }

    fn cosine_distance(a: &[f32], b: &[f32]) -> f64 {
        let (mut dot, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
        for (&x, &y) in a.iter().zip(b) {
            dot += f64::from(x) * f64::from(y);
            aa += f64::from(x) * f64::from(x);
            bb += f64::from(y) * f64::from(y);
        }
        1.0 - dot / (aa.sqrt() * bb.sqrt())
    }

    struct Search {
        latency: Latency,
        recall: f64,
    }

    async fn search(client: &Client, corpus: &Corpus) -> Result<Search> {
        let knn = client.prepare(KNN_SQL).await?;
        let mut millis = Vec::with_capacity(VECTOR_QUERIES);
        let mut found = 0usize;
        for (n, (query, truth)) in corpus.queries.iter().zip(&corpus.truth).enumerate() {
            let vector = PgVector(query.clone());
            let t = Instant::now();
            let rows = client.query(&knn, &[&vector]).await?;
            let elapsed = ms(t);
            assert_eq!(rows.len(), TOP_K);
            if n >= VECTOR_WARMUP {
                millis.push(elapsed);
                for row in &rows {
                    found += usize::from(truth.contains(&row.try_get::<_, i64>(0)?));
                }
            }
        }
        Ok(Search {
            latency: latency(&mut millis),
            recall: found as f64 / (VECTOR_QUERIES * TOP_K) as f64,
        })
    }

    struct Vectors {
        build_ms: f64,
        /// With a beam of `MATCHED_EF_SEARCH`.
        matched: Search,
        /// PostgreSQL's default `hnsw.ef_search` (40).
        default_ef: Option<Search>,
        /// The same queries with no index: shows what the index is worth.
        exact: Search,
    }

    async fn assert_pg_uses_hnsw(client: &Client, corpus: &Corpus) -> Result<()> {
        let literal = vector_literal(&corpus.queries[0]);
        let sql = KNN_SQL.replace("$1::vector", &format!("'{literal}'::vector"));
        let mut plan = String::new();
        for message in client.simple_query(&format!("EXPLAIN {sql}")).await? {
            if let SimpleQueryMessage::Row(row) = message {
                plan.push_str(row.get(0).unwrap_or_default());
                plan.push('\n');
            }
        }
        if !plan.contains("Index Scan using docs_embedding_idx") {
            return Err(format!("PostgreSQL does not use the HNSW index:\n{plan}").into());
        }
        Ok(())
    }

    fn vector_literal(v: &[f32]) -> String {
        let parts: Vec<String> = v.iter().map(f32::to_string).collect();
        format!("[{}]", parts.join(","))
    }

    async fn vectors(target: Target<'_>, corpus: &Corpus) -> Result<Vectors> {
        let db = target.database("vectors").await?;
        let client = connect(&db.url()).await?;
        client
            .batch_execute(&format!(
                "CREATE EXTENSION IF NOT EXISTS vector;
                 CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, embedding vector({DIM}) NOT NULL);"
            ))
            .await?;
        client
            .batch_execute(
                "CREATE INDEX docs_embedding_idx ON docs USING hnsw (embedding vector_cosine_ops)",
            )
            .await?;
        let t = Instant::now();
        client.batch_execute("BEGIN").await?;
        for chunk in corpus.rows.chunks(100) {
            let values: Vec<String> = chunk
                .iter()
                .map(|v| format!("('{}')", vector_literal(v)))
                .collect();
            client
                .batch_execute(&format!(
                    "INSERT INTO docs (embedding) VALUES {}",
                    values.join(",")
                ))
                .await?;
        }
        client.batch_execute("COMMIT").await?;
        let build_ms = ms(t);

        let is_pg = matches!(target, Target::Postgres(_));
        let mut default_ef = None;
        if is_pg {
            client.batch_execute("ANALYZE docs").await?;
            // At this size the planner may prefer a sequential scan, which would not measure HNSW.
            client.batch_execute("SET enable_seqscan = off").await?;
            assert_pg_uses_hnsw(&client, corpus).await?;
            default_ef = Some(search(&client, corpus).await?);
            client
                .batch_execute(&format!("SET hnsw.ef_search = {MATCHED_EF_SEARCH}"))
                .await?;
            assert_pg_uses_hnsw(&client, corpus).await?;
        }
        let matched = search(&client, corpus).await?;

        if is_pg {
            client.batch_execute("RESET enable_seqscan").await?;
        }
        client
            .batch_execute("DROP INDEX docs_embedding_idx")
            .await?;
        let exact = search(&client, corpus).await?;
        assert!(
            exact.recall > 0.999,
            "exact search disagrees with ground truth"
        );
        Ok(Vectors {
            build_ms,
            matched,
            default_ef,
            exact,
        })
    }

    // ---------------------------------------------------------------------------------------------
    // Run and report
    // ---------------------------------------------------------------------------------------------

    /// One line of the result table.
    struct Line {
        metric: &'static str,
        memory: Option<f64>,
        durable: Option<f64>,
        postgres: Option<f64>,
        higher_is_better: bool,
        decimals: usize,
    }

    fn line(metric: &'static str, decimals: usize, values: [Option<f64>; 3]) -> Line {
        Line {
            metric,
            memory: values[0],
            durable: values[1],
            postgres: values[2],
            higher_is_better: false,
            decimals,
        }
    }

    fn all(values: [f64; 3]) -> [Option<f64>; 3] {
        values.map(Some)
    }

    fn ratio(bloodgres: Option<f64>, postgres: Option<f64>, higher_is_better: bool) -> String {
        let (Some(bg), Some(pg)) = (bloodgres, postgres) else {
            return "—".into();
        };
        let gain = if higher_is_better { bg / pg } else { pg / bg };
        if !gain.is_finite() || gain <= 0.0 {
            "—".into()
        } else if gain >= 1.0 {
            format!("{gain:.2}× better")
        } else {
            format!("**{:.2}× worse**", 1.0 / gain)
        }
    }

    fn render(lines: &[Line], pg_name: &str) -> String {
        let mut out = format!(
            "| Metric | Bloodgres `:memory:` | Bloodgres durable | {pg_name} | Durable vs. PG | `:memory:` vs. PG |\n\
             |---|---:|---:|---:|---:|---:|\n"
        );
        for l in lines {
            let cell = |v: Option<f64>| v.map_or("—".into(), |v| format!("{v:.*}", l.decimals));
            // Recall is a quality floor, not an efficiency: a ratio of it would mislead.
            let (durable_ratio, memory_ratio) = if l.metric.contains("recall") {
                ("—".into(), "—".into())
            } else {
                (
                    ratio(l.durable, l.postgres, l.higher_is_better),
                    ratio(l.memory, l.postgres, l.higher_is_better),
                )
            };
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {durable_ratio} | {memory_ratio} |",
                l.metric,
                cell(l.memory),
                cell(l.durable),
                cell(l.postgres),
            );
        }
        out
    }

    fn loadavg() -> String {
        let text = fs::read_to_string("/proc/loadavg").unwrap_or_default();
        text.split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The type of the filesystem `/tmp` is on: `fsync` costs nothing on `tmpfs`.
    fn tmp_filesystem() -> String {
        let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
        mounts
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace().skip(1);
                Some((fields.next()?, fields.next()?))
            })
            .filter(|(point, _)| Path::new("/tmp").starts_with(point))
            .max_by_key(|(point, _)| point.len())
            .map_or_else(|| "unknown".into(), |(_, kind)| kind.to_owned())
    }

    async fn run() -> Result<()> {
        let bin = PgBin::locate()?;
        let load_before = loadavg();
        let started = Instant::now();

        eprintln!("[1/7] cold boot");
        let boot_mem = boot_bloodgres(Mode::Memory).await?;
        let boot_dur = boot_bloodgres(Mode::Durable).await?;
        let (boot_pg, pg) = boot_postgres(&bin).await?;
        let pg_target = Target::Postgres(&pg);
        let mem = Target::Bloodgres(Mode::Memory);
        let dur = Target::Bloodgres(Mode::Durable);

        let admin = connect(&pg.url("postgres")).await?;
        let pg_version = scalar(&admin, "SHOW server_version").await?;
        let pgvector_version = scalar(
            &admin,
            "SELECT default_version FROM pg_available_extensions WHERE name = 'vector'",
        )
        .await
        .map_err(|_| "the pgvector extension is not installed")?;
        let mut settings = Vec::new();
        for name in [
            "shared_buffers",
            "fsync",
            "synchronous_commit",
            "max_connections",
        ] {
            settings.push(format!(
                "{name}={}",
                scalar(&admin, &format!("SHOW {name}")).await?
            ));
        }
        drop(admin);

        eprintln!("[2/7] 50 live sessions");
        let rss_pg = memory_postgres(&pg).await?;
        let rss_mem = memory_bloodgres(Mode::Memory).await?;
        let rss_dur = memory_bloodgres(Mode::Durable).await?;

        eprintln!("[3/7] test database branch");
        let branch_mem = branch_bloodgres(Mode::Memory).await?;
        let branch_dur = branch_bloodgres(Mode::Durable).await?;
        let branch_pg = branch_postgres(&pg).await?;

        eprintln!("[4/7] primary-key lookups");
        let look_mem = lookup(mem).await?;
        let look_dur = lookup(dur).await?;
        let look_pg = lookup(pg_target).await?;

        eprintln!("[5/7] WAL volume");
        let wal_mem = wal(mem).await?;
        let wal_dur = wal(dur).await?;
        let wal_pg = wal(pg_target).await?;

        eprintln!("[6/7] queue");
        let queue_mem = queue(mem).await?;
        let queue_dur = queue(dur).await?;
        let queue_pg = queue(pg_target).await?;

        eprintln!("[7/7] vector search");
        let corpus = Corpus::generate();
        let vec_mem = vectors(mem, &corpus).await?;
        let vec_dur = vectors(dur, &corpus).await?;
        let vec_pg = vectors(pg_target, &corpus).await?;
        let pg_default = vec_pg
            .default_ef
            .as_ref()
            .ok_or("no default ef_search run")?;

        let mut lines = vec![
            line(
                "1. Cold boot, new DB, new process → `SELECT 1` (ms) ¹",
                2,
                all([boot_mem.process_ms, boot_dur.process_ms, boot_pg.fresh_ms]),
            ),
            line(
                "1. Cold boot, new DB, in-process → `SELECT 1` (ms) ¹",
                2,
                all([boot_mem.fresh_ms, boot_dur.fresh_ms, boot_pg.fresh_ms]),
            ),
            line(
                "1. Warm restart → `SELECT 1` (ms) ¹",
                2,
                [None, boot_dur.restart_ms, Some(boot_pg.restart_ms)],
            ),
            line(
                "2. Test DB branch, 2,000 rows: create (ms) ²",
                2,
                all([
                    branch_mem.create_ms,
                    branch_dur.create_ms,
                    branch_pg.create_ms,
                ]),
            ),
            line(
                "2. Test DB branch: create + connect + count (ms) ²",
                2,
                all([branch_mem.ready_ms, branch_dur.ready_ms, branch_pg.ready_ms]),
            ),
            line(
                "3. Total RSS, 50 live sessions (MB) ³",
                2,
                all([rss_mem.rss_mb, rss_dur.rss_mb, rss_pg.rss_mb]),
            ),
            line(
                "3. Total PSS, 50 live sessions (MB) ³",
                2,
                all([rss_mem.pss_mb, rss_dur.pss_mb, rss_pg.pss_mb]),
            ),
            line(
                "3. RSS added by the 50 sessions (MB) ³",
                2,
                all([
                    rss_mem.rss_mb - rss_mem.idle_rss_mb,
                    rss_dur.rss_mb - rss_dur.idle_rss_mb,
                    rss_pg.rss_mb - rss_pg.idle_rss_mb,
                ]),
            ),
            line(
                "4. PK lookup p50 (µs)",
                1,
                all([look_mem.p50, look_dur.p50, look_pg.p50]),
            ),
            line(
                "4. PK lookup p99 (µs)",
                1,
                all([look_mem.p99, look_dur.p99, look_pg.p99]),
            ),
            line(
                "5. WAL per indexed 2-column `UPDATE` (B) ⁴",
                1,
                all([wal_mem.per_update, wal_dur.per_update, wal_pg.per_update]),
            ),
            line(
                "5. WAL per `UPDATE` right after a checkpoint (B) ⁴",
                1,
                [None, wal_dur.after_checkpoint, wal_pg.after_checkpoint],
            ),
            line(
                "5. One committed `UPDATE`, one client, mean (ms) ⁴",
                3,
                all([wal_mem.update_ms, wal_dur.update_ms, wal_pg.update_ms]),
            ),
            line(
                "6. `SKIP LOCKED` queue, 500 jobs, 8 workers: total (ms) ⁵",
                1,
                all([queue_mem.total_ms, queue_dur.total_ms, queue_pg.total_ms]),
            ),
            Line {
                higher_is_better: true,
                ..line(
                    "6. `SKIP LOCKED` throughput (jobs/s) ⁵",
                    0,
                    all([
                        queue_mem.jobs_per_sec,
                        queue_dur.jobs_per_sec,
                        queue_pg.jobs_per_sec,
                    ]),
                )
            },
        ];
        let searches = [&vec_mem.matched, &vec_dur.matched, &vec_pg.matched];
        lines.push(line(
            "7. HNSW top-10 p50, beam 128 (ms) ⁶",
            3,
            searches.map(|s| Some(s.latency.p50)),
        ));
        lines.push(line(
            "7. HNSW top-10 p99, beam 128 (ms) ⁶",
            3,
            searches.map(|s| Some(s.latency.p99)),
        ));
        lines.push(line(
            "7. HNSW recall@10, beam 128 ⁶",
            3,
            searches.map(|s| Some(s.recall)),
        ));
        // As shipped: each engine at its own beam, so recall differs.
        let shipped = [&vec_mem.matched, &vec_dur.matched, pg_default];
        lines.push(line(
            "7. HNSW top-10 p50, default beams: Bloodgres 128, PG 40 (ms) ⁶",
            3,
            shipped.map(|s| Some(s.latency.p50)),
        ));
        lines.push(line(
            "7. HNSW top-10 p99, default beams: Bloodgres 128, PG 40 (ms) ⁶",
            3,
            shipped.map(|s| Some(s.latency.p99)),
        ));
        lines.push(line(
            "7. HNSW recall@10, default beams: Bloodgres 128, PG 40 ⁶",
            3,
            shipped.map(|s| Some(s.recall)),
        ));
        lines.push(line(
            "7. Same queries without an index: p50 (ms) ⁶",
            3,
            all([
                vec_mem.exact.latency.p50,
                vec_dur.exact.latency.p50,
                vec_pg.exact.latency.p50,
            ]),
        ));
        lines.push(line(
            "7. Insert 2,000 vectors into the HNSW index (ms)",
            0,
            all([vec_mem.build_ms, vec_dur.build_ms, vec_pg.build_ms]),
        ));

        let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
        println!(
            "\n## Bloodgres vs. PostgreSQL {pg_version} + pgvector {pgvector_version} (live)\n"
        );
        println!(
            "PostgreSQL: {}, `--locale=C`. Client: `tokio-postgres` over Unix sockets. \
             {cpus} CPUs, `/tmp` on {}, load average {load_before} before and {} after, \
             {:.0} s in total.\n",
            settings.join(", "),
            tmp_filesystem(),
            loadavg(),
            started.elapsed().as_secs_f64(),
        );
        print!(
            "{}",
            render(
                &lines,
                &format!("PG {}", pg_version.split(' ').next().unwrap_or(""))
            )
        );
        println!(
            "\n\
             1. Medians of {BOOT_SAMPLES_BG} (Bloodgres) and {BOOT_SAMPLES_PG} (PG) runs. PG's new-DB figure is `initdb` \
             ({:.0} ms of it) + start in both rows: it has no in-process form. Readiness is polled every 1 ms, \
             not by `pg_ctl -w`. Restart is stop + start on an empty database; `:memory:` keeps nothing to restart.\n\
             2. Median of {BRANCH_SAMPLES}. PG: `CREATE DATABASE … TEMPLATE`, a durable copy. Bloodgres: `snapshot()` + \
             `branch_server()`; **a branch is always in-memory**, also from a durable parent.\n\
             3. Server processes only, client excluded. Bloodgres: one helper process hosting just the server. \
             PG: postmaster and all children ({} processes), measured after a restart. Summed RSS counts \
             shared pages once per process; PSS does not.\n\
             4. {UPDATES} autocommit updates of `score` and a {BIO_BYTES}-byte `bio`. Bloodgres durable is the growth of \
             `wal.bg` on disk; `:memory:` is what it would have logged; PG is the `pg_current_wal_lsn()` delta.\n\
             5. Median of {QUEUE_ROUNDS} rounds. Every round dequeued each of the {JOBS} jobs exactly once.\n\
             6. {VECTOR_QUERIES} queries after {VECTOR_WARMUP} warm-up, random unit vectors, m=16 and ef_construction=64 on both. \
             With {VECTOR_QUERIES} samples p99 is the slowest query. Bloodgres searches with a beam of \
             {MATCHED_EF_SEARCH} for `LIMIT 10`, so PG is set to the same, and the default-beam rows compare it at its own 40. PG runs \
             with `enable_seqscan=off` and its plan is checked with `EXPLAIN`.",
            boot_pg.initdb_ms, rss_pg.processes,
        );
        Ok(())
    }

    // ---------------------------------------------------------------------------------------------
    // Utilities
    // ---------------------------------------------------------------------------------------------

    /// SplitMix64: the same data for every engine and every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        /// Uniform in `(0, 1]`.
        fn unit(&mut self) -> f64 {
            ((self.next() >> 11) + 1) as f64 / (1u64 << 53) as f64
        }

        fn text(&mut self, len: usize) -> String {
            (0..len)
                .map(|_| char::from(b'a' + (self.next() % 26) as u8))
                .collect()
        }

        /// A normalized vector of Gaussian components (Box-Muller).
        fn unit_vector(&mut self) -> Vec<f32> {
            let raw: Vec<f64> = (0..DIM)
                .map(|_| {
                    let radius = (-2.0 * self.unit().ln()).sqrt();
                    radius * (std::f64::consts::TAU * self.unit()).cos()
                })
                .collect();
            let norm = raw.iter().map(|x| x * x).sum::<f64>().sqrt();
            raw.iter().map(|x| (x / norm) as f32).collect()
        }
    }

    fn ms(since: Instant) -> f64 {
        since.elapsed().as_secs_f64() * 1000.0
    }

    /// Nearest-rank percentile of sorted samples.
    fn percentile(sorted: &[f64], p: usize) -> f64 {
        sorted[(sorted.len() * p).div_ceil(100).saturating_sub(1)]
    }

    fn median(samples: &mut [f64]) -> f64 {
        samples.sort_by(f64::total_cmp);
        percentile(samples, 50)
    }

    fn latency(samples: &mut [f64]) -> Latency {
        samples.sort_by(f64::total_cmp);
        Latency {
            p50: percentile(samples, 50),
            p99: percentile(samples, 99),
        }
    }
}
