# @bloodgres/bloodgres

An embedded PostgreSQL-compatible database in one WebAssembly module, for browsers, Node 18+ and
Deno. No dependencies, no server, and nothing imported from the host.

```ts
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
db.exec("CREATE TABLE users (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL)");
db.query("INSERT INTO users (name) VALUES ($1)", ["Ada"]);
db.query("SELECT * FROM users WHERE id = $1", [1]).rows; // [{ id: 1, name: "Ada" }]

// A transaction, committed when the function returns and rolled back when it throws.
await db.transaction((tx) => tx.query("UPDATE users SET name = $1", ["Grace"]));

// Copies for tests: each branch is a database of its own.
const seeded = db.snapshot();
const branch = db.branch(seeded);
branch.exec("DELETE FROM users");
branch.close();
seeded.free(); // or `using seeded = db.snapshot()`

// Persistence: bytes with a checksum, for a file, OPFS or IndexedDB.
const image = db.dumpImage();
db.close();
const again = await Bloodgres.fromImage(image);
```

## Browser OPFS persistence

Use `openOpfs` (also exported from `@bloodgres/bloodgres/opfs`) to persist snapshots in the
browser's Origin Private File System. It automatically selects the fastest available backend:

- **Dedicated Workers:** `FileSystemSyncAccessHandle` (private temp file `.bloodgres-tmp-<random>-<name>` + atomic `move()` where supported; otherwise dual-slot A/B checksummed envelopes so a mid-write failure or `QuotaExceededError` never destroys the last committed database).
- **Main thread:** `FileSystemFileHandle.createWritable()` (spec-atomic swap on `close()`).
- **Cross-tab serialization:** Uses Web Locks (`navigator.locks.request(...)`) when available to serialize multi-tab / multi-instance access to the same OPFS file.

```ts
import { openOpfs } from "@bloodgres/bloodgres";

const opfs = await openOpfs("app.bloodgres");
opfs.exec("CREATE TABLE IF NOT EXISTS notes (id BIGSERIAL PRIMARY KEY, body TEXT)");
opfs.query("INSERT INTO notes (body) VALUES ($1)", ["saved in OPFS"]);

// Concurrent save() calls are serialized so writes never interleave.
const bytesWritten = await opfs.save();

// Optionally flush a final snapshot before closing the database.
await opfs.close({ save: true });
```

- Missing (brand-new) files start a fresh database (`opfs.restored === false`). The file is created by
  the first `save()`: a database that is opened and never saved leaves nothing behind.
- If a save fails or the tab is closed in the middle of it, at any step, the next `openOpfs()` finds the
  last saved database. A save that resolved is never undone by files of an earlier one.
- Existing 0-byte truncated files or corrupt images reject with `BloodgresError` (`code === "XX001"`)
  without modifying the file; pass `{ resetOnCorrupt: true }` to replace a corrupt file with a fresh
  database. Images written by a newer Bloodgres format version reject with SQLSTATE `0A000` and are
  never wiped by `resetOnCorrupt: true`.
- Pass `{ directory }` to store under a subdirectory or inject a custom `OpfsDirectoryLike` in tests.
  Filenames starting with `.bloodgres-tmp-` or `.bloodgres-slot-` are reserved.
- All OPFS interfaces (`OpfsDirectoryLike`, `OpfsFileHandleLike`, `OpfsSyncAccessHandleLike`,
  `OpfsWritableStreamLike`) are narrow structural types with no DOM lib globals required.

## Notes

- **Sessions.** `openSession()` gives a second connection to the same database, with a transaction of
  its own. Calls are synchronous, so one that would wait for another session's lock fails at once
  with SQLSTATE `55P03`; use `FOR UPDATE SKIP LOCKED`, or try again.
- **Errors** are `BloodgresError` with `code` (the SQLSTATE), `message` and `routine`.
- **Snapshots.** `db.snapshot()` returns a `BloodgresSnapshot`; `free()`, `dispose()` or `using` end
  its use. The WebAssembly module has no call to release a single snapshot yet, so the rows that only a
  snapshot still needs stay in memory until the database is closed. Up to 0.6.1 `snapshot()` returned a
  number: that is `snapshot.id` now, and `branch()` accepts both.
- **Storage.** The database is in memory. Keep the result of `dumpImage()` (or use `openOpfs()`) to
  keep the data.
- **Drivers.** `execProtocolRaw(bytes)` speaks the PostgreSQL v3.0 wire protocol.
- **Types.** `int8` is a `number`, or a `bigint` beyond 2^53; `numeric` is a `string`; `json` and
  `jsonb` are parsed; `bytea` is a `Uint8Array`, `vector` a `Float32Array`; dates and timestamps are
  `Date`s, which hold whole milliseconds. As a `jsonb` parameter, a string is taken to be JSON text.
- **Timeouts & Clock (`statement_timeout`).** Because the WebAssembly module is freestanding with
  zero host imports, it receives wall-clock time via a host-pushed `HostClock`
  (`bloodgres_wasm_set_time_ns`) at the start of each call rather than reading a monotonic OS clock
  mid-execution. Wall-clock `statement_timeout` therefore enforces elapsed wall time in native
  builds, while WASM builds rely on execution step limits rather than mid-query wall-clock checks.
- **Bundlers.** If yours does not copy `dist/bloodgres.oz.wasm`, pass `wasmUrl` or `wasmBytes`.

## Working on it

`../scripts/build-wasm.sh` builds the module into `dist/`. After a change in `src/`, run
`npm run build` (it needs Deno) and commit `dist/*.mjs` and `dist/*.d.ts`. Tests: `npm test` in Node,
`npm run test:deno` in Deno, and `deno check src/mod.ts src/opfs.ts src/wire.ts`.
