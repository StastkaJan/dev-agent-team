import assert from "node:assert/strict";
import { build } from "esbuild";

// Exercise the shared hook and card with controlled requests and a small hook dispatcher.
await build({
  stdin: { contents: 'export { useWorkspace, InboxCard } from "./src/App";', resolveDir: process.cwd() },
  bundle: true, format: "esm", platform: "node", outfile: ".check/inbox.mjs",
  packages: "external", define: { "import.meta.env.VITE_MOBILE": "false" },
  plugins: [{ name: "inbox-mocks", setup(build) {
    build.onResolve({ filter: /^react$/ }, () => ({ path: "react", namespace: "mock" }));
    build.onResolve({ filter: /^@tauri-apps\/api\// }, ({ path }) => ({ path, namespace: "mock" }));
    build.onResolve({ filter: /^\.\// }, ({ path, importer }) => importer.endsWith("/src/App.tsx")
      ? { path, namespace: "mock", sideEffects: false } : undefined);
    build.onLoad({ filter: /.*/, namespace: "mock" }, ({ path }) => ({ contents:
      path === "react" ? `
        export const useState = (...args) => globalThis.hooks.state(...args);
        export const useRef = (value) => globalThis.hooks.ref(value);
        export const useCallback = (fn) => fn;
        export const useEffect = () => {};
        export const lazy = () => null;
        export const Suspense = () => null;
        export const Fragment = () => null;
      ` : path.includes("/core") ? 'export const invoke = (...args) => globalThis.request(...args);'
        : path.includes("/event") ? 'export const listen = async () => () => {};'
        : `export default () => null;
           export const HostSelect = () => null, Link = () => null, ModelUsage = () => null, QuotaUsed = () => null;
           export const MOBILE = false, POLL_MS = 1000, ago = () => "now";
           export const codeSpans = (text) => [{ text, code: false }], viaText = () => "";`,
    }));
  } }],
});
const { useWorkspace, InboxCard } = await import("../.check/inbox.mjs");
function renderer(render) {
  const values = [];
  let index;
  return () => {
    index = 0;
    globalThis.hooks = {
      state(initial) {
        const slot = index++;
        if (!(slot in values)) values[slot] = initial;
        return [values[slot], (next) => { values[slot] = typeof next === "function" ? next(values[slot]) : next; }];
      },
      ref(initial) { return this.state({ current: initial })[0]; },
    };
    return render();
  };
}
function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}
const items = ["a", "b"].map((id) => ({ id, issue: id, kind: "needs_info", title: id, created_at: 0 }));
let serverItems = items;
let nextInbox;
globalThis.request = async (command) => command === "inbox"
  ? (nextInbox ? nextInbox.promise : serverItems)
  : items.map((item) => ({ key: item.issue, kind: "issue" }));
const workspace = renderer(() => useWorkspace({ coding: true, reviews: false }, false));
await workspace().refresh();
assert.equal(workspace().inboxCount, 2);
const stale = nextInbox = deferred();
const refresh = workspace().refresh();
nextInbox = null;
const a = deferred(), b = deferred();
const actionA = workspace().resolveInbox("a", () => a.promise);
const actionB = workspace().resolveInbox("b", () => b.promise);
assert.equal(workspace().inboxCount, 0);
assert.equal(workspace().inbox.length, 2); // Mounted cards retain drafts.
stale.resolve([]);
await refresh;
assert.equal(workspace().inbox.length, 2); // An earlier poll cannot replace pending cards.
await workspace().refresh();
assert.equal(workspace().inbox.length, 2);
serverItems = [items[1]];
a.resolve();
await actionA;
assert.deepEqual(workspace().inbox.map((item) => item.id), ["b"]);
b.reject(new Error("offline"));
await assert.rejects(actionB, /offline/);
assert.equal(workspace().inboxCount, 1);
assert.equal(workspace().pending.size, 0);
await workspace().refresh();

// The card hides immediately, then restores the draft and error.
const answer = deferred();
const card = renderer(() => InboxCard({ item: items[1], resolving: false,
  onResolve: (_, action) => action(), onOpen() {} }));
globalThis.request = () => answer.promise;
function find(node, type) {
  if (!node || typeof node !== "object") return;
  if (node.type === type) return node;
  return [node.props?.children].flat(Infinity).map((child) => find(child, type)).find(Boolean);
}
find(card(), "textarea").props.onChange({ target: { value: "my draft" } });
const send = find(card(), "button").props.onClick();
assert.equal(card().props.hidden, true);
answer.reject(new Error("offline"));
await send;
assert.equal(card().props.hidden, false);
assert.equal(find(card(), "textarea").props.value, "my draft");
assert.match(JSON.stringify(card()), /offline/);
const ciCard = renderer(() => InboxCard({ item: { ...items[0], kind: "ci_failure" }, resolving: false,
  onResolve: (_, action) => action(), onOpen() {} }));
assert.match(find(ciCard(), "textarea").props.placeholder, /failed CI step/);
let submitted;
globalThis.request = async (command, args) => { submitted = { command, args }; };
await find(ciCard(), "button").props.onClick();
assert.deepEqual(submitted, { command: "answer", args: { id: "a", text: "retry" } });
// A missing login is fixed in Settings, not answered: no text box, and Dismiss closes the card.
const loginCard = renderer(() => InboxCard({ item: { ...items[0], kind: "relogin" }, resolving: false,
  onResolve: (_, action) => action(), onOpen() {} }));
assert.equal(find(loginCard(), "textarea"), undefined);
await find(loginCard(), "button").props.onClick();
assert.deepEqual(submitted, { command: "answer", args: { id: "a", text: "seen" } });
assert.match(JSON.stringify(loginCard()), /Open Subscriptions/);
console.log("inbox ok");
