// Shared OPFS persistence tests, run by bloodgres.test.mjs in Node against dist/
// and by bloodgres.deno.test.ts in Deno against src/.
import assert from "node:assert/strict";

const wasmUrl = new URL("../dist/bloodgres.oz.wasm", import.meta.url);

function notFoundError(name) {
  const err = new Error(`OPFS entry not found: ${name}`);
  err.name = "NotFoundError";
  return err;
}

function delay(ms) {
  return ms > 0 ? new Promise((r) => setTimeout(r, ms)) : Promise.resolve();
}

/**
 * In-memory mock of main-thread OPFS (`FileSystemDirectoryHandle` + `createWritable()`).
 * Simulates spec-atomic swap-on-close semantics and detects concurrent writes.
 */
export function createAsyncOpfsDirectory({ writeDelayMs = 0 } = {}) {
  const files = new Map();
  let activeWritables = 0;
  let maxConcurrentWrites = 0;
  let writeCount = 0;
  let abortCount = 0;
  let failNextWrite = null;

  const makeHandle = (name) => ({
    name,
    async getFile() {
      const data = files.get(name);
      if (!data) throw notFoundError(name);
      const copy = data.slice();
      return {
        size: copy.byteLength,
        async arrayBuffer() {
          return copy.buffer;
        },
      };
    },
    async createWritable() {
      activeWritables++;
      if (activeWritables > maxConcurrentWrites) maxConcurrentWrites = activeWritables;
      let staged = new Uint8Array(0);
      let closed = false;
      return {
        async write(chunk) {
          if (closed) throw new Error("writable stream already closed");
          await delay(writeDelayMs);
          if (failNextWrite) {
            const err = failNextWrite;
            failNextWrite = null;
            throw err;
          }
          staged = new Uint8Array(chunk);
        },
        async close() {
          if (closed) return;
          closed = true;
          activeWritables--;
          writeCount++;
          files.set(name, staged.slice());
        },
        async abort() {
          if (closed) return;
          closed = true;
          activeWritables--;
          abortCount++;
        },
      };
    },
  });

  return {
    files,
    stats: () => ({ activeWritables, maxConcurrentWrites, writeCount, abortCount }),
    failNextWrite(err) {
      failNextWrite = err;
    },
    directory: {
      async getFileHandle(name, options) {
        if (!files.has(name)) {
          if (!options?.create) throw notFoundError(name);
          files.set(name, new Uint8Array(0));
        }
        return makeHandle(name);
      },
      async removeEntry(name) {
        if (!files.has(name)) throw notFoundError(name);
        files.delete(name);
      },
    },
  };
}

/**
 * In-memory mock of Dedicated Worker OPFS (`FileSystemSyncAccessHandle`).
 * Enforces exclusive per-file locks and tracks exact call sequences (`truncate`, `write`, `flush`,
 * `close`, and optional atomic `move`).
 */
export function createSyncOpfsDirectory({
  supportMove = false,
  partialChunkSize = Infinity,
  writeDelayMs = 0,
} = {}) {
  const files = new Map();
  const locked = new Set();
  const opLog = [];
  let openHandles = 0;
  let maxConcurrentHandles = 0;
  let failNextFlush = null;

  const makeHandle = (initialName) => {
    let currentName = initialName;
    const handle = {
      get name() {
        return currentName;
      },
      async createSyncAccessHandle() {
        if (locked.has(currentName)) {
          const err = new Error(`sync access handle already open for ${currentName}`);
          err.name = "NoModificationAllowedError";
          throw err;
        }
        locked.add(currentName);
        openHandles++;
        if (openHandles > maxConcurrentHandles) maxConcurrentHandles = openHandles;
        let closed = false;
        let buf = (files.get(currentName) ?? new Uint8Array(0)).slice();
        const checkOpen = () => {
          if (closed) throw new Error("sync access handle is closed");
        };
        return {
          getSize() {
            checkOpen();
            return buf.byteLength;
          },
          read(target, options = {}) {
            checkOpen();
            const at = options.at ?? 0;
            const avail = Math.max(0, buf.byteLength - at);
            const n = Math.min(target.byteLength, avail, partialChunkSize);
            target.set(buf.subarray(at, at + n), 0);
            return n;
          },
          async write(data, options = {}) {
            checkOpen();
            const at = options.at ?? 0;
            opLog.push({ op: "write", file: currentName, at, len: data.byteLength });
            await delay(writeDelayMs);
            const n = Math.min(data.byteLength, partialChunkSize);
            const end = at + n;
            if (end > buf.byteLength) {
              const grown = new Uint8Array(end);
              grown.set(buf, 0);
              buf = grown;
            }
            buf.set(data.subarray(0, n), at);
            return n;
          },
          truncate(newSize) {
            checkOpen();
            opLog.push({ op: "truncate", file: currentName, size: newSize });
            if (newSize <= buf.byteLength) {
              buf = buf.slice(0, newSize);
            } else {
              const grown = new Uint8Array(newSize);
              grown.set(buf, 0);
              buf = grown;
            }
          },
          flush() {
            checkOpen();
            opLog.push({ op: "flush", file: currentName });
            if (failNextFlush) {
              const err = failNextFlush;
              failNextFlush = null;
              throw err;
            }
            files.set(currentName, buf.slice());
          },
          close() {
            if (closed) return;
            closed = true;
            opLog.push({ op: "close", file: currentName });
            locked.delete(currentName);
            openHandles--;
          },
        };
      },
    };

    if (supportMove) {
      handle.move = async (newName) => {
        if (locked.has(currentName) || locked.has(newName)) {
          const err = new Error(`cannot move locked file ${currentName} -> ${newName}`);
          err.name = "NoModificationAllowedError";
          throw err;
        }
        const data = files.get(currentName);
        if (!data) throw notFoundError(currentName);
        opLog.push({ op: "move", from: currentName, to: newName });
        files.set(newName, data.slice());
        files.delete(currentName);
        currentName = newName;
      };
    }

    return handle;
  };

  return {
    files,
    opLog,
    stats: () => ({ openHandles, maxConcurrentHandles }),
    failNextFlush(err) {
      failNextFlush = err;
    },
    directory: {
      async getFileHandle(name, options) {
        if (!files.has(name)) {
          if (!options?.create) throw notFoundError(name);
          files.set(name, new Uint8Array(0));
        }
        return makeHandle(name);
      },
      async removeEntry(name) {
        if (!files.has(name)) throw notFoundError(name);
        files.delete(name);
      },
    },
  };
}

function seedWithHnsw(opfs) {
  opfs.exec(`
    CREATE EXTENSION vector;
    CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, title TEXT UNIQUE, embedding VECTOR(4));
    CREATE INDEX docs_vec_idx ON docs USING hnsw (embedding vector_cosine_ops);
  `);
  const vecs = [
    ["north", [1, 0, 0, 0]],
    ["east", [0, 1, 0, 0]],
    ["south", [0, 0, 1, 0]],
    ["west", [0, 0, 0, 1]],
    ["northeast", [0.7, 0.7, 0, 0]],
  ];
  for (const [title, vec] of vecs) {
    opfs.query("INSERT INTO docs (title, embedding) VALUES ($1, $2)", [title, vec]);
  }
  const other = opfs.openSession("analytics");
  other.exec("CREATE TABLE events (k TEXT, n INT4); INSERT INTO events VALUES ('boot', 1)");
  other.close();
}

function verifyWithHnsw(opfs, expectedCount = 5) {
  assert.equal(opfs.query("SELECT count(*) AS c FROM docs").rows[0].c, expectedCount);
  const near = opfs.query(
    "SELECT title, embedding <=> $1 AS dist FROM docs ORDER BY embedding <=> $1 LIMIT 2",
    [[0.72, 0.69, 0, 0]],
  ).rows;
  assert.equal(near[0].title, "northeast");
  assert.ok(near[0].dist < 0.01);
  const other = opfs.openSession("analytics");
  assert.deepEqual(other.query("SELECT k, n FROM events").rows, [{ k: "boot", n: 1 }]);
  other.close();
}

export function opfsCases({ openOpfs, OpfsBloodgres, OpfsPersistence, BloodgresError }, readFile) {
  let cachedModule;
  const getWasmModule = async () => {
    if (!cachedModule) cachedModule = await WebAssembly.compile(await readFile(wasmUrl));
    return cachedModule;
  };

  return {
    "OPFS async createWritable: create, mutate, save, close, reopen + HNSW + close({ save: true })": async () => {
      const mock = createAsyncOpfsDirectory();
      const wasmModule = await getWasmModule();

      const first = await openOpfs("main.bloodgres", { directory: mock.directory, wasmModule });
      assert.ok(first instanceof OpfsBloodgres);
      assert.equal(first.mode, "writable");
      assert.equal(first.filename, "main.bloodgres");
      assert.equal(first.restored, false);
      assert.equal(first.resetCorrupt, false);
      assert.equal(first.closed, false);

      seedWithHnsw(first);
      const savedBytes = await first.save();
      assert.ok(savedBytes > 0);
      assert.equal(mock.stats().activeWritables, 0);
      await first.close();
      assert.equal(first.closed, true);
      assert.throws(() => first.query("SELECT 1"), /closed/);
      await assert.rejects(first.save(), /closed/);
      // close() is idempotent
      await first.close();

      const second = await openOpfs("main.bloodgres", { directory: mock.directory, wasmModule });
      assert.equal(second.mode, "writable");
      assert.equal(second.restored, true);
      assert.equal(second.resetCorrupt, false);
      verifyWithHnsw(second);

      // Mutate and flush via close({ save: true })
      second.query("INSERT INTO docs (title, embedding) VALUES ($1, $2)", ["zenith", [0.5, 0.5, 0.5, 0.5]]);
      await second.close({ save: true });
      assert.equal(mock.stats().activeWritables, 0);

      const third = await openOpfs("main.bloodgres", { directory: mock.directory, wasmModule });
      assert.equal(third.restored, true);
      assert.equal(third.query("SELECT count(*) AS c FROM docs").rows[0].c, 6);
      assert.deepEqual(
        third.query("SELECT title FROM docs WHERE title = $1", ["zenith"]).rows,
        [{ title: "zenith" }],
      );
      await third.close();
    },

    "OPFS worker SyncAccessHandle (direct): truncate/write/flush/close, partial I/O + HNSW": async () => {
      const mock = createSyncOpfsDirectory({ supportMove: false, partialChunkSize: 256 });
      const wasmModule = await getWasmModule();

      const first = await openOpfs("worker.bloodgres", { directory: mock.directory, wasm: wasmModule });
      assert.equal(first.mode, "sync");
      assert.equal(first.restored, false);
      seedWithHnsw(first);
      const written = await first.save();
      assert.ok(written > 256);
      assert.equal(mock.stats().openHandles, 0);

      // Verify exact sequence: truncate(0) -> write(at: 0, ...) -> flush -> close
      const ops = mock.opLog.map((e) => e.op);
      assert.equal(ops[0], "truncate");
      assert.equal(mock.opLog[0].size, 0);
      assert.equal(ops[1], "write");
      assert.equal(mock.opLog[1].at, 0);
      assert.equal(ops[ops.length - 2], "flush");
      assert.equal(ops[ops.length - 1], "close");
      assert.ok(ops.filter((o) => o === "write").length > 1, "expected chunked writes");

      await first.close();

      const reopened = await openOpfs("worker.bloodgres", { directory: mock.directory, wasm: { wasmModule } });
      assert.equal(reopened.mode, "sync");
      assert.equal(reopened.restored, true);
      assert.equal(mock.stats().openHandles, 0);
      verifyWithHnsw(reopened);
      await reopened.close();
    },

    "OPFS worker SyncAccessHandle (atomic .tmp + move): multiple saves and reopen": async () => {
      const mock = createSyncOpfsDirectory({ supportMove: true });
      const wasmModule = await getWasmModule();

      const opfs = await openOpfs("atomic.bloodgres", { directory: mock.directory, wasmModule });
      assert.equal(opfs.mode, "sync");
      seedWithHnsw(opfs);
      await opfs.save();
      assert.equal(mock.stats().openHandles, 0);
      assert.equal(mock.files.has("atomic.bloodgres.tmp"), false);
      assert.ok(mock.opLog.some((e) => e.op === "move" && e.from === "atomic.bloodgres.tmp" && e.to === "atomic.bloodgres"));

      // Second save after move() must still work cleanly
      opfs.query("INSERT INTO docs (title, embedding) VALUES ($1, $2)", ["nadir", [-1, 0, 0, 0]]);
      await opfs.close({ save: true });
      assert.equal(mock.stats().openHandles, 0);
      assert.equal(mock.files.has("atomic.bloodgres.tmp"), false);

      const reopened = await openOpfs("atomic.bloodgres", { directory: mock.directory, wasmModule });
      assert.equal(reopened.restored, true);
      verifyWithHnsw(reopened, 6);
      await reopened.close();
    },

    "OPFS corrupt image rejects with BloodgresError(XX001) and preserves file unless resetOnCorrupt: true": async () => {
      const wasmModule = await getWasmModule();
      for (const [label, makeMock] of [
        ["writable", () => createAsyncOpfsDirectory()],
        ["sync", () => createSyncOpfsDirectory({ supportMove: true })],
      ]) {
        const mock = makeMock();
        const db = await openOpfs("corrupt.db", { directory: mock.directory, wasmModule });
        db.exec("CREATE TABLE items (id INT4 PRIMARY KEY); INSERT INTO items VALUES (42)");
        await db.close({ save: true });

        // Corrupt a byte in the middle of the persisted snapshot
        const raw = mock.files.get("corrupt.db").slice();
        raw[raw.length >> 1] ^= 0xff;
        mock.files.set("corrupt.db", raw.slice());

        await assert.rejects(
          openOpfs("corrupt.db", { directory: mock.directory, wasmModule }),
          (err) => {
            assert.ok(err instanceof BloodgresError, `${label}: expected BloodgresError, got ${err}`);
            assert.equal(err.code, "XX001");
            return true;
          },
        );
        // Must NOT have silently wiped or altered the corrupt file
        assert.deepEqual(mock.files.get("corrupt.db"), raw, `${label}: corrupt file was mutated`);

        // Explicit resetOnCorrupt: true replaces the corrupt image with a fresh DB
        const recovered = await openOpfs("corrupt.db", {
          directory: mock.directory,
          wasmModule,
          resetOnCorrupt: true,
        });
        assert.equal(recovered.restored, false);
        assert.equal(recovered.resetCorrupt, true);
        recovered.exec("CREATE TABLE fresh (v INT4); INSERT INTO fresh VALUES (7)");
        await recovered.close({ save: false });

        // Even closing without save, reopening without resetOnCorrupt must succeed (corrupt file was replaced)
        const clean = await openOpfs("corrupt.db", { directory: mock.directory, wasmModule });
        assert.equal(clean.restored, true);
        assert.equal(clean.resetCorrupt, false);
        await clean.close();
      }
    },

    "OPFS serializes concurrent save() calls without interleaving or corruption": async () => {
      const wasmModule = await getWasmModule();
      for (const [label, makeMock] of [
        ["writable", () => createAsyncOpfsDirectory({ writeDelayMs: 5 })],
        ["sync-direct", () => createSyncOpfsDirectory({ supportMove: false, writeDelayMs: 3 })],
        ["sync-move", () => createSyncOpfsDirectory({ supportMove: true, writeDelayMs: 3 })],
      ]) {
        const mock = makeMock();
        const opfs = await openOpfs("concurrent.db", { directory: mock.directory, wasmModule });
        opfs.exec("CREATE TABLE seq (n INT4 PRIMARY KEY)");

        const saves = [];
        for (let i = 1; i <= 8; i++) {
          opfs.query("INSERT INTO seq VALUES ($1)", [i]);
          saves.push(opfs.save());
        }
        const sizes = await Promise.all(saves);
        assert.equal(sizes.length, 8);
        assert.ok(sizes.every((s) => s > 0), `${label}: all saves returned >0 bytes`);

        const st = mock.stats();
        if ("maxConcurrentWrites" in st) {
          assert.equal(st.maxConcurrentWrites, 1, `${label}: concurrent writes overlapped`);
          assert.equal(st.activeWritables, 0);
        } else {
          assert.equal(st.maxConcurrentHandles, 1, `${label}: concurrent sync handles overlapped`);
          assert.equal(st.openHandles, 0);
        }

        // In-flight save followed immediately by close() must drain cleanly before closing DB
        opfs.query("INSERT INTO seq VALUES ($1)", [9]);
        const lastSave = opfs.save();
        const closing = opfs.close();
        const [lastBytes] = await Promise.all([lastSave, closing]);
        assert.ok(lastBytes > 0);

        const reopened = await openOpfs("concurrent.db", { directory: mock.directory, wasmModule });
        assert.deepEqual(
          reopened.query("SELECT n FROM seq ORDER BY n").rows.map((r) => r.n),
          [1, 2, 3, 4, 5, 6, 7, 8, 9],
          `${label}: missing rows after concurrent saves`,
        );
        await reopened.close();
      }
    },

    "OPFS write error aborts cleanly without corrupting previous snapshot and recovers": async () => {
      const wasmModule = await getWasmModule();

      // Writable path: abort() preserves previous valid snapshot
      const asyncMock = createAsyncOpfsDirectory();
      const a = await openOpfs("recover-async.db", { directory: asyncMock.directory, wasmModule });
      a.exec("CREATE TABLE t (v INT4); INSERT INTO t VALUES (1)");
      await a.save();
      a.exec("INSERT INTO t VALUES (2)");
      asyncMock.failNextWrite(new Error("QuotaExceededError"));
      await assert.rejects(a.save(), /QuotaExceededError/);
      assert.equal(asyncMock.stats().activeWritables, 0);
      assert.equal(asyncMock.stats().abortCount, 1);
      // Disk still holds the valid 1-row snapshot
      const probe = await openOpfs("recover-async.db", { directory: asyncMock.directory, wasmModule });
      assert.deepEqual(probe.query("SELECT v FROM t").rows, [{ v: 1 }]);
      await probe.close();
      // Subsequent save succeeds
      assert.ok(await a.save() > 0);
      await a.close();

      // Sync + move path: failed flush cleans up .tmp and closes handle
      const syncMock = createSyncOpfsDirectory({ supportMove: true });
      const s = await openOpfs("recover-sync.db", { directory: syncMock.directory, wasmModule });
      s.exec("CREATE TABLE t (v INT4); INSERT INTO t VALUES (10)");
      await s.save();
      s.exec("INSERT INTO t VALUES (20)");
      syncMock.failNextFlush(new Error("disk full"));
      await assert.rejects(s.save(), /disk full/);
      assert.equal(syncMock.stats().openHandles, 0);
      assert.equal(syncMock.files.has("recover-sync.db.tmp"), false);
      // Subsequent save succeeds
      await s.close({ save: true });
      const reopened = await openOpfs("recover-sync.db", { directory: syncMock.directory, wasmModule });
      assert.deepEqual(reopened.query("SELECT v FROM t ORDER BY v").rows, [{ v: 10 }, { v: 20 }]);
      await reopened.close();
    },

    "OPFS open/save/close cycles leak zero handles or sessions": async () => {
      const wasmModule = await getWasmModule();
      for (const [label, makeMock] of [
        ["writable", () => createAsyncOpfsDirectory()],
        ["sync", () => createSyncOpfsDirectory({ supportMove: true })],
      ]) {
        const mock = makeMock();
        const cycles = 20;
        for (let i = 1; i <= cycles; i++) {
          const opfs = await openOpfs("cycle.db", { directory: mock.directory, wasmModule });
          if (i === 1) {
            opfs.exec("CREATE TABLE log (id INT4 PRIMARY KEY, payload TEXT)");
          }
          opfs.query("INSERT INTO log VALUES ($1, $2)", [i, "x".repeat(512)]);
          await opfs.save();
          await opfs.close();
          assert.equal(opfs.closed, true);
          const st = mock.stats();
          if ("activeWritables" in st) assert.equal(st.activeWritables, 0, `${label} cycle ${i}`);
          else assert.equal(st.openHandles, 0, `${label} cycle ${i}`);
        }
        const finalDb = await openOpfs("cycle.db", { directory: mock.directory, wasmModule });
        assert.equal(finalDb.query("SELECT count(*) AS c FROM log").rows[0].c, cycles);
        await finalDb.close();
      }
    },

    "OPFS validation, empty file, mode checks and standalone OpfsPersistence": async () => {
      const wasmModule = await getWasmModule();
      const asyncMock = createAsyncOpfsDirectory();
      const syncMock = createSyncOpfsDirectory();

      for (const bad of ["", ".", "..", "a/b", "a\\b", "a\0b"]) {
        await assert.rejects(openOpfs(bad, { directory: asyncMock.directory, wasmModule }), TypeError);
      }
      await assert.rejects(openOpfs("x.db", { directory: asyncMock.directory, mode: "sync", wasmModule }), /createSyncAccessHandle/);
      await assert.rejects(openOpfs("x.db", { directory: syncMock.directory, mode: "writable", wasmModule }), /createWritable/);

      // Pre-existing 0-byte file opens as a fresh DB
      asyncMock.files.set("empty.db", new Uint8Array(0));
      const fresh = await openOpfs("empty.db", { directory: asyncMock.directory, wasmModule });
      assert.equal(fresh.restored, false);
      await fresh.close();

      // Standalone OpfsPersistence read/write/remove
      const store = await OpfsPersistence.open("raw.bin", { directory: syncMock.directory });
      assert.equal(store.mode, "sync");
      assert.equal((await store.read()).byteLength, 0);
      const data = new Uint8Array([1, 2, 3, 4, 5]);
      assert.equal(await store.write(data), 5);
      assert.deepEqual(await store.read(), data);
      await store.remove();
      assert.equal(syncMock.files.has("raw.bin"), false);
    },
  };
}
