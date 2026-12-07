import assert from "node:assert/strict";
import { buildSnippets, openedIds, filteredSummary } from "../.check/guided.mjs";
import { parseDiff } from "../.check/diff.mjs";

// Two files; a.rs has one hunk split into fn a / fn b, b.ts is auth (must-read), c.ts whitespace (skip).
const diff = [
  "diff --git a/src/a.rs b/src/a.rs", "--- a/src/a.rs", "+++ b/src/a.rs", "@@ -1,7 +1,8 @@",
  " fn a() {", "     one();", "+    two();", " }", " ", " fn b() {", "-    old();", "+    new();", " }",
  "diff --git a/src/auth/b.ts b/src/auth/b.ts", "--- a/src/auth/b.ts", "+++ b/src/auth/b.ts", "@@ -10,1 +10,1 @@ function login() {", "-x", "+y",
  "diff --git a/src/c.ts b/src/c.ts", "--- a/src/c.ts", "+++ b/src/c.ts", "@@ -3,1 +3,1 @@", "-a", "+ a",
  "diff --git a/test/x.test.ts b/test/x.test.ts", "--- a/test/x.test.ts", "+++ b/test/x.test.ts", "@@ -1,1 +1,1 @@", "-t", "+u",
].join("\n");
const tiers = [
  { id: "src/a.rs:1", file: "src/a.rs", new_start: 1, tier: "skim", reasons: [], rank: 6,
    parts: [{ symbol: "a", from: 0, to: 4, fp: "f1" }, { symbol: "b", from: 4, to: 9, fp: "f2", reviewed: true }] },
  { id: "src/auth/b.ts:10", file: "src/auth/b.ts", new_start: 10, tier: "must-read", reasons: ["auth, secrets or permissions (auth in the path)"], rank: 0,
    parts: [{ symbol: "login", from: 0, to: 2, fp: "f3" }] },
  { id: "src/c.ts:3", file: "src/c.ts", new_start: 3, tier: "skip", rule: "whitespace", reasons: ["whitespace only (checked by diff)"], parts: [{ symbol: "(top level)", from: 0, to: 2, fp: "f4" }] },
  { id: "test/x.test.ts:1", file: "test/x.test.ts", new_start: 1, tier: "skim", reasons: [], test: true, parts: [{ symbol: "(top level)", from: 0, to: 2, fp: "f5" }] },
  { id: "src/d.ts:0", file: "src/d.ts", new_start: 0, tier: "skip", rule: "renamed", reasons: ["renamed from src/e.ts (identical content)"], renamed_from: "src/e.ts" },
];
const s = buildSnippets(parseDiff(diff), tiers);
assert.deepEqual(s.mustRead.map((x) => `${x.file} › ${x.symbol}`), ["src/auth/b.ts › login"]);
assert.deepEqual(s.skim.map((x) => x.symbol), ["a"], "fn b was reviewed in an earlier pass");
assert.deepEqual(s.tests.map((x) => x.file), ["test/x.test.ts"]);
assert.deepEqual(s.filtered.map((x) => x.filtered).sort(),
  ["renamed from src/e.ts (identical content)", "reviewed in an earlier pass", "whitespace only (checked by diff)"]);
assert.equal(filteredSummary(s.filtered), "1 renamed, 1 reviewed in an earlier pass, 1 whitespace only");
assert.deepEqual(openedIds(tiers, new Set()), []);
assert.deepEqual(openedIds(tiers, new Set(["src/auth/b.ts:10#0"])), ["src/auth/b.ts:10"]);

// Order: must-read by severity, then a file's snippets together in line order, never by path.
const t2 = (file, start, rank, symbol) => ({ id: `${file}:${start}`, file, new_start: start, tier: "must-read", reasons: ["r"], rank, parts: [{ symbol, from: 0, to: 2, fp: file + start }] });
const d2 = ["a.ts", "z.ts"].flatMap((f) => [`diff --git a/${f} b/${f}`, `--- a/${f}`, `+++ b/${f}`,
  "@@ -1,1 +1,1 @@", "-a", "+b", "@@ -9,1 +9,1 @@", "-a", "+b"]).join("\n");
const o = buildSnippets(parseDiff(d2), [t2("a.ts", 1, 5, "a1"), t2("a.ts", 9, 5, "a9"), t2("z.ts", 1, 0, "z1"), t2("z.ts", 9, 5, "z9")]);
assert.deepEqual(o.mustRead.map((x) => x.symbol), ["z1", "z9", "a1", "a9"]);
console.log("guided ok");
