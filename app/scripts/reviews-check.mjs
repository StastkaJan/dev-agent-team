import assert from "node:assert/strict";
import { build } from "esbuild";

await build({
  entryPoints: ["src/Reviews.tsx"], bundle: true, format: "esm", platform: "node",
  outfile: ".check/reviews.mjs", packages: "external",
  plugins: [{ name: "review-mocks", setup(build) {
    build.onResolve({ filter: /^(react|@tauri-apps\/api\/core|\.\/Packages|\.\/util|\.\/ReviewView)$/ }, ({ path }) => ({ path, namespace: "mock" }));
    build.onLoad({ filter: /.*/, namespace: "mock" }, ({ path }) => ({ contents:
      path === "react" ? `export const useState = (v) => globalThis.hooks.state(v);
        export const useCallback = (fn) => fn;
        export const useEffect = (fn) => globalThis.hooks.effect(fn);`
        : path.includes("/core") ? 'export const invoke = (...args) => globalThis.request(...args);'
        : path === "./ReviewView" ? "export default () => null;"
        : path === "./Packages" ? 'export const StartButton = () => null;'
        : 'export const Link = () => null, Runs = () => null;',
    }));
  } }],
});
const { default: Reviews } = await import("../.check/reviews.mjs");
const values = [], effects = [], opened = [], calls = [];
let index, mounted = false;
globalThis.hooks = {
  state(initial) {
    const slot = index++;
    if (!(slot in values)) values[slot] = initial;
    return [values[slot], (next) => { values[slot] = typeof next === "function" ? next(values[slot]) : next; }];
  },
  effect(fn) { if (!mounted) effects.push(fn); },
};
let request = { key: "app-pr7", repo: "app", team_state: null,
  pr: { id: 7, url: "https://example.com/pr/7", title: "Fix retry", description: "Keep the draft", author: "Sam", branch: "fix", dest: "main", state: "OPEN" } };
globalThis.request = async (command, args) => {
  calls.push([command, args]);
  if (command === "cached") return null;
  if (command === "start_review") request = { ...request, team_state: "REVIEW_LOOP" };
  return { requests: [request], errors: [] };
};
function render() {
  index = 0;
  const tree = Reviews({ issues: [], onOpenIssue: (key) => opened.push(key) });
  mounted = true;
  return tree;
}
function nodes(node) {
  if (!node || typeof node !== "object") return [];
  return [node, ...[node.props?.children].flat(Infinity).flatMap(nodes)];
}
const flush = async () => { for (let i = 0; i < 10; i++) await Promise.resolve(); };
render();
effects.forEach((fn) => fn());
await flush();
const row = nodes(render()).find((n) => n.type === "tr" && n.key === request.key);
let stopped = false;
row.props.children[0].props.onClick({ stopPropagation() { stopped = true; } });
assert.ok(stopped);
assert.ok(!nodes(render()).some((n) => n.props?.className === "detail"));
row.props.onClick();
let tree = render();
assert.deepEqual(nodes(tree).find((n) => n.props?.preview).props.preview, { repo: "app", id: 7 });
for (const text of ["Keep the draft", "Sam", "main"]) assert.ok(JSON.stringify(tree).includes(text));
assert.ok(!calls.some(([command]) => command === "start_review"));
await nodes(tree).find((n) => n.props?.capability === "review").props.onStart({ package: "team" });
await flush();
tree = render();
assert.match(JSON.stringify(tree), /REVIEW_LOOP/);
nodes(tree).find((n) => n.type === "button" && n.props.children === "Open progress").props.onClick();
assert.deepEqual(opened, [request.key]);
nodes(tree).find((n) => n.props?.className === "back").props.onClick();
assert.ok(nodes(render()).some((n) => n.type === "table"));
request = { ...request, team_state: "DONE", pr: { ...request.pr, description: "" } };
nodes(render()).find((n) => n.type === "button" && n.props.children === "Reload").props.onClick();
await flush();
nodes(render()).find((n) => n.type === "tr" && n.key === request.key).props.onClick();
tree = render();
assert.match(JSON.stringify(tree), /No description/);
assert.ok(nodes(tree).some((n) => n.props?.capability === "review"));
console.log("review preview ok");
