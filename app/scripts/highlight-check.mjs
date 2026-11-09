import assert from "node:assert/strict";
import { codeLanguage, highlightCode, highlightDiff } from "../.check/highlight.mjs";

for (const [hint, expected] of Object.entries({
  "src/main.rs": "rs", "App.tsx": "tsx", "dat-config:profile.yaml": "yaml",
  "dat-skill:example": "markdown", "Dockerfile": "dockerfile", "Cargo.toml": "ini",
})) assert.equal(codeLanguage(hint), expected);
for (const [hint, source] of [
  ["rs", "fn main() {}"], ["tsx", "const n: number = 2;"], ["json", '{"ok": true}'],
  ["dat-config:profile.yaml", "enabled: true"], ["Dockerfile", "FROM alpine"],
  ["", "const answer = 42;"],
]) assert.match(highlightCode(source, hint), /class="hljs-/);
const hostile = '<img src=x onerror="alert(1)"> & <script>alert(1)</script>';
for (const hint of ["unknown-language", "", "html", "text", "constructor", "__proto__"]) {
  const html = highlightCode(hostile, hint);
  assert.doesNotMatch(html, /<(?:img|script)\b/);
  assert.match(html, /&lt;/);
}
assert.equal(highlightCode("<x>&", "unknown"), "&lt;x&gt;&amp;");
assert.doesNotThrow(() => highlightCode('const x = "unfinished', "js"));

const source = [
  ["ctx", "/* comment"], ["del", "old comment */"], ["add", "new comment */"],
  ["ctx", "const x = 1;"], ["add", ""],
];
const lines = source.map(([kind, text]) => ({ kind, text, old: null, new: null }));
const html = highlightDiff(lines, "test.js");
assert.equal(html.length, lines.length);
html.forEach((row, i) => {
  assert.equal(row.replace(/<[^>]*>/g, ""), lines[i].text);
  assert.equal((row.match(/<span\b/g) ?? []).length, (row.match(/<\/span>/g) ?? []).length);
});
assert.match(html[1], /hljs-comment/);
assert.match(html[2], /hljs-comment/);
assert.match(html[3], /hljs-keyword/);
assert.equal(html[4], "");
// PR #461: a diff hunk ends before its enclosing JSX tags close.
const jsx = [
  ["ctx", "return ("],
  ["ctx", "  <React.Fragment>"],
  ["ctx", "    <Stack gap={this.props.gap}>"],
  ["del", "      <Dropdown"],
  ["del", "        onChange={(value) => { if (!value) return 'old' }}"],
  ["del", "      />"],
  ["add", "      <Stack horizontal>"],
  ["add", "        <Dropdown"],
  ["add", "          onChange={(value?: string) => {"],
  ["add", "            if (!value) return 'new'"],
  ["add", "            this.props.onChange({ filler: true })"],
  ["add", "          }}"],
  ["add", "        />"],
  ["add", "        <Toggle checked={!!campaign.filler} />"],
];
for (const path of ["SourceForm.tsx", "SourceForm.jsx"]) {
  const lines = jsx.map(([kind, text]) => ({ kind, text, old: null, new: null }));
  const highlighted = highlightDiff(lines, path);
  assert.match(highlighted[4], /hljs-keyword/); // Removed handler.
  assert.match(highlighted[9], /hljs-keyword/); // Added handler after nested tags.
  assert.match(highlighted[10], /hljs-literal/);
  assert.match(highlighted[13], /hljs-title/); // Last line still receives colors.
  highlighted.forEach((row) => assert.equal(
    (row.match(/<span\b/g) ?? []).length, (row.match(/<\/span>/g) ?? []).length));
  for (const hint of [path, path.split(".").pop()]) {
    const html = highlightCode('<Stack>\n{value && <Toggle />}\n<script>alert("x")</script>', hint);
    assert.doesNotMatch(html, /<(?:Stack|Toggle|script)\b/);
  }
}
console.log("highlight ok");
