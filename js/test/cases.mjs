// The tests of the package, run by bloodgres.test.mjs in Node against dist/ and by
// bloodgres.deno.test.ts in Deno against src/.
import assert from "node:assert/strict";

const text = new TextEncoder();
const wasmUrl = new URL("../dist/bloodgres.oz.wasm", import.meta.url);

/** A tagged message of the wire protocol. */
function message(tag, body) {
  const bytes = typeof body === "string" ? text.encode(body) : body;
  const out = new Uint8Array(5 + bytes.length);
  out[0] = tag.charCodeAt(0);
  new DataView(out.buffer).setUint32(1, 4 + bytes.length);
  out.set(bytes, 5);
  return out;
}

function startup(database) {
  const body = text.encode(`user\0postgres\0database\0${database}\0\0`);
  const out = new Uint8Array(8 + body.length);
  const view = new DataView(out.buffer);
  view.setUint32(0, out.length);
  view.setUint32(4, 196608);
  out.set(body, 8);
  return out;
}

const tags = (bytes) => {
  let out = "";
  for (let at = 0; at < bytes.length;) {
    out += String.fromCharCode(bytes[at]);
    at += 1 + new DataView(bytes.buffer, bytes.byteOffset).getUint32(at + 1);
  }
  return out;
};
const plain = (bytes) => new TextDecoder("latin1").decode(bytes);

export function cases({ Bloodgres, BloodgresError }, readFile) {
  const throwsCode = (code, f) =>
    assert.throws(f, (e) => {
      assert.ok(e instanceof BloodgresError, String(e));
      assert.equal(e.code, code, e.message);
      return true;
    });
  /** Run a test with a database that is closed afterwards. */
  const withDb = (f, options) => async () => {
    const db = await Bloodgres.create(options);
    try {
      await f(db);
    } finally {
      db.close();
    }
  };
  /** The rows of a query as arrays. */
  const rows = (db, sql, params) => db.query(sql, params).rows.map((r) => Object.values(r));

  return {
    "the module imports nothing": async () => {
      assert.deepEqual(WebAssembly.Module.imports(await WebAssembly.compile(await readFile(wasmUrl))), []);
    },

    "tables, parameters and results": withDb((db) => {
      db.exec("CREATE TABLE users (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL UNIQUE, balance NUMERIC(20, 4), meta JSONB)");
      const added = db.query("INSERT INTO users (name, balance, meta) VALUES ($1, $2, $3), ($4, $5, $6) RETURNING id", [
        "Ada", "1234567890123456.7890", { tags: ["math"], active: true }, "Grace", 0.1, null,
      ]);
      assert.deepEqual(added.rows, [{ id: 1 }, { id: 2 }]);
      assert.equal(added.affectedRows, 2);
      assert.equal(added.command, "INSERT 0 2");
      const { rows: found, fields, affectedRows } = db.query("SELECT id, name, balance, meta FROM users WHERE id = $1", [1]);
      assert.deepEqual(found, [{ id: 1, name: "Ada", balance: "1234567890123456.7890", meta: { tags: ["math"], active: true } }]);
      assert.deepEqual(fields.map((f) => f.dataTypeID), [20, 25, 1700, 3802]);
      assert.equal(affectedRows, undefined);
      assert.deepEqual(rows(db, "SELECT 0.1::numeric + 0.2::numeric, sum(balance) FROM users"), [["0.3", "1234567890123456.8890"]]);
      assert.deepEqual(rows(db, "SELECT name FROM users WHERE meta @> $1", [{ active: true }]), [["Ada"]]);
      assert.deepEqual(rows(db, "SELECT meta ->> 'active' FROM users ORDER BY id"), [["true"], [null]]);
      assert.deepEqual(db.query("SELECT id FROM users WHERE false").rows, []);
    }),

    "joins, grouping, upserts and full-text search": withDb((db) => {
      db.exec(`
        CREATE TABLE authors (id INT8 PRIMARY KEY, name TEXT);
        CREATE TABLE posts (id BIGSERIAL PRIMARY KEY, author_id INT8, body TEXT, likes INT4);
        INSERT INTO authors VALUES (1, 'Ada'), (2, 'Grace');
        INSERT INTO posts (author_id, body, likes) VALUES (1, 'the quick brown fox', 3), (1, 'a fox and another fox', 4), (2, 'compilers', 9);
      `);
      assert.deepEqual(
        rows(db, "SELECT a.name, count(*), sum(p.likes) FROM authors a JOIN posts p ON p.author_id = a.id GROUP BY a.name ORDER BY a.name"),
        [["Ada", 2, 7], ["Grace", 1, 9]],
      );
      const upsert = "INSERT INTO authors VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET name = excluded.name RETURNING name";
      assert.deepEqual(rows(db, upsert, [2, "Grace Hopper"]), [["Grace Hopper"]]);
      assert.deepEqual(rows(db, upsert, [3, "Edsger"]), [["Edsger"]]);
      const ranked = db.query(
        `SELECT id, ts_rank(to_tsvector('english', body), plainto_tsquery('english', $1)) AS rank FROM posts
         WHERE to_tsvector('english', body) @@ plainto_tsquery('english', $1) ORDER BY rank DESC`,
        ["fox"],
      ).rows;
      assert.deepEqual(ranked.map((r) => r.id), [2, 1]);
      assert.ok(ranked[0].rank > ranked[1].rank);
    }),

    "every type goes in and comes out": withDb((db) => {
      db.exec("CREATE EXTENSION vector");
      const when = new Date("1969-07-20T20:17:40.123Z");
      const bytes = Uint8Array.from({ length: 256 }, (_, i) => i);
      const values = [
        ["bool", true], ["bool", false], ["int2", -32768], ["int4", 2147483647], ["int8", Number.MAX_SAFE_INTEGER],
        ["int8", 9007199254740993n], ["int8", -9223372036854775808n], ["float4", 1.5], ["float8", 0.1], ["float8", -Infinity], ["float8", NaN],
        ["numeric", "-12345678901234567890.123400"], ["numeric", "0.0001"], ["numeric", "0.00"], ["numeric", "10000"], ["numeric", "100000000.5"],
        ["numeric", "0.000000000012"], ["numeric", "NaN"],
        ["text", "héllo 🐘 \"quoted\" \\ 'x'"], ["text", ""], ["varchar", "v"], ["uuid", "123e4567-e89b-12d3-a456-426614174000"],
        ["jsonb", { a: [1, null, "x"], b: { c: 1.5 } }], ["jsonb", [1, 2]], ["jsonb", 5], ["json", { k: "v" }],
        ["bytea", bytes], ["bytea", new Uint8Array()], ["vector(3)", new Float32Array([0.1, -2, 3])],
        ["date", new Date("1969-07-20T00:00:00Z")], ["date", new Date("2024-02-29T00:00:00Z")], ["timestamp", when], ["timestamptz", when],
        ["timestamptz", new Date("2300-01-01T00:00:00.001Z")], ["time", "13:05:07.25"],
        ["int4[]", [1, null, -3]], ["int8[]", []], ["text[]", ["a", 'b"c\\', "NULL", null, "", "{x,y}"]], ["numeric[]", ["1.50", "-2"]],
        ["bool[]", [true, false]], ["float8[]", [0.1, 2]], ["timestamptz[]", [when]], ["jsonb[]", [{ a: 1 }, null]], ["bytea[]", [bytes]],
      ];
      values.forEach(([type, value], i) => {
        db.exec(`CREATE TABLE v${i} (x ${type})`);
        assert.deepEqual(db.query(`INSERT INTO v${i} VALUES ($1) RETURNING x`, [value]).rows, [{ x: value }], type);
        assert.deepEqual(db.query(`INSERT INTO v${i} VALUES ($1) RETURNING x`, [null]).rows, [{ x: null }], type);
      });
      assert.deepEqual(rows(db, "INSERT INTO v26 VALUES ('\\xdeadbeef') RETURNING x"), [[new Uint8Array([0xde, 0xad, 0xbe, 0xef])]]);
      assert.deepEqual(rows(db, "SELECT $1::vector(3) <-> $2::vector(3)", [[1, 2, 3], new Float64Array([1, 2, 5])]), [[2]]);
      assert.deepEqual(rows(db, "SELECT 5 WHERE 2 = ANY($1::int8[])", [new Int32Array([1, 2])]), [[5]]);
      // A string is JSON text already, and names cannot replace the prototype.
      assert.deepEqual(rows(db, "SELECT $1::jsonb", ['{"a": 1}']), [[{ a: 1 }]]);
      const odd = db.query('SELECT 1 AS "__proto__"').rows[0];
      assert.deepEqual(Object.keys(odd), ["__proto__"]);
      for (const bad of [Symbol("s"), () => 1, new Date(NaN), "a\0b"]) assert.throws(() => db.query("SELECT $1::text", [bad]));
      assert.throws(() => db.query("SELECT 1\0"), TypeError);
      assert.deepEqual(rows(db, "SELECT 1"), [[1]]);
    }),

    "errors have their SQLSTATE and leave the session usable": withDb((db) => {
      db.exec("CREATE TABLE t (id INT4 PRIMARY KEY, n INT4 NOT NULL CHECK (n > 0)); INSERT INTO t VALUES (1, 1)");
      throwsCode("23505", () => db.query("INSERT INTO t VALUES ($1, 1)", [1]));
      throwsCode("23502", () => db.exec("INSERT INTO t VALUES (2, NULL)"));
      throwsCode("23514", () => db.exec("INSERT INTO t VALUES (2, 0)"));
      throwsCode("42P01", () => db.query("SELECT * FROM missing"));
      throwsCode("22012", () => db.query("SELECT 1 / 0"));
      throwsCode("22P02", () => db.query("SELECT $1::int4", ["x"]));
      throwsCode("22003", () => db.query("SELECT 9223372036854775807 + $1::int8", [1]));
      throwsCode("08P01", () => db.query("SELECT $1::int4"));
      throwsCode("42601", () => db.exec("SELECT 1 +"));
      const e = (() => { try { db.exec("SELECT * FROM missing"); } catch (e) { return e; } })();
      assert.match(e.message, /missing/);
      assert.ok(e instanceof Error && e.name === "BloodgresError" && e.routine.length > 0 && e.severity === "ERROR");
      // Several statements are one transaction.
      throwsCode("23505", () => db.exec("INSERT INTO t VALUES (7, 7); INSERT INTO t VALUES (1, 1)"));
      assert.deepEqual(rows(db, "SELECT id FROM t"), [[1]]);
    }),

    "vector search with an HNSW index": withDb((db) => {
      db.exec(`
        CREATE EXTENSION vector;
        CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, title TEXT, embedding VECTOR(8));
        CREATE INDEX docs_embedding ON docs USING hnsw (embedding vector_cosine_ops);
      `);
      const at = (i) => Array.from({ length: 8 }, (_, d) => Math.cos(i * 0.01 * (d + 1)));
      for (let i = 0; i < 300; i++) db.query("INSERT INTO docs (title, embedding) VALUES ($1, $2)", [`doc ${i}`, at(i)]);
      const near = db.query("SELECT title, embedding <=> $1 AS distance FROM docs ORDER BY embedding <=> $1 LIMIT 3", [at(123)]).rows;
      assert.equal(near[0].title, "doc 123");
      assert.ok(near[0].distance < 1e-6 && near[0].distance <= near[1].distance && near[1].distance <= near[2].distance);
      assert.deepEqual(near.slice(1).map((r) => r.title).sort(), ["doc 122", "doc 124"]);
    }),

    "two sessions work a queue at the same time": withDb((db) => {
      db.exec("CREATE TABLE jobs (id BIGSERIAL PRIMARY KEY, state TEXT DEFAULT 'new'); INSERT INTO jobs (state) VALUES ('new'), ('new'), ('new')");
      const [a, b] = [db.openSession(), db.openSession()];
      const take = "SELECT id FROM jobs WHERE state = 'new' ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED";
      a.exec("BEGIN");
      b.exec("BEGIN");
      assert.deepEqual(a.query(take).rows, [{ id: 1 }]);
      assert.deepEqual(b.query(take).rows, [{ id: 2 }]);
      a.query("UPDATE jobs SET state = 'done' WHERE id = $1", [1]);
      // Nobody sees what is not committed.
      assert.deepEqual(rows(b, "SELECT state FROM jobs WHERE id = 1"), [["new"]]);
      a.exec("COMMIT");
      assert.deepEqual(rows(b, "SELECT state FROM jobs WHERE id = 1"), [["done"]]);
      b.close();
      // Closing a session gives up its locks.
      assert.deepEqual(a.query(take).rows, [{ id: 2 }]);
      assert.throws(() => b.query("SELECT 1"), /closed/);
      const other = db.openSession("elsewhere");
      throwsCode("42P01", () => other.query("SELECT * FROM jobs"));
    }),

    "a statement that would wait fails, and the raw protocol can wait": withDb((db) => {
      db.exec("CREATE TABLE t (id INT4 PRIMARY KEY, n INT4); INSERT INTO t VALUES (1, 0), (2, 0)");
      const [a, b] = [db.openSession(), db.openSession()];
      a.exec("BEGIN; UPDATE t SET n = 1 WHERE id = 1");
      throwsCode("55P03", () => b.query("UPDATE t SET n = 2 WHERE id = $1", [1]));
      throwsCode("55P03", () => b.exec("UPDATE t SET n = 2 WHERE id = 2; UPDATE t SET n = 2 WHERE id = 1"));
      assert.deepEqual(rows(b, "SELECT n FROM t ORDER BY id"), [[0], [0]]);

      const update = message("Q", "UPDATE t SET n = n + 10 WHERE id = 1\0");
      assert.equal(b.execProtocolRaw(update).length, 0);
      assert.throws(() => b.query("SELECT 1"), /waiting/);
      assert.equal(b.execProtocolRaw(new Uint8Array()).length, 0);
      a.exec("COMMIT");
      assert.equal(tags(b.execProtocolRaw(new Uint8Array())), "CZ");
      assert.deepEqual(rows(b, "SELECT n FROM t WHERE id = 1"), [[11]]);

      // Each waits for the other.
      a.exec("BEGIN; UPDATE t SET n = 1 WHERE id = 1");
      b.exec("BEGIN; UPDATE t SET n = 1 WHERE id = 2");
      assert.equal(b.execProtocolRaw(update).length, 0);
      throwsCode("40P01", () => a.exec("UPDATE t SET n = 1 WHERE id = 2"));
      a.exec("ROLLBACK");
      assert.equal(tags(b.execProtocolRaw(new Uint8Array())), "CZ");
      b.exec("COMMIT");
    }),

    "transactions": withDb(async (db) => {
      db.exec("CREATE TABLE t (id INT4 PRIMARY KEY)");
      const count = () => rows(db, "SELECT count(*) FROM t")[0][0];
      const result = await db.transaction(async (tx) => {
        tx.exec("INSERT INTO t VALUES (1)");
        await new Promise((done) => setTimeout(done, 1));
        assert.equal(count(), 0);
        return "done";
      });
      assert.equal(result, "done");
      assert.equal(count(), 1);
      await assert.rejects(db.transaction((tx) => { tx.exec("INSERT INTO t VALUES (2)"); throw new Error("no"); }), /^Error: no$/);
      await assert.rejects(db.transaction((tx) => tx.exec("INSERT INTO t VALUES (3); INSERT INTO t VALUES (1)")), { code: "23505" });
      // An error that is caught has still undone everything.
      await assert.rejects(
        db.transaction((tx) => { tx.exec("INSERT INTO t VALUES (4)"); try { tx.exec("SELECT 1 / 0"); } catch { /* go on */ } }),
        { code: "25P02" },
      );
      assert.equal(count(), 1);
      await Promise.all([10, 11, 12].map((id) => db.transaction(async (tx) => { await null; tx.query("INSERT INTO t VALUES ($1)", [id]); await null; })));
      assert.equal(count(), 4);
    }),

    "prepared statements follow changes of the tables": withDb(async (db) => {
      const other = db.openSession();
      const all = "SELECT * FROM t";
      for (const session of [db, other]) {
        db.exec("DROP TABLE IF EXISTS t; CREATE TABLE t (a INT4); INSERT INTO t VALUES (1)");
        assert.deepEqual(session.query(all).rows, [{ a: 1 }]);
        db.exec("ALTER TABLE t ADD COLUMN b TEXT DEFAULT 'x'");
        assert.deepEqual(session.query(all).rows, [{ a: 1, b: "x" }]);
        await db.transaction((tx) => {
          tx.exec("ALTER TABLE t DROP COLUMN a");
          assert.deepEqual(tx.query(all).rows, [{ b: "x" }]);
        });
        assert.deepEqual(session.query(all).rows, [{ b: "x" }]);
        session.exec("BEGIN; ALTER TABLE t ADD COLUMN c INT4");
        assert.deepEqual(session.query(all).rows, [{ b: "x", c: null }]);
        session.exec("ROLLBACK");
        assert.deepEqual(session.query(all).rows, [{ b: "x" }]);
      }
      // More statements than a session keeps.
      for (let round = 0; round < 2; round++) {
        for (let i = 0; i < 150; i++) assert.deepEqual(rows(db, `SELECT ${i} + $1::int8`, [1]), [[i + 1]]);
      }
    }),

    "snapshots and branches are databases of their own": withDb((db) => {
      db.exec("CREATE TABLE t (id BIGSERIAL PRIMARY KEY, name TEXT UNIQUE); INSERT INTO t (name) VALUES ('seed')");
      const open = db.openSession();
      open.exec("BEGIN; INSERT INTO t (name) VALUES ('open'); ALTER TABLE t ADD COLUMN extra INT4");
      const seeded = db.snapshot();
      open.exec("ROLLBACK");
      const [a, b] = [db.branch(seeded), db.branch(seeded)];
      a.exec("DELETE FROM t; CREATE TABLE only_a (x INT4)");
      b.exec("INSERT INTO t (name) VALUES ('b')");
      db.exec("INSERT INTO t (name) VALUES ('main')");
      const names = (x) => rows(x, "SELECT name FROM t ORDER BY id").flat();
      assert.deepEqual([names(a), names(b), names(db)], [[], ["seed", "b"], ["seed", "main"]]);
      throwsCode("42P01", () => b.query("SELECT * FROM only_a"));
      assert.deepEqual(names(db.branch(seeded)), ["seed"]);
      a.close();
      assert.deepEqual(names(b), ["seed", "b"]);
      for (const none of [99, -1, 0.5]) assert.throws(() => db.branch(none), RangeError);
      // A branch outlives what it was made from.
      db.close();
      db.close();
      assert.deepEqual(names(b), ["seed", "b"]);
      assert.throws(() => db.snapshot(), /closed/);
      b.close();
    }),

    "images hold everything and are checked": withDb(async (db) => {
      db.exec(`
        CREATE EXTENSION vector;
        CREATE TYPE mood AS ENUM ('sad', 'happy');
        CREATE TABLE t (id BIGSERIAL PRIMARY KEY, name TEXT UNIQUE, m MOOD, n NUMERIC, e VECTOR(2));
        CREATE INDEX t_e ON t USING hnsw (e vector_cosine_ops);
        INSERT INTO t (name, m, n, e) VALUES ('x', 'happy', 1.50, '[1,0]'), ('y', 'sad', 2, '[0,1]');
        CREATE VIEW names AS SELECT name FROM t;
      `);
      const app = db.openSession("app");
      app.exec("CREATE TABLE elsewhere (v INT4); INSERT INTO elsewhere VALUES (7)");
      const open = db.openSession();
      open.exec("BEGIN; DELETE FROM t; ALTER TABLE t RENAME COLUMN name TO other");
      const image = db.dumpImage();
      const again = await Bloodgres.fromImage(image);
      assert.deepEqual(rows(again, "SELECT id, name, m, n FROM t ORDER BY id"), [[1, "x", "happy", "1.50"], [2, "y", "sad", "2"]]);
      assert.deepEqual(rows(again, "SELECT name FROM names ORDER BY 1"), [["x"], ["y"]]);
      assert.deepEqual(rows(again, "SELECT name FROM t ORDER BY e <=> '[0.1,1]' LIMIT 1"), [["y"]]);
      throwsCode("23505", () => again.exec("INSERT INTO t (name) VALUES ('x')"));
      assert.ok(rows(again, "INSERT INTO t (name) VALUES ('z') RETURNING id")[0][0] > 2);
      assert.deepEqual(rows(again.openSession("app"), "SELECT v FROM elsewhere"), [[7]]);
      again.close();

      const refused = { name: "BloodgresError", code: "XX001" };
      for (const at of [0, 12, 20, image.length >> 1, image.length - 1]) {
        const damaged = image.slice();
        damaged[at] ^= 1;
        await assert.rejects(Bloodgres.fromImage(damaged), refused);
      }
      for (const cut of [0, 7, image.length - 1]) await assert.rejects(Bloodgres.fromImage(image.slice(0, cut)), refused);

      // Newer snapshot image format versions must reject with 0A000 (FeatureNotSupported), not XX001.
      const unsupported = { name: "BloodgresError", code: "0A000" };
      const v2 = image.slice();
      new DataView(v2.buffer, v2.byteOffset, v2.byteLength).setUint32(8, 2, true);
      await assert.rejects(Bloodgres.fromImage(v2), unsupported);
      const magicV2 = image.slice();
      magicV2[7] = "2".charCodeAt(0); // "BGDB0002"
      await assert.rejects(Bloodgres.fromImage(magicV2), unsupported);
    }),

    "the raw wire protocol": withDb((db) => {
      // Without a StartupMessage the session starts itself.
      assert.equal(tags(db.execProtocolRaw(message("Q", "SELECT 'raw' AS a\0"))), "TDCZ");
      const ssl = new Uint8Array([0, 0, 0, 8, 4, 210, 22, 47]);
      const driver = db.openSession("unused");
      assert.equal(plain(driver.execProtocolRaw(ssl)), "N");
      const hello = startup("app");
      assert.equal(driver.execProtocolRaw(hello.slice(0, 10)).length, 0);
      assert.throws(() => driver.exec("SELECT 1"), /not been completed/);
      const greeting = driver.execProtocolRaw(hello.slice(10));
      assert.match(tags(greeting), /^RS+KZ$/);
      assert.match(plain(greeting), /server_version\0/);

      const parse = message("P", "\0SELECT $1::int4 + 1 AS n\0\0\0");
      const bind = message("B", new Uint8Array([0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 52, 49, 0, 0])); // "41", all as text
      const rest = [message("D", "P\0"), message("E", "\0\0\0\0\0"), message("S", "")];
      const all = new Uint8Array([parse, bind, ...rest].flatMap((m) => [...m]));
      const reply = driver.execProtocolRaw(all);
      assert.equal(tags(reply), "12TDCZ");
      assert.match(plain(reply), /\0\0\0\x0242/);
      // The same bytes one at a time.
      const pieces = [...all].map((b) => driver.execProtocolRaw(Uint8Array.of(b)));
      assert.deepEqual(new Uint8Array(pieces.flatMap((p) => [...p])), reply);
      assert.match(plain(driver.execProtocolRaw(message("Q", "SELECT nope\0"))), /C42703\0/);
      driver.execProtocolRaw(message("X", ""));
      assert.throws(() => driver.query("SELECT 1"), /terminated/);
      // Partial raw message must reject subsequent query() calls instead of returning empty rows.
      const partial = db.openSession();
      partial.exec("SELECT 1");
      assert.equal(partial.execProtocolRaw(Uint8Array.of(81, 0, 0)).length, 0);
      assert.throws(() => partial.query("SELECT 2"), /incomplete message/);
      partial.close();
      assert.deepEqual(rows(db, "SELECT 1"), [[1]]);
    }),

    "oversized message over 64 MiB fails 54000 without killing the session": withDb((db) => {
      db.exec("CREATE TABLE blobs (b BYTEA)");
      throwsCode("54000", () => db.query("INSERT INTO blobs VALUES ($1)", [new Uint8Array(68 * 1024 * 1024)]));
      assert.deepEqual(rows(db, "SELECT 42"), [[42]]);
    }),

    "large values and results": withDb((db) => {
      db.exec("CREATE TABLE t (id INT4 PRIMARY KEY, body TEXT)");
      const big = "é".repeat(1_500_000);
      db.query("INSERT INTO t VALUES (1, $1)", [big]);
      assert.equal(db.query("SELECT body FROM t").rows[0].body, big);
      db.exec("DELETE FROM t");
      for (let i = 0; i < 2000; i += 500) {
        db.exec(`INSERT INTO t VALUES ${Array.from({ length: 500 }, (_, k) => `(${i + k}, '${"x".repeat(100)}')`).join()}`);
      }
      const all = db.query("SELECT id, body FROM t ORDER BY id").rows;
      assert.equal(all.length, 2000);
      assert.ok(all.every((r, i) => r.id === i && r.body.length === 100));
      assert.ok(db.dumpImage().length > 200_000);
      throwsCode("54000", () => db.exec(`SELECT ${"(".repeat(20_000)}1${")".repeat(20_000)}`));
    }),

    "the clock is the host's": withDb((db) => {
      const before = Date.now();
      const now = rows(db, "SELECT now()")[0][0].getTime();
      assert.ok(now >= before && now <= Date.now());
    }),

    "options": async () => {
      const wasmBytes = await readFile(wasmUrl);
      const wasmModule = await WebAssembly.compile(wasmBytes);
      const db = await Bloodgres.create({ wasmBytes, database: "mine" });
      assert.equal(db.database, "mine");
      assert.deepEqual(rows(db, "SELECT current_database()"), [["mine"]]);
      db.close();
      const fromMod = await Bloodgres.create({ wasmModule });
      assert.deepEqual(rows(fromMod, "SELECT 7"), [[7]]);
      fromMod.close();
      (await Bloodgres.create({ wasmUrl })).close();
      (await Bloodgres.create({ wasmUrl: wasmUrl.href })).close();
      await assert.rejects(Bloodgres.create({ wasmUrl: new URL("missing.wasm", wasmUrl) }));
    },

    "the write-ahead log is counted": withDb((db) => {
      db.exec("CREATE TABLE t (id INT4)");
      const before = db.walBytesWritten();
      assert.equal(typeof before, "bigint");
      db.exec("INSERT INTO t VALUES (1)");
      assert.ok(db.walBytesWritten() > before);
    }),
  };
}
