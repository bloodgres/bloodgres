---
title: Storage, durability, backup and point-in-time recovery
description: Files of a Bloodgres database directory, WAL and page formats, checkpoints, group commit, TOAST, VACUUM, snapshots, images, WAL archiving and point-in-time recovery, with exact limits.
canonical_url: https://bloodgres.github.io/bloodgres/docs/storage-durability-and-pitr.md
order: 8
applies_to: Bloodgres engine 0.7.0 (Phases 0-18). Files and archiving need the native engine with a directory; snapshots and images work on every target
scope: Durability guarantees, directory layout, db.bg, wal.bg, pages.bg, toast.bg, checkpoints, VACUUM, work_mem spill, copy-on-write branches, images, backup, pg_dump and pg_restore, archive, PITR
related: [replication-and-cdc.md](replication-and-cdc.md), [rust-api-and-cli.md](rust-api-and-cli.md), [transactions-mvcc-and-locking.md](transactions-mvcc-and-locking.md), [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md)
sources: blood/pkg/bloodgres/src/pgdump_cat13.blood, blood/pkg/bloodgres/src/persist.blood, blood/pkg/bloodgres/src/pitr13.blood, blood/pkg/bloodgres/src/bufpool12.blood, blood/pkg/bloodgres/src/toast12.blood, blood/pkg/bloodgres/src/spill12.blood, blood/pkg/bloodgres/src/groupcommit.blood, crates/bloodgres/src/ffi.rs, crates/bloodgres/src/bin/bloodgres.rs
---

# Storage, durability, backup and point-in-time recovery

## Guarantees {#guarantees}

| Question | Answer |
| --- | --- |
| Is a commit safe when `COMMIT` returns? | Yes, with a directory: its WAL frame was written and synced first |
| What is on disk before a commit? | Nothing of the open transaction |
| A write or sync fails during commit | The `COMMIT` returns `58030` and the transaction is rolled back |
| Power loss in the middle of a write | The torn last frame is dropped; every earlier commit stays |
| Damage before the last commit | Open fails with `XX001`; the files are left as they are |
| Can the sync be turned off? | No. `SET synchronous_commit = off` is accepted and ignored |
| In-memory engine (`:memory:`, WASM without OPFS) | Nothing is written. All data is lost when the engine closes |

## Files in the database directory {#files}

| File | Mode | Content |
| --- | --- | --- |
| `db.bg` | `0600` | Last checkpoint: catalog, rows of tables that fit in memory, and trailer sections |
| `wal.bg` | `0600` | Redo frames of the commits since the checkpoint. Grows in steps of 1 MiB; 24 bytes when empty |
| `pages.bg` | `0600` | 8 KiB pages of large tables. Exists only when a table is paged |
| `toast.bg` | `0600` | Large values. Exists only when a value was moved out of its row |
| `owner.lock` | `0600` | Lock file of the process that owns the directory |
| `endpoint.meta` | `0600` | Address and token of the running server; removed at shutdown |
| `cluster.id` | `0600` | System identifier for replication |
| `standby.signal` | `0600` | Marks a standby directory read-only until promoted (`--promote` or `Server::promote()`) |
| `timeline.history`, `archive.id`, `boot_password.seeded` | `0600` | Timeline lineage, archive identity, and bootstrap password marker |
| `scram_mock.key` | `0600` | Key for fake SCRAM salts |
| `tmp/` | `0700` | Spill files of running statements |
| `*.tmp`, `.db.bg.restore*`, `wal.bg.restore-bak-*` | `0600` | Short-lived files of checkpoints and restores |

The directory is created with mode `0700`. It must not be a symbolic link; its parents may be.

- DO NOT copy the files of a running database. Use `bloodgres snapshot`, or archiving.
- DO NOT delete `wal.bg`: it holds commits that `db.bg` does not have.
- DO NOT delete `owner.lock` while a process uses the directory.
- DO NOT put the directory on storage where file locks or `fsync` do not work.

One process owns a directory. The owner may be shared inside the machine with [`bloodgres::shared()`](rust-api-and-cli.md#shared).

## WAL format {#wal-format}

All integers are little-endian. Every checksum is CRC32C.

| Part | Layout |
| --- | --- |
| File header, 24 bytes | `BGWL0001`, `version:u32` = 3, `salt:u64`, `crc32c:u32` |
| Frame header, 48 bytes | `len:u32` at 0, `xid:u64` at 4, `op_count:u32` at 12, `salt:u64` at 16, `offset:u64` at 24, `lsn:u64` at 32, `commit_ts:i64` at 40 (microseconds since 2000-01-01 UTC) |
| Frame end | Operations, then `crc32c:u32` |
| Frame size | 52 bytes to 1 GiB |

| WAL version | File header | Frame header | Use |
| --- | --- | --- | --- |
| 1 | 12 bytes | 16 bytes | Read, then upgraded at open by a checkpoint |
| 2 | 24 bytes | 32 bytes | Read, then upgraded at open by a checkpoint |
| 3 | 24 bytes | 48 bytes | Written today. Adds the LSN and commit time |

`salt` is new for each log and `offset` is the position of the frame, so old bytes are never taken for a frame. An unknown version gives `0A000`.

This is not the PostgreSQL WAL format. PostgreSQL tools such as `pg_waldump` cannot read it.

### WAL operations {#wal-ops}

| Code | Operation | Code | Operation |
| --- | --- | --- | --- |
| 1 | Insert | 12 | Replication slot |
| 2 | Update | 13 | TOAST value inline (archive and streaming) |
| 3 | Delete | 14 | Compact update, tables of at most 32 columns |
| 4 | Sequence advance | 15 | Transaction boundary in a shared frame |
| 5 | Catalog | 16 | Comments, and owner and state of sequences |
| 6 | Functions and triggers | 17 | Schemas and per-database GUCs (`BGNS`) |
| 7 | Roles and privileges | 18 | Rules (`BGRL`) |
| 8 | Partitions | 19 | Collations (`BGCL`) |
| 9 | TOAST value put | 20 | Foreign data wrappers, servers, mappings & foreign tables (`BGFD`) |
| 10 | TOAST value drop | 21 | Two-phase commit (`PREPARE`/`COMMIT`/`ROLLBACK PREPARED`, `BG2P`) |
| 11 | Vacuum compaction | 22 | External TOAST reference (`OP_TOAST_REF`) |
| | | 23 | Logical CDC record (`OP_LOGICAL`) |

## Group commit {#group-commit}

Sessions that commit at about the same time share one frame and one sync. The first session leads and waits at most 2.5 ms for the others that are expected. No setting is needed. The shared frame is all or nothing after a power loss.

More sessions that commit together give more commits per second. Many statements in one transaction give more than that.

## db.bg format {#db-format}

`BGDB0001`, `version:u32` = 1, `next_xid:u64`, `next_oid:u32`, `catalog_epoch:u64`, `last_wal_xid:u64`, catalog and rows, routines, optional sections, `crc32c:u32`.

| Section | Content | Present when |
| --- | --- | --- |
| `BGTS` | Places of the values in `toast.bg`; in an image, the values themselves | A value is stored out of its row |
| `BGHS` | Built HNSW graphs | A one-column HNSW index of an in-memory table has data |
| `BGSC` | Roles, privileges and policies | Roles, grants or policies were used |
| `BGPT` | Partitions | A partitioned table exists |
| `BGPG` | Roots and counters of `pages.bg` | A table is paged |
| `BGCM` | Comments (catalog, object, column, database, text), and owner and state of sequences | An object has a comment, or a sequence is owned or was set with `is_called` |
| `BGNS` | User schemas and `ALTER DATABASE ... SET` GUC defaults | User schemas or database-level GUCs exist |
| `BGRL` | Rewrite rules (`CREATE RULE`) | Any user rule exists |
| `BGCL` | User collations (`CREATE COLLATION`) | Any user collation exists |
| `BGFD` | Foreign data wrappers, servers, user mappings, and foreign tables | Any FDW object exists |
| `BG2P` | Active prepared transactions (`PREPARE TRANSACTION`) | Any unresolved 2PC transaction exists |
| `BGRP` | Timeline, WAL LSN, archived LSN, replication slots | The engine is durable and has written WAL |
| `BGLC` | Durable unread logical CDC backlog | Unread logical replication slot changes exist |

An unknown section, a section twice or a wrong checksum gives `XX001`. An unknown section version gives `0A000`.

## Checkpoints {#checkpoints}

| Trigger | Detail |
| --- | --- |
| WAL reaches 4 MiB | Automatic, in small steps: 16 pages or 128 rows at a time |
| `CHECKPOINT` | Superuser only (`42501`); runs to the end |
| Clean shutdown, `Engine::checkpoint()`, `SharedHandle::close()` | Runs to the end |
| `pg_switch_wal()` | Checkpoint and archive. After a catalog change in the same transaction: `25001` |
| `VACUUM FULL` | Includes a checkpoint |

Order of work: flush `pages.bg` and sync; archive the WAL when [archiving](#archive) is on; write `db.bg.tmp`, sync, rename, sync the directory; replace `wal.bg` with an empty log; pack `toast.bg`. A crash at any step loses no commit.

`CHECKPOINT` waits for a transaction that has changed the catalog. If archiving fails, the checkpoint fails and `wal.bg` is kept, so a full archive disk makes the WAL grow.

## Large tables and pages.bg {#pages}

A durable engine keeps rows in memory while all tables together fit in `shared_buffers` (default 32 MB). Past that, the largest table and every table over half of the limit move to `pages.bg`, and only a page cache of `shared_buffers` stays in memory.

| Property | Value |
| --- | --- |
| Page size | 8192 bytes: header 36, checksum in the last 4 |
| Largest row in a page | 8000 bytes after TOAST; larger rows stay in memory |
| Slots in a page | 271 |
| Largest file | 1,073,741,824 pages |
| Setting | `SET shared_buffers = '256MB'`: superuser, 128 kB to 16 GB, for the whole engine, not kept after a restart |
| Statistics | `pg_statio_user_tables` |

HNSW graphs of paged tables are not saved in `db.bg`: they are built again after open. An in-memory engine never pages; all of its data stays in memory.

## TOAST {#toast}

| Property | Value |
| --- | --- |
| Starts when | The row is larger than `toast_tuple_target` (default 2048; 128 to 8160) |
| Types | `text`, `bytea`, `jsonb`, `vector`, from 64 bytes |
| Step 1 | LZ4 compression, if the value becomes smaller |
| Step 2, durable engine only | Largest values go to `toast.bg` in chunks of 2 KiB with a CRC32C each; the row keeps a 20-byte pointer |
| Largest value | 64 MiB after decompression |
| Unchanged values in an `UPDATE` | Not written again |

`ALTER TABLE ... SET STORAGE` and `SET COMPRESSION` do not control this. See [DDL](ddl-and-schema.md).

## work_mem and spill files {#spill}

Sorts over `work_mem` (default 4 MB; 64 kB to 1 GB), and hash joins over `work_mem` times `hash_mem_multiplier` (default 2), use files in `tmp/` when the engine is durable. The files are removed when the statement ends, and leftovers are removed at open. `EXPLAIN ANALYZE` shows `Sort Method: external merge  Disk: ...`. An in-memory engine does not spill: it uses more memory.

```sql Template: spill
SET work_mem = '64MB';
EXPLAIN ANALYZE SELECT * FROM big ORDER BY v;
```

## VACUUM and autovacuum {#vacuum}

Dead row versions are removed by small steps after commits. A table qualifies when it has 256 dead versions; each step handles at most 128 rows and 4 pages. There is no background process and there are no per-table settings.

| Statement | Effect |
| --- | --- |
| `VACUUM [FULL] [FREEZE] [VERBOSE] [ANALYZE] [table [(cols)], ...]` | Removes versions that no snapshot needs |
| `VACUUM (FULL, ANALYZE, VERBOSE, FREEZE, SKIP_LOCKED) table` | Same, with options in brackets. The other options of PostgreSQL, such as `PARALLEL`, `TRUNCATE` and `SKIP_DATABASE_STATS`, are accepted and have no effect. An unknown one: `42601` |
| `VACUUM FULL` | Also rebuilds indexes, runs a checkpoint and makes `pages.bg` smaller |
| `ANALYZE [table [(cols)]]` | Statistics from 30,000 sampled rows |
| `SET autovacuum = off` | Superuser; for the whole engine; not kept after a restart |

`FREEZE` and `VERBOSE` are accepted and have no visible effect. `VACUUM` without a table handles the tables that the role owns.

| Error | SQLSTATE |
| --- | --- |
| Inside a transaction block | `25001` |
| Unknown table | `42P01` |
| Not the owner | `42501` |
| On a standby | `25006` |

An open transaction holds back cleaning in every table. Close idle transactions.

```sql
CREATE TABLE bloat (id int PRIMARY KEY, n int);
INSERT INTO bloat SELECT g, 0 FROM generate_series(1, 1000) g;
UPDATE bloat SET n = 1;
VACUUM (ANALYZE) bloat;
BEGIN;
VACUUM bloat;                                              -- ERROR 25001
ROLLBACK;
VACUUM nosuch;                                             -- ERROR 42P01
```

## Snapshots and branches {#branches}

| Call (Rust) | Effect |
| --- | --- |
| `engine.snapshot()` | Marks the committed state now; returns a `Snapshot` (an id, `Copy`) |
| `engine.branch(snap)` | A new, separate **in-memory** engine with that state |
| `server.branch_server(snap)` | The same with its own server and port |

- A branch never writes to the original directory, and writes on either side are not seen by the other.
- A snapshot stays in memory until its engine closes. There is no call to release one: take a snapshot once and branch from it many times.
- Uncommitted changes of open transactions are not included.
- JavaScript has the same operations; see [WASM and JS](wasm-js-and-opfs.md).

```rust Test isolation: one migrated template, one branch for each test
let template = bloodgres::Server::in_memory()?;
// run migrations through template.url("app") ...
let snap = template.snapshot()?;
let test_db = template.branch_server(snap)?;
let url = test_db.url("app");
```

## Images {#images}

An image is one self-contained file in the format of `db.bg`, with all databases, roles, TOAST values and rows of paged tables. Limit: 256 MiB in Rust, the CLI and the C ABI.

| Action | Rust | CLI |
| --- | --- | --- |
| Take from a running engine | `engine.dump_image()` | none |
| Take from a stopped database | `Engine::open_dir`, then `dump_image` | `bloodgres snapshot --dir DIR --out FILE` |
| Check | `Engine::from_image` | `bloodgres verify FILE` |
| Open in memory | `Engine::from_image(&bytes)` | none |
| Restore to a directory | `Engine::restore_image_to_dir`, `..._force` | `bloodgres restore --in FILE --dir DIR [--force]` |

Images are portable between the native engine and WASM.

## Which backup to use {#backup-choice}

| Need | Use |
| --- | --- |
| Copy of a stopped database | `bloodgres snapshot` |
| Copy of a running database | [`pg_dump`](#pg-dump), or `Engine::dump_image()` in the owner process |
| Readable SQL, or a move to PostgreSQL | `pg_dump` with the server running, `bloodgres dump` (all user schemas) with the server stopped |
| Some tables only | `pg_dump -t name` |
| Go back to any commit or time | Base image and [WAL archive](#archive) |
| A second live copy | [Streaming replication](replication-and-cdc.md#standby) |
| All databases and the roles | `pg_dumpall`, `pg_dumpall -g` |
| `pg_basebackup` | Not supported |

## pg_dump and pg_restore {#pg-dump}

PostgreSQL 16 and 18 `pg_dump` and `pg_restore` work against a running server. Verified live against **PostgreSQL 18.7** (and previously 16.16), over both Unix sockets and TCP.

```sh Back up a running database, then restore it into a new one
URL="$(sed -n 's/^TCP_URL=//p' ./bloodgres.env)"          # postgres://postgres:TOKEN@127.0.0.1:PORT/app?sslmode=disable
pg_dump --format=custom --file=app.dump "$URL"
COPY_URL="$(printf %s "$URL" | sed 's#/app?#/app_copy?#')"  # connecting creates the database
pg_restore --exit-on-error --no-owner --dbname="$COPY_URL" app.dump
```

| `pg_dump` option | Result |
| --- | --- |
| Plain SQL, `-Fc`, `-Ft`, `-Fd` | Works |
| `--inserts`, `--column-inserts`, `--rows-per-insert` | Works |
| `-s`, `-a`, `--section`, `-t`, `-T`, `-n <schema>` | Works (all user schemas supported) |
| `--no-owner`, `-x`, `--no-comments`, `--disable-triggers`, `--quote-all-identifiers`, `-Z` | Works |
| `-c --if-exists`, `-C` | Works |
| `--enable-row-security` | Works; without it a role that a policy limits gets `42501` instead of a partial dump |
| `-j N`, `--snapshot` | **Fails**: needs `SET TRANSACTION SNAPSHOT` |

| Restore | Result |
| --- | --- |
| `pg_restore` of a custom or directory dump, `--exit-on-error`, `-1`, `-l` | Works |
| `psql -f` and `psql -1 -f` of a plain dump | Works |
| `pg_restore -c --if-exists` | Works, but not over an existing **partitioned** table (`DROP CONSTRAINT` is `0A000`). Restore into a new database |
| `pg_restore -C` | Fails with `42P04` when the database exists |
| `pg_restore -j N` | DO NOT use: foreign keys and partition indexes can run in the wrong order and fail |
| `bloodgres dump` & `bloodgres restore --sql` | Offline multi-schema dump/restore covering **all user schemas** (`CREATE SCHEMA`, schema-qualified collations, enums/composites/ranges/domains, FDWs/servers/foreign tables, sequences + `OWNED BY` + `setval`, tables/partitions/inheritance, `COPY` data, cross-schema FKs, indexes, dependency-ordered views & materialized views, functions & procedures, rules, triggers, RLS policies, owners, grants/revokes, comments). Plain `pg_dump` SQL files also load via `restore --sql` after removing `\restrict` and `\unrestrict` lines |

- **Roles are not in the dump.** Copy them with `pg_dumpall -g`, create them first, or use `--no-owner` and `-x`. `ALTER ROLE ... NOREPLICATION` in the output of `pg_dumpall` loads. `bloodgres snapshot` keeps roles (and `bloodgres dump` emits role/grant statements for objects in the dumped database).
- The dump holds schemas, collations, domains, composites, custom ranges, tables, constraints, indexes, partitions, inheritance, sequences, views, materialized views, functions, procedures, rules, triggers, policies, grants, enums, extensions, FDWs and [comments](ddl-and-schema.md#comments).
- **To PostgreSQL:** a dump loads into PostgreSQL 16 and 18 (verified live against PostgreSQL 18.7). `CREATE EXTENSION vector` needs pgvector there.
- **From PostgreSQL:** a `pg_dump` loads when it uses only [supported DDL](ddl-and-schema.md#migration-checklist). Identity columns keep their kind and the name of their sequence.
- `createdb`, `dropdb`, `createuser`, `dropuser`, `vacuumdb`, `reindexdb`, `clusterdb`, `pgbench` and `pg_isready` work.
- **From an older Bloodgres:** version 0.7.0 opens a directory of `0.6.2` as it is. Columns declared `char(n)` there stay of type `"char"` until you change them: [what to do](types-and-operators.md#typmod).

## WAL archiving {#archive}

| Property | Value |
| --- | --- |
| Turn on | `bloodgres serve --dir DIR --archive-dir ARCHIVE`, `ServerConfig::with_archive_dir`, `Engine::set_archive_dir(Some(path))` |
| See | `SHOW archive_mode`; `SHOW archive_dir` (superuser). `SET` gives `22023` |
| Segment written when | A checkpoint runs, `pg_switch_wal()` is called, or the server shuts down cleanly |
| Name | `<timeline>-<first LSN>-<last LSN>.bgwal`, uppercase hexadecimal of 8, 16 and 16 digits |
| Write | `.tmp-<name>`, sync, rename, mode `0600` |
| Content | WAL v3 frames with TOAST values inside, so a segment does not need `toast.bg` |
| Errors | In-memory engine, symbolic link, path over 4096 bytes: `58030` |
| Clean-up | None. Delete segments yourself when no base image needs them |

Example name: `00000001-0000000000000091-00000000000000E4.bgwal`.

Commits that are only in `wal.bg` are not in the archive yet. To limit the loss when the disk fails, call `SELECT pg_switch_wal()` on a schedule.

There is no `archive_command`. Copy finished `.bgwal` files to other storage with your own tool, and skip names that start with `.tmp-`.

## Point-in-time recovery {#pitr}

```sh Base image, archive, then restore to a time
bloodgres snapshot --dir ./data --out base.bg          # server stopped
bloodgres serve --dir ./data --archive-dir ./archive   # work goes on, then a mistake happens; stop it with Ctrl+C
bloodgres restore --in base.bg --wal-archive ./archive \
  --pitr-time 2026-12-27T16:01:20Z --dir ./recovered
bloodgres serve --dir ./recovered
```

Start archiving before the first base image, or take a new base image after you start archiving. A segment that is missing between the base image and the target makes the restore fail.

| Target | CLI | Rust `PitrTarget` | Stops |
| --- | --- | --- | --- |
| End of the archive | no target flag | `Latest` | After the last frame |
| Transaction | `--pitr-xid N` | `Xid(n)` | After commit `N`; with `--exclusive`, before it. Commit order decides, not the size of the number |
| Time | `--pitr-time RFC3339` | `TimestampUs(us)`, `PitrTarget::from_unix_micros(us)` | After the last commit at or before the time; with `--exclusive`, strictly before it |

| Rule | Result |
| --- | --- |
| Time without an offset | CLI error; use `Z` or `+01:00` |
| Time **after the last archived commit** | Fails: the target was not reached. Use no target to get everything |
| Time before the first commit after the base image | Succeeds with the base image alone |
| Transaction not in the archive | Fails |
| Gap, damage or conflict in the archive | Fails |
| Any failure | The target directory is not touched. The CLI prints `Bloodgres ABI error (code -1)` without the reason |
| Target directory | Must be missing or empty, or pass `--force` to the CLI: the recovered database then replaces it. `Engine::restore_pitr_to_dir` has no such option |
| Success | A new timeline (old + 1), written as a fresh `db.bg` |
| Segments used | Only those of the timeline of the base image |

After a restore, take a new base image and archive to a new directory.

To find a transaction number, read `txid_current()` before a risky change, or the `xid` column of a [change stream](replication-and-cdc.md#cdc-sql).

```rust
use bloodgres::{Engine, PitrTarget};
use std::path::Path;

let base = std::fs::read("base.bg")?;
let lsn = Engine::restore_pitr_to_dir(
    &base, Path::new("archive"), Path::new("recovered"), PitrTarget::Xid(4711), false)?;
```

## Errors {#errors}

| Symptom | SQLSTATE or message | What to do |
| --- | --- | --- |
| Directory in use | `is already owned by another running Bloodgres server (port N)` | Connect to that server, or stop it |
| `snapshot` or `dump` on a live directory | `is locked by a running Bloodgres server` | Use `pg_dump`, stop the server, or call `dump_image()` in it |
| `db.bg`, `wal.bg`, `pages.bg` or `toast.bg` damaged | `XX001` | Restore from an image or archive. Keep the damaged files |
| File from a newer version | `0A000` | Use the newer Bloodgres |
| Disk full or I/O error | `58030` | Free space; the failed commit was rolled back |
| Restore into a directory with data | `is not empty` | Another directory, or `--force`, which replaces it. Works for an image, for SQL and with `--wal-archive` |
