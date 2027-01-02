---
title: SQL syntax and DML
description: Every SQL statement, clause and expression form the Bloodgres parser accepts, what it accepts but ignores, and the SQLSTATE of everything it rejects.
canonical_url: https://bloodgres.github.io/bloodgres/docs/sql-syntax-and-dml.md
order: 1
applies_to: Bloodgres engine 0.6.2 (Phases 0-18); all targets (native, WASM, C ABI)
scope: Lexical rules, SELECT, INSERT, UPDATE, DELETE, MERGE, COPY, EXPLAIN, PREPARE and EXECUTE, utility statements, hard limits, unsupported grammar
related: [ddl-and-schema.md](ddl-and-schema.md), [types-and-operators.md](types-and-operators.md), [functions-and-aggregates.md](functions-and-aggregates.md), [transactions-mvcc-and-locking.md](transactions-mvcc-and-locking.md), [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md)
sources: blood/pkg/bloodgres/src/sql.blood, blood/pkg/bloodgres/src/query.blood, blood/pkg/bloodgres/src/expr.blood, blood/pkg/bloodgres/src/dml6b.blood, blood/pkg/bloodgres/src/merge_mview10.blood, blood/pkg/bloodgres/src/copy10.blood, blood/pkg/bloodgres/src/explain6b.blood, blood/pkg/bloodgres/src/join9.blood, blood/pkg/bloodgres/src/notify10.blood, blood/pkg/bloodgres/src/session_state.blood
---

# SQL syntax and DML

Reading rule for this page: **Supported** means the statement does what PostgreSQL does. **Ignored** means the engine accepts the text and does nothing with it, so no error warns you. **Rejected** gives the exact SQLSTATE.

## Statement index {#statement-index}

| Statement | Status | Details |
| --- | --- | --- |
| `SELECT`, `VALUES`, `WITH` | Supported | [SELECT](#select) |
| `INSERT`, `UPDATE`, `DELETE`, `MERGE` | Supported | [INSERT](#insert), [UPDATE](#update), [DELETE](#delete), [MERGE](#merge) |
| `COPY ... FROM STDIN`, `COPY ... TO STDOUT` | Supported | [COPY](#copy) |
| `EXPLAIN` | Supported for queries | [EXPLAIN](#explain) |
| `CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `COMMENT ON`, `REFRESH MATERIALIZED VIEW` | See DDL page | [ddl-and-schema.md](ddl-and-schema.md) |
| `GRANT`, `REVOKE`, `SET ROLE`, `SET SESSION AUTHORIZATION` | See security page | [security-auth-and-rls.md](security-auth-and-rls.md) |
| `BEGIN`, `START TRANSACTION`, `COMMIT`, `END`, `ROLLBACK`, `ABORT`, `SAVEPOINT`, `RELEASE`, `ROLLBACK TO`, `SET TRANSACTION`, `SET CONSTRAINTS` | See transactions page | [transactions-mvcc-and-locking.md](transactions-mvcc-and-locking.md) |
| `DO` | Supported for `plpgsql` | [plpgsql-and-triggers.md](plpgsql-and-triggers.md) |
| `SET`, `SHOW`, `RESET` | Supported | [Session settings](#session-settings) |
| `LISTEN`, `NOTIFY`, `UNLISTEN` | Supported | [LISTEN and NOTIFY](#listen-notify) |
| `VACUUM`, `ANALYZE`, `CHECKPOINT` | Supported | [Maintenance](#maintenance) |
| `PREPARE`, `EXECUTE`, `DEALLOCATE` | Supported; `EXECUTE` takes constants only | [Prepared statements in SQL](#sql-prepare) |
| `DISCARD` | Supported | [Session cleanup](#session-cleanup) |
| `LOCK [TABLE]` | Supported | [Table locks](transactions-mvcc-and-locking.md#lock-table) |
| `PREPARE TRANSACTION`, `COMMIT PREPARED`, `ROLLBACK PREPARED` | Supported | Two-phase commit ([transactions page](transactions-mvcc-and-locking.md#statements)); DDL inside a prepared tx is `0A000` |
| `CALL` | Supported | Calls a `CREATE PROCEDURE` with `IN`/`OUT`/`INOUT` params ([PL/pgSQL page](plpgsql-and-triggers.md#create-function)) |
| `DECLARE`, `FETCH`, `MOVE`, `CLOSE` (SQL level) | Rejected `0A000` | Cursors exist only inside PL/pgSQL |
| `CLUSTER`, `REINDEX`, `LOAD`, `SECURITY LABEL`, `IMPORT FOREIGN SCHEMA`, `REASSIGN OWNED`, `TABLE name` | Rejected `0A000` | Message: `unsupported SQL statement '<word>'` |

### Several statements in one query string {#multi-statement}

A simple query may hold several statements separated by `;`. They run in one implicit transaction. The first error skips the rest of the string, **including a trailing `ROLLBACK`**: after `BEGIN; bad; ROLLBACK` in one string the session is still in a failed transaction and answers `25P02` until you send `ROLLBACK` as a new query. The extended protocol (Parse) accepts one statement only (`42601`).

## Lexical rules {#lexical}

| Token | Rule |
| --- | --- |
| Unquoted identifier | ASCII letters, digits, `_`; folded to lower case. A non-ASCII letter fails with `42601` |
| Quoted identifier | `"Name"` keeps case, is never a keyword; `""` (zero length) fails with `42601` |
| String | `'it''s'`; backslashes are literal |
| Escape string | `E'...'` decodes **only** `\n`, `\t`, `\r`. Every other `\x` yields the character after the backslash |
| Dollar quoting | `$$ ... $$`, `$tag$ ... $tag$` |
| Parameter | `$1` to `$65535` |
| Integer literal | Typed `int8` (OID 20), not `int4`. Beyond `bigint` it becomes `numeric` |
| Decimal or exponent literal | `1.5`, `1e3`: typed `numeric`. `_` separators are accepted: `1_000` |
| Comment | `-- line`, nested `/* block /* inner */ */` |

Literal forms that do **not** work:

| Input | What happens |
| --- | --- |
| `0x1F`, `0b101`, `0o17` | **Silently wrong**: parses as `0` with the column alias `x1f` |
| `E'\x41'`, `E'\101'`, `E'\u0041'` | **Silently wrong**: gives `x41`, `101`, `u0041` |
| `U&'...'`, `N'...'` | `42703` (the prefix is read as a column name). `B'...'` and `X'...'` bit-string literals are supported |
| `'a' 'b'` on adjacent lines | `42601`; join with `\|\|` |
| `int '5'`, `inet '10.0.0.1'` | `42703`. Typed literals exist only for `date`, `time`, `timestamp`, `timestamptz`, `interval`; use `'5'::int` |

```sql Literals
SELECT 1;                        -- => 1
SELECT 1_000 + 1;                -- => 1001
SELECT E'a\tb' = 'a' || E'\t' || 'b';  -- => t
SELECT $q$it's$q$;               -- => it's
SELECT '5'::int, CAST('5' AS int);     -- => 5|5
SELECT date '2026-01-31', interval '1 day 2 hours';  -- => 2026-01-31|1 day 02:00:00
SELECT inet '10.0.0.1';          -- ERROR 42703
```

## SELECT {#select}

```sql Template: SELECT grammar
[ WITH [ RECURSIVE ] name [ (col, ...) ] AS [ [ NOT ] MATERIALIZED ] ( query ) [, ...] ]
SELECT [ ALL | DISTINCT [ ON ( expr, ... ) ] ] [ target [ [ AS ] alias ], ... ]
[ FROM item [, ...] ]
[ WHERE condition ]
[ GROUP BY expr | position | output_name [, ...] ]
[ HAVING condition ]
[ { UNION | INTERSECT | EXCEPT } [ ALL | DISTINCT ] query ]
[ ORDER BY expr | position | output_name [ ASC | DESC ] [ NULLS { FIRST | LAST } ] [, ...] ]
[ LIMIT { n | ALL } ] [ OFFSET n [ ROW | ROWS ] ]
[ FOR { UPDATE | NO KEY UPDATE | SHARE | KEY SHARE } [ OF table, ... ] [ NOWAIT | SKIP LOCKED ] ]
```

### SELECT clauses {#select-clauses}

| Clause | Status | Notes |
| --- | --- | --- |
| `DISTINCT`, `DISTINCT ON (...)` | Supported | |
| `WHERE`, `GROUP BY`, `HAVING` | Supported | |
| `ORDER BY ... NULLS FIRST/LAST` | Supported | On a set operation only output columns and positions; an expression fails with `0A000`. Wrap the set operation in a subquery to sort by an expression |
| `LIMIT n`, `LIMIT ALL`, `OFFSET n ROWS` | Supported | |
| `FETCH FIRST n ROWS ONLY` | Rejected `42601` | Write `LIMIT n` |
| `ORDER BY x USING >` | Rejected `42601` | Write `DESC` |
| `GROUPING SETS` | Rejected `42703` | Union separate `GROUP BY` queries |
| `ROLLUP(...)`, `CUBE(...)` | Rejected `42883` | Union separate `GROUP BY` queries |
| `GROUP BY ()` | Rejected `42601` | |
| `WINDOW w AS (...)`, `OVER w` | Supported | Named windows and window chaining |
| Window frame `ROWS/RANGE/GROUPS ...` | Supported | `UNBOUNDED PRECEDING`, `n PRECEDING`, `CURRENT ROW`, `n FOLLOWING`, `UNBOUNDED FOLLOWING`, `EXCLUDE CURRENT ROW \| GROUP \| TIES \| NO OTHERS` |
| `TABLESAMPLE` | Rejected `42601` | |
| `SELECT ... INTO table` | Rejected `42601` | `CREATE TABLE name AS SELECT ...` |
| `TABLE name` | Rejected `0A000` | `SELECT * FROM name` |

### FROM items {#from-items}

| Item | Status |
| --- | --- |
| `table [ [AS] alias [ (col, ...) ] ]` | Supported |
| `ONLY table` | Supported for table inheritance (`INHERITS`), `LOCK TABLE ONLY`, and `COPY ONLY`; on partitioned tables `SELECT ... FROM ONLY parent` still reads partitions |
| `(query) [AS] alias`, `(VALUES ...) AS v(a, b)` | Supported |
| `LATERAL (query)`, `LATERAL function(...)` | Supported |
| `function(...) [ WITH ORDINALITY ] [AS] alias (cols)` | Supported for the set-returning functions listed in [functions-and-aggregates.md](functions-and-aggregates.md#set-returning) and user SQL or PL/pgSQL functions |
| `CROSS JOIN`, `[INNER] JOIN`, `LEFT/RIGHT/FULL [OUTER] JOIN` with `ON` or `USING` | Supported |
| `NATURAL JOIN` | Supported (inner, left, right, full) |
| Parenthesized join tree `a JOIN (b JOIN c ON ...) ON ...` | Supported |
| `RIGHT` or `FULL JOIN` after a comma join, to `LATERAL`, or to a function | Rejected `0A000` |

### WITH queries {#with}

| Feature | Status |
| --- | --- |
| Plain and `RECURSIVE` CTEs | Supported; a recursive CTE stops with `54000` above 100,000 rows |
| `MATERIALIZED`, `NOT MATERIALIZED` | Ignored |
| `INSERT`, `UPDATE`, `DELETE ... RETURNING` in `WITH` | Supported at the top level of the statement; deeper is `0A000` |
| `SEARCH`, `CYCLE` | Rejected `42601` |

```sql
CREATE TABLE emp (id int PRIMARY KEY, dept text, boss int, pay numeric);
INSERT INTO emp VALUES (1,'a',NULL,10), (2,'a',1,20), (3,'b',1,30), (4,'b',3,NULL);

SELECT DISTINCT ON (dept) dept, id FROM emp ORDER BY dept, pay DESC NULLS LAST;  -- => a|2 / b|3
SELECT dept, count(*), sum(pay) FROM emp GROUP BY 1 HAVING count(*) > 1 ORDER BY 1;  -- => a|2|30 / b|2|30
SELECT e.id, b.id FROM emp e LEFT JOIN emp b ON b.id = e.boss ORDER BY 1 LIMIT 2;  -- => 1|NULL / 2|1
SELECT e.id, t.n FROM emp e, LATERAL (SELECT e.id * 2 AS n) t WHERE e.id = 2;  -- => 2|4
WITH RECURSIVE up(id, boss) AS (
  SELECT id, boss FROM emp WHERE id = 4
  UNION ALL
  SELECT e.id, e.boss FROM emp e JOIN up ON e.id = up.boss
) SELECT id FROM up;  -- => 4 / 3 / 1
SELECT 1 UNION ALL SELECT 1 EXCEPT SELECT 2 ORDER BY 1;  -- => 1
SELECT * FROM emp FETCH FIRST 1 ROWS ONLY;  -- ERROR 42601
SELECT a.id FROM emp a NATURAL JOIN emp b ORDER BY 1 LIMIT 2;  -- => 2 / 3
```

### Row locking clauses {#row-locking}

`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`, each with `OF alias`, `NOWAIT` (fails with `55P03`) or `SKIP LOCKED`. Combining one with `GROUP BY`, an aggregate, `DISTINCT`, a window function or a set-returning function fails with `0A000`. Conflict matrix: [transactions-mvcc-and-locking.md](transactions-mvcc-and-locking.md#row-locks).

## Expressions {#expressions}

| Form | Status |
| --- | --- |
| `CASE WHEN ... END`, `CASE x WHEN ... END`, `COALESCE`, `NULLIF`, `GREATEST`, `LEAST` | Supported |
| `BETWEEN`, `NOT BETWEEN`, `BETWEEN SYMMETRIC`, `IN (list)`, `IN (query)`, `EXISTS` | Supported |
| `x op ANY/SOME/ALL (array or query)` | Supported |
| `IS [NOT] NULL`, `ISNULL`, `NOTNULL`, `IS [NOT] TRUE/FALSE`, `IS [NOT] DISTINCT FROM` | Supported |
| `IS UNKNOWN` | Rejected `42601`; write `IS NULL` |
| `LIKE`, `ILIKE` with `ESCAPE`; `~`, `~*`, `!~`, `!~*` | Supported |
| `POSITION(substring IN string)` | Supported; returns `int4` 1-based Unicode character position (0 when absent) for text-family types, `citext`, and `bit`/`varbit`, including `\|\|`, arithmetic, casts, `CASE`, and subqueries. `pg_catalog.position(string, substring)` also works |
| `SIMILAR TO` | Rejected `42601`; use `~` |
| Row comparison `(a, b) = (1, 2)`, `(a, b) < (...)`, `(a, b) IN (...)` | Supported |
| `ROW(1, 2)` as a composite value | Supported; cast to a `CREATE TYPE ... AS (...)` composite or access fields `(r).f`. `(a, b) OVERLAPS (c, d)` is `0A000` |
| `ARRAY[1, 2]`, `ARRAY[[1],[2]]`, `arr[1]`, `arr[1:2]`, `jsonb['key']` | Supported (including multidimensional arrays and slices) |
| `ARRAY(query)` | Supported; more than one column fails with `42601`, no rows give `{}` |
| `x::type`, `CAST(x AS type)` | Supported; a length such as `::varchar(3)` is **not** applied, see [types](types-and-operators.md#typmod) |
| `expr COLLATE "name"` | Supported for the built-in `default`, `C`, `POSIX`, `ucs_basic` and `und-x-icu`, and for `CREATE COLLATION` collations (deterministic and nondeterministic). Any other name is `42704`, also `C.UTF-8`, which `pg_collation` lists |
| `x OPERATOR(pg_catalog.=) y` | Supported for comparison and regular expression operators (`~`, `~*`, `!~`, `!~*`), otherwise `0A000` |
| `f(name => value)`, `f(name := value)` | Supported for `make_interval`, user functions, and procedures |
| `ts AT TIME ZONE 'America/Sao_Paulo'` | Supported for [the listed zones](types-and-operators.md#time-zones) |

Operator precedence, lowest to highest: `OR`, `AND`, `NOT`, `IS`, comparison (`= <> < > <= >=`), `IN`/`LIKE`/`ILIKE`/`BETWEEN`, other operators (`||`, `->`, `@>`, `<=>`, ...), `+ -`, `* / %`, unary minus and `AT TIME ZONE`, then `::` and `[]`.

```sql
SELECT id FROM emp WHERE (dept, id) IN (('a', 1), ('b', 4)) ORDER BY id;  -- => 1 / 4
SELECT id FROM emp WHERE id = ANY ('{2,3}'::int[]) ORDER BY id;           -- => 2 / 3
SELECT ARRAY(SELECT id FROM emp WHERE dept = 'a' ORDER BY id);            -- => {1,2}
SELECT ARRAY[[1,2],[3,4]], (ARRAY[10,20,30])[1:2];                        -- => {{1,2},{3,4}}|{10,20}
SELECT position('b' IN 'abc'), position('é' IN 'aéb');                    -- => 2|2
SELECT 'a' SIMILAR TO 'a';     -- ERROR 42601
SELECT 'Z' < 'a', 'Z' < 'a' COLLATE "C";                                  -- => f|t
```

## INSERT {#insert}

```sql Template: INSERT grammar
[ WITH ... ] INSERT INTO table [ AS alias ] [ (col, ...) ]
[ OVERRIDING { SYSTEM | USER } VALUE ]
{ DEFAULT VALUES | VALUES ( { expr | DEFAULT }, ... ) [, ...] | query }
[ ON CONFLICT [ ( { col | (expr) }, ... ) [ WHERE predicate ] | ON CONSTRAINT name ]
  { DO NOTHING | DO UPDATE SET col = { expr | DEFAULT } [, ...] [ WHERE condition ] } ]
[ RETURNING * | expr [ [ AS ] alias ] [, ...] ]
```

| Case | Result |
| --- | --- |
| `ON CONFLICT DO UPDATE` without a target | `42601` |
| Target matches no unique index | `42P10` |
| Target is a `DEFERRABLE` constraint | `0A000` |
| One statement updates the same row twice | `21000` |
| Write to a `GENERATED ... STORED` column | `428C9`; `DEFAULT` is allowed |
| Insert into a view | Works with an `INSTEAD OF` trigger or a `DO INSTEAD` rule, otherwise `55000`. PostgreSQL writes through a simple view |
| Insert into a materialized view | `42809` |
| No partition accepts the row | `23514` |
| Explicit value for a `GENERATED ALWAYS AS IDENTITY` column | `428C9`; `OVERRIDING SYSTEM VALUE` allows it |
| `OVERRIDING USER VALUE` | An explicit value for an identity column is ignored, and the sequence gives one |
| Explicit value for a `serial` or `BY DEFAULT` identity column | Accepted; the sequence also moves on. PostgreSQL leaves the sequence alone |

`EXCLUDED` holds the row proposed for insertion. `RETURNING` can also read the hidden columns `xmin`, `xmax`, `cmin` and `cmax` (as `int8`), but not `tableoid`.

### Hidden columns {#system-columns}

| Column | Where it works |
| --- | --- |
| `tableoid` | In `SELECT` on tables, partitions and catalogs. `tableoid::regclass` gives the name; for a partitioned table it is the partition of the row. In `RETURNING` and in the `WHERE` of an `UPDATE` it fails with `42703` |
| `xmin` | On tables, as `int8`. Not on catalogs |
| `ctid` | Supported on tables (returns `(block,offset)` tuple identifier `tid`) |
| `xmax`, `cmin`, `cmax` | Supported, also in `RETURNING`: `RETURNING (xmax = 0) AS inserted` tells an insert from an update of `ON CONFLICT DO UPDATE`. A mark that a lock or a rolled back change would leave in PostgreSQL is shown as `0` |

```sql
CREATE TABLE kv (k text PRIMARY KEY, v int NOT NULL DEFAULT 0, hits int NOT NULL DEFAULT 1);
INSERT INTO kv (k, v) VALUES ('a', 1), ('b', DEFAULT) RETURNING k, v;  -- => a|1 / b|0
INSERT INTO kv AS t (k, v) VALUES ('a', 5)
  ON CONFLICT (k) DO UPDATE SET v = EXCLUDED.v, hits = t.hits + 1
  WHERE t.v < EXCLUDED.v RETURNING v, hits;  -- => 5|2
INSERT INTO kv (k) VALUES ('a') ON CONFLICT DO NOTHING RETURNING k;  -- =>
INSERT INTO kv (k) VALUES ('a');  -- ERROR 23505
SELECT DISTINCT tableoid::regclass FROM kv;  -- => kv
INSERT INTO kv (k) VALUES ('z') RETURNING tableoid;  -- ERROR 42703
INSERT INTO kv (k) VALUES ('a') ON CONFLICT (v) DO NOTHING;  -- ERROR 42P10
CREATE TABLE gen (id int GENERATED ALWAYS AS IDENTITY, a int, b int GENERATED ALWAYS AS (a * 2) STORED);
INSERT INTO gen (id, a) VALUES (10, 1);  -- ERROR 428C9
INSERT INTO gen (id, a) OVERRIDING SYSTEM VALUE VALUES (10, 1) RETURNING id, b;  -- => 10|2
INSERT INTO gen (a, b) VALUES (1, 2);    -- ERROR 428C9
```

## UPDATE {#update}

```sql Template: UPDATE grammar
[ WITH ... ] UPDATE [ ONLY ] table [ [ AS ] alias ]
SET col = { expr | DEFAULT } [, ...]
[ FROM item [, ...] ] [ WHERE condition ] [ RETURNING ... ]
```

| Form | Status |
| --- | --- |
| `SET a = 1, b = DEFAULT`, `SET (a, b) = (1, 2)`, `SET (a, b) = (SELECT ...)`, `FROM`, `RETURNING` | Supported |
| `WHERE CURRENT OF cursor` | Rejected `42703` |

```sql
UPDATE emp SET pay = coalesce(e2.pay, 0) + 1 FROM emp e2
  WHERE e2.id = emp.boss AND emp.dept = 'b' RETURNING emp.id, emp.pay;  -- => 3|11 / 4|31
UPDATE emp SET (dept, pay) = ('z', 99) WHERE id = 1 RETURNING dept, pay;  -- => z|99
```

## DELETE {#delete}

```sql Template: DELETE grammar
[ WITH ... ] DELETE FROM [ ONLY ] table [ [ AS ] alias ]
[ USING item [, ...] ] [ WHERE condition ] [ RETURNING ... ]
```

```sql
DELETE FROM emp USING kv WHERE emp.dept = kv.k AND emp.id = 2 RETURNING emp.id;  -- => 2
```

## MERGE {#merge}

```sql Template: MERGE grammar
[ WITH ... ] MERGE INTO table [ [ AS ] alias ]
USING { table | ( query ) } [ [ AS ] alias ] ON condition
WHEN MATCHED [ AND condition ] THEN { UPDATE SET ... | DELETE | DO NOTHING }
WHEN NOT MATCHED [ BY TARGET ] [ AND condition ] THEN { INSERT [ (cols) ] VALUES (...) | DO NOTHING }
WHEN NOT MATCHED BY SOURCE [ AND condition ] THEN { UPDATE SET ... | DELETE | DO NOTHING }
[ RETURNING ... ]
```

| Case | Result |
| --- | --- |
| `WHEN NOT MATCHED BY SOURCE` | Supported (`UPDATE`, `DELETE`, `DO NOTHING`) |
| Target table has `CREATE RULE` rules | `0A000` (matching PostgreSQL 16) |
| Source refers to the target table | `0A000` |
| One target row matched twice | `21000` |
| No `WHEN` clause | `42601` |
| Command tag | `MERGE n` |

```sql
MERGE INTO kv USING (VALUES ('a', 7), ('c', 3)) AS s(k, v) ON kv.k = s.k
  WHEN MATCHED THEN UPDATE SET v = s.v
  WHEN NOT MATCHED THEN INSERT (k, v) VALUES (s.k, s.v)
  RETURNING kv.k, kv.v;  -- => a|7 / c|3
```

## COPY {#copy}

```sql Template: COPY grammar
COPY { table [ (col, ...) ] } FROM STDIN [ [ WITH ] ( option [, ...] ) ]
COPY { table [ (col, ...) ] | ( query ) } TO STDOUT [ [ WITH ] ( option [, ...] ) ]
```

The old style `COPY t TO STDOUT CSV HEADER DELIMITER ';'` works too.

| Option | Values | Default | Constraints |
| --- | --- | --- | --- |
| `FORMAT` | `text`, `csv`, `binary` | `text` | Other name: `22023` |
| `DELIMITER` | One one-byte character | Tab for text, `,` for csv | Not with binary (`42601`). Not a letter, digit, `.` or `\` in text format, nor CR/LF, nor the quote (`22023`) |
| `NULL` | String | `\N` for text, empty for csv | Not with binary (`42601`); no CR/LF, delimiter or quote inside (`22023`) |
| `HEADER` | `true`, `false`, `on`, `off`, `1`, `0`, `match` | `false` | Works for text and csv; `match` only with `FROM` (`0A000`); not with binary (`42601`) |
| `QUOTE` | One one-byte character | `"` | csv only (`0A000`) |
| `ESCAPE` | One one-byte character | Same as `QUOTE` | csv only (`0A000`) |
| `ENCODING` | `utf8`, `utf-8` | `utf8` | Other encodings: `0A000` |
| `FORCE_QUOTE`, `FORCE_NOT_NULL`, `FORCE_NULL`, `FREEZE`, `ON_ERROR`, `LOG_VERBOSITY`, `WHERE` | None | None | Rejected `0A000` |

| Case | SQLSTATE |
| --- | --- |
| `COPY` to or from a server file or `PROGRAM` | `0A000` |
| Malformed row, missing or extra column | `22P04` |
| Invalid UTF-8 or a NUL byte | `22021` |
| Column named twice | `42701` |
| Generated column listed | `42P10` |
| More than 1 GiB in one `COPY FROM` | `54000` |
| Table altered while data arrives | `55000` |
| `COPY (UPDATE ...)` without `RETURNING` | `0A000` |
| `COPY` inside PL/pgSQL | `0A000` |
| Client sends CopyFail | `57014` |
| `COPY parent TO` on a partitioned table | `0A000`; use `COPY (SELECT * FROM parent) TO`. `COPY ONLY parent TO` gives no rows |
| `COPY table TO` when a row-level security policy applies to you | `0A000`; use `COPY (SELECT ...) TO`, which returns the rows you may see |
| Either direction with `SET row_security = off` when a policy applies to you | `42501` |

`COPY FROM` buffers all data and then applies it as one statement: either every row is stored or none. It fires row triggers and checks constraints and RLS like `INSERT`. Message framing: [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md#copy-framing).

```sql
COPY (SELECT k, v FROM kv ORDER BY k) TO STDOUT WITH (FORMAT csv, HEADER);
COPY kv (k, v) TO STDOUT CSV DELIMITER ';' NULL 'nil';
CREATE TABLE part (id int) PARTITION BY RANGE (id);
CREATE TABLE part_1 PARTITION OF part FOR VALUES FROM (0) TO (10);
COPY part TO STDOUT;                  -- ERROR 0A000
COPY (SELECT * FROM part) TO STDOUT;
COPY kv FROM '/tmp/kv.csv';  -- ERROR 0A000
COPY kv TO STDOUT (FORMAT csv, FORCE_QUOTE *);  -- ERROR 0A000
```

## EXPLAIN {#explain}

`EXPLAIN [ANALYZE] [VERBOSE] query` or `EXPLAIN (option [value], ...) query`.

| Option | Status |
| --- | --- |
| `ANALYZE` | Runs the query and reports actual rows; on `INSERT`, `UPDATE`, `DELETE` or `MERGE` it fails with `0A000` |
| `FORMAT TEXT`, `FORMAT JSON` | Supported; `XML` and `YAML` fail with `0A000` |
| `BUFFERS`, `VERBOSE`, `COSTS`, `TIMING`, `SUMMARY` | Accepted |

Explaining anything that is not a query or DML statement fails with `42601`. `EXPLAIN` without `ANALYZE` works on DML. The plan names node types such as `Seq Scan`, `Index Scan`, `Hash Join` and `Append`; treat the cost figures as relative numbers, not as PostgreSQL's.

```sql
EXPLAIN (COSTS off) SELECT * FROM kv WHERE k = 'a';
EXPLAIN (ANALYZE, FORMAT json) SELECT count(*) FROM kv;
EXPLAIN ANALYZE DELETE FROM kv;  -- ERROR 0A000
```

## Session settings {#session-settings}

| Statement | Behaviour |
| --- | --- |
| `SET [SESSION] name = value`, `SET name TO value` | Transactional: undone by `ROLLBACK` |
| `SET LOCAL name = value` | Until the end of the transaction; does nothing outside one |
| `SET name TO DEFAULT`, `RESET name`, `RESET ALL` | Back to the default |
| `SHOW name` | Unknown name: `42704`. `SHOW ALL` also fails with `42704` |
| `SET unknown_name = x` | `42704`, as in PostgreSQL. A name with a dot, such as `app.tenant`, is a custom setting and is accepted |
| `SET TIME ZONE 'x'` | Stored, and used by `age()`; output stays in UTC. See [types](types-and-operators.md#time-zones) |
| `SET NAMES`, `SET SCHEMA` | Ignored |

Every recognized setting with its range: [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md#gucs).

## LISTEN and NOTIFY {#listen-notify}

| Statement | Rule |
| --- | --- |
| `LISTEN channel`, `UNLISTEN channel`, `UNLISTEN *` | Take effect at commit |
| `NOTIFY channel [, 'payload']`, `pg_notify(channel, payload)` | Sent at commit; equal pairs within one transaction are merged |
| Channel | 1 to 63 bytes, otherwise `22023` |
| Payload | At most 8000 bytes, otherwise `54000` |
| Waiting messages | Up to 64 MiB per session; older ones are then dropped and a `WARNING` with SQLSTATE `01000` says how many |

Notifications reach all sessions of the same engine and database, across processes on a `--dir` server's sockets, but not another engine or a replica.

## Maintenance {#maintenance}

| Statement | Rule |
| --- | --- |
| `VACUUM [FULL] [ANALYZE] [VERBOSE] [table]`, `VACUUM (options) [table]` | In a transaction block: `25001` |
| `ANALYZE [VERBOSE] [table [(cols)]]` | Refreshes `pg_stats` |
| `CHECKPOINT` | Superuser only (`42501`) |

Unknown `VACUUM` options fail with `42601`.

## Prepared statements in SQL {#sql-prepare}

```sql Template: PREPARE grammar
PREPARE name [ ( type [, ...] ) ] AS { SELECT | VALUES | INSERT | UPDATE | DELETE | MERGE | WITH ... }
EXECUTE name [ ( constant [, ...] ) ]
DEALLOCATE [ PREPARE ] { name | ALL }
```

| Rule | Detail |
| --- | --- |
| Lifetime | The session. `ROLLBACK` does not remove a prepared statement |
| Name | Folded to lower case, **also in quotes**: `"Q1"` and `q1` are the same |
| Name in use | `42P05`; `DEALLOCATE` it first |
| Unknown name in `EXECUTE` or `DEALLOCATE` | `26000` |
| More than 256 in one session | `54000` |
| Another kind of statement after `AS` | `0A000` |
| Arguments of `EXECUTE` | **Constants only**: strings, numbers, `true`, `false`, `NULL`, each with an optional `::type`. An expression, a function call or `ARRAY[...]` fails with `42601` |
| Wrong number of arguments | `42601` |
| `EXPLAIN EXECUTE` | `42601` |
| `CREATE TABLE ... AS EXECUTE` | `42601` |

A driver should use the Parse, Bind and Execute messages of the [wire protocol](wire-protocol-and-troubleshooting.md), which take any value. In the JavaScript package, send a `PREPARE` that has parameters with `db.exec`, not `db.query`.

```sql
PREPARE by_key (text) AS SELECT v FROM kv WHERE k = $1;
EXECUTE by_key('a');              -- => 7
EXECUTE by_key('a' || 'b');       -- ERROR 42601
EXECUTE by_key;                   -- ERROR 42601
PREPARE by_key AS SELECT 1;       -- ERROR 42P05
DEALLOCATE by_key;
EXECUTE by_key('a');              -- ERROR 26000
```

## Session cleanup {#session-cleanup}

| Statement | Effect |
| --- | --- |
| `DISCARD ALL` | Resets settings, ends `LISTEN`, removes all prepared statements |
| `DISCARD PLANS` | Removes all prepared statements, those of the wire protocol too. Settings stay |
| `DISCARD TEMP`, `DISCARD TEMPORARY` | Drops the temporary tables of the session |
| `DISCARD SEQUENCES` | Accepted, no effect |
| `DEALLOCATE ALL` | Removes all prepared statements |

`DISCARD` fails with `25001` in a transaction block. Each form returns its own command tag, such as `DISCARD PLANS`.

## Hard limits {#limits}

Exceeding any of these fails with `54000`.

| Limit | Value |
| --- | --- |
| Columns in a select list | 1,664 |
| Relations in one `FROM` | 32 |
| Expression and subquery nesting | 96 |
| Views inside views | 16 |
| Rows of a recursive CTE | 100,000 |
| Rows of an intermediate join result | 2,000,000 |
| Rows visited by one statement | 20,000,000 |
| Rows of one set-returning call | 1,000,000 |
| Text built by one function call | 16 MiB |
| Savepoints in one transaction | 128 |
| Parameters in one statement | 65,535 |

DO NOT retry a `54000` unchanged: it is deterministic. Add a `WHERE` clause or an index, or split the statement.
