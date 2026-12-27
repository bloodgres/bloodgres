// Tests of the TypeScript sources in Deno: `deno test --allow-read js/test/bloodgres.deno.test.ts`.
import * as bloodgres from "../src/mod.ts";
import {
  Bloodgres,
  type BloodgresSession,
  openOpfs,
  type OpfsBloodgres,
  type OpfsDirectoryLike,
  type PgNotification,
  type QueryResult,
} from "../src/mod.ts";
import * as wire from "../src/wire.ts";
import { cases, wireCases } from "./cases.mjs";
import { createAsyncOpfsDirectory, opfsCases } from "./opfs.cases.mjs";

const all: Record<string, () => void | Promise<void>> = {
  ...cases(bloodgres, Deno.readFile),
  ...wireCases(wire),
  ...opfsCases(bloodgres, Deno.readFile),
};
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

Deno.test("OPFS API is strongly typed", async () => {
  const mock = createAsyncOpfsDirectory();
  const directory: OpfsDirectoryLike = mock.directory;
  const opfs: OpfsBloodgres = await openOpfs("typed.bloodgres", { directory });
  opfs.exec("CREATE TABLE kv (k TEXT PRIMARY KEY, v INT4)");
  opfs.query("INSERT INTO kv VALUES ($1, $2)", ["answer", 42]);
  const res: QueryResult<{ v: number }> = opfs.query<{ v: number }>("SELECT v FROM kv WHERE k = $1", ["answer"]);
  if (res.rows[0].v !== 42) throw new Error(String(res.rows[0].v));
  const bytes: number = await opfs.save();
  if (bytes <= 0) throw new Error(`expected positive byte count, got ${bytes}`);
  const unsub: () => void = opfs.onNotification((_n: PgNotification) => {});
  const polled: PgNotification[] = opfs.pollNotifications();
  if (polled.length !== 0) throw new Error(`expected 0 notifications, got ${polled.length}`);
  unsub();
  await opfs.close({ save: true });
});

Deno.test("notifications and wire exports are strongly typed", async () => {
  const db = await Bloodgres.create();
  const seen: PgNotification[] = [];
  const unsub: () => void = db.onNotification((n: PgNotification) => {
    const _pid: number = n.pid;
    const _ch: string = n.channel;
    const _pl: string = n.payload;
    seen.push({ pid: _pid, channel: _ch, payload: _pl });
  });
  const empty: PgNotification[] = db.pollNotifications();
  if (empty.length !== 0 || seen.length !== 0) throw new Error("unexpected notification");
  unsub();
  const oid: number = wire.Oid.INT4RANGE;
  if (oid !== 3904) throw new Error(`unexpected oid ${oid}`);
  db.close();
});
