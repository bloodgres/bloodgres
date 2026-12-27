# Bloodgres for JavaScript & TypeScript Frameworks

Bloodgres gives JS/TS backends two complementary ways to run PostgreSQL-compatible workloads with zero Docker containers:

| Mode | Package / Runtime | Best For | Latency & Footprint |
|---|---|---|---|
| **Freestanding WASM** | `@bloodgres/bloodgres` (npm & JSR) | Edge runtimes (Cloudflare Workers, Deno, Bun, Next.js Edge), browsers + OPFS, ultra-fast unit tests with COW `snapshot()`/`branch()` | ~19 ms cold start, ~1,015 KiB gz, 0 host imports, 11–14 µs PK lookup |
| **PG v3.0 Wire Server** | `bloodgres serve` + [`pg_wire_client.mjs`](./pg_wire_client.mjs) | Prisma Client, Drizzle (`node-postgres`), NestJS (`pg`), Express, Hono on Node, durable `--dir` storage, multi-process access | ~2 ms cold start, native `pgvector` HNSW, WAL group commit |

---

## Quick Start: Zero-Dependency Node 18+ Test Harness

[`pg_wire_client.mjs`](./pg_wire_client.mjs) launches `bloodgres serve --ready-file`, parses `TCP_URL` / `UDS_URL`, and includes a pure-JS PostgreSQL v3.0 wire client (`PgWireClient`) with zero npm dependencies:

```js
import { BloodgresServer } from "./pg_wire_client.mjs";

const bg = await BloodgresServer.inMemory("app");
const client = await bg.connect();
await client.execute("CREATE TABLE users (id BIGSERIAL PRIMARY KEY, email TEXT UNIQUE)");
await client.execute("INSERT INTO users (email) VALUES ('ada@example.com')");
const { rowObjects } = await client.query("SELECT id, email FROM users");
console.log(rowObjects); // [{ id: "1", email: "ada@example.com" }]
await client.close();
await bg.close();
```

Run the live verification suite:

```bash
BLOODGRES_BIN=/path/to/bloodgres node --test connectors/js-frameworks/test_pg_wire.mjs
```

---

## 1. Prisma ORM

Prisma speaks standard PostgreSQL wire protocol over TCP (`sslmode=disable`), so it works directly against `bloodgres serve`'s `TCP_URL`.

### `prisma/schema.prisma`

```prisma
datasource db {
  provider = "postgresql"
  url      = env("DATABASE_URL")
}

generator client {
  provider = "prisma-client-js"
}

model User {
  id        BigInt   @id @default(autoincrement())
  email     String   @unique
  profile   Json     @default("{}")
  createdAt DateTime @default(now())
}
```

### Local Development CLI

```bash
mkdir -p .bloodgres && rm -f .bloodgres/ready.env
bloodgres serve --dir .bloodgres/dev --db app --ready-file .bloodgres/ready.env &
for _ in $(seq 1 100); do [ -s .bloodgres/ready.env ] && break; sleep 0.05; done
export DATABASE_URL="$(sed -n 's/^TCP_URL=//p' .bloodgres/ready.env)"
rm -f .bloodgres/ready.env
npx prisma generate
# `prisma migrate deploy` and `prisma db push` are not supported yet in v0.5.0;
# generate the SQL with `prisma migrate diff` and apply it with `psql`:
npx prisma migrate diff --from-empty --to-schema-datamodel prisma/schema.prisma --script > .bloodgres/schema.sql
psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f .bloodgres/schema.sql
```

> **v0.5.0 ORM & Introspection Note:** Bloodgres v0.5.0 operates in the `public` schema (multi-schema `CREATE SCHEMA` lands in Phase 14; non-`public` schemas return `0A000`), supports optional TLS 1.3 + `SCRAM-SHA-256` / `SCRAM-SHA-256-PLUS` (`--auth`, `--tls-cert`, `--tls-key`, `--require-tls`) alongside loopback TCP cleartext (`sslmode=disable`), and implements 80+ `pg_catalog` & `information_schema` relations with live PostgreSQL 16 `pg_dump`/`pg_restore` parity. Use **Prisma Client** with SQL applied via `psql` or `pg` (Prisma Migrate and TypeORM introspection are not yet supported in v0.5.0).

### Zero-Docker Vitest / Jest Integration Test

```ts
import { execFileSync } from "node:child_process";
import { afterAll, beforeAll, expect, test } from "vitest";
import { PrismaClient } from "@prisma/client";
import { BloodgresServer } from "./connectors/js-frameworks/pg_wire_client.mjs";

let bg: BloodgresServer;
let prisma: PrismaClient;

beforeAll(async () => {
  bg = await BloodgresServer.inMemory("prisma_test");
  execFileSync("psql", [bg.prismaUrl, "-v", "ON_ERROR_STOP=1", "-f", ".bloodgres/schema.sql"], {
    stdio: "inherit",
  });
  prisma = new PrismaClient({ datasourceUrl: bg.prismaUrl });
});

afterAll(async () => {
  await prisma.$disconnect();
  await bg.close();
});

test("creates and queries Prisma models", async () => {
  const user = await prisma.user.create({
    data: { email: "grace@example.com", profile: { role: "admin" } },
  });
  expect(user.email).toBe("grace@example.com");
});
```

---

## 2. Drizzle ORM

### Option A: `drizzle-orm/node-postgres` + `bloodgres serve` (Node.js)

```ts
import { drizzle } from "drizzle-orm/node-postgres";
import { pgTable, bigserial, text, jsonb } from "drizzle-orm/pg-core";
import { eq } from "drizzle-orm";
import { Pool } from "pg";
import { BloodgresServer } from "./connectors/js-frameworks/pg_wire_client.mjs";

export const docs = pgTable("docs", {
  id: bigserial("id", { mode: "number" }).primaryKey(),
  title: text("title").notNull(),
  meta: jsonb("meta").$type<{ tags: string[] }>().notNull(),
});

const bg = await BloodgresServer.open(".bloodgres/drizzle", "app");
const pool = new Pool({ connectionString: bg.drizzleUrl });
const db = drizzle(pool, { schema: { docs } });

await pool.query(`
  CREATE TABLE IF NOT EXISTS docs (
    id BIGSERIAL PRIMARY KEY,
    title TEXT NOT NULL,
    meta JSONB NOT NULL
  )
`);

await db.insert(docs).values({ title: "Bloodgres Guide", meta: { tags: ["pg", "fast"] } });
const rows = await db.select().from(docs).where(eq(docs.title, "Bloodgres Guide"));
console.log(rows);

await pool.end();
await bg.close();
```

### Option B: In-Process WASM (`@bloodgres/bloodgres`) for Edge / Browser / Zero-Subprocess Tests

```ts
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
db.exec(`
  CREATE EXTENSION IF NOT EXISTS vector;
  CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL, embedding vector(4));
  CREATE INDEX docs_emb ON docs USING hnsw (embedding vector_cosine_ops);
`);
db.query("INSERT INTO docs (title, embedding) VALUES ($1, $2::vector)", [
  "Drizzle + WASM",
  "[1, 0, 0, 0]",
]);

// Sub-millisecond copy-on-write branching for parallel tests:
const seeded = db.snapshot();
const testBranch = db.branch(seeded);
const hits = testBranch.query(
  "SELECT title FROM docs ORDER BY embedding <=> $1::vector LIMIT 3",
  ["[0.95, 0.05, 0, 0]"],
);
console.log(hits.rows);
testBranch.close();
db.close();
```

---

## 3. NestJS (`pg` / Drizzle)

Replace heavy PostgreSQL Testcontainers in NestJS e2e specs with an instant in-memory `BloodgresServer` and a `pg` `Pool` (or Drizzle):

```ts
import { Test } from "@nestjs/testing";
import { Pool } from "pg";
import { BloodgresServer } from "./connectors/js-frameworks/pg_wire_client.mjs";
import { UsersService } from "./users.service"; // constructor(private readonly pool: Pool)

describe("UsersService (e2e)", () => {
  let bg: BloodgresServer;
  let pool: Pool;

  beforeAll(async () => {
    bg = await BloodgresServer.inMemory("nestjs_test");
    pool = new Pool({ connectionString: bg.tcpUrl });
    await pool.query("CREATE TABLE users (id BIGSERIAL PRIMARY KEY, email TEXT NOT NULL UNIQUE)");
  });

  afterAll(async () => {
    await pool.end();
    await bg.close();
  });

  it("persists users without Docker", async () => {
    const moduleRef = await Test.createTestingModule({
      providers: [UsersService, { provide: Pool, useValue: pool }],
    }).compile();

    const service = moduleRef.get(UsersService);
    const created = await service.create("ada@bloodgres.dev");
    expect(created.id).toBeDefined();

    await moduleRef.close();
  });
});
```

---

## 4. Next.js, Hono & Express

### Next.js App Router (Server Component / Route Handler with `bloodgres serve` or WASM)

```ts
// lib/db.ts — singleton in-memory/OPFS WASM instance for local-first or edge routes
import { Bloodgres } from "@bloodgres/bloodgres";

const globalForBg = globalThis as unknown as { __bloodgres?: Promise<Bloodgres> };

export function getDb(): Promise<Bloodgres> {
  if (!globalForBg.__bloodgres) {
    globalForBg.__bloodgres = Bloodgres.create().then((db) => {
      db.exec("CREATE TABLE IF NOT EXISTS notes (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL)");
      return db;
    });
  }
  return globalForBg.__bloodgres;
}
```

### Hono (Node / Deno / Cloudflare Workers / Browser Service Worker)

```ts
import { Hono } from "hono";
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
db.exec("CREATE TABLE todos (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL, done BOOLEAN DEFAULT false)");

const app = new Hono();

app.get("/todos", (c) => {
  const { rows } = db.query("SELECT id, title, done FROM todos ORDER BY id");
  return c.json(rows);
});

app.post("/todos", async (c) => {
  const { title } = await c.req.json<{ title: string }>();
  const { rows } = db.query("INSERT INTO todos (title) VALUES ($1) RETURNING id, title, done", [title]);
  return c.json(rows[0], 201);
});

export default app;
```

### Express + `node-postgres` (`pg`) + `bloodgres serve`

```ts
import express from "express";
import { Pool } from "pg";
import { BloodgresServer } from "./connectors/js-frameworks/pg_wire_client.mjs";

const bg = await BloodgresServer.open(".bloodgres/express", "app");
const pool = new Pool({ connectionString: bg.tcpUrl });
await pool.query("CREATE TABLE IF NOT EXISTS items (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL)");

const app = express();
app.use(express.json());

app.get("/items", async (_req, res) => {
  const { rows } = await pool.query("SELECT id, name FROM items ORDER BY id");
  res.json(rows);
});

app.post("/items", async (req, res) => {
  const { rows } = await pool.query("INSERT INTO items (name) VALUES ($1) RETURNING *", [req.body.name]);
  res.status(201).json(rows[0]);
});

const server = app.listen(3000);
process.on("SIGTERM", async () => {
  server.close();
  await pool.end();
  await bg.close(); // checkpoints .bloodgres/express cleanly
});
```
