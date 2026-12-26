import assert from "node:assert/strict";
import fsp from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import { BloodgresError, BloodgresServer, PgWireClient } from "./pg_wire_client.mjs";

test("TCP SSLRequest + AuthenticationCleartextPassword handshake & 28P01 rejection", async () => {
  const server = await BloodgresServer.inMemory("js_app");
  try {
    assert.equal(server.isAlive, true);
    assert.ok(server.port > 0);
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
