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

// Persistence: bytes with a checksum, for a file, OPFS or IndexedDB.
const image = db.dumpImage();
db.close();
const again = await Bloodgres.fromImage(image);
```

## Browser OPFS persistence

Use `openOpfs` (also exported from `@bloodgres/bloodgres/opfs`) to persist snapshots in the
browser's Origin Private File System. It automatically selects the fastest available backend:

- **Dedicated Workers:** `FileSystemSyncAccessHandle` (`truncate(0)` -> `write` -> `flush()` -> `close()`, using `<name>.tmp` + atomic `move()` where supported).
- **Main thread:** `FileSystemFileHandle.createWritable()` (spec-atomic swap on `close()`).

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

- Missing or 0-byte files start a fresh database (`opfs.restored === false`).
- Corrupt images reject with `BloodgresError` (`code === "XX001"`) without modifying the file; pass
  `{ resetOnCorrupt: true }` to replace a corrupt file with a fresh database.
- Pass `{ directory }` to store under a subdirectory or inject a custom `OpfsDirectoryLike` in tests.
- All OPFS interfaces (`OpfsDirectoryLike`, `OpfsFileHandleLike`, `OpfsSyncAccessHandleLike`,
  `OpfsWritableStreamLike`) are narrow structural types with no DOM lib globals required.

## Notes

- **Sessions.** `openSession()` gives a second connection to the same database, with a transaction of
  its own. Calls are synchronous, so one that would wait for another session's lock fails at once
  with SQLSTATE `55P03`; use `FOR UPDATE SKIP LOCKED`, or try again.
- **Errors** are `BloodgresError` with `code` (the SQLSTATE), `message` and `routine`.
- **Storage.** The database is in memory. Keep the result of `dumpImage()` (or use `openOpfs()`) to
  keep the data.
- **Drivers.** `execProtocolRaw(bytes)` speaks the PostgreSQL v3.0 wire protocol.
- **Types.** `int8` is a `number`, or a `bigint` beyond 2^53; `numeric` is a `string`; `json` and
  `jsonb` are parsed; `bytea` is a `Uint8Array`, `vector` a `Float32Array`; dates and timestamps are
  `Date`s, which hold whole milliseconds. As a `jsonb` parameter, a string is taken to be JSON text.
- **Bundlers.** If yours does not copy `dist/bloodgres.oz.wasm`, pass `wasmUrl` or `wasmBytes`.

## Working on it

`../scripts/build-wasm.sh` builds the module into `dist/`. After a change in `src/`, run
`npm run build` (it needs Deno) and commit `dist/*.mjs` and `dist/*.d.ts`. Tests: `npm test` in Node,
`npm run test:deno` in Deno, and `deno check src/mod.ts src/opfs.ts src/wire.ts`.
