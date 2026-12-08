import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { checkWorker, endpointsText, relayTokenDay, removalFeedback, transport } from "../.check/workers.mjs";

// The cases Rust's profile::Worker::check runs too (crates/dat/src/profile/worker.rs).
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
// Only `forgotten` confirms a removal on the worker; every other outcome is a warning naming it.
const told = [
  { worker: "desk", outcome: "forgotten", message: "told desk to forget this laptop" },
  { worker: "desk", outcome: "unreachable", message: "couldn't reach desk (offline); desk's owner can remove this laptop there" },
  { worker: "lab", outcome: "kept", message: "kept this laptop's pairing: profile e2e still uses it" },
  { worker: "pi", outcome: "unknown", message: "no answer" },
  { worker: "pi", outcome: "local_error", message: "its key can't be used" },
];
assert.deepEqual(removalFeedback("Removed desk here.", told), {
  notice: "Removed desk here. told desk to forget this laptop",
  warnings: [
    "couldn't reach desk (offline); desk's owner can remove this laptop there",
    "lab: kept this laptop's pairing: profile e2e still uses it",
    "pi: no answer",
    "pi: its key can't be used",
  ],
});
assert.deepEqual(removalFeedback("Workers saved.", []), { notice: "Workers saved.", warnings: [] });
// `--expires 2026-11-20` stores the midnight after it: the warning names the 20th (dat's relay_token_text).
const midnight = Date.UTC(2026, 10, 21) / 1000;
assert.equal(relayTokenDay(midnight, midnight * 1000 - 1), "valid through 2026-11-20");
assert.equal(relayTokenDay(midnight, midnight * 1000), "expired after 2026-11-20");
// A hostile or hand-edited expiry never throws (a throw would blank Settings, Workers).
for (const bad of [-1e13, 1e13, Number.NaN, Infinity, "nope", null, undefined]) assert.equal(typeof relayTokenDay(bad, 0), "string", String(bad));
assert.equal(relayTokenDay("nope", 0), "expiry unknown (nope)");
console.log("workers ok", cases.length);
