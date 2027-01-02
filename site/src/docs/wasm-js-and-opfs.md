---
title: JavaScript, WebAssembly and OPFS
description: The npm and JSR package @bloodgres/bloodgres for Node, Deno, browsers and workers, with every export, type mapping, limit and error, OPFS persistence, the wire helpers and the raw WebAssembly ABI.
canonical_url: https://bloodgres.github.io/bloodgres/docs/wasm-js-and-opfs.md
order: 12
applies_to: Package @bloodgres/bloodgres, version 0.7.0 (Phases 0-18), Node 18 or later, Deno, current browsers
scope: Install, Bloodgres, BloodgresSession, type decoding and parameters, transactions, branches, images, OPFS storage, wire module, WASM ABI, differences from the native engine
related: [sql-syntax-and-dml.md](sql-syntax-and-dml.md), [types-and-operators.md](types-and-operators.md), [storage-durability-and-pitr.md](storage-durability-and-pitr.md), [c-abi-and-connectors.md](c-abi-and-connectors.md)
sources: js/package.json, js/jsr.json, js/src/mod.ts, js/src/opfs.ts, js/src/wire.ts, js/dist/mod.d.ts, js/dist/opfs.d.ts, js/dist/wire.d.ts, blood/pkg/bloodgres_wasm/src, docs/PACKAGING.md
---

# JavaScript, WebAssembly and OPFS

## Which JavaScript package {#choose}

| You need | Use |
| --- | --- |
| A database inside the page, worker, Node or Deno process | `@bloodgres/bloodgres` (this page) |
| Data that stays in the browser between visits | `@bloodgres/bloodgres/opfs` ([OPFS](#opfs)) |
| A durable database in a directory, for Drizzle, Knex, Prisma Client, `pg` | Native `bloodgres serve` and its URL ([JS connector](c-abi-and-connectors.md#js-connector)) |

- The WASM engine is always in memory. DO NOT pass a directory: it cannot open one.
- DO NOT give the WASM package to an ORM that wants a `postgres://` URL: it opens no port.

## Install {#install}

The package contains the prebuilt `dist/bloodgres.oz.wasm`. **npm and JSR still have version `0.5.0`** ([packaging state](c-abi-and-connectors.md#packaging)); this page describes `0.7.0`, which you get from a checkout of the tag as shown below.

```sh
npm install @bloodgres/bloodgres          # 0.5.0: Node 18+, bundlers, browsers
deno add jsr:@bloodgres/bloodgres         # 0.5.0: Deno / JSR
```

For `0.7.0`, take the repository and put the WebAssembly file of the release beside the JavaScript files:

```sh
git clone --branch v0.7.0 https://github.com/bloodgres/bloodgres
curl -L -o bloodgres/js/dist/bloodgres.oz.wasm \
  https://github.com/bloodgres/bloodgres/releases/download/v0.7.0/bloodgres.oz.wasm
npm install ./bloodgres/js
```

To build the WebAssembly module yourself, `scripts/build-wasm.sh` needs Blood `0.0.23`, Clang, `wasm-ld`, `wasm-opt` and Node:

```sh
git clone https://github.com/bloodgres/bloodgres
cd bloodgres
./scripts/build-wasm.sh        # writes js/dist/bloodgres.oz.wasm
npm install ./js               # in your project, give the full path
```

| Fact | Value |
| --- | --- |
| Entry points | `@bloodgres/bloodgres`, `@bloodgres/bloodgres/opfs`, `@bloodgres/bloodgres/wire` |
| Module format | ES modules only; `require()` of CommonJS is not provided |
| Dependencies | None |
| WASM file | `dist/bloodgres.oz.wasm`, 3.97 MiB (4,166,336 bytes); 1,624.7 KiB (1.59 MiB / 1,663,662 bytes) with gzip; 4 MiB stack; imports nothing |
| Where the file is searched | Beside the module, through `import.meta.url` |

A bundler may move the module away from the WASM file. Then pass `wasmUrl`, `wasmBytes` or `wasmModule`.

## Quick start {#quick-start}

```js
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
db.exec(`
  CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL, meta JSONB);
  CREATE INDEX docs_title ON docs (title);
`);
db.query("INSERT INTO docs (title, meta) VALUES ($1, $2)", ["Napa", { stars: 5 }]);
const { rows } = db.query("SELECT id, title, meta FROM docs WHERE title = $1", ["Napa"]);
console.log(rows); // [ { id: 1, title: 'Napa', meta: { stars: 5 } } ]
db.close();
```

Only `create`, `fromImage`, `transaction` and the OPFS functions return promises. `exec` and `query` are synchronous and block the thread. Use a worker for long statements.

## Exports of @bloodgres/bloodgres {#exports}

| Kind | Names |
| --- | --- |
| Classes | `Bloodgres`, `BloodgresSession`, `BloodgresError`, `OpfsBloodgres`, `OpfsPersistence` |
| Functions | `openOpfs` |
| Types | `BloodgresOptions`, `QueryResult`, `FieldInfo`, `PgNotification`, `OpfsOptions`, `OpfsPersistenceOptions`, `OpfsCloseOptions`, `OpfsMode`, `OpfsResolvedMode`, `OpfsWasmOption`, `OpfsDirectoryLike`, `OpfsFileHandleLike`, `OpfsFileLike`, `OpfsReadWriteOptions`, `OpfsSyncAccessHandleLike`, `OpfsWritableStreamLike` |

These names do NOT exist: `openOpfsSync`, `execWire`, `Notification`, `ColumnType`. Use `openOpfs`, `execProtocolRaw`, `PgNotification` and `FieldInfo`.

## Bloodgres {#bloodgres}

| Member | Signature | Notes |
| --- | --- | --- |
| `Bloodgres.create` | `(options?: BloodgresOptions) => Promise<Bloodgres>` | New engine in its own WASM instance |
| `Bloodgres.fromImage` | `(image: Uint8Array, options?) => Promise<Bloodgres>` | Damaged image: `XX001`; image of a newer version: `0A000` |
| `database` | `string` | |
| `exec` | `(sql: string) => void` | Many statements separated by `;`. No parameters, no result |
| `query` | `<T>(sql: string, params?: readonly unknown[]) => QueryResult<T>` | Exactly one statement |
| `transaction` | `<T>(fn: (tx: BloodgresSession) => T \| Promise<T>) => Promise<T>` | Own session; commits, or rolls back when `fn` throws |
| `openSession` | `(database?: string) => BloodgresSession` | A second connection |
| `onNotification` | `(listener: (n: PgNotification) => void) => () => void` | Returns the function that stops it |
| `pollNotifications` | `() => PgNotification[]` | Collects what other sessions sent |
| `execProtocolRaw` | `(input: Uint8Array) => Uint8Array` | PostgreSQL protocol messages in and out |
| `snapshot` | `() => BloodgresSnapshot` | Committed state handle with `.id`, `.free()`, `.dispose()`, and `[Symbol.dispose]` (releases snapshot memory in the WASM engine) |
| `branch` | `(snapshot: BloodgresSnapshot \| number) => Bloodgres` | Copy-on-write copy in the same instance. Unknown handle/id: `RangeError` |
| `dumpImage` | `() => Uint8Array` | All databases; same format as `db.bg` |
| `walBytesWritten` | `() => bigint` | |
| `close` | `() => void` | Branches stay open |

`BloodgresOptions`:

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `database` | `string` | `postgres` | Created when missing |
| `image` | `Uint8Array` | None | Start from this image |
| `wasmUrl` | `URL \| string` | Beside the module | Where to load the WASM file |
| `wasmBytes` | `Uint8Array` | None | The file itself |
| `wasmModule` | `WebAssembly.Module` | None | An already compiled module; fastest for many databases |

`QueryResult<T>`:

| Field | Type | Meaning |
| --- | --- | --- |
| `rows` | `T[]` | One object per row. With equal column names the last one wins |
| `fields` | `FieldInfo[]` | `{ name, dataTypeID, format? }`; `dataTypeID` is the [type OID](types-and-operators.md) |
| `affectedRows` | `number \| undefined` | For `INSERT`, `UPDATE`, `DELETE`, `MERGE` |
| `command` | `string` | Command tag, such as `INSERT 0 1` |

`BloodgresSession` has `database`, `closed`, `exec`, `query`, `execProtocolRaw`, `onNotification`, `pollNotifications` and `close`, as above.

### Transactions and sessions {#transactions}

```js
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
db.exec("CREATE TABLE accounts (id INT PRIMARY KEY, balance INT); INSERT INTO accounts VALUES (1, 100), (2, 0)");
const moved = await db.transaction((tx) => {
  tx.query("UPDATE accounts SET balance = balance - $1 WHERE id = 1", [30]);
  return tx.query("UPDATE accounts SET balance = balance + $1 WHERE id = 2 RETURNING balance", [30]).rows[0].balance;
});
console.log(moved); // 30
db.close();
```

- In `fn`, use `tx`, NOT `db`. `db` is another session and does not see the open transaction.
- Catching an SQL error inside `fn` does not save the transaction: it ends with `25P02`.
- A statement that must wait for a lock of another session fails **at once** with `55P03`: nothing else can run in the same thread to free the lock.

### Notifications {#notifications}

```js
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
const other = db.openSession();
db.exec("LISTEN jobs");
db.onNotification((n) => console.log(n.channel, n.payload)); // jobs 42
other.exec("NOTIFY jobs, '42'");
db.pollNotifications();
db.close();
```

Listeners run during a call on their own session. After another session sent something, call `pollNotifications()`.

### Test branches {#branches}

```js
import { Bloodgres } from "@bloodgres/bloodgres";

const template = await Bloodgres.create();
template.exec("CREATE TABLE users (id INT PRIMARY KEY)");
const snapshot = template.snapshot();

const test1 = template.branch(snapshot);
const test2 = template.branch(snapshot);
test1.query("INSERT INTO users VALUES (1)");
console.log(test2.query("SELECT count(*) AS n FROM users").rows[0].n); // 0
test1.close();
test2.close();
template.close();
```

All branches share one WASM instance. If the engine crashes in one, all are lost.

## Types {#types}

### Results {#decode}

| SQL type | JavaScript value |
| --- | --- |
| `boolean` | `boolean` |
| `smallint`, `integer`, `real`, `double precision`, `oid`, `xid` | `number` |
| `bigint` | `number`, or `bigint` when it is beyond 2^53 - 1 |
| `numeric` | `string` |
| `text`, `varchar`, `char`, `name`, `uuid`, `time`, `inet`, `cidr`, `macaddr`, `macaddr8`, `tsvector`, `tsquery`, `tid`, enums, domains (also over numbers) | `string` |
| `money`, `bit`, `varbit` | `string`: `$12.34`, `101` |
| Ranges and multiranges, built in and your own | `string`: `[1,5)`, `{[1,3),[5,7)}` |
| `point`, `lseg`, `box`, `path`, `polygon`, `line`, `circle` | `string`: `(1,2)`, `<(0,0),1>` |
| Composite types | `string`: `(1,x)` |
| `hstore`, `ltree`, `lquery`, `ltxtquery`, `citext` | `string`: `"a"=>"1", "b"=>"2"`, `Top.Science` |
| `json`, `jsonb` | Parsed value |
| `bytea` | `Uint8Array` |
| `vector` | `Float32Array` |
| `date`, `timestamp`, `timestamptz` | `Date` with milliseconds (microseconds are lost); `Infinity` or `-Infinity` |
| Arrays | `Array`, nested for more dimensions: `{{1,2},{3,4}}` is `[[1, 2], [3, 4]]`. Elements are converted as above, `NULL` to `null` |
| `NULL` | `null` |
| `interval` | `string` (PostgreSQL text format, e.g. `1 year 2 mons 3 days 04:05:06.5`) |

```js
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
const one = (sql, params) => db.query(`SELECT ${sql} AS v`, params).rows[0].v;
console.log(one("ARRAY[[1,2],[3,4]]::int[]"));           // [ [ 1, 2 ], [ 3, 4 ] ]
console.log(one("$1::int[]", [[[1, 2], [3, 4]]]));       // [ [ 1, 2 ], [ 3, 4 ] ]
console.log(one("'$12.34'::money"));                     // $12.34
console.log(one("'(1,2)'::point"));                      // (1,2)
console.log(one("'{[1,3),[5,7)}'::int4multirange"));     // {[1,3),[5,7)}
console.log(one("'08:00:2b:01:02:03'::macaddr"));        // 08:00:2b:01:02:03
db.close();
```

### Parameters {#params}

| JavaScript value | Sent as |
| --- | --- |
| `null`, `undefined` | `NULL` |
| `number`, `bigint`, `boolean`, `string` | Text in the type that the statement expects |
| `Date` | ISO 8601 |
| `Uint8Array` | `bytea` |
| `Array` | SQL array, nested arrays as more dimensions; `vector` when the parameter is a vector |
| `Float32Array`, `Float64Array` | `vector` or number array |
| Object for `json` or `jsonb` | `JSON.stringify` |
| String for `json` or `jsonb` | Taken as JSON text. For a JSON string, pass `JSON.stringify(value)` |

- A string with a NUL character throws `TypeError`.
- The number of values must match the statement; otherwise `08P01`.
- Arrays of enum types do not exist in the engine (`0A000`). Use `text[]`.

## Errors {#errors}

SQL errors are `BloodgresError` with `message`, `code` (SQLSTATE), `severity` and `routine`.

```js
import { Bloodgres, BloodgresError } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
db.exec("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)");
try {
  db.query("INSERT INTO t VALUES ($1)", [1]);
} catch (e) {
  if (e instanceof BloodgresError && e.code === "23505") console.log("duplicate"); // duplicate
  else throw e;
}
db.close();
```

| Code | Cause | Fix |
| --- | --- | --- |
| `42601` | More than one statement in `query`, or a syntax error | Use `exec`, or send one statement |
| `08P01` | Wrong number of parameters, or the session is broken | Fix the count, or open a new session |
| `55P03` | Another session holds the lock | End that transaction, then try again |
| `25P02` | An earlier statement of the transaction failed | Let the error leave `fn`, then run it again |
| `54000` | A message or result is larger than 64 MiB | Fetch fewer rows |
| `53200` | Out of memory; the session is closed | Free data or fetch less |
| `XX001` | The image is damaged | Use another image, or `resetOnCorrupt` with OPFS |
| Message `the database engine crashed; …` | A trap in the WASM instance | All databases, branches and sessions of this instance are lost. Create a new one from the last image |

## Differences from the native engine {#differences}

| Topic | In WASM |
| --- | --- |
| Storage | Memory only; `CHECKPOINT` and `VACUUM` run and write no file |
| `COPY … FROM STDIN` through `exec` / `query` | Rejected cleanly with `BloodgresError("57014")`; session stays usable. Use `INSERT`, or `execProtocolRaw` |
| `COPY … TO STDOUT` through `exec` | Runs, but the rows are thrown away. Use `SELECT`, or `execProtocolRaw` |
| `statement_timeout` | Does not stop a running statement; the clock stands still during a call |
| Lock wait | `55P03` at once |
| Archive, standby, PITR, SCRAM, TLS | Not available |
| Threads | One. Two workers with the package have two separate databases |

Limits: 100 prepared statements cached per session, 10,000 waiting notifications per session, 64 MiB per message.

## OPFS: keep data in the browser {#opfs}

The database runs in memory. `save()` writes the whole image to the origin private file system.

```ts Browser page or worker
import { openOpfs } from "@bloodgres/bloodgres/opfs";

const app = await openOpfs("app.bg", { database: "app" });
if (!app.restored) app.exec("CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT)");

app.query("INSERT INTO notes (body) VALUES ($1)", ["draft"]);
await app.save();                 // without this the insert is lost
await app.close({ save: true });  // the default is save: false
```

- DO NOT expect a commit to be durable. Only `save()` and `close({ save: true })` write.
- DO NOT open one file in two tabs: each tab has its own copy, and the last `save()` wins. The Web Lock covers only one read or write. Keep the database in one `SharedWorker`, or take your own Web Lock for the life of the page.
- Each `save()` writes the full image. Save after groups of changes, not after each statement.

| `OpfsOptions` field | Default | Meaning |
| --- | --- | --- |
| `database`, `wasmUrl`, `wasmBytes`, `wasmModule` | As above | |
| `wasm` | None | One of the three WASM forms in a single field |
| `mode` | `auto` | `sync` = access handle (dedicated worker only), `writable` = `createWritable`; `auto` chooses |
| `directory` | OPFS root | Another directory handle |
| `resetOnCorrupt` | `false` | `true`: start empty when the file is damaged. Never used for a file of a newer version (`0A000`) |

| `OpfsBloodgres` member | Meaning |
| --- | --- |
| `db` | The `Bloodgres` inside |
| `persistence` | The `OpfsPersistence` inside |
| `filename`, `mode`, `closed` | `mode` is `sync` or `writable` |
| `restored` | `true` when data was loaded from the file |
| `resetCorrupt` | `true` when a damaged file was replaced |
| `save()` | `Promise<number>`: bytes of the image |
| `close({ save })` | `Promise<void>` |
| `OpfsBloodgres.open(filename, options)` | Same as `openOpfs` |
| `exec`, `query`, `transaction`, `openSession`, `snapshot`, `branch`, `dumpImage`, `walBytesWritten`, `onNotification`, `pollNotifications`, `execProtocolRaw`, `database` | Same as `Bloodgres` |

`OpfsPersistence` stores bytes without a database: `open(filename, options)`, `read()`, `write(bytes)`, `remove()`, `filename`, `mode`.

### Files and crash safety {#opfs-files}

| Case | What `save()` does |
| --- | --- |
| Main thread | `createWritable()`: the browser replaces the file when the write is complete |
| Worker, browser has `move()` | Writes `.bloodgres-tmp-<random>-<name>`, then renames it |
| Worker without `move()` | Writes one of two slots, `.bloodgres-slot-a-<name>` or `.bloodgres-slot-b-<name>`, in turn |

A slot holds, little-endian: `BGSL0001`, generation (`u64`), length (`u32`), the image, and a CRC32C (`u32`): 24 bytes more than the image. On open, the valid slot with the higher generation is used. A write that breaks off leaves the other slot intact.

| Rule | Value |
| --- | --- |
| Lock name | `bloodgres:opfs:<filename>` (Web Locks), held during one read, write or remove |
| File name | One name. No `/`, `\`, NUL, `.` or `..`, and none of the reserved prefixes above; otherwise `TypeError` |
| Empty or damaged file | `XX001`, unless `resetOnCorrupt` is `true` |

Other storage, such as IndexedDB or a file: store `db.dumpImage()` and open it with `Bloodgres.fromImage(bytes)`. The bytes also work with the CLI: `bloodgres verify FILE` and `bloodgres restore --in FILE --dir DIR`.

## Wire helpers: @bloodgres/bloodgres/wire {#wire}

For proxies and tests that speak the [protocol](wire-protocol-and-troubleshooting.md) themselves.

| Export | Signature |
| --- | --- |
| `MessageWriter` | Chained methods `startup(user, database)`, `query(sql)`, `parse(name, sql)`, `bind(statement, params)`, `describe("S" \| "P", name)`, `execute()`, `closeStatement(name)`, `sync()`; `finish()` returns `Uint8Array` |
| `readMessages` | `(bytes: Uint8Array) => Generator<BackendMessage>`; `BackendMessage` is `{ tag: string, body: Uint8Array }` |
| `readError` | `(body) => BloodgresError` |
| `readFields` | `(body) => FieldInfo[]` |
| `readParameterTypes` | `(body) => number[]` |
| `readRow` | `(body, fields) => Record<string, unknown>` |
| `readCommandTag` | `(body) => string` |
| `readNotification` | `(body) => PgNotification` |
| `decodeValue` | `(bytes, oid, format?: 0 \| 1) => unknown` |
| `encodeParam` | `(value, oid) => EncodedParam`: `{ data, binary }` or `null` |
| `Oid` | Constants such as `Oid.INT4` (23) and `Oid.VECTOR` (16385) |
| `BloodgresError` | `new (message, code, routine?, severity?, options?)` |

```js
import { Bloodgres } from "@bloodgres/bloodgres";
import { MessageWriter, readMessages } from "@bloodgres/bloodgres/wire";

const db = await Bloodgres.create();
const reply = db.execProtocolRaw(new MessageWriter().query("SELECT 1").finish());
console.log([...readMessages(reply)].map((m) => m.tag).join("")); // TDCZ
db.close();
```

DO NOT send a startup message to `execProtocolRaw`: the session is already started.

## WebAssembly ABI {#wasm-abi}

For hosts without JavaScript. The module imports nothing. Pointers and lengths are `i32`, handles are `i64`. Call `__wasm_call_ctors` once first. Status codes: [C ABI](c-abi-and-connectors.md#status-codes).

| Export | Parameters | Meaning |
| --- | --- | --- |
| `memory` | | Linear memory |
| `__wasm_call_ctors` | | Initialize |
| `blood_alloc` | `size, align` → pointer | Allocate a buffer |
| `blood_free` | `pointer, size` | Free it |
| `__blood_last_trap_ptr` | → pointer | The last trap: its kind as an i32, then two numbers of the place, which are 0 unless the module was built with `BLOODGRES_WASM_TRAP_SITES=1` |
| `bloodgres_abi_version` | → `1` | |
| `bloodgres_wasm_set_time_ns` | `i64` nanoseconds since 1970 | Set the clock. Call it before each request; the time is 1970 until then |
| `bloodgres_engine_open` | path, length, out handle | Only an empty path or `:memory:`; anything else is `-1` |
| `bloodgres_engine_close` | engine | |
| `bloodgres_engine_snapshot`, `bloodgres_engine_branch` | As in C | |
| `bloodgres_engine_dump_image`, `bloodgres_engine_load_image` | As in C | |
| `bloodgres_engine_wal_bytes` | engine | |
| `bloodgres_session_open`, `bloodgres_session_close`, `bloodgres_session_feed` | As in C | |
| `bloodgres_session_cancel` | session, out, capacity, needed | Ends a statement that waits for a lock with `55P03`. WASM only |

- There are no exports for checkpoint, archive, standby, WAL or PITR.
- After a trap, throw the instance away.
- The random source has a fixed seed. DO NOT use the backend secret key as a secret in WASM.

## Build and test the package {#develop}

| Command, in `js/` | Effect |
| --- | --- |
| `npm run build:wasm` | Builds the WASM file |
| `npm run build` | Builds `dist/*.mjs` and `dist/*.d.ts` with Deno |
| `npm test` | Node tests |
| `npm run test:deno` | Deno tests |
