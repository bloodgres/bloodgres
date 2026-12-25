// Tests of the TypeScript sources in Deno: `deno test --allow-read js/test/bloodgres.deno.test.ts`.
import * as bloodgres from "../src/mod.ts";
import { Bloodgres, type BloodgresSession, type QueryResult } from "../src/mod.ts";
import { cases } from "./cases.mjs";

const all: Record<string, () => Promise<void>> = cases(bloodgres, Deno.readFile);
for (const [name, run] of Object.entries(all)) Deno.test(name, run);

Deno.test("results have the type they are given", async () => {
  const db = await Bloodgres.create();
  db.exec("CREATE TABLE users (id BIGSERIAL PRIMARY KEY, name TEXT)");
  const added: QueryResult<{ id: number }> = db.query<{ id: number }>("INSERT INTO users (name) VALUES ($1) RETURNING id", ["Ada"]);
  const id: number = added.rows[0].id;
  const name: string = await db.transaction((tx: BloodgresSession) => tx.query<{ name: string }>("SELECT name FROM users WHERE id = $1", [id]).rows[0].name);
  if (name !== "Ada") throw new Error(name);
  db.close();
});
