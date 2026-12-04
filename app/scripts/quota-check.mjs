import assert from "node:assert/strict";
import { quotaByModel, OUTSIDE } from "../.check/q.mjs";
const D = 86400, s = (ts, v, r) => ({ ts, credential: "sub-a", seven_day: v, seven_day_reset: r, five_hour: null, five_hour_reset: null });
const usage = [{ t: D, model: "opus", tokens: 0, cost_usd: 3 }, { t: D, model: "sonnet", tokens: 0, cost_usd: 1 }];
// day 1: 50% -> 55% with team cost 3:1; day 2: rise 55 -> 57 with no team jobs; day 3: new window at 4%
const q = [s(D - 100, 0.50, 9 * D), s(D + 100, 0.55, 9 * D), s(2 * D + 50, 0.57, 9 * D), s(3 * D + 50, 0.04, 16 * D)];
const r = quotaByModel(usage, q, "seven_day", "seven_day_reset", D, 0);
const get = (t, m) => r.find((p) => p.t === t && p.model === m)?.quota;
assert.ok(Math.abs(get(D, "opus") - 3.75) < 1e-9 && Math.abs(get(D, "sonnet") - 1.25) < 1e-9);
assert.ok(Math.abs(get(2 * D, OUTSIDE) - 2) < 1e-9);
assert.ok(Math.abs(get(3 * D, OUTSIDE) - 4) < 1e-9);
console.log("quotaByModel ok", r.length);
