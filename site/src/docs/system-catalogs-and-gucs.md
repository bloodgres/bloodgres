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
- **A relation can exist and always be empty.** `pg_operator`, `pg_cast` and `pg_aggregate` are examples: see [the list](#empty-relations). DO NOT read "no rows" there as an answer.
- Catalogs are read-only and show the objects that your transaction sees.
- DO NOT run queries copied from `psql`, pgAdmin or an ORM without checking each column here.
- Name a table by OID with `'public.t'::regclass`; look up safely with `to_regclass('t')`. Show the name of your table with `tableoid::regclass` or `oid::regclass::text`. A catalog itself shows its number.
- To print a definition, use the [`pg_get_…` functions](functions-and-aggregates.md#definition-functions).

## Object catalogs (pg_catalog) {#object-catalogs}

| Relation | Columns | Notes |
| --- | --- | --- |
| `pg_namespace` | `oid` oid, `nspname` name, `nspowner` oid, `nspacl` text[] | `pg_catalog`, `public`, `information_schema`, plus any user schemas created with `CREATE SCHEMA` |
| `pg_class` | `oid` oid, `relname` name, `relnamespace` oid, `reltype` oid, `reloftype` oid, `relowner` oid, `relam` oid, `relfilenode` oid, `reltablespace` oid, `relpages` int4, `reltuples` float4, `relallvisible` int4, `relallfrozen` int4, `reltoastrelid` oid, `relhasindex` bool, `relisshared` bool, `relpersistence` char, `relkind` char, `relnatts` int2, `relchecks` int2, `relhasrules` bool, `relhastriggers` bool, `relhassubclass` bool, `relrowsecurity` bool, `relforcerowsecurity` bool, `relispopulated` bool, `relreplident` char, `relispartition` bool, `relrewrite` oid, `relfrozenxid` oid, `relminmxid` oid, `relacl` text[], `reloptions` text[], `relpartbound` text | `relkind`: `r` table, `i` index, `v` view, `m` materialized view, `p` partitioned table, `I` partitioned index, `S` sequence (including serial/identity), `f` foreign table. The catalog tables themselves are not listed. `relpersistence`: `p` permanent, `t` temporary, `u` unlogged. `relam` is 2 (`heap`) or the index method. `relpartbound` is the text for `pg_get_expr`. `relallvisible` and `relallfrozen` support PostgreSQL 18 `pg_dump` |
| `pg_attribute` | `attrelid` oid, `attname` name, `atttypid` oid, `attlen` int2, `attnum` int2, `atttypmod` int4, `attndims` int2, `attbyval` bool, `attalign` char, `attstorage` char, `attcompression` char, `attnotnull` bool, `atthasdef` bool, `atthasmissing` bool, `attidentity` char, `attgenerated` char, `attisdropped` bool, `attislocal` bool, `attinhcount` int2, `attcollation` oid, `attstattarget` int2, `attacl` text[], `attoptions` text[], `attfdwoptions` text[], `attmissingval` text | `attidentity`: `a` for `GENERATED ALWAYS`, `d` for `BY DEFAULT`, empty for other columns, also serial ones. `attgenerated`: `s` or empty. `atttypmod` as in PostgreSQL |
| `pg_attrdef` | `oid` oid, `adrelid` oid, `adnum` int2, `adbin` text | `adbin` is SQL text, not a node tree |
| `pg_index` | `indexrelid` oid, `indrelid` oid, `indnatts` int2, `indnkeyatts` int2, `indisunique` bool, `indnullsnotdistinct` bool, `indisprimary` bool, `indisexclusion` bool, `indimmediate` bool, `indisclustered` bool, `indisvalid` bool, `indcheckxmin` bool, `indisready` bool, `indislive` bool, `indisreplident` bool, `indkey` int2vector, `indcollation` oidvector, `indclass` oidvector, `indoption` int2vector, `indexprs` text, `indpred` text | `indkey` is an `int2vector`: text such as `3 0`, first element `indkey[0]`; `0` stands for an expression. `indexprs` and `indpred` are always `NULL`, so read `pg_get_indexdef(indexrelid)`. `x = ANY (indkey)` fails with `22P02` |
| `pg_constraint` | `oid` oid, `conname` name, `connamespace` oid, `contype` char, `condeferrable` bool, `condeferred` bool, `conenforced` bool, `convalidated` bool, `conrelid` oid, `contypid` oid, `conindid` oid, `conparentid` oid, `confrelid` oid, `confupdtype` char, `confdeltype` char, `confmatchtype` char, `conislocal` bool, `coninhcount` int2, `connoinherit` bool, `conperiod` bool, `conkey` int2[], `confkey` int2[], `conpfeqop` oid[], `conppeqop` oid[], `conffeqop` oid[], `confdelsetcols` int2[], `conexclop` oid[], `conbin` text | `contype`: `p`, `u`, `c`, `f`, `x`. `conkey` is `NULL` for `CHECK`. Text of the constraint: `pg_get_constraintdef(oid)` |
| `pg_type` | `oid` oid, `typname` name, `typnamespace` oid, `typowner` oid, `typlen` int2, `typbyval` bool, `typtype` char, `typcategory` char, `typispreferred` bool, `typisdefined` bool, `typdelim` char, `typrelid` oid, `typsubscript` regproc, `typelem` oid, `typarray` oid, `typinput` regproc, `typoutput` regproc, `typreceive` regproc, `typsend` regproc, `typmodin` regproc, `typmodout` regproc, `typanalyze` regproc, `typalign` char, `typstorage` char, `typnotnull` bool, `typbasetype` oid, `typtypmod` int4, `typndims` int4, `typcollation` oid, `typdefaultbin` text, `typdefault` text, `typacl` text[] | Built-in base, array, range, multirange, geometry, money, bit, macaddr and pseudo types (`void`, `trigger`, `record`), plus your enums, composites, domains, custom ranges, and extension types (`vector`, `citext`, `hstore`, `ltree`, `lquery`, `ltxtquery`). No row for `xid` or for `regclass`, `regtype` and the other `reg` types |
| `pg_enum` | `oid` oid, `enumtypid` oid, `enumsortorder` float4, `enumlabel` name |  |
| `pg_range` | `rngtypid` oid, `rngsubtype` oid, `rngmultitypid` oid, `rngcollation` oid, `rngsubopc` oid, `rngcanonical` regproc, `rngsubdiff` regproc | The 6 built-in range types plus any custom `CREATE TYPE ... AS RANGE` types |
| `pg_proc` | `oid` oid, `proname` name, `pronamespace` oid, `proowner` oid, `prolang` oid, `procost` float4, `prorows` float4, `provariadic` oid, `prosupport` regproc, `prokind` char, `prosecdef` bool, `proleakproof` bool, `proisstrict` bool, `proretset` bool, `provolatile` char, `proparallel` char, `pronargs` int2, `pronargdefaults` int2, `prorettype` oid, `proargtypes` oidvector, `proallargtypes` oid[], `proargmodes` text[], `proargnames` text[], `proargdefaults` text, `protrftypes` oid[], `prosrc` text, `probin` text, `prosqlbody` text, `proconfig` text[], `proacl` text[], `proisagg` bool, `proiswindow` bool | Your functions (`prokind = 'f'`) and procedures (`prokind = 'p'`), plus vector helpers. Built-in SQL functions are not listed. `proargtypes` is text such as `23 25`; read full signatures via `pg_get_function_arguments(oid)` |
| `pg_trigger` | `oid` oid, `tgrelid` oid, `tgparentid` oid, `tgname` name, `tgfoid` oid, `tgtype` int2, `tgenabled` char, `tgisinternal` bool, `tgconstrrelid` oid, `tgconstrindid` oid, `tgconstraint` oid, `tgdeferrable` bool, `tginitdeferred` bool, `tgnargs` int2, `tgattr` int2vector, `tgargs` bytea, `tgqual` text, `tgoldtable` name, `tgnewtable` name | Your triggers (including `INSTEAD OF`, transition-table, and partitioned triggers). Internal FK triggers are not listed |
| `pg_depend` | `classid` oid, `objid` oid, `objsubid` int4, `refclassid` oid, `refobjid` oid, `refobjsubid` int4, `deptype` char | Extensions (`e`, including `vector`, `citext`, `hstore`, `ltree` types), partitions (`a`) and inheritance (`n`), an owned sequence on its column (`a`), a default on its sequence (`n`), and a view on the tables it reads (`n`, `i`) |
| `pg_extension` | `oid` oid, `extname` name, `extowner` oid, `extnamespace` oid, `extrelocatable` bool, `extversion` text, `extconfig` oid[], `extcondition` text[] | Installed built-in/contrib extensions |
| `pg_inherits` | `inhrelid` oid, `inhparent` oid, `inhseqno` int4, `inhdetachpending` bool | Partitions and `INHERITS` child tables |
| `pg_partitioned_table` | `partrelid` oid, `partstrat` char, `partnatts` int2, `partdefid` oid, `partattrs` int2vector, `partclass` oidvector, `partcollation` oidvector, `partexprs` text | `partstrat`: `r`, `l`, `h` |
| `pg_policy` | `oid` oid, `polname` name, `polrelid` oid, `polcmd` char, `polpermissive` bool, `polroles` oid[], `polqual` text, `polwithcheck` text | One row per policy; `pg_policies` is easier to read |
| `pg_sequence` | `seqrelid` oid, `seqtypid` oid, `seqstart` int8, `seqincrement` int8, `seqmax` int8, `seqmin` int8, `seqcache` int8, `seqcycle` bool | All sequences, also those of serial columns |
| `pg_sequences` | `schemaname` name, `sequencename` name, `sequenceowner` name, `data_type` text, `start_value` int8, `min_value` int8, `max_value` int8, `increment_by` int8, `cycle` bool, `cache_size` int8, `last_value` int8 | The same with names. `last_value` is `NULL` until the first `nextval`. **For a `serial` column it is one too high**, here and in the sequence itself: after the row with `id = 1` it is 2. Identity columns and plain sequences give the right number |
| `pg_description` | `objoid` oid, `classoid` oid, `objsubid` int4, `description` text | Comments on objects and columns, see [COMMENT ON](ddl-and-schema.md#comments). Read them with `obj_description` and `col_description` |
| `pg_shdescription` | `objoid` oid, `classoid` oid, `description` text | Comments on databases, read with `shobj_description` |
| `pg_rewrite` | `oid` oid, `rulename` name, `ev_class` oid, `ev_type` char, `ev_enabled` char, `is_instead` bool, `ev_qual` text, `ev_action` text | `_RETURN` rows for views/materialized views plus user `CREATE RULE` rules |
| `pg_rules` | `schemaname` name, `tablename` name, `rulename` name, `definition` text | View & user rewrite rules |
| `pg_indexes` | `schemaname` name, `tablename` name, `indexname` name, `tablespace` name, `indexdef` text | All user indexes across all schemas |
| `pg_am` | `oid` oid, `amname` name, `amhandler` regproc, `amtype` char | 9 rows: `heap` 2, `btree` 403, `hash` 405, `gist` 783, `gin` 2742, `brin` 3580, `spgist` 4000, `hnsw` 14480, `ivfflat` 14481 |
| `pg_opclass`, `pg_opfamily` | Standard PostgreSQL columns | Built-in operator classes and families (`text_pattern_ops`, `jsonb_*`, `tsvector_ops`, `array_ops`, `*_trgm_ops`, `range_ops`, geometry, `inet_ops`, `vector_*_ops`) |
| `pg_ts_config`, `pg_ts_config_map`, `pg_ts_dict`, `pg_ts_parser`, `pg_ts_template` | Standard PostgreSQL columns | Populated with all 10 built-in FTS configurations (`simple`, `english`, `portuguese`, `spanish`, `french`, `german`, `italian`, `dutch`, `russian`, `swedish`) |
| `pg_foreign_data_wrapper`, `pg_foreign_server`, `pg_foreign_table`, `pg_user_mappings` | Standard PostgreSQL columns | Populated with FDW wrappers (`file_fdw`, `memory_fdw`), servers, mappings, and foreign tables; `pg_user_mappings.umoptions` masks other users' options to `NULL` for non-superusers (matching PostgreSQL 18) |
| `pg_largeobject_metadata`, `pg_largeobject` | `oid`, `lomowner`, `lomacl` / `loid`, `pageno`, `data` bytea | Live MVCC large objects created via `lo_*`; `pg_largeobject` requires superuser (`42501`), matching PostgreSQL 18 |
| `pg_prepared_xacts` | `transaction` oid, `gid` text, `prepared` timestamptz, `owner` name, `database` name | Active two-phase commit (`PREPARE TRANSACTION`) entries |
| `pg_language` | `oid` oid, `lanname` name, `lanowner` oid, `lanispl` bool, `lanpltrusted` bool, `lanplcallfoid` oid, `laninline` oid, `lanvalidator` oid, `lanacl` text[] | 4 rows: `internal`, `c`, `sql`, `plpgsql` |
| `pg_tablespace` | `oid` oid, `spcname` name, `spcowner` oid, `spcacl` text[], `spcoptions` text[] | 2 rows: `pg_default`, `pg_global` |
| `pg_collation` | `oid` oid, `collname` name, `collnamespace` oid, `collowner` oid, `collprovider` char, `collisdeterministic` bool, `collencoding` int4, `collcollate` text, `collctype` text, `colllocale` text, `collicurules` text, `collversion` text, `colliculocale` text | 6 built-in rows (`default` 100, `C` 950, `POSIX` 951, `ucs_basic` 952, `C.UTF-8` 953, `und-x-icu` 962) plus user `CREATE COLLATION` collations. `COLLATE "C.UTF-8"` fails with `42704` although the row exists |
| `pg_policies` | `schemaname` name, `tablename` name, `policyname` name, `permissive` text, `roles` text[], `cmd` text, `qual` text, `with_check` text |  |
| `pg_views` | `schemaname` name, `viewname` name, `viewowner` name, `definition` text | `definition` is the text you wrote |
| `pg_matviews` | `schemaname` name, `matviewname` name, `matviewowner` name, `tablespace` name, `hasindexes` bool, `ispopulated` bool, `definition` text | `definition` is the text you wrote |
| `pg_tables` | `schemaname` name, `tablename` name, `tableowner` name, `tablespace` name, `hasindexes` bool, `hasrules` bool, `hastriggers` bool, `rowsecurity` bool |  |
| `pg_database` | `oid` oid, `datname` name, `datdba` oid, `encoding` int4, `datlocprovider` char, `datistemplate` bool, `datallowconn` bool, `dathasloginevt` bool, `datconnlimit` int4, `datfrozenxid` oid, `datminmxid` oid, `dattablespace` oid, `datcollate` text, `datctype` text, `datlocale` text, `daticurules` text, `datcollversion` text, `datacl` text[], `daticulocale` text | `encoding` 6 is UTF8. The databases `postgres` and `bloodgres` always exist. `datcollate` is `en_US.UTF-8`, and text is [ordered that way](types-and-operators.md#text-operators). `datlocale` supports PostgreSQL 18 `pg_dump` |
| `pg_timezone_names` | `name` text, `abbrev` text, `utc_offset` text, `is_dst` bool | 19 of the zones that `AT TIME ZONE` [knows](types-and-operators.md#time-zones). `utc_offset` is text |
| `pg_available_extensions` | `name` name, `default_version` text, `installed_version` text, `comment` text | See [extensions](ddl-and-schema.md#extensions) |

Useful queries:

```sql
CREATE TABLE item (id BIGSERIAL PRIMARY KEY, sku TEXT UNIQUE, qty INT NOT NULL DEFAULT 1);
SELECT relname FROM pg_class WHERE relkind = 'r' AND relname = 'item'; -- => item
SELECT a.attname, format_type(a.atttypid, a.atttypmod) FROM pg_attribute a
  WHERE a.attrelid = 'item'::regclass AND a.attnum > 0 ORDER BY a.attnum; -- => id|bigint / sku|text / qty|integer
SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint
  WHERE conrelid = 'item'::regclass AND contype <> 'n' ORDER BY conname; -- => item_pkey|PRIMARY KEY (id) / item_sku_key|UNIQUE (sku)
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
| `pg_auth_members` | `oid` oid, `roleid` oid, `member` oid, `grantor` oid, `admin_option` bool, `inherit_option` bool, `set_option` bool |  |
| `pg_user` | `usename` name, `usesysid` oid, `usecreatedb` bool, `usesuper` bool, `userepl` bool, `usebypassrls` bool, `passwd` text, `valuntil` timestamptz, `useconfig` text[] | `passwd` is always `********` |

## Statistics and replication {#statistics}

| Relation | Columns | Notes |
| --- | --- | --- |
| `pg_stat_activity` | `datid` oid, `datname` name, `pid` int4, `leader_pid` int4, `usesysid` oid, `usename` name, `application_name` text, `client_addr` inet, `client_hostname` text, `client_port` int4, `backend_start` timestamptz, `xact_start` timestamptz, `query_start` timestamptz, `state_change` timestamptz, `wait_event_type` text, `wait_event` text, `state` text, `backend_xid` oid, `backend_xmin` oid, `query_id` int8, `query` text, `backend_type` text | One row per session. No client address, no start times, no wait events |
| `pg_stat_user_tables` | `relid` oid, `schemaname` name, `relname` name, `seq_scan` int8, `last_seq_scan` timestamptz, `seq_tup_read` int8, `idx_scan` int8, `last_idx_scan` timestamptz, `idx_tup_fetch` int8, `n_tup_ins` int8, `n_tup_upd` int8, `n_tup_del` int8, `n_tup_hot_upd` int8, `n_tup_newpage_upd` int8, `n_live_tup` int8, `n_dead_tup` int8, `n_mod_since_analyze` int8, `n_ins_since_vacuum` int8, `last_vacuum` timestamptz, `last_autovacuum` timestamptz, `last_analyze` timestamptz, `last_autoanalyze` timestamptz, `vacuum_count` int8, `autovacuum_count` int8, `analyze_count` int8, `autoanalyze_count` int8, `total_vacuum_time` float8, `total_autovacuum_time` float8, `total_analyze_time` float8, `total_autoanalyze_time` float8 | No `n_live_tup`, `n_dead_tup`, `last_vacuum` or `last_analyze` |
| `pg_stat_all_tables` | `relid` oid, `schemaname` name, `relname` name, `seq_scan` int8, `last_seq_scan` timestamptz, `seq_tup_read` int8, `idx_scan` int8, `last_idx_scan` timestamptz, `idx_tup_fetch` int8, `n_tup_ins` int8, `n_tup_upd` int8, `n_tup_del` int8, `n_tup_hot_upd` int8, `n_tup_newpage_upd` int8, `n_live_tup` int8, `n_dead_tup` int8, `n_mod_since_analyze` int8, `n_ins_since_vacuum` int8, `last_vacuum` timestamptz, `last_autovacuum` timestamptz, `last_analyze` timestamptz, `last_autoanalyze` timestamptz, `vacuum_count` int8, `autovacuum_count` int8, `analyze_count` int8, `autoanalyze_count` int8, `total_vacuum_time` float8, `total_autovacuum_time` float8, `total_analyze_time` float8, `total_autoanalyze_time` float8 | Same rows |
| `pg_stat_user_indexes` | `relid` oid, `indexrelid` oid, `schemaname` name, `relname` name, `indexrelname` name, `idx_scan` int8, `last_idx_scan` timestamptz, `idx_tup_read` int8, `idx_tup_fetch` int8 |  |
| `pg_stat_all_indexes` | `relid` oid, `indexrelid` oid, `schemaname` name, `relname` name, `indexrelname` name, `idx_scan` int8, `last_idx_scan` timestamptz, `idx_tup_read` int8, `idx_tup_fetch` int8 | Same rows |
| `pg_stat_database` | `datid` oid, `datname` name, `numbackends` int4, `xact_commit` int8, `xact_rollback` int8, `tup_returned` int8, `tup_fetched` int8, `tup_inserted` int8, `tup_updated` int8, `tup_deleted` int8, `deadlocks` int8 |  |
| `pg_statio_user_tables` | `relid` oid, `schemaname` name, `relname` name, `heap_blks_read` int8, `heap_blks_hit` int8, `idx_blks_read` int8, `idx_blks_hit` int8 |  |
| `pg_statio_all_tables` | `relid` oid, `schemaname` name, `relname` name, `heap_blks_read` int8, `heap_blks_hit` int8, `idx_blks_read` int8, `idx_blks_hit` int8 | Same rows |
| `pg_stats` | `schemaname` name, `tablename` name, `attname` name, `inherited` bool, `null_frac` float4, `avg_width` int4, `n_distinct` float4, `most_common_vals` text, `most_common_freqs` float4[], `histogram_bounds` text | Filled by `ANALYZE` |
| `pg_statistic` | `starelid` oid, `staattnum` int2, `stainherit` bool, `stanullfrac` float4, `stawidth` int4, `stadistinct` float4, `stakind1` int2, `stakind2` int2, `stavalues1` text, `stanumbers1` float4[], `stavalues2` text | Superuser only (`42501`) |
| `pg_stat_replication` | `pid` int4, `usename` name, `application_name` text, `state` text, `sent_lsn` text, `write_lsn` text, `flush_lsn` text, `replay_lsn` text, `sync_state` text | One row per connected standby or slot reader |
| `pg_replication_slots` | `slot_name` name, `plugin` name, `slot_type` text, `database` name, `active` bool, `active_pid` int4, `restart_lsn` text, `confirmed_flush_lsn` text | See [slots](replication-and-cdc.md#slots) |
| `pg_locks` | `locktype` text, `database` oid, `relation` oid, `page` int4, `tuple` int2, `virtualxid` text, `transactionid` oid, `classid` oid, `objid` oid, `objsubid` int2, `virtualtransaction` text, `pid` int4, `mode` text, `granted` bool, `fastpath` bool, `waitstart` timestamptz | Table, row, transaction and advisory locks that are held or waited for |
| `pg_prepared_statements` | `name` text, `statement` text, `prepare_time` timestamptz, `parameter_types` text[], `result_types` text[], `from_sql` bool, `generic_plans` int8, `custom_plans` int8 | Statements of this session, from `PREPARE` and from the wire protocol |
| `pg_cursors` | `name` text, `statement` text, `is_holdable` bool, `is_binary` bool, `is_scrollable` bool, `creation_time` timestamptz | Open [cursors](sql-syntax-and-dml.md#cursors) of this session |

Counters live in memory and start again at zero after a restart.

## information_schema {#information-schema}

| Relation | Columns | Notes |
| --- | --- | --- |
| `information_schema.tables` | `table_catalog` name, `table_schema` name, `table_name` name, `table_type` varchar, `self_referencing_column_name` name, `reference_generation` varchar, `user_defined_type_catalog` name, `user_defined_type_schema` name, `user_defined_type_name` name, `is_insertable_into` varchar, `is_typed` varchar, `commit_action` varchar | `table_type`: `BASE TABLE` or `VIEW` |
| `information_schema.columns` | `table_catalog` name, `table_schema` name, `table_name` name, `column_name` name, `ordinal_position` int4, `column_default` varchar, `is_nullable` varchar, `data_type` varchar, `character_maximum_length` int4, `character_octet_length` int4, `numeric_precision` int4, `numeric_precision_radix` int4, `numeric_scale` int4, `datetime_precision` int4, `interval_type` varchar, `interval_precision` int4, `character_set_catalog` name, `character_set_schema` name, `character_set_name` name, `collation_catalog` name, `collation_schema` name, `collation_name` name, `domain_catalog` name, `domain_schema` name, `domain_name` name, `udt_catalog` name, `udt_schema` name, `udt_name` name, `scope_catalog` name, `scope_schema` name, `scope_name` name, `maximum_cardinality` int4, `dtd_identifier` name, `is_self_referencing` varchar, `is_identity` varchar, `identity_generation` varchar, `identity_start` varchar, `identity_increment` varchar, `identity_maximum` varchar, `identity_minimum` varchar, `identity_cycle` varchar, `is_generated` varchar, `generation_expression` varchar, `is_updatable` varchar | No `numeric_precision`, `is_identity` or `is_generated` |
| `information_schema.views` | `table_catalog` name, `table_schema` name, `table_name` name, `view_definition` varchar, `check_option` varchar, `is_updatable` varchar, `is_insertable_into` varchar, `is_trigger_updatable` varchar, `is_trigger_deletable` varchar, `is_trigger_insertable_into` varchar |  |
| `information_schema.schemata` | `catalog_name` name, `schema_name` name, `schema_owner` name, `default_character_set_catalog` name, `default_character_set_schema` name, `default_character_set_name` name, `sql_path` varchar |  |
| `information_schema.column_privileges` | `grantor` name, `grantee` name, `table_catalog` name, `table_schema` name, `table_name` name, `column_name` name, `privilege_type` varchar, `is_grantable` varchar | One row for each column privilege given with `GRANT ... (col)`. The own rights of the owner are not listed |
| `information_schema.sequences` | `sequence_catalog` name, `sequence_schema` name, `sequence_name` name, `data_type` varchar, `numeric_precision` int4, `numeric_precision_radix` int4, `numeric_scale` int4, `start_value` varchar, `minimum_value` varchar, `maximum_value` varchar, `increment` varchar, `cycle_option` varchar |  |
| `information_schema.table_constraints` | `constraint_catalog` name, `constraint_schema` name, `constraint_name` name, `table_catalog` name, `table_schema` name, `table_name` name, `constraint_type` varchar, `is_deferrable` varchar, `initially_deferred` varchar, `enforced` varchar, `nulls_distinct` varchar |  |
| `information_schema.key_column_usage` | `constraint_catalog` name, `constraint_schema` name, `constraint_name` name, `table_catalog` name, `table_schema` name, `table_name` name, `column_name` name, `ordinal_position` int4, `position_in_unique_constraint` int4 |  |
| `information_schema.constraint_column_usage` | `table_catalog` name, `table_schema` name, `table_name` name, `column_name` name, `constraint_catalog` name, `constraint_schema` name, `constraint_name` name |  |
| `information_schema.constraint_table_usage` | `table_catalog` name, `table_schema` name, `table_name` name, `constraint_catalog` name, `constraint_schema` name, `constraint_name` name |  |
| `information_schema.referential_constraints` | `constraint_catalog` name, `constraint_schema` name, `constraint_name` name, `unique_constraint_catalog` name, `unique_constraint_schema` name, `unique_constraint_name` name, `match_option` varchar, `update_rule` varchar, `delete_rule` varchar |  |
| `information_schema.check_constraints` | `constraint_catalog` name, `constraint_schema` name, `constraint_name` name, `check_clause` varchar |  |
| `information_schema.routines` | `specific_catalog` name, `specific_schema` name, `specific_name` name, `routine_catalog` name, `routine_schema` name, `routine_name` name, `routine_type` varchar, `module_catalog` name, `module_schema` name, `module_name` name, `udt_catalog` name, `udt_schema` name, `udt_name` name, `data_type` varchar, `character_maximum_length` int4, `character_octet_length` int4, `character_set_catalog` name, `character_set_schema` name, `character_set_name` name, `collation_catalog` name, `collation_schema` name, `collation_name` name, `numeric_precision` int4, `numeric_precision_radix` int4, `numeric_scale` int4, `datetime_precision` int4, `interval_type` varchar, `interval_precision` int4, `type_udt_catalog` name, `type_udt_schema` name, `type_udt_name` name, `scope_catalog` name, `scope_schema` name, `scope_name` name, `maximum_cardinality` int4, `dtd_identifier` name, `routine_body` varchar, `routine_definition` varchar, `external_name` varchar, `external_language` varchar, `parameter_style` varchar, `is_deterministic` varchar, `sql_data_access` varchar, `is_null_call` varchar, `sql_path` varchar, `schema_level_routine` varchar, `max_dynamic_result_sets` int4, `is_user_defined_cast` varchar, `is_implicitly_invocable` varchar, `security_type` varchar, `to_sql_specific_catalog` name, `to_sql_specific_schema` name, `to_sql_specific_name` name, `as_locator` varchar, `created` timestamptz, `last_altered` timestamptz, `new_savepoint_level` varchar, `is_udt_dependent` varchar, `result_cast_from_data_type` varchar, `result_cast_as_locator` varchar, `result_cast_char_max_length` int4, `result_cast_char_octet_length` int4, `result_cast_char_set_catalog` name, `result_cast_char_set_schema` name, `result_cast_char_set_name` name, `result_cast_collation_catalog` name, `result_cast_collation_schema` name, `result_cast_collation_name` name, `result_cast_numeric_precision` int4, `result_cast_numeric_precision_radix` int4, `result_cast_numeric_scale` int4, `result_cast_datetime_precision` int4, `result_cast_interval_type` varchar, `result_cast_interval_precision` int4, `result_cast_type_udt_catalog` name, `result_cast_type_udt_schema` name, `result_cast_type_udt_name` name, `result_cast_scope_catalog` name, `result_cast_scope_schema` name, `result_cast_scope_name` name, `result_cast_maximum_cardinality` int4, `result_cast_dtd_identifier` name |  |
| `information_schema.parameters` | `specific_catalog` name, `specific_schema` name, `specific_name` name, `ordinal_position` int4, `parameter_mode` varchar, `is_result` varchar, `as_locator` varchar, `parameter_name` name, `data_type` varchar, `character_maximum_length` int4, `character_octet_length` int4, `character_set_catalog` name, `character_set_schema` name, `character_set_name` name, `collation_catalog` name, `collation_schema` name, `collation_name` name, `numeric_precision` int4, `numeric_precision_radix` int4, `numeric_scale` int4, `datetime_precision` int4, `interval_type` varchar, `interval_precision` int4, `udt_catalog` name, `udt_schema` name, `udt_name` name, `scope_catalog` name, `scope_schema` name, `scope_name` name, `maximum_cardinality` int4, `dtd_identifier` name, `parameter_default` varchar |  |
| `information_schema.triggers` | `trigger_catalog` name, `trigger_schema` name, `trigger_name` name, `event_manipulation` varchar, `event_object_catalog` name, `event_object_schema` name, `event_object_table` name, `action_order` int4, `action_condition` varchar, `action_statement` varchar, `action_orientation` varchar, `action_timing` varchar, `action_reference_old_table` name, `action_reference_new_table` name, `action_reference_old_row` name, `action_reference_new_row` name, `created` timestamptz |  |
| `information_schema.role_table_grants` | `grantor` name, `grantee` name, `table_catalog` name, `table_schema` name, `table_name` name, `privilege_type` varchar, `is_grantable` varchar, `with_hierarchy` varchar |  |
| `information_schema.table_privileges` | `grantor` name, `grantee` name, `table_catalog` name, `table_schema` name, `table_name` name, `privilege_type` varchar, `is_grantable` varchar, `with_hierarchy` varchar |  |
| `information_schema.domains` | `domain_catalog` name, `domain_schema` name, `domain_name` name, `data_type` varchar, `character_maximum_length` int4, `character_octet_length` int4, `character_set_catalog` name, `character_set_schema` name, `character_set_name` name, `collation_catalog` name, `collation_schema` name, `collation_name` name, `numeric_precision` int4, `numeric_precision_radix` int4, `numeric_scale` int4, `datetime_precision` int4, `interval_type` varchar, `interval_precision` int4, `domain_default` varchar, `udt_catalog` name, `udt_schema` name, `udt_name` name, `scope_catalog` name, `scope_schema` name, `scope_name` name, `maximum_cardinality` int4, `dtd_identifier` name |  |
| `information_schema.element_types` | `object_catalog` name, `object_schema` name, `object_name` name, `object_type` varchar, `collection_type_identifier` name, `data_type` varchar, `character_maximum_length` int4, `character_octet_length` int4, `character_set_catalog` name, `character_set_schema` name, `character_set_name` name, `collation_catalog` name, `collation_schema` name, `collation_name` name, `numeric_precision` int4, `numeric_precision_radix` int4, `numeric_scale` int4, `datetime_precision` int4, `interval_type` varchar, `interval_precision` int4, `udt_catalog` name, `udt_schema` name, `udt_name` name, `scope_catalog` name, `scope_schema` name, `scope_name` name, `maximum_cardinality` int4, `dtd_identifier` name |  |

```sql
CREATE TABLE person (id INT PRIMARY KEY, name VARCHAR(20));
SELECT column_name, data_type, is_nullable, character_maximum_length
  FROM information_schema.columns WHERE table_name = 'person' ORDER BY ordinal_position; -- => id|integer|NO|NULL / name|character varying|YES|20
```

## Relations that are always empty {#empty-relations}

These relations exist so that `pg_dump` and other tools can read them. A query succeeds and returns **no rows**, whatever you have done.

| Relation | Columns |
| --- | --- |
| `pg_aggregate` | `aggfnoid` oid, `aggkind` char, `aggnumdirectargs` int2, `aggtransfn` regproc, `aggfinalfn` regproc, `aggcombinefn` regproc, `aggserialfn` regproc, `aggdeserialfn` regproc, `aggmtransfn` regproc, `aggminvtransfn` regproc, `aggmfinalfn` regproc, `aggfinalextra` bool, `aggmfinalextra` bool, `aggfinalmodify` char, `aggmfinalmodify` char, `aggsortop` oid, `aggtranstype` oid, `aggtransspace` int4, `aggmtranstype` oid, `aggmtransspace` int4, `agginitval` text, `aggminitval` text |
| `pg_amop` | `oid` oid, `amopfamily` oid, `amoplefttype` oid, `amoprighttype` oid, `amopstrategy` int2, `amoppurpose` char, `amopopr` oid, `amopmethod` oid, `amopsortfamily` oid |
| `pg_amproc` | `oid` oid, `amprocfamily` oid, `amproclefttype` oid, `amprocrighttype` oid, `amprocnum` int2, `amproc` regproc |
| `pg_cast` | `oid` oid, `castsource` oid, `casttarget` oid, `castfunc` oid, `castcontext` char, `castmethod` char |
| `pg_conversion` | `oid` oid, `conname` name, `connamespace` oid, `conowner` oid, `conforencoding` int4, `contoencoding` int4, `conproc` regproc, `condefault` bool |
| `pg_default_acl` | `oid` oid, `defaclrole` oid, `defaclnamespace` oid, `defaclobjtype` char, `defaclacl` text[] |
| `pg_event_trigger` | `oid` oid, `evtname` name, `evtevent` name, `evtowner` oid, `evtfoid` oid, `evtenabled` char, `evttags` text[] |
| `pg_init_privs` | `objoid` oid, `classoid` oid, `objsubid` int4, `privtype` char, `initprivs` text[] |
| `pg_operator` | `oid` oid, `oprname` name, `oprnamespace` oid, `oprowner` oid, `oprkind` char, `oprcanmerge` bool, `oprcanhash` bool, `oprleft` oid, `oprright` oid, `oprresult` oid, `oprcom` oid, `oprnegate` oid, `oprcode` regproc, `oprrest` regproc, `oprjoin` regproc |
| `pg_publication` | `oid` oid, `pubname` name, `pubowner` oid, `puballtables` bool, `pubinsert` bool, `pubupdate` bool, `pubdelete` bool, `pubtruncate` bool, `pubviaroot` bool, `pubgencols` char |
| `pg_publication_namespace` | `oid` oid, `pnpubid` oid, `pnnspid` oid |
| `pg_publication_rel` | `oid` oid, `prpubid` oid, `prrelid` oid, `prqual` text, `prattrs` int2vector |
| `pg_publication_tables` | `pubname` name, `schemaname` name, `tablename` name, `attnames` text[], `rowfilter` text |
| `pg_seclabel` | `objoid` oid, `classoid` oid, `objsubid` int4, `provider` text, `label` text |
| `pg_seclabels` | `objoid` oid, `classoid` oid, `objsubid` int4, `objtype` text, `objnamespace` oid, `objname` text, `provider` text, `label` text |
| `pg_shdepend` | `dbid` oid, `classid` oid, `objid` oid, `objsubid` int4, `refclassid` oid, `refobjid` oid, `deptype` char |
| `pg_shseclabel` | `objoid` oid, `classoid` oid, `provider` text, `label` text |
| `pg_statistic_ext` | `oid` oid, `stxrelid` oid, `stxname` name, `stxnamespace` oid, `stxowner` oid, `stxstattarget` int4, `stxkeys` int2[], `stxkind` text[], `stxexprs` text |
| `pg_subscription` | `oid` oid, `subdbid` oid, `subskiplsn` text, `subname` name, `subowner` oid, `subenabled` bool, `subbinary` bool, `substream` char, `subtwophasestate` char, `subdisableonerr` bool, `subpasswordrequired` bool, `subrunasowner` bool, `subfailover` bool, `subconninfo` text, `subslotname` name, `subsynccommit` text, `subpublications` text[], `suborigin` text |
| `pg_transform` | `oid` oid, `trftype` oid, `trflang` oid, `trffromsql` oid, `trftosql` oid |

```sql
SELECT count(*) FROM pg_operator; -- => 0
SELECT count(*) FROM pg_shadow; -- ERROR 42P01
```

## Missing relations {#missing-relations}

All of these fail with `42P01`.

| Schema | Relations |
| --- | --- |
| `pg_catalog` | `pg_stat_sys_tables`, `pg_stat_wal_receiver`, `pg_stat_statements`, `pg_stat_bgwriter`, `pg_stat_progress_vacuum`, `pg_shadow`, `pg_group`, `pg_timezone_abbrevs`, `pg_hba_file_rules`, `pg_file_settings`, `pg_config`, `pg_backend_memory_contexts`, `pg_shmem_allocations` |
| `information_schema` | `usage_privileges`, `enabled_roles`, `applicable_roles`, `routine_privileges`, `information_schema_catalog_name`, `character_sets`, `collations`, `view_table_usage`, `column_udt_usage` |

| You want | Use |
| --- | --- |
| `pg_shadow`, `pg_group` | `pg_roles`, `pg_authid`, `pg_auth_members` |
| `pg_operator`, `pg_cast`, `pg_aggregate` (empty) | The lists in [types](types-and-operators.md) and [functions](functions-and-aggregates.md) |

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
| `hash_mem_multiplier` | `2` | `1` to `1000` | A hash table for `GROUP BY` or a join may take `work_mem` times this |
| `shared_buffers` | `32MB` | `128kB` to `16GB` | Page cache. Superuser; for the whole server, at once |
| `toast_tuple_target` | `2048` | 128 to 8160 | Row size at which large values move [out of the row](storage-durability-and-pitr.md#toast) |
| `autovacuum` | `on` | Boolean | Superuser; for the whole server |
| `join_collapse_limit` | `8` | Number; `1` keeps the written join order | Join planning |
| `enable_seqscan`, `enable_indexscan`, `enable_indexonlyscan`, `enable_hashjoin` | `on` | Boolean, otherwise `22023` | Planner choices |
| `archive_mode` | `off` | Read-only | `on` when archiving runs |
| `archive_dir` | Empty | Read-only | Superuser to read. Set at [server start](rust-api-and-cli.md#serve) |
| `application_name` | Empty | Text | Shown in `pg_stat_activity` |
| `search_path` | `"$user", public` | Text | Resolves unqualified object names across schemas in order (`CREATE SCHEMA` supported). An empty value forces schema-qualified output in `format_type` and `pg_get_expr` |
| `timezone` | `UTC` | A [zone that Bloodgres knows](types-and-operators.md#time-zones) or an offset; otherwise `22023` | `timestamptz` values are read and shown in this zone |
| `datestyle` | `ISO, MDY` | `ISO`, `SQL`, `German`, `Postgres` with `MDY`, `DMY`, `YMD` | How dates and times are read and shown |
| `intervalstyle` | `postgres` | `postgres`, `postgres_verbose`, `sql_standard`, `iso_8601` | How intervals are shown |
| `bytea_output` | `hex` | `hex`, `escape` | How `bytea` is shown |
| `client_encoding` | `UTF8` | `UTF8`, `SQL_ASCII`, `LATIN1`, `WIN1252`; otherwise `22023` | Text is converted on its way in and out |
| `standard_conforming_strings` | `on` | | `off` makes a backslash in plain `'...'` strings an escape, as in `E'...'` |
| `server_version` | `16.0 (Bloodgres)` | Read-only, `SET` fails with `55P02` | The catalogs follow PostgreSQL 18, which `server_version_num` says: `180007` |
| `server_encoding` | `UTF8` | Same | |
| `is_superuser` | `on` or `off` | Same | Whether the current role is a superuser |
| `client_min_messages` | `notice` | `debug5` to `debug1`, `log`, `notice`, `warning`, `error`; otherwise `22023` | Lowest level of the messages that reach the client. `INFO` always does |
| `transaction_read_only` | `off` | Boolean | `on`: writes in this transaction fail with `25006` |
| `default_transaction_read_only` | `off` | Boolean | Value for new transactions |
| `ivfflat.probes` | `1` | 1 to 32768, otherwise `22023` | Lists that an IVFFlat search reads: more is slower and finds more |
| `row_security` | `on` | Boolean, otherwise `22023` | `off`: a query that a policy would filter [fails with `42501`](security-auth-and-rls.md#row-security-setting) |
| `idle_in_transaction_session_timeout`, `transaction_timeout` | `0` | Same as `statement_timeout` | End the session with [`25P03` or `25P04`](transactions-mvcc-and-locking.md#timeouts) |
| `hnsw.ef_search` | `40` | 1 to 1000, otherwise `22023` | Candidates of an HNSW search: more is slower and finds more |
| `default_text_search_config` | `pg_catalog.english` | A configuration that exists | Used by `to_tsvector(text)` and its like |
| `session_replication_role` | `origin` | `origin`, `replica`, `local`; superuser | `replica` turns ordinary triggers and foreign key checks off |
| `plpgsql.check_asserts` | `on` | Boolean | `off` skips `ASSERT` |
| `extra_float_digits`, `xmloption`, `check_function_bodies`, `synchronize_seqscans`, `escape_string_warning`, `quote_all_identifiers`, `default_tablespace`, `default_table_access_method` | As in PostgreSQL | As in PostgreSQL | **No effect.** They exist because `pg_dump` and drivers set them |
| `prefix.name` | Unset | Text | Your own values, for example for [row-level security](security-auth-and-rls.md#tenant-pattern) |

`pg_settings` and `SHOW ALL` list them all. Columns of `pg_settings`: `name` text, `setting` text, `unit` text, `category` text, `short_desc` text, `extra_desc` text, `context` text, `vartype` text, `source` text, `min_val` text, `max_val` text, `enumvals` text[], `boot_val` text, `reset_val` text, `sourcefile` text, `sourceline` int4, `pending_restart` bool.

| Behavior | Detail |
| --- | --- |
| `SET unknown = x`, `RESET unknown` | `42704`, as in PostgreSQL |
| `SET` of a PostgreSQL setting that the engine does not use, such as `deadlock_timeout`, `synchronous_commit`, `enable_nestloop`, `jit` | **Accepted, no effect.** `SHOW` returns your value, before a `SET` the default of PostgreSQL |
| `SET` of a server-wide or read-only setting, such as `max_connections` or `server_version_num` | `55P02` |
| `SHOW unknown` | `42704`, for example `lc_collate` |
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
SHOW server_version_num; -- => 180007
SELECT setting, unit FROM pg_settings WHERE name = 'statement_timeout'; -- => 0|ms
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
