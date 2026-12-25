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

- **Sessions.** `openSession()` gives a second connection to the same database, with a transaction of
  its own. Calls are synchronous, so one that would wait for another session's lock fails at once
  with SQLSTATE `55P03`; use `FOR UPDATE SKIP LOCKED`, or try again.
- **Errors** are `BloodgresError` with `code` (the SQLSTATE), `message` and `routine`.
- **Storage.** The database is in memory. Keep the result of `dumpImage()` to keep the data.
- **Drivers.** `execProtocolRaw(bytes)` speaks the PostgreSQL v3.0 wire protocol.
- **Types.** `int8` is a `number`, or a `bigint` beyond 2^53; `numeric` is a `string`; `json` and
  `jsonb` are parsed; `bytea` is a `Uint8Array`, `vector` a `Float32Array`; dates and timestamps are
  `Date`s, which hold whole milliseconds. As a `jsonb` parameter, a string is taken to be JSON text.
- **Bundlers.** If yours does not copy `dist/bloodgres.oz.wasm`, pass `wasmUrl` or `wasmBytes`.

## Working on it

`../scripts/build-wasm.sh` builds the module into `dist/`. After a change in `src/`, run
`npm run build` (it needs Deno) and commit `dist/*.mjs` and `dist/*.d.ts`. Tests: `npm test` in Node
and `npm run test:deno` in Deno.
