import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { checkWorker } from "../.check/workers.mjs";

// The cases Rust's profile::Worker::check runs too (crates/dat/src/profile.rs).
const cases = JSON.parse(readFileSync(new URL("../../crates/dat/tests/fixtures/workers/cases.json", import.meta.url), "utf8"));
for (const c of cases) {
  const w = { ssh: null, command: null, jobs: 3, drain: false, ...c.worker };
  const got = checkWorker(c.name, w);
  if (c.error === null) assert.equal(got, null, JSON.stringify(c));
  else assert.ok(got && got.includes(c.error), `${JSON.stringify(c)}: ${got}`);
}
console.log("workers ok", cases.length);
