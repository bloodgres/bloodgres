---
title: PL/pgSQL, SQL functions and triggers
description: How to write functions, DO blocks and triggers for Bloodgres, with every supported statement, exact limits, condition names and the SQLSTATE of each unsupported form.
canonical_url: https://bloodgres.github.io/bloodgres/docs/plpgsql-and-triggers.md
order: 5
applies_to: Bloodgres engine 0.7.0 (Phases 0-18); all targets (native, WASM, C ABI)
scope: CREATE FUNCTION, LANGUAGE sql and plpgsql, DO, PL/pgSQL statements, cursors, exceptions, diagnostics, triggers, constraint triggers, limits
related: [functions-and-aggregates.md](functions-and-aggregates.md), [ddl-and-schema.md](ddl-and-schema.md), [security-auth-and-rls.md](security-auth-and-rls.md), [transactions-mvcc-and-locking.md](transactions-mvcc-and-locking.md)
sources: blood/pkg/bloodgres/src/plpgsql.blood, blood/pkg/bloodgres/src/sql.blood, blood/pkg/bloodgres/src/vm.blood
---

# PL/pgSQL, SQL functions and triggers

## Read this first {#pitfalls}

| Pitfall | Do this |
| --- | --- |
| `RAISE LOG` and `RAISE DEBUG` do not reach the client by default | `NOTICE`, `WARNING` and `INFO` do. Lower `client_min_messages` to see the others; `INFO` is always sent |
| A function that writes must be a whole column of its own `SELECT` | `SELECT f(x)` works; `SELECT f(x) + 1`, `INSERT ... SELECT f(x)` and `SELECT * FROM f(x)` are `0A000`. Inside PL/pgSQL use `PERFORM f(x)` |
| No transaction control inside a `FUNCTION` (`COMMIT` is `2D000`) | Use `CREATE PROCEDURE` + top-level `CALL`, or a `DO` block outside a transaction, for `COMMIT`/`ROLLBACK`; or control transactions from the client |
| An unknown column in a PL/pgSQL body is reported only when it runs | Call the function once in a test. `LANGUAGE sql` bodies are checked at creation |

## CREATE FUNCTION {#create-function}

```sql Template: CREATE FUNCTION grammar
CREATE [ OR REPLACE ] FUNCTION name ( [ [ IN | OUT | INOUT | VARIADIC ] arg type [ { DEFAULT | = } expr ], ... ] )
  [ RETURNS { type | void | trigger | SETOF type | TABLE ( col type, ... ) } ]
  LANGUAGE { sql | plpgsql }
  [ IMMUTABLE | STABLE | VOLATILE ] [ STRICT | CALLED ON NULL INPUT ]
  [ SECURITY { INVOKER | DEFINER } ] [ SET search_path = ... ]
  { AS $$ body $$ | RETURN expr }
```

| Item | Rule |
| --- | --- |
| Languages | `sql`, `plpgsql`; others `42704` |
| Arguments | At most 100. `VARIADIC` is last and an array. A table name is a valid argument type: read fields as `arg.column` |
| `OUT`, `INOUT` | Several give one row: `SELECT * FROM f(1)`. A row type as `OUT` is `0A000` |
| `anyelement` and other polymorphic types | `42704` |
| `RETURNS SETOF type`, `RETURNS TABLE (...)` | Supported for both `LANGUAGE sql` and `LANGUAGE plpgsql` (`RETURN NEXT`, `RETURN QUERY`, `RETURN QUERY EXECUTE`), called in `FROM` |
| `RETURNS table_name`, `RETURNS record` | `0A000`; `SETOF table_name` is `42704`. Use `RETURNS TABLE (...)` |
| `IMMUTABLE` | Needed for use in an index or a generated column (`42P17`) |
| `STRICT`, `RETURNS NULL ON NULL INPUT` | Returns `NULL` without running when an argument is `NULL` |
| `LEAKPROOF`, `WINDOW`, `PARALLEL ...`, `COST n`, `ROWS n` | Ignored |
| `SET search_path = ...` | Supported |
| Arguments of a row type | `$1.col` and `arg.col` |
| `BEGIN ATOMIC ... END` | `42601` |
| Named calls `f(a => 1)`, `f(a := 1)` and `VARIADIC` | Supported for user functions and procedures |

| Statement | Rule |
| --- | --- |
| Call that fits several overloads | `42725`, as in PostgreSQL. Functions are looked up along `search_path`, and the casts that arguments would need decide |
| Same name and argument types without `OR REPLACE` | `42723` |
| `OR REPLACE` with another return type | `42P13`; drop the function first |
| `DROP FUNCTION [IF EXISTS] name [(types)] [CASCADE]` | Several overloads and no types: `42725`. Used by a trigger or index: `2BP01` |
| `ALTER FUNCTION name(types)` | `OWNER TO`, `SECURITY DEFINER`, `SECURITY INVOKER`, `SET SCHEMA`; others, such as `RENAME TO`, `0A000` |
| `CREATE [OR REPLACE] PROCEDURE`, `DROP PROCEDURE`, `CALL` | Supported (`LANGUAGE plpgsql` or `sql`, `IN`/`OUT`/`INOUT`/`VARIADIC` params; top-level `CALL` supports `COMMIT`/`ROLLBACK`) |

Overloads are allowed. A `LANGUAGE sql` body may hold several statements, `INSERT ... RETURNING` included; the last one gives the result.

```sql
CREATE FUNCTION add_tax(net numeric, rate numeric DEFAULT 0.2) RETURNS numeric
  LANGUAGE sql IMMUTABLE AS $$ SELECT round(net * (1 + rate), 2) $$;
SELECT add_tax(10), add_tax(rate => 0.1, net => 10);  -- => 12.00|11.00
CREATE FUNCTION squares(n int) RETURNS TABLE (x int, sq int)
  LANGUAGE plpgsql AS $$
DECLARE i int;
BEGIN
  FOR i IN 1..n LOOP
    x := i; sq := i * i; RETURN NEXT;
  END LOOP;
END $$;
SELECT * FROM squares(3) WHERE x > 1;                 -- => 2|4 / 3|9
```

## DO blocks {#do}

`DO [LANGUAGE plpgsql] $$ ... $$` runs a block once, without arguments or result. `LANGUAGE sql` is `0A000`.

## PL/pgSQL statements {#statements}

| Statement | Forms |
| --- | --- |
| Block | `[<<label>>] [DECLARE ...] BEGIN ... [EXCEPTION WHEN ...] END;` |
| `DECLARE` | `x type [NOT NULL] [:= \| DEFAULT expr]`, `x CONSTANT type := ...`, `x ALIAS FOR $1`, `x table.col%TYPE`, `x table%ROWTYPE`, `x record`, `c refcursor`, `c [NO SCROLL \| SCROLL] CURSOR [(args)] FOR query` |
| Assignment | `x := expr`, `x = expr`, `rec.field := expr`, `a[1] := expr`. `<<label>>.x` and `function_name.arg` name a variable of an outer block or an argument: `outer.x`, `fn.arg` |
| Condition | `IF ... THEN ... ELSIF ... ELSE ... END IF`; `CASE [x] WHEN ... THEN ... [ELSE ...] END CASE` (`x` is worked out once), no match without `ELSE`: `20000` |
| Loops | `LOOP`, `WHILE cond LOOP`, `FOR i IN [REVERSE] a..b [BY n] LOOP`, `FOR rec IN query LOOP`, `FOR rec IN EXECUTE text [USING ...] LOOP`, `FOR rec IN cursor[(args)] LOOP`, `FOREACH x [SLICE 0\|1] IN ARRAY arr LOOP` |
| Loop control | `EXIT [label] [WHEN cond]`, `CONTINUE [label] [WHEN cond]` |
| Queries | `SELECT ... INTO [STRICT] vars`, `INSERT`, `UPDATE`, `DELETE`, `MERGE` with or without `RETURNING ... INTO`, `PERFORM query` |
| Dynamic SQL | `EXECUTE text [INTO [STRICT] vars] [USING expr, ...]` |
| Return | `RETURN expr`, `RETURN` for `void`, `OUT`, and SRF functions; `RETURN NEXT [expr]`, `RETURN QUERY select`, `RETURN QUERY EXECUTE text [USING ...]`. Falling off the end of a scalar function: `2F005` |
| Procedures | `CALL proc(args)` inside PL/pgSQL; `COMMIT` / `ROLLBACK` inside a top-level non-atomic `PROCEDURE` or `DO` block. `SET` outlives such a `COMMIT`, `SET LOCAL` does not |
| Errors | `RAISE ...`, `ASSERT cond [, message]` (`P0004`; off with `SET plpgsql.check_asserts = off`) |
| Diagnostics | `GET [CURRENT] DIAGNOSTICS`, `GET STACKED DIAGNOSTICS` |
| Settings | `SET`, `SET LOCAL`; not `role`, `TIME ZONE`, `TRANSACTION` or `CONSTRAINTS` (`0A000`) |
| DDL | `CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `COMMENT ON` |
| Nested `DO` | `DO $x$ ... $x$` |
| `NULL` | Does nothing |

`FOUND` is set by `SELECT INTO`, DML, `PERFORM`, `FETCH` and `FOR`. `INTO STRICT` fails with `P0002` for no row and `P0003` for several. A bare `SELECT` without `INTO` is `42601`: use `PERFORM`.

Rejected inside functions with `0A000`: `COPY`, `LOCK`, `ANALYZE`, `LISTEN`, `NOTIFY` as plain statements, and `EXECUTE 'commit'`. Use `PERFORM pg_notify(...)` to notify.

```sql
CREATE TABLE acct (id int PRIMARY KEY, bal numeric NOT NULL CHECK (bal >= 0));
INSERT INTO acct VALUES (1, 100), (2, 0);
CREATE FUNCTION transfer(src int, dst int, amt numeric) RETURNS numeric LANGUAGE plpgsql AS $$
DECLARE
  left_over numeric;
BEGIN
  UPDATE acct SET bal = bal - amt WHERE id = src RETURNING bal INTO STRICT left_over;
  UPDATE acct SET bal = bal + amt WHERE id = dst;
  IF NOT FOUND THEN
    RAISE EXCEPTION 'account % is missing', dst USING ERRCODE = 'P0002';
  END IF;
  RETURN left_over;
END $$;
SELECT transfer(1, 2, 30);    -- => 70
SELECT transfer(1, 2, 500);   -- ERROR 23514
SELECT transfer(1, 9, 1);     -- ERROR P0002
SELECT transfer(1, 2, 1) + 1; -- ERROR 0A000
CREATE FUNCTION count_over(tbl text, lo int) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE n bigint;
BEGIN
  EXECUTE format('SELECT count(*) FROM %I WHERE id >= $1', tbl) INTO n USING lo;
  RETURN n;
END $$;
SELECT count_over('acct', 2);  -- => 1
```

## Cursors {#cursors}

| Statement | Forms |
| --- | --- |
| `OPEN` | `OPEN c[(args)]`, `OPEN c [SCROLL] FOR query`, `OPEN c FOR EXECUTE text [USING ...]` |
| `FETCH [dir] FROM c INTO vars`, `MOVE [dir] FROM c` | `NEXT`, `PRIOR`, `FIRST`, `LAST`, `ABSOLUTE n`, `RELATIVE n`, `FORWARD`, `BACKWARD` |
| `CLOSE c` | |

| Error | SQLSTATE |
| --- | --- |
| Cursor is not open | `34000` |
| Cursor is already open | `42P03` |
| Moving back in a cursor declared `NO SCROLL` | `55000` |
| Assigning to a `CONSTANT`; `NULL` into a `NOT NULL` variable | `22005`; `22004` |
| Several rows in one `FETCH` (`FETCH 5 FROM c`) | `0A000` |

Cursors live inside one function call. A `refcursor` cannot be handed to the client: open a [cursor in SQL](sql-syntax-and-dml.md#cursors) for that.

## Raising and catching errors {#exceptions}

```sql Template: RAISE and EXCEPTION grammar
RAISE [ EXCEPTION ] 'text with %' [, expr, ...] [ USING option = expr, ... ];
RAISE condition_name [ USING ... ];   RAISE SQLSTATE '22023' [ USING ... ];   RAISE;
BEGIN ... EXCEPTION
  WHEN unique_violation OR SQLSTATE '23503' THEN ...
  WHEN OTHERS THEN ...
END;
```

| Item | Rule |
| --- | --- |
| `USING` options | `ERRCODE`, `MESSAGE`, `DETAIL`, `HINT`, `COLUMN`, `CONSTRAINT`, `DATATYPE`, `TABLE`, `SCHEMA` |
| Default SQLSTATE | `P0001` |
| `RAISE;` | Re-raises; outside a handler `0Z002` |
| `ASSERT cond [, message]` | `P0004` with your message, or `assertion failed` without one |
| `SQLSTATE`, `SQLERRM` | Available in a handler |
| Handler | Undoes the changes of its block, like a savepoint |
| `GET DIAGNOSTICS` | `ROW_COUNT`, `PG_CONTEXT` |
| `GET STACKED DIAGNOSTICS` | `RETURNED_SQLSTATE`, `MESSAGE_TEXT`, `PG_EXCEPTION_DETAIL`, `PG_EXCEPTION_HINT`, `PG_EXCEPTION_CONTEXT`, `CONSTRAINT_NAME`, `TABLE_NAME`, `COLUMN_NAME`, `SCHEMA_NAME`, `PG_DATATYPE_NAME` |

The client receives the severity, SQLSTATE and message, and also `DETAIL`, `HINT`, the context and the schema, table, column, type and constraint names when they are set: see [error fields](wire-protocol-and-troubleshooting.md#error-fields). Errors raised by the engine fill them too, so a handler can read `CONSTRAINT_NAME` after a `unique_violation`.

```sql
CREATE FUNCTION why(new_id int) RETURNS text LANGUAGE plpgsql AS $$
DECLARE c text; d text;
BEGIN
  INSERT INTO acct VALUES (new_id, 0);
  RETURN 'created';
EXCEPTION WHEN unique_violation THEN
  GET STACKED DIAGNOSTICS c = CONSTRAINT_NAME, d = PG_EXCEPTION_DETAIL;
  RETURN c || ': ' || d;
END $$;
SELECT why(1);  -- => acct_pkey: Key (id)=(1) already exists.
```

```sql
CREATE FUNCTION add_acct(new_id int) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO acct VALUES (new_id, 0);
  RETURN 'created';
EXCEPTION WHEN unique_violation THEN
  RETURN 'exists ' || SQLSTATE;
END $$;
SELECT add_acct(3);                                -- => created
SELECT add_acct(3);                                -- => exists 23505
DO $$ BEGIN RAISE EXCEPTION 'no %', 1 USING ERRCODE = '22023'; END $$;  -- ERROR 22023
CREATE FUNCTION no_commit() RETURNS void LANGUAGE plpgsql AS $$ BEGIN COMMIT; END $$;
SELECT no_commit();                                -- ERROR 2D000
DO $$ BEGIN COMMIT; END $$;                        -- Works outside a transaction block
DO $$ BEGIN ASSERT false, 'must not happen'; END $$;  -- ERROR P0004
```

### Condition names {#condition-names}

The 93 names accepted by `WHEN` and `RAISE`. An unlisted condition can still be written as `SQLSTATE 'xxxxx'`.

| Class | Names |
| --- | --- |
| `02` | `no_data` 02000 |
| `08` | `connection_exception` 08000 |
| `09` | `triggered_action_exception` 09000 |
| `0A` | `feature_not_supported` 0A000 |
| `20` | `case_not_found` 20000 |
| `21` | `cardinality_violation` 21000 |
| `22` | `data_exception` 22000, `string_data_right_truncation` 22001, `numeric_value_out_of_range` 22003, `null_value_not_allowed` 22004, `invalid_datetime_format` 22007, `datetime_field_overflow` 22008, `division_by_zero` 22012, `invalid_regular_expression` 2201B, `invalid_parameter_value` 22023, `array_subscript_error` 2202E, `invalid_text_representation` 22P02, `untranslatable_character` 22P05 |
| `23` | `integrity_constraint_violation` 23000, `restrict_violation` 23001, `not_null_violation` 23502, `foreign_key_violation` 23503, `unique_violation` 23505, `check_violation` 23514, `exclusion_violation` 23P01 |
| `25` | `invalid_transaction_state` 25000, `active_sql_transaction` 25001, `read_only_sql_transaction` 25006, `no_active_sql_transaction` 25P01, `in_failed_sql_transaction` 25P02 |
| `27` | `triggered_data_change_violation` 27000 |
| `28` | `invalid_authorization_specification` 28000 |
| `2B` | `dependent_objects_still_exist` 2BP01 |
| `2D` | `invalid_transaction_termination` 2D000 |
| `2F` | `sql_routine_exception` 2F000 |
| `38` | `external_routine_exception` 38000 |
| `3B` | `savepoint_exception` 3B000 |
| `3D` | `invalid_catalog_name` 3D000 |
| `3F` | `invalid_schema_name` 3F000 |
| `40` | `transaction_rollback` 40000, `serialization_failure` 40001, `deadlock_detected` 40P01 |
| `42` | `syntax_error_or_access_rule_violation` 42000, `insufficient_privilege` 42501, `syntax_error` 42601, `invalid_name` 42602, `duplicate_column` 42701, `ambiguous_column` 42702, `undefined_column` 42703, `undefined_object` 42704, `duplicate_object` 42710, `duplicate_alias` 42712, `duplicate_function` 42723, `ambiguous_function` 42725, `grouping_error` 42803, `datatype_mismatch` 42804, `wrong_object_type` 42809, `invalid_foreign_key` 42830, `cannot_coerce` 42846, `undefined_function` 42883, `generated_always` 428C9, `undefined_table` 42P01, `undefined_parameter` 42P02, `duplicate_database` 42P04, `duplicate_schema` 42P06, `duplicate_table` 42P07, `invalid_column_reference` 42P10, `invalid_function_definition` 42P13, `invalid_table_definition` 42P16, `invalid_object_definition` 42P17 |
| `44` | `with_check_option_violation` 44000 |
| `53` | `insufficient_resources` 53000, `disk_full` 53100, `out_of_memory` 53200 |
| `54` | `program_limit_exceeded` 54000, `statement_too_complex` 54001 |
| `55` | `object_not_in_prerequisite_state` 55000, `object_in_use` 55006, `lock_not_available` 55P03 |
| `57` | `operator_intervention` 57000, `query_canceled` 57014 |
| `58` | `system_error` 58000, `io_error` 58030, `undefined_file` 58P01, `duplicate_file` 58P02 |
| `P0` | `plpgsql_error` P0000, `raise_exception` P0001, `no_data_found` P0002, `too_many_rows` P0003, `assert_failure` P0004 |
| `XX` | `internal_error` XX000, `data_corrupted` XX001, `index_corrupted` XX002 |

## Triggers {#triggers}

```sql Template: CREATE TRIGGER grammar
CREATE [ OR REPLACE ] TRIGGER name { BEFORE | AFTER | INSTEAD OF }
  { INSERT | UPDATE [ OF col, ... ] | DELETE | TRUNCATE } [ OR ... ] ON { table | view }
  [ REFERENCING { OLD | NEW } TABLE [ AS ] name ... ]
  [ FOR EACH { ROW | STATEMENT } ] [ WHEN ( condition ) ]
  EXECUTE { FUNCTION | PROCEDURE } function ( 'arg', ... )
CREATE CONSTRAINT TRIGGER name AFTER event ON table
  [ DEFERRABLE [ INITIALLY { IMMEDIATE | DEFERRED } ] ] FOR EACH ROW [ WHEN (...) ] EXECUTE FUNCTION f()
```

| Variable | Content |
| --- | --- |
| `NEW`, `OLD` | Row records; `NULL` when the event has none |
| `TG_OP` | `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE` |
| `TG_WHEN`, `TG_LEVEL` | `BEFORE`, `AFTER`, or `INSTEAD OF`; `ROW` or `STATEMENT` |
| `TG_NAME`, `TG_TABLE_NAME`, `TG_RELNAME`, `TG_TABLE_SCHEMA`, `TG_RELID` | Names and the table OID |
| `TG_NARGS`, `TG_ARGV[0]`, ... | Arguments as text, counted from 0 |

| Rule | Detail |
| --- | --- |
| Return value of `BEFORE ... FOR EACH ROW` | `NEW`, changed or not, goes on; `NULL` skips the row; for `DELETE` return `OLD` |
| Return value of the others | Ignored; return `NULL` |
| Order | By trigger name, `BEFORE` first |
| Function return type | Must be `trigger` (`42P17`); calling it directly is `0A000` |
| `WHEN` | May use `OLD` and `NEW`, no subquery (`0A000`) |
| `INSTEAD OF` on views | Supported (`FOR EACH ROW` on `INSERT`/`UPDATE`/`DELETE` views) |
| `REFERENCING OLD/NEW TABLE` transition tables | Supported on `AFTER` triggers, also of partitioned tables and for rows that `ON DELETE CASCADE` removes. Only the trigger itself sees them |
| `FOR EACH ROW` on a partitioned table | Supported (propagated to existing and future `ATTACH`ed partitions; `DETACH` detaches cleanly) |
| `TRUNCATE ... FOR EACH ROW` | `0A000` |
| A `BEFORE` trigger that changes the same row by itself | `27000` |
| Trigger exists | `42710`; use `OR REPLACE` |
| Turn off and on | `ALTER TABLE t { DISABLE \| ENABLE } TRIGGER { name \| ALL \| USER }` |

```sql
CREATE TABLE note (id int PRIMARY KEY, body text, changed int NOT NULL DEFAULT 0);
CREATE TABLE note_log (op text, id int);
CREATE FUNCTION note_bump() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN NEW.changed := OLD.changed + 1; RETURN NEW; END $$;
CREATE FUNCTION note_audit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN INSERT INTO note_log VALUES (TG_OP, coalesce(NEW.id, OLD.id)); RETURN NULL; END $$;
CREATE TRIGGER bump BEFORE UPDATE OF body ON note
  FOR EACH ROW WHEN (OLD.body IS DISTINCT FROM NEW.body) EXECUTE FUNCTION note_bump();
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON note
  FOR EACH ROW EXECUTE FUNCTION note_audit();
INSERT INTO note VALUES (1, 'a');
UPDATE note SET body = 'b' WHERE id = 1 RETURNING changed;  -- => 1
DELETE FROM note;
SELECT string_agg(op, ',') FROM note_log;                   -- => INSERT,UPDATE,DELETE
```

## Limits {#limits}

All fail with `54000`.

| Limit | Value |
| --- | --- |
| Functions and triggers calling one another | 32 deep |
| PL/pgSQL statements run by one SQL statement | 500,000 |
| Nested blocks | 64 |
| Arguments of one function | 100 |

The statement limit makes long loops fail: `LOOP` over a million rows is not possible. Use one set-based `UPDATE` or `INSERT ... SELECT`.
