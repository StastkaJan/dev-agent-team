import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { checkWorker, endpointsText, transport } from "../.check/workers.mjs";

// The cases Rust's profile::Worker::check runs too (crates/dat/src/profile.rs).
const cases = JSON.parse(readFileSync(new URL("../../crates/dat/tests/fixtures/workers/cases.json", import.meta.url), "utf8"));
for (const c of cases) {
  const w = { ssh: null, command: null, jobs: 3, drain: false, ...c.worker };
  const got = checkWorker(c.name, w);
  if (c.error === null) assert.equal(got, null, JSON.stringify(c));
  else assert.ok(got && got.includes(c.error), `${JSON.stringify(c)}: ${got}`);
}

const base = { name: "d", ssh: null, root: "/w", jobs: 1, drain: false, command: null };
assert.equal(transport({ ...base, ssh: "a@b" }), "ssh");
assert.equal(transport({ ...base, command: ["dat"] }), "command");
assert.equal(transport({ ...base, paired: { key: "K", direct: "h:1" } }), "paired");
assert.equal(endpointsText({ key: "K", relay: "wss://r", room: "AAAAAAAAAAAAAAAAAAAAAA", direct: "h:1" }), "relay wss://r · direct h:1");
assert.equal(endpointsText({ key: "K", direct: "h:1" }), "direct h:1");
console.log("workers ok", cases.length);
