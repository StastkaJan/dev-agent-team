import assert from "node:assert/strict";
import { once } from "node:events";
import { Worker as NodeWorker } from "node:worker_threads";
import { build } from "esbuild";

await build({
  entryPoints: ["src/ReviewView.tsx"], bundle: true, format: "esm", platform: "node",
  outfile: ".check/review-highlight.mjs", packages: "external",
  plugins: [{ name: "review-highlight-mocks", setup(build) {
    build.onResolve({ filter: /^(react|@tauri-apps\/api\/core|\.\/util)$/ }, ({ path }) => ({ path, namespace: "mock" }));
    build.onLoad({ filter: /.*/, namespace: "mock" }, ({ path }) => ({ contents:
      path === "react" ? `export const useState = (v) => globalThis.hooks.state(v);
        export const useMemo = (fn, deps) => globalThis.hooks.memo(fn, deps);
        export const useEffect = (fn, deps) => globalThis.hooks.effect(fn, deps);
        export const useLayoutEffect = useEffect;
        export const useRef = (current) => globalThis.hooks.memo(() => ({ current }), []);
        export const memo = (component) => component;
        export const Fragment = "fragment";`
        : path.includes("/core") ? `export const invoke = (...args) => { globalThis.lastRequest = JSON.parse(JSON.stringify(args)); // as Tauri sends it
          if (args[0] === "submit_pr_review") return globalThis.submitError ? Promise.reject(globalThis.submitError) : Promise.resolve(null);
          return Promise.resolve(globalThis.review); };
        export class Channel {}`
        : 'export const Link = () => null, LoginUrl = () => null, mcpLogin = () => {}, useNarrow = () => false;',
    }));
  } }],
});
const { default: ReviewView } = await import("../.check/review-highlight.mjs");
const slots = [], pending = [], workers = [];
const listeners = new Map();
globalThis.document = {
  addEventListener: (event, listener) => listeners.set(event, listener),
  removeEventListener: (event, listener) => { if (listeners.get(event) === listener) listeners.delete(event); },
};
let index = 0;
const same = (a, b) => a?.length === b.length && a.every((v, i) => Object.is(v, b[i]));
globalThis.hooks = {
  state(initial) {
    const i = index++;
    slots[i] ??= { value: initial };
    return [slots[i].value, (value) => { slots[i].value = typeof value === "function" ? value(slots[i].value) : value; }];
  },
  memo(fn, deps) {
    const i = index++;
    if (!same(slots[i]?.deps, deps)) slots[i] = { deps, value: fn() };
    return slots[i].value;
  },
  effect(fn, deps) {
    const i = index++;
    if (!same(slots[i]?.deps, deps)) {
      slots[i]?.cleanup?.();
      slots[i] = { deps };
      pending.push(() => { slots[i].cleanup = fn(); });
    }
  },
};
globalThis.Worker = class {
  constructor() { workers.push(this); }
  postMessage(files) { this.files = files; }
  terminate() { this.terminated = true; }
};
const diff = (value) => `diff --git a/main.rs b/main.rs\n@@ -1 +1 @@\n-fn old() {}\n+fn ${value}() {}`;
globalThis.review = { diff: diff("new"), base: "12345678", drafts: [], scope: "worktree", pr_review: false };
const nodes = (node) => !node || typeof node !== "object" ? []
  : [node, ...[node.props?.children].flat(Infinity).flatMap(nodes)];
function render() {
  index = 0;
  const tree = ReviewView({ issueKey: "test" });
  pending.splice(0).forEach((fn) => fn());
  return nodes(tree);
}
const flush = async () => { for (let i = 0; i < 10; i++) await Promise.resolve(); };
const fileNode = (tree) => tree.find((n) => n.props?.file?.path === "main.rs");
const file = (tree) => fileNode(tree).props;
render();
await flush();
let tree = render();
assert.equal(workers.length, 1);
assert.equal(file(tree).highlighted, undefined); // Readable before the worker finishes.
const firstFiles = file(tree).file;
const search = () => tree.find((n) => n.props?.["aria-label"] === "Search in diff");
const button = (label) => tree.find((n) => n.type === "button" && n.props["aria-label"] === label);
search().props.onChange({ target: { value: "FN" } });
tree = render();
assert.equal(file(tree).searchHit.line, 0);
assert.ok(tree.some((n) => n.props?.role === "status" && n.props.children === "1/2 lines"));
button("Next match").props.onClick();
tree = render();
assert.equal(file(tree).searchHit.line, 1);
button("Next match").props.onClick();
tree = render();
assert.equal(file(tree).searchHit.line, 0); // Wrap forward.
button("Previous match").props.onClick();
tree = render();
assert.equal(file(tree).searchHit.line, 1); // Wrap backward.
let prevented = false;
search().props.onKeyDown({ key: "Enter", shiftKey: true, preventDefault() { prevented = true; } });
tree = render();
assert.ok(prevented);
assert.equal(file(tree).searchHit.line, 0);
search().props.onChange({ target: { value: "missing[.*]" } });
tree = render();
assert.equal(file(tree).searchHit, undefined);
assert.ok(button("Next match").props.disabled);
assert.ok(tree.some((n) => n.props?.role === "status" && n.props.children === "0/0 lines"));
search().props.onKeyDown({ key: "Escape", currentTarget: { blur() {} } });
tree = render();
assert.equal(search().props.value, "");
prevented = false;
listeners.get("keydown")({ key: "f", ctrlKey: true, preventDefault() { prevented = true; } });
assert.ok(prevented);
assert.equal(file(tree).file, firstFiles);
assert.equal(workers.length, 1); // Searching must not rerun syntax highlighting.
for (let i = 0; i < 10; i++) {
  tree.find((n) => n.type === "textarea").props.onChange({ target: { value: `Comment ${i}` } });
  tree = render();
  assert.equal(file(tree).file, firstFiles);
}
assert.equal(workers.length, 1); // Editing must never reparse or rehighlight the diff.
const firstWorker = workers[0];
const reload = async (value) => {
  globalThis.review = { ...globalThis.review, diff: diff(value) };
  tree.find((n) => n.props?.children === "Reload diff").props.onClick();
  await flush();
  tree = render();
};
await reload("second");
assert.ok(firstWorker.terminated);
firstWorker.onmessage({ data: [[['stale']]] });
assert.equal(file(render()).highlighted, undefined);
const html = [[['old', '<span class="hljs-keyword">fn</span> second() {}']]];
workers[1].onmessage({ data: html });
tree = render();
assert.deepEqual(file(tree).highlighted, html[0]);
assert.ok(workers[1].terminated);
await reload("second");
assert.equal(workers.length, 2); // Reloading unchanged code keeps cached colors.
assert.deepEqual(file(tree).highlighted, html[0]);
await reload("third");
workers[2].onerror();
assert.ok(workers[2].terminated);
assert.equal(file(render()).highlighted, undefined); // Worker failure leaves readable plain code.
await tree.find((n) => n.type === "button" && n.props.children === "Approve").props.onClick();
assert.equal(globalThis.lastRequest[0], "submit_review", "team reviews keep the existing submission path");
assert.equal(globalThis.lastRequest[1].key, "test");
slots.forEach((slot) => slot.cleanup?.());

// Stable code elements keep React from resetting innerHTML on every comment keystroke.
const FileDiff = fileNode(tree).type;
const props = { ...file(tree), highlighted: html[0] };
slots.length = 0;
function renderFile(next) {
  index = 0;
  const tree = nodes(FileDiff(next));
  pending.splice(0).forEach((fn) => fn());
  return tree.filter((n) => n.type === "code");
}
const code = renderFile(props);
const edited = renderFile({ ...props, draft: { file: "main.rs", line: 1, text: "typing" } });
code.forEach((node, i) => assert.equal(edited[i], node));
const matching = { ...props, query: "third", searchHit: { file: 0, hunk: 0, line: 1 } };
index = 0;
let fileTree = nodes(FileDiff(matching));
pending.splice(0).forEach((fn) => fn());
assert.equal(fileTree.filter((n) => n.props?.className?.includes("dl-search-match")).length, 1);
assert.equal(fileTree.filter((n) => n.props?.className?.includes("dl-search-current")).length, 1);
fileTree.find((n) => n.props?.className === "file-head").props.onClick();
index = 0;
fileTree = nodes(FileDiff({ ...props, searchHit: undefined }));
pending.splice(0).forEach((fn) => fn());
assert.ok(!fileTree.some((n) => n.props?.className === "hunk"));
renderFile(matching); // The new hit expands a collapsed file.
index = 0;
fileTree = nodes(FileDiff(matching));
pending.splice(0).forEach((fn) => fn());
assert.ok(fileTree.some((n) => n.props?.className === "hunk"));
const plain = renderFile({ ...props, highlighted: undefined });
assert.notEqual(plain[0], code[0]);
assert.ok(plain.every((node) => !node.props.dangerouslySetInnerHTML));

// A personal PR review uses the same comment editor and submits directly, retaining drafts on errors.
slots.forEach((slot) => slot.cleanup?.());
slots.length = 0;
index = 0;
globalThis.review = { ...globalThis.review, pr_review: true, head: "reviewed-head" };
ReviewView({ issueKey: "repo-pr7", preview: { repo: "repo", id: 7 } });
pending.splice(0).forEach((fn) => fn());
await flush();
index = 0;
let preview = nodes(ReviewView({ issueKey: "repo-pr7", preview: { repo: "repo", id: 7 } }));
assert.deepEqual(globalThis.lastRequest, ["review_preview", { repo: "repo", id: 7 }]);
assert.ok(fileNode(preview));
assert.equal(typeof file(preview).onLine, "function");
assert.ok(preview.some((n) => n.props?.className === "verdict"));
const renderPreview = () => {
  index = 0;
  const tree = nodes(ReviewView({ issueKey: "repo-pr7", preview: { repo: "repo", id: 7 } }));
  pending.splice(0).forEach((fn) => fn());
  return tree;
};
file(preview).onLine(1);
preview = renderPreview();
assert.equal(file(preview).draft.line, 1);
file(preview).onDraft("Please check this");
preview = renderPreview();
assert.ok(preview.find((n) => n.type === "button" && n.props.children === "Approve").props.disabled,
  "save or cancel an open draft before submitting");
file(preview).onSave();
preview = renderPreview();
assert.equal(file(preview).comments.length, 1);
assert.equal(file(preview).comments[0].text, "Please check this");
const commentButton = () => preview.find((n) => n.type === "button" && n.props.children === "Comment only");
assert.ok(!commentButton().props.disabled);
globalThis.submitError = "PR changed: reload the diff";
await commentButton().props.onClick();
preview = renderPreview();
assert.ok(preview.some((n) => n.props?.role === "alert"));
assert.equal(file(preview).comments.length, 1, "submission failures must retain editable comments");
assert.equal(typeof file(preview).onLine, "function");
globalThis.submitError = null;
await commentButton().props.onClick();
preview = renderPreview();
assert.deepEqual(globalThis.lastRequest, ["submit_pr_review", {
  repo: "repo", id: 7, verdict: "comment", head: "reviewed-head",
  comments: [{file: "main.rs", line: 1, text: "Please check this"}],
}]);
assert.equal(file(preview).comments.length, 0);
assert.ok(preview.some((n) => n.props?.className === "ok" && n.props.children.includes("Posted")));
slots.forEach((slot) => slot.cleanup?.());
pending.length = 0;

// Exercise the actual worker with a large diff in a separate thread.
const bundled = await build({
  entryPoints: ["src/review-highlight.worker.ts"], bundle: true, platform: "node", format: "cjs", write: false,
  banner: { js: `const { parentPort } = require('node:worker_threads');
    const self = { postMessage: (data) => parentPort.postMessage(data) };
    parentPort.on('message', (data) => self.onmessage({ data }));` },
});
const worker = new NodeWorker(bundled.outputFiles[0].text, { eval: true });
try {
  const result = once(worker, "message");
  const lines = Array.from({ length: 5000 }, (_, i) => ({ kind: "add", text: `fn test_${i}() {}`, old: null, new: i + 1 }));
  worker.postMessage([{ path: "large.rs", hunks: [{ lines }] }]);
  const [html] = await result;
  assert.equal(html[0][0].length, lines.length);
  assert.match(html[0][0][4999], /hljs-keyword/);
} finally {
  await worker.terminate();
}
console.log("review search, highlight caching, cancellation, fallback, and large-diff worker ok");
