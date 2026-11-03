import assert from "node:assert/strict";
import { hostOptions, hasChoice } from "../.check/hosts.mjs";

const hosts = {
  default: { host: "local", reason: "profile default" },
  hosts: [
    { name: "local", drain: false, reviews: true },
    { name: "desk", drain: false, reviews: false },
    { name: "old", drain: true, reviews: false },
  ],
};
const ticket = hostOptions(hosts, "ticket", true);
assert.deepEqual(ticket.map((o) => o.value), ["", "local", "desk", "old"]);
assert.equal(ticket[0].label, "Default (local)");
assert.equal(ticket[0].title, "profile default");
assert.equal(ticket[1].label, "This machine (local)");
assert.equal(ticket[2].disabled, false);
assert.equal(ticket[3].label, "old (draining)");
assert.equal(ticket[3].disabled, true);

const review = hostOptions(hosts, "review", true);
assert.equal(review[2].label, "desk");
assert.equal(review[2].disabled, false);
assert.equal(review[3].label, "old (draining)");
assert.equal(review[3].disabled, true);
assert.equal(review[1].disabled, false);

const move = hostOptions(hosts, "ticket", false);
assert.deepEqual(move.map((o) => o.value), ["local", "desk", "old"]);

// A worker whose images are out of date takes no run: disabled, with why as its title.
const why = "images out of date on tower (dat/agent-base) — run `dat worker setup tower`";
const stale = hostOptions({ ...hosts, hosts: [...hosts.hosts, { name: "tower", drain: false, reviews: true, unavailable: why }] }, "review", false);
assert.equal(stale[3].label, "tower (unavailable)");
assert.equal(stale[3].disabled, true);
assert.equal(stale[3].title, why);
assert.equal(stale[1].title, undefined);

assert.equal(hostOptions(null, "ticket", true)[0].label, "Default (…)");
assert.equal(hasChoice(hosts), true);
assert.equal(hasChoice({ ...hosts, hosts: [hosts.hosts[0]] }), false);
assert.equal(hasChoice(null), false);
console.log("hosts ok");
