---
title: Bloodgres reference for LLMs and agents
description: Entry point of the Bloodgres reference. States what Bloodgres is, which file answers which question, how to run it, what it does not do, and the rules to follow when you write SQL or code for it.
canonical_url: https://bloodgres.github.io/bloodgres/docs/index.md
order: 0
applies_to: Bloodgres 0.7.0 (Phases 0-18), all targets
scope: Routing table, execution modes, architecture facts, capability summary, versions, rules for generated code
related: [sql-syntax-and-dml.md](sql-syntax-and-dml.md), [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md), [rust-api-and-cli.md](rust-api-and-cli.md), [wasm-js-and-opfs.md](wasm-js-and-opfs.md)
sources: blood/pkg/bloodgres/src/pgdump_cat13.blood, README.md, docs/PACKAGING.md, crates/bloodgres/src/lib.rs, js/src/mod.ts, blood/pkg/bloodgres/src/engine.blood
---

# Bloodgres reference for LLMs and agents

Bloodgres is an embeddable database that speaks the PostgreSQL dialect and the PostgreSQL v3 protocol. It is written in Blood, a systems language, and does not contain PostgreSQL code. It runs in your process, as a small server, or as WebAssembly.

The files of this reference were written from the source, and their SQL examples were run against the engine. Where this reference and PostgreSQL disagree, this reference is right for Bloodgres.

## Rules for generated code {#rules}

1. DO NOT assume that a PostgreSQL feature exists. Look in the file of the topic, then in [the boundary table](wire-protocol-and-troubleshooting.md#boundaries).
2. DO NOT trust success alone. Some statements are accepted and do nothing: read [silent differences](wire-protocol-and-troubleshooting.md#silent).
3. DO NOT open one directory from two programs, unless with [`bloodgres::shared()`](rust-api-and-cli.md#shared) or `bloodgres serve`.
4. DO NOT use `ddl-auto`, schema push, a migration tool or reflection of an ORM before you read [driver compatibility](c-abi-and-connectors.md#drivers).
5. DO cast parameters whose type is not clear: `$1::int`.
6. DO set `search_path` or qualify table names with their schema when using multiple schemas created via `CREATE SCHEMA`. The default search path resolves to `public`.
7. DO repeat the whole transaction after `40001` or `40P01`.

## Which file to read {#routing}

| You need | Read |
| --- | --- |
| `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `COPY`, `EXPLAIN`, `WITH`, `PREPARE` | [sql-syntax-and-dml.md](sql-syntax-and-dml.md) |
| Tables, indexes, constraints, views, partitions, comments, extensions, migrations | [ddl-and-schema.md](ddl-and-schema.md) |
| A type, its OID, an operator, a cast, a literal format | [types-and-operators.md](types-and-operators.md) |
| A function, aggregate or window function; or to learn that it is missing | [functions-and-aggregates.md](functions-and-aggregates.md) |
| Stored functions, `DO`, triggers, `RAISE`, cursors | [plpgsql-and-triggers.md](plpgsql-and-triggers.md) |
| Isolation, row locks, `LOCK TABLE`, `SKIP LOCKED`, savepoints, deadlocks, timeouts | [transactions-mvcc-and-locking.md](transactions-mvcc-and-locking.md) |
| Roles, `GRANT`, row-level security, passwords, SCRAM, TLS | [security-auth-and-rls.md](security-auth-and-rls.md) |
| Files, checkpoints, `VACUUM`, backup, `pg_dump`, `pg_restore`, point-in-time recovery | [storage-durability-and-pitr.md](storage-durability-and-pitr.md) |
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
| Back up a running database | [`pg_dump`](storage-durability-and-pitr.md#pg-dump) |
| Learn if a driver, ORM or `psql` command works | [Driver table](c-abi-and-connectors.md#drivers) |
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
| Index types | B-tree (with `INCLUDE` & `text_pattern_ops`), HASH, BRIN, GIN, GiST, SP-GiST, HNSW, IVFFlat, and range exclusion |
| Snapshots | A branch is made in constant time and copies rows only when they change |
| Crash in the engine | Contained: the host process goes on, the engine must be opened again |
| Network | Loopback TCP on a free port, and a private Unix socket |
| Text | UTF-8, ordered as in `en_US.UTF-8` by default (`a`, `A`, `b`, `Z`); `COLLATE "C"` orders by bytes, and `CREATE COLLATION` is supported |
| Time | `timestamptz` output in UTC by default; `SET TIME ZONE` changes it for the session |
| WASM | 1,624.7 KiB (1.59 MiB; 1,663,662 bytes) with gzip, 4 MiB stack, no imports |
| Native library | `libbloodgres.a`, 6.36 MiB (6,673,178 bytes; `.text` 4,783,528 bytes / 4.56 MiB) on Linux x86-64 |

## Capability summary {#capabilities}

| Area | Supported | Not supported |
| --- | --- | --- |
| Queries | Joins, `NATURAL JOIN`, parenthesized joins, `LATERAL`, recursive `WITH`, set operations, window functions with `ROWS`/`RANGE`/`GROUPS` frames and named `WINDOW`, `MERGE` (including `BY SOURCE`), `ON CONFLICT`, multi-column `UPDATE SET (a, b)`, `BETWEEN SYMMETRIC`, `FETCH FIRST … WITH TIES`, `JSON_TABLE`, cursors | `GROUPING SETS`, `ROLLUP`, `CUBE`, `TABLESAMPLE`, `SIMILAR TO`, writing through simple views |
| Types | Numbers, `money`, `bit`/`varbit`, text, `citext`, date/time, `jsonb` (`#>`, `#>>`, `#-`), multidimensional arrays & slices, ranges & multiranges, network, `macaddr`/`macaddr8`, 2D geometry, `uuid`, enums, composite types, domains, custom ranges, `tsvector` (10 FTS configurations: 9 languages and `simple`), `vector`, `hstore`, `ltree`/`lquery` | `xml` column type, `pg_lsn` column type, `jsonpath` column type |
| Schema | Multi-schema (`CREATE SCHEMA`, `search_path`), `LIKE`, `INHERITS`, `CREATE RULE`, `CREATE COLLATION`, `CREATE TABLE AS`, constraints, foreign keys, exclusion, identity & generated columns, full sequences, partitions, materialized views, comments, 11 built-in extensions | `WITH CHECK OPTION`, `CREATE AGGREGATE`/`OPERATOR`/`CAST`/`STATISTICS`, third-party C extensions |
| Code | SQL & PL/pgSQL functions (including PL/pgSQL SRFs `RETURN NEXT`/`RETURN QUERY`), `PROCEDURE` & `CALL`, named & `VARIADIC` args, `DO`, row/statement/constraint/`INSTEAD OF`/transition-table/partitioned triggers | Polymorphic arguments, `CREATE EVENT TRIGGER`, `CREATE LANGUAGE` |
| Security | Roles, `ALTER ROLE`/`DATABASE ... SET`, table/schema/column privileges, row-level security, SCRAM-SHA-256(-PLUS), TLS 1.3 | `pg_hba.conf`, client certificates, `ALTER DEFAULT PRIVILEGES` |
| Operations | `EXPLAIN ANALYZE`, `VACUUM`, statistics, archive, PITR, standby, slots, `pg_dump`, `pg_dumpall`, `pg_restore`, `LOCK TABLE`, two-phase commit (`PREPARE TRANSACTION`), large objects (`lo_*`), FDWs (`file_fdw`, `memory_fdw`) | `lo_import`/`lo_export`, `pg_basebackup`, `pg_dump -j`, automatic failover |

Bloodgres is not a cluster manager, and has no automatic failover. A standby is another Bloodgres; it cannot follow PostgreSQL, and PostgreSQL cannot follow it with physical replication.

## Versions {#versions}

| Item | State |
| --- | --- |
| Release; manifests of crates, npm package and connectors | `0.7.0` |
| Registries | GitHub Releases and the Go proxy (`github.com/bloodgres/bloodgres/connectors/go@v0.7.0`) have each release. **Not uploaded since `0.5.0`:** crates.io (`bloodgres`, `bloodgres-sys`, 5 `bloodgres-lib-*`), npm and JSR (`@bloodgres/bloodgres`) and PyPI (`bloodgres`); their newest version is `0.5.0`. Maven Central has no package ([packaging details](c-abi-and-connectors.md#packaging)) |
| Content | Phases 0 to 18 (all 19 roadmap phases shipped) plus v0.6.1–v0.7.0: [what is new in v0.7.0](wire-protocol-and-troubleshooting.md#v0-7-0), ordered-set aggregates, size functions, PostgreSQL 18 schema/security/durability/wire/storage hardening, and PostgreSQL 18.7 verification |
| Remaining limits | Exact non-goals and remaining PostgreSQL differences: [boundaries table](wire-protocol-and-troubleshooting.md#boundaries) |
| Reported server version | `16.0`; `SELECT version()` returns `PostgreSQL 16.0 (Bloodgres 0.7.0)` (wire `server_version`; live differential oracles and `pg_dump`/`pg_restore` verified against PostgreSQL 18.7) |
| Formats of files, ABI and wire | C ABI version 1. Not frozen before `v1.0` |

## Conventions {#conventions}

| Mark | Meaning |
| --- | --- |
| `-- => a\|b / c\|d` after SQL | Result: columns split by `\|`, rows by `/` |
| `-- ERROR 42601` after SQL | The statement fails with this SQLSTATE |
| Block with the title `Template` | A pattern to fill in, not to run |
| **Accepted, no effect** | No error, and nothing happens |
| `DO NOT` | Breaks something or gives a wrong result |
