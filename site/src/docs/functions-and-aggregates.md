---
title: Functions and aggregates
description: Complete inventory of the built-in Bloodgres functions, aggregates, window functions and set-returning functions, with return types, and the PostgreSQL functions that are absent.
canonical_url: https://bloodgres.github.io/bloodgres/docs/functions-and-aggregates.md
order: 4
applies_to: Bloodgres engine 0.7.0 (Phases 0-18); all targets (native, WASM, C ABI)
scope: Text, regex, math, date, JSON, array, range, network, full-text, trigram, vector, hash, XML, catalog, privilege, advisory and replication functions; aggregates; window functions; absent functions
related: [types-and-operators.md](types-and-operators.md), [sql-syntax-and-dml.md](sql-syntax-and-dml.md), [plpgsql-and-triggers.md](plpgsql-and-triggers.md), [replication-and-cdc.md](replication-and-cdc.md), [transactions-mvcc-and-locking.md](transactions-mvcc-and-locking.md)
sources: blood/pkg/bloodgres/src/pgdump_cat13.blood, blood/pkg/bloodgres/src/expr.blood, blood/pkg/bloodgres/src/vm.blood, blood/pkg/bloodgres/src/fns6b.blood, blood/pkg/bloodgres/src/fromfn.blood, blood/pkg/bloodgres/src/catalog_fns.blood, blood/pkg/bloodgres/src/numeric_json_fts.blood, blood/pkg/bloodgres/src/temporal_regex.blood, blood/pkg/bloodgres/src/range_net10.blood, blood/pkg/bloodgres/src/row6b.blood, blood/pkg/bloodgres/src/window6b.blood, blood/pkg/bloodgres/src/xml6b.blood
---

# Functions and aggregates

## Rules for every function {#rules}

| Rule | Detail |
| --- | --- |
| A function not on this page does not exist | `42883`. See [absent functions](#absent) for replacements |
| Wrong number of arguments | `42883`, message `function lower does not accept 2 arguments` |
| `NULL` argument | Gives `NULL`, except `coalesce`, `concat`, `concat_ws`, `format`, `num_nulls`, `num_nonnulls`, JSON builders and range constructors |
| Argument types | Loosely converted: `lower(5)` is `'5'`. Do not rely on a type error |
| Named arguments | Supported for `make_interval`, user functions, and procedures (`a => 1` or `a := 1`) |
| `pg_proc` | Lists user functions. **Built-in functions are not listed**, so do not probe for them there |
| Text built by one call | At most 16 MiB (`54000`) |

## Text {#text}

| Signature | Returns | Notes |
| --- | --- | --- |
| `lower(text)`, `upper(text)` | `text` | Unicode aware. `ß` stays `ß` |
| `length(text)`, `char_length(text)`, `character_length(text)` | `int4` | Characters; bytes of a `bytea`; `char(n)` without its padding |
| `octet_length(x)`, `bit_length(x)` | `int4` | Bytes and bits of text, `bytea` or a bit string |
| `substring(text, start [, count])`, `substr(...)`, `substring(text FROM n FOR m)` | `text`, `bytea` | Negative count: `22011`. The pattern form `substring(x FROM 'regex')` is `22P02` |
| `left(text, n)`, `right(text, n)` | `text` | Negative `n` drops from the other end |
| `trim([BOTH\|LEADING\|TRAILING] [chars FROM] text)` | `text` | |
| `btrim`, `ltrim`, `rtrim(text [, chars])` | `text`, `bytea` | Default: spaces. Whole characters, not bytes |
| `lpad(text, n [, fill])`, `rpad(text, n [, fill])` | `text` | Longer text is cut to `n` |
| `replace(text, from, to)` | `text` | |
| `repeat(text, n)` | `text` | |
| `strpos(text, part)` | `int4` | 1-based Unicode character offset, 0 when absent |
| `position(substring IN string)` | `int4` | SQL-standard 1-based Unicode character offset (0 when absent); supports text-family types, `citext`, `bit`/`varbit`, `\|\|`, arithmetic, casts, `CASE`, and subqueries. `pg_catalog.position(string, substring)` also works |
| `concat(any, ...)` | `text` | Skips `NULL` |
| `concat_ws(sep, any, ...)` | `text` | Skips `NULL` |
| `format(fmt, any, ...)` | `text` | `%s`, `%I`, `%L`, `%%`, `%2$s`, `%-5s`. Other letters or missing arguments: `22023` |
| `quote_literal(any)`, `quote_nullable(any)` | `text` | `quote_literal(5)` is `'5'`. For `NULL`, `quote_nullable` gives the text `NULL` |
| `quote_ident(text)` | `text` | Quotes only where they are needed: `abc`, `"a b"` |
| `md5(text)`, `md5(bytea)` | `text` | |
| `casefold(text)`, `unicode_assigned(text)` | `text`, `boolean` | As in PostgreSQL 18 |
| `to_hex(n)`, `to_oct(n)`, `to_bin(n)` | `text` | |
| `get_byte`, `set_byte`, `crc32`, `crc32c` of `bytea` | `int4`, `bytea`, `int8` | |
| `encode(bytea, fmt)`, `decode(text, fmt)` | `text`, `bytea` | Formats: `base64`, `hex`, `escape` |
| `convert_from(bytea, enc)`, `convert_to(text, enc)` | `text`, `bytea` | `UTF8`, `SQL_ASCII`, `LATIN1`, `WIN1252`. Bytes that are not text in the encoding: `22021`; other encodings: `0A000` |
| `unaccent([dictionary,] text)` | `text` | Removes accents; no extension needed |
| `similarity(text, text)` | `real` | Trigram similarity, 0 to 1 |

```sql
SELECT left('abc', -1), lpad('7', 3, '0'), strpos('abc', 'c');       -- => ab|007|3
SELECT concat('a', NULL, 1), concat_ws('-', 'a', NULL, 'b');          -- => a1|a-b
SELECT quote_literal('it''s'), quote_nullable(NULL::text);            -- => 'it''s'|NULL
SELECT array_upper(ARRAY[4,5], 1), array_upper(ARRAY[4,5], 2);        -- => 2|NULL
SELECT format('INSERT INTO %I VALUES (%L)', 'my table', 'it''s');     -- => INSERT INTO "my table" VALUES ('it''s')
SELECT unaccent('José Ação'), lower('ÁB'), length('é');               -- => Jose Acao|áb|1
SELECT position('b' IN 'abc'), position('é' IN 'aéb');                -- => 2|2
SELECT octet_length('é'), bit_length('é');                            -- => 2|16
SELECT split_part('a,b', ',', 1);                                     -- ERROR 42883
```

## Regular expressions {#regex}

Operators `~`, `~*`, `!~`, `!~*`, and one function:

`regexp_replace(text, pattern, replacement [, flags])` returns `text`. Flags: `g` every match, `i` ignore case, `c` case-sensitive, `n` or `m` newline-sensitive, `s` not newline-sensitive; others are `22023`. In the replacement, `\1` to `\9` are groups and `\&` is the whole match. **Without `g` only the first match is replaced.**

| Syntax | Status |
| --- | --- |
| `.` `*` `+` `?` `{m,n}` (up to 255), `*?` `+?` `??`, `\|`, `( )`, `(?: )`, `^`, `$` | Supported |
| `[a-z]`, `[^a]`, `[[:alpha:]]`, also `alnum`, `digit`, `xdigit`, `space`, `blank` (space/tab), `lower`, `upper`, `punct`, `cntrl`, `graph`, `print`, `ascii`, `word` | Supported |
| `\d \D \s \S \w \W`, `\m \M \y \Y`, `\A \Z`, `\a \b \e \f \n \r \t \v`, `\xH+`, `\uHHHH`, `\UHHHHHHHH`, `\cX`, octal escapes | Supported outside **and** inside `[...]` bracket expressions (PostgreSQL ARE rules; invalid escapes or class shorthands as range endpoints fail with `22023`) |
| `(?i)` and other option letters at the start | Supported |
| `\b` | Not a word boundary, as in PostgreSQL. Use `\y` |
| Lookaround `(?=`, `(?!`, `(?<=`, `(?<!`; back references `\1`–`\9` in the pattern | Supported (bounded backtracking engine with step budget) |
| Malformed pattern | `22023`; PostgreSQL uses `2201B` |

Plain patterns run in linear time; patterns with back references or lookarounds run in a bounded engine. A pattern over 64 KiB, nested deeper than 64 or needing over 20,000,000 steps fails with `54000`.

```sql
SELECT regexp_replace('John Smith', '(\w+) (\w+)', '\2, \1');  -- => Smith, John
SELECT regexp_replace('123.456-00', '[^0-9]', '', 'g');        -- => 12345600
SELECT 'ab' ~ '\yab\y', 'AB' ~* 'ab';                          -- => t|t
SELECT E'\t' ~ '[[:blank:]]', 'A' ~ '[\x41-\x5a]', '!' ~ '[[:graph:]]';  -- => t|t|t
SELECT 'aa' ~ '(a)\1', 'foobar' ~ 'foo(?=bar)';                -- => t|t
```

## Math {#math}

| Signature | Returns | Notes |
| --- | --- | --- |
| `abs(n)` | Same type | |
| `round(n)`, `round(n, digits)` | Same type | Half away from zero, floats included. Negative digits work |
| `trunc(n)`, `trunc(n, digits)` | Same type | |
| `ceil(n)`, `ceiling(n)`, `floor(n)` | Same type | |
| `power(a, b)`, `pow(a, b)` | `float8` | |
| `random()`, `random(min, max)`, `setseed(x)` | `float8`, type of `min`, `void` | |
| `gamma(x)`, `lgamma(x)` | `float8` | |
| `greatest(a, ...)`, `least(a, ...)` | Type of the first argument | Skips `NULL`. `greatest(1, 2.5)` holds `2.5` but is declared `int8`: cast the first argument |

`sqrt`, `ln`, `exp`, `log`, `mod`, `sign`, `pi` and trigonometry do not exist. Use `power(x, 0.5)` for a square root and `a % b` for `mod`.

## Conditional {#conditional}

| Signature | Returns |
| --- | --- |
| `coalesce(a, ...)` | First value that is not `NULL` |
| `nullif(a, b)` | `NULL` when equal, otherwise `a` |
| `num_nulls(a, ...)`, `num_nonnulls(a, ...)` | `int4` |

## Date and time {#datetime}

| Signature | Returns | Notes |
| --- | --- | --- |
| `now()`, `current_timestamp`, `transaction_timestamp()` | `timestamptz` | Start of the transaction |
| `statement_timestamp()`, `clock_timestamp()` | `timestamptz` | Start of the statement; actual time |
| `localtimestamp` | `timestamp` | In the zone of the session |
| `current_date` | `date` | In the zone of the session |
| `current_time`, `localtime` | `timetz`, `time` | In the zone of the session |
| `timezone(zone, x)`, `timezone(x)` | As `AT TIME ZONE`, `AT LOCAL` | |
| `extract(unit FROM x)` | `numeric` | See units below |
| `date_part(unit, x)` | `float8` | |
| `date_trunc(unit, x [, zone])` | `timestamp`, `timestamptz`, `interval` | A `date` gives `timestamptz` |
| `make_date(y, m, d)` | `date` | Impossible date: `22008` |
| `make_interval(years, months, weeks, days, hours, mins, secs)` | `interval` | Positional or `name => value` |
| `age(ts [, ts])` | `interval` | Calendar year/month/day difference (1-arg subtracts from midnight UTC today) |
| `to_timestamp(seconds)` | `timestamptz` | The text form `to_timestamp(text, format)` fails with `22P02` |
| `to_char(x, format)` | `text` | Dates, timestamps, intervals, **and numbers** (`9`, `0`, `.`, `,`, `FM`, `S`, `MI`, `PR`, `L`, `RN`, `EEEE`, etc.) |

Units for `extract` and `date_part`: `epoch`, `year`, `month`, `day`, `hour`, `minute`, `second`, `dow`, `isodow`, `doy`, `week`, `quarter`, `milliseconds`, `microseconds`, `century`, `decade`, `millennium`, `isoyear`, `julian`, `timezone`, `timezone_hour`, `timezone_minute`. Units for `date_trunc`: the same calendar units from `microseconds` to `millennium`, with `week` and `quarter`. Another unit fails with `22023`.

`to_char` patterns: `Y,YYY` `YYYY` `YYY` `YY` `Y` `IYYY` `MONTH` `Month` `month` `MON` `Mon` `mon` `MM` `IW` `WW` `W` `DAY` `Day` `day` `DY` `Dy` `dy` `DDD` `DD` `D` `ID` `Q` `CC` `J` `HH24` `HH12` `HH` `MI` `SS` `SSSS` `MS` `US` `FF1` to `FF6` `AM` `PM` `A.M.` `P.M.` (either case) `TZ` `TZH` `TZM` `OF`, the `FM` prefix, the `TH` suffix and `"quoted text"`. `RM`, `BC` and `AD`. Any other pattern is copied to the output or read as shorter patterns.

```sql
SELECT date_trunc('month', timestamp '2026-03-15 10:00');                    -- => 2026-03-01 00:00:00
SELECT extract(isodow FROM date '2026-01-04'), date_part('dow', date '2026-01-04');  -- => 7|0.0
SELECT to_char(timestamp '2026-03-05 14:07:09', 'YYYY-MM-DD HH24:MI:SS');    -- => 2026-03-05 14:07:09
SELECT to_char(date '2026-03-05', 'FMDay, DD FMMonth');                      -- => Thursday, 05 March
SELECT make_interval(days => 3, hours => 2);                                 -- => 3 days 02:00:00
SELECT date_trunc('day', timestamptz '2026-03-15 01:00Z', 'America/New_York');  -- => 2026-03-14 04:00:00+00
SELECT to_char(1234.5, '9999.99');                                           -- =>  1234.50
```

## JSON and JSONB {#json}

| Signature | Returns | Notes |
| --- | --- | --- |
| `to_jsonb(any)` | `jsonb` | A row alias gives an object |
| `row_to_json(row)` | `json` | A `FROM` alias (`SELECT row_to_json(t) FROM t`), a composite value or `ROW(...)`, whose fields are `f1`, `f2`, … The second argument (line feeds) is `0A000` |
| `jsonb_build_object(k, v, ...)`, `json_build_object(...)` | `jsonb` | Odd argument count: `22023`. The `json_` form also returns `jsonb` |
| `jsonb_build_array(any, ...)`, `json_build_array(...)` | `jsonb` | |
| `jsonb_set(doc, path, value [, create_missing])` | `jsonb` | `path` as `'{a,b,0}'` |
| `jsonb_typeof(jsonb)`, `json_typeof(json)` | `text` | |
| `jsonb_array_length(jsonb)` | `int4` | Not an array: `22023` |
| `jsonb_exists(jsonb, key)` | `boolean` | Same as `?`; useful when a driver takes `?` as a placeholder |
| `jsonb_extract_path(doc, key, ...)`, `json_extract_path(...)` | `jsonb`, `json` | Same as `#>` |
| `jsonb_extract_path_text(doc, key, ...)`, `json_extract_path_text(...)` | `text` | Same as `#>>` |
| `jsonb_path_exists`, `jsonb_path_match`, `jsonb_path_query_array`, `jsonb_path_query_first` `(jsonb, path [, vars [, silent]])` | `boolean`, `jsonb` | See below |
| `jsonb_path_query(jsonb, path [, vars [, silent]])` | Set of `jsonb` | [Set-returning functions](#set-returning) |
| `JSON_VALUE(doc, path [PASSING ...] [RETURNING type] [... ON EMPTY] [... ON ERROR])` | `text` or the type | One scalar |
| `JSON_QUERY(doc, path ... [WITH WRAPPER] [OMIT QUOTES])`, `JSON_EXISTS(doc, path)` | `jsonb`, `boolean` | |
| `JSON_TABLE(doc, path COLUMNS (...))` | Rows | In `FROM`; with `FOR ORDINALITY`, `EXISTS`, `NESTED PATH` |
| `(jsonb_populate_record(NULL::table, doc)).*`, `(json_populate_record(NULL::table, doc)).*` | Columns of the table | Only in this exact form, in the select list |
| `jsonb_array_elements`, `json_array_elements`, `..._text` | Set | [Set-returning functions](#set-returning) |

Path language: `$`, `.key`, `."key"`, `.*`, `[*]`, `[0]`, `[last]`, `[0 to 2]` `lax` and `strict`, filters `? (@.a > 1 && ...)`, arithmetic, variables `$x`, and methods such as `.size()`, `.type()`, `.integer()`, `.datetime()` and `.keyvalue()`.

```sql
SELECT jsonb_build_object('id', 1, 'tags', ARRAY['x']);                     -- => {"id": 1, "tags": ["x"]}
SELECT jsonb_set('{"a":{"b":1}}', '{a,b}', '2');                            -- => {"a": {"b": 2}}
SELECT jsonb_path_query_array('{"a":[{"b":1},{"b":2}]}', '$.a[*].b');       -- => [1, 2]
SELECT row_to_json(t) FROM (SELECT 1 AS a, 'x' AS b) t;                     -- => {"a":1,"b":"x"}
SELECT jsonb_path_query_array('[1,2]', '$[*] ? (@ > 1)');                   -- => [2]
SELECT JSON_VALUE('{"a":1}', '$.a' RETURNING int);                          -- => 1
SELECT * FROM JSON_TABLE('[{"a":1},{"a":2}]', '$[*]' COLUMNS (n FOR ORDINALITY, a int PATH '$.a'));  -- => 1|1 / 2|2
SELECT jsonb_extract_path('{"a":{"b":1}}'::jsonb, 'a', 'b');                -- => 1
SELECT jsonb_strip_nulls('{"a":null}');                                     -- ERROR 42883
```

## Arrays {#arrays}

| Signature | Returns | Notes |
| --- | --- | --- |
| `array_length(array, dimension)` | `int4` | Supports 1D and multidimensional arrays; `NULL` for empty or out-of-range dim |
| `array_lower(array, dim)`, `array_upper(array, dim)`, `array_ndims(array)`, `array_dims(array)` | `int4` / `text` | N-D arrays too. Lower bounds are always 1 |
| `cardinality(array)` | `int4` | 0 for an empty array |
| `array_remove(array, value)` | Array | |
| `array_position(array, value [, start])` | `int4` | |
| `array_sort(array [, desc [, nulls_first]])`, `array_reverse(array)`, `array_shuffle(array)`, `array_sample(array, n)` | Array | As in PostgreSQL 18 |
| `generate_subscripts(array, dim)` | Set of `int4` | |
| `array_to_string(array, sep [, null_text])` | `text` | |
| `string_to_array(text, sep [, null_text])` | `text[]` | `NULL` separator splits into characters |
| `unnest(array [, array ...])` | Set | [Set-returning functions](#set-returning) |

Use `a || x` for `array_append` and `x || a` for `array_prepend`.

## Ranges {#ranges}

| Signature | Returns | Notes |
| --- | --- | --- |
| `int4range`, `int8range`, `numrange`, `daterange`, `tsrange`, `tstzrange` `(lower, upper [, bounds])` | Range | Bounds `'[)'` by default. `NULL` means unbounded. Lower above upper: `22000`. Bad bounds text: `22023` |
| `int4multirange`, `int8multirange`, `nummultirange`, `datemultirange`, `tsmultirange`, `tstzmultirange` `(range, ...)` | Multirange | Ranges that touch or overlap are joined |
| `range_merge(range, range)`, `range_merge(multirange)` | Range | The smallest range that holds them all |
| `lower(x)`, `upper(x)` | Element | `x` is a range or a multirange. `NULL` when unbounded or empty |
| `lower_inc`, `upper_inc`, `lower_inf`, `upper_inf`, `isempty` `(x)` | `boolean` | `x` is a range or a multirange |
| `unnest(multirange)` | Set of ranges | |

```sql
SELECT range_merge('[1,2)'::int4range, '[5,6)'::int4range);              -- => [1,6)
SELECT int4multirange(int4range(1, 3), int4range(5, 7));                  -- => {[1,3),[5,7)}
SELECT range_agg(r) FROM (VALUES ('[1,2)'::int4range), ('[2,4)')) t(r);   -- => {[1,4)}
SELECT lower('{[1,3),[5,7)}'::int4multirange), upper('{[1,3),[5,7)}'::int4multirange);  -- => 1|7
```

## Network {#network}

| Signature | Returns | Example |
| --- | --- | --- |
| `host(inet)` | `text` | `10.0.0.1/8` gives `10.0.0.1` |
| `network(inet)` | `cidr` | `10.0.0.1/8` gives `10.0.0.0/8` |
| `masklen(inet)` | `int4` | 8 |
| `family(inet)` | `int4` | 4 or 6 |
| `abbrev(cidr)` | `text` | `10.0.0.0/8` gives `10/8` |

## Full-text search {#fts}

Configurations: `simple`, `english`, `portuguese`, `spanish`, `french`, `german`, `italian`, `dutch`, `russian`, `swedish` (10 built-in configurations with Snowball stemmers and stopword lists). Default: `english`. Another name fails with `0A000`.

| Signature | Returns | Notes |
| --- | --- | --- |
| `to_tsvector([config,] text)` | `tsvector` | A word over 2,046 bytes is skipped |
| `to_tsquery([config,] text)` | `tsquery` | Operators `&`, `\|`, `!`, `<->`, `:*`; missing operator: `42601` |
| `plainto_tsquery`, `phraseto_tsquery`, `websearch_to_tsquery` `([config,] text)` | `tsquery` | Safe for user input |
| `ts_rank([weights,] tsvector, tsquery [, normalization])` | `real` | `weights` is a `real[]` of four numbers for `D`, `C`, `B`, `A`. Same results as PostgreSQL |
| `ts_rank_cd([weights,] tsvector, tsquery [, normalization])` | `real` | Cover density, same arguments |
| `ts_token_type(parser)` | rows | The token types of the `default` parser: `tokid`, `alias`, `description` |
| `setweight(tsvector, 'A'\|'B'\|'C'\|'D')` | `tsvector` | Other letter: `22023` |

```sql
SELECT to_tsvector('english', 'The quick foxes jumped');               -- => 'fox':3 'jump':4 'quick':2
SELECT websearch_to_tsquery('english', '"quick fox" -dog or cat');     -- => 'quick' <-> 'fox' & !'dog' | 'cat'
SELECT to_tsvector('portuguese', 'Os gatos correram') @@ plainto_tsquery('portuguese', 'gato');  -- => t
SELECT to_tsvector('german', 'Häuser laufen schnell') @@ plainto_tsquery('german', 'haus'); -- => t
SELECT round(ts_rank('{0.1,0.2,0.4,1.0}', to_tsvector('fox'), to_tsquery('fox'), 1)::numeric, 6);  -- => 0.060793
SELECT to_tsvector('klingon', 'x');                                    -- ERROR 0A000
SELECT to_tsquery('quick fox');                                        -- ERROR 42601
```

## UUID, crypto, contrib and large objects {#uuid-hash}

| Signature | Returns | Notes |
| --- | --- | --- |
| `gen_random_uuid()`, `uuidv4()` | `uuid` | Version 4 |
| `uuidv7([interval])`, `uuid_extract_timestamp(uuid)`, `uuid_extract_version(uuid)` | `uuid`, `timestamptz`, `int2` | As in PostgreSQL 18; later values are greater |
| `uuid_generate_v4()`, `uuid_generate_v1()`, `uuid_generate_v1mc()`, `uuid_generate_v3(ns, name)`, `uuid_generate_v5(ns, name)`, `uuid_nil()`, `uuid_ns_dns/url/oid/x500()` | `uuid` | `uuid-ossp` (RFC 4122) |
| `hashtext(text)`, `hashtextextended(text, seed)` | `int4`, `int8` | PostgreSQL hash values |
| `digest(data, type)`, `hmac(data, key, type)`, `gen_random_bytes(n)` | `bytea` | `pgcrypto` (`md5`, `sha1`, `sha224`, `sha256`, `sha384`, `sha512`, `ripemd160`) |
| `gen_salt(type [, iter])`, `crypt(password, salt)` | `text` | `pgcrypto` (`bf`, `md5`, `sha256crypt`, `sha512crypt`). `des` and `xdes`: `0A000` |
| `pgp_sym_encrypt`, `pgp_sym_decrypt`, `pgp_pub_encrypt`, `pgp_pub_decrypt` and their `_bytea` forms, `pgp_key_id`, `armor`, `dearmor` | `bytea`, `text` | `pgcrypto` |
| `show_limit()`, `set_limit(real)` | `real` | `pg_trgm` |
| `hstore(...)`, `akeys`, `avals`, `skeys`, `svals`, `each`, `exist`, `defined`, `delete`, `slice`, `hstore_to_jsonb`, `hstore_to_array` | `hstore` / `text[]` / set | `hstore` extension |
| `nlevel`, `subltree`, `subpath`, `index`, `text2ltree`, `ltree2text`, `lca` | `int4` / `ltree` / `text` | `ltree` extension |
| `lo_create`, `lo_creat`, `lo_unlink`, `lo_open`, `lo_close`, `lo_read`, `lo_write`, `lo_lseek`, `lo_lseek64`, `lo_tell`, `lo_tell64`, `lo_truncate`, `lo_truncate64`, `loread`, `lowrite`, `lo_from_bytea`, `lo_get`, `lo_put` | `oid` / `int4` / `int8` / `bytea` | All 18 MVCC large-object functions. `lo_import` and `lo_export` fail with `0A000` (sandboxed) |

## XML {#xml}

| Signature | Returns | Notes |
| --- | --- | --- |
| `query_to_xml(query, nulls, tableforest, targetns)` | OID 142 | Runs the query |
| `xpath(path, xml_text)` | `text[]` | Only absolute paths such as `/a/b/text()`; `//b` and predicates are `0A000` |

## Session and system {#session-system}

| Signature | Returns | Notes |
| --- | --- | --- |
| `version()` | `text` | `PostgreSQL 16.0 (Bloodgres 0.7.0)` |
| `current_database()`, `current_catalog` | `text` | |
| `current_schema`, `current_schema()`, `current_schemas(boolean)` | `text`, `name[]` | First existing schema on `search_path`; e.g. `public` / `{pg_catalog,public}` |
| `current_user`, `current_role`, `user`, `session_user` | `text` | |
| `current_setting(name [, missing_ok])` | `text` | Unknown name: `42704`, or `NULL` with `true` |
| `pg_client_encoding()`, `getdatabaseencoding()` | `name` | |
| `pg_postmaster_start_time()` | `timestamptz` | |
| `set_config(name, value, is_local)` | `text` | |
| `pg_backend_pid()` | `int4` | |
| `pg_blocking_pids(pid)` | `int4[]` | |
| `pg_sleep(seconds)` | `void` | Waits, and stops with `57014` at `statement_timeout`. Each call waits, so one over several rows waits once per row |
| `pg_typeof(any)` | `regtype` | The type name, such as `integer` or `time with time zone` |
| `pg_basetype(regtype)` | `regtype` | The type below a domain |
| `pg_notify(channel, payload)` | `void` | See [LISTEN and NOTIFY](sql-syntax-and-dml.md#listen-notify) |
| `pg_stat_reset()` | `void` | |
| `txid_current()`, `pg_current_xact_id()` | `int8` | |
| `pg_column_size(any)` | `int4` | Size of the value, not of its compressed form |
| `pg_database_size(name \| oid)` | `int8` | Estimated size in bytes of the database (`3D000` unknown name, `42704` unknown OID) |
| `pg_relation_size(regclass [, fork])`, `pg_table_size(regclass)`, `pg_total_relation_size(regclass)`, `pg_indexes_size(regclass)`, `pg_tablespace_size(name \| oid)` | `int8` | Relation, table, total relation, indexes, and tablespace sizes in bytes |
| `pg_size_pretty(int8 \| numeric)`, `pg_size_bytes(text)` | `text`, `int8` | Human-readable byte formatting and parsing (`'10 kB'`, `'2 MB'`, `'1 GB'`) |

## Catalog functions {#catalog}

| Signature | Returns |
| --- | --- |
| `to_regclass(text)`, `to_regprocedure(text)`, `to_regproc(text)`, `to_regtype(text)`, `to_regnamespace(text)` | The object, or `NULL` when missing |
| `format_type(type_oid, typmod)` | `text`, for example `numeric(10,2)` |
| `obj_description(oid [, catalog])`, `col_description(oid, n)` | The [comment](ddl-and-schema.md#comments), or `NULL` |
| `shobj_description(oid, catalog)` | The comment of a database, or `NULL` |
| `pg_describe_object(catalog, oid, n)` | What an object is, as `pg_depend` readers want it: `table t`, `column a of table t`, or `NULL` |
| `pg_get_userbyid(oid)` | Role name, or `unknown (OID=n)` |
| `pg_table_is_visible(oid)`, `pg_type_is_visible(oid)`, `pg_function_is_visible(oid)`, `pg_collation_is_visible(oid)` | `boolean`, by `search_path` |
| `pg_encoding_to_char(int)` | `UTF8` for 6, `SQL_ASCII` for 0, `LATIN1` for 8, otherwise empty |
| `acldefault(char, owner_oid)` | `text[]` |
| `pg_options_to_table(text[])` | Set of `option_name`, `option_value`; in `FROM` only |
| `pg_export_snapshot()` | Always the same text; it **cannot be imported**. Outside a transaction `25P01` |

### Functions that print a definition {#definition-functions}

| Signature | Prints |
| --- | --- |
| `pg_get_indexdef(oid [, column [, pretty]])` | The `CREATE INDEX`, or one key |
| `pg_get_viewdef(oid [, pretty])` | The query of a view, as one line in lower case. A view name in place of the OID fails with `22P02`: write `'v'::regclass` |
| `pg_get_constraintdef(oid [, pretty])` | The constraint, without its name |
| `pg_get_triggerdef(oid [, pretty])` | The `CREATE TRIGGER` |
| `pg_get_expr(expr, relation_oid [, pretty])` | A default, a policy or the bounds of a partition |
| `pg_get_partkeydef(oid)` | The partition key, such as `RANGE (day)` |
| `pg_get_partition_constraintdef(oid)` | What the rows of a partition must be, as an expression; `NULL` for another table |
| `pg_partition_ancestors(regclass)`, `pg_partition_tree(regclass)` | In `FROM`: the tables a partition belongs to, itself first; a table with all its partitions, as `relid`, `parentrelid`, `isleaf`, `level` |
| `pg_get_function_arguments(oid)`, `pg_get_function_identity_arguments(oid)`, `pg_get_function_result(oid)` | Arguments with defaults, arguments without them, result type |
| `pg_get_functiondef(oid)` | The `CREATE OR REPLACE FUNCTION` |
| `pg_get_serial_sequence(table, column)` | `<schema>.<table>_<column>_seq` with the real schema of the table, or `NULL` |
| `pg_get_ruledef(oid [, pretty])` | The `CREATE RULE` definition |
| `pg_get_statisticsobjdef`, `pg_get_function_sqlbody` | Always `NULL` |

```sql
CREATE TABLE doc (id serial PRIMARY KEY, n int CHECK (n > 0));
CREATE INDEX doc_n ON doc (n) WHERE n > 1;
CREATE VIEW doc_v AS SELECT id FROM doc WHERE n > 1;
SELECT pg_get_indexdef('doc_n'::regclass);           -- => CREATE INDEX doc_n ON public.doc USING btree (n) WHERE (n > 1)
SELECT pg_get_viewdef('doc_v'::regclass);            -- => select id from doc where n > 1;
SELECT pg_get_serial_sequence('doc', 'id');          -- => public.doc_id_seq
SELECT pg_get_userbyid(relowner), pg_table_is_visible(oid) FROM pg_class WHERE relname = 'doc';  -- => postgres|t
SELECT * FROM pg_options_to_table(ARRAY['a=1']);     -- => a|1
SELECT pg_export_snapshot();                         -- ERROR 25P01
```

## Sequence functions {#sequences}

| Signature | Returns | Notes |
| --- | --- | --- |
| `nextval(name)` | `int8` | |
| `setval(name, n [, is_called])` | `int8` | Outside the limits of the sequence: `22003` |
| `currval(name)`, `lastval()` | `int8` | What `nextval` gave this session last; before it `55000` |
| `pg_sequence_last_value(regclass)` | `int8` | |

## Privilege functions {#privileges}

`has_table_privilege`, `has_sequence_privilege`, `has_schema_privilege`, `has_function_privilege` `([role,] object, privilege)` and `pg_has_role([user,] role, privilege)` return `boolean`. A list such as `'select, update'` is true when any item holds. Unknown object: `42P01`; role: `42704`; privilege name: `22023`. `has_column_privilege([role,] table, column, privilege)` works too; `column` is a name or a number. `has_database_privilege` works too. `has_any_column_privilege` does not exist (`42883`).

## Advisory lock functions {#advisory}

`pg_advisory_lock`, `pg_advisory_xact_lock`, `pg_try_advisory_lock`, `pg_try_advisory_xact_lock`, `pg_advisory_unlock`, `pg_advisory_unlock_all`, and the `_shared` forms. They work anywhere in an expression; see [advisory locks](transactions-mvcc-and-locking.md#advisory-locks).

## Replication functions {#replication}

| Signature | Returns |
| --- | --- |
| `pg_is_in_recovery()` | `boolean` |
| `pg_current_wal_lsn()`, `pg_last_wal_receive_lsn()`, `pg_last_wal_replay_lsn()`, `pg_switch_wal()` | `text`, such as `0/52066` |
| `pg_create_physical_replication_slot(name)`, `pg_create_logical_replication_slot(name, plugin)`, `pg_drop_replication_slot(name)` | See [replication-and-cdc.md](replication-and-cdc.md) |
| `pg_logical_slot_get_changes`, `pg_logical_slot_peek_changes` `(slot, upto_lsn, upto_n)` | Set of `lsn`, `xid`, `data` |

## Set-returning functions {#set-returning}

| Signature | Column | Notes |
| --- | --- | --- |
| `generate_series(int, int [, step])` | `generate_series` | Step 0: `22023`; `numeric` arguments: `0A000` |
| `generate_series(ts, ts, interval)` | `generate_series` | `date` arguments give `timestamptz` |
| `unnest(array, ...)` | `unnest` | Several arrays only in `FROM`; shorter ones are filled with `NULL` |
| `jsonb_array_elements(jsonb)`, `json_array_elements(json)` | `value` | Not an array: `22023` |
| `jsonb_array_elements_text(jsonb)`, `json_array_elements_text(json)` | `value` | |
| `pg_logical_slot_get_changes`, `pg_logical_slot_peek_changes` | `lsn`, `xid`, `data` | `FROM` only |
| User `LANGUAGE sql` and `LANGUAGE plpgsql` functions that return `TABLE` or `SETOF` | Declared | `FROM` only, otherwise `0A000` |

The built-in ones also work in the select list. `WITH ORDINALITY` works in `FROM`. One call returns at most 1,000,000 rows (`54000`).

```sql
SELECT * FROM generate_series(5, 1, -2);                                -- => 5 / 3 / 1
SELECT d::date FROM generate_series(date '2026-01-01', date '2026-01-02', interval '1 day') d;  -- => 2026-01-01 / 2026-01-02
SELECT * FROM unnest(ARRAY[1,2], ARRAY['a']) AS t(a, b);                -- => 1|a / 2|NULL
SELECT * FROM jsonb_array_elements_text('["x","y"]') WITH ORDINALITY;   -- => x|1 / y|2
SELECT * FROM jsonb_each('{"a":1}');                                    -- ERROR 42883
```

## Aggregates {#aggregates}

All accept `DISTINCT`, `ORDER BY` inside the call and `FILTER (WHERE ...)`. With no input rows all but `count` give `NULL`.

| Aggregate | Returns | Notes |
| --- | --- | --- |
| `count(*)`, `count(x)` | `int8` | |
| `sum(x)` | `int8` for `int2` and `int4`; `numeric` for `int8` and `numeric`; `float8` for floats; `money` | As PostgreSQL, except that `sum(real)` is `real` there. An integer literal is `int8`, so its sum is `numeric` |
| `avg(x)` | `numeric` for integers and `numeric`, `float8` for floats | As PostgreSQL |
| `min(x)`, `max(x)` | Type of `x` | Any comparable type |
| `bool_and(x)`, `every(x)`, `bool_or(x)` | `boolean` | |
| `string_agg(text, sep)` | `text` | |
| `array_agg(x)` | Typed array of `x` (e.g. `int4[]`, `text[]`) | Reports the real array type OID |
| `range_agg(range)` | Multirange | |
| `jsonb_agg(x)` | `jsonb` | |
| `json_agg(x)` | `json` | |
| `percentile_cont(fraction \| float8[]) WITHIN GROUP (ORDER BY x)` | `float8` / `float8[]` | Ordered-set continuous percentile (supports `GROUP BY`, `FILTER`; out-of-range fraction: `22003`) |
| `percentile_disc(fraction \| float8[]) WITHIN GROUP (ORDER BY x)` | Type of `x` / array | Ordered-set discrete percentile (supports `GROUP BY`, `FILTER`) |
| `mode() WITHIN GROUP (ORDER BY x)` | Type of `x` | Most frequent non-null value (ties broken by `ORDER BY`) |

`sum` and `avg` of `interval` fail with `0A000`: use `sum(extract(epoch FROM x))`. `avg(vector)` returns a meaningless value.

```sql
SELECT count(*), sum(x), avg(x::numeric), string_agg(x::text, ',' ORDER BY x DESC)
  FROM generate_series(1, 3) x;                                   -- => 3|6|2.0000000000000000|3,2,1
SELECT count(DISTINCT x), sum(x) FILTER (WHERE x > 1) FROM (VALUES (1), (2), (2)) v(x);  -- => 2|4
SELECT array_agg(x)::int[] FROM generate_series(1, 2) x;          -- => {1,2}
SELECT pg_typeof(sum(x)), pg_typeof(avg(x)), pg_typeof(sum(x::bigint)) FROM generate_series(1, 2) x;  -- => bigint|numeric|numeric
SELECT stddev(x) FROM generate_series(1, 2) x;                    -- ERROR 42883
```

## Window functions {#window}

| Function | Returns |
| --- | --- |
| `row_number()`, `rank()`, `dense_rank()` | `int8` |
| `ntile(n)` | `int4` |
| `percent_rank()`, `cume_dist()` | `float8` |
| `lag(x [, n [, default]])`, `lead(x [, n [, default]])` | Type of `x` |
| `first_value(x)`, `last_value(x)`, `nth_value(x, n)` | Type of `x` |
| Every aggregate above, with `FILTER` | As the aggregate |

| Not supported | SQLSTATE |
| --- | --- |
| `DISTINCT` in a windowed aggregate | `0A000` |
| A window function in `WHERE`, `GROUP BY` or `HAVING` | `42P20` |

Window frames (`ROWS`, `RANGE`, `GROUPS` with `UNBOUNDED PRECEDING`, `n PRECEDING`, `CURRENT ROW`, `n FOLLOWING`, `UNBOUNDED FOLLOWING`, and `EXCLUDE CURRENT ROW | GROUP | TIES | NO OTHERS`) and named `WINDOW w AS (...)` clauses are supported. Associative sliding frames run in O(1) per row.

```sql
SELECT ntile(2) OVER (ORDER BY x), cume_dist() OVER (ORDER BY x) FROM generate_series(1, 2) x;  -- => 1|0.5 / 2|1.0
SELECT x, row_number() OVER (ORDER BY x), lag(x) OVER (ORDER BY x), sum(x) OVER (ORDER BY x)
  FROM (VALUES (1), (2), (2)) v(x);                               -- => 1|1|NULL|1 / 2|2|1|5 / 2|3|2|5
SELECT x, sum(x) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)
  FROM (VALUES (1), (2), (3)) v(x);                               -- => 1|1 / 2|3 / 3|5
```

## Absent functions {#absent}

These common PostgreSQL functions fail with `42883`, or with `42601` where they have their own syntax.

| Absent | Use instead |
| --- | --- |
| `split_part(s, sep, n)` | `(string_to_array(s, sep))[n]` |
| `overlay` | `left`, `right` and `\|\|` |
| `initcap`, `reverse`, `translate`, `ascii`, `chr`, `starts_with` | `s LIKE 'x%'` for `starts_with`; the rest in the application |
| `sha224`, `sha256`, `sha384`, `sha512` | `digest(x, 'sha256')` (`pgcrypto`) |
| `regexp_match`, `regexp_matches`, `regexp_split_to_array`, `regexp_split_to_table`, `regexp_count`, `substring(x FROM pattern)` | `regexp_replace(s, '^.*(pattern).*$', '\1')`, `string_to_array` |
| `mod`, `div`, `sign`, `sqrt`, `cbrt`, `ln`, `log`, `exp`, `pi`, `gcd`, `lcm`, `factorial`, `width_bucket`, `random_normal` and trigonometry | `%`, `/`, `CASE`, `power(x, 0.5)` |
| `to_date`, `to_number`, `make_time`, `make_timestamp`, `make_timestamptz`, `date_bin`, `justify_days`, `justify_hours`, `justify_interval`, `isfinite`, `timeofday` | ISO literals, `make_date`, `date_trunc` |
| `to_json`, `array_to_json`, `json_object`, `JSON_ARRAY`, `JSON_SCALAR`, `JSON_SERIALIZE`, `x IS JSON` | `to_jsonb`, `jsonb_build_object`, `jsonb_build_array` |
| `jsonb_each`, `jsonb_each_text`, `jsonb_object_keys`, `jsonb_to_record`, `jsonb_to_recordset` | `->`, `jsonb_array_elements`, `jsonb_populate_record` |
| `jsonb_object_agg`, `json_object_agg`, `JSON_ARRAYAGG`, `JSON_OBJECTAGG` | `jsonb_agg`, or build the object in the application |
| `jsonb_insert`, `jsonb_strip_nulls`, `jsonb_pretty` | `jsonb_set`, `-` |
| `json_array_length` | `jsonb_array_length(x::jsonb)` |
| `array_append`, `array_prepend`, `array_cat` | `\|\|` |
| `array_positions`, `array_replace`, `array_fill`, `trim_array` | `unnest(...) WITH ORDINALITY` |
| `string_to_table` | `unnest(string_to_array(...))` |
| `range_intersect_agg`, `multirange(range)` | `max(lower(r))`, `min(upper(r))`; the constructor of the type, such as `int4multirange(r)` |
| `broadcast`, `netmask`, `hostmask`, `set_masklen` | None |
| `ts_headline`, `strip`, `tsvector_to_array`, `numnode`, `querytree` | None |
| `word_similarity`, `strict_word_similarity`, `show_trgm`, `<%`, `<<%` | `similarity` |
| `cosine_distance`, `l2_distance`, `inner_product`, `l1_distance`, `vector_dims`, `vector_norm`, `l2_normalize` | [Vector operators](types-and-operators.md#vector-operators) |
| `stddev`, `variance`, `corr`, `covar_pop`, `bit_and`, `bit_or`, `any_value` | `sum(x*x)` arithmetic, or application code |
| `pg_get_keywords`, `pg_input_is_valid`, `pg_input_error_info` | None |
| `to_regrole`, `to_regoper`, `to_regcollation`, `to_regtypemod` | A query on the catalog |
| `pg_identify_object`, `ts_parse` | None |
| `pg_cancel_backend`, `pg_terminate_backend` | The protocol's CancelRequest |
| `inet_server_addr`, `inet_client_addr`, `pg_wal_lsn_diff`, `pg_my_temp_schema`, `normalize` | None |
| `enum_range`, `enum_first`, `enum_last` | `pg_enum` |

```sql
SELECT (string_to_array('a,b,c', ','))[2];                        -- => b
SELECT jsonb_path_query_array('{"a":[7,8]}', '$.a[*]') -> 0;      -- => 7
```
