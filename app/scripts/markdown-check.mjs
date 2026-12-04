import assert from "node:assert/strict";
import { blocks, inline } from "../.check/md.mjs";
const b = blocks("# Title\n\nSome `x` text\nmore\n\n- a\n- b\n  cont\n1. one\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n> q\n\n```rs\nfn main() {}\n```\n\n```py\nhalf");
assert.deepEqual(b.map((x) => x.kind), ["h", "p", "ul", "ol", "table", "quote", "code", "code"]);
assert.equal(b[1].text, "Some `x` text\nmore");
assert.deepEqual(b[2].items, ["a", "b cont"]);
assert.deepEqual(b[4].rows, [["1", "2"]]);
assert.deepEqual(b[6], { kind: "code", lang: "rs", text: "fn main() {}" });
assert.deepEqual(b[7], { kind: "code", lang: "py", text: "half" });
assert.deepEqual(inline("a `c` **b** *i* [l](https://x.y) 2*3"), [
  { t: "text", text: "a " }, { t: "code", text: "c" }, { t: "text", text: " " }, { t: "b", text: "b" },
  { t: "text", text: " " }, { t: "i", text: "i" }, { t: "text", text: " " }, { t: "a", text: "l", href: "https://x.y" }, { t: "text", text: " 2*3" }]);
console.log("markdown ok", b.length);
