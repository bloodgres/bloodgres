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

export function cases({ Bloodgres, BloodgresSession, BloodgresSnapshot, BloodgresError }, readFile) {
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

    "snapshots can be freed": withDb(async (db) => {
      db.exec("CREATE TABLE t (x INT4); INSERT INTO t VALUES (1)");
      const snapshot = db.snapshot();
      assert.ok(snapshot instanceof BloodgresSnapshot);
      assert.equal(snapshot.freed, false);
      // The number it was before it was an object still works.
      assert.equal(typeof snapshot.id, "number");
      assert.deepEqual([Number(snapshot), `${snapshot}`, JSON.stringify(snapshot)], [snapshot.id, `${snapshot.id}`, `${snapshot.id}`]);
      const byNumber = db.branch(snapshot.id);
      const branch = db.branch(snapshot);
      const other = await Bloodgres.create();
      other.snapshot();
      assert.throws(() => other.branch(snapshot), /another database/);
      assert.throws(() => branch.branch(snapshot), /another database/);
      other.close();

      snapshot.free();
      snapshot.free();
      assert.equal(snapshot.freed, true);
      assert.throws(() => db.branch(snapshot), /has been freed/);
      for (const copy of [byNumber, branch]) {
        assert.deepEqual(rows(copy, "SELECT x FROM t"), [[1]]);
        copy.close();
      }

      const disposed = db.snapshot();
      disposed.dispose();
      assert.equal(disposed.freed, true);
      if (typeof Symbol.dispose === "symbol") {
        const used = db.snapshot();
        used[Symbol.dispose]();
        assert.equal(used.freed, true);
      }
      const last = db.snapshot();
      db.close();
      last.free();
    }),

    "every type of PostgreSQL 18 is read in binary, alone and in arrays": withDb((db) => {
      db.exec("CREATE EXTENSION hstore; CREATE EXTENSION ltree; CREATE EXTENSION citext; CREATE EXTENSION vector");
      const values = {
        money: ["$123.45", "-$9,876.54", "$0.00", "$92,233,720,368,547,758.07", "-$92,233,720,368,547,758.08"],
        "bit(8)": ["10110010"],
        varbit: ["10110", "1", "111111110"],
        macaddr: ["08:00:2b:01:02:03"],
        macaddr8: ["08:00:2b:01:02:03:04:05"],
        tid: ["(0,1)", "(42,65535)"],
        point: ["(1.5,2.5)", "(0.1,-3.25)"],
        lseg: ["[(1,2),(3,4)]"],
        line: ["{1,-1,0}"],
        box: ["(3,4),(1,2)"],
        path: ["((1,2),(3,4),(5,6.5))", "[(1,2),(3,4)]"],
        polygon: ["((0,0),(1,0),(1,1))"],
        circle: ["<(1,2),3.5>"],
        int4range: ["[1,5)", "empty", "(,)"],
        int8range: ["[1,9007199254740993)"],
        numrange: ["[1.50,2.5)"],
        daterange: ["[2025-01-01,2025-02-01)"],
        tsrange: ['["2025-01-01 00:00:00","2025-01-02 12:30:00.5")', "empty", "(,)"],
        tstzrange: ['["2025-01-01 00:00:00+00","2025-01-02 12:30:00+00")'],
        int4multirange: ["{[1,3),[5,8)}", "{}", "{(,3),[5,)}"],
        int8multirange: ["{[1,3),[5,8)}"],
        nummultirange: ["{[1.5,3),[5,8]}"],
        datemultirange: ["{[2025-01-01,2025-02-01)}"],
        tsmultirange: ['{["2025-01-01 00:00:00","2025-01-02 00:00:00"),["2025-02-01 00:00:00","2025-02-02 01:02:03")}'],
        tstzmultirange: ['{["2025-01-01 00:00:00+00","2025-01-02 00:00:00+00")}'],
        inet: ["10.0.0.1/8", "::ffff:192.0.2.128", "2001:db8::1"],
        cidr: ["10.0.0.0/8"],
        interval: ["-1 years -1 mons -1 days -01:02:03.456789", "1 year 1 mon 1 day 01:00:00"],
        hstore: ['"a"=>"1", "b"=>"he\\"l\\\\lo", "c"=>NULL', ""],
        ltree: ["Top.Science.Astronomy"],
        lquery: ["Top.*{1,2}.Sci*"],
        ltxtquery: ["Europe & Russia*@"],
        citext: ["HeLLo"],
      };
      assert.ok(Object.keys(values).length > 30);
      for (const [type, samples] of Object.entries(values)) {
        for (const sample of samples) {
          assert.deepEqual(rows(db, `SELECT '${sample}'::${type} AS a, $1::${type} AS b, NULL::${type} AS c`, [sample]), [[sample, sample, null]], type);
          const v = `'${sample}'::${type}`;
          const [[one, two]] = rows(db, `SELECT ARRAY[${v}, NULL, ${v}] AS one, ARRAY[[${v}, ${v}], [${v}, NULL]] AS two`);
          assert.deepEqual(one, [sample, null, sample], `${type}[]`);
          assert.deepEqual(two, [[sample, sample], [sample, null]], `${type}[][]`);
        }
      }
    }),

    "arrays of several dimensions go in and come out": withDb((db) => {
      const value = (sql, params) => rows(db, sql, params)[0][0];
      assert.deepEqual(value("SELECT ARRAY[[1,2,3],[4,5,6]]"), [[1, 2, 3], [4, 5, 6]]);
      assert.deepEqual(value("SELECT '{{{1,2},{3,4}},{{5,6},{7,NULL}}}'::int4[]"), [[[1, 2], [3, 4]], [[5, 6], [7, null]]]);
      assert.deepEqual(value("SELECT '{}'::text[]"), []);
      const words = [["a,b", 'q"'], [null, "\\"], ["NULL", ""]];
      assert.deepEqual(value("SELECT $1::text[]", [words]), words);
      db.exec("CREATE TABLE grid (cells INT8[], tags TEXT[][])");
      db.query("INSERT INTO grid VALUES ($1, $2)", [[[1, 2], [3, 4]], [["x"], ["y"]]]);
      assert.deepEqual(rows(db, "SELECT cells, tags, cells[2][1] FROM grid"), [[[[1, 2], [3, 4]], [["x"], ["y"]], 3]]);
    }),

    "types that are only known in this database come as text": withDb((db) => {
      db.exec(`
        CREATE TYPE mood AS ENUM ('sad', 'happy');
        CREATE TYPE pair AS (a INT4, b TEXT);
        CREATE DOMAIN positive AS INT4 CHECK (VALUE > 0);
      `);
      const result = db.query("SELECT 1 AS n, 'happy'::mood AS m, ROW(1, 'x y')::pair AS p, 7::positive AS d, 'a fat cat'::tsvector AS v");
      const { n, m, p, v } = result.rows[0];
      assert.deepEqual([n, m, p, v], [1, "happy", '(1,"x y")', "'a' 'cat' 'fat'"]);
      assert.equal(String(result.rows[0].d), "7");
    }),

    "COPY FROM STDIN fails and leaves the session usable": withDb((db) => {
      db.exec("CREATE TABLE t (a INT4)");
      for (const run of [
        () => db.query("COPY t FROM STDIN"),
        () => db.query("COPY t FROM STDIN"),
        () => db.exec("COPY t FROM STDIN"),
        () => db.exec("INSERT INTO t VALUES (1); COPY t FROM STDIN; SELECT 1"),
      ]) {
        throwsCode("0A000", run);
        for (let i = 1; i <= 3; i++) assert.deepEqual(rows(db, "SELECT $1::int4 + count(*) AS n FROM t", [i]), [[i]]);
      }
    }),

    "functions can call themselves deeply": withDb((db) => {
      db.exec(`CREATE FUNCTION deep(n int) RETURNS int LANGUAGE plpgsql AS $$
        DECLARE r int;
        BEGIN
          IF n <= 0 THEN RETURN 0; END IF;
          EXECUTE 'CREATE TABLE IF NOT EXISTS t_' || n || ' (id int primary key, v text)';
          EXECUTE 'SELECT deep(' || (n - 1) || ')' INTO r;
          RETURN r + 1;
        END $$`);
      // This needs more than the 1 MiB stack that wasm-ld gives by default.
      assert.deepEqual(rows(db, "SELECT deep(31)"), [[31]]);
      throwsCode("54000", () => db.query("SELECT deep(32)"));
      assert.deepEqual(rows(db, "SELECT 1"), [[1]]);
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

    "Phase 10B: range types, inet/cidr and EXCLUDE constraints": withDb((db) => {
      db.exec(`
        CREATE TABLE ranges_net (
          id SERIAL PRIMARY KEY,
          r4 INT4RANGE,
          r8 INT8RANGE,
          rn NUMRANGE,
          rd DATERANGE,
          rt TSTZRANGE,
          ip INET,
          net CIDR,
          r4s INT4RANGE[],
          ips INET[],
          nets CIDR[]
        );
      `);
      const ins = db.query(
        `INSERT INTO ranges_net (r4, r8, rn, rd, rt, ip, net, r4s, ips, nets)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         RETURNING r4, r8, rn, rd, rt, ip, net, r4s, ips, nets`,
        [
          "[1,5]",
          "[9007199254740993,9007199254740999)",
          "[1.25,9.75]",
          "[2024-01-01,2024-02-29]",
          '["2024-01-01 00:00:00+00","2024-01-02 12:30:00.5+00")',
          "192.168.1.5/24",
          "2001:db8::/32",
          ["[1,4)", "empty"],
          ["10.0.0.1", "fe80::1/64"],
          ["192.168.0.0/16", "2001:db8::/32"],
        ],
      );
      assert.deepEqual(ins.fields.map((f) => f.dataTypeID), [3904, 3926, 3906, 3912, 3910, 869, 650, 3905, 1041, 651]);
      assert.deepEqual(ins.rows, [{
        r4: "[1,6)",
        r8: "[9007199254740993,9007199254740999)",
        rn: "[1.25,9.75]",
        rd: "[2024-01-01,2024-03-01)",
        rt: '["2024-01-01 00:00:00+00","2024-01-02 12:30:00.5+00")',
        ip: "192.168.1.5/24",
        net: "2001:db8::/32",
        r4s: ["[1,4)", "empty"],
        ips: ["10.0.0.1", "fe80::1/64"],
        nets: ["192.168.0.0/16", "2001:db8::/32"],
      }]);

      // Empty & unbounded ranges, host IPv4/IPv6 inet & /32 cidr
      assert.deepEqual(
        rows(
          db,
          `SELECT 'empty'::int4range AS r_empty, '(,10)'::int4range AS r_lo, '[1,)'::int4range AS r_hi,
                  '(,)'::numrange AS r_unb, '10.1.2.3'::inet AS ip4, '::1'::inet AS ip6,
                  '10.1.2.3/32'::cidr AS c32,
                  host('192.168.1.5/24'::inet) AS h, network('192.168.1.5/24'::inet) AS net,
                  masklen('2001:db8::/32'::cidr) AS mlen, family('2001:db8::/32'::cidr) AS fam`,
        ),
        [["empty", "(,10)", "[1,)", "(,)", "10.1.2.3", "::1", "10.1.2.3/32", "192.168.1.5", "192.168.1.0/24", 32, 6]],
      );
      assert.deepEqual(
        rows(
          db,
          `SELECT '[1,10)'::int4range @> 5 AS c_elem,
                  '[1,5)'::int4range && '[4,9)'::int4range AS ov,
                  '192.168.1.5/32'::inet << '192.168.1.0/24'::cidr AS subnet`,
        ),
        [[true, true, true]],
      );

      // EXCLUDE constraint raises 23P01 on overlapping reservation
      db.exec(`
        CREATE TABLE bookings (
          room INT4,
          during INT4RANGE,
          EXCLUDE USING gist (room WITH =, during WITH &&)
        );
        INSERT INTO bookings VALUES (1, '[10,20)'), (1, '[20,30)'), (2, '[10,20)');
      `);
      throwsCode("23P01", () => db.exec("INSERT INTO bookings VALUES (1, '[15,25)')"));
      assert.deepEqual(rows(db, "SELECT count(*) FROM bookings"), [[3]]);
    }),

    "Phase 10B: MERGE INTO, MATERIALIZED VIEW and PL/pgSQL cursors/OUT/FOREACH": withDb((db) => {
      // MERGE INTO
      db.exec(`
        CREATE TABLE inv (id INT4 PRIMARY KEY, qty INT4);
        CREATE TABLE delta (id INT4, qty INT4);
        INSERT INTO inv VALUES (1, 10), (2, 5);
        INSERT INTO delta VALUES (1, 3), (2, -5), (3, 7);
      `);
      const merged = db.query(`
        MERGE INTO inv t
        USING delta s ON t.id = s.id
        WHEN MATCHED AND t.qty + s.qty <= 0 THEN DELETE
        WHEN MATCHED THEN UPDATE SET qty = t.qty + s.qty
        WHEN NOT MATCHED THEN INSERT (id, qty) VALUES (s.id, s.qty)
      `);
      assert.equal(merged.command, "MERGE 3");
      assert.equal(merged.affectedRows, 3);
      assert.deepEqual(rows(db, "SELECT id, qty FROM inv ORDER BY id"), [[1, 13], [3, 7]]);

      // MATERIALIZED VIEW
      db.exec("CREATE MATERIALIZED VIEW mv_inv AS SELECT id, qty * 2 AS doubled FROM inv ORDER BY id");
      assert.deepEqual(rows(db, "SELECT id, doubled FROM mv_inv ORDER BY id"), [[1, 26], [3, 14]]);
      db.exec("INSERT INTO inv VALUES (4, 20)");
      assert.deepEqual(rows(db, "SELECT count(*) FROM mv_inv"), [[2]]);
      db.exec("REFRESH MATERIALIZED VIEW mv_inv");
      assert.deepEqual(rows(db, "SELECT id, doubled FROM mv_inv ORDER BY id"), [[1, 26], [3, 14], [4, 40]]);
      db.exec("DROP MATERIALIZED VIEW mv_inv");

      // PL/pgSQL OUT params, FOREACH IN ARRAY, and explicit cursor OPEN/FETCH/CLOSE
      db.exec(`
        CREATE FUNCTION sum_stats(vals INT4[], OUT total INT4, OUT cnt INT4) AS $$
        DECLARE
          x INT4;
        BEGIN
          total := 0;
          cnt := 0;
          FOREACH x IN ARRAY vals LOOP
            total := total + x;
            cnt := cnt + 1;
          END LOOP;
        END;
        $$ LANGUAGE plpgsql;

        CREATE FUNCTION cursor_sum() RETURNS INT4 AS $$
        DECLARE
          cur CURSOR FOR SELECT qty FROM inv ORDER BY id;
          v INT4;
          acc INT4 := 0;
        BEGIN
          OPEN cur;
          LOOP
            FETCH cur INTO v;
            EXIT WHEN NOT FOUND;
            acc := acc + v;
          END LOOP;
          CLOSE cur;
          RETURN acc;
        END;
        $$ LANGUAGE plpgsql;
      `);
      assert.deepEqual(db.query("SELECT * FROM sum_stats($1::int4[])", [[10, 20, 30]]).rows, [{ total: 60, cnt: 3 }]);
      assert.deepEqual(rows(db, "SELECT cursor_sum()"), [[40]]);
    }),

    "Phase 11A: roles, GRANT/REVOKE, RLS policies, SECURITY DEFINER and catalog views": withDb((db) => {
      db.exec(`
        CREATE ROLE app_user LOGIN;
        CREATE TABLE docs (id INT4 PRIMARY KEY, owner TEXT NOT NULL, body TEXT);
        INSERT INTO docs VALUES (1, 'app_user', 'mine'), (2, 'postgres', 'secret');
        GRANT SELECT, INSERT ON docs TO app_user;
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs_own ON docs FOR ALL TO app_user
          USING (owner = current_user)
          WITH CHECK (owner = current_user);
        CREATE FUNCTION doc_total() RETURNS INT4 LANGUAGE plpgsql SECURITY DEFINER AS $$
        DECLARE n INT4;
        BEGIN
          SELECT count(*)::int4 INTO n FROM docs;
          RETURN n;
        END;
        $$;
        GRANT EXECUTE ON FUNCTION doc_total() TO app_user;
      `);

      const app = db.openSession();
      app.exec("SET ROLE app_user");
      assert.deepEqual(rows(app, "SELECT id, body FROM docs ORDER BY id"), [[1, "mine"]]);
      throwsCode("42501", () => app.exec("INSERT INTO docs VALUES (3, 'postgres', 'forged')"));
      app.exec("INSERT INTO docs VALUES (3, 'app_user', 'added')");
      assert.deepEqual(rows(app, "SELECT id FROM docs ORDER BY id"), [[1], [3]]);
      assert.deepEqual(rows(app, "SELECT doc_total()"), [[3]]);

      db.exec("REVOKE INSERT ON docs FROM app_user");
      throwsCode("42501", () => app.exec("INSERT INTO docs VALUES (4, 'app_user', 'blocked')"));
      app.close();

      assert.deepEqual(
        rows(db, "SELECT rolname, rolsuper, rolcanlogin FROM pg_roles ORDER BY rolname"),
        [["app_user", false, true], ["postgres", true, true]],
      );
      assert.deepEqual(
        rows(db, "SELECT policyname, permissive, roles, cmd FROM pg_policies WHERE tablename = 'docs'"),
        [["docs_own", "PERMISSIVE", ["app_user"], "ALL"]],
      );
      const stat = db.query("SELECT relname, n_tup_ins FROM pg_stat_user_tables WHERE relname = 'docs'").rows;
      assert.equal(stat.length, 1);
      assert.equal(stat[0].relname, "docs");
      assert.equal(stat[0].n_tup_ins, 3);
    }),

    "Phase 11B: declarative RANGE/LIST/HASH partitioning, routing, pruning, catalogs and image round-trip": withDb(async (db) => {
      db.exec(`
        CREATE TABLE events (k INT4 NOT NULL, v TEXT) PARTITION BY RANGE (k);
        CREATE TABLE events_lo PARTITION OF events FOR VALUES FROM (0) TO (100);
        CREATE TABLE events_hi PARTITION OF events FOR VALUES FROM (100) TO (200);
        CREATE TABLE events_def PARTITION OF events DEFAULT;
        CREATE INDEX events_v_idx ON events (v);
        INSERT INTO events VALUES (10, 'early'), (120, 'mid'), (500, 'overflow');

        CREATE TABLE regions (r TEXT, n INT4) PARTITION BY LIST (r);
        CREATE TABLE regions_us PARTITION OF regions FOR VALUES IN ('us', 'ca');
        CREATE TABLE regions_eu PARTITION OF regions FOR VALUES IN ('de', 'fr');
        INSERT INTO regions VALUES ('us', 1), ('de', 2);

        CREATE TABLE shards (id INT4, tag TEXT) PARTITION BY HASH (id);
        CREATE TABLE shards_0 PARTITION OF shards FOR VALUES WITH (MODULUS 2, REMAINDER 0);
        CREATE TABLE shards_1 PARTITION OF shards FOR VALUES WITH (MODULUS 2, REMAINDER 1);
        INSERT INTO shards VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd');
      `);

      assert.deepEqual(rows(db, "SELECT k, v FROM events_lo"), [[10, "early"]]);
      assert.deepEqual(rows(db, "SELECT k, v FROM events_hi"), [[120, "mid"]]);
      assert.deepEqual(rows(db, "SELECT k, v FROM events_def"), [[500, "overflow"]]);
      assert.deepEqual(rows(db, "SELECT r, n FROM regions_us"), [["us", 1]]);
      assert.deepEqual(rows(db, "SELECT r, n FROM regions_eu"), [["de", 2]]);
      assert.deepEqual(rows(db, "SELECT count(*) FROM shards"), [[4]]);
      assert.equal(
        rows(db, "SELECT count(*) FROM shards_0")[0][0] + rows(db, "SELECT count(*) FROM shards_1")[0][0],
        4,
      );

      // Cross-partition UPDATE moves row from events_lo to events_hi
      assert.deepEqual(
        rows(db, "UPDATE events SET k = 150 WHERE k = 10 RETURNING k, v"),
        [[150, "early"]],
      );
      assert.deepEqual(rows(db, "SELECT count(*) FROM events_lo"), [[0]]);
      assert.deepEqual(rows(db, "SELECT k, v FROM events_hi ORDER BY k"), [[120, "mid"], [150, "early"]]);

      // EXPLAIN Append static partition pruning
      const plan = rows(db, "EXPLAIN SELECT * FROM events WHERE k = 150").map((r) => r[0]).join("\n");
      assert.match(plan, /Append/);
      assert.match(plan, /events_hi/);
      assert.doesNotMatch(plan, /events_lo/);
      assert.doesNotMatch(plan, /events_def/);

      // Virtual catalogs: pg_partitioned_table & pg_inherits
      assert.deepEqual(
        rows(
          db,
          `SELECT c.relname, p.partstrat, p.partnatts, p.partattrs
           FROM pg_partitioned_table p JOIN pg_class c ON c.oid = p.partrelid
           ORDER BY c.relname`,
        ),
        [
          ["events", "r", 1, [1]],
          ["regions", "l", 1, [1]],
          ["shards", "h", 1, [1]],
        ],
      );
      assert.deepEqual(
        rows(
          db,
          `SELECT p.relname AS parent, c.relname AS child
           FROM pg_inherits i
           JOIN pg_class p ON p.oid = i.inhparent
           JOIN pg_class c ON c.oid = i.inhrelid
           WHERE p.relname = 'events'
           ORDER BY c.relname`,
        ),
        [["events", "events_def"], ["events", "events_hi"], ["events", "events_lo"]],
      );

      // dumpImage / fromImage round-trip preserves partitioning, routing, pruning and catalogs
      const restored = await Bloodgres.fromImage(db.dumpImage());
      try {
        assert.deepEqual(rows(restored, "SELECT k, v FROM events ORDER BY k"), [[120, "mid"], [150, "early"], [500, "overflow"]]);
        assert.deepEqual(rows(restored, "SELECT count(*) FROM regions"), [[2]]);
        assert.deepEqual(rows(restored, "SELECT count(*) FROM shards"), [[4]]);
        restored.exec("UPDATE events SET k = 25 WHERE k = 150");
        assert.deepEqual(rows(restored, "SELECT k, v FROM events_lo"), [[25, "early"]]);
        const plan2 = rows(restored, "EXPLAIN SELECT * FROM events WHERE k = 25").map((r) => r[0]).join("\n");
        assert.match(plan2, /Append/);
        assert.match(plan2, /events_lo/);
        assert.doesNotMatch(plan2, /events_hi/);
        assert.deepEqual(rows(restored, "SELECT count(*) FROM pg_partitioned_table"), [[3]]);
        assert.deepEqual(
          rows(restored, "SELECT count(*) FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE c.relkind = 'r'"),
          [[7]],
        );
        assert.deepEqual(rows(restored, "SELECT count(*) FROM pg_inherits"), [[10]]);
      } finally {
        restored.close();
      }
    }),

    "Phase 12: inline LZ4 TOAST, pg_column_size, Phase 12 GUCs, VACUUM, pg_statio_user_tables and image round-trip": withDb(async (db) => {
      db.exec(`
        SET work_mem = '2MB';
        SET toast_tuple_target = 1024;
        SET shared_buffers = '256kB';
        SET autovacuum = off;
        CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL, meta JSONB NOT NULL);
      `);
      assert.deepEqual(rows(db, "SHOW work_mem"), [["2MB"]]);
      assert.deepEqual(rows(db, "SHOW toast_tuple_target"), [["1024"]]);
      assert.deepEqual(rows(db, "SHOW shared_buffers"), [["256kB"]]);
      assert.deepEqual(rows(db, "SHOW autovacuum"), [["off"]]);

      const bigText = "bloodgres-wasm-toast-lz4-".repeat(400); // 10,000 B -> compresses inline with LZ4
      const bigJson = { tags: Array.from({ length: 300 }, () => "bloodgres"), payload: "repeat-".repeat(400) };
      db.query("INSERT INTO docs (body, meta) VALUES ($1, $2)", [bigText, bigJson]);
      db.query("INSERT INTO docs (body, meta) VALUES ($1, $2)", ["tiny", { ok: true }]);

      const [colSz, rawLen, metaSz] = rows(db, "SELECT pg_column_size(body) AS body_sz, length(body) AS raw_len, pg_column_size(meta) AS meta_sz FROM docs WHERE id = 1")[0];
      assert.ok(colSz < 256, `expected LZ4 compressed size < 256, got ${colSz}`);
      assert.equal(rawLen, bigText.length);
      assert.ok(metaSz < 512, `expected LZ4 compressed jsonb < 512, got ${metaSz}`);
      assert.deepEqual(db.query("SELECT body, meta FROM docs WHERE id = 1").rows, [{ body: bigText, meta: bigJson }]);

      // VACUUM & VACUUM ANALYZE work outside tx; VACUUM inside tx returns 25001
      db.exec("DELETE FROM docs WHERE id = 2");
      db.exec("VACUUM ANALYZE docs");
      throwsCode("25001", () => db.exec("BEGIN; VACUUM docs; COMMIT"));
      db.exec("ROLLBACK");

      // pg_statio_user_tables exposes expected columns for user tables
      const statio = db.query("SELECT schemaname, relname, heap_blks_read, heap_blks_hit, idx_blks_read, idx_blks_hit FROM pg_statio_user_tables WHERE relname = 'docs'").rows;
      assert.deepEqual(statio, [{ schemaname: "public", relname: "docs", heap_blks_read: 0, heap_blks_hit: 0, idx_blks_read: 0, idx_blks_hit: 0 }]);

      // dumpImage / fromImage round-trip preserves inline LZ4 toasted rows cleanly
      const restored = await Bloodgres.fromImage(db.dumpImage());
      try {
        assert.deepEqual(rows(restored, "SELECT count(*) FROM docs"), [[1]]);
        assert.deepEqual(restored.query("SELECT body, meta FROM docs WHERE id = 1").rows, [{ body: bigText, meta: bigJson }]);
        const [colSz2] = rows(restored, "SELECT pg_column_size(body) FROM docs WHERE id = 1")[0];
        assert.ok(colSz2 < 256);
      } finally {
        restored.close();
      }
    }),

    "Phase 13: logical CDC slots, COMMENT ON, LOCK TABLE, SQL PREPARE/EXECUTE, pg_dump catalogs and image round-trip": withDb(async (db) => {
      db.exec(`
        CREATE TYPE "über" AS ENUM ('draft', 'live');
        CREATE TABLE items (id SERIAL PRIMARY KEY, title TEXT NOT NULL, state "über" DEFAULT 'draft');
        CREATE INDEX idx_items_title ON items (title);
        COMMENT ON TABLE items IS 'catalogued items';
        COMMENT ON COLUMN items.title IS 'item display title';
      `);

      // Logical CDC slots (test_decoding + pgoutput) & pg_replication_slots
      assert.equal(rows(db, "SELECT pg_is_in_recovery()")[0][0], false);
      const slot = db.query("SELECT slot_name, lsn FROM pg_create_logical_replication_slot('wasm_cdc', 'test_decoding')").rows;
      assert.equal(slot[0].slot_name, "wasm_cdc");
      assert.match(slot[0].lsn, /^[0-9A-F]+\/[0-9A-F]+$/);

      db.exec("INSERT INTO items (title, state) VALUES ('alpha', 'live'), ('beta', 'draft')");
      const peeked = db.query("SELECT data FROM pg_logical_slot_peek_changes('wasm_cdc', NULL, NULL)").rows.map((r) => r.data);
      assert.ok(peeked.some((d) => d.includes("table public.items: INSERT:")), `expected INSERT CDC change, got ${JSON.stringify(peeked)}`);
      const consumed = db.query("SELECT data FROM pg_logical_slot_get_changes('wasm_cdc', NULL, NULL)").rows;
      assert.equal(consumed.length, peeked.length);
      assert.equal(db.query("SELECT data FROM pg_logical_slot_peek_changes('wasm_cdc', NULL, NULL)").rows.length, 0);

      const slots = db.query("SELECT slot_name, plugin, slot_type FROM pg_replication_slots ORDER BY slot_name").rows;
      assert.deepEqual(slots, [{ slot_name: "wasm_cdc", plugin: "test_decoding", slot_type: "logical" }]);

      // SQL PREPARE / EXECUTE / DEALLOCATE
      db.exec("PREPARE find_item(text) AS SELECT id, state::text FROM items WHERE title = $1");
      assert.deepEqual(rows(db, "EXECUTE find_item('alpha')"), [[1, "live"]]);
      db.exec("DEALLOCATE find_item");
      throwsCode("26000", () => db.exec("EXECUTE find_item('alpha')"));

      // LOCK TABLE inside transaction succeeds; outside transaction returns 25P01
      throwsCode("25P01", () => db.exec("LOCK TABLE items IN ACCESS SHARE MODE"));
      db.exec("BEGIN; LOCK TABLE items IN SHARE MODE NOWAIT; COMMIT");

      // pg_dump catalog & helper parity (comments, indexdef, serial sequence, format_type, pg_am)
      assert.deepEqual(rows(db, "SELECT obj_description('public.items'::regclass, 'pg_class')"), [["catalogued items"]]);
      assert.deepEqual(rows(db, "SELECT col_description('public.items'::regclass, 2)"), [["item display title"]]);
      assert.deepEqual(rows(db, "SELECT pg_get_serial_sequence('public.items', 'id')"), [["public.items_id_seq"]]);
      const idxDef = rows(db, "SELECT pg_get_indexdef('public.idx_items_title'::regclass)")[0][0];
      assert.match(idxDef, /CREATE INDEX idx_items_title ON public\.items/);
      assert.ok(rows(db, "SELECT count(*) FROM pg_am")[0][0] >= 3);

      // dumpImage / fromImage preserves comments, sequences, and replication slots
      const restored = await Bloodgres.fromImage(db.dumpImage());
      try {
        assert.deepEqual(rows(restored, "SELECT obj_description('public.items'::regclass, 'pg_class')"), [["catalogued items"]]);
        assert.deepEqual(rows(restored, "SELECT col_description('public.items'::regclass, 2)"), [["item display title"]]);
        assert.deepEqual(rows(restored, "SELECT slot_name FROM pg_replication_slots"), [["wasm_cdc"]]);
        assert.deepEqual(rows(restored, "SELECT title FROM items ORDER BY id"), [["alpha"], ["beta"]]);
      } finally {
        restored.close();
      }

      // Binary INTERVAL decoding & COPY FROM STDIN clean abort in exec()/query()
      assert.deepEqual(
        rows(db, "SELECT INTERVAL '1 year 2 mons 3 days 04:05:06.5' AS a, INTERVAL '-2 days -00:30:00' AS b, INTERVAL '0 seconds' AS c"),
        [["1 year 2 mons 3 days 04:05:06.5", "-2 days -00:30:00", "00:00:00"]],
      );
      throwsCode("0A000", () => db.exec("COPY items (title) FROM STDIN"));
      assert.deepEqual(rows(db, "SELECT 42"), [[42]]);
    }),

    "onNotification and pollNotifications on Bloodgres and BloodgresSession": withDb((db) => {
      assert.deepEqual(db.pollNotifications(), []);
      const received = [];
      const unsub = db.onNotification((n) => received.push(n));
      assert.deepEqual(db.pollNotifications(), []);
      unsub();
      unsub(); // idempotent
      assert.throws(() => db.onNotification(null), TypeError);

      const session = db.openSession();
      assert.deepEqual(session.pollNotifications(), []);
      const sUnsub = session.onNotification((n) => received.push(n));
      sUnsub();
      session.close();
      assert.throws(() => session.pollNotifications(), /closed/);
      assert.deepEqual(received, []);

      // Verify BloodgresSession handles piggybacked 'A' frames, empty-feed pollNotifications(),
      // unsubscribe, error replies with preceding 'A' frames, and TERMINATED cleanup.
      const notifMsg = (pid, ch, payload) => {
        const chB = text.encode(ch);
        const plB = text.encode(payload);
        const body = new Uint8Array(4 + chB.length + 1 + plB.length + 1);
        new DataView(body.buffer).setInt32(0, pid);
        body.set(chB, 4);
        body.set(plB, 4 + chB.length + 1);
        return message("A", body);
      };
      const concat = (...parts) => {
        const total = parts.reduce((n, p) => n + p.length, 0);
        const out = new Uint8Array(total);
        let off = 0;
        for (const p of parts) {
          out.set(p, off);
          off += p.length;
        }
        return out;
      };
      const readyI = message("Z", "I");
      const cmdComplete = (tag) => message("C", `${tag}\0`);
      const errFrame = message("E", "SERROR\0VERROR\0C42000\0Mboom\0\0");

      const feedInputs = [];
      const replies = [
        // 1. startup
        { status: 1, output: readyI },
        // 2. exec('SELECT 1') with two piggybacked 'A' frames while no listener is registered
        { status: 1, output: concat(notifMsg(101, "ch1", "queued-1"), cmdComplete("SELECT 1"), notifMsg(102, "ch2", ""), readyI) },
        // 3. pollNotifications() empty feed returning one more flushed 'A' frame
        { status: 1, output: notifMsg(103, "ch1", "flushed-3") },
        // 4. exec('SELECT 2') with listener registered -> dispatched immediately, not queued
        { status: 1, output: concat(notifMsg(104, "events", "live-4"), cmdComplete("SELECT 1"), readyI) },
        // 5. pollNotifications() empty feed with listener registered -> dispatches AND returns
        { status: 1, output: notifMsg(105, "events", "polled-5") },
        // 6. exec('FAIL') with 'A' frame before ErrorResponse 'E' -> notification still dispatched
        { status: 1, output: concat(notifMsg(106, "alerts", "before-err"), errFrame, readyI) },
        // 7. pollNotifications() with TERMINATED status -> closes session and still delivers final 'A'
        { status: 5, output: notifMsg(107, "bye", "last-words") },
      ];
      let closedCount = 0;
      const mockInstance = {
        catalogVersion: 0,
        feed(_handle, input) {
          feedInputs.push(input);
          return replies.shift();
        },
        closeSession() {
          closedCount++;
        },
      };
      const fake = new BloodgresSession(mockInstance, 1n, "postgres", () => {});

      // No listener yet: 'A' frames during exec() are buffered for pollNotifications(), never dropped.
      fake.exec("SELECT 1");
      const polled1 = fake.pollNotifications();
      assert.equal(feedInputs.at(-1).length, 0); // pollNotifications invokes empty feed([])
      assert.deepEqual(polled1, [
        { pid: 101, channel: "ch1", payload: "queued-1" },
        { pid: 102, channel: "ch2", payload: "" },
        { pid: 103, channel: "ch1", payload: "flushed-3" },
      ]);

      // Register listener
      const live = [];
      const stop = fake.onNotification((n) => live.push(n));
      fake.exec("SELECT 2");
      assert.deepEqual(live, [{ pid: 104, channel: "events", payload: "live-4" }]);

      const polled2 = fake.pollNotifications();
      assert.equal(feedInputs.at(-1).length, 0);
      assert.deepEqual(polled2, [{ pid: 105, channel: "events", payload: "polled-5" }]);
      assert.deepEqual(live, [
        { pid: 104, channel: "events", payload: "live-4" },
        { pid: 105, channel: "events", payload: "polled-5" },
      ]);

      // Error reply still delivers preceding 'A' frame
      throwsCode("42000", () => fake.exec("FAIL"));
      assert.deepEqual(live.at(-1), { pid: 106, channel: "alerts", payload: "before-err" });

      // Unsubscribe prevents receiving further callbacks, but a second listener still fires
      stop();
      const tail = [];
      fake.onNotification((n) => tail.push(n));
      assert.throws(() => fake.pollNotifications(), /terminated/);
      assert.equal(fake.closed, true);
      assert.equal(closedCount, 1);
      assert.equal(live.length, 3);
      assert.deepEqual(tail, [{ pid: 107, channel: "bye", payload: "last-words" }]);
    }),

    "notification hardening: throwing listeners, mid-batch unsubscribe/close, poll error preservation, and queue cap": () => {
      const notifMsg = (pid, ch, payload) => {
        const chB = text.encode(ch);
        const plB = text.encode(payload);
        const body = new Uint8Array(4 + chB.length + 1 + plB.length + 1);
        new DataView(body.buffer).setInt32(0, pid);
        body.set(chB, 4);
        body.set(plB, 4 + chB.length + 1);
        return message("A", body);
      };
      const concat = (...parts) => {
        const total = parts.reduce((n, p) => n + p.length, 0);
        const out = new Uint8Array(total);
        let off = 0;
        for (const p of parts) {
          out.set(p, off);
          off += p.length;
        }
        return out;
      };
      const readyI = message("Z", "I");
      const cmdComplete = (tag) => message("C", `${tag}\0`);
      const errFrame = message("E", "SERROR\0VERROR\0C42000\0Mdb-err\0\0");

      // #3: Throwing listener never skips other listeners, never drops later frames, never masks
      // DB ErrorResponse / TERMINATED, and never loses drained queue when pollNotifications() fails.
      const prevReportError = globalThis.reportError;
      const reported = [];
      globalThis.reportError = (err) => reported.push(err);
      try {
        const replies = [
          { status: 1, output: readyI },
          // exec with 2 notifications: listener1 throws on first, listener2 still gets both
          { status: 1, output: concat(notifMsg(1, "c", "n1"), notifMsg(2, "c", "n2"), cmdComplete("COMMIT"), readyI) },
          // exec with ErrorResponse + notification: DB error still thrown, listener error isolated
          { status: 1, output: concat(notifMsg(3, "c", "n3"), errFrame, readyI) },
          // pollNotifications with 2 notifications while listener1 throws
          { status: 1, output: concat(notifMsg(4, "c", "n4"), notifMsg(5, "c", "n5")) },
        ];
        const s = new BloodgresSession(
          { catalogVersion: 0, feed: () => replies.shift(), closeSession: () => {} },
          1n,
          "postgres",
          () => {},
        );
        const seen2 = [];
        s.onNotification((n) => {
          throw new Error(`listener-boom:${n.payload}`);
        });
        s.onNotification((n) => seen2.push(n.payload));

        s.exec("COMMIT");
        assert.deepEqual(seen2, ["n1", "n2"]);
        throwsCode("42000", () => s.exec("BAD"));
        assert.deepEqual(seen2, ["n1", "n2", "n3"]);
        const polled = s.pollNotifications();
        assert.deepEqual(polled.map((n) => n.payload), ["n4", "n5"]);
        assert.deepEqual(seen2, ["n1", "n2", "n3", "n4", "n5"]);
        assert.deepEqual(reported.map((e) => e.message), [
          "listener-boom:n1",
          "listener-boom:n2",
          "listener-boom:n3",
          "listener-boom:n4",
          "listener-boom:n5",
        ]);
      } finally {
        if (prevReportError === undefined) delete globalThis.reportError;
        else globalThis.reportError = prevReportError;
      }

      // #3: pollNotifications() preserves buffered #pendingNotifications if feed() throws.
      {
        let failOnce = true;
        const replies = [
          { status: 1, output: readyI },
          { status: 1, output: concat(notifMsg(10, "q", "saved"), cmdComplete("SELECT 1"), readyI) },
          { status: 1, output: notifMsg(11, "q", "after-retry") },
        ];
        const s = new BloodgresSession(
          {
            catalogVersion: 0,
            feed(_h, input) {
              if (input && input.length === 0 && failOnce) {
                failOnce = false;
                throw new Error("transient-feed-error");
              }
              return replies.shift();
            },
            closeSession: () => {},
          },
          1n,
          "postgres",
          () => {},
        );
        s.exec("SELECT 1");
        assert.throws(() => s.pollNotifications(), /transient-feed-error/);
        assert.deepEqual(s.pollNotifications().map((n) => n.payload), ["saved", "after-retry"]);
      }

      // #4: Self-unsubscribe, cross-unsubscribe, session.close(), and TERMINATED unsubscribe
      // immediately take effect for remaining listeners and notifications in the same batch.
      {
        const replies = [
          { status: 1, output: readyI },
          { status: 1, output: concat(notifMsg(1, "c", "a"), notifMsg(2, "c", "b"), cmdComplete("SELECT 1"), readyI) },
          { status: 1, output: concat(notifMsg(3, "c", "c"), notifMsg(4, "c", "d"), cmdComplete("SELECT 1"), readyI) },
        ];
        const s = new BloodgresSession(
          { catalogVersion: 0, feed: () => replies.shift(), closeSession: () => {} },
          1n,
          "postgres",
          () => {},
        );
        const log = [];
        let unsub1;
        let unsub2;
        unsub1 = s.onNotification((n) => {
          log.push(`1:${n.payload}`);
          unsub1();
          unsub2();
        });
        unsub2 = s.onNotification((n) => log.push(`2:${n.payload}`));
        const unsub3 = s.onNotification((n) => log.push(`3:${n.payload}`));

        s.exec("SELECT 1");
        // listener1 unsubscribes itself and listener2 on 'a': listener2 is skipped even for 'a',
        // and neither listener1 nor listener2 runs on 'b'; listener3 receives both 'a' and 'b'.
        assert.deepEqual(log, ["1:a", "3:a", "3:b"]);
        unsub3();

        // session.close() inside a listener halts delivery of remaining notifications in the batch.
        const closeLog = [];
        s.onNotification((n) => {
          closeLog.push(`close1:${n.payload}`);
          s.close();
        });
        s.onNotification((n) => closeLog.push(`close2:${n.payload}`));
        s.exec("SELECT 1");
        assert.deepEqual(closeLog, ["close1:c"]);
        assert.equal(s.closed, true);
      }

      // #4: Unsubscribe inside final TERMINATED batch stops subsequent notifications/listeners.
      {
        const replies = [
          { status: 1, output: readyI },
          { status: 5, output: concat(notifMsg(1, "bye", "f1"), notifMsg(2, "bye", "f2")) },
        ];
        const s = new BloodgresSession(
          { catalogVersion: 0, feed: () => replies.shift(), closeSession: () => {} },
          1n,
          "postgres",
          () => {},
        );
        const log = [];
        let u1;
        let u2;
        u1 = s.onNotification((n) => {
          log.push(`t1:${n.payload}`);
          u1();
          u2();
        });
        u2 = s.onNotification((n) => log.push(`t2:${n.payload}`));
        s.onNotification((n) => log.push(`t3:${n.payload}`));
        assert.throws(() => s.pollNotifications(), /terminated/);
        assert.deepEqual(log, ["t1:f1", "t3:f1", "t3:f2"]);
      }

      // #5: Unlistened #pendingNotifications is capped at 10,000 (dropping oldest) without spread overflow.
      {
        const frames = [];
        for (let i = 0; i < 10_050; i++) frames.push(notifMsg(i, "c", String(i)));
        frames.push(cmdComplete("SELECT 1"), readyI);
        const replies = [
          { status: 1, output: readyI },
          { status: 1, output: concat(...frames) },
          { status: 1, output: new Uint8Array(0) },
        ];
        const s = new BloodgresSession(
          { catalogVersion: 0, feed: () => replies.shift(), closeSession: () => {} },
          1n,
          "postgres",
          () => {},
        );
        s.exec("SELECT 1");
        const polled = s.pollNotifications();
        assert.equal(polled.length, 10_000);
        assert.equal(polled[0].payload, "50");
        assert.equal(polled.at(-1).payload, "10049");
      }
    },
  };
}

export function wireCases(wire) {
  const { MessageWriter, Oid, decodeValue, encodeParam, readFields, readMessages, readNotification, readRow, resultFormat } = wire;
  const concat = (...parts) => {
    const total = parts.reduce((n, p) => n + p.length, 0);
    const out = new Uint8Array(total);
    let off = 0;
    for (const p of parts) {
      out.set(p, off);
      off += p.length;
    }
    return out;
  };
  const i32 = (v) => {
    const b = new Uint8Array(4);
    new DataView(b.buffer).setInt32(0, v);
    return b;
  };
  const i64 = (v) => {
    const b = new Uint8Array(8);
    new DataView(b.buffer).setBigInt64(0, v);
    return b;
  };
  const u16 = (v) => {
    const b = new Uint8Array(2);
    new DataView(b.buffer).setUint16(0, v);
    return b;
  };
  const notifBody = (pid, channel, payload) => concat(i32(pid), text.encode(`${channel}\0${payload}\0`));
  const rangeBin = (flags, lo, hi) => {
    const parts = [Uint8Array.of(flags)];
    if (lo !== undefined) parts.push(i32(lo.length), lo);
    if (hi !== undefined) parts.push(i32(hi.length), hi);
    return concat(...parts);
  };

  return {
    "wire: Phase 10 OID constants": () => {
      assert.equal(Oid.CIDR, 650);
      assert.equal(Oid.INET, 869);
      assert.equal(Oid.INT4RANGE, 3904);
      assert.equal(Oid.NUMRANGE, 3906);
      assert.equal(Oid.TSTZRANGE, 3910);
      assert.equal(Oid.DATERANGE, 3912);
      assert.equal(Oid.INT8RANGE, 3926);
    },

    "wire: NotificationResponse ('A') frame decoding": () => {
      const n1 = message("A", notifBody(42, "orders", '{"id":1}'));
      const n2 = message("A", notifBody(0, "empty_payload", ""));
      const n3 = message("A", notifBody(2147483647, "uni_ch", "héllo 🐘"));
      const stream = concat(n1, message("C", "SELECT 1\0"), n2, n3, message("Z", "I"));
      const frames = [...readMessages(stream)];
      assert.deepEqual(frames.map((f) => f.tag), ["A", "C", "A", "A", "Z"]);
      assert.deepEqual(readNotification(frames[0].body), { pid: 42, channel: "orders", payload: '{"id":1}' });
      assert.deepEqual(readNotification(frames[2].body), { pid: 0, channel: "empty_payload", payload: "" });
      assert.deepEqual(readNotification(frames[3].body), { pid: 2147483647, channel: "uni_ch", payload: "héllo 🐘" });

      // Malformed 'A' bodies throw RangeError
      assert.throws(() => readNotification(new Uint8Array(5)), RangeError);
      assert.throws(() => readNotification(concat(i32(1), text.encode("no_nul_at_all"))), RangeError);
      assert.throws(() => readNotification(concat(i32(1), text.encode("ch\0unterminated"))), RangeError);
      assert.throws(() => readNotification(concat(notifBody(1, "ch", "ok"), Uint8Array.of(99))), RangeError);
    },

    "wire: inet & cidr binary and text decoding": () => {
      // IPv4 inet host (/32 omits prefix) & subnet
      assert.equal(decodeValue(Uint8Array.of(2, 32, 0, 4, 192, 168, 1, 5), Oid.INET), "192.168.1.5");
      assert.equal(decodeValue(Uint8Array.of(2, 24, 0, 4, 192, 168, 1, 5), Oid.INET), "192.168.1.5/24");
      // IPv4 cidr always includes prefix
      assert.equal(decodeValue(Uint8Array.of(2, 24, 1, 4, 192, 168, 1, 0), Oid.CIDR), "192.168.1.0/24");
      assert.equal(decodeValue(Uint8Array.of(2, 32, 1, 4, 10, 0, 0, 1), Oid.CIDR), "10.0.0.1/32");
      // IPv6 inet & cidr with RFC 5952 zero compression
      assert.equal(
        decodeValue(Uint8Array.of(3, 128, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1), Oid.INET),
        "::1",
      );
      assert.equal(
        decodeValue(Uint8Array.of(3, 32, 1, 16, 0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0), Oid.CIDR),
        "2001:db8::/32",
      );
      assert.equal(
        decodeValue(Uint8Array.of(3, 0, 1, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0), Oid.CIDR),
        "::/0",
      );
      // Single zero group is NOT compressed per RFC 5952
      assert.equal(
        decodeValue(Uint8Array.of(3, 128, 0, 16, 0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5), Oid.INET),
        "2001:db8:0:1:2:3:4:5",
      );
      // Text format (format = 0)
      assert.equal(decodeValue(text.encode("192.168.1.5/24"), Oid.INET, 0), "192.168.1.5/24");
      assert.equal(decodeValue(text.encode("2001:db8::/32"), Oid.CIDR, 0), "2001:db8::/32");
      // Malformed binary inet
      assert.throws(() => decodeValue(Uint8Array.of(2, 32), Oid.INET), RangeError);
      assert.throws(() => decodeValue(Uint8Array.of(9, 32, 0, 4, 1, 2, 3, 4), Oid.INET), RangeError);
      assert.throws(() => decodeValue(Uint8Array.of(2, 33, 0, 4, 1, 2, 3, 4), Oid.INET), RangeError);
      assert.throws(() => decodeValue(Uint8Array.of(3, 129, 0, 16, ...new Uint8Array(16)), Oid.INET), RangeError);
    },

    "wire: range types binary and text decoding": () => {
      // empty, unbounded, one-sided, bounded
      assert.equal(decodeValue(Uint8Array.of(0x01), Oid.INT4RANGE), "empty");
      assert.equal(decodeValue(Uint8Array.of(0x18), Oid.INT4RANGE), "(,)");
      assert.equal(decodeValue(rangeBin(0x02, i32(1), i32(10)), Oid.INT4RANGE), "[1,10)");
      assert.equal(decodeValue(rangeBin(0x04 | 0x08, undefined, i32(10)), Oid.INT4RANGE), "(,10]");
      assert.equal(decodeValue(rangeBin(0x02 | 0x10, i32(-5), undefined), Oid.INT4RANGE), "[-5,)");
      // int8range with > MAX_SAFE_INTEGER bounds
      assert.equal(
        decodeValue(rangeBin(0x02, i64(9007199254740993n), i64(9007199254740999n)), Oid.INT8RANGE),
        "[9007199254740993,9007199254740999)",
      );
      // numrange: binary numeric for 1.5 (count=2, weight=0, sign=0, scale=1, digits=[1, 5000])
      const num15 = concat(u16(2), u16(0), u16(0), u16(1), u16(1), u16(5000));
      const num25 = concat(u16(2), u16(0), u16(0), u16(1), u16(2), u16(5000));
      assert.equal(decodeValue(rangeBin(0x06, num15, num25), Oid.NUMRANGE), "[1.5,2.5]");
      // daterange: 0 = 2000-01-01, 31 = 2000-02-01, infinity
      assert.equal(decodeValue(rangeBin(0x02, i32(0), i32(31)), Oid.DATERANGE), "[2000-01-01,2000-02-01)");
      assert.equal(decodeValue(rangeBin(0x06, i32(-0x80000000), i32(0x7fffffff)), Oid.DATERANGE), "[-infinity,infinity]");
      // tstzrange: 0 = 2000-01-01 00:00:00+00, 123456us = 2000-01-01 00:00:00.123456+00
      assert.equal(
        decodeValue(rangeBin(0x02, i64(0n), i64(123_456n)), Oid.TSTZRANGE),
        '["2000-01-01 00:00:00+00","2000-01-01 00:00:00.123456+00")',
      );
      // Text format (format = 0) via decodeValue and readFields/readRow
      assert.equal(decodeValue(text.encode("[1,10)"), Oid.INT4RANGE, 0), "[1,10)");
      assert.equal(decodeValue(text.encode("[2024-01-01,2024-02-01)"), Oid.DATERANGE, 0), "[2024-01-01,2024-02-01)");
      // Build a RowDescription ('T') with format=0 (text) and format=1 (binary) columns
      const fieldDesc = (name, oid, fmt) => concat(text.encode(`${name}\0`), new Uint8Array(6), i32(oid), new Uint8Array(6), u16(fmt));
      const fields = readFields(concat(u16(2), fieldDesc("r_txt", Oid.INT4RANGE, 0), fieldDesc("ip_bin", Oid.INET, 1)));
      assert.deepEqual(fields, [
        { name: "r_txt", dataTypeID: Oid.INT4RANGE, format: 0 },
        { name: "ip_bin", dataTypeID: Oid.INET, format: 1 },
      ]);
      const cell0 = text.encode("[1,10)");
      const cell1 = Uint8Array.of(2, 24, 0, 4, 10, 0, 0, 5);
      const row = readRow(concat(u16(2), i32(cell0.length), cell0, i32(cell1.length), cell1), fields);
      assert.deepEqual(row, { r_txt: "[1,10)", ip_bin: "10.0.0.5/24" });

      // Malformed binary ranges
      assert.throws(() => decodeValue(new Uint8Array(0), Oid.INT4RANGE), RangeError);
      assert.throws(() => decodeValue(Uint8Array.of(0x20), Oid.INT4RANGE), RangeError);
      assert.throws(() => decodeValue(Uint8Array.of(0x03), Oid.INT4RANGE), RangeError);
      assert.throws(() => decodeValue(Uint8Array.of(0x01, 0x00), Oid.INT4RANGE), RangeError);
      assert.throws(() => decodeValue(Uint8Array.of(0x0a), Oid.INT4RANGE), RangeError);
      assert.throws(() => decodeValue(Uint8Array.of(0x14), Oid.INT4RANGE), RangeError);
      assert.throws(() => decodeValue(concat(rangeBin(0x02, i32(1), i32(2)), Uint8Array.of(0)), Oid.INT4RANGE), RangeError);

      // #7: Strict hex nibble validation in text-format bytea
      assert.deepEqual(decodeValue(text.encode("\\xdeadBEEF"), Oid.BYTEA, 0), Uint8Array.of(0xde, 0xad, 0xbe, 0xef));
      for (const bad of ["\\x1g", "\\x-1", "\\x 1", "\\x+1", "\\x123"]) {
        assert.throws(() => decodeValue(text.encode(bad), Oid.BYTEA, 0), RangeError, bad);
      }

      // #8: Strict binary numeric validation (trailing bytes, bad sign, non-zero ndigits on special, digit >= 10000, bad scale)
      assert.throws(() => decodeValue(concat(num15, Uint8Array.of(0, 0)), Oid.NUMERIC), RangeError);
      assert.throws(() => decodeValue(concat(u16(0), u16(0), u16(0x1234), u16(0)), Oid.NUMERIC), RangeError);
      assert.throws(() => decodeValue(concat(u16(1), u16(0), u16(0xc000), u16(0), u16(1)), Oid.NUMERIC), RangeError);
      assert.throws(() => decodeValue(concat(u16(1), u16(0), u16(0x0000), u16(0), u16(10000)), Oid.NUMERIC), RangeError);
      assert.throws(() => decodeValue(concat(u16(0), u16(0), u16(0x0000), u16(0x4000)), Oid.NUMERIC), RangeError);
    },

    "wire: Phase 11 catalog OIDs and array decoding": () => {
      const u32 = (v) => {
        const b = new Uint8Array(4);
        new DataView(b.buffer).setUint32(0, v);
        return b;
      };
      const i16 = (v) => {
        const b = new Uint8Array(2);
        new DataView(b.buffer).setInt16(0, v);
        return b;
      };
      const arrBin = (elemOid, items) => {
        const parts = [i32(1), i32(items.some((x) => x === null) ? 1 : 0), u32(elemOid), i32(items.length), i32(1)];
        for (const item of items) {
          if (item === null) parts.push(i32(-1));
          else parts.push(i32(item.length), item);
        }
        return concat(...parts);
      };

      assert.equal(Oid.NAME, 19);
      assert.equal(Oid.OID, 26);
      assert.equal(Oid.XID, 28);

      // Scalar name, oid, xid (binary & text, including unsigned uint32 > 2^31)
      assert.equal(decodeValue(text.encode("postgres"), Oid.NAME), "postgres");
      assert.equal(decodeValue(text.encode("postgres"), Oid.NAME, 0), "postgres");
      assert.equal(decodeValue(u32(16384), Oid.OID), 16384);
      assert.equal(decodeValue(u32(0x80000001), Oid.XID), 2147483649);
      assert.equal(decodeValue(text.encode("2147483649"), Oid.XID, 0), 2147483649);

      // Binary arrays used by Phase 11 catalogs (name[], int2[], text[], xid[], oid[])
      assert.deepEqual(
        decodeValue(arrBin(Oid.NAME, [text.encode("public"), text.encode("app_role")]), 1003),
        ["public", "app_role"],
      );
      assert.deepEqual(decodeValue(arrBin(Oid.INT2, [i16(1), i16(2)]), 1005), [1, 2]);
      assert.deepEqual(decodeValue(arrBin(Oid.TEXT, [text.encode("a"), null, text.encode("b")]), 1009), ["a", null, "b"]);
      assert.deepEqual(decodeValue(arrBin(Oid.XID, [u32(3), u32(0x80000005)]), 1011), [3, 2147483653]);
      assert.deepEqual(decodeValue(arrBin(Oid.OID, [u32(10), u32(16385)]), 1028), [10, 16385]);

      // Parameter encoding for catalog arrays
      assert.equal(plain(encodeParam(["public", "app_role"], 1003).data), '{"public","app_role"}');
      assert.equal(plain(encodeParam([1, 2], 1005).data), '{"1","2"}');
      assert.equal(plain(encodeParam([3, 4], 1011).data), '{"3","4"}');
      assert.equal(plain(encodeParam([10, 16385], 1028).data), '{"10","16385"}');
    },

    "wire: arrays of any shape, and ones that are damaged": () => {
      const array = (element, dims, items, { nulls = 0 } = {}) =>
        concat(i32(dims.length), i32(nulls), i32(element), ...dims.flatMap((n) => [i32(n), i32(1)]),
          ...items.flatMap((item) => item === null ? [i32(-1)] : [i32(item.length), item]));
      const ints = (...values) => values.map((v) => v === null ? null : i32(v));
      const decode = (bytes) => decodeValue(bytes, 1007);
      assert.deepEqual(decode(array(23, [], [])), []);
      assert.deepEqual(decode(array(23, [2, 2], ints(1, 2, 3, 4))), [[1, 2], [3, 4]]);
      assert.deepEqual(decode(array(23, [1, 2, 3], ints(1, 2, 3, 4, 5, null), { nulls: 1 })), [[[1, 2, 3], [4, 5, null]]]);
      const good = array(23, [2, 2], ints(1, 2, 3, 4));
      for (let n = 0; n < good.length; n++) assert.throws(() => decode(good.subarray(0, n)), RangeError, `cut at ${n}`);
      assert.throws(() => decode(array(23, [0x7fffffff, 0x7fffffff], ints(1))), RangeError);
      assert.throws(() => decode(array(23, [-1], [])), RangeError);
    },

    "wire: values of the wrong length are refused": () => {
      for (const name of ["BOOL", "INT2", "INT4", "INT8", "FLOAT8", "UUID", "TID", "MACADDR", "MACADDR8", "MONEY", "POINT", "LSEG", "BOX", "LINE", "CIRCLE", "INTERVAL", "TIMESTAMP"]) {
        assert.equal(resultFormat(Oid[name]), 1, name);
        for (const length of [0, 3, 33]) assert.throws(() => decodeValue(new Uint8Array(length), Oid[name]), RangeError, `${name} of ${length}`);
      }
      // A count that is larger than what follows it must not be believed.
      for (const name of ["BIT", "VARBIT", "PATH", "POLYGON", "VECTOR", "HSTORE", "INT4MULTIRANGE", "TSRANGE"]) {
        assert.throws(() => decodeValue(new Uint8Array(9).fill(0x7f), Oid[name]), RangeError, name);
      }
    },

    "wire: messages that are cut short are refused": () => {
      const whole = message("Z", "I");
      for (let n = 1; n < whole.length; n++) assert.throws(() => [...readMessages(whole.subarray(0, n))], RangeError);
      assert.throws(() => [...readMessages(Uint8Array.of(90, 0, 0, 0, 3))], RangeError);
    },

    "wire: each column has a format of its own": () => {
      assert.equal(resultFormat(Oid.INT4), 1);
      assert.equal(resultFormat(3807), 1);
      for (const unknown of [3614, 2249, 99999]) assert.equal(resultFormat(unknown), 0);
      const tail = (formats) => [...new MessageWriter().bind("s", [], formats).finish()].slice(5 + 1 + 2 + 2 + 2);
      assert.deepEqual(tail(undefined), [0, 1, 0, 1]);
      assert.deepEqual(tail([1, 0]), [0, 2, 0, 1, 0, 0]);
      assert.deepEqual(tail([]), [0, 0]);
    },
  };
}
