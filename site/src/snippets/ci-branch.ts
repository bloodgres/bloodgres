import { readFileSync } from "node:fs";
import { afterEach, beforeAll, beforeEach, expect, test } from "vitest";
import { Bloodgres } from "@bloodgres/bloodgres";

let template: Bloodgres;
let migrated: number;
let db: Bloodgres;

beforeAll(async () => {
  template = await Bloodgres.create();
  template.exec(readFileSync("migrations/schema.sql", "utf8")); // migrate once
  migrated = template.snapshot();
});

beforeEach(() => {
  db = template.branch(migrated); // a private copy for this test
});
afterEach(() => db.close());

test("deleting users stays inside this test", () => {
  db.exec("DELETE FROM users");
  expect(db.query("SELECT count(*) AS n FROM users").rows[0].n).toBe(0);
});

test("every test starts from the migrated state", () => {
  expect(db.query("SELECT count(*) AS n FROM users").rows[0].n).toBe(2);
});
