// Tests of the built package in Node: `node --test js/test/bloodgres.test.mjs`.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import * as bloodgres from "../dist/mod.mjs";
import * as opfsSubpath from "../dist/opfs.mjs";
import * as wire from "../dist/wire.mjs";
import { cases, wireCases } from "./cases.mjs";
import { opfsCases } from "./opfs.cases.mjs";

for (const [name, run] of Object.entries(cases(bloodgres, readFile))) test(name, run);
for (const [name, run] of Object.entries(wireCases(wire))) test(name, run);
for (const [name, run] of Object.entries(opfsCases(bloodgres, readFile))) test(name, run);

test("subpath export dist/opfs.mjs re-exports OPFS symbols", () => {
  assert.equal(opfsSubpath.openOpfs, bloodgres.openOpfs);
  assert.equal(opfsSubpath.OpfsBloodgres, bloodgres.OpfsBloodgres);
  assert.equal(opfsSubpath.OpfsPersistence, bloodgres.OpfsPersistence);
});
