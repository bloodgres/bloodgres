import assert from "node:assert/strict";
import fsp from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  BloodgresError,
  BloodgresServer,
  PgWireClient,
  _wireInternals,
} from "./pg_wire_client.mjs";

test("TCP SSLRequest + AuthenticationCleartextPassword handshake & 28P01 rejection", async () => {
  const server = await BloodgresServer.inMemory("js_app");
  try {
    assert.equal(server.isAlive, true);
    assert.ok(server.port >= 1 && server.port <= 65535);
    assert.equal(server.database, "js_app");
    assert.equal(server.username, "postgres");
    assert.ok(server.password.length >= 16);
    assert.ok(server.tcpUrl.includes(server.password));
    assert.equal(server.prismaUrl, server.tcpUrl);
    assert.equal(server.drizzleUrl, server.tcpUrl);
    assert.ok(!server.toString().includes(server.password), "toString must redact password");

    const client = await server.connect();
    try {
      const res = await client.query("SELECT 21 * 2 AS answer, current_database() AS db");
      assert.deepEqual(res.columns, ["answer", "db"]);
      assert.equal(res.rowObjects[0].answer, "42");
      assert.equal(res.rowObjects[0].db, "js_app");
      assert.ok(client.backendPid !== 0);
    } finally {
      await client.close();
    }

    await assert.rejects(
      () =>
        PgWireClient.connect({
          host: server.host,
          port: server.port,
          user: server.username,
          password: "bad-password-token",
          database: server.database,
        }),
      (err) => err instanceof BloodgresError && err.code === "28P01",
    );
  } finally {
    await server.close();
    assert.equal(server.isAlive, false);
  }
});

test("Unix domain socket connection (passwordless local peer)", async (t) => {
  if (process.platform === "win32") {
    t.skip("Unix domain sockets not applicable on Windows");
    return;
  }
  const server = await BloodgresServer.inMemory("uds_app");
  try {
    assert.ok(server.socketDir, "socketDir should be parsed from UDS_URL");
    const client = await server.connectUds();
    try {
      const res = await client.query("SELECT 'hello-uds' AS greeting");
      assert.equal(res.scalar(), "hello-uds");
    } finally {
      await client.close();
    }
  } finally {
    await server.close();
  }
});

test("DDL, transactions, savepoints, JSONB, and pgvector HNSW", async () => {
  const server = await BloodgresServer.inMemory("features_app");
  const client = await server.connect();
  try {
    await client.execute("CREATE EXTENSION IF NOT EXISTS vector");
    await client.execute(`
      CREATE TABLE items (
        id BIGSERIAL PRIMARY KEY,
        meta JSONB NOT NULL,
        embedding vector(4) NOT NULL
      );
      CREATE INDEX items_emb_hnsw ON items USING hnsw (embedding vector_cosine_ops);
    `);

    await client.execute("BEGIN");
    await client.execute(`
      INSERT INTO items (meta, embedding) VALUES
        ('{"name":"alpha","tier":"pro"}', '[1, 0, 0, 0]'),
        ('{"name":"beta","tier":"pro"}', '[0.9, 0.1, 0, 0]'),
        ('{"name":"gamma","tier":"free"}', '[0, 0, 1, 0]')
    `);
    await client.execute("SAVEPOINT sp_drop");
    await client.execute("DELETE FROM items");
    await client.execute("ROLLBACK TO SAVEPOINT sp_drop");
    await client.execute("COMMIT");

    const jsonb = await client.query(`
      SELECT meta->>'name' AS name
      FROM items
      WHERE meta @> '{"tier":"pro"}'::jsonb
      ORDER BY id
    `);
    assert.deepEqual(
      jsonb.rowObjects.map((r) => r.name),
      ["alpha", "beta"],
    );

    const nearest = await client.query(`
      SELECT meta->>'name' AS name
      FROM items
      ORDER BY embedding <=> '[0.97, 0.03, 0, 0]'::vector
      LIMIT 2
    `);
    assert.deepEqual(
      nearest.rowObjects.map((r) => r.name),
      ["alpha", "beta"],
    );
  } finally {
    await client.close();
    await server.close();
  }
});

test("statement_timeout raises 57014 and preserves session usability", async () => {
  const server = await BloodgresServer.inMemory("timeout_js");
  const client = await server.connect();
  try {
    await client.execute("SET statement_timeout = '25ms'");
    await assert.rejects(
      () =>
        client.query(
          "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b",
        ),
      (err) => err instanceof BloodgresError && err.code === "57014",
    );

    await client.execute("SET statement_timeout = '0'");
    const ok = await client.query("SELECT 7 * 6 AS n");
    assert.equal(ok.scalar(), "42");
  } finally {
    await client.close();
    await server.close();
  }
});

test("COPY FROM STDIN fails instead of waiting, and the session goes on", async () => {
  const server = await BloodgresServer.inMemory("copy_js");
  const client = await server.connect();
  try {
    await client.execute("CREATE TABLE tcopy (a INT)");
    for (const sql of ["COPY tcopy FROM STDIN", "SELECT repeat('x', 10000); COPY tcopy FROM STDIN; SELECT 1"]) {
      await assert.rejects(
        () => client.query(sql, { timeoutMs: 10_000 }),
        (err) => err instanceof BloodgresError && err.code === "57014",
      );
      assert.equal((await client.query("SELECT 123 + count(*) FROM tcopy")).scalar(), "123");
    }
  } finally {
    await client.close();
    await server.close();
  }
});

test("out-of-band CancelRequest aborts in-flight query with 57014", async () => {
  const server = await BloodgresServer.inMemory("cancel_js");
  const client = await server.connect();
  try {
    const cancelTimer = setTimeout(() => {
      client.cancelQuery().catch(() => {});
    }, 30);
    try {
      await assert.rejects(
        () =>
          client.query(
            "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b",
          ),
        (err) => err instanceof BloodgresError && err.code === "57014",
      );
    } finally {
      clearTimeout(cancelTimer);
    }

    const ok = await client.query("SELECT 'recovered' AS status");
    assert.equal(ok.scalar(), "recovered");
  } finally {
    await client.close();
    await server.close();
  }
});

test("multi-session FOR UPDATE SKIP LOCKED queue semantics", async () => {
  const server = await BloodgresServer.inMemory("queue_js");
  const w1 = await server.connect();
  const w2 = await server.connect();
  try {
    await w1.execute("CREATE TABLE jobs (id INT PRIMARY KEY, payload TEXT)");
    await w1.execute("INSERT INTO jobs VALUES (1, 'first'), (2, 'second')");

    await w1.execute("BEGIN");
    const j1 = await w1.query("SELECT id FROM jobs ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1");
    assert.equal(j1.scalar(), "1");

    await w2.execute("BEGIN");
    const j2 = await w2.query("SELECT id FROM jobs ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1");
    assert.equal(j2.scalar(), "2");

    await w1.execute("COMMIT");
    await w2.execute("COMMIT");
  } finally {
    await w2.close();
    await w1.close();
    await server.close();
  }
});

test("wire hardening regressions: unsigned OIDs, 08P01 bounds, __proto__, NUL, timeout, O(N) large payload, SIGKILL isAlive", async () => {
  // 1. Regression for #13: RowDescription OID >= 2^31 must decode unsigned, and truncated metadata throws 08P01.
  const highOidDesc = Buffer.concat([
    Buffer.from([0, 1]), // 1 col
    Buffer.from("c\0", "utf8"),
    Buffer.from([
      0, 0, 0, 0, // tableOid
      0, 1, // attrNum
      0x80, 0x00, 0x00, 0x01, // typeOid = 2147483649 (unsigned!)
      0, 4, // typeSize
      0xff, 0xff, 0xff, 0xff, // typeMod
      0, 0, // format
    ]),
  ]);
  const parsedDesc = _wireInternals.parseRowDescription(highOidDesc);
  assert.deepEqual(parsedDesc.columns, ["c"]);
  assert.deepEqual(parsedDesc.typeOids, [2_147_483_649]);

  assert.throws(
    () => _wireInternals.parseRowDescription(Buffer.from([0, 1, 0x61, 0, 0, 0])),
    (err) => err instanceof BloodgresError && err.code === "08P01",
  );

  // 2. Regression for #13: DataRow MAX_INT32, -2, and truncation throw 08P01; -1 is NULL.
  for (const badRow of [
    Buffer.from([0, 1, 0x7f, 0xff, 0xff, 0xff, 0x61]),
    Buffer.from([0, 1, 0xff, 0xff, 0xff, 0xfe]),
    Buffer.from([0, 1, 0, 0, 0, 10, 0x68, 0x69]),
  ]) {
    assert.throws(
      () => _wireInternals.parseDataRow(badRow),
      (err) => err instanceof BloodgresError && err.code === "08P01",
    );
  }
  assert.deepEqual(
    _wireInternals.parseDataRow(Buffer.from([0, 2, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 2, 0x6f, 0x6b])),
    [null, "ok"],
  );

  // 3. Regression for #25: 'V' non-localized severity takes precedence over later 'S'.
  const errBuf = Buffer.from("VFATAL\0SFEHLER\0C28P01\0Mbad auth\0\0", "utf8");
  const parsedErr = _wireInternals.parseErrorResponse(errBuf);
  assert.equal(parsedErr.severity, "FATAL");
  assert.equal(parsedErr.code, "28P01");

  // 4. Regression for #20: explicit empty database name rejected.
  await assert.rejects(() => BloodgresServer.start({ database: "" }), /non-empty/);

  // 5. Live checks: __proto__ column preservation, embedded NUL rejection, large >256 KiB payload,
  //    timeout invalidation, and external SIGKILL isAlive check.
  const server = await BloodgresServer.inMemory("hardening_js");
  const client = await server.connect();
  try {
    // __proto__ column must be stored as an own enumerable property without dropping or polluting prototype.
    const protoRes = await client.query('SELECT \'safe-val\' AS "__proto__"');
    assert.equal(Object.prototype.hasOwnProperty.call(protoRes.rowObjects[0], "__proto__"), true);
    assert.equal(protoRes.rowObjects[0]["__proto__"], "safe-val");
    assert.equal(Object.getPrototypeOf(protoRes.rowObjects[0]), Object.prototype);

    // Embedded NUL in SQL rejected with 22021.
    await assert.rejects(
      () => client.query("SELECT 'before'\0; SELECT 'after'"),
      (err) => err instanceof BloodgresError && err.code === "22021",
    );

    // Large multi-chunk response (> 256 KiB) exercising O(N) chunk queue.
    const bigRes = await client.query("SELECT repeat('x', 300000) AS big");
    assert.equal(bigRes.scalar().length, 300_000);

    // Query timeout invalidates connection so subsequent query cannot read stale frames.
    await client.execute("SET statement_timeout = '300ms'");
    await assert.rejects(
      () =>
        client.query(
          "SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b",
          { timeoutMs: 50 },
        ),
      /timed out/i,
    );
    assert.equal(client.closed, true);
    await assert.rejects(() => client.query("SELECT 'NEW_QUERY'"), /closed/i);
  } finally {
    await client.close();
  }

  // External SIGKILL must flip server.isAlive to false and let close() finish cleanly.
  server._child.kill("SIGKILL");
  await server._exitPromise;
  assert.equal(server.isAlive, false);
  await server.close();
});

test("durable --dir persistence survives graceful SIGTERM close and reopen", async () => {
  const dataDir = await fsp.mkdtemp(path.join(os.tmpdir(), "bloodgres-js-durable-"));
  try {
    const first = await BloodgresServer.open(dataDir, "durable_js");
    const c1 = await first.connect();
    try {
      await c1.execute("CREATE TABLE settings (k TEXT PRIMARY KEY, v TEXT NOT NULL)");
      await c1.execute("INSERT INTO settings VALUES ('theme', 'crimson')");
    } finally {
      await c1.close();
      await first.close();
    }

    const second = await BloodgresServer.open(dataDir, "durable_js");
    const c2 = await second.connect();
    try {
      const res = await c2.query("SELECT v FROM settings WHERE k = 'theme'");
      assert.equal(res.scalar(), "crimson");
    } finally {
      await c2.close();
      await second.close();
    }
  } finally {
    await fsp.rm(dataDir, { recursive: true, force: true });
  }
});
