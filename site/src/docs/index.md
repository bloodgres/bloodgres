---
title: Bloodgres reference for LLMs and agents
description: Entry point of the Bloodgres reference. States what Bloodgres is, which file answers which question, how to run it, what it does not do, and the rules to follow when you write SQL or code for it.
canonical_url: https://luis-silva.me/bloodgres/docs/index.md
order: 0
applies_to: Bloodgres 0.1.0 manifests; content of the v0.5.0 milestone (Phases 0-13). verified against commit 8074e32, before Phase 13B
scope: Routing table, execution modes, architecture facts, capability summary, versions, rules for generated code
related: [sql-syntax-and-dml.md](sql-syntax-and-dml.md), [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md), [rust-api-and-cli.md](rust-api-and-cli.md), [wasm-js-and-opfs.md](wasm-js-and-opfs.md)
sources: README.md, docs/PACKAGING.md, crates/bloodgres/src/lib.rs, js/src/mod.ts, blood/pkg/bloodgres/src/engine.blood
---

# Bloodgres reference for LLMs and agents

Bloodgres is an embeddable database that speaks the PostgreSQL dialect and the PostgreSQL v3 protocol. It is written in Blood, a systems language, and does not contain PostgreSQL code. It runs in your process, as a small server, or as WebAssembly.

The files of this reference were written from the source, and their SQL examples were run against the engine. Where this reference and PostgreSQL disagree, this reference is right for Bloodgres.

## Rules for generated code {#rules}

1. DO NOT assume that a PostgreSQL feature exists. Look in the file of the topic, then in [the boundary table](wire-protocol-and-troubleshooting.md#boundaries).
2. DO NOT trust success alone. Some statements are accepted and do nothing: read [silent differences](wire-protocol-and-troubleshooting.md#silent).
3. DO NOT open one directory from two programs, unless with [`bloodgres::shared()`](rust-api-and-cli.md#shared) or `bloodgres serve`.
4. DO NOT create a function `LANGUAGE sql … RETURNS void`: calling it crashes the engine.
5. DO NOT use `ddl-auto`, `migrate`, schema push or reflection of an ORM before you read [driver compatibility](c-abi-and-connectors.md#drivers).
6. DO cast parameters whose type is not clear: `$1::int`.
7. DO qualify nothing, or only with `public`. There is no other schema for your tables.
8. DO repeat the whole transaction after `40001` or `40P01`.

## Which file to read {#routing}

| You need | Read |
| --- | --- |
| `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `COPY`, `EXPLAIN`, `WITH` | [sql-syntax-and-dml.md](sql-syntax-and-dml.md) |
| Tables, indexes, constraints, views, partitions, extensions, migrations | [ddl-and-schema.md](ddl-and-schema.md) |
| A type, its OID, an operator, a cast, a literal format | [types-and-operators.md](types-and-operators.md) |
| A function, aggregate or window function; or to learn that it is missing | [functions-and-aggregates.md](functions-and-aggregates.md) |
| Stored functions, `DO`, triggers, `RAISE`, cursors | [plpgsql-and-triggers.md](plpgsql-and-triggers.md) |
| Isolation, row locks, `SKIP LOCKED`, savepoints, deadlocks, timeouts | [transactions-mvcc-and-locking.md](transactions-mvcc-and-locking.md) |
| Roles, `GRANT`, row-level security, passwords, SCRAM, TLS | [security-auth-and-rls.md](security-auth-and-rls.md) |
| Files, checkpoints, `VACUUM`, backup, restore, point-in-time recovery | [storage-durability-and-pitr.md](storage-durability-and-pitr.md) |
| Standby servers, slots, change data capture | [replication-and-cdc.md](replication-and-cdc.md) |
| A catalog column, a setting, the meaning of a SQLSTATE | [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md) |
| Rust, Laravel for Rust, or the `bloodgres` command | [rust-api-and-cli.md](rust-api-and-cli.md) |
| JavaScript, TypeScript, browsers, workers, OPFS, WASM | [wasm-js-and-opfs.md](wasm-js-and-opfs.md) |
| C, C++, Python, Go, Java, Kotlin, .NET, PHP, Ruby, Elixir, or an ORM | [c-abi-and-connectors.md](c-abi-and-connectors.md) |
| Protocol messages, parameter types, an error to fix, planned features | [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md) |

| Task | Go to |
| --- | --- |
| Vector search | [Operators](types-and-operators.md#vector-operators), [HNSW index](ddl-and-schema.md#hnsw) |
| Full-text search | [Functions](functions-and-aggregates.md#fts), [operators](types-and-operators.md#fts-operators) |
| Job queue | [Row locks](transactions-mvcc-and-locking.md#row-locks) |
| Tenants in one table | [Pattern](security-auth-and-rls.md#tenant-pattern) |
| A database for each test | [Rust](rust-api-and-cli.md#test-branches), [JavaScript](wasm-js-and-opfs.md#branches) |
| Move an application from PostgreSQL | [Migration checklist](ddl-and-schema.md#migration-checklist), [silent differences](wire-protocol-and-troubleshooting.md#silent) |
| Fix an error | [Playbook](wire-protocol-and-troubleshooting.md#playbook) |

Everything in one file: [llms-full.txt](../llms-full.txt). Short index: [llms.txt](../llms.txt).

## Execution modes {#modes}

| Mode | Start | Data | Clients |
| --- | --- | --- | --- |
| In memory | `Server::in_memory()`, `bloodgres serve --memory`, `bg_open_memory()` | Lost at the end | One process, or its URL |
| Durable directory | `bloodgres serve --dir DIR`, `Server::open(dir)` | WAL synced at each commit | The URL |
| Shared directory | `bloodgres::shared(dir)` | Same | Many processes; the first one is the owner and holds a file lock |
| WebAssembly | `await Bloodgres.create()` | In memory; images on request | The same thread |
| Browser with storage | `await openOpfs("app.bg")` | Written by `save()` only | One page or worker |
| Standby | `bloodgres serve --dir DIR --replica-of URL` | Copy of the primary, read-only | The URL |

First steps:

```sh Server for any driver
rm -f ./bloodgres.env
bloodgres serve --dir ./data --db app --ready-file ./bloodgres.env &
until [ -s ./bloodgres.env ]; do sleep 0.05; done
psql "$(sed -n 's/^DATABASE_URL=//p' ./bloodgres.env)" -c 'SELECT version()'
```

```rust
fn main() -> bloodgres::Result<()> {
    let server = bloodgres::Server::in_memory()?;
    println!("{}", server.url("app"));
    Ok(())
}
```

```js
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
console.log(db.query("SELECT 1 + 1 AS two").rows); // [ { two: 2 } ]
db.close();
```

## Architecture facts {#architecture}

| Fact | Value |
| --- | --- |
| Concurrency | MVCC. Many sessions share one engine in one process; there is no process for each connection |
| Isolation | Read committed (default), repeatable read, serializable with conflict detection |
| Schema changes | In transactions, can be rolled back |
| Durability | Redo log with CRC32C and one sync for a group of commits; checkpoints into one image file |
| Large data | Tables move to 8 KiB pages with a page cache; large values are stored apart; sorts spill to disk |
| Index types | B-tree, GIN, HNSW, and range exclusion |
| Snapshots | A branch is made in constant time and copies rows only when they change |
| Crash in the engine | Contained: the host process goes on, the engine must be opened again |
| Network | Loopback TCP on a free port, and a private Unix socket |
| Text | UTF-8, ordered by bytes |
| Time | Output always in UTC |
| WASM | 602 KiB with gzip, no imports |

## Capability summary {#capabilities}

| Area | Supported | Not supported |
| --- | --- | --- |
| Queries | Joins, `LATERAL`, recursive `WITH`, set operations, window functions, `MERGE`, `ON CONFLICT` | Window frames, `GROUPING SETS`, `NATURAL JOIN`, `FETCH FIRST` |
| Types | Numbers, text, date and time, `jsonb`, arrays, ranges, network, `uuid`, enums, `tsvector`, `vector` | Composite types, domains, `money`, `bit`, geometry, nested arrays |
| Schema | Constraints, foreign keys, exclusion, identity and generated columns, partitions, materialized views | Other schemas, inheritance, rules, `CREATE TABLE AS` |
| Code | SQL and PL/pgSQL functions, `DO`, row, statement and constraint triggers | Procedures, PL/pgSQL functions that return sets, `INSTEAD OF` triggers |
| Security | Roles, table privileges, row-level security, SCRAM, TLS 1.3 | Column privileges, `pg_hba.conf`, client certificates |
| Operations | `EXPLAIN ANALYZE`, `VACUUM`, statistics, archive, PITR, standby, slots, `dump`, `restore` | Two-phase commit, foreign data, `pg_dump` ([Phase 13B](#phase-13b)) |

Bloodgres is not a cluster manager, and has no automatic failover. A standby is another Bloodgres; it cannot follow PostgreSQL, and PostgreSQL cannot follow it with physical replication.

## Versions {#versions}

| Item | State |
| --- | --- |
| Manifests of crates, npm package and connectors | `0.1.0` |
| Registries (crates.io, npm, JSR, PyPI, Maven Central) | Nothing published yet; [install from the repository](c-abi-and-connectors.md#packaging) |
| Milestone of this content | `v0.5.0`: Phases 0 to 13 as of commit `8074e32`, before [Phase 13B](#phase-13b) |
| Planned | Phases 14 to 18, up to `v1.0`; [list with today's errors](wire-protocol-and-troubleshooting.md#boundaries) |
| Reported server version | `16.0` |
| Formats of files, ABI and wire | C ABI version 1. Not frozen before `v1.0` |

### Phase 13B changes some answers {#phase-13b}

This reference was verified against commit `8074e32`. Phase 13B belongs to the same `v0.5.0` milestone and is **not** covered. If your build contains it, test these areas before you rely on this reference:

| Area | What this reference says for `8074e32` |
| --- | --- |
| Catalog relations and columns | [Missing relations](system-catalogs-and-gucs.md#missing-relations) fail with `42P01`, missing columns with `42703` |
| `pg_dump` and `pg_restore` | Not supported |
| Tools and ORMs that read catalogs | [Driver table](c-abi-and-connectors.md#drivers) |
| `LOCK TABLE` | `0A000` |
| `PREPARE` and `EXECUTE` as SQL | `0A000` |
| `COMMENT ON` | Accepted, the text is not stored |

## Conventions {#conventions}

| Mark | Meaning |
| --- | --- |
| `-- => a\|b / c\|d` after SQL | Result: columns split by `\|`, rows by `/` |
| `-- ERROR 42601` after SQL | The statement fails with this SQLSTATE |
| Block with the title `Template` | A pattern to fill in, not to run |
| **Accepted, no effect** | No error, and nothing happens |
| `DO NOT` | Breaks something or gives a wrong result |
