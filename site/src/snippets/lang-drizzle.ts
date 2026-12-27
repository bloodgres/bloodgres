import { drizzle } from "drizzle-orm/node-postgres";
import { bigserial, jsonb, pgTable, text } from "drizzle-orm/pg-core";
import { eq } from "drizzle-orm";
import { Pool } from "pg";
import { BloodgresServer } from "./connectors/js-frameworks/pg_wire_client.mjs";

export const docs = pgTable("docs", {
  id: bigserial("id", { mode: "number" }).primaryKey(),
  title: text("title").notNull(),
  meta: jsonb("meta").$type<{ tags: string[] }>().notNull(),
});

// Starts `bloodgres serve` on a durable directory and waits until it is ready.
const bg = await BloodgresServer.open(".bloodgres/drizzle", "app");
const pool = new Pool({ connectionString: bg.drizzleUrl });
const db = drizzle(pool, { schema: { docs } });

await db.insert(docs).values({ title: "Bloodgres guide", meta: { tags: ["pg", "fast"] } });
const rows = await db.select().from(docs).where(eq(docs.title, "Bloodgres guide"));

await pool.end();
await bg.close();
