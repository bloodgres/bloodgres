---
title: System catalogs, settings and SQLSTATE codes
description: Every pg_catalog and information_schema relation of Bloodgres with its exact columns and types, the relations that exist but are always empty, the relations that are missing, every setting with default and range, and every SQLSTATE the engine sends.
canonical_url: https://bloodgres.github.io/bloodgres/docs/system-catalogs-and-gucs.md
order: 10
applies_to: Bloodgres engine 0.7.0 (Phases 0-18); all targets
scope: Object, comment, role, statistics and replication catalogs, information_schema, empty and missing relations and what to use, SET, SHOW and RESET, planner settings, error codes with cause and fix
related: [functions-and-aggregates.md](functions-and-aggregates.md), [ddl-and-schema.md](ddl-and-schema.md), [security-auth-and-rls.md](security-auth-and-rls.md), [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md)
sources: blood/pkg/bloodgres/src/catalog.blood, blood/pkg/bloodgres/src/pgdump_cat13.blood, blood/pkg/bloodgres/src/catalog_fns.blood, blood/pkg/bloodgres/src/access9.blood, blood/pkg/bloodgres/src/stats9.blood, blood/pkg/bloodgres/src/security11.blood, blood/pkg/bloodgres/src/session_state.blood, blood/pkg/bloodgres/src/error.blood
---

# System catalogs, settings and SQLSTATE codes

## Rules {#rules}

- The catalogs have the columns that `pg_dump` 16 and 18 read (verified live against PostgreSQL 18.7), and more. A column that is not in these tables fails with `42703`.
- A relation that is not in these tables fails with `42P01`.
- **A relation can exist and always be empty.** `pg_settings`, `pg_operator` and `pg_cast` are examples: see [the list](#empty-relations). DO NOT read "no rows" there as an answer.
- Catalogs are read-only and show the objects that your transaction sees.
- DO NOT run queries copied from `psql`, pgAdmin or an ORM without checking each column here.
- Name a table by OID with `'public.t'::regclass`; look up safely with `to_regclass('t')`. Show the name of your table with `tableoid::regclass` or `oid::regclass::text`. A catalog itself shows its number.
- To print a definition, use the [`pg_get_…` functions](functions-and-aggregates.md#definition-functions).

## Object catalogs (pg_catalog) {#object-catalogs}

| Relation | Columns | Notes |
| --- | --- | --- |
| `pg_namespace` | `oid` oid, `nspname` name, `nspowner` oid, `nspacl` text[] | `pg_catalog`, `public`, `information_schema`, plus any user schemas created with `CREATE SCHEMA` |
| `pg_class` | `oid` oid, `relname` name, `relnamespace` oid, `reltype` oid, `reltuples` float8, `relkind` char, `relnatts` int2, `relhasindex` bool, `relpersistence` char, `relispartition` bool, `relowner` oid, `relrowsecurity` bool, `relforcerowsecurity` bool, `relchecks` int2, `relhasrules` bool, `relpages` int4, `relhastriggers` bool, `reloftype` oid, `relacl` text[], `relfrozenxid` oid, `relminmxid` oid, `reltoastrelid` oid, `reloptions` text[], `reltablespace` oid, `relam` oid, `relreplident` char, `relispopulated` bool, `relpartbound` text, `relfilenode` oid, `relhassubclass` bool, `relallvisible` int4, `relallfrozen` int4 | `relkind`: `r` table, `i` index, `v` view, `m` materialized view, `p` partitioned table, `I` partitioned index, `S` sequence (including serial/identity), `f` foreign table. The catalog tables themselves are not listed. `relpersistence`: `p` permanent, `t` temporary, `u` unlogged. `relam` is 2 (`heap`) or the index method. `relpartbound` is the text for `pg_get_expr`. `relallvisible` and `relallfrozen` support PostgreSQL 18 `pg_dump` |
| `pg_attribute` | `attrelid` oid, `attname` name, `atttypid` oid, `attlen` int2, `attnum` int2, `atttypmod` int4, `attnotnull` bool, `atthasdef` bool, `attidentity` char, `attgenerated` char, `attisdropped` bool, `attstattarget` int4, `attstorage` char, `attalign` char, `attislocal` bool, `attinhcount` int4, `attcollation` oid, `attcompression` char, `attoptions` text[], `attfdwoptions` text[], `attacl` text[], `attndims` int2, `atthasmissing` bool, `attmissingval` text, `attbyval` bool | `attidentity`: `a` for `GENERATED ALWAYS`, `d` for `BY DEFAULT`, empty for other columns, also serial ones. `attgenerated`: `s` or empty. `atttypmod` as in PostgreSQL |
| `pg_attrdef` | `oid` oid, `adrelid` oid, `adnum` int2, `adbin` text | `adbin` is SQL text, not a node tree |
| `pg_index` | `indexrelid` oid, `indrelid` oid, `indnatts` int2, `indisunique` bool, `indisprimary` bool, `indkey` int2vector, `indnkeyatts` int2, `indisvalid` bool, `indisready` bool, `indislive` bool, `indisclustered` bool, `indisreplident` bool, `indisexclusion` bool, `indimmediate` bool, `indnullsnotdistinct` bool, `indoption` int2vector, `indexprs` text, `indpred` text | `indkey` is an `int2vector`: text such as `3 0`, first element `indkey[0]`; `0` stands for an expression. `indexprs` and `indpred` are always `NULL`, so read `pg_get_indexdef(indexrelid)`. `x = ANY (indkey)` fails with `22P02` |
| `pg_constraint` | `oid` oid, `conname` name, `connamespace` oid, `contype` char, `conrelid` oid, `conindid` oid, `confrelid` oid, `conkey` int2[], `confkey` int2[], `condeferrable` bool, `condeferred` bool, `convalidated` bool, `confupdtype` char, `confdeltype` char, `contypid` oid, `conislocal` bool, `coninhcount` int4, `connoinherit` bool, `conparentid` oid, `confmatchtype` char, `conbin` text | `contype`: `p`, `u`, `c`, `f`, `x`. `conkey` is `NULL` for `CHECK`. Text of the constraint: `pg_get_constraintdef(oid)` |
| `pg_type` | `oid` oid, `typname` name, `typnamespace` oid, `typlen` int2, `typtype` char, `typelem` oid, `typbasetype` oid, `typrelid` oid, `typarray` oid, `typnotnull` bool, `typinput` text, `typoutput` text, `typowner` oid, `typacl` text[], `typisdefined` bool, `typtypmod` int4, `typcollation` oid, `typstorage` char, `typalign` char, `typbyval` bool, `typdelim` char, `typcategory` char, `typispreferred` bool, `typdefault` text, `typdefaultbin` text, `typreceive` text, `typsend` text, `typmodin` text, `typmodout` text, `typanalyze` text, `typsubscript` text | Built-in base, array, range, multirange, geometry, money, bit, macaddr and pseudo types (`void`, `trigger`, `record`), plus your enums, composites, domains, custom ranges, and extension types (`vector`, `citext`, `hstore`, `ltree`, `lquery`, `ltxtquery`). No row for `xid` or for `regclass`, `regtype` and the other `reg` types |
| `pg_enum` | `oid` oid, `enumtypid` oid, `enumsortorder` float8, `enumlabel` name |  |
| `pg_range` | `rngtypid` oid, `rngsubtype` oid, `rngmultitypid` oid, `rngcollation` oid, `rngsubopc` oid, `rngcanonical` text, `rngsubdiff` text | The 6 built-in range types plus any custom `CREATE TYPE ... AS RANGE` types |
| `pg_proc` | `oid` oid, `proname` name, `pronamespace` oid, `prokind` char, `prorettype` oid, `pronargs` int4, `pronargdefaults` int4, `proargtypes` text, `prosrc` text, `provolatile` char, `proisstrict` bool, `proretset` bool, `proowner` oid, `prosecdef` bool, `prolang` oid, `proacl` text[], `procost` float4, `prorows` float4, `prosupport` text, `proparallel` char, `proleakproof` bool, `probin` text, `proconfig` text[], `proallargtypes` oid[], `proargmodes` text[], `proargnames` text[], `proargdefaults` text, `prosqlbody` text, `proisagg` bool, `proiswindow` bool, `protrftypes` oid[] | Your functions (`prokind = 'f'`) and procedures (`prokind = 'p'`), plus vector helpers. Built-in SQL functions are not listed. `proargtypes` is text such as `23 25`; read full signatures via `pg_get_function_arguments(oid)` |
| `pg_trigger` | `oid` oid, `tgrelid` oid, `tgname` name, `tgfoid` oid, `tgtype` int4, `tgenabled` char, `tgisinternal` bool, `tgconstraint` oid, `tgdeferrable` bool, `tginitdeferred` bool, `tgnargs` int4, `tgparentid` oid, `tgconstrrelid` oid, `tgconstrindid` oid, `tgattr` int2[], `tgargs` text, `tgqual` text, `tgoldtable` name, `tgnewtable` name | Your triggers (including `INSTEAD OF`, transition-table, and partitioned triggers). Internal FK triggers are not listed |
| `pg_depend` | `classid` oid, `objid` oid, `objsubid` int4, `refclassid` oid, `refobjid` oid, `refobjsubid` int4, `deptype` char | Extensions (`e`, including `vector`, `citext`, `hstore`, `ltree` types), partitions (`a`) and inheritance (`n`), an owned sequence on its column (`a`), a default on its sequence (`n`), and a view on the tables it reads (`n`, `i`) |
| `pg_extension` | `oid` oid, `extname` name, `extnamespace` oid, `extversion` text, `extowner` oid, `extrelocatable` bool, `extconfig` oid[], `extcondition` text[] | Installed built-in/contrib extensions |
| `pg_inherits` | `inhrelid` oid, `inhparent` oid, `inhseqno` int4, `inhdetachpending` bool | Partitions and `INHERITS` child tables |
| `pg_partitioned_table` | `partrelid` oid, `partstrat` char, `partnatts` int2, `partdefid` oid, `partattrs` int2[], `partclass` oid[], `partcollation` oid[], `partexprs` text | `partstrat`: `r`, `l`, `h` |
| `pg_policy` | `oid` oid, `polname` name, `polrelid` oid, `polcmd` char, `polpermissive` bool, `polroles` oid[], `polqual` text, `polwithcheck` text | One row per policy; `pg_policies` is easier to read |
| `pg_sequence` | `seqrelid` oid, `seqtypid` oid, `seqstart` int8, `seqincrement` int8, `seqmax` int8, `seqmin` int8, `seqcache` int8, `seqcycle` bool | All sequences, also those of serial columns |
| `pg_sequences` | `schemaname` name, `sequencename` name, `sequenceowner` name, `data_type` text, `start_value` int8, `min_value` int8, `max_value` int8, `increment_by` int8, `cycle` bool, `cache_size` int8, `last_value` int8 | The same with names. `last_value` is `NULL` until the first `nextval`. **For a `serial` column it is one too high**, here and in the sequence itself: after the row with `id = 1` it is 2. Identity columns and plain sequences give the right number |
| `pg_description` | `objoid` oid, `classoid` oid, `objsubid` int4, `description` text | Comments on objects and columns, see [COMMENT ON](ddl-and-schema.md#comments). Read them with `obj_description` and `col_description` |
| `pg_shdescription` | `objoid` oid, `classoid` oid, `description` text | Comments on databases, read with `shobj_description` |
| `pg_rewrite` | `oid` oid, `rulename` name, `ev_class` oid, `ev_type` char, `ev_enabled` char, `is_instead` bool, `ev_qual` text, `ev_action` text | `_RETURN` rows for views/materialized views plus user `CREATE RULE` rules |
| `pg_rules` | `schemaname` name, `tablename` name, `rulename` name, `definition` text | View & user rewrite rules |
| `pg_indexes` | `schemaname` name, `tablename` name, `indexname` name, `tablespace` name, `indexdef` text | All user indexes across all schemas |
| `pg_am` | `oid` oid, `amname` name, `amhandler` text, `amtype` char | 9 rows: `heap` 2, `btree` 403, `hash` 405, `gist` 783, `gin` 2742, `brin` 3580, `spgist` 4000, `hnsw` 14480, `ivfflat` 14481 |
| `pg_opclass`, `pg_opfamily` | Standard PostgreSQL columns | Built-in operator classes and families (`text_pattern_ops`, `jsonb_*`, `tsvector_ops`, `array_ops`, `*_trgm_ops`, `range_ops`, geometry, `inet_ops`, `vector_*_ops`) |
| `pg_ts_config`, `pg_ts_config_map`, `pg_ts_dict`, `pg_ts_parser`, `pg_ts_template` | Standard PostgreSQL columns | Populated with all 10 built-in FTS configurations (`simple`, `english`, `portuguese`, `spanish`, `french`, `german`, `italian`, `dutch`, `russian`, `swedish`) |
| `pg_foreign_data_wrapper`, `pg_foreign_server`, `pg_foreign_table`, `pg_user_mappings` | Standard PostgreSQL columns | Populated with FDW wrappers (`file_fdw`, `memory_fdw`), servers, mappings, and foreign tables; `pg_user_mappings.umoptions` masks other users' options to `NULL` for non-superusers (matching PostgreSQL 18) |
| `pg_largeobject_metadata`, `pg_largeobject` | `oid`, `lomowner`, `lomacl` / `loid`, `pageno`, `data` bytea | Live MVCC large objects created via `lo_*`; `pg_largeobject` requires superuser (`42501`), matching PostgreSQL 18 |
| `pg_prepared_xacts` | `transaction` oid, `gid` text, `prepared` timestamptz, `owner` name, `database` name | Active two-phase commit (`PREPARE TRANSACTION`) entries |
| `pg_language` | `oid` oid, `lanname` name, `lanowner` oid, `lanispl` bool, `lanpltrusted` bool, `lanplcallfoid` oid, `laninline` oid, `lanvalidator` oid, `lanacl` text[] | 4 rows: `internal`, `c`, `sql`, `plpgsql` |
| `pg_tablespace` | `oid` oid, `spcname` name, `spcowner` oid, `spcacl` text[], `spcoptions` text[] | 2 rows: `pg_default`, `pg_global` |
| `pg_collation` | `oid` oid, `collname` name, `collnamespace` oid, `collowner` oid, `collprovider` char, `collisdeterministic` bool, `collencoding` int4, `collcollate` text, `collctype` text, `colliculocale` text, `collicurules` text, `collversion` text | 6 built-in rows (`default` 100, `C` 950, `POSIX` 951, `ucs_basic` 952, `C.UTF-8` 953, `und-x-icu` 962) plus user `CREATE COLLATION` collations. `COLLATE "C.UTF-8"` fails with `42704` although the row exists |
| `pg_policies` | `schemaname` name, `tablename` name, `policyname` name, `permissive` text, `roles` text[], `cmd` text, `qual` text, `with_check` text |  |
| `pg_views` | `schemaname` name, `viewname` name, `viewowner` name, `definition` text | `definition` is the text you wrote |
| `pg_matviews` | `schemaname` name, `matviewname` name, `matviewowner` name, `tablespace` name, `hasindexes` bool, `ispopulated` bool, `definition` text | `definition` is the text you wrote |
| `pg_tables` | `schemaname` name, `tablename` name, `tableowner` name, `hasindexes` bool |  |
| `pg_database` | `oid` oid, `datname` name, `datdba` oid, `encoding` int4, `datistemplate` bool, `datallowconn` bool, `datcollate` text, `datctype` text, `datfrozenxid` oid, `datminmxid` oid, `datacl` text[], `datconnlimit` int4, `dattablespace` oid, `datlocprovider` char, `daticulocale` text, `daticurules` text, `datcollversion` text, `datlocale` text | `encoding` 6 is UTF8. The databases `postgres` and `bloodgres` always exist. `datcollate` is `en_US.UTF-8`, and text is [ordered that way](types-and-operators.md#text-operators). `datlocale` supports PostgreSQL 18 `pg_dump` |
| `pg_timezone_names` | `name` text, `abbrev` text, `utc_offset` text, `is_dst` bool | 19 of the zones that `AT TIME ZONE` [knows](types-and-operators.md#time-zones). `utc_offset` is text |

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
SELECT pg_get_indexdef('item_sku_key'::regclass); -- => CREATE UNIQUE INDEX item_sku_key ON public.item USING btree (sku)
SELECT pg_get_serial_sequence('item', 'id'); -- => public.item_id_seq
SELECT last_value, is_called FROM item_id_seq; -- => 1|f
SELECT sequencename, data_type, increment_by FROM pg_sequences; -- => item_id_seq|bigint|1
COMMENT ON COLUMN item.qty IS 'Pieces in stock';
SELECT d.description FROM pg_description d
  WHERE d.objoid = 'item'::regclass AND d.objsubid = 3; -- => Pieces in stock
SELECT DISTINCT tableoid, tableoid::regclass FROM pg_class; -- => 1259|1259
```

## Role catalogs {#role-catalogs}

| Relation | Columns | Notes |
| --- | --- | --- |
| `pg_roles` | `oid` oid, `rolname` name, `rolsuper` bool, `rolinherit` bool, `rolcreaterole` bool, `rolcreatedb` bool, `rolcanlogin` bool, `rolreplication` bool, `rolbypassrls` bool, `rolconnlimit` int4, `rolpassword` text, `rolvaliduntil` text, `rolconfig` text[] | `rolpassword` and `rolvaliduntil` are `NULL`. `rolconfig` holds the settings of `ALTER ROLE ... SET`, such as `{work_mem=8MB}` |
| `pg_authid` | `oid` oid, `rolname` name, `rolsuper` bool, `rolinherit` bool, `rolcreaterole` bool, `rolcreatedb` bool, `rolcanlogin` bool, `rolreplication` bool, `rolbypassrls` bool, `rolconnlimit` int4, `rolpassword` text, `rolvaliduntil` text, `rolconfig` text[] | Superuser only (`42501`). `rolpassword` holds the SCRAM verifier |
| `pg_db_role_setting` | `setdatabase` oid, `setrole` oid, `setconfig` text[] | One row for each `ALTER ROLE ... SET` or `ALTER DATABASE ... SET`; 0 stands for "all" |
| `pg_auth_members` | `roleid` oid, `member` oid, `grantor` oid, `admin_option` bool | No `inherit_option`, so `pg_dumpall` fails |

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
| `information_schema.schemata` | `catalog_name` name, `schema_name` name, `schema_owner` name |  |
| `information_schema.column_privileges` | `grantor` name, `grantee` name, `table_catalog` name, `table_schema` name, `table_name` name, `column_name` name, `privilege_type` text, `is_grantable` text | One row for each column privilege given with `GRANT ... (col)`. The own rights of the owner are not listed |

```sql
CREATE TABLE person (id INT PRIMARY KEY, name VARCHAR(20));
SELECT column_name, data_type, is_nullable, character_maximum_length
  FROM information_schema.columns WHERE table_name = 'person' ORDER BY ordinal_position; -- => id|integer|NO|NULL / name|character varying|YES|20
```

## Relations that are always empty {#empty-relations}

These relations exist so that `pg_dump` and other tools can read them. A query succeeds and returns **no rows**, whatever you have done.

| Relation | Columns |
| --- | --- |
| `pg_settings` | `name` text, `setting` text, `unit` text, `category` text, `short_desc` text, `extra_desc` text, `context` text, `vartype` text, `source` text, `min_val` text, `max_val` text, `enumvals` text[], `boot_val` text, `reset_val` text, `sourcefile` text, `sourceline` int4, `pending_restart` bool |
| `pg_aggregate` | `aggfnoid` oid, `aggkind` char, `aggnumdirectargs` int2, `aggtransfn` text, `aggfinalfn` text, `aggcombinefn` text, `aggserialfn` text, `aggdeserialfn` text, `aggmtransfn` text, `aggminvtransfn` text, `aggmfinalfn` text, `aggfinalextra` bool, `aggmfinalextra` bool, `aggfinalmodify` char, `aggmfinalmodify` char, `aggsortop` oid, `aggtranstype` oid, `aggtransspace` int4, `aggmtranstype` oid, `aggmtransspace` int4, `agginitval` text, `aggminitval` text |
| `pg_amop` | `oid` oid, `amopfamily` oid, `amoplefttype` oid, `amoprighttype` oid, `amopstrategy` int2, `amoppurpose` char, `amopopr` oid, `amopmethod` oid, `amopsortfamily` oid |
| `pg_amproc` | `oid` oid, `amprocfamily` oid, `amproclefttype` oid, `amprocrighttype` oid, `amprocnum` int2, `amproc` text |
| `pg_cast` | `oid` oid, `castsource` oid, `casttarget` oid, `castfunc` oid, `castcontext` char, `castmethod` char |
| `pg_conversion` | `oid` oid, `conname` name, `connamespace` oid, `conowner` oid, `conforencoding` int4, `contoencoding` int4, `conproc` text, `condefault` bool |
| `pg_default_acl` | `oid` oid, `defaclrole` oid, `defaclnamespace` oid, `defaclobjtype` char, `defaclacl` text[] |
| `pg_event_trigger` | `oid` oid, `evtname` name, `evtevent` name, `evtowner` oid, `evtfoid` oid, `evtenabled` char, `evttags` text[] |
| `pg_init_privs` | `objoid` oid, `classoid` oid, `objsubid` int4, `privtype` char, `initprivs` text[] |
| `pg_operator` | `oid` oid, `oprname` name, `oprnamespace` oid, `oprowner` oid, `oprkind` char, `oprcanmerge` bool, `oprcanhash` bool, `oprleft` oid, `oprright` oid, `oprresult` oid, `oprcom` oid, `oprnegate` oid, `oprcode` text, `oprrest` text, `oprjoin` text |
| `pg_publication` | `oid` oid, `pubname` name, `pubowner` oid, `puballtables` bool, `pubinsert` bool, `pubupdate` bool, `pubdelete` bool, `pubtruncate` bool, `pubviaroot` bool |
| `pg_publication_namespace` | `oid` oid, `pnpubid` oid, `pnnspid` oid |
| `pg_publication_rel` | `oid` oid, `prpubid` oid, `prrelid` oid, `prqual` text, `prattrs` int2[] |
| `pg_publication_tables` | `pubname` name, `schemaname` name, `tablename` name, `attnames` text[], `rowfilter` text |
| `pg_seclabel` | `objoid` oid, `classoid` oid, `objsubid` int4, `provider` text, `label` text |
| `pg_seclabels` | `objoid` oid, `classoid` oid, `objsubid` int4, `objtype` text, `objnamespace` oid, `objname` text, `provider` text, `label` text |
| `pg_shdepend` | `dbid` oid, `classid` oid, `objid` oid, `objsubid` int4, `refclassid` oid, `refobjid` oid, `deptype` char |
| `pg_shseclabel` | `objoid` oid, `classoid` oid, `provider` text, `label` text |
| `pg_statistic_ext` | `oid` oid, `stxrelid` oid, `stxname` name, `stxnamespace` oid, `stxowner` oid, `stxstattarget` int4, `stxkeys` int2[], `stxkind` text[], `stxexprs` text |
| `pg_subscription` | `oid` oid, `subdbid` oid, `subskiplsn` text, `subname` name, `subowner` oid, `subenabled` bool, `subbinary` bool, `substream` char, `subtwophasestate` char, `subdisableonerr` bool, `subpasswordrequired` bool, `subrunasowner` bool, `subconninfo` text, `subslotname` name, `subsynccommit` text, `subpublications` text[], `suborigin` text |
| `pg_transform` | `oid` oid, `trftype` oid, `trflang` oid, `trffromsql` oid, `trftosql` oid |

```sql
SELECT count(*) FROM pg_settings; -- => 0
SELECT count(*) FROM pg_operator; -- => 0
SELECT count(*) FROM pg_locks; -- ERROR 42P01
```

## Missing relations {#missing-relations}

All of these fail with `42P01`.

| Schema | Relations |
| --- | --- |
| `pg_catalog` | `pg_locks`, `pg_stat_sys_tables`, `pg_stat_wal_receiver`, `pg_stat_statements`, `pg_stat_bgwriter`, `pg_stat_progress_vacuum`, `pg_user`, `pg_shadow`, `pg_group`, `pg_cursors`, `pg_prepared_statements`, `pg_available_extensions`, `pg_timezone_abbrevs`, `pg_hba_file_rules`, `pg_file_settings`, `pg_config`, `pg_backend_memory_contexts` |
| `information_schema` | `sequences`, `table_constraints`, `key_column_usage`, `constraint_column_usage`, `constraint_table_usage`, `referential_constraints`, `check_constraints`, `routines`, `parameters`, `triggers`, `role_table_grants`, `table_privileges`, `usage_privileges`, `enabled_roles`, `applicable_roles`, `domains`, `element_types`, `routine_privileges`, `information_schema_catalog_name`, `character_sets`, `collations`, `view_table_usage`, `column_udt_usage` |

| You want | Use |
| --- | --- |
| `pg_settings` (empty), `SHOW ALL` (`42704`) | `SHOW name` or `current_setting('name', true)` for one setting |
| `pg_locks` | `lock_timeout` and the error text of `55P03` and `40P01` |
| `currval` (`42883`) | `pg_sequences.last_value`, or `SELECT last_value, log_cnt, is_called FROM sequence_name` |
| `pg_user`, `pg_shadow` | `pg_roles`, `pg_authid` |
| `information_schema.table_constraints`, `key_column_usage` | `pg_constraint` |
| `pg_prepared_statements` | Nothing lists them; keep the names in your program |
| `pg_available_extensions` | [Extension list](ddl-and-schema.md) |

These gaps, and the empty relations, make some tools fail. Tested results: [driver and ORM compatibility](c-abi-and-connectors.md#drivers).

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
| `search_path` | `"$user", public` | Text | Resolves unqualified object names across schemas in order (`CREATE SCHEMA` supported). An empty value forces schema-qualified output in `format_type` and `pg_get_expr` |
| `timezone` | `UTC` | Text, not checked | Used only by `age()` of `timestamptz` values. **Output is always in UTC**; use `AT TIME ZONE` |
| `client_encoding` | `UTF8` | Text, not checked | **No effect.** Always UTF-8 |
| `standard_conforming_strings` | `on` | | `off` makes a backslash in plain `'...'` strings an escape, as in `E'...'` |
| `server_version` | `16.0` | Read-only, `SET` fails with `55P02` | |
| `server_encoding` | `UTF8` | Same | |
| `is_superuser` | `on` or `off` | Same | Whether the current role is a superuser |
| `client_min_messages` | `notice` | `debug5` to `debug1`, `log`, `notice`, `warning`, `error`; not checked | Lowest level of the `RAISE` messages that reach the client. `INFO` always does |
| `transaction_read_only` | `off` | Boolean | `on`: writes in this transaction fail with `25006` |
| `default_transaction_read_only` | `off` | Boolean | Value for new transactions |
| `ivfflat.probes` | `1` | 1 to 32768, otherwise `22023` | Lists that an IVFFlat search reads: more is slower and finds more |
| `row_security` | `on` | Boolean, otherwise `22023` | `off`: a query that a policy would filter [fails with `42501`](security-auth-and-rls.md#row-security-setting) |
| `idle_in_transaction_session_timeout`, `transaction_timeout` | `0` | Same as `statement_timeout` | **No effect.** The value is checked, but nothing is ever ended |
| `extra_float_digits`, `datestyle`, `intervalstyle`, `xmloption`, `check_function_bodies`, `synchronize_seqscans`, `escape_string_warning`, `quote_all_identifiers`, `default_tablespace`, `default_table_access_method`, `default_with_oids` | `1`, `ISO, MDY`, `postgres`, `content`, `on`, `on`, `on`, `off`, empty, `heap`, `off` | | **No effect.** They exist because `pg_dump` and drivers set them |
| `prefix.name` | Unset | Text | Your own values, for example for [row-level security](security-auth-and-rls.md#tenant-pattern) |

| Behavior | Detail |
| --- | --- |
| `SET unknown = x`, `RESET unknown` | `42704`, as in PostgreSQL |
| `SET` of a PostgreSQL setting that the engine does not use, such as `deadlock_timeout`, `synchronous_commit`, `bytea_output`, `enable_nestloop`, `jit`, `hnsw.ef_search` | **Accepted, no effect.** `SHOW` then returns your value, but fails with `42704` before the first `SET` |
| `SET` of a server-wide or read-only setting, such as `max_connections` or `server_version_num` | `55P02` |
| `SHOW unknown` | `42704`. This includes `server_version_num`, `max_connections` and `ALL`, and the unused settings above until you set them |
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
SHOW datestyle; -- => ISO, MDY
SET wrong_name = 1; -- ERROR 42704
SET server_version = '17'; -- ERROR 55P02
SHOW ivfflat.probes; -- => 1
SET ivfflat.probes = 0; -- ERROR 22023
SHOW default_transaction_read_only; -- => off
SELECT current_setting('app.tenant', true) IS NULL; -- => t
SET app.tenant = '7';
SELECT current_setting('app.tenant')::int + 1; -- => 8
```

## SQLSTATE codes {#sqlstates}

Every code that the engine or the server sends. A code that is not here comes from your own `RAISE`, or from the driver.

### Connection, login and limits {#sqlstates-connection}

| Code | Cause | Fix |
| --- | --- | --- |
| `08P01` | Message out of order or damaged; TLS or channel binding missing. also too few parameters, and in the JavaScript package any wrong number of them | Correct the client; reconnect |
| `28000` | Unknown role, `NOLOGIN`, or a connection without required TLS | Use another role or TLS |
| `28P01` | Wrong password | Use the token of the ready file, or the role password |
| `53300` | Too many sessions, or the role is over its connection limit | Close connections; use a pool; raise `max_sessions` |
| `53200` | Reply does not fit in memory (server and WASM layer) | Fetch fewer rows |
| `54000` | A limit: name, value, message, join result, `NOTIFY` payload over 8,000 bytes, more than 256 `PREPARE` statements in a session, transaction ID space | Make it smaller |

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
| `42809` | Wrong kind of object, for example a write to a materialized view | |
| `42830` | Foreign key does not point to a unique key | Add the unique constraint |
| `42P02` | No such parameter `$n` | |
| `26000` | Unknown prepared statement, also in `EXECUTE` and `DEALLOCATE` | Prepare again; it ends with the connection, `DISCARD ALL` or `DISCARD PLANS` |
| `42P05` | `PREPARE` with a name that is in use | `DEALLOCATE` it first |
| `34000` | Unknown cursor or portal | |
| `42P03` | Cursor is already open | Close it first |
| `3D000` | No such database in `DROP DATABASE`, `COMMENT ON DATABASE` or a dump | |
| `3F000` | No such schema in `CREATE`, `GRANT`, `COMMENT ON SCHEMA`, a privilege function or a cast to `regnamespace` | Create the schema first with `CREATE SCHEMA`, or use `public` |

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
| `428C9` | Explicit value for a `GENERATED ALWAYS` identity column or a generated column | Leave the column out, write `DEFAULT`, or use `OVERRIDING SYSTEM VALUE` for an identity column |
| `42P17` | Definition of a generated column, index, policy or partition is not valid | |
| `42939` | Reserved role name | Do not start with `pg_` |
| `2BP01` | Other objects depend on it, for example a default on its sequence | `CASCADE`, or drop them first |
| `0LP01` | Role membership would be a circle, or bad grant options | |
| `42501` | Missing privilege, not the owner, a row-level security check failed, or a policy applies while `row_security` is `off` | `GRANT`; check the policy |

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
| `55P03` | Row or [table lock](transactions-mvcc-and-locking.md#lock-table) not available: `NOWAIT`, `lock_timeout`, or schema change in progress | Try again |
| `57014` | Cancelled, `statement_timeout`, or the client ended a `COPY` | |
| `25P02` | An earlier statement of this transaction failed | `ROLLBACK`, or `ROLLBACK TO` a savepoint |
| `25P01` | No transaction is open: `LOCK TABLE`, `pg_export_snapshot()`, `COMMIT AND CHAIN` | `BEGIN` |
| `25001` | `VACUUM`, `CREATE DATABASE`, `DROP DATABASE`, `CREATE INDEX CONCURRENTLY`, `DISCARD` inside a transaction; `SET TRANSACTION ISOLATION LEVEL` after the first query | Run it alone, or first |
| `25006` | Write in a `READ ONLY` transaction, or on a standby, also `COMMENT ON` and `LOCK TABLE` in a mode of `ROW EXCLUSIVE` or stronger | Begin without `READ ONLY`; write to the primary, or promote |
| `55006` | Table, role, database or slot is in use, or the table has waiting trigger events | End the other statement or session; try again |
| `55P02` | `SET` of a setting that cannot be changed, such as `server_version` | Leave it out |
| `55000` | Wrong state: write to a view without an `INSTEAD OF` trigger or rule, materialized view not filled, table changed during a `COPY`, slot of another database, sequence and table with different owners in `OWNED BY`, cursor moved backward, record variable without a value | |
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
