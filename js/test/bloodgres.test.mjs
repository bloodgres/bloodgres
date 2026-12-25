// Tests of the built package in Node: `node --test js/test/bloodgres.test.mjs`.
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import * as bloodgres from "../dist/mod.mjs";
import { cases } from "./cases.mjs";

for (const [name, run] of Object.entries(cases(bloodgres, readFile))) test(name, run);
