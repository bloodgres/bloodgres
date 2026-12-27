---
title: Wire protocol, compatibility boundaries and error recovery
description: PostgreSQL v3 protocol messages that Bloodgres accepts and sends, parameter type inference, binary formats, COPY framing, cancel, limits, every unsupported feature with its error code, and a playbook from error to fix.
canonical_url: https://luis-silva.me/bloodgres/docs/wire-protocol-and-troubleshooting.md
order: 14
applies_to: Bloodgres engine 0.5.0 (Phases 0-13); protocol version 3.0
scope: Startup, TLS request, simple and extended query, message table, inference for OID 0, codecs, COPY, notifications, cancel, limits, Phases 14 to 18, silent differences, error recovery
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
| Parameters used | `user`, `database`, `application_name`. Others are ignored, `options` too |
| Missing `database` | Database `postgres` (PostgreSQL takes the user name) |
| Unknown database | **Created** at connect. On a standby: `25006` |
| Unknown role | `28000` |
| Password | Cleartext or SCRAM on TCP; none on the Unix socket and in process. See [authentication](security-auth-and-rls.md#auth-modes) |
| `replication` parameter | Starts [replication mode](replication-and-cdc.md#protocol) |

After login the server sends `AuthenticationOk`, these `ParameterStatus` values, `BackendKeyData` and `ReadyForQuery`:

| Parameter | Value |
| --- | --- |
| `server_version` | `16.0 (Bloodgres)` |
| `server_encoding`, `client_encoding` | `UTF8` |
| `DateStyle` | `ISO, MDY` |
| `TimeZone` | `UTC` |
| `integer_datetimes` | `on` |
| `standard_conforming_strings` | `on` |

`SET` does not send a new `ParameterStatus`.

## Messages {#messages}

| From client | Tag | Behavior |
| --- | --- | --- |
| Query | `Q` | One or more statements; see [several statements](#simple-query) |
| Parse | `P` | One statement; two give `42601`. An existing name is **replaced** without an error |
| Bind | `B` | Text and binary parameters and results. **The number of parameters is not checked**: a missing one is `NULL`, an extra one is ignored |
| Describe | `D` | `S` statement: parameter types, then columns with format 0. `P` portal: columns with the formats of Bind |
| Execute | `E` | Runs to the end. **The row limit is ignored**; `PortalSuspended` is never sent |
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

Error fields: `S` and `V` severity, `C` SQLSTATE, `M` message, `R` routine. There is **no** detail, hint, position, table, column or constraint field. DO NOT read the constraint name from a field: it is only in the message text.

### Simple query with several statements {#simple-query}

- The statements of one `Query` message run in one implicit transaction. When one fails, all are undone and the rest is skipped, **also a `ROLLBACK` at the end**.
- With `BEGIN` in the text, the failed transaction stays open in state `E`: send `ROLLBACK` in a new message.

### Extended query {#extended-query}

- After an error, messages are ignored until `Sync`.
- When the schema changes, a named statement is planned again at `Bind`. If the result types changed: `0A000`, message `cached plan must not change result type`, routine `RevalidateCachedQuery`. Prepare it again.
- [`PREPARE`, `EXECUTE` and `DEALLOCATE`](sql-syntax-and-dml.md#sql-prepare) work as SQL text too. `DECLARE CURSOR` gives `0A000`.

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

Places that surprise, because the type is `text` or wrong. Write a cast:

| Statement | Type taken | Write |
| --- | --- | --- |
| `SELECT $1 + $2` | `text` | `$1::int + $2::int` |
| `INSERT INTO t (n) SELECT $1` | `text` | `SELECT $1::int` |
| `coalesce($1, n)` | `text` | `coalesce($1::int, n)` |
| `ts > now() - $1` | `timestamptz` | `now() - $1::interval` |
| `CASE WHEN $1 THEN …` | `text` | `$1::boolean` |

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
| One-dimensional arrays, ranges, `inet`, `cidr` | PostgreSQL form |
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

Version 0.5.0 contains Phases 0 to 13. Phases 14 to 18 are planned and lead to `v1.0`. Each table gives the answer of version 0.5.0.

### Phase 14: schemas and DDL {#phase-14}

| Feature | Today | Instead |
| --- | --- | --- |
| `CREATE SCHEMA`, `DROP SCHEMA`, `ALTER SCHEMA` | `0A000` | One schema `public`; a database for each tenant, or a tenant column with RLS |
| `search_path` | Accepted; names still resolve to `public` | |
| `GRANT` on columns | `0A000` | A view |
| `ALTER ROLE … SET` | `0A000` | `SET` after connecting |
| `CREATE TABLE (LIKE t)` | `0A000` | Write the columns |
| `ALTER COLUMN … TYPE … USING` | `0A000` | New column, `UPDATE`, drop the old one. Without `USING` it works for allowed casts |
| `ALTER TYPE … ADD VALUE … BEFORE` or `AFTER` | `0A000` | Add at the end |
| Sequence `INCREMENT` other than 1, `MINVALUE` other than 1, `CYCLE` | `0A000` | |
| Sequence `MAXVALUE`, `AS type`; `OWNED BY` in `CREATE SEQUENCE` | **Accepted, no effect** | `CHECK` on the column; `ALTER SEQUENCE … OWNED BY` |
| `INHERITS` | **Accepted, no effect** | Partitions |
| `CREATE RULE` | `0A000` | Triggers |

### Phase 15: queries {#phase-15}

| Feature | Today | Instead |
| --- | --- | --- |
| Window frames `ROWS`, `RANGE`, `GROUPS`; named windows | `0A000` | Default frame; self-join |
| `NATURAL JOIN`, joins in parentheses | `0A000` | `JOIN … USING`; a subquery |
| `UPDATE … SET (a, b) = (…)` | `0A000` | `SET a = …, b = …` |
| `MERGE … WHEN NOT MATCHED BY SOURCE` | `0A000` | A separate `DELETE` |
| `BETWEEN SYMMETRIC` | `0A000` | `least` and `greatest` |
| Nested arrays `ARRAY[[1,2],[3,4]]` | `42601` | `jsonb` |
| Array slices, `[2:4]={…}` | `0A000` | `unnest … WITH ORDINALITY` |
| `to_char` of numbers | `0A000` | `round(x, 2)::text` |
| Regex back references and lookaround | `0A000` | |

### Phase 16: types and indexes {#phase-16}

| Feature | Today | Instead |
| --- | --- | --- |
| Composite types, range types of your own | `0A000` | Columns, `jsonb` |
| `CREATE DOMAIN` | `0A000` | `CHECK` on the column |
| Multiranges, `money`, `bit`, `macaddr`, `point` and other geometric types | `42704` | `numeric`, `text`, two columns |
| `COLLATE` | **Accepted, no effect** | `lower()`; the order is by bytes |
| `hash` and `brin` indexes | `0A000` | `btree` |
| `gist`, `spgist`, `ivfflat` indexes, `INCLUDE`, operator classes of B-trees | **Accepted** as another index or ignored; see [indexes](ddl-and-schema.md#indexes) | |

### Phase 17: PL/pgSQL and extensions {#phase-17}

| Feature | Today | Instead |
| --- | --- | --- |
| `INSTEAD OF` triggers | `0A000` | Write to the table |
| `REFERENCING` transition tables | `0A000` | Row triggers |
| Row triggers on a partitioned table | `0A000` | On each partition |
| `RETURN NEXT`, `RETURN QUERY` in PL/pgSQL | `0A000` | `LANGUAGE sql` with `RETURNS TABLE` |
| `f(a => 1)` for your functions | `0A000` | Arguments by position |
| `CREATE PROCEDURE`, `CALL` | `0A000` | `SELECT f()`; `DO` |
| `CREATE EXTENSION` with any name | **Accepted, adds nothing** | Check the [function list](functions-and-aggregates.md#absent) |
| `hstore` type, `gen_salt`, … | `42704`, `42883` | `jsonb`; hash in the application |

### Phase 18: v1.0 {#phase-18}

| Feature | Today | Instead |
| --- | --- | --- |
| Foreign data wrappers | `0A000` | `COPY` |
| Large objects `lo_*` | `42883` | `bytea` |
| `PREPARE TRANSACTION` | `42601` | Outbox table |
| `COMMIT PREPARED`, `ROLLBACK PREPARED` | **Read as `COMMIT`, `ROLLBACK`** | DO NOT send them |
| Frozen formats of files, ABI and wire | Not promised before `v1.0` | Keep SQL dumps for upgrades |

### No phase given {#no-phase}

| Feature | Today | Instead |
| --- | --- | --- |
| `FETCH FIRST n ROWS`, `WITH TIES`, `TABLESAMPLE`, `SIMILAR TO` | `42601` | `LIMIT`; `~` |
| `ROLLUP`, `CUBE`, `GROUPING SETS` | `42883`, `42703` | `UNION ALL` |
| `DECLARE`, `FETCH`, `MOVE`, `CLOSE` as SQL | `0A000` | `LIMIT` with a key; a portal with a row limit |
| Expressions as arguments of [`EXECUTE`](sql-syntax-and-dml.md#sql-prepare) | `42601` | Constants; driver parameters |
| `SET TRANSACTION SNAPSHOT`, so `pg_dump -j` | `42601` | `pg_dump` without `-j` |
| `CREATE TABLE AS` | `0A000` | `CREATE TABLE`, then `INSERT … SELECT` |
| `REINDEX`, `CLUSTER`, `TABLE t` | `0A000` | |
| `CREATE PUBLICATION`, `SUBSCRIPTION`, `AGGREGATE`, `OPERATOR`, `CAST`, `COLLATION`, `STATISTICS`, `TABLESPACE`, `EVENT TRIGGER`, `LANGUAGE` | `0A000` | |
| `INSERT` or `UPDATE` through a view | `42809` | Write to the table |
| `JSON_TABLE`, `jsonb_path_query` | `42883` | `jsonb_array_elements`, `->`, `#>>` |

These work since version 0.5.0: [`LOCK TABLE`](transactions-mvcc-and-locking.md#lock-table), [`PREPARE` and `EXECUTE`](sql-syntax-and-dml.md#sql-prepare), stored [comments](ddl-and-schema.md#comments), and [`pg_dump` and `pg_restore`](storage-durability-and-pitr.md#pg-dump).

## Silent differences {#silent}

No error tells you about these. Check for them when you move an application from PostgreSQL.

| You write | What happens |
| --- | --- |
| `BEGIN READ ONLY` | Writes still work |
| `CREATE TEMP TABLE`, `UNLOGGED` | A normal, durable table that everyone sees |
| `SET timezone = '…'` | Output stays in UTC |
| `SET wrong_name = 1` | Accepted |
| `CREATE EXTENSION postgis` | Accepted, adds nothing |
| `x::varchar(3)`, `timestamp(3)` | Not cut, not rounded |
| `citext` column | Compares with case |
| `RAISE NOTICE` | The client gets no message |
| Too few parameters in Bind | `NULL` |
| `ORDER BY name` | Order by bytes: `Z` comes before `a` |
| `CREATE TABLE … INHERITS (p)` | No columns, no inheritance |
| `COLLATE "x"` anywhere, also with a name that does not exist | Order by bytes |
| `CREATE SEQUENCE … MAXVALUE n`, `AS int`, `OWNED BY t.c` | No limit, `bigint`, no owner |
| `COMMENT ON FUNCTION f(int)` when there is no such function | Nothing is stored |
| `SET idle_in_transaction_session_timeout`, `SET transaction_timeout` | Nothing is ever ended |
| `SELECT * FROM pg_settings`, `pg_operator`, `pg_cast`, … | [Always no rows](system-catalogs-and-gucs.md#empty-relations) |
| `'f(int)'::regprocedure`, `'f'::regproc` | The text comes back without a check. Use `to_regprocedure` |
| Open transaction that has only read a table | Does not stop `LOCK TABLE … ACCESS EXCLUSIVE` of another session |

> A function `LANGUAGE sql … RETURNS void` crashes the engine when it is called. DO NOT create one. Use `RETURNS int` with `SELECT 1` at the end, or PL/pgSQL.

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
| `25006` | No | Send writes to the primary |
| `58030` | After the cause is gone | The transaction was not stored. Free disk space |
| `XX001` | No | Stop, copy the directory, [restore](storage-durability-and-pitr.md#backup-choice) |
| Connection lost | Yes, if repeating is safe | A `COMMIT` without an answer may have been stored: check first |

### By symptom {#playbook-symptoms}

| Symptom | Cause | Fix |
| --- | --- | --- |
| `42P01` for `pg_locks`, `pg_indexes`, `pg_cursors` or another catalog | The tool reads catalogs that do not exist | [Driver table](c-abi-and-connectors.md#drivers), [replacements](system-catalogs-and-gucs.md#missing-relations) |
| `42883 … pg_collation_is_visible`, `unnest(int2vector)` | Reflection of an ORM reads columns or indexes | Turn reflection off; write migrations in SQL |
| `42883 … to_regtype`, or `22P02 invalid integer` for `'name'::regtype` | The driver looks up a type by name | Turn the type lookup off, or cast the column to `text` |
| `42883 … current_schema()` | `SELECT * FROM current_schema()`, as TypeORM sends it | Another library; `SELECT current_schema()` works |
| `pg_restore -j` fails with `no unique constraint matching` or `relation … does not exist` | Parallel restore in the wrong order | [Restore without `-j`](storage-durability-and-pitr.md#pg-dump) |
| `42704 … server_version_num` | Prisma Migrate and some tools | `server_version`; Prisma Client works |
| `42704 unrecognized configuration parameter` | The tool reads a setting that does not exist | Ask for `server_version` in place of `server_version_num` |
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
