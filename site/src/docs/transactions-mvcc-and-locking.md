---
title: Transactions, MVCC and locking
description: Isolation levels, snapshots, savepoints, row locks, LOCK TABLE, advisory locks, deadlocks, timeouts and notifications in Bloodgres, with the retry rule for every concurrency SQLSTATE.
canonical_url: https://bloodgres.github.io/bloodgres/docs/transactions-mvcc-and-locking.md
order: 6
applies_to: Bloodgres engine 0.7.0 (Phases 0-18); native server and in-process sessions. WASM runs one engine per instance
scope: Transaction statements, isolation, serializable conflicts, savepoints, transactional DDL, deferred constraints, row, table and advisory locks, deadlocks, timeouts, cancellation, retry rules
related: [sql-syntax-and-dml.md](sql-syntax-and-dml.md), [storage-durability-and-pitr.md](storage-durability-and-pitr.md), [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md), [rust-api-and-cli.md](rust-api-and-cli.md)
sources: blood/pkg/bloodgres/src/engine.blood, blood/pkg/bloodgres/src/session_state.blood, blood/pkg/bloodgres/src/ssi10.blood, blood/pkg/bloodgres/src/lock6b.blood, blood/pkg/bloodgres/src/storage.blood, blood/pkg/bloodgres/src/groupcommit.blood, crates/bloodgres/src/server.rs
---

# Transactions, MVCC and locking

## Locks after an error, and read-only transactions {#key-differences}

1. **Send `ROLLBACK` immediately after any error in a transaction.** A failed transaction keeps its row locks until the `ROLLBACK` arrives. PostgreSQL frees them at the moment of the error. After a deadlock error (`40P01`) the other transaction stays blocked until the victim rolls back.
2. **`READ ONLY` is enforced, as in PostgreSQL.** After `BEGIN READ ONLY`, DML, DDL, `TRUNCATE`, `COMMENT ON`, `nextval` and `SELECT ... FOR UPDATE` fail with `25006`. The message names the kind of statement, `cannot execute DML in a read-only transaction`, where PostgreSQL writes `INSERT`. A [standby](replication-and-cdc.md#standby) also rejects writes with `25006`.

## Transaction statements {#statements}

| Statement | Behaviour |
| --- | --- |
| `BEGIN [WORK \| TRANSACTION] [modes]`, `START TRANSACTION [modes]` | Inside a transaction: does nothing, no warning |
| `COMMIT`, `END` | On a failed transaction the tag is `ROLLBACK`: **check the tag**. Outside a transaction it succeeds silently |
| `ROLLBACK`, `ABORT` | Outside a transaction it succeeds silently |
| `COMMIT AND CHAIN`, `ROLLBACK AND CHAIN` | Starts the next transaction with the same modes; outside a transaction `25P01` |
| `SAVEPOINT name` | At most 128 per transaction (`54000`); outside a transaction `42601` |
| `ROLLBACK TO [SAVEPOINT] name` | Also repairs a failed transaction. Unknown name: `3B001`. Another word behind `ROLLBACK` or `COMMIT`: `42601` |
| `RELEASE [SAVEPOINT] name` | Unknown name: `3B001` |
| `SET TRANSACTION ISOLATION LEVEL ...` | Before the first query, otherwise `25001` |
| `SET TRANSACTION { READ ONLY \| READ WRITE }` | `READ ONLY` works at any time; `READ WRITE` only before the first query (`25001`) |
| `SET SESSION CHARACTERISTICS AS TRANSACTION ...` | Default for the session; same as `default_transaction_isolation` and `default_transaction_read_only` |
| `SET CONSTRAINTS { ALL \| name, ... } { DEFERRED \| IMMEDIATE }` | Unknown constraint: `42704`; not deferrable: `42809` |
| `LOCK [TABLE] name IN mode MODE` | Supported; see [table locks](#lock-table) |
| `PREPARE TRANSACTION 'gid'` | Supported (two-phase commit): persists transaction state and locks across restarts via WAL + `BG2P`, visible in `pg_prepared_xacts`. Duplicate `gid`: `42710`; DDL inside a prepared transaction: `0A000` |
| `COMMIT PREPARED 'gid'`, `ROLLBACK PREPARED 'gid'` | Supported: finishes or aborts a prepared transaction atomically. Unknown `gid`: `42704`; inside a transaction block: `25001` |
| `SET TRANSACTION SNAPSHOT` | `42601` |

Modes: `ISOLATION LEVEL ...`, `READ WRITE`, `READ ONLY`, `[NOT] DEFERRABLE` (ignored). `SHOW transaction_read_only` gives the state of the transaction.

A statement in a failed transaction gives `25P02`. A query string with several statements and no `BEGIN` is one implicit transaction; see [several statements](sql-syntax-and-dml.md#multi-statement).

## Isolation levels {#isolation}

| Level | Snapshot | Conflict behaviour |
| --- | --- | --- |
| `READ COMMITTED` (default) | New for each statement | Waits for the other writer, then checks the `WHERE` clause again on the new row and goes on |
| `READ UNCOMMITTED` | Same as `READ COMMITTED` | Same |
| `REPEATABLE READ` | One for the transaction | Updating a row changed since then: `40001`, `could not serialize access due to concurrent update` |
| `SERIALIZABLE` | One for the transaction | As above, plus read/write dependency checks: `40001`, `could not serialize access due to read/write dependencies among transactions`, usually at `COMMIT` |

Readers never block writers and writers never block readers, except during [schema changes](#ddl). Dead row versions are removed by [VACUUM and autovacuum](storage-durability-and-pitr.md#vacuum).

```sql
CREATE TABLE seat (id int PRIMARY KEY, holder text);
INSERT INTO seat VALUES (1, NULL), (2, NULL);
BEGIN ISOLATION LEVEL SERIALIZABLE;
SELECT count(*) FROM seat WHERE holder IS NULL;             -- => 2
SET TRANSACTION ISOLATION LEVEL READ COMMITTED;             -- ERROR 25001
SELECT 1;                                                   -- ERROR 25P02
ROLLBACK;
BEGIN;
UPDATE seat SET holder = 'ana' WHERE id = 1;
SAVEPOINT s;
INSERT INTO seat VALUES (1, 'dup');                         -- ERROR 23505
ROLLBACK TO s;
COMMIT;
SELECT holder FROM seat WHERE id = 1;                       -- => ana
BEGIN READ ONLY;
SHOW transaction_read_only;                                 -- => on
UPDATE seat SET holder = 'bia' WHERE id = 2;                -- ERROR 25006
ROLLBACK;
```

## Schema changes in transactions {#ddl}

All DDL can be rolled back, except `CREATE DATABASE` and `DROP DATABASE`, which fail with `25001` inside a transaction block. So do `VACUUM` and `CREATE INDEX CONCURRENTLY`.

`ALTER TABLE` and `DROP TABLE` in an open transaction block **both readers and writers** of that table until the transaction ends. Keep such transactions short and set `lock_timeout` first. They also wait for every [table lock](#lock-table) of another session.

## Deferred constraints {#deferred}

`UNIQUE`, `PRIMARY KEY`, `FOREIGN KEY`, `EXCLUDE` and constraint triggers can be `DEFERRABLE [INITIALLY DEFERRED]`. They are then checked at `COMMIT` or at `SET CONSTRAINTS ... IMMEDIATE`. A violation at `COMMIT` rolls the transaction back.

```sql
CREATE TABLE slot (id int PRIMARY KEY, pos int UNIQUE DEFERRABLE INITIALLY DEFERRED);
INSERT INTO slot VALUES (1, 1), (2, 2);
BEGIN;
UPDATE slot SET pos = 2 WHERE id = 1;
UPDATE slot SET pos = 1 WHERE id = 2;
COMMIT;
BEGIN;
INSERT INTO slot VALUES (3, 1);
COMMIT;                                   -- ERROR 23505
SELECT count(*) FROM slot;                -- => 2
```

## Row locks {#row-locks}

`UPDATE` and `DELETE` lock the rows they change; `SELECT ... FOR ...` locks without changing. Conflicts between two transactions:

| Requested | Held `KEY SHARE` | Held `SHARE` | Held `NO KEY UPDATE` | Held `UPDATE` |
| --- | --- | --- | --- | --- |
| `FOR KEY SHARE` | ok | ok | ok | waits |
| `FOR SHARE` | ok | ok | waits | waits |
| `FOR NO KEY UPDATE` | ok | waits | waits | waits |
| `FOR UPDATE` | waits | waits | waits | waits |

| Option | Behaviour |
| --- | --- |
| `NOWAIT` | `55P03`, `could not obtain lock on row` |
| `SKIP LOCKED` | Leaves locked rows out |
| `lock_timeout` | `55P03`, `canceling statement due to lock timeout` |

An `INSERT` with a key that another open transaction has inserted waits for that transaction, then gives `23505`, or the `ON CONFLICT` action.

Job queue pattern: each worker takes different rows and never waits.

```sql
CREATE TABLE job (id bigserial PRIMARY KEY, payload jsonb, done bool NOT NULL DEFAULT false);
INSERT INTO job (payload) VALUES ('{"n":1}'), ('{"n":2}');
BEGIN;
SELECT id, payload FROM job WHERE NOT done ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED;  -- => 1|{"n": 1}
UPDATE job SET done = true WHERE id = 1;
COMMIT;
```

## Table locks {#lock-table}

```sql Template: LOCK grammar
LOCK [ TABLE ] [ ONLY ] name [, ...] [ IN mode MODE ] [ NOWAIT ]
```

Eight modes with the conflicts of PostgreSQL. Without a mode it is `ACCESS EXCLUSIVE`. An `X` means that the second session waits:

| Requested | `ACCESS SHARE` | `ROW SHARE` | `ROW EXCLUSIVE` | `SHARE UPDATE EXCLUSIVE` | `SHARE` | `SHARE ROW EXCLUSIVE` | `EXCLUSIVE` | `ACCESS EXCLUSIVE` |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `ACCESS SHARE` | | | | | | | | X |
| `ROW SHARE` | | | | | | | X | X |
| `ROW EXCLUSIVE` | | | | | X | X | X | X |
| `SHARE UPDATE EXCLUSIVE` | | | | X | X | X | X | X |
| `SHARE` | | | X | X | | X | X | X |
| `SHARE ROW EXCLUSIVE` | | | X | X | X | X | X | X |
| `EXCLUSIVE` | | X | X | X | X | X | X | X |
| `ACCESS EXCLUSIVE` | X | X | X | X | X | X | X | X |

| Statement of another session | Waits for a held |
| --- | --- |
| `SELECT` | `ACCESS EXCLUSIVE` |
| `SELECT ... FOR UPDATE` | `EXCLUSIVE` and stronger |
| `INSERT`, `UPDATE`, `DELETE` | `SHARE` and stronger |
| `ALTER TABLE`, `CREATE INDEX`, `ANALYZE` | Any mode, also `ACCESS SHARE` |

| Rule | Detail |
| --- | --- |
| Outside a transaction | `25P01` |
| Ends | At `COMMIT` or `ROLLBACK`, or at `ROLLBACK TO` a savepoint made before the lock. A failed transaction keeps it until you send `ROLLBACK` |
| `NOWAIT` | `55P03`, `could not obtain lock on relation` |
| `lock_timeout` | `55P03` |
| Deadlock | `40P01` |
| Unknown mode, unknown table | `42601`, `42P01` |
| Partitioned table | Locks its partitions too; with `ONLY` it does not |
| Views, materialized views, sequences | Can be locked |
| In a function or `DO` | `0A000` |
| Privileges | `ACCESS SHARE` and `ROW SHARE` need `SELECT`; `ROW EXCLUSIVE` needs `INSERT`, `UPDATE`, `DELETE` or `TRUNCATE`; the others need `UPDATE`, `DELETE` or `TRUNCATE`. Otherwise `42501` |
| On a standby | Only `ACCESS SHARE` and `ROW SHARE`; the others `25006` |

**Different from PostgreSQL:** a plain `SELECT` holds no table lock after it ends. An open transaction that has only read a table does not stop another session from taking `ACCESS EXCLUSIVE`. Lock with `ACCESS SHARE` when you need that. Rows held by `FOR UPDATE` block `SHARE` and stronger; in PostgreSQL they block only `EXCLUSIVE` and stronger.

```sql
BEGIN;
LOCK TABLE seat IN SHARE ROW EXCLUSIVE MODE NOWAIT;
UPDATE seat SET holder = 'bia' WHERE id = 2;
COMMIT;
LOCK TABLE seat;                                            -- ERROR 25P01
BEGIN;
LOCK TABLE seat IN NO SUCH MODE;                            -- ERROR 42601
ROLLBACK;
```

```sql Template: one writer at a time, readers go on
SET lock_timeout = '2s';
BEGIN;
LOCK TABLE account IN SHARE ROW EXCLUSIVE MODE;   -- 55P03 when another session keeps it
-- read, decide, write
COMMIT;
```

## Advisory locks {#advisory-locks}

| Function | Scope | Result |
| --- | --- | --- |
| `pg_advisory_lock(key)` | Session | Waits; `void` |
| `pg_advisory_xact_lock(key)` | Transaction | Waits; `void` |
| `pg_try_advisory_lock(key)`, `pg_try_advisory_xact_lock(key)` | Session, transaction | `true`, or `false` at once |
| `pg_advisory_unlock(key)` | Session | `false` when not held. Locks are counted: unlock as often as you lock |
| `pg_advisory_unlock_all()` | Session | `void` |
| `pg_advisory_lock_shared`, `pg_advisory_xact_lock_shared`, `pg_try_advisory_lock_shared`, `pg_try_advisory_xact_lock_shared`, `pg_advisory_unlock_shared` | As above | Several sessions can hold a shared lock; it waits for an exclusive one |

`key` is one `bigint` or two `int` values, and any expression, such as `hashtext('job')` or a column. The functions work anywhere in a statement, also in `WHERE`. `pg_locks` shows the locks. Closing the session frees its locks.

## Deadlocks {#deadlocks}

A lock request that closes a cycle fails at once with `40P01`; `deadlock_timeout` has no effect. The session that asked last is the victim. It must send `ROLLBACK` before the other transaction can go on. Avoid deadlocks by locking rows in the same order, for example `ORDER BY id FOR UPDATE`.

## Timeouts and cancellation {#timeouts}

| Mechanism | SQLSTATE | Notes |
| --- | --- | --- |
| `SET statement_timeout = '5s'` | `57014` | Default 0, off. Units `us`, `ms`, `s`, `min`, `h`, `d`; no unit means ms; negative `22023` |
| `SET lock_timeout = '1s'` | `55P03` | Applies to each lock wait |
| `SET idle_in_transaction_session_timeout = '1min'` | `25P03` | Ends the **session** (`FATAL`) when it waits for a statement in a transaction for so long |
| `SET transaction_timeout = '5min'` | `25P04` | Ends the **session** (`FATAL`) when its transaction takes longer |
| CancelRequest message | `57014` | With the process ID and key of BackendKeyData; see [wire protocol](wire-protocol-and-troubleshooting.md#cancel) |
| Too much work | `54000` | [Hard limits](sql-syntax-and-dml.md#limits) |

`SET deadlock_timeout` is accepted and does nothing: a deadlock is found at once.

## Retry table {#retry}

| SQLSTATE | Retry? | What to do |
| --- | --- | --- |
| `40001` | Yes | `ROLLBACK`, then run the whole transaction again, reads included |
| `40P01` | Yes | Same |
| `55P03` | Yes, later | Same, with a delay |
| `57014` | Only if the timeout was too short | Raise the timeout or make the query cheaper |
| `25P02` | No | An earlier statement failed; send `ROLLBACK` and look at the first error |
| `23505` | Depends | Use `INSERT ... ON CONFLICT` |

```python Retry loop with psycopg
import psycopg

def run(conn, work, attempts=5):
    for attempt in range(attempts):
        try:
            with conn.transaction():
                return work(conn)
        except (psycopg.errors.SerializationFailure, psycopg.errors.DeadlockDetected):
            if attempt == attempts - 1:
                raise
```
