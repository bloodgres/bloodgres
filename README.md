<img src="assets/logo.svg" width="64" height="64" alt="Bloodgres">

# Bloodgres

**PostgreSQL semantics, inside your process — a clean-room, embeddable PostgreSQL-dialect database written in [Blood](https://github.com/anomalyco/blood) with zero `unsafe` in its core.**

[Website & Guides](https://bloodgres.github.io/bloodgres/) · [Reference Docs (`llms.txt`)](https://bloodgres.github.io/bloodgres/llms.txt) · [crates.io](https://crates.io/crates/bloodgres) · [npm](https://www.npmjs.com/package/@bloodgres/bloodgres) · [JSR](https://jsr.io/@bloodgres/bloodgres) · [PyPI](https://pypi.org/project/bloodgres/) · [Go](https://pkg.go.dev/github.com/bloodgres/bloodgres/connectors/go) · [Releases](https://github.com/bloodgres/bloodgres/releases/tag/v0.7.0)

Bloodgres is not a fork and contains no PostgreSQL code. Link it **in-process** (Rust, C11, C++20), ship it to browsers and edge workers as a **freestanding ~1.59 MiB gzipped WebAssembly module** with zero host imports (`@bloodgres/bloodgres`), or run `bloodgres serve` behind a standard **PostgreSQL v3.0 wire URL** so unmodified drivers and frameworks—including **Laravel for Rust (`0.5.0+`, with the AI SDK & `pgvector`)**, `tokio-postgres`, `sqlx`, `psycopg 3`, `asyncpg`, `pgx/v5`, JDBC, Prisma Client, Drizzle, `psql`, and `pg_dump`/`pg_restore`—connect directly.

---

## Why Bloodgres?

Legacy PostgreSQL's 1986 process-per-connection (`fork()`) and append-only heap architecture imposes massive overhead on embedded, local-first, edge, and CI test workloads.

### Live Head-to-Head Duel vs. PostgreSQL 16.16 + `pgvector 0.6.0` (`cargo run --release --example bench_vs_pg16`)

*Measured on Linux x86_64 (16 CPUs, ext4, Blood `0.0.23`, Rust `1.100.1`, PostgreSQL `16.16` with `shared_buffers=128MB`, `fsync=on`, `synchronous_commit=on`, `tokio-postgres` over Unix sockets):*

| Metric | Bloodgres `:memory:` | Bloodgres durable | PG 16.16 + `pgvector` | vs. PG 16 |
|---|---:|---:|---:|---:|
| **Cold Boot (new DB → `SELECT 1`)** | **0.95 ms** (in-proc) / **2.05 ms** (proc) | **10.72 ms** | 2,941.36 ms (`initdb`+start) | **274× – 3,111× faster** |
| **Warm Restart (`SELECT 1`)** | — | **24.11 ms** | 176.07 ms | **7.3× faster** |
| **Test DB Branch (2,000 rows)** | **0.69 ms** | **0.49 ms** (in-mem branch) | 69.89 ms (`CREATE DB TEMPLATE`) | **101× – 143× faster** |
| **50 Concurrent Sessions Memory** | **10.65 MB** RSS / **7.08 MB** PSS | **10.66 MB** RSS / **7.09 MB** PSS | 749.39 MB RSS / 79.92 MB PSS (56 procs) | **70.3× less RSS / 11.3× less PSS** |
| **PK Lookup Latency (UDS, prepared)** | **28.1 µs** p50 / **59.8 µs** p99 | **26.6 µs** p50 / **50.0 µs** p99 | 47.5 µs p50 / 86.4 µs p99 | **1.69× – 1.79× faster** |
| **WAL / Indexed 2-Col `UPDATE`** | **263.0 B** (200B bio) | **263.0 B** (200B bio) | 392.5 B (steady) / 665.6 B (post-ckpt) | **1.49× – 2.53× less WAL** |
| **HNSW Top-10 (`2,000×64`, beam 128)** | **0.242 ms** p50 (`1.000` recall@10) | **0.415 ms** p50 (`1.000` recall@10) | 0.907 ms p50 (`0.998` recall@10) | **2.19× – 3.76× faster** (+ higher recall) |
| **Exact Vector Scan (unindexed top-k)** | **0.220 ms** | **0.220 ms** | 0.390 ms | **1.77× faster** |
| **HNSW Insert (`2,000×64`)** | **406 ms** | **463 ms** | 2,667 ms | **5.76× – 6.57× faster** |
| **`SKIP LOCKED` Queue (500 jobs, 8 workers)** | **2,489 jobs/s** (`200.9 ms`) | **1,185 jobs/s** *(WAL group commit)* | 1,113 jobs/s (`449.3 ms`) | **1.06× – 2.24× faster** |
| **Single Durable `UPDATE` (fsync)** | **0.051 ms** | **3.217 ms** *(prealloc + `fdatasync`)* | 3.358 ms | **1.04× – 65.4× faster** |
| **Staticlib / WASM Artifact** | **6.38 MiB** `.a` (`4.57 MiB` `.text`, compacted) / **1.59 MiB** gz WASM (0 imports) | **6.38 MiB** `.a` | 10.55 MB `postgres` (~45 MB install) / ~3 MB gz PGlite | **~1.8× smaller WASM** |

*Verified end-to-end against unmodified **Laravel for Rust `v0.5.0`** (`database-postgres`, `ai`, `search`), including the full production **ActaZ** Laravel Rust 0.5.0 SaaS suite (**176/176 migrations** in `2.18 s` durable, `db:seed` in `1.80 s`, `513 KB` checkpoint + reopen, `migrate:fresh --seed`, and **3,114/3,114 (100%) database integration tests** across all 6 area suites: `filing` 379, `crm` 435, `agents` 498, `law` 638, `platform` 524, `finance` 640), plus, at `v0.7.0`, **1019/1019 Blood tests** (**1,290+ simulated power-cut crashes**, **0 `unsafe`/FFI** in 149 core files), **206/206 Rust release, integration & differential oracle tests** (including the live **PostgreSQL 18.7 Differential Oracles**, Jepsen `SERIALIZABLE` bank/Elle soak, live PostgreSQL **18.7** `pg_dump` & `pg_restore` round-trips, PITR, physical/logical streaming replication, TLS 1.3 & `SCRAM-SHA-256-PLUS`), **61/61 Node + 63/63 Deno WASM tests**, and **7/7 live connector suites**. The Laravel figures and the speed comparisons above were measured at earlier releases and have not been repeated for `v0.7.0`.*

---

## Core Architectural Improvements Over Legacy PostgreSQL

1. **In-Process Multi-Session MVCC:** Lightweight ~16 KB `Session` state machines sharing a single `Catalog`, `PlanCache`, and `Engine`—supporting concurrent transactions, `FOR UPDATE SKIP LOCKED`, and Laravel's `outside_transaction()` without `fork()` bloat or PGlite's `--single` connection bottleneck.
2. **Undo-Log MVCC + 64-Bit Monotonic XIDs:** Latest committed rows live in-place in clustered primary-key order; uncommitted/historical versions live in a compact undo chain. Zero 32-bit XID wraparound, zero CLOG/SLRU, zero `VACUUM FREEZE`, and dramatically lower write amplification.
3. **Redo-Only Compact WAL:** Uncommitted writes stay out of the WAL; `COMMIT` flushes only compact changed-column deltas (no 8 KiB Full-Page-Image storms).
4. **Built-In `pgvector` + SIMD Cosine/L2 Distance:** Native `vector(N)` type (`OID 16385`), `CREATE EXTENSION IF NOT EXISTS vector`, binary `pgvector` wire encoding, and `<=>` / `<->` distance operators built straight into the core—zero external extension installs for Laravel Rust 0.5.0 AI apps.
5. **Protocol-Bytes C ABI (`--rt-prefix bloodgres`):** A minimal, trap-safe C ABI (`bloodgres_session_feed`) where Rust owns sockets (short `0700` Unix domain sockets + loopback TCP), dedicated per-session OS threads, and multi-process directory locks, with zero leaked internal Blood runtime symbols.
6. **Sub-Millisecond COW Test Branching:** `server.snapshot()` / `server.branch_server(snap)` clones migrated databases in <1 ms for parallel `#[laravel::test]` isolation.

---

## What Ships in `v0.7.0` (and Current Limits)

- **New in `v0.7.0` (Issues #25–#38 — PostgreSQL 18 behaviour, ORMs and migration tools):**
  - **Time and Types (#25, #26):** `SET TIME ZONE`, `DateStyle`, `IntervalStyle` and `bytea_output` change what is printed; `timetz` keeps its zone; days around a change of summer time and infinite times are counted as PostgreSQL does. `char(n)` is `bpchar` with padding, lengths apply in casts, and `bytea` functions work on the bytes.
  - **SQL, Indexes and PL/pgSQL (#27, #28):** fixes to `UNION`, `DISTINCT ON`, `MERGE RETURNING`, sequences, KNN searches by GiST, `VACUUM` and `ANALYZE`; transition tables of partitions and cascades, one evaluation of `CASE`, qualified variables, and overloads resolved by PostgreSQL's rules.
  - **Planner, Memory and Size (#29, #30, #31):** hash joins on `numeric` and floats, reordering of `LEFT JOIN`, semi and anti joins for more subqueries, plans kept for `EXECUTE`, `jsonb` operators that read the stored text in place, sorts in constant memory, replies over 64 MiB, and files that shrink again after `VACUUM`.
  - **Settings, Catalogs and Drivers (#33, #34):** one table of settings behind `SHOW`, `pg_settings` and `ParameterStatus`; `xmax`, `cmin` and `cmax`; `int2vector` and `oidvector`; 20 views of `information_schema` with all columns; the origin of each column in `RowDescription`. SQLAlchemy reflection, Alembic, Django's `inspectdb`, Prisma Migrate, TypeORM and JDBC metadata work: [tested drivers](https://bloodgres.github.io/bloodgres/docs/c-abi-and-connectors.html#drivers).
  - **Cursors and Migrations (#35):** `DECLARE`, `FETCH`, `MOVE`, `CLOSE` and `WITH HOLD`, shared advisory locks, `VALIDATE CONSTRAINT`, identity columns in `ALTER TABLE`, `REINDEX`, `CLUSTER`, foreign keys to partitioned tables and `DESC` keys.
  - **PostgreSQL 17 and 18 SQL (#36, #37, #38):** `RETURNING old/new`, `uuidv7()`, virtual generated columns, `WITHOUT OVERLAPS` and `PERIOD`, `casefold()`, `JSON_TABLE` and the SQL/JSON functions, `merge_action()`, `COPY ... ON_ERROR`, `FETCH FIRST ... WITH TIES`, HNSW and IVFFlat tuning, and OpenPGP in `pgcrypto`.
  - **New databases (#39):** a database made by connecting to its name belongs to the role that connected, so that it can create tables there. New databases get the rights that `template1` has on `public`.
  - **Tools:** `pg_dump --inserts`, `pg_dumpall`, `vacuumdb`, `reindexdb`, `clusterdb`, `pgbench` and `pg_recvlogical` of PostgreSQL 16 and 18 work.
  - **Upgrade note:** a directory of `v0.6.2` opens as it is. Columns declared `char(n)` there keep the old type `"char"` until `ALTER TABLE t ALTER COLUMN c TYPE char(n)`.
- **Included from `v0.6.2` (Issues #15–#24 — Security, Stability, Durability, Performance & Binary Size):**
  - **Ordered-Set Aggregates (#15) & Database/Relation Size Functions (#16):** Added `percentile_cont`, `percentile_disc` (scalar & array fractions), and `mode()` with `WITHIN GROUP (ORDER BY ...)`, `FILTER`, and `GROUP BY`, plus all 8 size functions (`pg_database_size`, `pg_relation_size`, `pg_table_size`, `pg_total_relation_size`, `pg_indexes_size`, `pg_tablespace_size`, `pg_size_pretty`, `pg_size_bytes`).
  - **Schemas & `search_path` (#17):** PostgreSQL 18 `CREATE SCHEMA` authorization (superuser, database owner, or `CREATE ON DATABASE`), real `ALTER DATABASE ... OWNER TO`, extended-query `Parse`/`Bind` `search_path` resolution and re-planning, case-sensitive `DROP SCHEMA`, dotted schema names, and inline `CREATE SCHEMA` elements.
  - **Core Stability & Security Hardening (#18, #19):** Eliminated P0 parser/VM/decoder traps (`X'é'`/`B'é'`, `ARRAY(SELECT)`, extended `DISCARD ALL`, unary/rule recursion limits, 16 MiB text cap + cancel, `BGFD`/`BG2P` OOM guards, 4 MiB WASM stack); fixed missing/unknown-role & `--user` auth, CVE-2018-1058 (`PUBLIC` `CREATE` on `public` revoked), GUC context & `ALTER DATABASE SET` auth, `INHERITS` ownership, view owner RLS & `search_path` hijacking, `LOCK TABLE` / `CREATEROLE` / `REVOKE RESTRICT|CASCADE`, `pg_largeobject` (`42501`) & LO grants, 2PC `current_user`, `fdw_safe_path` & `bg_open` symlink checks, OS CSPRNG (`rng_key`), and TLS/cancel headroom.
  - **Wire, SQL/DDL/DML, Storage, Replication, FFI & OPFS (#20, #21, #22):** Strict wire NUL/UTF-8 framing, `Execute(max_rows)` + `PortalSuspended`, final `ErrorResponse` flush, `int2`/`int4` overflow `22003`, `array_agg` real array OID, binary codecs & `@bloodgres/bloodgres` Phase 16–18 decoders + `BloodgresSnapshot.free()`, crash-safe OPFS saves, session-scoped `TEMP` (`ON COMMIT`) & `UNLOGGED` tables, `ONLY` on partitioned tables, `ON UPDATE CASCADE` shifted keys, `READ ONLY` enforcement (`25006`), transactional DDL rollback & multi-holder deadlocks, group-commit 2PC & external TOAST durability, archive-before-prune PITR, atomic staged restore, `standby.signal` & `--promote`, logical CDC `>4096` rows/tx & active-slot exclusion (`55006`), paged-table PK range scans, Rust FFI `thread_local!` teardown safety, and connector `COPY FROM STDIN` fixes.
  - **Performance, Size & CI Supply Chain (#23, #24):** Fixed 5,080× autocommit GIN rebuild storm (`sidx_held_count`) and plan-cache invalidation (`is_xid_active`), compacted `libbloodgres.a` by `-2.77 MB` (`6.24 MiB`), trimmed stripped CLI to `8.13 MiB`, kept zero-import WASM at `1.55 MiB` gz via `--lto full` + `pack-wasm.mjs` + `std.os.target() is .Wasm` DCE, pinned CI Actions/Blood/Binaryen/`rust:alpine` by SHA/digest, and added root MIT `LICENSE` (`SELECT version()` reports `PostgreSQL 16.0 (Bloodgres 0.6.2)` while verified live against **PostgreSQL 18.7**).
- **Included from `v0.6.1` (Issues #11–#14 & PostgreSQL 18.7 Verification):**
  - **Privilege Enforcement (#11):** `CREATE SCHEMA` requires a superuser, the database owner, or `CREATE ON DATABASE` (since `v0.6.2`; `42501` for plain login / `CREATEDB` roles; `AUTHORIZATION role` requires membership or superuser); `CREATE EXTENSION` (for any uninstalled extension) and `DROP EXTENSION` require superuser (`42501`) for **all** extensions (not just `vector`), while `CREATE EXTENSION IF NOT EXISTS <already-installed>` skips (without the notice PostgreSQL sends) and unknown extensions fail with `0A000`, both before the superuser check as in PostgreSQL 18.7; `CREATE`/`ALTER`/`DROP FOREIGN DATA WRAPPER` and `CREATE SERVER` require superuser (`42501`), while `ALTER`/`DROP SERVER`, `CREATE`/`ALTER`/`DROP USER MAPPING`, and `CREATE`/`ALTER`/`DROP FOREIGN TABLE` enforce PostgreSQL 18 ownership & schema privileges; and `pg_user_mappings.umoptions` masks other users' options to `NULL` for non-superusers.
  - **Regex Bracket Escapes & POSIX Classes (#12):** Inside bracket expressions `[...]`, PostgreSQL ARE escapes (`\xH+`, `\uHHHH`, `\UHHHHHHHH`, `\cX`, octal, `\a`/`\b`/`\e`/`\f`/`\n`/`\r`/`\t`/`\v`, and `\d`/`\D`/`\w`/`\W`/`\s`/`\S`) decode identically to outside brackets (invalid escapes or class range endpoints fail with `22023`), and POSIX classes `[[:cntrl:]]`, `[[:graph:]]`, `[[:print:]]`, `[[:ascii:]]`, `[[:word:]]`, and distinct `[[:blank:]]` are supported.
  - **Multi-Schema `bloodgres dump` & `restore --sql` (#13):** `bloodgres dump` now exports **all user schemas** (`CREATE SCHEMA`, schema-qualified collations, enums/composites/ranges/domains, FDWs/servers/foreign tables, sequences + `OWNED BY` + `setval`, tables/partitions/inheritance, `COPY` data, cross-schema FKs, indexes, dependency-ordered views & materialized views, functions & procedures, rules, triggers, RLS policies, owners, grants/revokes, comments) and `bloodgres restore --sql` restores multi-schema dumps cleanly.
  - **SQL-Standard `POSITION(substring IN string)` (#14):** Full support for `POSITION(substring IN string)` (including `||`, arithmetic, casts, `CASE`, subqueries, `citext`, `bit`/`varbit`, Unicode, returning `int4`) plus `pg_catalog.position(string, substring)`.
  - **PostgreSQL 18.7 Live Verification & `pg_dump`/`pg_restore` Support:** Added `pg_class.relallvisible`, `pg_class.relallfrozen`, and `pg_database.datlocale` plus updated catalog dependencies so live `pg_dump` / `pg_restore` and the differential oracle are verified against **PostgreSQL 18.7** (`SELECT version()` continues to report `PostgreSQL 16.0 (Bloodgres 0.6.1)` for wire `server_version`; `672/672` Blood tests ASAN-clean, `0` `unsafe`/FFI in `119` core files, `142/142` Rust release tests, `8.88 MiB` compacted `.a` / `3.67 MiB` `.text`, `1.50 MiB` gz WASM with 0 imports).
- **Included from `v0.6.0` (Phases 14–18):**
  - **Phase 14 (Schemas, Roles & DDL):** Multi-schema databases (`CREATE`/`ALTER`/`DROP SCHEMA`, `search_path`, per-schema privileges), column-level `GRANT`/`REVOKE`, `ALTER ROLE`/`DATABASE ... SET|RESET`, `CREATE TABLE ... LIKE`, `ALTER COLUMN ... TYPE ... USING`, `ALTER TYPE ... ADD VALUE BEFORE/AFTER`, full sequence options (`INCREMENT`/`MINVALUE`/`MAXVALUE`/`CYCLE`), table `INHERITS`, and persistent `CREATE`/`DROP RULE` (`BGRL`).
  - **Phase 15 (SQL, Window & Expression Parity):** Window frame clauses (`ROWS`/`RANGE`/`GROUPS BETWEEN`) & named `WINDOW` clauses, `NATURAL JOIN` & parenthesized join trees, multi-column `UPDATE ... SET (a, b) = (...)`, `MERGE ... WHEN NOT MATCHED BY SOURCE`, `BETWEEN SYMMETRIC`, multidimensional arrays with slices, numeric `to_char`, and regex backreferences & lookarounds.
  - **Phase 16 (Types, Collations & Index Methods):** Composite types (`CREATE TYPE ... AS (...)`), `CREATE DOMAIN` with constraints, custom ranges & multiranges, `money`/`bit`/`varbit`/`macaddr`/`macaddr8`/geometric types, `CREATE`/`DROP COLLATION` (`BGCL`) + `COLLATE` + `text_pattern_ops` + 10 FTS configurations (Snowball stemmers for 9 languages, and `simple`), `HASH`/`BRIN`/`GiST`/`SP-GiST`/`IVFFlat` indexes, and `INCLUDE` covering index columns.
  - **Phase 17 (PL/pgSQL, Triggers & Extensions):** `INSTEAD OF` view triggers, `REFERENCING OLD/NEW TABLE` transition tables, partitioned `FOR EACH ROW` triggers (`ATTACH`/`DETACH`/drop guard), PL/pgSQL SRFs (`RETURN NEXT`/`RETURN QUERY [EXECUTE]`), named (`=>`/`:=`) & `VARIADIC` arguments, `CREATE PROCEDURE`/`CALL` (`OUT`/`INOUT` + non-atomic `COMMIT`/`ROLLBACK`), strict `CREATE EXTENSION` validation, and core contrib extensions (`pgcrypto`, `citext`, `hstore`, `ltree`, `btree_gist`, `uuid-ossp`).
  - **Phase 18 (FDW, Large Objects & Two-Phase Commit):** Foreign Data Wrappers (`CREATE`/`ALTER`/`DROP FOREIGN DATA WRAPPER | SERVER | USER MAPPING | FOREIGN TABLE`, sandboxed `file_fdw`, transactional MVCC `memory_fdw`, `BGFD`), Large Objects (all 18 `lo_*` functions, multi-page MVCC storage, `pg_largeobject_metadata`/`pg_largeobject`), and Two-Phase Commit (`PREPARE TRANSACTION`/`COMMIT PREPARED`/`ROLLBACK PREPARED`, `pg_prepared_xacts`, WAL crash recovery & `BG2P` checkpoint recovery), verified against live PostgreSQL 16.16 differential oracle (`659/659` Blood tests ASAN-clean, `0` `unsafe`/FFI in 116 core files, `8.86 MiB` compacted `.a`, `1.50 MiB` gz WASM with 0 imports).
- **Also included from `v0.5.1` (Issues #2–#10):** Per-database engine state & lock isolation for concurrent in-memory databases (#2), batch DML & fast rollback/savepoints (#3), JSONB path operators (`#>`, `#>>`, `#-`) with expression-index search (#4), zero-drift long-lived servers (#8: flat `24–28 MiB` RSS & `65–67` VMAs across 3,000-test multi-DB soaks), and OLTP/durable speedups (#10: prepared plan cache, SoA secondary index heads, 256-entry CRC32C, 2-pass CLOCK buffer pool, streaming Top-K, zero-copy wire dispatch — `2.62×–2.74×` local PostgreSQL).

- **SQL, Transactions & Indexes:** Multi-schema databases, joins, CTEs (`WITH` / `WITH RECURSIVE`, data-modifying CTEs), full window frames, `LATERAL`, `ON CONFLICT`, `MERGE` (including `BY SOURCE`), `JSONB`, exact `NUMERIC`, multidimensional arrays, built-in & custom range/multirange types + `EXCLUDE`, domains, composites, `money`/`bit`/`macaddr`/geometric types, `COPY` (text/CSV/binary), `LISTEN`/`NOTIFY`, PL/pgSQL functions/procedures/SRFs & `INSTEAD OF`/transition-table/partitioned triggers, materialized views, declarative partitioning & `INHERITS`, `CREATE RULE`, cost-based planner (`ANALYZE`, `EXPLAIN ANALYZE`), true `SERIALIZABLE` (SSI) & `REPEATABLE READ`, 2PC, multi-column B-trees (`INCLUDE`), `HASH`, `BRIN`, `GIN`, `GiST`, `SP-GiST`, `IVFFlat`, and persisted `HNSW` vector indexes.
- **Storage, Security & Operations:** Out-of-core 8 KiB CRC32C slotted pages behind a bounded `shared_buffers` CLOCK pool, LZ4 TOAST compression, `work_mem` disk-spilling sorts & hash joins, `VACUUM`/autovacuum, roles & column/table/schema/function `GRANT`/`REVOKE`, Row-Level Security (`CREATE POLICY`), TLS 1.3, `SCRAM-SHA-256` / `SCRAM-SHA-256-PLUS`, live PostgreSQL 16/18 `pg_dump`/`pg_restore` (verified against PostgreSQL 18.7), multi-schema offline `bloodgres dump`/`restore --sql`, continuous WAL archiving + Point-in-Time Recovery (PITR), physical/logical streaming replication, FDWs (`file_fdw`/`memory_fdw`), and Large Objects (`lo_*`).
- **Current Limits:** No dynamically loaded third-party C shared-library extensions (11 built-in/contrib extensions ship directly in the core: `vector`, `unaccent`, `pg_trgm`, `btree_gist`, `uuid-ossp`, `citext`, `pgcrypto`, `hstore`, `ltree`, `file_fdw`, `memory_fdw`), no automatic replica failover (manual: `bloodgres serve --promote` or `Server::promote()`), and server-side `lo_import`/`lo_export` are intentionally disabled (`0A000`) for sandbox safety. Not there yet: `GROUPING SETS`, `TABLESAMPLE`, `CREATE AGGREGATE`/`OPERATOR`/`STATISTICS`, writing through simple views, and a number of functions ([full list](https://bloodgres.github.io/bloodgres/docs/wire-protocol-and-troubleshooting.html#no-phase)). If you use Bloodgres to test an app deployed to production PostgreSQL, keep at least one real PostgreSQL instance in CI for production query-plan tuning and external extensions.

See the full [Capabilities Matrix](https://bloodgres.github.io/bloodgres/roadmap.html#capabilities) and [Architecture & Comparison](https://bloodgres.github.io/bloodgres/architecture.html#choose).

---

## Quick Start

### Install `v0.7.0` (No Blood Compiler Required)

`v0.7.0` is on [GitHub Releases](https://github.com/bloodgres/bloodgres/releases/tag/v0.7.0) and the Go module proxy. **crates.io, npm, JSR, and PyPI still serve `0.5.0`**, so a plain `cargo add`, `npm install`, or `pip install` gives you that older version.

```bash
# Standalone CLI for Linux x86_64 or aarch64 (glibc 2.34+; the linux-musl one is static and runs on any Linux)
curl -LO https://github.com/bloodgres/bloodgres/releases/download/v0.7.0/bloodgres-cli-x86_64-unknown-linux-gnu-0.7.0.tar.gz
tar -xzf bloodgres-cli-x86_64-unknown-linux-gnu-0.7.0.tar.gz
export PATH="$PWD/bloodgres-cli-x86_64-unknown-linux-gnu-0.7.0/bin:$PATH"

# Rust library: the crate from the tag, the prebuilt engine from the release
curl -LO https://github.com/bloodgres/bloodgres/releases/download/v0.7.0/bloodgres-lib-x86_64-unknown-linux-gnu-0.7.0.tar.gz
tar -xzf bloodgres-lib-x86_64-unknown-linux-gnu-0.7.0.tar.gz
export BLOODGRES_PREBUILT_DIR="$PWD/bloodgres-lib-x86_64-unknown-linux-gnu"
cargo add bloodgres --git https://github.com/bloodgres/bloodgres --tag v0.7.0

# TypeScript / JavaScript / WebAssembly (Browser + OPFS, Node 18+, Deno, Edge Workers)
git clone --branch v0.7.0 https://github.com/bloodgres/bloodgres
curl -L -o bloodgres/js/dist/bloodgres.oz.wasm https://github.com/bloodgres/bloodgres/releases/download/v0.7.0/bloodgres.oz.wasm
npm install ./bloodgres/js

# Python connector (FastAPI, SQLAlchemy 2, Django, psycopg 3, asyncpg, pytest)
pip install "bloodgres @ git+https://github.com/bloodgres/bloodgres@v0.7.0#subdirectory=connectors/python"

# Go connector (pgx/v5, database/sql, GORM, sqlc)
go get github.com/bloodgres/bloodgres/connectors/go@v0.7.0
```

Official **C11** (`connectors/c`), **C++20** (`connectors/cpp`), **Java 11+ / Spring Boot** (`connectors/java`), **Kotlin** (`connectors/kotlin`), and **JS/TS ORM** (`connectors/js-frameworks`) connectors—plus recipes for **.NET, PHP, Ruby, and Elixir**—are in [`connectors/`](connectors/README.md) (Maven Central publishing for Java/Kotlin is pending). The release has native libraries for Linux (`x86_64`/`aarch64`, glibc and musl), and builds for Apple Silicon and `x86_64` Windows that a release may lack: see [the platform table](docs/PACKAGING.md).

### Prerequisites (Building From Source)
- **Blood `0.0.23`** (`~/.blood/bin/blood`)
- **Rust `1.88+`** (`cargo`, edition 2024)
- **Clang `16+`** (and optional `wasm-ld` + `wasm-opt` for WebAssembly builds)

### Build & Test

```bash
# 1. Run native Blood tests & build the compacted, prefix-verified staticlib
(cd blood && blood test .)
./scripts/build-native.sh

# 2. Run Rust/Tokio integration tests & live PG-16 comparison benchmarks
cargo test --release -- --nocapture --test-threads=1

# Optional: build the freestanding zero-import WebAssembly module
./scripts/build-wasm.sh
```

### Usage via Standalone CLI (`bloodgres`)

```bash
# Ephemeral in-memory PostgreSQL v3.0 server (0700 Unix socket + authenticated loopback TCP)
bloodgres serve --memory --db app --ready-file /tmp/bg.env

# Durable server, checksummed snapshots, SQL dumps, and PITR restore
bloodgres serve --dir ./data --db app --archive-dir ./wal-archive
bloodgres snapshot --dir ./data --out backup.bgimg && bloodgres verify backup.bgimg
bloodgres dump --dir ./data --db app > dump.sql
```

### Usage in Laravel for Rust (`0.5.0+`)

```rust
// In-memory (sub-millisecond startup & COW test branching for #[laravel::test])
use bloodgres::Server;
let server = Server::in_memory()?;
let url = server.url("app"); // 0700 Unix socket on Linux/macOS, auth-protected loopback TCP on Windows

// Persistent + multi-process shared directory (web server + queue worker + Artisan CLI)
let handle = bloodgres::shared("storage/bloodgres")?;
let url = handle.url("app");
```

### Usage in TypeScript / JavaScript (`npm` & `JSR` — `@bloodgres/bloodgres`)

```ts
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create(); // ~1.59 MiB gz zero-import WASM (~19 ms cold start, 11–14 µs PK lookup!)
db.exec(`
  CREATE EXTENSION IF NOT EXISTS vector;
  CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, title TEXT, embedding vector(4));
  CREATE INDEX docs_emb ON docs USING hnsw (embedding vector_cosine_ops);
`);
db.query("INSERT INTO docs (title, embedding) VALUES ($1, $2::vector)", ["Napa", "[1,0,0,0]"]);
const hits = db.query("SELECT title FROM docs ORDER BY embedding <=> $1::vector LIMIT 5", ["[0.9,0.1,0,0]"]);

// Multi-session concurrency (FOR UPDATE SKIP LOCKED), COW branching & CRC32C image persistence:
const s2 = db.openSession();
const snap = db.snapshot();
const branch = db.branch(snap);
const bytes = db.dumpImage(); // Save to OPFS / IndexedDB / fs; restore with Bloodgres.fromImage(bytes)
```

See [docs/PACKAGING.md](docs/PACKAGING.md) for what each registry has, the prebuilt native libraries, platform support matrix, and CI release packaging.

---

## Repository Structure

```text
bloodgres/
├── blood/
│   ├── workspace.blood              # Pinned Blood 0.0.23 workspace
│   └── pkg/
│       ├── bloodgres/               # Pure-Blood core (0 unsafe, 0 FFI)
│       ├── bloodgres_cabi/          # Native @export("bloodgres_*") C ABI (--rt-prefix bloodgres)
│       └── bloodgres_wasm/          # Freestanding zero-import wasm32-unknown ABI
├── crates/
│   ├── bloodgres-sys/               # Raw C-ABI bindings + prebuilt/offline/from-source build.rs
│   └── bloodgres/                   # Safe Rust API, UDS/TCP PG v3.0 server, flock owner, pure-std `bloodgres` CLI
├── js/                              # @bloodgres/bloodgres (npm & JSR, Node 18+ / Deno / Browser + OPFS)
├── connectors/                      # C11, C++20, Python (FastAPI/SQLAlchemy/Django), Java/Spring, Kotlin, Go, JS frameworks
├── site/                            # GitHub Pages site, reference docs (`site/src/docs/`), `llms.txt` (`node site/build.mjs`)
├── assets/                          # Dot-matrix logo & lockup SVGs (`logo.svg`, `logo-mark.svg`, `logo-lockup.svg`)
├── scripts/                         # build-native.sh, build-wasm.sh, package-prebuilt.sh, test-connectors.sh
├── docs/PACKAGING.md                # Cargo prebuilt distribution, CI matrix & WASM packaging guide
├── corpus/
│   └── laravel_050_ai_corpus.sql    # Frozen SQL corpus captured from Laravel Rust 0.5.0 + AI SDK
├── AGENT.md                         # Engineering handbook & Blood 0.0.23 laws for agents/contributors
└── REVIEW.md                        # Adversarial review, ACID, security & density checklist
```

---

## Roadmap

- [x] **Phase 0:** Blood `0.0.23` staticlib (`--rt-prefix bloodgres`), trap containment, PG v3.0 binary wire + OID-0 inference, `pgvector` `<=>`, transactional DDL rollback, `SKIP LOCKED`, `READ COMMITTED` lock-wait recheck, COW snapshots, and unmodified Laravel Rust 0.5.0 + AI SDK (43/43 queries) verification.
- [x] **Phase 1:** Full joins, CTEs (`WITH` / `WITH RECURSIVE`), aggregates/`GROUP BY`/`HAVING`, `ON CONFLICT DO UPDATE`, real MVCC `pg_catalog` & Laravel `refresh_database()` / `drop_all` (`POSTGRES_OBJECTS`), exact base-10000 binary `NUMERIC` & 1-D arrays, `JSONB` operators & `jsonb_set`, full-text search (`to_tsvector`/`ts_rank`), secondary B-tree indexes, in-engine HNSW vector index, and `40P01` deadlock detection.
- [x] **Phase 2:** Durable 2-file storage (`db.bg` + `wal.bg`) over `std.sys.Fs`, CRC32C v2 salted redo WAL replay & atomic checkpointing, 708 simulated power-cut crash tests, authenticated loopback TCP, and multi-process `flock` directory ownership (`bloodgres::shared`).
- [x] **Phase 3:** O(1) MVCC visibility watermark, O(touched-tables) rollback/savepoints, prepared-statement PK fast path (`24.9 µs` UDS p50 / `0.52 µs` in-engine), zero-alloc HNSW layer search, −97 KB `.text` code-density trim, and reproducible live head-to-head duel (`examples/bench_vs_pg16.rs`) vs. PostgreSQL 16.16 + `pgvector 0.6.0`.
- [x] **Phase 4:** Zero-Blood Cargo prebuilt distribution (`crates/bloodgres-sys/build.rs`, `DOCS_RS` & musl verified), GitHub Actions CI & release workflows, and freestanding zero-import WASM (`@bloodgres/bloodgres` for npm & JSR, verified on Node 18 & Deno).
- [x] **Phase 5:** Leader/follower WAL group commit & 1 MiB WAL preallocation (durable `SKIP LOCKED` queue `1,273 jobs/s` and single durable commit `3.36 ms` beating PG 16.16; 1,290 simulated power-cut crashes), full foreign-key enforcement (`CASCADE`/`RESTRICT`/`SET NULL [(cols)]`), `DEFERRABLE` + `SET CONSTRAINTS`, partial & expression unique indexes + `NULLS NOT DISTINCT` + partial `ON CONFLICT WHERE`, custom session/tx GUCs, `COMMIT AND CHAIN`, savepoint lock release, `INTERVAL` + 73 IANA time zones + `AT TIME ZONE`/`EXTRACT`/`date_trunc`/`to_char`, POSIX regex (`~`/`regexp_replace`), Unicode case-folding + `unaccent` + `pg_trgm` (`similarity`) + Portuguese FTS, JSONB `-`/`||`/`jsonb_build_object`/`jsonb_path_query_array`, typed arrays, and table-free `DEFAULT` expressions.
- [x] **Phase 6:** Full `LANGUAGE sql` & `LANGUAGE plpgsql` stored functions (including `RETURNS TABLE` / `RETURNS SETOF` implicitly `LATERAL` SRFs in `FROM`), `DO $$` blocks, `BEFORE`/`AFTER` row & statement & `DEFERRABLE CONSTRAINT` triggers, `GENERATED ALWAYS AS (...) STORED`, `nextval`/`setval`/`txid_current`/`hashtext`/live `clock_timestamp()`/subtransaction `SAVEPOINT` `xmin`, `UPDATE ... FROM`, `DELETE ... USING`, data-modifying `WITH` CTEs, row constructors & tuple comparisons, `LATERAL` & built-in SRFs (`generate_series`, multi-arg `unnest`, `jsonb_array_elements[_text]`, `WITH ORDINALITY`), window functions, 4-mode row locks (`KEY SHARE`/`SHARE`/`NO KEY UPDATE`/`UPDATE`) + multi-table `FOR UPDATE OF` + locking subqueries, `jsonb_agg`/`row_to_json`/`to_jsonb(rel)`/`jsonb_populate_record` + `(expr).*`, `JOIN ... USING`, `EXPLAIN [ANALYZE]`, `query_to_xml`/`xpath`, `COMMENT ON`, PG 16+ numeric literal underscores, seeded hash joins & single-table `WHERE` pushdown, standalone `serve_bloodgres` example, and full **100% ActaZ Laravel Rust 0.5.0 crucible pass** (176/176 migrations, 3,114/3,114 DB integration tests).
- [x] **Phase 7:** Real wall-clock `statement_timeout` (`57014`) & `lock_timeout` (`55P03`), lock-free `CancelRequest` (`80877102`) + `BackendKeyData` + fast `SIGTERM` cancel-all, O(1) hash-chain row-lock indexing, `Engine::dump_image`/`from_image`/`restore_image_to_dir[_force]`, pure-std `bloodgres` CLI (`serve`/`snapshot`/`restore`/`verify`), dual-slot CRC32C browser OPFS persistence (`@bloodgres/bloodgres/opfs`), and full Opus 5.6 adversarial audit fixes (296/296 Blood+ASAN, 48/48 Rust, 32/32 Node, 33/33 Deno, `deno publish --dry-run` clean).
- [x] **Phase 8:** Official multi-language & backend framework connectors under `connectors/` (in-process C-ABI + PG v3.0 wire, adversarially audited & live-verified): **C11** (`connectors/c/`, 10/10 live checks + ASan/UBSan), **C++20** (`connectors/cpp/`, 8/8 + CMake/CTest), **Python** (`connectors/python/` — FastAPI, SQLAlchemy 2, Django, `psycopg 3`, `asyncpg`, pytest, 14/14 live tests), **Java 11+ & Spring Boot** (`connectors/java/`, 10/10 live tests), **Kotlin** (`connectors/kotlin/` — Ktor, Exposed, Spring Boot, JUnit 5), **Go 1.22+** (`connectors/go/` — `pgx/v5`, `database/sql`, GORM, sqlc, Gin/Echo/Fiber), **JS/TS Frameworks** (`connectors/js-frameworks/` — Prisma, Drizzle, NestJS, TypeORM, 8/8 live Node PG-wire tests), plus polyglot guides for **.NET** (Npgsql/EF Core), **PHP** (Laravel/`pdo_pgsql`), **Ruby** (Rails/ActiveRecord), and **Elixir** (Phoenix/Ecto).
- [x] **Phase 9:** Cost-based query optimizer (`ANALYZE` / `pg_statistic` / `pg_stats` / `pg_class.reltuples`, costed `EXPLAIN` & `EXPLAIN (FORMAT JSON)`, cost-based join ordering & index selection), multi-column B-tree prefix/range/`IN`/ordered (`ASC`/`DESC` `LIMIT`)/index-only scans, GIN inverted indexes (`jsonb_ops`, `jsonb_path_ops`, `tsvector_ops`, `array_ops`, `gin_trgm_ops`), backwards-compatible persisted HNSW graphs (`"BGHS"` trailer — 14.5×–24.5× faster HNSW warm restart), and 8-wide unrolled top-K unindexed vector scans (**`0.220 ms` vs PG 16 `0.390 ms` — 1.77× faster than PG 16**, flipping the previous 3.19× deficit; 332/332 Blood+ASAN, 48/48 Rust, 32/32 Node, 33/33 Deno, 0 unsafe/FFI in 49 core files).
- [x] **Phase 10:** `COPY ... FROM/TO STDIN/STDOUT` (text, CSV, binary `PGCOPY` — 200K durable rows in 0.66s), transactional `LISTEN`/`NOTIFY`/`UNLISTEN`/`pg_notify` with real-time async `NotificationResponse ('A')` over Rust UDS/TCP (`20ms` idle poll + `write_all_checked` stall guard) and JS/WASM `onNotification`/`pollNotifications`, true `SERIALIZABLE` (SSI rw-conflict tracking, 0 violations across 9,000 randomized 3-tx histories) & `REPEATABLE READ` `40001`, `MERGE INTO` (full MVCC EPQ + triggers), `MATERIALIZED VIEW` (`REFRESH [CONCURRENTLY]`, `pg_matviews`), built-in range types (`int4range`/`int8range`/`numrange`/`daterange`/`tstzrange`) + `EXCLUDE USING` (`23P01`) + `inet`/`cidr`, PL/pgSQL cursors/`OUT`/`INOUT`/`VARIADIC`/`FOREACH`, and CI connector runner (`scripts/test-connectors.sh`) — all 42 Phase 10A+10B and 8 Phase 10C+10D audit findings fixed (`388/388` Blood+ASAN, `57/57` Rust, `40/40` Node, `42/42` Deno, 5/5 live connector suites, `0 unsafe/FFI` in 56 core files).
- [x] **Phase 11:** Full role & privilege system (`CREATE`/`ALTER`/`DROP ROLE|USER`, `GRANT`/`REVOKE` table/sequence/schema/function & role membership, `SET [LOCAL] ROLE` / `SESSION AUTHORIZATION`, `has_*_privilege`/`pg_has_role`, `pg_roles`/`pg_authid`/`pg_auth_members`), real RFC 5802/7677 `SCRAM-SHA-256` & RFC 5929 `SCRAM-SHA-256-PLUS` + TLS 1.3 (`SSLRequest` → `'S'`, `rustls`, `--auth`/`--tls-cert`/`--tls-key`/`--require-tls`), Row-Level Security (`CREATE`/`ALTER`/`DROP POLICY`, `PERMISSIVE` + `RESTRICTIVE`, `ENABLE`/`FORCE ROW LEVEL SECURITY`, `pg_policies`, enforced across `SELECT`/`INSERT`/`UPDATE`/`DELETE`/`ON CONFLICT`/`MERGE`/`COPY` & partitioned tables), `SECURITY DEFINER` / `SECURITY INVOKER` functions, declarative table partitioning (`RANGE`/`LIST`/`HASH`/sub-partitioning, `ATTACH`/`DETACH`, cross-partition `UPDATE`, `EXPLAIN` `Append` pruning, `pg_inherits`/`pg_partitioned_table`), `pg_stat_*` observability views (`pg_stat_user_tables`, `pg_stat_user_indexes`, `pg_stat_activity`, `pg_stat_database`, `pg_stat_reset()`), and full Opus 5.6 + Neon XHigh cross-model audits (all 71 findings closed: `457/457` Blood+ASAN, `84/84` Rust incl. live TLS 1.3 + `SCRAM-SHA-256-PLUS` + RLS×Partitions, `43/43` Node, `45/45` Deno, 5/5 live connectors, `0 unsafe/FFI` in 60 core files).
- [x] **Phase 12:** Out-of-core 8 KiB CRC32C slotted-page & clustered-PK B-tree disk storage (`pages.bg` `"BGPG0001"` v1) with bounded-RAM CLOCK buffer pool (`shared_buffers`, `pg_statio_user_tables`/`pg_statio_all_tables`), pure-Blood LZ4-block TOAST compression (`toast_tuple_target`, `pg_column_size`, inline LZ4 for `:memory:`/WASM + out-of-line `toast.bg` `"BGTS0001"` v1), `work_mem`-driven disk-spilling external merge-sorts (`ORDER BY`/`DISTINCT`/`GROUP BY`/`CREATE INDEX`) & Grace partitioned hash joins (`EXPLAIN ANALYZE` disk telemetry, `defer` + startup spill cleanup), incremental micro-batch checkpointing & MVCC `VACUUM [FULL] [ANALYZE]` / `autovacuum`, and ELF `.rodata` staticlib compaction (`-2.2 MB`, `8.32 MB` compacted `.a`) — all 45 audit findings fixed (`503/503` Blood+ASAN, `87/87` Rust, `44/44` Node, `46/46` Deno, 5/5 live connector suites, `0 unsafe/FFI` in 66 core files).
- [x] **Phase 13 (`v0.5.0`):** Continuous WAL v3 archiving (`<timeline>-<first>-<last>.bgwal`) & Point-in-Time Recovery (`PitrTarget::{Latest, Xid, TimestampUs}`, inclusive/exclusive, timeline bumps, atomic sibling CLI staging), physical & logical streaming replication over PG v3 Streaming Replication wire protocol (`replication=true|database`, `IDENTIFY_SYSTEM`, `TIMELINE_HISTORY`, `CREATE/DROP_REPLICATION_SLOT`, `START_REPLICATION` physical & logical, `CopyBoth`/`XLogData`/keepalive `'k'`/status `'r'`, fail-closed TLS & mutual-auth SCRAM `walrecv`, standby read-only `25006` + `Server::promote()`, logical CDC slots `test_decoding` & `pgoutput`, `pg_replication_slots` & `pg_stat_replication`), full PostgreSQL 16 `pg_dump` (plain, `-s`, `-a`, `-t`/`-T`/`-n`, `-Fc`) & `pg_restore --exit-on-error` catalog/wire parity (40+ `pg_catalog` tables, persistent `COMMENT ON` + `"BGCM"` section, real `LOCK TABLE` 8-mode conflict matrix, SQL `PREPARE`/`EXECUTE`/`DEALLOCATE`/`DISCARD ALL`, `ALTER SEQUENCE ... OWNED BY`), pure-`std` `bloodgres dump` / `restore --sql` / `restore --wal-archive --pitr-xid|--pitr-time` / `serve --archive-dir|--replica-of` CLI, 82-query live PostgreSQL 16.16 differential oracle & Jepsen `SERIALIZABLE` bank/Elle soak (caught & fixed P0 ACID G1a bug), and full adversarial audits (`522/522` Blood+ASAN, `108/108` Rust, `45/45` Node, `47/47` Deno, 5/5 live connectors, `8.87 MB` `.a`, `1,015 KiB` gz WASM, `0 unsafe/FFI` in 71 core files) — ships as **`v0.5.0`**.
- [x] **Phase 14 (`v0.6.0`):** Multi-schema databases (`CREATE`/`ALTER`/`DROP SCHEMA`, `search_path`, per-schema privileges), column-level `GRANT`/`REVOKE`, `ALTER ROLE`/`DATABASE ... SET`, and remaining DDL (`CREATE TABLE ... LIKE`, `ALTER COLUMN ... TYPE ... USING`, `ALTER TYPE ... ADD VALUE BEFORE/AFTER`, full sequence options `INCREMENT`/`MINVALUE`/`MAXVALUE`/`CYCLE`, table `INHERITS`, and persistent `CREATE RULE` `"BGRL"`).
- [x] **Phase 15 (`v0.6.0`):** SQL query, window & expression parity — window frame clauses (`ROWS`/`RANGE`/`GROUPS BETWEEN`) & named `WINDOW` clauses, `NATURAL JOIN` & parenthesized join trees, multi-column `UPDATE ... SET (a, b) = (...)`, `MERGE ... WHEN NOT MATCHED BY SOURCE`, `BETWEEN SYMMETRIC`, multidimensional arrays & array slices, numeric `to_char`, and regex backreferences & lookarounds.
- [x] **Phase 16 (`v0.6.0`):** Types, collations & index methods — composite types (`CREATE TYPE ... AS (...)`), `CREATE DOMAIN`, custom ranges & multiranges, `money`/`bit`/`varbit`/`macaddr`/`macaddr8`/geometric types; `CREATE`/`DROP COLLATION` (`"BGCL"`) + `COLLATE` + `text_pattern_ops` + 10 FTS configurations (9 languages and `simple`); `HASH`, `BRIN`, `GiST`, `SP-GiST`, `IVFFlat`, and `INCLUDE` covering index columns.
- [x] **Phase 17 (`v0.6.0`):** PL/pgSQL, triggers & extensions — `INSTEAD OF` triggers on views, `REFERENCING` transition tables, `FOR EACH ROW` triggers on partitioned tables, PL/pgSQL set-returning functions (`RETURN NEXT`/`RETURN QUERY [EXECUTE]`), named function arguments (`fn(a => 1)`), `CREATE PROCEDURE`/`CALL` (`OUT`/`INOUT` + non-atomic `COMMIT`/`ROLLBACK`), strict `CREATE EXTENSION` validation, and core contrib extensions (`pgcrypto`, `citext`, `hstore`, `ltree`, `btree_gist`, `uuid-ossp`).
- [x] **Phase 18 (`v0.6.0`):** Foreign Data Wrappers (`CREATE`/`ALTER`/`DROP FOREIGN DATA WRAPPER | SERVER | USER MAPPING | FOREIGN TABLE`, sandboxed `file_fdw`, transactional MVCC `memory_fdw`, `"BGFD"`), Large Objects (all 18 `lo_*` functions, multi-page MVCC storage), two-phase commit (`PREPARE TRANSACTION`/`COMMIT PREPARED`/`ROLLBACK PREPARED`, `pg_prepared_xacts`, WAL crash & `"BG2P"` checkpoint recovery), and live PostgreSQL 16.16 differential parity across Phases 14–18 — ships as **`v0.6.0`**.
- [x] **`v0.6.1` (Issues #11–#14 & PostgreSQL 18.7 Verification):** Enforced DDL privileges on `CREATE SCHEMA`, `CREATE EXTENSION` (all extensions), FDWs/servers/user mappings/foreign tables, and `pg_user_mappings.umoptions` masking (#11); full PostgreSQL ARE bracket-expression escapes & POSIX classes `cntrl`/`graph`/`print`/`ascii`/`word`/`blank` (#12); full multi-schema `bloodgres dump` & `restore --sql` (#13); SQL-standard `POSITION(substring IN string)` & `pg_catalog.position` (#14); and live **PostgreSQL 18.7** differential oracle + `pg_dump`/`pg_restore` verification (`pg_class.relallvisible`/`relallfrozen`, `pg_database.datlocale`; `672/672` Blood+ASAN, `142/142` Rust release, `45/45` Node, `47/47` Deno, `0 unsafe`/FFI in `119` core files, `8.88 MiB` `.a` / `3.67 MiB` `.text`, `1.50 MiB` gz WASM).
- [x] **`v0.6.2` (Issues #15–#24 — Security, Stability, Durability, Performance & Binary Size):** Ordered-set aggregates `percentile_cont`/`percentile_disc`/`mode` (#15), all 8 `pg_*_size` / `pg_size_pretty` / `pg_size_bytes` functions (#16), PostgreSQL 18 `CREATE SCHEMA` DB-owner/grant auth + extended `search_path` + dotted/cased schemas (#17), P0 trap/DoS elimination (#18), comprehensive auth/CVE-2018-1058/GUC/view-RLS/LO/2PC/FDW/CSPRNG hardening (#19), wire framing + `PortalSuspended` + Phase 16–18 JS/wire codecs (#20), `TEMP`/`UNLOGGED`/`ONLY`/cascade/read-only/DDL-rollback/deadlock fixes (#21), group-commit 2PC + PITR/restore/standby `--promote` + CDC `>4096` + active slots + FFI/OPFS/connector fixes (#22), 5,080× GIN fix + `-2.77 MB` staticlib (`6.24 MiB`) + `1.55 MiB` gz WASM + `8.13 MiB` stripped CLI (#23), and SHA-pinned CI + MIT `LICENSE` (#24) — verified with `745/745` Blood tests (`0 unsafe`/FFI in `124` core files), `197/197` Rust release tests (3/3 live **PostgreSQL 18.7** oracles), `61/61` Node, `63/63` Deno, and `5/5` live connector suites. See [`ROADMAP.md`](ROADMAP.md) for Milestones `v0.6.3`, `v0.7.0`, and `v1.0.0`.
- [x] **`v0.7.0` (Issues #25–#38 — PostgreSQL 18 behaviour, ORMs and migration tools):** what is listed under [What Ships](#what-ships-in-v070-and-current-limits) — verified with `1019/1019` Blood tests, `206/206` Rust release tests with live PostgreSQL 18.7, `61/61` Node, `63/63` Deno, `6.38 MiB` `.a`, and `1.59 MiB` gz WASM. What is left of these issues is in [`ROADMAP.md`](ROADMAP.md).

## License

MIT
