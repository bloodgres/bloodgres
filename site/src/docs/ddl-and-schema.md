---
title: DDL and schema
description: Every CREATE, ALTER, DROP, TRUNCATE and COMMENT form in Bloodgres, with constraint rules, index methods, partitioning, ignored options and exact SQLSTATEs.
canonical_url: https://bloodgres.github.io/bloodgres/docs/ddl-and-schema.md
order: 2
applies_to: Bloodgres engine 0.5.0 (Phases 0-13); all targets (native, WASM, C ABI)
scope: Databases, tables, columns, constraints, sequences, indexes (B-tree, GIN, HNSW), views, materialized views, enums, extensions, partitioning, ALTER, DROP, TRUNCATE, COMMENT
related: [sql-syntax-and-dml.md](sql-syntax-and-dml.md), [types-and-operators.md](types-and-operators.md), [plpgsql-and-triggers.md](plpgsql-and-triggers.md), [security-auth-and-rls.md](security-auth-and-rls.md), [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md)
sources: blood/pkg/bloodgres/src/pgdump_cat13.blood, blood/pkg/bloodgres/src/sql.blood, blood/pkg/bloodgres/src/ddl.blood, blood/pkg/bloodgres/src/constraints.blood, blood/pkg/bloodgres/src/fk.blood, blood/pkg/bloodgres/src/fk_ddl.blood, blood/pkg/bloodgres/src/secindex.blood, blood/pkg/bloodgres/src/partition11.blood, blood/pkg/bloodgres/src/merge_mview10.blood, blood/pkg/bloodgres/src/hnsw.blood, blood/pkg/bloodgres/src/gin9.blood, blood/pkg/bloodgres/src/range_net10.blood
---

# DDL and schema

DDL is transactional: `ROLLBACK` undoes any statement on this page except `CREATE DATABASE` and `DROP DATABASE`.

## Object index {#object-index}

| Object | CREATE | ALTER | DROP |
| --- | --- | --- | --- |
| `DATABASE` | [Yes](#databases) | `OWNER TO` only | Yes |
| `SCHEMA` | Only `public` (a no-op), others `0A000` | `OWNER TO` only | `0A000` |
| `TABLE` | [Yes](#create-table) | [Yes](#alter-table) | Yes |
| `INDEX` | [Yes](#indexes) | `RENAME TO`, `ATTACH PARTITION` | Yes |
| `SEQUENCE` | [Yes](#sequences) | `RESTART`, `OWNER TO`, `OWNED BY` | Yes |
| `VIEW` | [Yes](#views) | `OWNER TO` only | Yes |
| `MATERIALIZED VIEW` | [Yes](#materialized-views) | `OWNER TO` only | Yes |
| `TYPE` | [`AS ENUM` only](#enums) | `ADD VALUE`, `RENAME TO`, `OWNER TO` | Yes |
| `EXTENSION` | [Yes](#extensions) | `0A000` | Yes |
| `FUNCTION`, `TRIGGER` | [plpgsql-and-triggers.md](plpgsql-and-triggers.md) | Partial | Yes |
| `ROLE`, `USER`, `POLICY` | [security-auth-and-rls.md](security-auth-and-rls.md) | Yes | Yes |
| `AGGREGATE`, `OPERATOR`, `CAST`, `RULE`, `STATISTICS`, `PROCEDURE`, `FOREIGN TABLE`, `SERVER`, `EVENT TRIGGER`, `PUBLICATION`, `SUBSCRIPTION`, `COLLATION`, `LANGUAGE`, `TABLESPACE`, `DOMAIN` | `0A000` | `0A000` | `0A000` |

**DO NOT** create schemas. `public` is the only user schema; any other schema name fails with `0A000` or `3F000`. Use a separate database, or a name prefix.

## Options that are accepted but do nothing {#ignored-options}

No error tells you about these. Check generated migrations for them.

| Text | Actual behaviour |
| --- | --- |
| `CREATE TEMP TABLE`, `TEMPORARY`, `UNLOGGED`, `GLOBAL`, `LOCAL` | Creates a normal, permanent, logged table that all sessions see |
| `ON COMMIT DROP`, `ON COMMIT DELETE ROWS` | Nothing happens at commit |
| `WITH (fillfactor = ...)`, `INHERITS (parent)`, `TABLESPACE x` after a table definition | Ignored; there is no inheritance |
| `COLLATE "x"` on a column or index key | Ignored; text always compares by bytes |
| Index key `ASC`, `DESC`, `NULLS FIRST/LAST`, `INCLUDE (...)`, `WITH (...)`, `TABLESPACE` | Ignored |
| `USING gist`, `USING spgist`, `USING ivfflat` | The index is registered but no such search structure exists; queries fall back to other plans |
| `WITH (m = ..., ef_construction = ...)` on an HNSW index | Ignored; see [HNSW](#hnsw) |
| `CHECK (...) NO INHERIT` | Behaves as a plain `CHECK` |
| `GENERATED ALWAYS AS IDENTITY` | Behaves as `BY DEFAULT`: explicit values are accepted |
| Sequence `CACHE`, `AS type`, `MAXVALUE n` | Ignored; sequences are `bigint` and go on past `n` |
| `CREATE SEQUENCE ... OWNED BY t.c` | Ignored. `ALTER SEQUENCE ... OWNED BY t.c` does work |
| `COMMENT ON FUNCTION f()` for a function that does not exist | No error, nothing is stored |
| Options after `CREATE DATABASE name` | Ignored |

## Databases {#databases}

| Statement | Rule |
| --- | --- |
| `CREATE DATABASE [IF NOT EXISTS] name` | Superuser or `CREATEDB` (`42501`). Not in a transaction block (`25001`). Exists: `42P04` |
| `DROP DATABASE [IF EXISTS] name` | Superuser. Not in a transaction block (`25001`). Missing: `3D000`. Current database, or one with a logical replication slot: `55006` |
| Connecting to a name that does not exist | **Creates the database.** On a standby it fails with `25006` instead |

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
| `CREATE TABLE ... AS query` (`0A000`), `SELECT ... INTO` (`42601`) | Not supported: create the table, then `INSERT INTO ... SELECT` |
| `(LIKE other)` | `0A000`: write the columns out |
| `CREATE TABLE t ()` | Supported |
| Column types | [types-and-operators.md](types-and-operators.md). Unknown type: `42704` |

### Column constraints {#column-constraints}

| Constraint | Notes |
| --- | --- |
| `NOT NULL`, `NULL` | Violation `23502` |
| `DEFAULT expr` | Constants, functions such as `now()` or `gen_random_uuid()`, `nextval('seq')`. A column reference or subquery fails with `0A000`; a wrong type with `42804` |
| `PRIMARY KEY` | Violation `23505` |
| `UNIQUE [NULLS [NOT] DISTINCT]` | Violation `23505` |
| `CHECK (expr)` | Violation `23514` |
| `REFERENCES table [(col)] ...` | See [foreign keys](#foreign-keys) |
| `GENERATED ALWAYS AS (expr) STORED` | See below |
| `GENERATED {ALWAYS \| BY DEFAULT} AS IDENTITY [(options)]` | Creates sequence `<table>_<column>_seq` |
| `serial`, `bigserial`, `smallserial` (types) | Same sequence naming, plus `NOT NULL` |
| `CONSTRAINT name` prefix | Names the constraint that follows |
| `DEFERRABLE`, `INITIALLY DEFERRED` | Works for unique, primary key, foreign key and exclusion constraints |

Generated columns: `VIRTUAL` fails with `42601`; a non-immutable expression or a reference to another generated column with `42P17`; a column with both `DEFAULT` and `GENERATED` with `42601`; writing to one with `42601`.

**WARNING:** two `serial` columns in one table share one counter. The first row of `CREATE TABLE t (a serial, b serial)` is `a = 1, b = 2`.

### Table constraints and automatic names {#table-constraints}

| Constraint | Automatic name |
| --- | --- |
| `PRIMARY KEY (cols)` | `<table>_pkey` |
| `UNIQUE [NULLS [NOT] DISTINCT] (cols)` | `<table>_<cols>_key` |
| `FOREIGN KEY (cols) REFERENCES ...` | `<table>_<cols>_fkey` |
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
INSERT INTO invoice (org_id, net, tax) VALUES (1, 10, 2.5) RETURNING total;  -- => 12.50
INSERT INTO invoice (org_id, net) VALUES (9, 1);   -- ERROR 23503
INSERT INTO invoice (org_id, net) VALUES (1, -1);  -- ERROR 23514
CREATE TABLE copy_of AS SELECT * FROM org;         -- ERROR 0A000
CREATE TABLE other.t (a int);                      -- ERROR 0A000
```

## Foreign keys {#foreign-keys}

| Feature | Status |
| --- | --- |
| `ON DELETE`, `ON UPDATE`: `NO ACTION`, `RESTRICT`, `CASCADE`, `SET NULL`, `SET DEFAULT` | Supported |
| `ON DELETE SET NULL (cols)`, `SET DEFAULT (cols)` | Supported; a column list on `ON UPDATE` is `0A000` |
| `DEFERRABLE [INITIALLY DEFERRED]`, `NOT VALID` | Supported |
| `MATCH SIMPLE` | Supported (default). `MATCH FULL`, `MATCH PARTIAL`: `0A000` |
| Referenced columns not unique | `42830` |
| Referenced table missing / has no primary key | `42P01` / `42704` |
| Column types differ | `42804`; mixing `int` and `bigint` is allowed |
| Referenced table is partitioned | `42809` |
| Violation | `23503` |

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
| `START [WITH] n` | `n >= 1`, otherwise `22023` |
| `INCREMENT [BY] 1`, `MINVALUE 1` | Only the value 1; others `0A000` |
| `CYCLE` | `0A000` |
| `NO MINVALUE`, `NO MAXVALUE`, `NO CYCLE` | Accepted, the default |
| `MAXVALUE n`, `AS type`, `CACHE n`, `OWNED BY` in `CREATE SEQUENCE` | **Accepted, no effect** |
| `ALTER SEQUENCE ... RESTART [WITH n]` | Supported; a change of `MAXVALUE`, `INCREMENT`, `START` or `CACHE` is `0A000` |
| `ALTER SEQUENCE [IF EXISTS] s OWNED BY t.c` | Dropping the column or the table drops the sequence too. Unknown table `42P01`, unknown column `42703`, other owner `55000` |
| `ALTER SEQUENCE s OWNED BY NONE` | Ends the ownership |
| `DROP SEQUENCE s` while a column default uses it | `2BP01` |

The sequence of a `serial` or identity column is called `<table>_<column>_seq`. `nextval`, `setval`, `ALTER SEQUENCE ... RESTART`, `GRANT` and `SELECT` accept that name. `DROP SEQUENCE`, `COMMENT ON SEQUENCE` and a default in another table do not (`42P01`).

Read the state of a sequence with `SELECT last_value, log_cnt, is_called FROM name`.

Use `nextval('name')` and `setval('name', n [, is_called])`. **`currval` and `lastval` do not exist** (`42883`): read a generated key with `RETURNING`. Sequence changes are not undone by `ROLLBACK`.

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
  [ USING { btree | gin | hnsw } ] ( { column | ( expression ) } [ opclass ] [, ...] )
  [ NULLS [ NOT ] DISTINCT ] [ WHERE predicate ]
```

| Method | Keys | Operator classes | Used for |
| --- | --- | --- | --- |
| `btree` (default) | Many columns or immutable expressions | Any name, ignored | `=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN`, ordering, uniqueness |
| `gin` | Exactly one | `jsonb_ops` (default for `jsonb`), `jsonb_path_ops`, `tsvector_ops`, `array_ops`, `gin_trgm_ops` (default for `text`) | `@>`, `?`, `?\|`, `?&`, `@@`, `&&`, `LIKE`, `ILIKE`, `%` |
| `hnsw` | Exactly one `vector(n)` column | `vector_cosine_ops`, `vector_l2_ops`; naming one is mandatory | `ORDER BY v <=> $1 LIMIT k`, `ORDER BY v <-> $1 LIMIT k` |
| `gist`, `spgist`, `ivfflat` | | | Accepted, no search structure |
| `hash`, `brin` | | | `0A000` |

| Case | SQLSTATE |
| --- | --- |
| Unknown method | `42704` |
| `UNIQUE` with a method other than `btree` | `0A000` |
| Unique index over duplicate rows | `23505` |
| Non-immutable expression or predicate | `42P17` |
| GIN: several keys or unknown operator class | `0A000` |
| GIN: operator class does not fit the column type | `42804` |
| HNSW: no operator class, or `vector_ip_ops` | `0A000` |
| `CONCURRENTLY` in a transaction block | `25001` |
| Dropping the index of a primary key | `2BP01`; use `ALTER TABLE ... DROP CONSTRAINT` |

```sql
CREATE TABLE item (id int PRIMARY KEY, sku text, tags text[], doc jsonb, name text, emb vector(3));
CREATE UNIQUE INDEX item_sku ON item (lower(sku)) WHERE sku IS NOT NULL;
CREATE INDEX ON item (name, id);
CREATE INDEX item_doc ON item USING gin (doc jsonb_path_ops);
CREATE INDEX item_tags ON item USING gin (tags);
CREATE INDEX item_trgm ON item USING gin (name gin_trgm_ops);
CREATE INDEX item_emb ON item USING hnsw (emb vector_cosine_ops);
CREATE INDEX ON item USING hnsw (emb);        -- ERROR 0A000
CREATE INDEX ON item USING brin (id);         -- ERROR 0A000
CREATE INDEX ON item ((now()::text));         -- ERROR 42P17
```

Which conditions the planner can answer from an index (checked with `EXPLAIN`):

| Condition | Index used |
| --- | --- |
| `col = ANY (list)`, `col IN (list)`, ranges, `ORDER BY col [DESC]` | `btree`, also as an index-only scan |
| `doc @> '{...}'` | `gin` with `jsonb_ops` or `jsonb_path_ops` |
| `doc ? 'key'` | `gin` with `jsonb_ops` only; `jsonb_path_ops` gives a sequential scan |
| `tags @> ARRAY[...]`, `tags && ARRAY[...]` | `gin` with `array_ops` |
| `'x' = ANY (tags)` | None. Write `tags @> ARRAY['x']` |
| `tsv @@ query` | `gin` with `tsvector_ops` |
| `name LIKE '%abc%'`, `ILIKE`, `name % 'abc'` | `gin` with `gin_trgm_ops` |
| `name ~ 'abc'` | None |
| `ORDER BY v <-> q LIMIT k` | `hnsw` with the operator class of the same distance; a small table may still be scanned |

### HNSW parameters {#hnsw}

The graph parameters are constants. `WITH (...)` and `SET hnsw.ef_search` are accepted and change nothing.

| Parameter | Fixed value |
| --- | --- |
| `m` | 16 (32 links on level 0) |
| `ef_construction` | 64 |
| `ef_search` | 64 |
| Highest level | 12 |
| Level seed | Deterministic: the same inserts give the same graph |

Inner product (`<#>`) has no index; it runs as an exact scan. For exact results with an indexed operator, `SET enable_indexscan = off`.

## Views {#views}

`CREATE [OR REPLACE] VIEW name [(cols)] AS query`

| Case | Result |
| --- | --- |
| `INSERT`, `UPDATE`, `DELETE` on a view | `42809`; views are read-only |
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

## Enum types {#enums}

| Statement | Rule |
| --- | --- |
| `CREATE TYPE name AS ENUM ('a', 'b')` | Type exists: `42710`. Label twice: `23505` |
| `ALTER TYPE name ADD VALUE [IF NOT EXISTS] 'c'` | Appends only; `BEFORE` and `AFTER` are `0A000` |
| `ALTER TYPE name RENAME TO new` | Supported; `RENAME VALUE` is `42601` |
| `DROP TYPE [IF EXISTS] name [CASCADE]` | In use: `2BP01`. **`CASCADE` drops the columns that use it** |
| Value outside the list | `22P02` |
| `CREATE TYPE AS (...)`, `AS RANGE`, `CREATE DOMAIN`, arrays of an enum | `0A000` |

Enum values compare in label order. Replace a domain by a `CHECK` constraint.

## Extensions {#extensions}

`CREATE EXTENSION [IF NOT EXISTS] name` needs a superuser (`42501`). It only records the name: every function, type and operator Bloodgres has is built in and works without it.

| Name | Reported version | Provides |
| --- | --- | --- |
| `vector` | 1.0 | `vector(n)`, `<->`, `<=>`, `<#>`, HNSW |
| `pg_trgm` | 1.6 | `similarity`, `%`, `gin_trgm_ops` |
| `unaccent` | 1.1 | `unaccent` |
| Any other name | 1.0 | **Nothing**: an unknown extension is accepted without an error |

`DROP EXTENSION vector` fails with `2BP01` while vector columns exist, and with `0A000` with `CASCADE`.

**DO NOT** read a successful `CREATE EXTENSION postgis` as support. Check [functions-and-aggregates.md](functions-and-aggregates.md).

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

Rejected on a partitioned table or a partition with `0A000`: `ADD`, `DROP`, `RENAME` and retype of columns, `SET NOT NULL`, `DROP CONSTRAINT`, `EXCLUDE`, `FOR EACH ROW` triggers. A foreign key cannot reference a partitioned table (`42809`); a partitioned table can reference others. `tableoid::regclass` shows the partition of a row. `SELECT ... FROM ONLY parent` still reads all partitions.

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
| `ALTER [COLUMN] col [SET DATA] TYPE type` | Supported; `USING expr` is `0A000`, a column read by a generated column is `0A000` |
| `ALTER col SET DEFAULT expr`, `DROP DEFAULT`, `SET NOT NULL`, `DROP NOT NULL` | Supported |
| `ADD [CONSTRAINT name] { PRIMARY KEY \| UNIQUE \| CHECK \| FOREIGN KEY \| EXCLUDE }` | Supported; `NOT VALID` for `CHECK` and `FOREIGN KEY`. Existing rows violate it: `23514`, `23505`, `23503` |
| `DROP CONSTRAINT [IF EXISTS] name`, `ALTER CONSTRAINT name [NOT] DEFERRABLE` | Supported |
| `RENAME TO`, `RENAME [COLUMN] a TO b`, `RENAME CONSTRAINT a TO b` | Supported |
| `OWNER TO role` | Supported |
| `ENABLE`, `DISABLE`, `FORCE`, `NO FORCE ROW LEVEL SECURITY` | Supported |
| `ENABLE`, `DISABLE`, `ENABLE ALWAYS TRIGGER { name \| ALL \| USER }` | Supported; `ENABLE REPLICA` is `0A000` |
| `ATTACH PARTITION`, `DETACH PARTITION` | Supported |
| `VALIDATE CONSTRAINT`, `SET SCHEMA`, `SET (option)`, `SET LOGGED`, `CLUSTER ON`, `REPLICA IDENTITY`, `INHERIT`, `ALTER col ADD GENERATED`, `DROP IDENTITY`, `DROP EXPRESSION` | `0A000` |
| `ALTER col SET STATISTICS`, `SET STORAGE`, `ADD UNIQUE USING INDEX` | `42601` |

A constraint added `NOT VALID` can never be validated in place. Drop it and add it without `NOT VALID`.

```sql
CREATE TABLE a (id int PRIMARY KEY, n int);
INSERT INTO a VALUES (1, 5);
ALTER TABLE a ADD COLUMN IF NOT EXISTS note text DEFAULT 'x', ALTER n TYPE bigint;
SELECT * FROM a;                                      -- => 1|5|x
ALTER TABLE a ADD COLUMN req int NOT NULL;            -- ERROR 23502
ALTER TABLE a ADD CONSTRAINT small CHECK (n < 3);     -- ERROR 23514
ALTER TABLE a ALTER n TYPE text USING n::text;        -- ERROR 0A000
ALTER TABLE a VALIDATE CONSTRAINT small;              -- ERROR 0A000
```

## DROP and TRUNCATE {#drop-truncate}

| Statement | Rule |
| --- | --- |
| `DROP kind [IF EXISTS] name [, ...] [CASCADE \| RESTRICT]` | Missing table, view or index: `42P01` or `42704`. Something depends on it: `2BP01` |
| `DROP INDEX [CONCURRENTLY]` | `CONCURRENTLY` not in a transaction block (`25001`) |
| `DROP ROUTINE` | Same as `DROP FUNCTION` |
| `DROP SCHEMA`, `DROP OWNED` | `0A000` |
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
| `TYPE`, `EXTENSION`, `SCHEMA` | `obj_description(oid, 'pg_type')`, `… 'pg_extension'`, `… 'pg_namespace'` |
| `DATABASE` | `shobj_description(oid, 'pg_database')` |
| `ROLE`, `POLICY`, `DOMAIN`, `LANGUAGE`, `AGGREGATE` | Not supported (`0A000`) |

| Case | Result |
| --- | --- |
| `IS NULL` | Removes the comment. `IS ''` stores an empty text; PostgreSQL removes the comment |
| Object is dropped or renamed | The comment goes with it |
| Not the owner | `42501` |
| Unknown table, view or sequence; column | `42P01`; `42703` |
| Unknown index, type, constraint or extension | `42704` |
| Unknown schema; database | `3F000`; `3D000` |
| Unknown **function** | **No error**, nothing is stored. Check the argument types |
| Sequence of a `serial` column | `42P01`; comment on the column |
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
| `CREATE SCHEMA app` | Remove it; use `public` |
| `CREATE TEMP TABLE` | Use a uniquely named table and drop it yourself |
| `CREATE TABLE AS` | `CREATE TABLE` plus `INSERT ... SELECT` |
| `ALTER ... TYPE ... USING` | Add a column, `UPDATE`, drop the old one, rename |
| `CREATE DOMAIN` | Base type plus `CHECK` |
| `CREATE PROCEDURE`, `CALL` | `CREATE FUNCTION ... LANGUAGE plpgsql`, then `SELECT f()` |
| `currval`, `lastval` | `INSERT ... RETURNING` |
| `CREATE INDEX ... USING brin` or `hash` | `btree` |
| `CREATE SEQUENCE ... OWNED BY`, `MAXVALUE` | `ALTER SEQUENCE ... OWNED BY`; check a limit with `CHECK` |
| `GENERATED ... AS IDENTITY` added with `ALTER COLUMN`, as `pg_dump` of PostgreSQL writes it | `0A000`: use `bigserial` or put the identity in `CREATE TABLE` |
| `CREATE PUBLICATION` | Not needed for `pgoutput` slots; see [replication-and-cdc.md](replication-and-cdc.md) |
