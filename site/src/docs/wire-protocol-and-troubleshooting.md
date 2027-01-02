---
title: Wire protocol, compatibility boundaries and error recovery
description: PostgreSQL v3 protocol messages that Bloodgres accepts and sends, parameter type inference, binary formats, COPY framing, cancel, limits, every unsupported feature with its error code, and a playbook from error to fix.
canonical_url: https://bloodgres.github.io/bloodgres/docs/wire-protocol-and-troubleshooting.md
order: 14
applies_to: Bloodgres engine 0.7.0 (Phases 0-18); protocol version 3.0
scope: Startup, TLS request, simple and extended query, message table, inference for OID 0, codecs, COPY, notifications, cancel, limits, what is new and what is missing, silent differences, error recovery
related: [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md), [security-auth-and-rls.md](security-auth-and-rls.md), [replication-and-cdc.md](replication-and-cdc.md), [c-abi-and-connectors.md](c-abi-and-connectors.md)
sources: blood/pkg/bloodgres/src/wire.blood, blood/pkg/bloodgres/src/types.blood, blood/pkg/bloodgres/src/copy10.blood, blood/pkg/bloodgres/src/notify10.blood, blood/pkg/bloodgres/src/query.blood, crates/bloodgres/src/server.rs, crates/bloodgres/src/repl.rs, README.md
---

# Wire protocol, compatibility boundaries and error recovery

## Startup {#startup}

| Step | Behavior |
| --- | --- |
| Transport | Loopback TCP, or Unix socket `.s.PGSQL.<port>`; in process, the same bytes through [`feed`](rust-api-and-cli.md#session) |
| `SSLRequest` (80877103) | `S` and TLS 1.3 when the server has TLS; otherwise `N` |
| `StartupMessage` | Protocol 3.0 (196608). Another version: `0A000`, and the connection ends |
| Parameters used | `user`, `database`, `replication`, `options` (`-c name=value`), and any [setting](system-catalogs-and-gucs.md#gucs), such as `application_name`, `TimeZone` or `DateStyle`. An unknown one is `42704`, and the connection ends |
| Missing `database` | Database `postgres` (PostgreSQL takes the user name) |
| Unknown database | **Created** at connect. On a standby: `25006` |
| Unknown role | `28000` |
| Password | Cleartext or SCRAM on TCP; none on the Unix socket and in process. See [authentication](security-auth-and-rls.md#auth-modes) |
| `replication` parameter | Starts [replication mode](replication-and-cdc.md#protocol) |

After login the server sends `AuthenticationOk`, these `ParameterStatus` values, `BackendKeyData` and `ReadyForQuery`:

| Parameter | Value |
| --- | --- |
| `server_version` | `16.0 (Bloodgres)` (`SELECT version()` returns `PostgreSQL 16.0 (Bloodgres 0.7.0)`; `server_version_num` is `180007`, because the catalogs are those of PostgreSQL 18) |
| `server_encoding`, `client_encoding` | `UTF8` |
| `IntervalStyle` | `postgres` |
| `application_name` | As given |
| `search_path` | `"$user", public` |
| `session_authorization`, `is_superuser` | The role of the session |
| `in_hot_standby`, `default_transaction_read_only` | `off` on a primary |
| `scram_iterations` | `4096` |
| `DateStyle` | `ISO, MDY` |
| `TimeZone` | `UTC` |
| `integer_datetimes` | `on` |
| `standard_conforming_strings` | `on` |

When one of them changes, by `SET`, `RESET`, `SET ROLE` or a rollback, a new `ParameterStatus` is sent.

## Messages {#messages}

| From client | Tag | Behavior |
| --- | --- | --- |
| Query | `Q` | One or more statements; see [several statements](#simple-query) |
| Parse | `P` | One statement; two give `42601`. An existing name is **replaced** without an error |
| Bind | `B` | Text and binary parameters and results. Too few parameters are `08P01`, as in PostgreSQL; **too many are not noticed** |
| Describe | `D` | `S` statement: parameter types, then columns with format 0. `P` portal or SQL cursor: columns with their formats. A column that is one of a table or view comes with its OID, its number and its type modifier; a domain is given as the type it is made of |
| Execute | `E` | Honors `max_rows` and sends `PortalSuspended` (`s`) when more rows remain without re-executing the statement |
| Close | `C` | Always `CloseComplete`, also for an unknown name |
| Sync | `S` | Ends the group; `ReadyForQuery` |
| Flush | `H` | Accepted; replies are sent anyway |
| CopyData, CopyDone, CopyFail | `d`, `c`, `f` | [COPY](#copy-framing) |
| PasswordMessage, SASL messages | `p` | During login only |
| Terminate | `X` | Open transaction is rolled back |
| FunctionCall and any other | `F`, … | `0A000`; the connection stays open |

| From server | Tag |
| --- | --- |
| Authentication, ParameterStatus, BackendKeyData, ReadyForQuery | `R`, `S`, `K`, `Z` |
| ParseComplete, BindComplete, CloseComplete, NoData | `1`, `2`, `3`, `n` |
| ParameterDescription, RowDescription, DataRow, CommandComplete, EmptyQueryResponse | `t`, `T`, `D`, `C`, `I` |
| CopyInResponse, CopyOutResponse, CopyBothResponse, CopyData, CopyDone | `G`, `H`, `W`, `d`, `c` |
| ErrorResponse, NoticeResponse, NotificationResponse | `E`, `N`, `A` |

`ReadyForQuery` has the state `I` (no transaction), `T` (in a transaction) or `E` (failed transaction).

### Error and notice fields {#error-fields}

| Field | When it is sent |
| --- | --- |
| `S`, `V` severity; `C` SQLSTATE; `M` message; `R` routine | Always. `R` is `bloodgres_exec` for most errors |
| `D` detail, `s` schema, `t` table, `c` column, `n` constraint | Errors of constraints, as in PostgreSQL: a duplicate key sends `D`, `s`, `t` and `n`; a `NULL` in a `NOT NULL` column sends `D`, `s`, `t` and `c` |
| `D`, `H` hint, `s`, `t`, `c`, `d` data type, `n` | What `RAISE ... USING` sets |
| `W` context | Errors inside PL/pgSQL |
| `P` position; `F` file; `L` line | **Never.** A syntax error says what it found in the message only |

A `NoticeResponse` has the same fields. `RAISE NOTICE`, `WARNING` and `INFO` send one, and [`client_min_messages`](system-catalogs-and-gucs.md#gucs) filters them. `IF EXISTS`, `IF NOT EXISTS` and a `BEGIN` or `COMMIT` in the wrong place send none, where PostgreSQL does.

### Simple query with several statements {#simple-query}

- The statements of one `Query` message run in one implicit transaction. When one fails, all are undone and the rest is skipped, **also a `ROLLBACK` at the end**.
- With `BEGIN` in the text, the failed transaction stays open in state `E`: send `ROLLBACK` in a new message.

### Extended query {#extended-query}

- After an error, messages are ignored until `Sync`.
- When the schema changes, a named statement is planned again at `Bind`. If the result types changed: `0A000`, message `cached plan must not change result type`, routine `RevalidateCachedQuery`. Prepare it again.
- [`PREPARE`, `EXECUTE` and `DEALLOCATE`](sql-syntax-and-dml.md#sql-prepare) work as SQL text too, and so do [cursors](sql-syntax-and-dml.md#cursors).

## Parameter types (OID 0) {#inference}

When `Parse` gives no type, or type 0, the engine takes it from the place of the parameter:

| Place | Type |
| --- | --- |
| `$1::int4` | The cast |
| `col = $1`, `col > $1`, `col IN ($1)`, `BETWEEN $1 AND $2`, `col + $1`, `col @> $1` | Type of the column |
| `col = ANY($1)` | Array of the type of the column |
| `INSERT … VALUES ($1)`, `SET col = $1` | Type of the column |
| `LIMIT $1`, `OFFSET $1` | `int8` |
| `embedding <=> $1` | `vector` |
| Everywhere else | `text` |

Places that surprise, because the type is `text`. Write a cast:

| Statement | Type taken | Write |
| --- | --- | --- |
| `SELECT $1 + $2` | `text` | `$1::int + $2::int` |
| `INSERT INTO t (n) SELECT $1` | `text` | `SELECT $1::int` |

## Data formats {#formats}

All types can be sent and read as text (format 0). Binary (format 1), all numbers big-endian:

| Type | Binary form |
| --- | --- |
| `bool` | 1 byte |
| `int2`, `int4`, `int8`, `oid`, `float4`, `float8` | 2, 4, 8, 4, 4, 8 bytes |
| `date` | `int4`, days since 2000-01-01 |
| `time`, `timestamp`, `timestamptz` | `int8` microseconds; timestamps since 2000-01-01 UTC |
| `interval` | `int8` microseconds, `int4` days, `int4` months |
| `numeric` | PostgreSQL form: digits of base 10000 |
| `uuid` | 16 bytes |
| `bytea` | The bytes |
| `jsonb` | Version byte 1, then the text |
| `text`, `varchar`, `json`, enums | UTF-8 |
| `money`, `bit`, `varbit`, `macaddr`, `macaddr8`, 2D geometry (`point`–`circle`), `hstore`, `ltree`, `lquery`, multiranges | PostgreSQL binary form |
| Arrays (1D and multidimensional), ranges, `inet`, `cidr` | PostgreSQL form |
| `vector` (OID 16385) | pgvector form: `int2` dimensions, `int2` 0, then `float4` values |

A binary value of the wrong length: `22P02`. `vector` always has OID 16385 here; with pgvector on PostgreSQL the OID differs for each database.

## COPY framing {#copy-framing}

| Direction | Messages |
| --- | --- |
| `COPY … TO STDOUT` | `H`, one `d` for each row, `c`, `C` |
| `COPY … FROM STDIN` | Server `G`; client any number of `d` with free boundaries, then `c`; server `C`, `Z` |
| Client stops | `f` with a reason: `57014`, message `COPY from stdin failed: …` |
| Another message during `COPY FROM` | `08P01`. `Flush` and `Sync` are allowed |
| More than 1 GiB | `54000` |

- Formats: text, csv and binary; see [COPY](sql-syntax-and-dml.md#copy).
- All rows are applied at `CopyDone` as one statement. `statement_timeout` counts from the start of the `COPY`.
- `CopyBoth` (`W`) is only for [replication](replication-and-cdc.md#copyboth).

## Notifications {#notifications}

`NotificationResponse` (`A`) holds the pid of the sender, the channel and the payload.

- They come after the sender commits, and only between statements of the receiver, outside its transactions.
- The native server also sends them to an idle connection, within about 20 ms.
- A session that does not read them can lose some; it then gets a `01000` notice with the number.

## Cancel {#cancel}

1. Keep the pid and the key of `BackendKeyData`.
2. Open a **new** connection to the same address and send `CancelRequest` (80877102) with both.
3. The server closes it without an answer. The running statement ends with `57014`.

A cancel request is accepted without TLS, also with `--require-tls`. In process, call `cancel_query(pid, key)`; an in-process session does not cancel through `feed`. A cancel after the end of the statement has no effect.

## Limits {#limits}

| Limit | Value | Error |
| --- | --- | --- |
| Startup message | 64 KiB | Connection closed |
| One message | 64 MiB | `42601`, connection closed |
| One buffered reply | 64 MiB | Connection closed or `54000` |
| `COPY FROM` data | 1 GiB | `54000` |
| Parameters of one statement | 65,535 (protocol) | |
| Sessions, login time | [Security limits](security-auth-and-rls.md#limits) | |

## What is not supported {#boundaries}

Version 0.7.0 closes most of what `0.6.2` still refused; [what is new](#v0-7-0) has the list. The phases 14 to 18 below came with `v0.6.0`. After them stand [the features that are still missing](#no-phase) and the [silent differences](#silent).

### New in v0.7.0 {#v0-7-0}

| Area | Now works |
| --- | --- |
| Cursors | `DECLARE`, `FETCH`, `MOVE`, `CLOSE` as SQL, also `SCROLL`, `WITH HOLD` and `BINARY`; drivers can describe and close them as portals |
| Queries | `FETCH FIRST … ROWS ONLY` and `WITH TIES`, `TABLE t`, functions with one value in `FROM`, [`JSON_TABLE` and jsonpath functions](functions-and-aggregates.md#json) |
| Types | Real `char(n)` (`bpchar`), lengths of `varchar(n)` and `timestamp(n)` also in casts, `&`, `\|`, `#`, `<<`, `>>` on integers, [ranges as keys over time](ddl-and-schema.md#temporal) |
| Sessions | `SET TIME ZONE` changes the output, `DateStyle`, `IntervalStyle`, `bytea_output`; advisory locks, `LOCK TABLE` against readers, and the timeouts for idle transactions |
| Catalogs | `pg_settings`, `pg_operator`, `pg_cast`, `pg_locks`, `pg_cursors` and others have rows; the 20 `information_schema` views have the columns of PostgreSQL 18 |
| Tools | ORM reflection, `inspectdb`, Prisma Migrate, TypeORM, JDBC metadata and `\d table` of `psql`; see [drivers](c-abi-and-connectors.md#drivers) |
| Results | `RowDescription` names the table, column and type modifier of each plain column |

### Phase 14: schemas and DDL (Shipped in v0.6.0) {#phase-14}

All Phase 14 items are **supported** (since `v0.6.0`; `CREATE SCHEMA` privilege checks tightened in `v0.6.1`):

| Feature | Status | Notes |
| --- | --- | --- |
| `CREATE SCHEMA`, `DROP SCHEMA`, `ALTER SCHEMA`, `search_path` | **Supported** | Multi-schema resolution, per-schema privileges, `BGNS` persistence; `CREATE SCHEMA` requires a superuser, the database owner, or `CREATE ON DATABASE` (`42501`) |
| `GRANT`/`REVOKE` on columns | **Supported** | `SELECT`/`INSERT`/`UPDATE`/`REFERENCES` column-level privileges |
| `ALTER ROLE … SET`, `ALTER DATABASE … SET` | **Supported** | Persisted session defaults applied on connect |
| `CREATE TABLE (LIKE t)` | **Supported** | Including `INCLUDING`/`EXCLUDING` options |
| `ALTER COLUMN … TYPE … USING` | **Supported** | Rewrites existing rows with the `USING` expression |
| `ALTER TYPE … ADD VALUE … BEFORE` or `AFTER` | **Supported** | Inserts enum labels at exact sort order |
| Full sequence options (`INCREMENT`, `MINVALUE`, `MAXVALUE`, `CYCLE`, `AS type`, `OWNED BY` in `CREATE SEQUENCE`) | **Supported** | Enforced bounds, negative increments, and wrapping |
| Table `INHERITS` | **Supported** | Parent/child scans, `ONLY parent`, column inheritance |
| `CREATE RULE` / `DROP RULE` | **Supported** | `DO INSTEAD` / `DO ALSO`, `pg_rules`, `BGRL` persistence |

### Phase 15: queries (Shipped in v0.6.0) {#phase-15}

All Phase 15 items are **supported** (since `v0.6.0`; regex bracket escapes/POSIX classes and SQL-standard `POSITION(substring IN string)` added in `v0.6.1`):

| Feature | Status | Notes |
| --- | --- | --- |
| Window frames `ROWS`, `RANGE`, `GROUPS`, `EXCLUDE`, named `WINDOW` | **Supported** | O(1) sliding aggregates for associative ops |
| `NATURAL JOIN`, parenthesized join trees | **Supported** | Full join-tree evaluation |
| `UPDATE … SET (a, b) = (…)` | **Supported** | Multi-column row & sub-SELECT assignments |
| `MERGE … WHEN NOT MATCHED BY SOURCE` | **Supported** | `UPDATE`, `DELETE`, `DO NOTHING` (rejected with `0A000` on tables with rules, matching PG16) |
| `BETWEEN SYMMETRIC`, `POSITION(substring IN string)` | **Supported** | `POSITION(... IN ...)` supports text-family types, `citext`, `bit`/`varbit`, complex expressions & Unicode (plus `pg_catalog.position`) |
| Multidimensional arrays `ARRAY[[1,2],[3,4]]`, slices | **Supported** | Full N-D storage, binary wire encoding. A literal with its own bounds, `[2:4]={…}`, is `0A000` |
| `to_char` of numbers | **Supported** | PostgreSQL numeric format templates |
| Regex back references, lookarounds, bracket escapes & POSIX classes | **Supported** | Bounded backtracking engine plus full PostgreSQL ARE bracket escapes & POSIX classes (`cntrl`, `graph`, `print`, `ascii`, `word`, `blank`) |

### Phase 16: types and indexes (Shipped in v0.6.0) {#phase-16}

All Phase 16 items are **supported** (since `v0.6.0`):

| Feature | Status | Notes |
| --- | --- | --- |
| Composite types, custom range types, `CREATE DOMAIN` | **Supported** | Persisted in catalog; domain `NOT NULL`/`DEFAULT`/`CHECK` enforced |
| Multiranges, `money`, `bit`/`varbit`, `macaddr`/`macaddr8`, 2D geometric types | **Supported** | Full text & binary codecs, operators, casts |
| `CREATE COLLATION` / `COLLATE` / 10 FTS configurations (9 languages and `simple`) | **Supported** | Deterministic & nondeterministic (`case_insensitive`) collations; `BGCL` persistence |
| `hash`, `brin`, `gist`, `spgist`, `ivfflat` indexes, `INCLUDE`, `text_pattern_ops` | **Supported** | Real index search structures, covering columns, prefix scans |

### Phase 17: PL/pgSQL and extensions (Shipped in v0.6.0) {#phase-17}

All Phase 17 items are **supported** (since `v0.6.0`; superuser enforcement on all extensions tightened in `v0.6.1`):

| Feature | Status | Notes |
| --- | --- | --- |
| `INSTEAD OF` triggers, `REFERENCING` transition tables, partitioned row triggers | **Supported** | Full view DML via `INSTEAD OF` triggers; partition inheritance & `ATTACH`/`DETACH` |
| `RETURN NEXT`, `RETURN QUERY [EXECUTE]` in PL/pgSQL | **Supported** | Full PL/pgSQL SRFs returning `SETOF` or `TABLE(...)` |
| Named (`a => 1`, `a := 1`) & `VARIADIC` arguments | **Supported** | For user functions and procedures |
| `CREATE PROCEDURE`, `CALL` | **Supported** | `OUT`/`INOUT` params; non-atomic `COMMIT`/`ROLLBACK` in top-level `CALL` |
| Strict `CREATE EXTENSION` + 11 built-in/contrib extensions | **Supported** | `vector`, `pg_trgm`, `unaccent`, `btree_gist`, `uuid-ossp`, `citext`, `pgcrypto`, `hstore`, `ltree`, `file_fdw`, `memory_fdw`. Requires superuser (`42501`) for all extensions; unknown names fail with `0A000` |

### Phase 18: FDWs, large objects and two-phase commit (Shipped in v0.6.0) {#phase-18}

All Phase 18 features are **supported** (since `v0.6.0`; PostgreSQL 18 FDW/server/user-mapping/foreign-table privilege checks & `pg_user_mappings.umoptions` masking tightened in `v0.6.1`; only wire/file format freeze awaits `v1.0`):

| Feature | Status | Notes |
| --- | --- | --- |
| Foreign data wrappers (`file_fdw`, `memory_fdw`) | **Supported** | Sandboxed `file_fdw` (canonical path under root), MVCC `memory_fdw`, `BGFD` persistence; superuser & PG 18 ownership/schema privileges enforced, `pg_user_mappings.umoptions` masked for non-superusers |
| Large objects (`lo_*` 18 functions, `pg_largeobject`, `pg_largeobject_metadata`) | **Supported** | `lo_import`/`lo_export` intentionally rejected (`0A000`) for sandbox safety |
| `PREPARE TRANSACTION`, `COMMIT PREPARED`, `ROLLBACK PREPARED`, `pg_prepared_xacts` | **Supported** | WAL crash & `BG2P` checkpoint recovery; DDL inside a prepared tx rejected (`0A000`) |
| Frozen formats of files, ABI and wire | Not promised before `v1.0` | Keep SQL dumps for upgrades |

### Remaining unsupported features {#no-phase}

| Feature | Today | Instead |
| --- | --- | --- |
| `TABLESAMPLE`, `SIMILAR TO`, `OVERLAPS`, `OPERATOR(…)` | `42601` or `0A000` | `ORDER BY random() LIMIT n`; `~`; `&&` of ranges |
| The operators `^`, `\|/`, `@` | `42601` | `power()`, `power(x, 0.5)`, `abs()` |
| `ROLLUP`, `CUBE`, `GROUPING SETS` | `42883`, `42703` | `UNION ALL` |
| `SEARCH` and `CYCLE` after `WITH RECURSIVE` | `42601` | An array column with the path |
| [Functions](functions-and-aggregates.md) such as `translate`, `split_part`, `initcap`, `sqrt`, `exp`, `chr`, `reverse`, `gcd`, `to_date`, `array_append`, `regexp_matches`, `stddev` | `42883` | Other functions, or your own in SQL or PL/pgSQL |
| Writing through a simple view | `55000` | `INSTEAD OF` trigger or `DO INSTEAD` rule |
| `WITH CHECK OPTION` on views | `42601` | The same |
| `UPDATE`, `DELETE` … `WHERE CURRENT OF` | `42703` | The primary key |
| Expressions as arguments of [`EXECUTE`](sql-syntax-and-dml.md#sql-prepare) | `42601` | Constants; driver parameters |
| `SET TRANSACTION SNAPSHOT`, so `pg_dump -j` | `42601` | `pg_dump` without `-j` |
| `CREATE TABLE … AS EXECUTE`, `SELECT … INTO` | `42601` | [`CREATE TABLE … AS SELECT`](ddl-and-schema.md#create-table-as) |
| `CREATE PUBLICATION`, `SUBSCRIPTION`, `AGGREGATE`, `OPERATOR`, `CAST`, `STATISTICS`, `TABLESPACE`, `EVENT TRIGGER`, `LANGUAGE` | `0A000` | |
| Polymorphic arguments (`anyelement`) in your own functions | `42704` | One function for each type |
| `EXPLAIN` as XML or YAML | `0A000` | `FORMAT JSON` |
| Array literals with bounds, `'[2:4]={…}'` | `0A000` | |
| `lo_import`, `lo_export` (server filesystem access) | `0A000` | Stream bytes with `lo_create`/`lo_open`/`lo_write`/`lo_read` |
| Third-party dynamically loaded C extensions (e.g. `postgis`) | `0A000` | Built-in extensions ([list](ddl-and-schema.md#extensions)) |

## Silent differences {#silent}

No error tells you about these. Check for them when you move an application from PostgreSQL.

| You write | What happens |
| --- | --- |
| `SET` of a PostgreSQL setting that is [not used here](system-catalogs-and-gucs.md#gucs), such as `work_mem` | Accepted, no effect. An unknown name is `42704` |
| Too many parameters in Bind | The extra values are ignored |
| `1`, `2 + 3` and other whole numbers without a cast | They are `bigint`, where PostgreSQL has `integer`. Drivers that read `int8` as text or big integers show it; write `1::int` |
| `SELECT 1.0::float8` | The text is `1.0`, not `1`; see [text formats](types-and-operators.md#literals) |
| `SELECT * FROM t ORDER BY name` with a column declared `COLLATE "C"` | The collation of the column is ignored; write `ORDER BY t.name` |
| `DROP … IF EXISTS`, `CREATE … IF NOT EXISTS` that skips | No notice |
| `COMMENT ON FUNCTION f(int)` when there is no such function | Nothing is stored |

## Error recovery playbook {#playbook}

Read the code first, then the message. All codes: [SQLSTATE table](system-catalogs-and-gucs.md#sqlstates).

### What to do next {#playbook-actions}

| Code | Repeat the same statement? | Action |
| --- | --- | --- |
| `40001`, `40P01` | Yes, the **whole transaction** | Up to 5 times, with a random wait that grows |
| `55P03`, `55006` | Yes, after a wait | End other transactions first |
| `57014` | Only if you did not cancel it | Raise `statement_timeout`, or add an index (`EXPLAIN ANALYZE`) |
| `53300` | Yes, after a wait | Smaller pool |
| `25P02` | No | `ROLLBACK`, find the **first** error |
| `23505`, `23503`, `23502`, `23514`, `23P01` | No | Change the data |
| `42601`, `0A000` | No | Rewrite with [this table](#boundaries) |
| `42P01`, `42703`, `42883`, `42704` | No | Check the name in this reference; add casts |
| `28000`, `28P01`, `08P01` | No | Correct URL, role or TLS |
| `25006` | No | The transaction is `READ ONLY`, or the server is a standby: send writes to the primary |
| `58030` | After the cause is gone | The transaction was not stored. Free disk space |
| `XX001` | No | Stop, copy the directory, [restore](storage-durability-and-pitr.md#backup-choice) |
| Connection lost | Yes, if repeating is safe | A `COMMIT` without an answer may have been stored: check first |

### By symptom {#playbook-symptoms}

| Symptom | Cause | Fix |
| --- | --- | --- |
| `42P01` for a catalog | The tool reads one that does not exist | [Driver table](c-abi-and-connectors.md#drivers), [replacements](system-catalogs-and-gucs.md#missing-relations) |
| `pg_restore -j` fails with `no unique constraint matching` or `relation … does not exist` | Parallel restore in the wrong order | [Restore without `-j`](storage-durability-and-pitr.md#pg-dump) |
| `42704 unrecognized configuration parameter` | The tool sets or reads a setting that does not exist, also at connect | Remove it from the URL or the options of the driver |
| `42883` with `text` in the argument list | Parameter without a type | Add `::int`, `::uuid`, … |
| `42P10` at `ON CONFLICT` | No matching unique index | `CREATE UNIQUE INDEX` with the same columns and `WHERE` |
| `0A000 cached plan must not change result type` | Schema changed under a prepared statement | Prepare again; avoid `SELECT *` |
| Lower-case names in results, `42P01` for `"User"` | Quoted names keep their case | Use the same quotes everywhere |
| Data is gone after a restart | `--memory`, or OPFS without `save()` | `--dir`; [OPFS](wasm-js-and-opfs.md#opfs) |
| `… is already owned by another running Bloodgres server` | Lock of the directory | Connect to the running server, or stop it |
| `… is locked by a running Bloodgres server` | `dump` or `snapshot` while it runs | Use [`pg_dump`](storage-durability-and-pitr.md#pg-dump), stop it, or use [archiving](storage-durability-and-pitr.md#archive) |
| Commits were lost, or `XX001`, after two programs used one directory | `Server::open` or the C ABI without a lock | Use [`shared()`](rust-api-and-cli.md#shared) or `serve` |
| All connections end at once | The owner process ended, or the engine crashed | Start again; the WAL is replayed. Read standard error |
| `Bloodgres engine is poisoned` | A crash inside the engine | Close it, open it again, report the statement |
| The standby is empty | It began after the primary was restarted | [Seed it](replication-and-cdc.md#seed) |
| A slot delivers nothing | It was created after the change, or the change left the log in memory | [Slots](replication-and-cdc.md#slots) |
| Vector search is slow | The query does not match the index | `ORDER BY embedding <=> $1 LIMIT n` with the operator class of the index; [HNSW](ddl-and-schema.md#hnsw) |
| Row-level security shows all rows | You are superuser, or the owner without `FORCE` | [RLS](security-auth-and-rls.md#rls) |
| `Illegal instruction` at start | CPU without x86-64-v3 | [Platforms](c-abi-and-connectors.md#platforms) |

### Report a problem {#report}

Give the statement, the SQLSTATE and message, the text after `Blood runtime trap`, the output of `bloodgres --version`, and whether the engine was native or WASM. A trap names the source file and line.
