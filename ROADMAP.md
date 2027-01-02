# Bloodgres Roadmap (`v0.7.0` → `v1.0.0`)

All 19 foundational roadmap phases (Phases 0–18) shipped through **`v0.6.1`** (`dd14041`). Following a 100-agent differential audit of Bloodgres `0.6.1` against live **PostgreSQL `18.7`**, this roadmap sequences every open issue, security/stability fix, silent semantic divergence, performance/memory/size optimization, ORM compatibility upgrade, and PostgreSQL 17/18 flagship feature into three concrete milestones leading to **`v1.0.0`**.

All tracking issues and milestones live on GitHub:
- **Milestones:** [`v0.6.2`](https://github.com/bloodgres/bloodgres/milestone/1) · [`v0.6.3`](https://github.com/bloodgres/bloodgres/milestone/2) · [`v0.7.0`](https://github.com/bloodgres/bloodgres/milestone/3)
- **Verification Oracle:** Every release is verified live against **PostgreSQL 18** (`pgvector/pgvector:pg18`), never PostgreSQL 16.

---

## Milestone 1: `v0.6.2` — Security, Stability, Durability & Open Issues `#15`–`#17` (Shipped)

**Goal:** Close all three user-reported open issues (`#15`, `#16`, `#17`), eliminate all P0 server traps/crashes, privilege/auth bypasses, silent data-corruption/durability defects, and land the highest-ROI low-risk performance & binary/WASM size wins.

*Verified on `v0.6.2`: `745/745` Blood core tests (`0 unsafe`/FFI in `124` files), `197/197` Rust release tests (including 3/3 live **PostgreSQL 18.7** differential oracles & `pg_dump`/`pg_restore`), `61/61` Node + `63/63` Deno WASM tests, `5/5` live connector suites, `6.24 MiB` compacted `libbloodgres.a` (`-2.77 MB`), `1.55 MiB` gzipped zero-import WASM, and `8.13 MiB` stripped CLI.*

| Issue | Area | Scope & Deliverables | Priority |
|---|---|---|---|
| [#15](https://github.com/bloodgres/bloodgres/issues/15) | SQL Aggregates | `percentile_cont`, `percentile_disc`, `mode` with `WITHIN GROUP (ORDER BY ...)`, `FILTER`, `GROUP BY` + `query.blood:470` parser fix | P1 |
| [#16](https://github.com/bloodgres/bloodgres/issues/16) | Admin Functions | `pg_database_size(name \| oid)` + `pg_relation_size`, `pg_table_size`, `pg_total_relation_size`, `pg_indexes_size`, `pg_tablespace_size`, `pg_size_pretty`, `pg_size_bytes` | P1 |
| [#17](https://github.com/bloodgres/bloodgres/issues/17) | Schemas & DDL | Fix `CREATE SCHEMA` authorization (`ddl.blood:1071`), `ALTER DATABASE OWNER TO`, extended-query `search_path` (`wire.blood`), case-sensitive `DROP SCHEMA`, dotted schemas & inline schema elements | P0 |
| [#18](https://github.com/bloodgres/bloodgres/issues/18) | Core Stability / DoS | Eliminate all P0 Blood traps & `SIGABRT`s: `X'é'`/`B'é'`/`'é'::bit` `utf8_boundary`, extended `DISCARD ALL`, `ARRAY(SELECT)` JOIN/GIN/slice traps, unary & `ON SELECT` rule recursion depth, `replace()`/`||`/`string_agg()` OOM cap, crafted `BGFD`/`BG2P` `Vec.with_capacity`, `knn_input_rows`/multirange traps, window/SRF inside aggregates, WASM PL/pgSQL shadow-stack frames | P0 |
| [#19](https://github.com/bloodgres/bloodgres/issues/19) | Security & Auth | Fix missing/unknown `user` superuser escalation, `--user`/cleartext/SCRAM auth & `postgres NOLOGIN`, `NOCREATEDB` DB auto-create, unprivileged `ALTER DATABASE SET` & `SET` GUC contexts, CVE-2018-1058 (`PUBLIC` on `public`), unprivileged `INHERITS`, view RLS/search_path, schema `USAGE`/`CREATE` & `LOCK TABLE`, LO read bypass, 2PC `current_user` auth, `TAG_TOAST_PTR` WAL leak, FDW/C11 symlink escapes, OS CSPRNG, `tls.rs` & `CANCEL_HEADROOM` hardening | P0 |
| [#20](https://github.com/bloodgres/bloodgres/issues/20) | Wire & Binary Codecs | Reject wire `\x00` truncation & invalid UTF-8 (`08P01`/`22021`); implement `Execute(max_rows)` + `PortalSuspended` (fix `N×` DML duplication); flush `ErrorResponse` on `FEED_TERMINATED`; fix `int2`/`int4` overflow sign-flip, `multirange[]`, `composite[]`, `cidr`/`inet`, `macaddr`, enum binary bind/sort, `citext`/`hstore` `\x00`, mixed-depth `||`, `array_agg` OID, `pg_type.typsend`/`typreceive`, and `@bloodgres/bloodgres` `js/src/wire.ts` 16+ Phase 16–18 decoders | P0 |
| [#21](https://github.com/bloodgres/bloodgres/issues/21) | SQL, DML & DDL | Fix `tableoid` `FROM`/`USING` offset corruption, `ON UPDATE CASCADE` double-cascade, `INHERITS`/`DO INSTEAD` `FROM`/`USING`, `ONLY` on partitioned tables, `SELECT *` view column shift, 4 `READ ONLY` bypasses, session-scoped `TEMP` & non-persistent `UNLOGGED` tables, `PK DROP NOT NULL`, DDL/WAL/rollback bricking (`ALTER TYPE`, `ATTACH PARTITION`, `DROP SCHEMA/DOMAIN CASCADE`, `ALTER SCHEMA RENAME`, `DROP COLLATION`, locks, sequences, `DROP DATABASE`), NaN `circle`/`line`, depth `>64` JSONB, nested `CALL` atomicity & multi-holder deadlocks | P0 |
| [#22](https://github.com/bloodgres/bloodgres/issues/22) | Storage, Repl, FFI & OPFS | Route 2PC through group-commit WAL + fix 2PC TOAST/standby/snapshot/SSI/cluster `DROP DB`; fix LO `OP_SEQ_ADVANCE`/locks/OID wrap; run `pitr_archive_current_wal()` before `toast_prune()`; harden archive/restore/WAL/standby checks; fix logical CDC `>4096` rows/tx deadlock & loss; fix paged-table PK range scan dropping overlay rows; fix BRIN MVCC & `btree_gist` `NaN`/`Infinity`; fix `pg_dump` FDW/LO/`SECURITY DEFINER`/`format_type`; fix Rust `thread_local!` drop `SIGABRT` & `SharedHandle::close`; fix OPFS dual-slot/0-byte & WASM `snapshot.free()`; fix connector `COPY FROM STDIN` hang | P0 |
| [#23](https://github.com/bloodgres/bloodgres/issues/23) | Perf & Binary/WASM Size | Fix 5,080× autocommit GIN rebuild storm (`sidx_held_count`), permanent plan-cache disable (`t.altered_xid`), `-3.77 MB` ELF compaction (`scripts/build-native.sh`), `-196 KB gz` WASM pipeline (`scripts/build-wasm.sh`), and `-2.08 MB` stripped release CLI (`Cargo.toml`) | P0 |
| [#24](https://github.com/bloodgres/bloodgres/issues/24) | CI Supply Chain & Packaging | Pin CI Actions to commit SHAs & verify Blood release tarballs with SHA-256; fix `github-packages.yml`; add MIT `LICENSE`; fix `connectors/python/pyproject.toml` (`setuptools>=68`), C11 header C++ compile, and C++ Windows `.dll.lib` | P0 |

---

## `v0.7.0` — What Shipped

`v0.7.0` holds the work of both milestones below: `v0.6.3` was not released on its own.

*Verified on `v0.7.0`: `@BT@/@BT@` Blood tests (`0 unsafe`/FFI in `@FILES@` files), `@RT@/@RT@` Rust release tests with live **PostgreSQL 18.7**, `@NT@/@NT@` Node + `@DT@/@DT@` Deno WASM tests, `@CT@` live connector suites, `@AM@ MiB` `libbloodgres.a`, `@WM@ MiB` gzipped zero-import WASM, and `@CM@ MiB` stripped CLI.*

**Left over from these issues:**

- **#29:** `jsonb` is still kept as text, without a binary form in memory. A join still copies the rows that match. An `INSERT` with many `VALUES` reads rows of plain literals directly, but compiles the whole list if one value is an expression or a parameter.
- **#31:** some large functions of the engine are not split yet. The limits of `v1.0.0` for its size (below) are not reached.
- **#34:** `pg_describe_object`, `ts_token_type` and a few other catalog functions are missing: see [the list](https://bloodgres.github.io/bloodgres/docs/functions-and-aggregates.html).
- **Not in any issue:** [features that PostgreSQL has and Bloodgres has not](https://bloodgres.github.io/bloodgres/docs/wire-protocol-and-troubleshooting.html#no-phase), such as `GROUPING SETS`, `TABLESAMPLE` and `CREATE AGGREGATE`.

**Upgrade from `v0.6.2`:** the directory opens as it is. Columns declared `char(n)` there keep the old type `"char"` until `ALTER TABLE t ALTER COLUMN c TYPE char(n)`.

---

## Milestone 2: `v0.6.3` — Silent P1 Semantic Parity, Planner/Memory Wins & CI Hardening (Shipped with `v0.7.0`)

**Goal:** Eliminate silent semantic divergences where Bloodgres returns `OK` with different results from PostgreSQL 18.7, close the remaining planner/memory performance cliffs, gate every PR on live PostgreSQL 18 differential CI, and achieve 100% docs/snippet accuracy.

| Issue | Area | Scope & Deliverables | Priority |
|---|---|---|---|
| [#25](https://github.com/bloodgres/bloodgres/issues/25) | Temporal & Timezones | Enforce `SET timezone` across display/`::timestamp`/`to_char`/`EXTRACT`/2-arg `date_trunc`; fix DST fall-back +1h jump; preserve `timetz`; fix `Val.Timestamp` erasure (`TIME '24:00:00'`), finite-to-`infinity` & `DATE 'infinity' - DATE` | P1 |
| [#26](https://github.com/bloodgres/bloodgres/issues/26) | Core Types & Collations | `bpchar` (`OID 1042`) padding/comparison; raw-byte `bytea` ops & `md5(bytea)`; UTF-8 codepoint `trim`; `decode(..., 'base64')` & `convert_from`/`to`; `pgcrypto` `$2x$` & `hstore` first-wins; `ALTER COLUMN COLLATE`, `>8`-col index collations, `PG_UNICODE_FAST`, nondeterministic string funcs | P1 |
| [#27](https://github.com/bloodgres/bloodgres/issues/27) | SQL, Sequences & Indexes | Empty-left `UNION`, `DISTINCT ON (n)`, `i10_ExistsTest` nondet collation, `IVFFlat` `vector_ip_ops` 0-row bug, `SET comp.field`, `COMMIT`/`ROLLBACK` trailing tokens, `MERGE RETURNING *`, `CONSTRAINT nn NOT NULL` hijack, plain `INT PK` auto-increment, `pg_trgm.similarity_threshold`, `DEALLOCATE ALL`, `COMMENT ON DATABASE` leak, synthetic OID collisions, GiST KNN & `VACUUM`/`ANALYZE` locks/sampling | P1 |
| [#28](https://github.com/bloodgres/bloodgres/issues/28) | PL/pgSQL & Triggers | Transition tables on partitions / nested triggers / FK `CASCADE`; single-eval `CASE expr`; qualified vars & `%TYPE`/`%ROWTYPE`; overload resolution ties (`42725`); `SET`/`SET LOCAL` across `CALL` `COMMIT`; `$1.col` & read-only `EXECUTE` in SRFs | P1 |
| [#29](https://github.com/bloodgres/bloodgres/issues/29) | Planner & Executor Perf | Paged-table fast paths + persistent `pages.bg` FD (`2,013×` Top-10 fix); `NUMERIC`/`FLOAT8` hash join (`1,127×`); `LEFT JOIN` inner reordering (`251×`); generalized semi/anti-join decorrelation (`184×`); non-superuser Issue #10 fast paths & JSONB/array plan cache; `ROLLBACK` `stale` fix, incremental checkpoint, `O(1)` random-PK `INSERT`, batch `VALUES`, unchanged-index skip, expr `ORDER BY` (`139×`), FTS `:*` prefix (`80.8×`), binary `Val.Jsonb` (`10×`), accurate `EXPLAIN` | P1 |
| [#30](https://github.com/bloodgres/bloodgres/issues/30) | Memory & Disk Bloat | Stream `>64 MiB` wire responses (remove abrupt session kill); compact `toast.bg` & `pages.bg` on `VACUUM`/`DROP`; call `trim_heap()` (`60–240 MiB` RSS recovery); stream external `work_mem` sorts & `COPY FROM STDIN`; lazy `st.wal_ring`; reap idle worker VMAs | P1 |
| [#31](https://github.com/bloodgres/bloodgres/issues/31) | CI, Packaging & Density | Run all 7 live PG 18 differential & `pg_dump`/`pg_restore` tests in CI; wire Java/Go/Kotlin tests in CI; reconcile `bloodgres-sys` crates.io deps; Linux glibc 2.27 / musl CLI; source-level Blood `.text`/WASM density (`${...}` helpers, monolith splits, struct boxing for macOS 10 MiB headroom) | P1 |
| [#32](https://github.com/bloodgres/bloodgres/issues/32) | Website & Reference Docs | Fix all 20 doc/snippet mismatches (`en_US.UTF-8` default collation, `NATURAL JOIN` output, `timeseries-schema.sql`, Rust/Go snippets, outdated "unsupported" claims, `--user`/`--extension`, packaging/size numbers) | P1 |

---

## Milestone 3: `v0.7.0` — Full ORM Ecosystem & PostgreSQL 17/18 Flagship Parity (Shipped)

**Goal:** Deliver drop-in introspection compatibility across Python, Rust, JS/TS, Java, Ruby, and Elixir ORMs/migration tools, plus PostgreSQL 17 & 18 flagship SQL features.

| Issue | Area | Scope & Deliverables | Priority |
|---|---|---|---|
| [#33](https://github.com/bloodgres/bloodgres/issues/33) | Unified GUC Registry | Single-source GUC table powering `pg_settings`, `SHOW ALL`, `SHOW server_version_num`, startup `ParameterStatus`, and real enforcement (`session_replication_role`, `bytea_output`, `datestyle`, `transaction_timeout`, `idle_in_transaction_session_timeout`) | P2 |
| [#34](https://github.com/bloodgres/bloodgres/issues/34) | ORM Catalogs & `xmax` | First-class `int2vector`/`oidvector` in `unnest`/`= ANY`; `xmax`/`cmin`/`cmax` system columns; generic scalar functions in `FROM`; complete `pg_index`/`pg_constraint`/`pg_attribute` (`+4` `VARHDRSZ`, `attisdropped`)/`pg_locks`/`pg_user`/`pg_prepared_statements`/`information_schema` (15 views, 34 `columns` fields); `to_reg*` & search-path-aware `pg_*_is_visible` | P2 |
| [#35](https://github.com/bloodgres/bloodgres/issues/35) | Cursors, Locks & Migration DDLs | Server-side cursors (`DECLARE`/`FETCH`/`MOVE`/`CLOSE`/`WITH HOLD` + `pg_cursors`); expression & `*_shared` advisory locks; `VALIDATE CONSTRAINT`, `ALTER TYPE RENAME VALUE`, `ADD/DROP IDENTITY`, `REINDEX`, `CLUSTER`, FKs to partitioned tables, `MATCH FULL`, B-tree `DESC`/`NULLS FIRST` | P2 |
| [#36](https://github.com/bloodgres/bloodgres/issues/36) | PostgreSQL 18 SQL | `RETURNING OLD`/`NEW` & `WITH (OLD AS ..., NEW AS ...)`; `uuidv7()`/`uuidv4()`/`uuid_extract_*()`; `GENERATED ALWAYS AS (...) VIRTUAL` & `SET/DROP EXPRESSION`; named/`NOT VALID`/`NO INHERIT` `NOT NULL`; temporal `WITHOUT OVERLAPS` & `PERIOD` FK; `casefold()`, `array_sort()`/`reverse()`/`shuffle()`/`sample()`, nondeterministic `LIKE` | P2 |
| [#37](https://github.com/bloodgres/bloodgres/issues/37) | PostgreSQL 17 & Core SQL | `JSON_TABLE`/`JSON_VALUE`/`JSON_QUERY`/`JSON_EXISTS` + jsonpath methods; `MERGE` `merge_action()`; `COPY ON_ERROR`/`REJECT_LIMIT`/`LOG_VERBOSITY`; `random([min, max])`/`setseed()`; `to_bin`/`to_oct`/`to_hex`; `pg_basetype`; `currval`/`lastval`; `FETCH ... WITH TIES`, `TABLE`, `ORDER BY USING`, `ntile`/`percent_rank`/`cume_dist`, `EXPLAIN (MEMORY, SERIALIZE)`, 26 SQLSTATE alignments | P2 |
| [#38](https://github.com/bloodgres/bloodgres/issues/38) | Extensions & Vector Tuning | HNSW `WITH (m, ef_construction)`, `hnsw.ef_search`, `vector_ip_ops`; expression & partial GIN execution, `array <@` GIN; `pgcrypto` SHA-256/512 crypt & PGP suite; remove 256 SQL `PREPARE` cap | P2 |

---

## Path to `v1.0.0` (Stability & Production Readiness Gate)

Once Milestones `v0.6.2`, `v0.6.3`, and `v0.7.0` are closed:
1. **Zero P0 / P1 regressions** across a continuous multi-hour Jepsen/Elle `SERIALIZABLE` soak, `SIGKILL` crash-recovery fuzzer, and live **PostgreSQL 18** differential oracle in CI.
2. **Polyglot ORM green matrix:** Automated CI passes for SQLAlchemy/Alembic, Django, Prisma, Drizzle, TypeORM, SQLx, Diesel, Laravel for Rust, Hibernate/Flyway, ActiveRecord, and Ecto/Postgrex.
3. **Stable on-disk format & ABI commitment:** Frozen `db.bg` / `wal.bg` / `pages.bg` / `toast.bg` / `.bgwal` versioning with documented forward upgrades, Maven Central + crates.io + npm + JSR + PyPI + Go release parity, and strict native (`< 7 MiB`) / WASM (`< 1.35 MiB gz`) size budgets.
