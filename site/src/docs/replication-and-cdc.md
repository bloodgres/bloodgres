---
title: Replication, standbys and change data capture
description: Physical streaming to read-only Bloodgres standbys, promotion, replication slots, test_decoding and pgoutput change streams, the walsender protocol, and what differs from PostgreSQL.
canonical_url: https://bloodgres.github.io/bloodgres/docs/replication-and-cdc.md
order: 9
applies_to: Bloodgres engine 0.7.0 (Phases 0-18). Streaming needs the native Rust server or CLI; slot functions work in every engine
scope: Standby setup, promotion, read-only errors, slots, logical decoding by SQL and by protocol, replication commands, message layouts, limits
related: [storage-durability-and-pitr.md](storage-durability-and-pitr.md), [rust-api-and-cli.md](rust-api-and-cli.md), [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md), [security-auth-and-rls.md](security-auth-and-rls.md)
sources: blood/pkg/bloodgres/src/repl13.blood, crates/bloodgres/src/repl.rs, crates/bloodgres/src/server.rs, crates/bloodgres/tests/phase13_repl_pitr.rs
---

# Replication, standbys and change data capture

## What works with what {#compatibility}

| Combination | Works |
| --- | --- |
| Bloodgres primary, Bloodgres standby | Yes: physical streaming |
| Bloodgres primary, PostgreSQL standby | **No.** The physical stream carries Bloodgres WAL v3 frames |
| PostgreSQL primary, Bloodgres standby | **No**, for the same reason |
| Bloodgres primary, client that polls slot functions with SQL | Yes |
| Bloodgres primary, client that reads `test_decoding` over streaming | Yes: one text line in each message |
| Bloodgres primary, client that expects **binary** `pgoutput` (PostgreSQL subscriptions, Debezium, most CDC libraries) | **No.** The `pgoutput` plugin here sends text lines; see [formats](#cdc-formats) |
| `CREATE PUBLICATION`, `CREATE SUBSCRIPTION` | `0A000` |
| `pg_recvlogical` with `test_decoding` | Yes |
| `pg_receivewal`, `pg_basebackup` | **No.** They first send `SHOW data_directory_mode`, which fails in physical mode |
| `psycopg2` `LogicalReplicationConnection` with `test_decoding` | Yes, tested; see [the example](#copyboth) |
| Synchronous replication, cascading standby settings | Not supported. All replication is asynchronous |

## Run a standby {#standby}

```sh Primary and standby on one machine
rm -f ./primary.env
bloodgres serve --dir ./primary --ready-file ./primary.env &
until [ -s ./primary.env ]; do sleep 0.05; done
TCP_URL=$(grep ^TCP_URL= ./primary.env | cut -d= -f2-)
bloodgres serve --dir ./standby --replica-of "$TCP_URL" --ready-file ./standby.env
```

```rust The same in Rust
use bloodgres::{Server, ServerConfig};

let primary = Server::open("./primary")?;
let config = ServerConfig::new().with_replica_of(primary.tcp_url("postgres"));
let standby = Server::in_memory_builder().config(config).build()?;
assert!(standby.is_standby());
standby.promote()?;                                          // now accepts writes
```

Quote the URL in the shell: the socket form contains `?` and `&`.

| Property | Value |
| --- | --- |
| Primary URL | `postgres://user:password@host:port/db`, or with `?host=/socket/dir`. Default port 5432 |
| TLS to the primary | **Not supported.** `sslmode=prefer`, `require`, `verify-ca`, `verify-full` and `channel_binding=require` are refused at start. Use loopback, a Unix socket or your own encrypted tunnel, with `sslmode=disable` |
| Login | Must be a superuser on the primary: `42501` otherwise |
| Standby storage | In memory, or a directory with `--dir` |
| Start | Reads WAL from its own last position, then follows. The standby is ready before it has caught up |
| Reconnect | Automatic: 50 ms up to 1 s between tries, connect timeout 5 s |
| Primary gone | The standby keeps serving reads |
| `application_name` on the primary | `standby` in `pg_stat_replication`, state `streaming`, `sync_state` `async` |
| CLI flags that conflict | `--replica-of` with `--db` |

A standby lags behind. Read your own writes on the primary, or compare `pg_last_wal_replay_lsn()` on the standby with `pg_current_wal_lsn()` on the primary.

### Seed a standby first {#seed}

The primary can only stream WAL that it still has: the last 256 frames or 8 MiB in memory, `wal.bg`, and its archive directory. A checkpoint empties `wal.bg`, and a restart empties the memory part.

**A new standby of a primary that has restarted stays empty and reports no error.** The same can happen to a standby that was away for a long time: it stops moving. Always compare a row count or `pg_last_wal_replay_lsn()` after you attach one.

| Way | How |
| --- | --- |
| Seed from an image (works always) | Stop the primary, `bloodgres snapshot`, start it again, `bloodgres restore` into the standby directory, start the standby with `--dir` and `--replica-of`. A running Rust primary can use `Engine::dump_image()` instead of the stop |
| Archive from the first day | Run the primary with `--archive-dir` from its first start and keep every segment. Then an empty standby can catch up by itself |

```sh Seed a standby from an image
bloodgres snapshot --dir ./primary --out seed.bg          # primary stopped
bloodgres restore --in seed.bg --dir ./standby
rm -f ./primary.env
bloodgres serve --dir ./primary --ready-file ./primary.env &
until [ -s ./primary.env ]; do sleep 0.05; done
TCP_URL=$(grep ^TCP_URL= ./primary.env | cut -d= -f2-)
bloodgres serve --dir ./standby --replica-of "$TCP_URL" --ready-file ./standby.env &
```

### What a standby allows {#standby-rules}

| Statement | Result on a standby |
| --- | --- |
| `SELECT`, `COPY TO`, `EXPLAIN`, `SET`, `BEGIN`, `LISTEN`, `CHECKPOINT`, `PREPARE`, advisory locks, `LOCK TABLE` in `ACCESS SHARE` or `ROW SHARE` mode, `pg_dump` | Work |
| `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, DDL | `25006` |
| `SELECT ... FOR UPDATE` or `FOR SHARE` | `25006` |
| `nextval()`, `NOTIFY`, `DO`, `VACUUM`, `ANALYZE` | `25006` |
| Slot create, drop, or `pg_logical_slot_get_changes` | `25006` |
| Connect to a database that does not exist | Connection closed (`25006`: a primary would create the database) |

Message: `cannot execute % in a read-only transaction`.

### Promotion {#promotion}

| Way | Call |
| --- | --- |
| Rust server | `server.promote()`: stops the receiver, then makes the engine writable |
| Rust engine | `engine.promote()` or `engine.set_standby(false)` |
| CLI | `bloodgres serve --dir ./standby --promote` (clears `standby.signal` and promotes the standby to a writable primary on a new timeline) |
| SQL | None. `pg_promote()` does not exist (`42883`) |

Promotion increases the timeline by one. Nothing stops the old primary: make sure that it is down before you promote. There is no automatic failover and no rewind; to use an old primary as a standby, [seed](#seed) it again from the new primary.

## Position functions {#lsn-functions}

| Function | Returns |
| --- | --- |
| `pg_current_wal_lsn()` | Last commit position, `X/Y` text. It also counts in an in-memory engine: a new one starts near `0/6C` and moves with each commit |
| `pg_last_wal_receive_lsn()`, `pg_last_wal_replay_lsn()` | Position of the standby; `NULL` on a server that never replayed |
| `pg_is_in_recovery()` | `true` on a standby |
| `pg_switch_wal()` | Checkpoint and archive; returns the position. Superuser |

An LSN is `text` here. The type `pg_lsn` and `pg_wal_lsn_diff()` do not exist: compare the numbers in the client.

## Replication slots {#slots}

| Function | Returns |
| --- | --- |
| `pg_create_logical_replication_slot(name, plugin)` | `slot_name`, `lsn` |
| `pg_create_physical_replication_slot(name)` | `slot_name`, `lsn` |
| `pg_drop_replication_slot(name)` | empty |
| `pg_logical_slot_peek_changes(name, upto_lsn, upto_nchanges)` | Rows `lsn`, `xid`, `data`; the slot does not move |
| `pg_logical_slot_get_changes(name, upto_lsn, upto_nchanges)` | Same rows; the slot moves past them |

Write `SELECT * FROM pg_create_logical_replication_slot(...)` to get two columns. In the select list the result is one text such as `(cdc,0/108)`. The extra arguments of PostgreSQL (`temporary`, `twophase`, plugin options) are not accepted.

| Condition | SQLSTATE |
| --- | --- |
| Plugin other than `test_decoding` or `pgoutput` | `0A000` |
| Slot exists | `42710` |
| Slot missing | `42704` |
| Physical slot read as logical | `42809` |
| Slot of another database | `55000` |
| Name empty or over 63 bytes | `22023`. Other characters are not checked |
| Not a superuser | `42501` |
| `DROP DATABASE` with a logical slot | `55006` |

Limits: 256 slots. The log of logical changes is kept **in memory** and holds at most 4096 transactions or 16 MiB. When it is full, the oldest transactions are dropped without an error, even if no consumer has read them. It is not kept after a restart. DO NOT use a slot as a durable queue: read it often, and keep an outbox table when no event may be lost.

## Read changes with SQL {#cdc-sql}

```sql
CREATE TABLE item (id int PRIMARY KEY, name text);
SELECT slot_name FROM pg_create_logical_replication_slot('cdc', 'test_decoding'); -- => cdc
INSERT INTO item VALUES (1, 'it''s');
UPDATE item SET name = NULL WHERE id = 1;
DELETE FROM item WHERE id = 1;
SELECT count(*) FROM pg_logical_slot_peek_changes('cdc', NULL, NULL);             -- => 9
SELECT data FROM pg_logical_slot_get_changes('cdc', NULL, NULL) WHERE data LIKE 'table%'; -- => table public.item: INSERT: id[integer]:1 name[text]:'it''s' / table public.item: UPDATE: id[integer]:1 name[text]:null / table public.item: DELETE: id[integer]:1
SELECT count(*) FROM pg_logical_slot_get_changes('cdc', NULL, NULL);              -- => 0
SELECT pg_create_logical_replication_slot('w', 'wal2json');                       -- ERROR 0A000
SELECT * FROM pg_logical_slot_get_changes('nope', NULL, NULL);                    -- ERROR 42704
SELECT pg_drop_replication_slot('cdc');
```

Changes made before the slot existed are not in it. DDL is not in the stream. `upto_nchanges` counts lines, including `BEGIN` and `COMMIT`, and may stop inside a transaction; the next call goes on from there. (PostgreSQL always finishes the transaction.)

## Output formats {#cdc-formats}

| Event | `test_decoding` | `pgoutput` (text, not the PostgreSQL binary format) |
| --- | --- | --- |
| Begin | `BEGIN 23` | `B 0/3FA 23` |
| Table description | none | `R 20000 public.t id:23,v:25` (table OID, name, `column:type OID`) |
| Insert | `table public.t: INSERT: id[integer]:3 v[text]:'it''s'` | `I 20000 id=3 v='it''s'` |
| Update | `table public.t: UPDATE: id[integer]:3 v[text]:'u'` | `U 20000 id=3 v='u'` |
| Delete | `table public.t: DELETE: id[integer]:3` | `D 20000 id=3` |
| Truncate | `table public.t: TRUNCATE: (no-flags)` | `T 20000` |
| Commit | `COMMIT 23` | `C 0/3FA 23` |

| Rule | Detail |
| --- | --- |
| Null | `null` in `test_decoding`, `NULL` in `pgoutput` |
| Quotes | Single quotes, doubled inside. Integers, floats, numerics and booleans (`t`, `f`) have none |
| Update | New values of all columns. Old values are not sent; `REPLICA IDENTITY` has no effect |
| Update that changes the primary key | Arrives as `DELETE` of the old key and `INSERT` of the new row |
| Delete | Only the primary key; all columns when the table has none |
| Order | Commit order. All changes of a transaction are together |

## Streaming protocol {#protocol}

Send `replication` in the startup message:

| Value | Mode |
| --- | --- |
| `true`, `on`, `yes`, `1` | Physical: replication commands only. SQL gives `42601` |
| `database` | Logical: replication commands and normal SQL in one database |
| Anything else | `22023` |

Only the simple query protocol carries replication commands.

| Command | Result |
| --- | --- |
| `IDENTIFY_SYSTEM` | One row: `systemid`, `timeline`, `xlogpos`, `dbname` |
| `TIMELINE_HISTORY n` | `n` from 2 to the current timeline; else `58P01` |
| `CREATE_REPLICATION_SLOT name [TEMPORARY] PHYSICAL [RESERVE_WAL]` | One row: `slot_name`, `consistent_point`, `snapshot_name` (null), `output_plugin` |
| `CREATE_REPLICATION_SLOT name [TEMPORARY] LOGICAL plugin [options]` | Same. Snapshot, `TWO_PHASE` and `FAILOVER` options are accepted and have no effect. On a physical connection: `0A000` |
| `DROP_REPLICATION_SLOT name [WAIT]` | Command tag |
| `START_REPLICATION [SLOT name] [PHYSICAL] X/Y [TIMELINE n]` | Starts CopyBoth with WAL frames |
| `START_REPLICATION SLOT name LOGICAL X/Y [(options)]` | Starts CopyBoth with text lines. Options such as `proto_version` and `publication_names` are accepted and **ignored**: every table is sent |
| `BASE_BACKUP`, `READ_REPLICATION_SLOT`, `ALTER_REPLICATION_SLOT` | `42601` |

| Error in `START_REPLICATION` | SQLSTATE |
| --- | --- |
| Position is not `X/Y` | `22P02` |
| Position ahead of the server | `22023` |
| Wrong timeline | `22023` |
| Slot missing, or wrong kind | `42704`, `42809` |
| WAL at that position is gone | `58030` |

### Messages inside CopyBoth {#copyboth}

The server answers `W` (CopyBothResponse). After that every `d` (CopyData) message holds one of these. Integers are big-endian; times are microseconds since 2000-01-01 UTC.

| Tag | Direction | Layout |
| --- | --- | --- |
| `w` XLogData | server | `start:u64`, `end:u64`, `time:i64`, payload |
| `k` keepalive | server | `end:u64`, `time:i64`, `reply_requested:u8`. Every 5 s |
| `r` status | client | `write:u64`, `flush:u64`, `apply:u64`, `time:i64`, `reply:u8` (34 bytes with the tag) |

| Rule | Detail |
| --- | --- |
| Payload, physical | One or more WAL v3 frames |
| Payload, logical | One text line of the plugin |
| Confirming | The slot moves only when the client sends `r` with a flush position |
| Flow control | Transactions of any size stream whole without deadlocking at 4096 lines; active slots enforce single-consumer exclusion (`55006`); unread changes survive clean restart via `BGLC` |
| End | Client sends `c` (CopyDone); the server answers `c` and the tag `START_REPLICATION` |

Every line of a transaction has the same position. Confirm only after you have handled the `COMMIT` line: confirming at `BEGIN` skips the rest of that transaction after a reconnect. A client that never confirms stops getting changes after 4096 lines.

```python Minimal logical consumer with psycopg2 and test_decoding
import os
import psycopg2
from psycopg2.extras import LogicalReplicationConnection

conn = psycopg2.connect(os.environ["TCP_URL"], connection_factory=LogicalReplicationConnection)
cur = conn.cursor()
cur.create_replication_slot("cdc", output_plugin="test_decoding")
cur.start_replication(slot_name="cdc", decode=True, status_interval=1)

def on_message(msg):
    print(msg.payload)
    if msg.payload.startswith("COMMIT"):
        msg.cursor.send_feedback(flush_lsn=msg.data_start)

cur.consume_stream(on_message)
```

## Monitoring {#monitoring}

| View | Columns |
| --- | --- |
| `pg_stat_replication` (primary) | `pid`, `usename`, `application_name`, `state`, `sent_lsn`, `write_lsn`, `flush_lsn`, `replay_lsn`, `sync_state` |
| `pg_replication_slots` | `slot_name`, `plugin`, `slot_type`, `database`, `active`, `active_pid`, `restart_lsn`, `confirmed_flush_lsn` |

Other PostgreSQL columns such as `client_addr`, `replay_lag` and `wal_status` do not exist (`42703`).

## Embedding without a server {#engine-level}

The Rust engine offers the parts of the protocol for your own transport:

| Call | Use |
| --- | --- |
| `primary.wal_read_since(lsn)` | WAL frames after `lsn`, at most 64 MiB; empty when there is nothing new |
| `standby.set_standby(true)` | Turn on read-only mode first |
| `standby.apply_wal_frames(&bytes)` | Checks and applies; returns the new LSN |

The sources are those listed under [seeding](#seed). A position that is too old fails; start again from an image (`dump_image`, `from_image`). In one group of frames each frame must follow the one before it exactly.

## Limits {#limits}

| Limit | Value |
| --- | --- |
| Slots | 256 |
| WAL kept in memory for streaming | 256 frames, 8 MiB |
| One stream message | 4 MiB |
| Logical change log | 4096 transactions, 16 MiB |
| Batch of logical changes | 256 rows |
| Keepalive from the server | 5 s |
| Status from a Bloodgres standby | 2 s |
