---
title: System catalogs, settings and SQLSTATE codes
description: Every pg_catalog and information_schema relation of Bloodgres with its exact columns and types, the relations that are missing, every setting with default and range, and every SQLSTATE the engine sends.
canonical_url: https://luis-silva.me/bloodgres/docs/system-catalogs-and-gucs.md
order: 10
applies_to: Bloodgres engine 0.1.0 manifests (v0.5.0 milestone, Phases 0-13); all targets
scope: Object, role, statistics and replication catalogs, information_schema, missing relations and what to use, SET, SHOW and RESET, planner settings, error codes with cause and fix
related: [functions-and-aggregates.md](functions-and-aggregates.md), [ddl-and-schema.md](ddl-and-schema.md), [security-auth-and-rls.md](security-auth-and-rls.md), [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md)
sources: blood/pkg/bloodgres/src/catalog.blood, blood/pkg/bloodgres/src/catalog_fns.blood, blood/pkg/bloodgres/src/access9.blood, blood/pkg/bloodgres/src/stats9.blood, blood/pkg/bloodgres/src/security11.blood, blood/pkg/bloodgres/src/session_state.blood, blood/pkg/bloodgres/src/error.blood
---

# System catalogs, settings and SQLSTATE codes

## Rules {#rules}

- A catalog has **fewer columns** than in PostgreSQL. A column that is not in these tables fails with `42703`.
- A relation that is not in these tables fails with `42P01`.
- Catalogs are read-only and show the objects that your transaction sees.
- DO NOT run queries copied from `psql`, pgAdmin or an ORM without checking each column here.
- Name a table by OID with `'public.t'::regclass`; look up safely with `to_regclass('t')`.

## Object catalogs (pg_catalog) {#object-catalogs}

| Relation | Columns | Notes |
| --- | --- | --- |
| `pg_namespace` | `oid` oid, `nspname` name | 3 rows: `pg_catalog`, `public`, `information_schema` |
| `pg_class` | `oid` oid, `relname` name, `relnamespace` oid, `reltype` oid, `reltuples` float8, `relkind` char, `relnatts` int2, `relhasindex` bool, `relpersistence` char, `relispartition` bool, `relowner` oid, `relrowsecurity` bool, `relforcerowsecurity` bool | `relkind`: `r` table, `i` index, `v` view, `m` materialized view, `p` partitioned table, `S` sequence made with `CREATE SEQUENCE`. Sequences of serial columns and the catalog tables themselves are not listed. `relpersistence` is always `p` |
| `pg_attribute` | `attrelid` oid, `attname` name, `atttypid` oid, `attlen` int2, `attnum` int2, `atttypmod` int4, `attnotnull` bool, `atthasdef` bool, `attidentity` char, `attgenerated` char, `attisdropped` bool | `attidentity` is always empty, also for identity columns. `attgenerated`: `s` or empty. `atttypmod` as in PostgreSQL |
| `pg_attrdef` | `oid` oid, `adrelid` oid, `adnum` int2, `adbin` text | `adbin` is SQL text, not a node tree |
| `pg_index` | `indexrelid` oid, `indrelid` oid, `indnatts` int2, `indisunique` bool, `indisprimary` bool, `indkey` int2[] | `indkey` is an array; `0` stands for an expression |
| `pg_constraint` | `oid` oid, `conname` name, `connamespace` oid, `contype` char, `conrelid` oid, `conindid` oid, `confrelid` oid, `conkey` int2[], `confkey` int2[], `condeferrable` bool, `condeferred` bool, `convalidated` bool, `confupdtype` char, `confdeltype` char | `contype`: `p`, `u`, `c`, `f`, `x`. `conkey` is `NULL` for `CHECK`. Text of the constraint: `pg_get_constraintdef(oid)` |
| `pg_type` | `oid` oid, `typname` name, `typnamespace` oid, `typlen` int2, `typtype` char, `typelem` oid, `typbasetype` oid, `typrelid` oid, `typarray` oid, `typnotnull` bool, `typinput` text, `typoutput` text | Built-in base and range types, `vector`, and your enums. Array types are **not** listed and `typarray` is always 0. No row for `xid`, `void` or `trigger` |
| `pg_enum` | `oid` oid, `enumtypid` oid, `enumsortorder` float8, `enumlabel` name |  |
| `pg_range` | `rngtypid` oid, `rngsubtype` oid | The 5 range types |
| `pg_proc` | `oid` oid, `proname` name, `pronamespace` oid, `prokind` char, `prorettype` oid, `pronargs` int4, `pronargdefaults` int4, `proargtypes` text, `prosrc` text, `provolatile` char, `proisstrict` bool, `proretset` bool, `proowner` oid, `prosecdef` bool | Your functions, and 5 vector functions. Built-in functions are not listed. `proargtypes` is text such as `23 25` |
| `pg_trigger` | `oid` oid, `tgrelid` oid, `tgname` name, `tgfoid` oid, `tgtype` int4, `tgenabled` char, `tgisinternal` bool, `tgconstraint` oid, `tgdeferrable` bool, `tginitdeferred` bool, `tgnargs` int4 | Your triggers. The internal ones of foreign keys are not listed |
| `pg_depend` | `classid` oid, `objid` oid, `objsubid` int4, `refclassid` oid, `refobjid` oid, `refobjsubid` int4, `deptype` char | Only dependencies of extensions (`deptype` = `e`) |
| `pg_extension` | `oid` oid, `extname` name, `extnamespace` oid, `extversion` text |  |
| `pg_inherits` | `inhrelid` oid, `inhparent` oid, `inhseqno` int4, `inhdetachpending` bool | Partitions |
| `pg_partitioned_table` | `partrelid` oid, `partstrat` char, `partnatts` int2, `partdefid` oid, `partattrs` int2[] | `partstrat`: `r`, `l`, `h` |
| `pg_policies` | `schemaname` name, `tablename` name, `policyname` name, `permissive` text, `roles` text[], `cmd` text, `qual` text, `with_check` text |  |
| `pg_views` | `schemaname` name, `viewname` name, `viewowner` name, `definition` text | `definition` is the text you wrote |
| `pg_matviews` | `schemaname` name, `matviewname` name, `matviewowner` name, `tablespace` name, `hasindexes` bool, `ispopulated` bool, `definition` text | `definition` is the text you wrote |
| `pg_tables` | `schemaname` name, `tablename` name, `tableowner` name, `hasindexes` bool |  |
| `pg_database` | `oid` oid, `datname` name, `datdba` oid, `encoding` int4, `datistemplate` bool, `datallowconn` bool | `encoding` 6 is UTF8. The databases `postgres` and `bloodgres` always exist |
| `pg_timezone_names` | `name` text, `abbrev` text, `utc_offset` text, `is_dst` bool | The 19 zones that `AT TIME ZONE` knows. `utc_offset` is text |

Useful queries:

```sql
CREATE TABLE item (id BIGSERIAL PRIMARY KEY, sku TEXT UNIQUE, qty INT NOT NULL DEFAULT 1);
SELECT relname FROM pg_class WHERE relkind = 'r' AND relname = 'item'; -- => item
SELECT a.attname, format_type(a.atttypid, a.atttypmod) FROM pg_attribute a
  WHERE a.attrelid = 'item'::regclass AND a.attnum > 0 ORDER BY a.attnum; -- => id|bigint / sku|text / qty|integer
SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint
  WHERE conrelid = 'item'::regclass ORDER BY conname; -- => item_pkey|PRIMARY KEY (id) / item_sku_key|UNIQUE (sku)
SELECT c.relname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
  WHERE i.indrelid = 'item'::regclass ORDER BY 1; -- => item_pkey / item_sku_key
```

## Role catalogs {#role-catalogs}

| Relation | Columns | Notes |
| --- | --- | --- |
| `pg_roles` | `oid` oid, `rolname` name, `rolsuper` bool, `rolinherit` bool, `rolcreaterole` bool, `rolcreatedb` bool, `rolcanlogin` bool, `rolreplication` bool, `rolbypassrls` bool, `rolconnlimit` int4, `rolpassword` text | `rolpassword` is `NULL`. There is no `rolvaliduntil` |
| `pg_authid` | `oid` oid, `rolname` name, `rolsuper` bool, `rolinherit` bool, `rolcreaterole` bool, `rolcreatedb` bool, `rolcanlogin` bool, `rolreplication` bool, `rolbypassrls` bool, `rolconnlimit` int4, `rolpassword` text | Superuser only (`42501`). `rolpassword` holds the SCRAM verifier |
| `pg_auth_members` | `roleid` oid, `member` oid, `grantor` oid, `admin_option` bool |  |

## Statistics and replication {#statistics}

| Relation | Columns | Notes |
| --- | --- | --- |
| `pg_stat_activity` | `datid` oid, `datname` name, `pid` int4, `usesysid` oid, `usename` name, `application_name` text, `state` text, `query` text | One row per session. No client address, no start times, no wait events |
| `pg_stat_user_tables` | `relid` oid, `schemaname` name, `relname` name, `seq_scan` int8, `seq_tup_read` int8, `idx_scan` int8, `idx_tup_fetch` int8, `n_tup_ins` int8, `n_tup_upd` int8, `n_tup_del` int8, `analyze_count` int8 | No `n_live_tup`, `n_dead_tup`, `last_vacuum` or `last_analyze` |
| `pg_stat_all_tables` | `relid` oid, `schemaname` name, `relname` name, `seq_scan` int8, `seq_tup_read` int8, `idx_scan` int8, `idx_tup_fetch` int8, `n_tup_ins` int8, `n_tup_upd` int8, `n_tup_del` int8, `analyze_count` int8 | Same rows |
| `pg_stat_user_indexes` | `relid` oid, `indexrelid` oid, `schemaname` name, `relname` name, `indexrelname` name, `idx_scan` int8, `idx_tup_read` int8, `idx_tup_fetch` int8 |  |
| `pg_stat_all_indexes` | `relid` oid, `indexrelid` oid, `schemaname` name, `relname` name, `indexrelname` name, `idx_scan` int8, `idx_tup_read` int8, `idx_tup_fetch` int8 | Same rows |
| `pg_stat_database` | `datid` oid, `datname` name, `numbackends` int4, `xact_commit` int8, `xact_rollback` int8, `tup_returned` int8, `tup_fetched` int8, `tup_inserted` int8, `tup_updated` int8, `tup_deleted` int8, `deadlocks` int8 |  |
| `pg_statio_user_tables` | `relid` oid, `schemaname` name, `relname` name, `heap_blks_read` int8, `heap_blks_hit` int8, `idx_blks_read` int8, `idx_blks_hit` int8 |  |
| `pg_statio_all_tables` | `relid` oid, `schemaname` name, `relname` name, `heap_blks_read` int8, `heap_blks_hit` int8, `idx_blks_read` int8, `idx_blks_hit` int8 | Same rows |
| `pg_stats` | `schemaname` name, `tablename` name, `attname` name, `inherited` bool, `null_frac` float4, `avg_width` int4, `n_distinct` float4, `most_common_vals` text, `most_common_freqs` float4[], `histogram_bounds` text | Filled by `ANALYZE` |
| `pg_statistic` | `starelid` oid, `staattnum` int2, `stainherit` bool, `stanullfrac` float4, `stawidth` int4, `stadistinct` float4, `stakind1` int2, `stakind2` int2, `stavalues1` text, `stanumbers1` float4[], `stavalues2` text | Superuser only (`42501`) |
| `pg_stat_replication` | `pid` int4, `usename` name, `application_name` text, `state` text, `sent_lsn` text, `write_lsn` text, `flush_lsn` text, `replay_lsn` text, `sync_state` text | One row per connected standby or slot reader |
| `pg_replication_slots` | `slot_name` name, `plugin` name, `slot_type` text, `database` name, `active` bool, `active_pid` int4, `restart_lsn` text, `confirmed_flush_lsn` text | See [slots](replication-and-cdc.md#slots) |

Counters live in memory and start again at zero after a restart.

## information_schema {#information-schema}

| Relation | Columns | Notes |
| --- | --- | --- |
| `information_schema.tables` | `table_catalog` name, `table_schema` name, `table_name` name, `table_type` text | `table_type`: `BASE TABLE` or `VIEW` |
| `information_schema.columns` | `table_catalog` name, `table_schema` name, `table_name` name, `column_name` name, `ordinal_position` int4, `column_default` text, `is_nullable` text, `data_type` text, `character_maximum_length` int4, `udt_name` name | No `numeric_precision`, `is_identity` or `is_generated` |
| `information_schema.views` | `table_catalog` name, `table_schema` name, `table_name` name, `view_definition` text |  |
| `information_schema.schemata` | `catalog_name` name, `schema_name` name |  |

```sql
CREATE TABLE person (id INT PRIMARY KEY, name VARCHAR(20));
SELECT column_name, data_type, is_nullable, character_maximum_length
  FROM information_schema.columns WHERE table_name = 'person' ORDER BY ordinal_position; -- => id|integer|NO|NULL / name|character varying|YES|20
```

## Missing relations {#missing-relations}

All of these fail with `42P01` at commit `8074e32`. [Phase 13B](index.md#phase-13b) adds catalogs.

| Schema | Relations |
| --- | --- |
| `pg_catalog` | `pg_policy`, `pg_locks`, `pg_stat_sys_tables`, `pg_stat_wal_receiver`, `pg_stat_statements`, `pg_stat_bgwriter`, `pg_stat_progress_vacuum`, `pg_statistic_ext`, `pg_settings`, `pg_indexes`, `pg_sequences`, `pg_sequence`, `pg_publication`, `pg_publication_tables`, `pg_publication_rel`, `pg_subscription`, `pg_user`, `pg_shadow`, `pg_group`, `pg_description`, `pg_shdescription`, `pg_collation`, `pg_language`, `pg_operator`, `pg_opclass`, `pg_opfamily`, `pg_am`, `pg_amop`, `pg_amproc`, `pg_aggregate`, `pg_cast`, `pg_conversion`, `pg_ts_config`, `pg_ts_dict`, `pg_ts_parser`, `pg_tablespace`, `pg_foreign_table`, `pg_foreign_server`, `pg_event_trigger`, `pg_rewrite`, `pg_rules`, `pg_cursors`, `pg_prepared_statements`, `pg_prepared_xacts`, `pg_available_extensions`, `pg_timezone_abbrevs`, `pg_default_acl`, `pg_init_privs`, `pg_largeobject`, `pg_seclabel`, `pg_hba_file_rules`, `pg_file_settings`, `pg_config`, `pg_user_mappings`, `pg_backend_memory_contexts` |
| `information_schema` | `sequences`, `table_constraints`, `key_column_usage`, `constraint_column_usage`, `constraint_table_usage`, `referential_constraints`, `check_constraints`, `routines`, `parameters`, `triggers`, `role_table_grants`, `table_privileges`, `column_privileges`, `usage_privileges`, `enabled_roles`, `applicable_roles`, `domains`, `element_types`, `routine_privileges`, `information_schema_catalog_name`, `character_sets`, `collations`, `view_table_usage`, `column_udt_usage` |

| You want | Use |
| --- | --- |
| `pg_indexes` | `pg_index` joined with `pg_class`; there is no `pg_get_indexdef` |
| `pg_settings`, `SHOW ALL` | `SHOW name` or `current_setting('name', true)` for one setting |
| `pg_locks` | `lock_timeout` and the error text of `55P03` and `40P01` |
| `pg_sequences` | Nothing shows the last value. `SELECT … FROM sequence_name` fails with `0A000`, `currval` with `42883` |
| `pg_user`, `pg_shadow` | `pg_roles`, `pg_authid` |
| `information_schema.table_constraints`, `key_column_usage` | `pg_constraint` |
| `pg_policy` | `pg_policies` |
| `pg_description` | Nothing: comments are not stored ([Phase 13B](index.md#phase-13b)) |
| `pg_available_extensions` | [Extension list](ddl-and-schema.md) |

These gaps make several tools fail. Tested results: [driver and ORM compatibility](c-abi-and-connectors.md#drivers).

## Settings {#gucs}

| Setting | Default | Allowed | Effect |
| --- | --- | --- | --- |
| `statement_timeout` | `0` (off) | Number in ms, or with `us`, `ms`, `s`, `min`, `h`, `d` | Ends a statement with `57014` |
| `lock_timeout` | `0` (off) | Same | Ends a lock wait with `55P03` |
| `transaction_isolation` | `read committed` | `read uncommitted`, `read committed`, `repeatable read`, `serializable` | [Isolation levels](transactions-mvcc-and-locking.md#isolation) |
| `default_transaction_isolation` | `read committed` | Same | Level of new transactions |
| `role` | `none` | A role you may use | Same as `SET ROLE` |
| `session_authorization` | Login role | | Same as `SET SESSION AUTHORIZATION` |
| `work_mem` | `4MB` | `64kB` to `1GB` | Memory of one sort or hash before it [spills](storage-durability-and-pitr.md#spill) |
| `shared_buffers` | `32MB` | `128kB` to `16GB` | Page cache. Superuser; for the whole server, at once |
| `toast_tuple_target` | `2048` | 128 to 8160 | Row size at which large values move [out of the row](storage-durability-and-pitr.md#toast) |
| `autovacuum` | `on` | Boolean | Superuser; for the whole server |
| `join_collapse_limit` | `8` | Number; `1` keeps the written join order | Join planning |
| `enable_seqscan`, `enable_indexscan`, `enable_indexonlyscan`, `enable_hashjoin` | `on` | `off`, `false`, `no`, `0` and `f` turn it off; anything else is on | Planner choices |
| `archive_mode` | `off` | Read-only | `on` when archiving runs |
| `archive_dir` | Empty | Read-only | Superuser to read. Set at [server start](rust-api-and-cli.md#serve) |
| `application_name` | Empty | Text | Shown in `pg_stat_activity` |
| `search_path` | `"$user", public` | Text | **No effect.** The one user schema is `public` |
| `timezone` | `UTC` | Text, not checked | **No effect.** Output is always in UTC; use `AT TIME ZONE` |
| `client_encoding` | `UTF8` | Text, not checked | **No effect.** Always UTF-8 |
| `standard_conforming_strings` | `on` | | No effect; always on |
| `server_version` | `16.0` | DO NOT set it | `SET` is accepted and changes only what `SHOW` returns |
| `server_encoding` | `UTF8` | DO NOT set it | Same |
| `prefix.name` | Unset | Text | Your own values, for example for [row-level security](security-auth-and-rls.md#tenant-pattern) |

| Behavior | Detail |
| --- | --- |
| `SET unknown = x` | **Accepted.** No error for a wrong name, and no effect |
| `SHOW unknown` | `42704`. This includes `server_version_num`, `max_connections`, `is_superuser`, `transaction_read_only`, `enable_nestloop`, `hnsw.ef_search`, and `datestyle` before you set it |
| Value out of range | `22023` |
| `SET LOCAL` | Until the end of the transaction |
| `SET` in a transaction that rolls back | Undone |
| `RESET name`, `RESET ALL` | Back to the default |
| `current_setting(name, true)` | `NULL` when unknown |
| `set_config(name, value, is_local)` | `SET` as a function |

```sql
SET work_mem = '16MB';
SHOW work_mem; -- => 16MB
SET work_mem = '1kB'; -- ERROR 22023
SHOW server_version_num; -- ERROR 42704
SELECT current_setting('app.tenant', true) IS NULL; -- => t
SET app.tenant = '7';
SELECT current_setting('app.tenant')::int + 1; -- => 8
```

## SQLSTATE codes {#sqlstates}

Every code that the engine or the server sends. A code that is not here comes from your own `RAISE`, or from the driver.

### Connection, login and limits {#sqlstates-connection}

| Code | Cause | Fix |
| --- | --- | --- |
| `08P01` | Message out of order or damaged; TLS or channel binding missing. The JavaScript package also uses it for a wrong number of parameters | Correct the client; reconnect |
| `28000` | Unknown role, `NOLOGIN`, or a connection without required TLS | Use another role or TLS |
| `28P01` | Wrong password | Use the token of the ready file, or the role password |
| `53300` | Too many sessions, or the role is over its connection limit | Close connections; use a pool; raise `max_sessions` |
| `53200` | Reply does not fit in memory (server and WASM layer) | Fetch fewer rows |
| `54000` | A limit: name, value, message, join result, `NOTIFY` payload over 8,000 bytes, transaction ID space | Make it smaller |

### Statements and names {#sqlstates-syntax}

| Code | Cause | Fix |
| --- | --- | --- |
| `42601` | Syntax error, or syntax that is not supported; two statements in one prepared statement | Compare with [SQL syntax](sql-syntax-and-dml.md) |
| `0A000` | Known feature that is not supported; also `cached plan must not change result type` | [Boundary table](wire-protocol-and-troubleshooting.md#boundaries); for the cached plan, prepare again |
| `42P01` | No such table, view or alias | Check the name; quoted names keep upper case |
| `42703` | No such column | |
| `42702` | Column name is ambiguous | Add the table name |
| `42883` | No such function or operator for these types | Cast the arguments; [function list](functions-and-aggregates.md) |
| `42725` | More than one function fits | Cast the arguments |
| `42704` | No such type, role, setting, slot, trigger or other object | |
| `42804` | Wrong type | Cast |
| `42803` | Column is neither grouped nor aggregated | Add it to `GROUP BY` |
| `42P20` | Window function in the wrong place | Use a subquery |
| `42P10` | `ON CONFLICT` without a matching unique index; bad column reference; generated column in `COPY` | Create the index or change the target |
| `42809` | Wrong kind of object, for example `COPY` from a view | |
| `42830` | Foreign key does not point to a unique key | Add the unique constraint |
| `42P02` | No such parameter `$n` | |
| `26000` | Unknown prepared statement | Prepare again; it ends with the connection |
| `34000` | Unknown cursor or portal | |
| `42P03` | Cursor is already open | Close it first |
| `3D000` | No such database in `DROP DATABASE` or a dump | |
| `3F000` | No such schema in `GRANT` or a privilege function | Use `public`. A table name with another schema gives `42P01`, `CREATE TABLE other.t` gives `0A000` |

### Definitions {#sqlstates-ddl}

| Code | Cause | Fix |
| --- | --- | --- |
| `42P07` | Table, view or index exists | `IF NOT EXISTS` |
| `42P04` | Database exists | |
| `42701` | Column twice in a list | |
| `42710` | Object exists: constraint, trigger, role, policy, extension, slot | |
| `42723` | Function with these arguments exists | `CREATE OR REPLACE` |
| `42P13` | Function definition is not valid | See [functions](plpgsql-and-triggers.md) |
| `42P16` | Table definition is not valid, for example a partition with other columns | |
| `42P17` | Definition of a generated column, index, policy or partition is not valid | |
| `42939` | Reserved role name | Do not start with `pg_` |
| `2BP01` | Other objects depend on it | `CASCADE`, or drop them first |
| `0LP01` | Role membership would be a circle, or bad grant options | |
| `42501` | Missing privilege, or a row-level security check failed | `GRANT`; check the policy |

### Data {#sqlstates-data}

| Code | Cause | Fix |
| --- | --- | --- |
| `23505` | Duplicate key | `ON CONFLICT`, or another value |
| `23503` | Foreign key: parent missing or still used | Order of statements; `DEFERRABLE` |
| `23502` | `NULL` in a `NOT NULL` column | |
| `23514` | `CHECK` failed, or no partition for the row | |
| `23P01` | `EXCLUDE` constraint failed | |
| `22P02` | Text cannot be read as this type | |
| `22003` | Number out of range | Larger type |
| `22012` | Division by zero | `NULLIF(x, 0)` |
| `22001` | Text too long for `varchar(n)` or `char(n)` | |
| `22007` | Date or time cannot be read | ISO 8601 |
| `22008` | Date or time out of range | |
| `22023` | Bad argument or setting value | |
| `22000` | Range bounds are in the wrong order, or the result of a range operation is not one range | |
| `22004` | `NULL` is not allowed here | |
| `22005` | Assignment to a `CONSTANT` | |
| `22021` | Not UTF-8, or a zero byte | |
| `22P04` | Bad `COPY` data | See [COPY](sql-syntax-and-dml.md) |
| `21000` | Subquery with more than one row; one row hit twice by `ON CONFLICT` or `MERGE` | |

### Transactions and locks {#sqlstates-transactions}

| Code | Cause | Fix |
| --- | --- | --- |
| `40001` | Serialization failure | Run the whole transaction again |
| `40P01` | Deadlock | Run the whole transaction again |
| `55P03` | Lock not available: `NOWAIT`, `lock_timeout`, or schema change in progress | Try again |
| `57014` | Cancelled, `statement_timeout`, or the client ended a `COPY` | |
| `25P02` | An earlier statement of this transaction failed | `ROLLBACK`, or `ROLLBACK TO` a savepoint |
| `25P01` | No transaction is open | `BEGIN` |
| `25001` | `VACUUM`, `CREATE DATABASE`, `DROP DATABASE`, `CREATE INDEX CONCURRENTLY` inside a transaction; `SET TRANSACTION ISOLATION LEVEL` after the first query | Run it alone, or first |
| `25006` | Write on a standby | Write to the primary, or promote |
| `55006` | Table, role, database or slot is in use, or the table has waiting trigger events | End the other statement or session; try again |
| `55000` | Wrong state: materialized view not filled, table changed during a `COPY`, slot of another database, cursor moved backward, record variable without a value | |
| `27000` | A trigger changed the row that is being changed | Return the new row from the trigger |

### PL/pgSQL {#sqlstates-plpgsql}

| Code | Cause |
| --- | --- |
| `P0001` | `RAISE EXCEPTION` without its own code |
| `P0002` | `INTO STRICT` found no row |
| `P0003` | `INTO STRICT` found more than one row |
| `P0004` | `ASSERT` failed |
| `20000` | `CASE` without a matching branch |
| `2D000` | `COMMIT` or `ROLLBACK` where it is not allowed |
| `2F005` | Function ended without `RETURN` |
| `0Z002` | `RAISE;` outside an exception handler |

Condition names for `EXCEPTION WHEN`: [PL/pgSQL](plpgsql-and-triggers.md).

### Storage and internal {#sqlstates-internal}

| Code | Cause | Fix |
| --- | --- | --- |
| `58030` | File could not be read or written; a `COMMIT` with it did not happen | Check disk space and permissions |
| `58P01` | `TIMELINE_HISTORY` for a timeline without a history file | |
| `XX001` | Stored data is damaged | [Restore a backup](storage-durability-and-pitr.md#backup-choice) |
| `XX000` | Internal error | Keep the statement and report it |
| `01000` | Warning, for example lost notifications | Read notifications more often |
