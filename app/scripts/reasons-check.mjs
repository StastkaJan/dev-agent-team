import assert from "node:assert/strict";
import { codeSpans, viaText } from "../.check/reasons.mjs";
assert.deepEqual(codeSpans("desk-pc no longer accepts this laptop: pair again"), [{ text: "desk-pc no longer accepts this laptop: pair again", code: false }]);
assert.deepEqual(codeSpans("its owner runs `dat worker setup --local` there"),
  [{ text: "its owner runs ", code: false }, { text: "dat worker setup --local", code: true }, { text: " there", code: false }]);
assert.deepEqual(codeSpans("an odd ` stays text"), [{ text: "an odd ` stays text", code: false }], "an unpaired backtick is no command");
assert.equal(viaText({ via: "relay", at: 1000 }, 1180), "via relay (3 min ago)");
assert.equal(viaText({ via: "direct", at: 1000 }, 1010), "via direct (just now)");
assert.equal(viaText(null, 0), "");
console.log("reasons ok");
