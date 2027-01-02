---
title: DDL and schema
description: Every CREATE, ALTER, DROP, TRUNCATE and COMMENT form in Bloodgres, with constraint rules, index methods, partitioning, ignored options and exact SQLSTATEs.
canonical_url: https://bloodgres.github.io/bloodgres/docs/ddl-and-schema.md
order: 2
applies_to: Bloodgres engine 0.7.0 (Phases 0-18); all targets (native, WASM, C ABI)
scope: Databases, tables, columns, constraints, sequences, indexes (B-tree, GIN, HNSW), views, materialized views, enums, extensions, partitioning, ALTER, DROP, TRUNCATE, COMMENT
related: [sql-syntax-and-dml.md](sql-syntax-and-dml.md), [types-and-operators.md](types-and-operators.md), [plpgsql-and-triggers.md](plpgsql-and-triggers.md), [security-auth-and-rls.md](security-auth-and-rls.md), [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md)
sources: blood/pkg/bloodgres/src/pgdump_cat13.blood, blood/pkg/bloodgres/src/sql.blood, blood/pkg/bloodgres/src/ddl.blood, blood/pkg/bloodgres/src/constraints.blood, blood/pkg/bloodgres/src/fk.blood, blood/pkg/bloodgres/src/fk_ddl.blood, blood/pkg/bloodgres/src/secindex.blood, blood/pkg/bloodgres/src/partition11.blood, blood/pkg/bloodgres/src/merge_mview10.blood, blood/pkg/bloodgres/src/hnsw.blood, blood/pkg/bloodgres/src/gin9.blood, blood/pkg/bloodgres/src/range_net10.blood
---

# DDL and schema

DDL is transactional: `ROLLBACK` undoes any statement on this page except `CREATE DATABASE` and `DROP DATABASE`.

## Object index {#object-index}

| Object | CREATE | ALTER | DROP |
| --- | --- | --- | --- |
| `DATABASE` | [Yes](#databases) | `OWNER TO`, `SET`/`RESET` | Yes |
| `SCHEMA` | Yes (`CREATE SCHEMA [IF NOT EXISTS] [AUTHORIZATION role]` + inline elements; needs superuser, DB owner, or `CREATE ON DATABASE`, `42501`) | `RENAME TO`, `OWNER TO` | Yes (`CASCADE`/`RESTRICT`, case-sensitive) |
| `TABLE` | [Yes](#create-table) | [Yes](#alter-table) | Yes |
| `INDEX` | [Yes](#indexes) | `RENAME TO`, `ATTACH PARTITION` | Yes, also `REINDEX` |
| `SEQUENCE` | [Yes](#sequences) | `RESTART`, `INCREMENT`, `MINVALUE`, `MAXVALUE`, `START`, `CYCLE`, `OWNER TO`, `OWNED BY` | Yes |
| `VIEW` | [Yes](#views) | `OWNER TO`, `SET SCHEMA` | Yes |
| `MATERIALIZED VIEW` | [Yes](#materialized-views) | `OWNER TO` | Yes |
| `TYPE` | [Enum, composite, range](#enums) | `ADD VALUE [BEFORE\|AFTER]`, `RENAME VALUE`, `ADD ATTRIBUTE`, `RENAME TO`, `OWNER TO` | Yes |
| `DOMAIN` | [Yes](#enums) | `SET/DROP DEFAULT`, `SET/DROP NOT NULL`, `ADD/DROP CONSTRAINT`, `RENAME`, `OWNER TO` | Yes |
| `COLLATION` | Yes (`CREATE COLLATION`) | `RENAME TO`, `OWNER TO` | Yes |
| `RULE` | Yes (`CREATE [OR REPLACE] RULE`) | `0A000` | Yes |
| `EXTENSION` | [Yes](#extensions) | `0A000` | Yes |
| `FUNCTION`, `PROCEDURE`, `TRIGGER` | [plpgsql-and-triggers.md](plpgsql-and-triggers.md) | Partial | Yes |
| `FOREIGN DATA WRAPPER`, `SERVER`, `USER MAPPING`, `FOREIGN TABLE` | Yes (`file_fdw`, `memory_fdw`; superuser for FDW & `CREATE SERVER`, PG 18 ownership/schema checks for mappings & foreign tables) | Yes (`OPTIONS`, `OWNER TO`, `RENAME`) | Yes |
| `ROLE`, `USER`, `POLICY` | [security-auth-and-rls.md](security-auth-and-rls.md) | Yes (`SET`/`RESET` too) | Yes |
| `AGGREGATE`, `OPERATOR`, `CAST`, `STATISTICS`, `EVENT TRIGGER`, `PUBLICATION`, `SUBSCRIPTION`, `LANGUAGE`, `TABLESPACE` | `0A000` | `0A000` | `0A000` |

Multiple user schemas are supported (`CREATE SCHEMA`, `SET search_path`, per-schema `USAGE`/`CREATE` privileges, dotted and case-sensitive quoted names, inline `CREATE SCHEMA ... CREATE TABLE/VIEW` elements). The default `search_path` is `"$user", public`. `CREATE SCHEMA` requires a superuser, the database owner, or `CREATE ON DATABASE` (`42501` otherwise), and `AUTHORIZATION role` requires membership in `role` or superuser; see [privilege rules](security-auth-and-rls.md#superuser-only). Following PostgreSQL 15+ (CVE-2018-1058), `PUBLIC` does **not** have `CREATE` on `public` by default. For FDW objects, `CREATE`/`ALTER`/`DROP FOREIGN DATA WRAPPER` and `CREATE SERVER` require superuser (`42501`), while `ALTER`/`DROP SERVER`, `CREATE`/`ALTER`/`DROP USER MAPPING`, and `CREATE`/`ALTER`/`DROP FOREIGN TABLE` enforce PostgreSQL 18 ownership and schema `CREATE` privileges.

## Options that are accepted but do nothing {#ignored-options}

No error tells you about these. Check generated migrations for them.

| Text | Actual behaviour |
| --- | --- |
| `GLOBAL`, `LOCAL` (on `CREATE TEMP TABLE`) | Ignored (session-scoped `TEMP`/`TEMPORARY`, `ON COMMIT PRESERVE ROWS \| DELETE ROWS \| DROP`, and non-persistent `UNLOGGED` tables are supported) |
| `WITH (fillfactor = ...)`, `TABLESPACE x` after a table definition | Ignored |
| `WITH (fillfactor = ...)` of an index | Shown in `pg_indexes`, no other effect |
| Sequence `CACHE` | Ignored (sequences allocate one value at a time) |
| `COMMENT ON FUNCTION f()` for a function that does not exist | No error, nothing is stored |
| Options after `CREATE DATABASE name` | Ignored |

## Databases {#databases}

| Statement | Rule |
| --- | --- |
| `CREATE DATABASE [IF NOT EXISTS] name` | Superuser or `CREATEDB` (`42501`). Not in a transaction block (`25001`). Exists: `42P04`. The role that runs it owns the database, if there is no `OWNER role`. It gets the extensions of `template1` and the rights on its schema `public`, but no tables; with `TEMPLATE template0` it gets neither |
| `DROP DATABASE [IF EXISTS] name` | Superuser. Not in a transaction block (`25001`). Missing: `3D000`. Current database, or one with a logical replication slot: `55006` |
| Connecting to a name that does not exist | **Creates the database**, for a superuser or a role with `CREATEDB`, which then owns it. Anybody else gets `3D000`. On a standby it fails with `25006` instead |

`CREATE DATABASE IF NOT EXISTS` is an extension over PostgreSQL. Queries never cross databases.

## CREATE TABLE {#create-table}

```sql Template: CREATE TABLE grammar
CREATE TABLE [ IF NOT EXISTS ] name (
  { column type [ column_constraint ... ] | table_constraint } [, ...]
) [ PARTITION BY { RANGE | LIST | HASH } ( key [, ...] ) ]

CREATE TABLE name PARTITION OF parent [ ( { column NOT NULL | column DEFAULT expr | CHECK (...) } [, ...] ) ]
  { FOR VALUES bounds | DEFAULT } [ PARTITION BY ... ]
```

| Form | Result |
| --- | --- |
| Name exists | `42P07`, or nothing with `IF NOT EXISTS` |
| Column named twice, or two primary keys | `42601` |
| `CREATE TABLE ... AS query` | Supported, see [below](#create-table-as). `SELECT ... INTO` is `42601` |
| `(LIKE other [INCLUDING\|EXCLUDING ...])` | Supported (copies columns, defaults, constraints, indexes, comments per option) |
| `INHERITS (parent [, ...])` | Supported (parent queries include child rows unless `ONLY parent`) |
| `CREATE TABLE t ()` | Supported |
| Column types | [types-and-operators.md](types-and-operators.md). Unknown type: `42704` |

### CREATE TABLE AS {#create-table-as}

```sql Template: CREATE TABLE AS grammar
CREATE [ TEMP | TEMPORARY | UNLOGGED ] TABLE [ IF NOT EXISTS ] name [ (column_name [, ...]) ]
  [ ON COMMIT { PRESERVE ROWS | DELETE ROWS | DROP } ]
  AS query [ WITH [ NO ] DATA ]
```

| Case | Result |
| --- | --- |
| Query | `SELECT`, `VALUES`, `WITH` or `TABLE name`. `AS EXECUTE name` is `42601` |
| Copied | Column names, types and rows. No constraint, default, index or comment |
| Integer literal in the query | The column becomes `bigint`, not `integer`: write `1::int` |
| Two columns with the same name, or more names than columns | `42601` |
| `WITH (fillfactor = ...)` before `AS` | `0A000` |
| `ON COMMIT` on a table that is not temporary | `42P16` |
| Command tag | `SELECT n`. With `WITH NO DATA` it is `SELECT 0`; PostgreSQL sends `CREATE TABLE AS` |

### Column constraints {#column-constraints}

| Constraint | Notes |
| --- | --- |
| `[CONSTRAINT name] NOT NULL [NO INHERIT]`, `NULL` | Violation `23502`. Listed in `pg_constraint` with `contype` `n`, as in PostgreSQL 18 |
| `DEFAULT expr` | Constants, functions such as `now()` or `gen_random_uuid()`, `nextval('seq')`. A column reference or subquery fails with `0A000`; a wrong type with `42804` |
| `PRIMARY KEY` | Violation `23505` |
| `UNIQUE [NULLS [NOT] DISTINCT]` | Violation `23505` |
| `CHECK (expr) [NO INHERIT]` | Violation `23514`. `NOT ENFORCED` is `0A000` |
| `REFERENCES table [(col)] ...` | See [foreign keys](#foreign-keys) |
| `GENERATED ALWAYS AS (expr) [STORED \| VIRTUAL]` | See below |
| `GENERATED {ALWAYS \| BY DEFAULT} AS IDENTITY [(options)]` | Creates sequence `<table>_<column>_seq` |
| `serial`, `bigserial`, `smallserial` (types) | Same sequence naming, plus `NOT NULL` |
| `CONSTRAINT name` prefix | Names the constraint that follows |
| `DEFERRABLE`, `INITIALLY DEFERRED` | Works for unique, primary key, foreign key and exclusion constraints |

Generated columns: without a word they are `VIRTUAL`, as in PostgreSQL 18, and are worked out when they are read. A non-immutable expression or a reference to another generated column with `42P17`; a column with both `DEFAULT` and `GENERATED` with `42601`; writing anything but `DEFAULT` to one with `428C9`.

Identity columns: with `GENERATED ALWAYS`, an explicit value fails with `428C9` unless the `INSERT` says `OVERRIDING SYSTEM VALUE`. With `BY DEFAULT` an explicit value is stored. `OVERRIDING USER VALUE` [stores the next value of the sequence instead](sql-syntax-and-dml.md#insert).

Every `serial` and identity column has a sequence of its own. Only its default moves the sequence: a value given by `INSERT` or `COPY` does not. A plain `int PRIMARY KEY` has no default, so leaving it out fails with `23502`.

### Table constraints and automatic names {#table-constraints}

| Constraint | Automatic name |
| --- | --- |
| `PRIMARY KEY (cols [, range WITHOUT OVERLAPS])` | `<table>_pkey` |
| `UNIQUE [NULLS [NOT] DISTINCT] (cols [, range WITHOUT OVERLAPS])` | `<table>_<cols>_key` |
| `FOREIGN KEY (cols [, PERIOD range]) REFERENCES ...` | `<table>_<cols>_fkey` |
| `NOT NULL col` | `<table>_<col>_not_null` |
| `CHECK (expr)` | `<table>_check`, or `<table>_<col>_check` on a column |
| `EXCLUDE ...` | `<table>_<cols>_excl` |
| Unnamed index | `<table>_<cols>_idx`; an expression key is called `expr` |

```sql
CREATE TABLE org (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS invoice (
  id     uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  org_id bigint NOT NULL REFERENCES org (id) ON DELETE CASCADE,
  net    numeric(12,2) NOT NULL CHECK (net >= 0),
  tax    numeric(12,2) NOT NULL DEFAULT 0,
  total  numeric GENERATED ALWAYS AS (net + tax) STORED,
  at     timestamptz NOT NULL DEFAULT now()
);
INSERT INTO org (name) VALUES ('Acme') RETURNING id;  -- => 1
CREATE TABLE price (net int, gross int GENERATED ALWAYS AS (net * 2));
INSERT INTO price VALUES (4) RETURNING gross;         -- => 8
INSERT INTO invoice (org_id, net, tax) VALUES (1, 10, 2.5) RETURNING total;  -- => 12.50
INSERT INTO invoice (org_id, net) VALUES (9, 1);   -- ERROR 23503
INSERT INTO invoice (org_id, net) VALUES (1, -1);  -- ERROR 23514
CREATE TABLE copy_of AS SELECT id, name FROM org;  -- Columns and rows, no constraints
SELECT * FROM copy_of;                             -- => 1|Acme
CREATE TEMP TABLE copy_empty (n) AS SELECT id FROM org WITH NO DATA;
SELECT count(*) FROM copy_empty;                   -- => 0
CREATE SCHEMA app;
CREATE TABLE app.t (a int);
```

## Foreign keys {#foreign-keys}

| Feature | Status |
| --- | --- |
| `ON DELETE`, `ON UPDATE`: `NO ACTION`, `RESTRICT`, `CASCADE`, `SET NULL`, `SET DEFAULT` | Supported |
| `ON DELETE SET NULL (cols)`, `SET DEFAULT (cols)` | Supported; a column list on `ON UPDATE` is `0A000` |
| `DEFERRABLE [INITIALLY DEFERRED]`, `NOT VALID` | Supported |
| `MATCH SIMPLE`, `MATCH FULL` | Supported. `MATCH PARTIAL`: `0A000`, as in PostgreSQL |
| Referenced columns not unique | `42830` |
| Referenced table missing / has no primary key | `42P01` / `42704` |
| Column types differ | `42804`; mixing `int` and `bigint` is allowed |
| Referenced table is partitioned | Supported |
| Violation | `23503` |

## Keys over time {#temporal}

`PRIMARY KEY (id, during WITHOUT OVERLAPS)` allows the same `id` several times as long as the ranges do not overlap. `FOREIGN KEY (id, PERIOD during) REFERENCES t` asks for rows that cover the whole range. Scalar key columns need `CREATE EXTENSION btree_gist`, as in PostgreSQL 18.

```sql
CREATE EXTENSION btree_gist;
CREATE TABLE rate (id int, during daterange, PRIMARY KEY (id, during WITHOUT OVERLAPS));
INSERT INTO rate VALUES (1, '[2026-01-01,2026-02-01)'), (1, '[2026-02-01,2026-03-01)');
INSERT INTO rate VALUES (1, '[2026-01-15,2026-01-20)');  -- ERROR 23P01
CREATE TABLE stay (id int, during daterange, FOREIGN KEY (id, PERIOD during) REFERENCES rate);
INSERT INTO stay VALUES (1, '[2026-01-20,2026-02-10)');
INSERT INTO stay VALUES (1, '[2026-02-20,2026-03-10)');  -- ERROR 23503
```

## Exclusion constraints {#exclusion}

`EXCLUDE [USING method] (expr WITH operator, ...) [INCLUDE (...)] [WHERE (predicate)] [DEFERRABLE ...]`

| Item | Rule |
| --- | --- |
| Method | `gist`, `btree`, `hash`, `spgist` or none; the choice changes nothing. No `btree_gist` extension is needed |
| Operators | `=`, `<>`, `&&`, `-\|-` |
| `NOT VALID`, or on a partitioned table | `0A000` |
| Violation | `23P01` |

```sql
CREATE TABLE booking (room int, during tstzrange,
  EXCLUDE USING gist (room WITH =, during WITH &&));
INSERT INTO booking VALUES (1, '[2026-01-01 10:00Z,2026-01-01 11:00Z)');
INSERT INTO booking VALUES (1, '[2026-01-01 11:00Z,2026-01-01 12:00Z)');
INSERT INTO booking VALUES (1, '[2026-01-01 10:30Z,2026-01-01 10:45Z)');  -- ERROR 23P01
```

## Sequences {#sequences}

| Option | Rule |
| --- | --- |
| `AS { smallint \| integer \| bigint }` | Supported; enforces type bounds (`int2`, `int4`, `int8`) |
| `START [WITH] n` | Any value within `[MINVALUE, MAXVALUE]`, otherwise `22023` |
| `INCREMENT [BY] n` | Non-zero positive or negative integer (`0` gives `22023`) |
| `MINVALUE n`, `NO MINVALUE`, `MAXVALUE n`, `NO MAXVALUE` | Enforced; exceeding bounds without `CYCLE` fails with `2200H` |
| `CYCLE`, `NO CYCLE` | Wraps to `MINVALUE` (ascending) or `MAXVALUE` (descending) when enabled |
| `CACHE n` | Accepted; the sequence still gives one value at a time |
| `OWNED BY { t.c \| NONE }` | Supported in both `CREATE SEQUENCE` and `ALTER SEQUENCE`; dropping the column or table drops the sequence too |
| `ALTER SEQUENCE` | Supports `RESTART [WITH n]`, `INCREMENT`, `MINVALUE`, `MAXVALUE`, `START`, `[NO] CYCLE`, `OWNER TO`, `OWNED BY`, `RENAME TO`, `SET SCHEMA` |
| `DROP SEQUENCE s` while a column default uses it, or for the sequence of a `serial` or identity column | `2BP01` |

The sequence of a `serial` or identity column is called `<table>_<column>_seq`. It is a sequence like any other that belongs to its column (`OWNED BY`): `DROP SEQUENCE` is refused with `2BP01` and `SET SCHEMA` with `0A000`.

Read the state of a sequence with `SELECT last_value, log_cnt, is_called FROM name`.

Use `nextval('name')` and `setval('name', n [, is_called])`. `currval('name')` and `lastval()` give what `nextval` gave this session last. Sequence changes are not undone by `ROLLBACK`.

```sql
CREATE TABLE ticket (id serial PRIMARY KEY, no bigint);
CREATE SEQUENCE ticket_no START 100;
ALTER TABLE ticket ALTER no SET DEFAULT nextval('ticket_no');
ALTER SEQUENCE ticket_no OWNED BY ticket.no;
INSERT INTO ticket DEFAULT VALUES RETURNING id, no;  -- => 1|100
SELECT last_value, is_called FROM ticket_no;         -- => 100|t
DROP SEQUENCE ticket_no;                             -- ERROR 2BP01
DROP TABLE ticket;
SELECT last_value FROM ticket_no;                    -- ERROR 42P01
```

## Indexes {#indexes}

```sql Template: CREATE INDEX grammar
CREATE [ UNIQUE ] INDEX [ CONCURRENTLY ] [ [ IF NOT EXISTS ] name ] ON [ ONLY ] table
  [ USING { btree | hash | brin | gin | gist | spgist | hnsw | ivfflat } ]
  ( { column | ( expression ) } [ COLLATE coll ] [ opclass ] [ ASC | DESC ] [ NULLS { FIRST | LAST } ] [, ...] )
  [ INCLUDE ( col [, ...] ) ] [ NULLS [ NOT ] DISTINCT ] [ WITH ( option = value [, ...] ) ] [ WHERE predicate ]
```

| Method | Keys | Operator classes | Used for |
| --- | --- | --- | --- |
| `btree` (default) | Many columns or immutable expressions; supports `INCLUDE (...)` covering columns | `text_pattern_ops`, `varchar_pattern_ops`, `bpchar_pattern_ops` (prefix `LIKE 'abc%'` scans) | `=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN`, ordering, uniqueness, index-only covering scans |
| `hash` | One or more columns/expressions | Default | Fast equality `=` lookups |
| `brin` | Ordered/numeric/temporal columns | Default | Block-range min/max pruning over large tables |
| `gin` | Exactly one column or expression, also with `WHERE` | `jsonb_ops` (default for `jsonb`), `jsonb_path_ops`, `tsvector_ops`, `array_ops`, `gin_trgm_ops` (default for `text`) | `@>`, `<@` of arrays, `?`, `?\|`, `?&`, `@@`, `&&`, `LIKE`, `ILIKE`, `%` |
| `gist` | Ranges, multiranges, 2D geometry, `inet`, `text` (`gist_trgm_ops`), `btree_gist` | `range_ops`, `multirange_ops`, `point_ops`, `box_ops`, `poly_ops`, `circle_ops`, `inet_ops`, `gist_trgm_ops` | `&&`, `@>`, `<@`, `<<`, `>>`, exclusion constraints, KNN |
| `spgist` | `point`, `box`, `text`, ranges, `inet` | Default | Space-partitioned lookups and prefix/range containment |
| `hnsw` | Exactly one `vector(n)` column | `vector_cosine_ops`, `vector_l2_ops`, `vector_ip_ops`; naming one is mandatory | `ORDER BY v <=> $1 LIMIT k`, the same with `<->` and `<#>` |
| `ivfflat` | Exactly one `vector(n)` column | `vector_l2_ops`, `vector_cosine_ops`, `vector_ip_ops` | Approximate nearest-neighbor search (`WITH (lists = n)`) |

| Case | SQLSTATE |
| --- | --- |
| Unknown method | `42704` |
| `UNIQUE` with a method other than `btree` | `0A000` |
| Unique index over duplicate rows | `23505` |
| Non-immutable expression or predicate | `42P17` |
| GIN: several keys or unknown operator class | `0A000` |
| GIN: operator class does not fit the column type | `42804` |
| HNSW: no operator class | `0A000` |
| HNSW: `m` or `ef_construction` out of range | `22023` |
| `CONCURRENTLY` in a transaction block | `25001` |
| Dropping the index of a primary key | `2BP01`; use `ALTER TABLE ... DROP CONSTRAINT` |

```sql
CREATE TABLE item (id int PRIMARY KEY, sku text, tags text[], doc jsonb, name text, emb vector(3));
CREATE UNIQUE INDEX item_sku ON item (lower(sku)) INCLUDE (name) WHERE sku IS NOT NULL;
CREATE INDEX ON item (name text_pattern_ops);
CREATE INDEX item_hash ON item USING hash (sku);
CREATE INDEX item_brin ON item USING brin (id);
CREATE INDEX item_doc ON item USING gin (doc jsonb_path_ops);
CREATE INDEX item_tags ON item USING gin (tags);
CREATE INDEX item_trgm ON item USING gin (name gin_trgm_ops);
CREATE INDEX item_emb ON item USING hnsw (emb vector_cosine_ops) WITH (m = 8, ef_construction = 32);
CREATE INDEX item_ord ON item (name DESC NULLS LAST, id);
CREATE INDEX ON item USING hnsw (emb);        -- ERROR 0A000
CREATE INDEX ON item ((now()::text));         -- ERROR 42P17
```

Which conditions the planner can answer from an index (checked with `EXPLAIN`):

| Condition | Index used |
| --- | --- |
| `col = ANY (list)`, `col IN (list)`, ranges, `ORDER BY col [DESC]`, `ORDER BY` of an indexed expression | `btree`, also as an index-only scan |
| `doc @> '{...}'` | `gin` with `jsonb_ops` or `jsonb_path_ops` |
| `doc ? 'key'` | `gin` with `jsonb_ops` only; `jsonb_path_ops` gives a sequential scan |
| `tags @> ARRAY[...]`, `tags && ARRAY[...]` | `gin` with `array_ops` |
| `'x' = ANY (tags)` | None. Write `tags @> ARRAY['x']` |
| `tsv @@ query` | `gin` with `tsvector_ops` |
| `name LIKE '%abc%'`, `ILIKE`, `name % 'abc'` | `gin` with `gin_trgm_ops` |
| `name ~ 'abc'` | None |
| `ORDER BY v <-> q LIMIT k` | `hnsw` with the operator class of the same distance; a small table may still be scanned. `gist` and `spgist` for geometry, with `NULL`s last |

### HNSW parameters {#hnsw}

| Parameter | How to set it |
| --- | --- |
| `m` | `WITH (m = n)`, 2 to 100, default 16; twice as many links on level 0 |
| `ef_construction` | `WITH (ef_construction = n)`, 4 to 1000, default 64, at least `2 * m` |
| `ef_search` | `SET hnsw.ef_search = n`, 1 to 1000 |
| Highest level | 12, fixed |
| Level seed | Deterministic: the same inserts give the same graph |

For exact results with an indexed operator, `SET enable_indexscan = off`.

## Views {#views}

`CREATE [OR REPLACE] VIEW name [(cols)] AS query`

| Case | Result |
| --- | --- |
| `INSERT`, `UPDATE`, `DELETE` on a view | Supported via `INSTEAD OF` triggers or `CREATE RULE ... DO INSTEAD`; otherwise `55000`, also for a simple view that PostgreSQL would update |
| `WITH CHECK OPTION`, `WITH (security_invoker = ...)` | `42601` |
| `RECURSIVE VIEW`, `FOR UPDATE` inside | `0A000` |
| Drop an object the view needs | `2BP01` without `CASCADE` |
| More than 16 nested views | `54000` |

A view reads its tables with the rights of the view owner, and row-level security applies to that owner, not to the caller. See [security-auth-and-rls.md](security-auth-and-rls.md#rls).

## Materialized views {#materialized-views}

| Statement | Rule |
| --- | --- |
| `CREATE MATERIALIZED VIEW [IF NOT EXISTS] name AS query [WITH [NO] DATA]` | `OR REPLACE` is `42601` |
| `SELECT` from one created `WITH NO DATA` | `55000` until the first refresh |
| `REFRESH MATERIALIZED VIEW name [WITH [NO] DATA]` | Supported |
| `REFRESH MATERIALIZED VIEW CONCURRENTLY name` | Needs a unique index (`55000`); not on an unpopulated view and not with `WITH NO DATA` (`0A000`) |
| Indexes on a materialized view | Supported |

```sql
CREATE VIEW org_total (org, total) AS SELECT org_id, sum(total) FROM invoice GROUP BY org_id;
SELECT * FROM org_total;  -- => 1|12.50
CREATE MATERIALIZED VIEW org_total_m AS SELECT * FROM org_total;
REFRESH MATERIALIZED VIEW CONCURRENTLY org_total_m;  -- ERROR 55000
CREATE UNIQUE INDEX ON org_total_m (org);
REFRESH MATERIALIZED VIEW CONCURRENTLY org_total_m;
DROP VIEW org_total;                                 -- ERROR 2BP01
```

## User-defined types, enums and domains {#enums}

| Statement | Rule |
| --- | --- |
| `CREATE TYPE name AS ENUM ('a', 'b')` | Type exists: `42710`. Label twice: `23505`. Enum values compare in label order |
| `ALTER TYPE name ADD VALUE [IF NOT EXISTS] 'c' [BEFORE \| AFTER 'x']` | Supported (appends, or inserts before/after an existing label) |
| `CREATE TYPE name AS (field type, ...)` | Composite type; construct via `ROW(...)` or `'(...)'::name`, access `(col).field` |
| `CREATE TYPE name AS RANGE (SUBTYPE = type [, ...])` | Custom range type (and associated multirange) |
| `CREATE DOMAIN name AS type [DEFAULT expr] [NOT NULL] [CHECK (VALUE ...)]` | Enforced on casts, table columns, inserts, updates, and `ALTER DOMAIN` |
| `ALTER TYPE name RENAME TO new`, `RENAME VALUE 'a' TO 'b'`, `ADD ATTRIBUTE` | Supported |
| `DROP TYPE / DROP DOMAIN [IF EXISTS] name [CASCADE]` | In use: `2BP01`. **`CASCADE` drops the columns that use it** |
| Value outside the enum list | `22P02` |

## Extensions {#extensions}

`CREATE EXTENSION [IF NOT EXISTS] name` (for any uninstalled extension) and `DROP EXTENSION` require a superuser (`42501`) for **all** extensions (including `pgcrypto`, `file_fdw`, `memory_fdw`, `citext`, `hstore`, `ltree`, `unaccent`, `pg_trgm`, `btree_gist`, `uuid-ossp`, and `vector`). Matching PostgreSQL 18.7, already-installed extensions (skipped with `IF NOT EXISTS`, otherwise `42710`) and unknown extensions (`0A000`, `extension "..." is not available`) are checked before the superuser check. No notice is sent when `IF NOT EXISTS` skips an extension; PostgreSQL sends one. Bloodgres ships 11 built-in and contrib extensions:

| Name | Reported version | Provides |
| --- | --- | --- |
| `vector` | 1.0 | `vector(n)`, `<->`, `<=>`, `<#>`, HNSW, IVFFlat |
| `pg_trgm` | 1.6 | `similarity`, `%`, `gin_trgm_ops`, `gist_trgm_ops` |
| `unaccent` | 1.1 | `unaccent` |
| `btree_gist` | 1.7 | Scalar `=`/`<>` operators in `EXCLUDE USING gist` |
| `uuid-ossp` | 1.1 | `uuid_nil`, `uuid_ns_*`, `uuid_generate_v1`, `v1mc`, `v3`, `v4`, `v5` |
| `citext` | 1.6 | Case-insensitive `citext` type (`=`, `<`, `LIKE`, `~`, unique/hash/B-tree) |
| `pgcrypto` | 1.3 | `digest`, `hmac`, `gen_random_bytes`, `gen_salt`, `crypt` (`bf`, `md5`, `sha256crypt`, `sha512crypt`), PGP with passwords and with keys |
| `hstore` | 1.8 | `hstore` key-value type, `->`, `?`, `@>`, `\|\|`, `-`, `hstore()`, `akeys`, `avals`, `skeys`, `svals`, `each`, `hstore_to_jsonb` |
| `ltree` | 1.2 | `ltree` & `lquery` hierarchical label paths, `<@`, `@>`, `~`, `nlevel`, `subpath`, `subltree`, `lca`, `text2ltree` |
| `file_fdw` | 1.0 | Foreign data wrapper for sandboxed CSV/text files |
| `memory_fdw` | 1.0 | In-memory MVCC foreign data wrapper |
| Any other name (e.g. `postgis`) | — | **Rejected `0A000`** |

`DROP EXTENSION` fails with `2BP01` while columns or servers still depend on the extension.

## Partitioning {#partitioning}

| Strategy | Keys | Bounds |
| --- | --- | --- |
| `RANGE` | 1 to 32 columns or expressions | `FROM (...) TO (...)`, with `MINVALUE` and `MAXVALUE`; the upper bound is exclusive |
| `LIST` | 1 | `IN (v, ..., NULL)`, up to 65,536 values |
| `HASH` | 1 to 32 | `WITH (MODULUS m, REMAINDER r)` |

| Rule | Detail |
| --- | --- |
| `DEFAULT` partition | For `RANGE` and `LIST`; for `HASH` it is `42P17` |
| Sub-partitions | Up to 16 levels (`54000`) |
| No partition accepts a row | `23514` |
| Overlapping bounds, unknown strategy | `42P17` |
| New partition whose rows already sit in the default partition | `23514` |
| `UPDATE` that changes the key | Moves the row to the right partition |
| `PRIMARY KEY` and `UNIQUE` | Must include every partition column of every level (`0A000`); not possible with an expression key (`0A000`) |
| `CREATE INDEX` on the parent | Creates it on all partitions, present and future |
| `CREATE INDEX i ON ONLY parent`, then `ALTER INDEX i ATTACH PARTITION child_index` | Supported, as `pg_dump` writes it. Unknown index: `42704`. **The columns are not compared**: attach only an index with the same definition |
| `ATTACH PARTITION` | Column count `42P16`, column type `42804`, row outside the bounds `23514` |
| `DETACH PARTITION [CONCURRENTLY \| FINALIZE]` | Supported; not a partition: `42P17` |
| Inside `PARTITION OF (...)` | `NOT NULL`, `DEFAULT`, `CHECK`; other constraints `0A000` |
| Pruning | Yes, visible in `EXPLAIN` |

Rejected on a partitioned table or a partition with `0A000`: `ADD`, `DROP`, `RENAME` and retype of columns, `SET NOT NULL`, `DROP CONSTRAINT`, `EXCLUDE`. `FOR EACH ROW` triggers on partitioned tables **are supported** (automatically inherited by existing and newly attached partitions). Foreign keys can reference partitioned tables and start from them. `tableoid::regclass` shows the partition of a row. `SELECT ... FROM ONLY parent` reads no partition.

```sql
CREATE TABLE ev (id bigint, day date, kind text, PRIMARY KEY (id, day)) PARTITION BY RANGE (day);
CREATE TABLE ev_jan PARTITION OF ev FOR VALUES FROM ('2026-01-01') TO ('2026-02-01');
CREATE TABLE ev_rest PARTITION OF ev DEFAULT;
INSERT INTO ev VALUES (1, '2026-01-31', 'a'), (2, '2026-07-01', 'b');
SELECT count(*) FROM ev_jan;                 -- => 1
SELECT tableoid::regclass, id FROM ev ORDER BY id;  -- => ev_jan|1 / ev_rest|2
SELECT pg_get_expr(relpartbound, oid) FROM pg_class WHERE relname = 'ev_jan';  -- => FOR VALUES FROM ('2026-01-01') TO ('2026-02-01')
UPDATE ev SET day = '2026-01-02' WHERE id = 2;
SELECT count(*) FROM ev_jan;                 -- => 2
CREATE TABLE ev_x PARTITION OF ev FOR VALUES FROM ('2026-01-15') TO ('2026-03-01');  -- ERROR 42P17
CREATE UNIQUE INDEX ON ev (id);              -- ERROR 0A000
ALTER TABLE ev ADD COLUMN extra int;         -- ERROR 0A000
CREATE TABLE h (id int) PARTITION BY HASH (id);
CREATE TABLE h0 PARTITION OF h FOR VALUES WITH (MODULUS 1, REMAINDER 0);
```

**DO NOT** plan to evolve a partitioned table with `ALTER TABLE`. Create a new parent, copy the rows, then rename.

## ALTER TABLE {#alter-table}

Several actions can be separated by commas.

| Action | Status |
| --- | --- |
| `ADD [COLUMN] [IF NOT EXISTS] col type [constraints]` | Supported; `NOT NULL` without a default on a table with rows: `23502` |
| `DROP [COLUMN] [IF EXISTS] col [CASCADE]` | Supported; a view uses it: `2BP01`, and with `CASCADE` `0A000`. Drop the view first |
| `ALTER [COLUMN] col [SET DATA] TYPE type [USING expr]` | Supported (with or without `USING expr`); a column read by a generated column is `0A000` |
| `ALTER col SET DEFAULT expr`, `DROP DEFAULT`, `SET NOT NULL`, `DROP NOT NULL` | Supported |
| `ADD [CONSTRAINT name] { PRIMARY KEY \| UNIQUE \| CHECK \| NOT NULL col \| FOREIGN KEY \| EXCLUDE }` | Supported; `NOT VALID` for `CHECK`, `NOT NULL` and `FOREIGN KEY`. Existing rows violate it: `23514`, `23505`, `23502`, `23503` |
| `VALIDATE CONSTRAINT name` | Supported |
| `DROP CONSTRAINT [IF EXISTS] name`, `ALTER CONSTRAINT name [NOT] DEFERRABLE` | Supported |
| `RENAME TO`, `RENAME [COLUMN] a TO b`, `RENAME CONSTRAINT a TO b` | Supported |
| `OWNER TO role` | Supported |
| `ENABLE`, `DISABLE`, `FORCE`, `NO FORCE ROW LEVEL SECURITY` | Supported |
| `ENABLE`, `DISABLE`, `ENABLE ALWAYS TRIGGER { name \| ALL \| USER }` | Supported; `ENABLE REPLICA` is `0A000` |
| `ATTACH PARTITION`, `DETACH PARTITION` | Supported |
| `SET SCHEMA`, `INHERIT parent`, `NO INHERIT parent` | Supported |
| `ALTER col ADD GENERATED { ALWAYS \| BY DEFAULT } AS IDENTITY`, `SET GENERATED`, `RESTART`, `DROP IDENTITY [IF EXISTS]` | Supported; the column must be `NOT NULL` (`55000`) |
| `ALTER col SET EXPRESSION AS (expr)`, `DROP EXPRESSION` | Supported; `DROP` only for `STORED` columns (`0A000`) |
| `CLUSTER ON index`, `SET WITHOUT CLUSTER` | Supported |
| `SET (option)`, `SET LOGGED`, `SET UNLOGGED`, `REPLICA IDENTITY`, `ALTER col SET STATISTICS`, `SET STORAGE`, `SET COMPRESSION` | `0A000` |
| `ADD UNIQUE USING INDEX` | `42601` |

A constraint added `NOT VALID` holds for new rows at once. `VALIDATE CONSTRAINT` checks the old ones later.

```sql
CREATE TABLE a (id int PRIMARY KEY, n int);
INSERT INTO a VALUES (1, 5);
ALTER TABLE a ADD COLUMN IF NOT EXISTS note text DEFAULT 'x', ALTER n TYPE bigint;
SELECT * FROM a;                                      -- => 1|5|x
ALTER TABLE a ADD COLUMN req int NOT NULL;            -- ERROR 23502
ALTER TABLE a ADD CONSTRAINT small CHECK (n < 3);     -- ERROR 23514
ALTER TABLE a ALTER n TYPE text USING n::text;        -- Rewrites existing rows using the USING expression
UPDATE a SET n = '2';
ALTER TABLE a ALTER n TYPE int USING n::int, ADD CONSTRAINT few CHECK (n < 2) NOT VALID;
ALTER TABLE a VALIDATE CONSTRAINT few;                -- ERROR 23514
ALTER TABLE a ALTER id ADD GENERATED BY DEFAULT AS IDENTITY;
```

## DROP and TRUNCATE {#drop-truncate}

| Statement | Rule |
| --- | --- |
| `DROP kind [IF EXISTS] name [, ...] [CASCADE \| RESTRICT]` | Missing table, view or index: `42P01` or `42704`. Something depends on it: `2BP01` |
| `DROP INDEX [CONCURRENTLY]` | `CONCURRENTLY` not in a transaction block (`25001`) |
| `DROP ROUTINE` | Same as `DROP FUNCTION` |
| `DROP SCHEMA [IF EXISTS] name [CASCADE \| RESTRICT]` | Supported |
| `DROP OWNED` | `0A000` |
| `TRUNCATE [TABLE] t [, ...] [RESTART IDENTITY \| CONTINUE IDENTITY] [CASCADE]` | Another table references it: `0A000` without `CASCADE`. Can be rolled back. Tag `TRUNCATE TABLE` |
| `COMMENT ON object IS 'text'` | See [comments](#comments) |

## Comments {#comments}

`COMMENT ON kind name IS { 'text' | NULL }` stores the text. It is part of the transaction, and it survives a restart, a crash, a branch, an image and `pg_dump`. A standby receives it.

| Kind | Read it with |
| --- | --- |
| `TABLE`, `VIEW`, `MATERIALIZED VIEW`, `INDEX`, `SEQUENCE` | `obj_description('name'::regclass)` |
| `COLUMN table.column` | `col_description('table'::regclass, attnum)` |
| `FUNCTION f(types)`, `PROCEDURE`, `ROUTINE` | `obj_description(oid, 'pg_proc')` |
| `CONSTRAINT name ON table`, `TRIGGER name ON table` | `obj_description(oid, 'pg_constraint')`, `obj_description(oid, 'pg_trigger')` |
| `TYPE`, `DOMAIN`, `EXTENSION`, `SCHEMA` | `obj_description(oid, 'pg_type')` (also for a domain), `… 'pg_extension'`, `… 'pg_namespace'` |
| `DATABASE` | `shobj_description(oid, 'pg_database')` |
| `ROLE`, `POLICY`, `LANGUAGE`, `AGGREGATE`, `COLLATION`, `RULE`, `SERVER` | Not supported (`0A000`) |

| Case | Result |
| --- | --- |
| `IS NULL` | Removes the comment. `IS ''` stores an empty text; PostgreSQL removes the comment |
| Object is dropped or renamed | The comment goes with it |
| Not the owner | `42501` |
| Unknown table, view or sequence; column | `42P01`; `42703` |
| Unknown index, type, constraint or extension | `42704` |
| Unknown schema; database | `3F000`; `3D000` |
| Unknown **function** | **No error**, nothing is stored. Check the argument types |
| Kind does not fit, such as `COMMENT ON VIEW` for a table | Accepted, stored for the table |

```sql
CREATE TABLE car (id int PRIMARY KEY, plate text);
COMMENT ON TABLE car IS 'Company cars';
COMMENT ON COLUMN car.plate IS 'With hyphen';
SELECT obj_description('car'::regclass), col_description('car'::regclass, 2);  -- => Company cars|With hyphen
BEGIN;
COMMENT ON TABLE car IS NULL;
ROLLBACK;
SELECT obj_description('car'::regclass, 'pg_class');  -- => Company cars
COMMENT ON COLUMN car.color IS 'x';                   -- ERROR 42703
COMMENT ON ROLE postgres IS 'x';                      -- ERROR 0A000
```

## Migration tool checklist {#migration-checklist}

| Your migration contains | Do this |
| --- | --- |
| `CREATE TEMP TABLE`, `CREATE TABLE AS` | Nothing: both work. `CREATE TABLE ... AS EXECUTE`, `SELECT ... INTO` and `WITH (...)` before `AS` do not |
| `char(n)` columns | Nothing: `char(n)` is padded and compared as in PostgreSQL. Data from 0.6.2 and older: see [types](types-and-operators.md#typmod) |
| `GENERATED ... AS IDENTITY` added with `ALTER COLUMN`, as `pg_dump` of PostgreSQL writes it | Nothing: it works |
| `int PRIMARY KEY` without a default, filled by the database | Write `serial` or `GENERATED ... AS IDENTITY`. Up to 0.6.2 Bloodgres made up a number |
| `CREATE PUBLICATION` | Not needed for `pgoutput` slots; see [replication-and-cdc.md](replication-and-cdc.md) |
| Unknown extension (e.g. `postgis`) | Rejected `0A000`; use one of the 11 built-in extensions |
