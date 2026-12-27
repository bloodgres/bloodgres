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
  supportRemove = true,
  immediateCommit = false,
  partialChunkSize = Infinity,
  writeDelayMs = 0,
} = {}) {
  const files = new Map();
  const locked = new Set();
  const opLog = [];
  let openHandles = 0;
  let maxConcurrentHandles = 0;
  let failNextFlush = null;
  let failWriteSpec = null; // { remainingWritesBeforeFail: number, error: Error }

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
            if (failWriteSpec) {
              if (failWriteSpec.remainingWritesBeforeFail <= 0) {
                const err = failWriteSpec.error;
                failWriteSpec = null;
                throw err;
              }
              failWriteSpec.remainingWritesBeforeFail--;
            }
            const n = Math.min(data.byteLength, partialChunkSize);
            const end = at + n;
            if (end > buf.byteLength) {
              const grown = new Uint8Array(end);
              grown.set(buf, 0);
              buf = grown;
            }
            buf.set(data.subarray(0, n), at);
            if (immediateCommit) {
              files.set(currentName, buf.slice());
            }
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
            if (immediateCommit) {
              files.set(currentName, buf.slice());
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

  const directory = {
    async getFileHandle(name, options) {
      if (!files.has(name)) {
        if (!options?.create) throw notFoundError(name);
        files.set(name, new Uint8Array(0));
      }
      return makeHandle(name);
    },
  };
  if (supportRemove) {
    directory.removeEntry = async (name) => {
      if (!files.has(name)) throw notFoundError(name);
      files.delete(name);
    };
  }

  return {
    files,
    opLog,
    stats: () => ({ openHandles, maxConcurrentHandles }),
    failNextFlush(err) {
      failNextFlush = err;
    },
    failNextWrite(err, remainingWritesBeforeFail = 0) {
      failWriteSpec = { remainingWritesBeforeFail, error: err };
    },
    directory,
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

    "OPFS worker SyncAccessHandle (dual-slot A/B without move): partial I/O + HNSW": async () => {
      const mock = createSyncOpfsDirectory({ supportMove: false, partialChunkSize: 256 });
      const wasmModule = await getWasmModule();

      const first = await openOpfs("worker.bloodgres", { directory: mock.directory, wasm: wasmModule });
      assert.equal(first.mode, "sync");
      assert.equal(first.restored, false);
      seedWithHnsw(first);
      const written = await first.save();
      assert.ok(written > 256);
      assert.equal(mock.stats().openHandles, 0);

      // Verify slot A write sequence: truncate(0) -> chunked writes -> flush -> close
      const slotAOps = mock.opLog.filter((e) => e.file === ".bloodgres-slot-a-worker.bloodgres");
      assert.equal(slotAOps[0].op, "truncate");
      assert.equal(slotAOps[0].size, 0);
      assert.equal(slotAOps[1].op, "write");
      assert.equal(slotAOps[1].at, 0);
      assert.equal(slotAOps[slotAOps.length - 2].op, "flush");
      assert.equal(slotAOps[slotAOps.length - 1].op, "close");
      assert.ok(slotAOps.filter((o) => o.op === "write").length > 1, "expected chunked writes");

      // Second save writes to slot B without truncating slot A
      first.query("INSERT INTO docs (title, embedding) VALUES ($1, $2)", ["zenith", [0.5, 0.5, 0.5, 0.5]]);
      await first.save();
      assert.ok(mock.files.has(".bloodgres-slot-a-worker.bloodgres"));
      assert.ok(mock.files.has(".bloodgres-slot-b-worker.bloodgres"));

      await first.close();

      const reopened = await openOpfs("worker.bloodgres", { directory: mock.directory, wasm: { wasmModule } });
      assert.equal(reopened.mode, "sync");
      assert.equal(reopened.restored, true);
      assert.equal(mock.stats().openHandles, 0);
      verifyWithHnsw(reopened, 6);
      await reopened.close();
    },

    "OPFS worker SyncAccessHandle (atomic private tmp + move): multiple saves and reopen": async () => {
      const mock = createSyncOpfsDirectory({ supportMove: true });
      const wasmModule = await getWasmModule();

      const opfs = await openOpfs("atomic.bloodgres", { directory: mock.directory, wasmModule });
      assert.equal(opfs.mode, "sync");
      seedWithHnsw(opfs);
      await opfs.save();
      assert.equal(mock.stats().openHandles, 0);
      const tmpPattern = /^\.bloodgres-tmp-[0-9a-f]{24}-atomic\.bloodgres$/;
      assert.equal([...mock.files.keys()].some((k) => k.startsWith(".bloodgres-tmp-")), false);
      assert.ok(mock.opLog.some((e) => e.op === "move" && tmpPattern.test(e.from) && e.to === "atomic.bloodgres"));

      // Second save after move() must still work cleanly
      opfs.query("INSERT INTO docs (title, embedding) VALUES ($1, $2)", ["nadir", [-1, 0, 0, 0]]);
      await opfs.close({ save: true });
      assert.equal(mock.stats().openHandles, 0);
      assert.equal([...mock.files.keys()].some((k) => k.startsWith(".bloodgres-tmp-")), false);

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

      // Sync + move path: failed flush cleans up private temp file and closes handle
      const syncMock = createSyncOpfsDirectory({ supportMove: true });
      const s = await openOpfs("recover-sync.db", { directory: syncMock.directory, wasmModule });
      s.exec("CREATE TABLE t (v INT4); INSERT INTO t VALUES (10)");
      await s.save();
      s.exec("INSERT INTO t VALUES (20)");
      syncMock.failNextFlush(new Error("disk full"));
      await assert.rejects(s.save(), /disk full/);
      assert.equal(syncMock.stats().openHandles, 0);
      assert.equal([...syncMock.files.keys()].some((k) => k.startsWith(".bloodgres-tmp-")), false);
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

    "OPFS validation, existing 0-byte file, mode checks and standalone OpfsPersistence": async () => {
      const wasmModule = await getWasmModule();
      const asyncMock = createAsyncOpfsDirectory();
      const syncMock = createSyncOpfsDirectory();

      for (const bad of [
        "",
        ".",
        "..",
        "a/b",
        "a\\b",
        "a\0b",
        ".bloodgres-tmp-abc",
        ".bloodgres-slot-a-db",
        ".bloodgres-slot-b-db",
      ]) {
        await assert.rejects(openOpfs(bad, { directory: asyncMock.directory, wasmModule }), TypeError);
        await assert.rejects(OpfsPersistence.open(bad, { directory: asyncMock.directory }), TypeError);
      }
      await assert.rejects(openOpfs("x.db", { directory: asyncMock.directory, mode: "sync", wasmModule }), /createSyncAccessHandle/);
      await assert.rejects(openOpfs("x.db", { directory: syncMock.directory, mode: "writable", wasmModule }), /createWritable/);

      // H6: Pre-existing 0-byte file MUST be treated as corrupt (XX001) unless resetOnCorrupt: true
      for (const [label, makeMock] of [
        ["writable", () => createAsyncOpfsDirectory()],
        ["sync-move", () => createSyncOpfsDirectory({ supportMove: true })],
        ["sync-dual-slot", () => createSyncOpfsDirectory({ supportMove: false })],
      ]) {
        const mock = makeMock();
        mock.files.set("truncated.db", new Uint8Array(0));
        await assert.rejects(
          openOpfs("truncated.db", { directory: mock.directory, wasmModule }),
          (err) => {
            assert.ok(err instanceof BloodgresError, `${label}: expected BloodgresError, got ${err}`);
            assert.equal(err.code, "XX001");
            return true;
          },
        );
        // Must remain untouched (0 bytes) when resetOnCorrupt is not set
        assert.equal(mock.files.get("truncated.db").byteLength, 0, `${label}: truncated file was modified`);

        // With resetOnCorrupt: true, replaces truncated 0-byte file with a fresh valid DB
        const recovered = await openOpfs("truncated.db", {
          directory: mock.directory,
          wasmModule,
          resetOnCorrupt: true,
        });
        assert.equal(recovered.restored, false);
        assert.equal(recovered.resetCorrupt, true);
        await recovered.close();

        // Reopening without resetOnCorrupt now succeeds because a valid DB image was written
        const reopened = await openOpfs("truncated.db", { directory: mock.directory, wasmModule });
        assert.equal(reopened.restored, true);
        assert.equal(reopened.resetCorrupt, false);
        await reopened.close();
      }

      // Standalone OpfsPersistence read/write/remove (cleans up slot files too)
      const store = await OpfsPersistence.open("raw.bin", { directory: syncMock.directory });
      assert.equal(store.mode, "sync");
      assert.equal((await store.read()).byteLength, 0);
      const data = new Uint8Array([1, 2, 3, 4, 5]);
      assert.equal(await store.write(data), 5);
      assert.deepEqual(await store.read(), data);
      await store.remove();
      assert.equal(syncMock.files.has("raw.bin"), false);
      assert.equal(syncMock.files.has(".bloodgres-slot-a-raw.bin"), false);
      assert.equal(syncMock.files.has(".bloodgres-slot-b-raw.bin"), false);
    },

    "H6: sync mode without move() preserves last committed DB on mid-write QuotaExceededError and flush failure": async () => {
      const wasmModule = await getWasmModule();
      for (const supportRemove of [true, false]) {
        const mock = createSyncOpfsDirectory({
          supportMove: false,
          supportRemove,
          immediateCommit: true,
          partialChunkSize: 128,
        });
        const db = await openOpfs("ab.db", { directory: mock.directory, wasmModule });
        db.exec("CREATE TABLE items (id INT4 PRIMARY KEY, note TEXT)");
        db.query("INSERT INTO items VALUES (1, 'v1')");
        await db.save(); // slot A, gen 1

        db.query("INSERT INTO items VALUES (2, 'v2')");
        await db.save(); // slot B, gen 2

        // Trigger a mid-write QuotaExceededError AFTER truncate(0) and 1 partial chunk write to slot A
        db.query("INSERT INTO items VALUES (3, 'v3-failed-mid-write')");
        const quotaErr = new Error("QuotaExceededError");
        quotaErr.name = "QuotaExceededError";
        mock.failNextWrite(quotaErr, 1);
        await assert.rejects(db.save(), /QuotaExceededError/);
        assert.equal(mock.stats().openHandles, 0);

        // Reopen must still have the complete committed v2 database (from slot B)!
        const afterMidWrite = await openOpfs("ab.db", { directory: mock.directory, wasmModule });
        assert.equal(afterMidWrite.restored, true);
        assert.deepEqual(
          afterMidWrite.query("SELECT id, note FROM items ORDER BY id").rows,
          [{ id: 1, note: "v1" }, { id: 2, note: "v2" }],
        );
        await afterMidWrite.close();

        // Also test flush failure on slot A: v2 must STILL remain intact
        mock.failNextFlush(new Error("flush I/O error"));
        await assert.rejects(db.save(), /flush I\/O error/);
        const afterFlushFail = await openOpfs("ab.db", { directory: mock.directory, wasmModule });
        assert.deepEqual(
          afterFlushFail.query("SELECT id, note FROM items ORDER BY id").rows,
          [{ id: 1, note: "v1" }, { id: 2, note: "v2" }],
        );
        await afterFlushFail.close();

        // Retry save succeeds and commits v3 to slot A (gen 3)
        await db.close({ save: true });
        const finalDb = await openOpfs("ab.db", { directory: mock.directory, wasmModule });
        assert.deepEqual(
          finalDb.query("SELECT id, note FROM items ORDER BY id").rows,
          [{ id: 1, note: "v1" }, { id: 2, note: "v2" }, { id: 3, note: "v3-failed-mid-write" }],
        );
        await finalDb.close();
      }

      // Legacy primary file migrated into sync-without-move: mid-write failure on first dual-slot
      // save leaves the original primary file intact!
      const migMock = createSyncOpfsDirectory({
        supportMove: true,
        immediateCommit: true,
        partialChunkSize: 128,
      });
      const seeded = await openOpfs("legacy.db", { directory: migMock.directory, wasmModule });
      seeded.exec("CREATE TABLE t (v INT4); INSERT INTO t VALUES (100)");
      await seeded.close({ save: true });
      const legacyBytes = migMock.files.get("legacy.db").slice();

      const noMoveMock = createSyncOpfsDirectory({
        supportMove: false,
        supportRemove: false,
        immediateCommit: true,
        partialChunkSize: 128,
      });
      noMoveMock.files.set("legacy.db", legacyBytes);
      const migrated = await openOpfs("legacy.db", { directory: noMoveMock.directory, wasmModule });
      assert.equal(migrated.restored, true);
      migrated.exec("INSERT INTO t VALUES (200)");
      noMoveMock.failNextWrite(new Error("QuotaExceededError"), 1);
      await assert.rejects(migrated.save(), /QuotaExceededError/);

      // Reopen still recovers original legacy DB!
      const intact = await openOpfs("legacy.db", { directory: noMoveMock.directory, wasmModule });
      assert.deepEqual(intact.query("SELECT v FROM t").rows, [{ v: 100 }]);
      await intact.close();

      // Completing save succeeds and subsequent reopen sees both rows
      await migrated.close({ save: true });
      const upgraded = await openOpfs("legacy.db", { directory: noMoveMock.directory, wasmModule });
      assert.deepEqual(upgraded.query("SELECT v FROM t ORDER BY v").rows, [{ v: 100 }, { v: 200 }]);
      await upgraded.close();

      // Corrupting BOTH slots rejects with XX001 and recovers with resetOnCorrupt: true
      for (const slot of [".bloodgres-slot-a-legacy.db", ".bloodgres-slot-b-legacy.db"]) {
        if (noMoveMock.files.has(slot)) {
          const b = noMoveMock.files.get(slot).slice();
          b[b.length >> 1] ^= 0xff;
          noMoveMock.files.set(slot, b);
        }
      }
      await assert.rejects(
        openOpfs("legacy.db", { directory: noMoveMock.directory, wasmModule }),
        (err) => err instanceof BloodgresError && err.code === "XX001",
      );
      const resetDb = await openOpfs("legacy.db", {
        directory: noMoveMock.directory,
        wasmModule,
        resetOnCorrupt: true,
      });
      assert.equal(resetDb.restored, false);
      assert.equal(resetDb.resetCorrupt, true);
      await resetDb.close();
    },

    "M9: close({ save: true }) keeps DB open and recoverable if save fails": async () => {
      const wasmModule = await getWasmModule();
      for (const [label, makeMock, failSave] of [
        ["writable", () => createAsyncOpfsDirectory(), (m, e) => m.failNextWrite(e)],
        ["sync-move", () => createSyncOpfsDirectory({ supportMove: true }), (m, e) => m.failNextFlush(e)],
        ["sync-dual-slot", () => createSyncOpfsDirectory({ supportMove: false }), (m, e) => m.failNextFlush(e)],
      ]) {
        const mock = makeMock();
        const opfs = await openOpfs("close-fail.db", { directory: mock.directory, wasmModule });
        opfs.exec("CREATE TABLE notes (id INT4 PRIMARY KEY, body TEXT)");
        opfs.query("INSERT INTO notes VALUES (1, 'persisted')");
        await opfs.save();

        opfs.query("INSERT INTO notes VALUES (2, 'unsaved')");
        failSave(mock, new Error("QuotaExceededError"));
        await assert.rejects(opfs.close({ save: true }), /QuotaExceededError/, `${label}: expected rejection`);

        // DB must still be open and usable!
        assert.equal(opfs.closed, false, `${label}: DB closed despite failed save`);
        assert.deepEqual(
          opfs.query("SELECT id, body FROM notes ORDER BY id").rows,
          [{ id: 1, body: "persisted" }, { id: 2, body: "unsaved" }],
          `${label}: live data lost after failed close({ save: true })`,
        );
        const rescuedImage = opfs.dumpImage();
        assert.ok(rescuedImage.byteLength > 0, `${label}: dumpImage failed`);

        // Retry save() works
        assert.ok(await opfs.save() > 0, `${label}: retry save() failed`);

        // Another failed close({ save: true }) still allows close({ save: false })
        opfs.query("INSERT INTO notes VALUES (3, 'drop-me')");
        failSave(mock, new Error("disk full"));
        await assert.rejects(opfs.close({ save: true }), /disk full/);
        assert.equal(opfs.closed, false);
        await opfs.close({ save: false });
        assert.equal(opfs.closed, true);

        const reopened = await openOpfs("close-fail.db", { directory: mock.directory, wasmModule });
        assert.deepEqual(
          reopened.query("SELECT id, body FROM notes ORDER BY id").rows,
          [{ id: 1, body: "persisted" }, { id: 2, body: "unsaved" }],
        );
        await reopened.close();
      }
    },

    "M10: resetOnCorrupt never wipes databases from a newer snapshot format version (0A000)": async () => {
      const wasmModule = await getWasmModule();
      for (const [label, makeMock] of [
        ["writable", () => createAsyncOpfsDirectory()],
        ["sync-move", () => createSyncOpfsDirectory({ supportMove: true })],
      ]) {
        const mock = makeMock();
        const db = await openOpfs("future.db", { directory: mock.directory, wasmModule });
        db.exec("CREATE TABLE t (x INT4); INSERT INTO t VALUES (1)");
        await db.close({ save: true });

        // Bump u32 LE format version from 1 -> 2
        const v2 = mock.files.get("future.db").slice();
        new DataView(v2.buffer, v2.byteOffset, v2.byteLength).setUint32(8, 2, true);
        mock.files.set("future.db", v2.slice());

        await assert.rejects(
          openOpfs("future.db", { directory: mock.directory, wasmModule, resetOnCorrupt: true }),
          (err) => {
            assert.ok(err instanceof BloodgresError, `${label}: expected BloodgresError, got ${err}`);
            assert.equal(err.code, "0A000");
            return true;
          },
        );
        assert.deepEqual(mock.files.get("future.db"), v2, `${label}: v2 database was wiped by resetOnCorrupt!`);

        // Also check future magic "BGDB0002"
        const magicV2 = mock.files.get("future.db").slice();
        magicV2[7] = "2".charCodeAt(0);
        mock.files.set("future.db", magicV2.slice());
        await assert.rejects(
          openOpfs("future.db", { directory: mock.directory, wasmModule, resetOnCorrupt: true }),
          (err) => err instanceof BloodgresError && err.code === "0A000",
        );
        assert.deepEqual(mock.files.get("future.db"), magicV2, `${label}: BGDB0002 database was wiped!`);
      }
    },

    "M11: saving 'app' never clobbers a sibling database named 'app.tmp'": async () => {
      const wasmModule = await getWasmModule();
      const mock = createSyncOpfsDirectory({ supportMove: true });

      const tmpDb = await openOpfs("app.tmp", { directory: mock.directory, wasmModule });
      tmpDb.exec("CREATE TABLE who (name TEXT); INSERT INTO who VALUES ('app.tmp-owner')");
      await tmpDb.close({ save: true });

      const appDb = await openOpfs("app", { directory: mock.directory, wasmModule });
      appDb.exec("CREATE TABLE who (name TEXT); INSERT INTO who VALUES ('app-owner')");
      await appDb.save();

      // Even when a save of 'app' fails and cleans up its temp file, 'app.tmp' stays untouched!
      appDb.exec("INSERT INTO who VALUES ('app-second')");
      mock.failNextFlush(new Error("injected failure"));
      await assert.rejects(appDb.save(), /injected failure/);
      await appDb.close({ save: true });

      const checkTmp = await openOpfs("app.tmp", { directory: mock.directory, wasmModule });
      assert.deepEqual(checkTmp.query("SELECT name FROM who").rows, [{ name: "app.tmp-owner" }]);
      await checkTmp.close();

      const checkApp = await openOpfs("app", { directory: mock.directory, wasmModule });
      assert.deepEqual(
        checkApp.query("SELECT name FROM who ORDER BY name").rows,
        [{ name: "app-owner" }, { name: "app-second" }],
      );
      await checkApp.close();
    },

    "Low OPFS: close({ save: true }) after close() rejects, write() copies buffer, and Web Locks serializes instances": async () => {
      const wasmModule = await getWasmModule();

      // 1. close({ save: true }) after an earlier close() MUST reject
      const mock1 = createAsyncOpfsDirectory({ writeDelayMs: 10 });
      const db1 = await openOpfs("reclose.db", { directory: mock1.directory, wasmModule });
      db1.exec("CREATE TABLE t (x INT4); INSERT INTO t VALUES (1)");
      const inFlightSave = db1.save();
      const closing = db1.close(); // closes without save once inFlightSave drains
      await assert.rejects(db1.close({ save: true }), /closed/);
      await Promise.all([inFlightSave, closing]);
      await assert.rejects(db1.close({ save: true }), /closed/);
      await db1.close(); // idempotent when save is not requested

      // 2. write() copies caller's Uint8Array synchronously before queueing
      for (const [label, makeMock] of [
        ["writable", () => createAsyncOpfsDirectory({ writeDelayMs: 10 })],
        ["sync-move", () => createSyncOpfsDirectory({ supportMove: true, writeDelayMs: 10 })],
        ["sync-dual-slot", () => createSyncOpfsDirectory({ supportMove: false, writeDelayMs: 10 })],
      ]) {
        const mock = makeMock();
        const store = await OpfsPersistence.open("bufcopy.bin", { directory: mock.directory });
        const first = new Uint8Array([1, 2, 3, 4]);
        const second = new Uint8Array([10, 20, 30, 40, 50]);
        const p1 = store.write(first);
        const p2 = store.write(second);
        // Mutate caller buffers immediately while writes are queued/in-flight
        first.fill(0xaa);
        second.fill(0xff);
        await Promise.all([p1, p2]);
        assert.deepEqual(await store.read(), new Uint8Array([10, 20, 30, 40, 50]), `${label}: buffer was not copied`);
      }

      // 3. Web Locks (navigator.locks.request) serializes multi-instance / multi-tab writes
      const origNavDesc = Object.getOwnPropertyDescriptor(globalThis, "navigator");
      const lockChains = new Map();
      const activeHolders = new Map();
      let maxConcurrentHolders = 0;
      const lockCalls = [];
      const mockLocks = {
        request(name, options, callback) {
          const cb = typeof options === "function" ? options : callback;
          const mode = typeof options === "function" ? "exclusive" : (options?.mode ?? "exclusive");
          lockCalls.push({ name, mode });
          const prev = lockChains.get(name) ?? Promise.resolve();
          const run = prev.then(async () => {
            const count = (activeHolders.get(name) ?? 0) + 1;
            activeHolders.set(name, count);
            if (count > maxConcurrentHolders) maxConcurrentHolders = count;
            try {
              return await cb({ name, mode });
            } finally {
              activeHolders.set(name, (activeHolders.get(name) ?? 1) - 1);
            }
          });
          lockChains.set(name, run.then(() => undefined, () => undefined));
          return run;
        },
      };
      const origNav = globalThis.navigator;
      Object.defineProperty(globalThis, "navigator", {
        configurable: true,
        writable: true,
        value: Object.create(origNav ?? null, {
          locks: { value: mockLocks, configurable: true, enumerable: true },
        }),
      });
      try {
        for (const [label, makeMock] of [
          ["writable", () => createAsyncOpfsDirectory({ writeDelayMs: 5 })],
          ["sync-dual-slot", () => createSyncOpfsDirectory({ supportMove: false, writeDelayMs: 5 })],
        ]) {
          const mock = makeMock();
          const tabA = await openOpfs("shared.db", { directory: mock.directory, wasmModule });
          tabA.exec("CREATE TABLE t (src TEXT); INSERT INTO t VALUES ('init')");
          await tabA.save();

          const tabB = await openOpfs("shared.db", { directory: mock.directory, wasmModule });
          tabA.exec("INSERT INTO t VALUES ('tabA')");
          tabB.exec("INSERT INTO t VALUES ('tabB')");

          // Concurrent saves from two independent instances must be serialized by Web Locks
          await Promise.all([tabA.save(), tabB.save(), tabA.save(), tabB.save()]);

          const st = mock.stats();
          if ("maxConcurrentWrites" in st) {
            assert.equal(st.maxConcurrentWrites, 1, `${label}: multi-instance writable writes overlapped`);
          } else {
            assert.equal(st.maxConcurrentHandles, 1, `${label}: multi-instance sync handles overlapped`);
          }
          assert.equal(maxConcurrentHolders, 1, `${label}: Web Lock holders overlapped`);
          assert.ok(
            lockCalls.some((c) => c.name === "bloodgres:opfs:shared.db" && c.mode === "exclusive"),
            `${label}: expected exclusive Web Lock on bloodgres:opfs:shared.db`,
          );

          await tabA.close();
          await tabB.close();

          const verify = await openOpfs("shared.db", { directory: mock.directory, wasmModule });
          assert.equal(verify.restored, true);
          assert.ok(verify.query("SELECT count(*) AS c FROM t").rows[0].c >= 2);
          await verify.close();
        }
      } finally {
        if (origNavDesc) {
          Object.defineProperty(globalThis, "navigator", origNavDesc);
        } else {
          delete globalThis.navigator;
        }
      }
    },
  };
}
