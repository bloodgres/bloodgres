---
title: Types and operators
description: Every Bloodgres data type with OID, array OID, wire formats, literals and limits, plus every operator, vector distance, interval rule and time zone name.
canonical_url: https://bloodgres.github.io/bloodgres/docs/types-and-operators.md
order: 3
applies_to: Bloodgres engine 0.7.0 (Phases 0-18); all targets (native, WASM, C ABI)
scope: Data types, OIDs, text and binary encodings, casts, literal formats, operators by type, vector distances, time zones, missing types and operators
related: [functions-and-aggregates.md](functions-and-aggregates.md), [ddl-and-schema.md](ddl-and-schema.md), [sql-syntax-and-dml.md](sql-syntax-and-dml.md), [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md)
sources: blood/pkg/bloodgres/src/types.blood, blood/pkg/bloodgres/src/expr.blood, blood/pkg/bloodgres/src/vm.blood, blood/pkg/bloodgres/src/numeric_json_fts.blood, blood/pkg/bloodgres/src/temporal_regex.blood, blood/pkg/bloodgres/src/range_net10.blood
---

# Types and operators

## Type table {#type-table}

"Array OID" is the OID a result column reports for `type[]`. "Binary" describes wire format 1.

| Type | Aliases | OID | Array OID | Binary format |
| --- | --- | --- | --- | --- |
| `boolean` | `bool` | 16 | 1000 | 1 byte, 0 or 1 |
| `bytea` | | 17 | 1001 | Raw bytes |
| `"char"` | | 18 | 1002 | 1 byte |
| `name` | | 19 | 1003 | UTF-8 text |
| `bigint` | `int8`, `bigserial` | 20 | 1016 | int64 big-endian |
| `smallint` | `int2`, `smallserial` | 21 | 1005 | int16 big-endian |
| `integer` | `int`, `int4`, `serial` | 23 | 1007 | int32 big-endian |
| `text` | `regconfig`, `regdictionary` | 25 | 1009 | UTF-8 text |
| `char(n)` | `character(n)`, `bpchar` | 1042 | 1014 | UTF-8 text, padded with spaces to `n` |
| `oid` | | 26 | 1028 | uint32 big-endian |
| `regproc`, `regclass`, `regtype` | | 24, 2205, 2206 | 1008, 2210, 2211 | uint32 big-endian |
| `tid` | `ctid` hidden column | 27 | 1010 | 6 bytes `(block, offset)` |
| `json` | | 114 | 199 | UTF-8 text |
| `point` | | 600 | 1017 | Two float8 `(x, y)` |
| `lseg` | | 601 | 1018 | Four float8 |
| `path` | | 602 | 1019 | Closed flag + count + points |
| `box` | | 603 | 1020 | Four float8 `(x1, y1, x2, y2)` |
| `polygon` | | 604 | 1027 | Count + points |
| `line` | | 628 | 629 | Three float8 `{A, B, C}` |
| `cidr` | | 650 | 651 | PostgreSQL inet layout |
| `real` | `float4` | 700 | 1021 | IEEE 754 single |
| `double precision` | `float8` | 701 | 1022 | IEEE 754 double |
| `circle` | | 718 | 719 | Center `(x, y)` + radius (three float8) |
| `macaddr8` | | 774 | 775 | 8 raw bytes |
| `money` | | 790 | 791 | int64 cents big-endian |
| `macaddr` | | 829 | 1040 | 6 raw bytes |
| `inet` | | 869 | 1041 | PostgreSQL inet layout |
| `varchar(n)` | `character varying` | 1043 | 1015 | UTF-8 text |
| `date` | | 1082 | 1182 | int32 days since 2000-01-01 |
| `time` | `time without time zone` | 1083 | 1183 | int64 microseconds since midnight |
| `timetz` | `time with time zone` | 1266 | 1270 | int64 microseconds, then int32 seconds **west** of UTC |
| `timestamp` | `timestamp without time zone` | 1114 | 1115 | int64 microseconds since 2000-01-01 |
| `timestamptz` | `timestamp with time zone` | 1184 | 1185 | int64 microseconds since 2000-01-01 UTC |
| `interval` | | 1186 | 1187 | int64 microseconds, int32 days, int32 months |
| `bit(n)` | | 1560 | 1561 | int32 bit length + packed bytes |
| `varbit(n)` | `bit varying` | 1562 | 1563 | int32 bit length + packed bytes |
| `numeric` | `decimal` | 1700 | 1231 | PostgreSQL base-10000 digits; `NaN` and infinities cannot be sent in binary |
| `uuid` | | 2950 | 2951 | 16 bytes |
| `tsvector` | | 3614 | None | UTF-8 text |
| `tsquery` | | 3615 | None | UTF-8 text |
| `jsonb` | | 3802 | 3807 | Byte `01`, then JSON text |
| `int4range` | | 3904 | 3905 | PostgreSQL range layout |
| `numrange` | | 3906 | 3907 | PostgreSQL range layout |
| `tsrange` | | 3908 | 3909 | PostgreSQL range layout |
| `tstzrange` | | 3910 | 3911 | PostgreSQL range layout |
| `daterange` | | 3912 | 3913 | PostgreSQL range layout |
| `int8range` | | 3926 | 3927 | PostgreSQL range layout |
| `int4multirange` .. `int8multirange` | `nummultirange`, `tsmultirange`, `tstzmultirange`, `datemultirange` | 4451, 4532–4536 | 6150–6157 | PostgreSQL multirange layout |
| `vector(n)` | | 16385 | None | uint16 dimensions, uint16 zero, then float32 big-endian each |
| `citext` | Case-insensitive text (`CREATE EXTENSION citext`) | 16386 | 16387 | UTF-8 text (Unicode case-insensitive comparisons) |
| `hstore` | Key-value store (`CREATE EXTENSION hstore`) | 16400 | 16401 | PostgreSQL hstore binary layout |
| `ltree` | Label tree (`CREATE EXTENSION ltree`) | 16402 | 16403 | Version byte 1 + UTF-8 path |
| `lquery` | Label query (`CREATE EXTENSION ltree`) | 16404 | 16405 | Version byte 1 + UTF-8 query |
| `ltxtquery` | Label full-text query (`CREATE EXTENSION ltree`); the `@` operator does not exist | 16406 | 16407 | Version byte 1 + UTF-8 query |
| Enum, composite, domain & custom range types | | Assigned at creation, 20000 and up | Supported | Text / PostgreSQL wire layout |

Result columns that hold text types report format 1 but carry the same bytes as format 0. `query_to_xml` returns OID 142; `xml` cannot be declared as a type.

`pg_type` lists the array types and `typarray` points to them, so a driver can look them up. Types with "None" in the array column have `typarray` 0: `type[]` fails with `0A000`, and `ARRAY[...]` of such values is a `text[]` (OID 1009). A column of `char(n)[]` or `"char"[]` fails with `0A000` too. **`vector` appears in `pg_type` only after `CREATE EXTENSION vector`**, although the type works before that: run it when a driver looks up types, such as `asyncpg` or `sqlx`.

### Types that do not exist {#missing-types}

Using one fails with `42704`.

| Missing type | Use instead |
| --- | --- |
| `xml` | `text` |
| `pg_lsn` | `text`, as returned by the WAL functions |
| `jsonpath` | Text argument to `jsonb_path_query_array` |
| `regnamespace` as a column type | `oid`. `'public'::regnamespace` works in a cast |
| `xid`, `cid`, `refcursor`, `txid_snapshot` as column types | `bigint`, `text` |
| `regrole` | Works as a column type, but holds the OID number only: a role name fails with `22P02`. Join `pg_roles` |
| `float`, `float(n)`, `dec`, `national character` in a column | `float8`, `real`, `numeric`, `varchar`. `::float` works in a cast |

## Limits and lengths {#typmod}

| Type | Limit | Error |
| --- | --- | --- |
| Integers | Range of the width | `22003` |
| `numeric(p, s)` | `p` 1 to 1000, `s` -1000 to 1000 | `22023` in the declaration, `22003` for a value |
| `numeric` | 131,072 digits before and 16,383 after the point | `22003` |
| `varchar(n)`, `char(n)` | `n` 1 to 10,485,760, counted in characters | `22023` in the declaration, `22001` for a value |
| `vector(n)` | `n` 1 to 16,000 | `22023` in the declaration, `22P02` for a value |
| `date` | 4713 BC to 5874897; `timestamp`: 4713 BC to 294276 | `22008` |
| `json` and `jsonb` nesting | 64 levels | `54001` |
| A `tsvector` lexeme | 2,046 bytes | `54000` |
| One stored value after decompression | 64 MiB | `54000` |

Where a length is enforced:

| Form | Applied? |
| --- | --- |
| Column `varchar(3)`, `char(3)`, `numeric(5,2)`, `vector(3)` | Yes, on every write. Extra trailing spaces are cut without an error |
| `x::numeric(5,2)` | Yes, rounds |
| `x::varchar(3)`, `x::char(3)` | Yes, cuts without an error, as in PostgreSQL |
| `timestamp(3)`, `timestamptz(0)`, `interval(3)`, `time(0)`, `timetz(2)` | Yes, rounds |
| `name` | Cut at 63 bytes |

`char(n)` is padded with spaces to `n` characters when it is stored and shown. Trailing spaces do not count in comparisons, `GROUP BY`, `DISTINCT`, unique indexes and `length`, and `||` or a cast to `text` removes them, as in PostgreSQL.

**From version 0.6.2 and older:** `char(n)` columns made there are of type `"char"` (OID 18) and hold text without padding. They go on working as before. `ALTER TABLE t ALTER COLUMN c TYPE char(3)` turns one into the real `char(n)`; do it once after the update.

`citext` (OID 16386) compares **case-insensitively** with Unicode case folding across `=`, `<`, `LIKE`, `~`, unique indexes, and hash joins.

## Literals and text formats {#literals}

| Type | Accepted input | Output | Rejected |
| --- | --- | --- | --- |
| `boolean` | `true`, `false`, `yes`, `no`, `on`, `off`, `1`, `0` and the beginnings of these words, in any case, spaces around | `t`, `f`; as text `true`, `false` | Others, and `o`: `22P02` |
| Integers | Digits, sign, spaces around | Digits | `1e3`, `1_000` as strings, empty: `22P02` |
| `numeric` | Digits, exponent, `NaN`, `Infinity` | Keeps the scale: `1.50` | `22P02` |
| `real` | As `numeric`, plus `inf` | As PostgreSQL: `1`, `1.5`, `1e+20`, `1e-07`, `Infinity` | `22P02`; too large or too near to 0: `22003` |
| `double precision` | As `numeric`, plus `inf` | Shortest form, always with a point or exponent: `1.0`, `1e20`, `1e-7`; `Infinity`, `-Infinity`, `NaN` | `22P02`; out of range: `22003` |
| `bytea` | `\xDEADBEEF`, or text with `\001` octal escapes | `\xdeadbeef`; with `SET bytea_output = 'escape'` text with octal escapes | Bad hex: `22023` |
| `uuid` | 32 hex digits in any case, with a hyphen allowed after each group of four | Lower case, `8-4-4-4-12` | Braces: `22P02` |
| `json` | Any valid JSON | Exactly as given | `22P02` |
| `jsonb` | Any valid JSON | Sorted keys, last duplicate wins, `{"a": 1}` | `22P02` |
| `date` | ISO 8601, `20260131`, `2026-1-5`, `Jan 5 2026`, `01/31/2026` (order of `DateStyle`), `BC`, `infinity` | `2026-01-31` | `today`, `tomorrow`, `yesterday`: `22007` |
| `time`, `timetz` | `HH:MM[:SS[.ffffff]]` up to `24:00`, `AM`, `PM`; `timetz` with an offset or a zone | `03:04:05.678`, `03:04:05+02` | Bad syntax: `22007`; hour above 24: `22008` |
| `timestamp`, `timestamptz` | Date and time as above, for `timestamptz` with `Z`, `+HH[:MM]`, `EST` or `America/New_York`. `timestamp` leaves a zone out of account, as in PostgreSQL | `2026-01-02 03:04:00`, `2026-01-02 01:04:00+00` in the zone of the session | `now`, `today`, `epoch`: `22007` |
| `interval` | `1 day 2 hours`, `01:02:03`, `P1Y2M3DT4H`, `1.5 months`, `... ago`; a bare number is seconds | `1 year 2 mons 3 days 04:05:06` | `22P02` |
| Arrays | `{1,2,NULL}`, `{"a b",c}`, `{{1,2},{3,4}}`, `ARRAY[1,2]` | `{1,2,NULL}`, `{{1,2},{3,4}}` | Jagged dimensions: `22P02`. Explicit bounds, `[2:4]={a,b,c}`: `0A000` |
| Ranges | `[1,5)`, `(1,5]`, `[,5)`, `empty` | Discrete ranges become `[a,b)` | Lower above upper: `22000` |
| `inet` | `10.0.0.1`, `10.0.0.1/8`, `::1` | Same | `22P02` |
| `cidr` | `10.0.0.0/8` | Same | Host bits set: `22P02` |
| `vector` | `[1,2,3]` | As pgvector: `[1,2,3]`, `[1.5,1e+20,1e-07]` | `[]`, `NaN`, infinity, wrong dimension: `22P02` |
| `tsvector`, `tsquery` | `a:1 b:2`, `a & (b \| !c) <-> d:*` | `'a':1 'b':2` | Malformed text is **not** reported: `'a &'::tsquery` is accepted. Use `to_tsquery`, `websearch_to_tsquery` |
| `regclass` | Table name | `'t'::regclass` shows **the OID number**; `tableoid::regclass`, `oid::regclass` and `'t'::regclass::text` show the name | Unknown table: `42P01` |
| `regtype` | Type name or number | The name, as `format_type` gives it | Unknown type: `42704` |
| `regproc`, `regprocedure` | Any text, **not checked** | The same text; `oid::regproc` shows the function name | Use `to_regprocedure` to check |

**DO NOT** compare the text of a `double precision` with PostgreSQL output: Bloodgres writes `1.0` where PostgreSQL writes `1`, and `1e20` where it writes `1e+20`. `real` and `vector` have the same text in both.

```sql
SELECT '1_0'::int;                       -- ERROR 22P02
SELECT 'yes'::bool, 'off'::bool;         -- => t|f
SELECT 'ab'::char(4) = 'ab', 'ab'::char(4) || '|';  -- => t|ab|
SELECT '{"b":1, "a":1.10}'::jsonb;       -- => {"a": 1.10, "b": 1}
SELECT '2026-01-02 03:04+02'::timestamptz;  -- => 2026-01-02 01:04:00+00
SELECT 'abcdef'::varchar(3);             -- => abc
SELECT 1.239::numeric(5,2);              -- => 1.24
SELECT '[1,5]'::int4range;               -- => [1,6)
SELECT '[1,2,3]'::vector;                -- => [1,2,3]
SELECT 1::float8, 1::float4;             -- => 1.0|1
CREATE EXTENSION citext;
SELECT 'A'::citext = 'a'::citext;        -- => t
SELECT '$12.34'::money + '$0.66'::money; -- => $13.00
```

## Casts and result types {#casts}

| Rule | Detail |
| --- | --- |
| Syntax | `x::type`, `CAST(x AS type)`, optional `pg_catalog.` prefix |
| Unknown literal next to a typed value | Takes that type: `id = '5'` works, `id = 'a'` fails with `22P02` |
| `numeric` or float to integer | Rounds half away from zero: `2.5` becomes `3` for floats too |
| Integer literal | `SELECT 1` returns OID 20, not 23, although `pg_typeof(1)` says `integer` |
| `ARRAY[1, 2]` | `bigint[]`; write `ARRAY[1, 2]::int[]` for `int[]` |
| `int2 + int2`, `int4 + int8` | `int4`, `int8` |
| Integer with `numeric` / with a float | `numeric` / `float8` |
| `float4 + float4` | `float8` |
| Integer to boolean | `1::bool` works; `1.0::bool` is `22P02` |
| Boolean with a number | `1 = true` fails with `42883`, as in PostgreSQL |
| Impossible cast, such as `vector` to `float4[]` | `22P02`; PostgreSQL uses `42846` |

`SELECT` results of unnamed expressions are called `?column?`, except function calls and casts, which take a name from the function.

## Numeric operators {#numeric-operators}

| Operator | Notes |
| --- | --- |
| `+`, `-`, `*`, unary `+`, `-` | Overflow: `22003` |
| `/` | Integers truncate toward zero. Zero divisor: `22012`, floats included |
| `%` | Sign of the dividend; zero divisor `22012` |
| `=`, `<>`, `!=`, `<`, `<=`, `>`, `>=` | All numeric types mix |
| `^`, `\|/`, `@` | Rejected `42601`. Use `power(a, b)`, `power(x, 0.5)`, `abs(x)` |
| `&`, `\|`, `#`, `<<`, `>>` on integers | Bitwise AND, OR, XOR and shifts; the result has the wider type of the two, and of a shift that of the left side |
| `~x` on integers | Bitwise NOT: `~1` is `-2` |

```sql
SELECT 7 / 2, -7 / 2, -7 % 3;   -- => 3|-3|-1
SELECT 1.0 / 3;                 -- => 0.33333333333333333333
SELECT 1 / 0;                   -- ERROR 22012
SELECT 2 ^ 3;                   -- ERROR 42601
SELECT 6 & 3, 6 | 3, 6 # 3, 1 << 4;  -- => 2|7|5|16
SELECT ~1;                      -- => -2
SELECT 1 = true;                -- ERROR 42883
SELECT 2.5::float8::int;        -- => 3
```

## Text and bytea operators {#text-operators}

| Operator | Meaning |
| --- | --- |
| `\|\|` | Concatenation; `NULL` makes the result `NULL`. Other types are converted to text |
| `LIKE`, `NOT LIKE`, `ILIKE`, `NOT ILIKE` | With optional `ESCAPE 'c'`, and with `ANY` and `ALL`. The operator spellings `~~` and `!~~` are `42883`, `~~*` is `42601` |
| `~`, `~*`, `!~`, `!~*` | Regular expressions; see [regex support](functions-and-aggregates.md#regex) |
| `%` | Trigram similarity of at least `pg_trgm.similarity_threshold` (0.3) |
| Comparison, `ORDER BY` | In the order of `en_US.UTF-8`, as PostgreSQL with that locale: `'Z' < 'a'` is false, and `a`, `A`, `b`, `Z` is the order. `COLLATE "C"` or `"POSIX"` compares by UTF-8 bytes: `'Z' < 'a' COLLATE "C"` is true |

A column declared `COLLATE "C"` keeps that order in comparisons, indexes and `ORDER BY`. **One exception:** in `SELECT * FROM t ORDER BY col` the column's own collation is ignored. Write `ORDER BY t.col`, name the columns, or repeat `COLLATE "C"`.

**bytea:** `||` joins bytes, and comparison is byte by byte. `length`, `substring`, `btrim`, `ltrim`, `rtrim`, `md5`, `encode`, `get_byte`, `set_byte` and `string_agg` work on the bytes as well. A quoted literal next to a `bytea` is `bytea`.

```sql
SELECT 'Z' < 'a', 'Z' < 'a' COLLATE "C";   -- => f|t
SELECT v FROM (VALUES ('Z'), ('a'), ('A'), ('b')) t(v) ORDER BY v;  -- => a / A / b / Z
SELECT v FROM (VALUES ('Z'), ('a'), ('A'), ('b')) t(v) ORDER BY v COLLATE "C";  -- => A / Z / a / b
SELECT 'a' ~~ 'a';                         -- ERROR 42883
SELECT 'abc' LIKE ANY (ARRAY['a%', 'x']);  -- => t
SELECT '\x01'::bytea || '\x02', length('\x0102'::bytea);  -- => \x0102|2
```

## Date and time operators {#datetime-operators}

| Expression | Result |
| --- | --- |
| `date + int`, `date - int` | `date` |
| `date - date` | `int4` days |
| `date + interval`, `date + time` | `timestamp` |
| `timestamp - timestamp` | `interval` of days and time |
| `timestamp + int` | Rejected `42883`. Write `+ interval '1 day'` |
| `timestamp`, `timestamptz`, `time` `+` or `-` `interval` | Same type; a month step stops at the last day of the month |
| `time - time` | `interval` |
| `interval + interval`, `interval * n`, `interval / n`, `-interval` | `interval` |
| `interval` comparison | 1 month = 30 days, 1 day = 24 hours |
| `x AT TIME ZONE zone`, `x AT LOCAL` | `timestamptz` to `timestamp` and back; `time` and `timetz` give `timetz` |
| `infinity - infinity`, `date 'infinity' - date` | `22008` |

```sql
SELECT date '2026-01-31' + interval '1 month';           -- => 2026-02-28 00:00:00
SELECT date '2026-01-31' - date '2026-01-01';            -- => 30
SELECT timestamptz '2026-01-01 00:00Z' - timestamptz '2025-12-30 12:00Z';  -- => 1 day 12:00:00
SELECT interval '1 day' * 1.5;                           -- => 1 day 12:00:00
SELECT interval '1 month' = interval '30 days';          -- => t
SELECT 'today'::date;                                    -- ERROR 22007
SELECT timestamp '2026-01-01' + 1;                       -- ERROR 42883
SELECT time '10:00' - time '09:00';                      -- => 01:00:00
SELECT timetz '12:00+00' AT TIME ZONE 'Asia/Tokyo';      -- => 21:00:00+09
```

## Time zones {#time-zones}

`SET timezone = 'America/New_York'` holds for the session, as in PostgreSQL: for the text of `timestamptz`, literals without an offset, casts between `timestamptz` and `timestamp`, `date` or `time`, `current_date`, `localtimestamp`, `to_char`, `extract`, `date_trunc` and `age`. The default is `UTC`. An unknown zone fails with `22023`, and `SET time_zone` with `42704`.

| Zone argument | Meaning |
| --- | --- |
| A name such as `Europe/London`, in any case | Offset with daylight saving rules. Every name of PostgreSQL's `pg_timezone_names` except `Factory` |
| An abbreviation such as `EST`, `CEST` | Fixed offset |
| `'+02'`, `'-03:30'`, `'UTC+3'` | POSIX sign: `'+02'` is two hours **west**, so it subtracts, as in PostgreSQL |
| `interval '-3 hours'` | ISO sign: minus is west |
| Anything else | `22023` |

**Different from PostgreSQL:** each zone has the offset and the daylight rule of today. The rule counts from the year it came into force, such as 1967 for the United States and 1981 for Europe; Brazil has its seasons of 2008 to 2019. Older changes are not known: `1970-07-01 12:00+00` in London gives `12:00`, where PostgreSQL gives `13:00`.

`pg_timezone_names` lists only 19 of the zones.

```sql
SELECT timestamptz '2026-07-01 12:00Z' AT TIME ZONE 'Europe/London';   -- => 2026-07-01 13:00:00
SELECT timestamp '2026-03-01 12:00' AT TIME ZONE 'America/New_York';   -- => 2026-03-01 17:00:00+00
SELECT timestamptz '2026-07-01 12:00Z' AT TIME ZONE '+02';             -- => 2026-07-01 10:00:00
SELECT timestamptz '2026-07-01 12:00Z' AT TIME ZONE 'Australia/Sydney';  -- => 2026-07-01 22:00:00
SELECT now() AT TIME ZONE 'Mars/Base';                                 -- ERROR 22023
SET timezone = 'America/New_York';
SELECT timestamptz '2026-07-01 12:00Z', '2026-01-01 00:00'::timestamptz;  -- => 2026-07-01 08:00:00-04|2026-01-01 00:00:00-05
RESET timezone;
```

## JSON operators {#json-operators}

| Operator | Types | Result |
| --- | --- | --- |
| `-> 'key'`, `-> n` | `json`, `jsonb` | Member or element; negative `n` counts from the end; missing gives `NULL` |
| `->> 'key'`, `->> n` | `json`, `jsonb` | Same as `text`; JSON `null` gives SQL `NULL` |
| `['key']['sub'][n]` | `jsonb` | Subscript; read only. `UPDATE ... SET j['a'] = ...` is `42601` |
| `@>`, `<@` | `jsonb` | Contains, is contained |
| `?`, `?\|`, `?&` | `jsonb` | Has key; any of `text[]`; all of `text[]` |
| `\|\|` | `jsonb` | Merge objects or join arrays |
| `- 'key'`, `- n`, `- text[]` | `jsonb` | Remove |
| `#>`, `#>>` | `json`, `jsonb` | Extract nested value / text at `text[]` path |
| `#-` | `jsonb` | Delete field or array element at `text[]` path |
| `@?`, `@@` | `jsonb` | Does the path find something; is its predicate true |

```sql
SELECT '{"a":{"b":[1,2]}}'::jsonb -> 'a' -> 'b' ->> 0;   -- => 1
SELECT '{"a":{"b":[1,2]}}'::jsonb #>> '{a,b,0}';         -- => 1
SELECT ('{"a":{"b":1}}'::jsonb)['a']['b'];               -- => 1
SELECT '{"a":1}'::jsonb || '{"b":2}';                    -- => {"a": 1, "b": 2}
SELECT '{"a":1,"b":2}'::jsonb - 'a';                     -- => {"b": 2}
SELECT '{"a":{"b":1,"c":2}}'::jsonb #- '{a,b}';          -- => {"a": {"c": 2}}
SELECT '{"a":1}'::jsonb ?| ARRAY['x', 'a'];              -- => t
```

## Array operators {#array-operators}

Arrays support 1D and multidimensional rectangular layouts and slicing (`a[1:2]`). Every dimension starts at 1: a literal with its own bounds, such as `[2:4]={a,b,c}`, fails with `0A000`.

| Operator | Meaning |
| --- | --- |
| `a[i]`, `a[i][j]`, `a[lo:hi]` | Element, nested element, or slice (`NULL` out of range); assigning to a single element is `42601` |
| `a \|\| b`, `a \|\| x`, `x \|\| a` | Join, append, prepend |
| `@>`, `<@`, `&&` | Contains, is contained, overlaps |
| `=`, `<>`, `<`, `<=`, `>`, `>=` | Element by element |
| `x op ANY (a)`, `x op ALL (a)` | Quantified comparison |

```sql
SELECT ARRAY[1,2] || 3, (ARRAY[10,20])[2], ARRAY[1,2] && ARRAY[2,3];  -- => {1,2,3}|20|t
SELECT 1 = ANY ('{1,2}'::int[]), 3 > ALL ('{1,2}'::int[]);            -- => t|t
SELECT (ARRAY[1,2,3])[1:2], ARRAY[[1,2],[3,4]][2][1];                 -- => {1,2}|3
```

## Range operators {#range-operators}

| Operator | Meaning |
| --- | --- |
| `@>`, `<@` | Range with element or range |
| `&&` | Overlaps |
| `<<`, `>>` | Entirely left, entirely right |
| `-\|-` | Adjacent |
| `+`, `*`, `-` | Union, intersection, difference. A result in two pieces: `22000` |
| Comparison | By lower, then upper bound |
| `&<`, `&>` | Does not extend to the right, does not extend to the left |

```sql
SELECT '[1,5)'::int4range &< '[2,9)'::int4range;      -- => t
SELECT '[1,3)'::int4range + '[2,6)'::int4range;       -- => [1,6)
```

## Network operators {#network-operators}

| Operator | Meaning |
| --- | --- |
| `<<`, `<<=` | Is inside; inside or equal |
| `>>`, `>>=` | Contains; contains or equal |
| `&&` | One contains the other |
| Comparison | By family, network, then prefix length |
| `inet + n`, `inet - n` | Rejected `42883` |

## Full-text operators {#fts-operators}

| Operator | Meaning |
| --- | --- |
| `tsvector @@ tsquery` | Matches |
| `tsvector \|\| tsvector` | Joins, shifting positions |
| `tsquery && tsquery`, `tsquery @> tsquery` | Rejected `42883` |
| `tsquery \|\| tsquery` | **Wrong result, no error.** Build one query string instead |

## Vector operators {#vector-operators}

| Operator | Distance | HNSW operator class |
| --- | --- | --- |
| `a <-> b` | Euclidean (L2) | `vector_l2_ops` |
| `a <=> b` | Cosine distance, 0 to 2; a zero vector gives 1 | `vector_cosine_ops` |
| `a <#> b` | Negative inner product | `vector_ip_ops` |
| `=`, `<`, ... | Comparison | |
| `<+>` (L1) | Rejected `42601` | |
| `a + b`, `a - b`, `a * b` | Rejected `42883` | |

All distances are `float8`. Different dimensions fail with `22P02`. The functions `cosine_distance`, `l2_distance`, `inner_product`, `vector_dims` and `vector_norm` are listed in `pg_proc` but fail with `42883` when called: use the operators. `avg(vector)` returns a meaningless `0.0`.

```sql
CREATE TABLE doc (id int PRIMARY KEY, emb vector(3));
INSERT INTO doc VALUES (1, '[1,0,0]'), (2, '[0,1,0]'), (3, '[1,1,0]');
SELECT id FROM doc ORDER BY emb <-> '[1,0.1,0]' LIMIT 2;                 -- => 1 / 3
SELECT 1 - (emb <=> '[1,0,0]') AS similarity FROM doc WHERE id = 1;      -- => 1.0
SELECT '[1,2]'::vector <#> '[3,4]';                                      -- => -11.0
INSERT INTO doc VALUES (4, '[1,2]');                                     -- ERROR 22P02
```
