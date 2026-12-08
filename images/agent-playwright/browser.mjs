// The uat role's browser (ADR 0030): Playwright MCP over stdio, inside a browser context this
// script sets up from code's config (`/job/input.json` → `browser`). The agent only gets the MCP
// tools; the safety rules are here, not in its prompt:
// - main-frame navigations only to the listed pages (code already appended the debug param),
//   and to redirects that started from one; with `any_page` (ADR 0040), to any allowed host;
// - requests only to the allowed hosts; blocked hosts aborted first;
// - `serve_at` answered from /built (canonicalised, `..` and encoded slashes refused), and
//   `rewrite` rules answered with a file from /built;
// - after each main-frame load, `debug_check` evaluated here, one line per load in
//   /uat-out/checks.jsonl; dat judges pages by these lines, never by the agent's word.
import fs from 'node:fs';
import path from 'node:path';
import { createConnection } from '@playwright/mcp';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { chromium } from 'playwright';
import { pathToFileURL } from 'node:url';

const main = process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href;

const cfg = main ? JSON.parse(fs.readFileSync(process.env.DAT_UAT_INPUT || '/job/input.json', 'utf8')).browser || {} : {};
const OUT = process.env.DAT_UAT_OUT || '/uat-out';
const BUILT = process.env.DAT_UAT_BUILT || '/built';
const pages = new Set(cfg.pages || []);
const hosts = new Set((cfg.hosts || []).map(h => h.toLowerCase()));
const blocked = (cfg.block_hosts || []).map(h => h.toLowerCase());
const rewrites = (cfg.rewrite || []).map(r => ({ re: new RegExp(r.match), body: r.body, between: r.between }));
const serveAt = cfg.serve_at || null;
if (serveAt) hosts.add(new URL(serveAt).hostname.toLowerCase());

const TYPES = { '.js': 'application/javascript', '.mjs': 'application/javascript', '.json': 'application/json',
  '.html': 'text/html', '.css': 'text/css', '.map': 'application/json', '.svg': 'image/svg+xml', '.png': 'image/png' };

/** A file inside /built, or null: `..`, encoded slashes and symlinks out are refused. */
export function inBuilt(rel, built = BUILT) {
  if (/%2f|%5c/i.test(rel)) return null;
  let decoded;
  try { decoded = decodeURIComponent(rel); } catch { return null; }
  if (decoded.split(/[\\/]/).includes('..')) return null;
  try {
    const root = fs.realpathSync(built);
    const file = fs.realpathSync(path.join(root, decoded));
    return file.startsWith(root + path.sep) && fs.statSync(file).isFile() ? file : null;
  } catch { return null; }
}

const isBlocked = h => blocked.some(b => h === b || h.endsWith('.' + b));

function serve(route, file) {
  if (!file) return route.fulfill({ status: 404, body: 'not in the build output' });
  return route.fulfill({ status: 200, body: fs.readFileSync(file),
    headers: { 'content-type': TYPES[path.extname(file)] || 'application/octet-stream', 'access-control-allow-origin': '*' } });
}

/**
 * A rewrite rule's answer. `body` names a file in /built; `{file}` is the request's last path
 * segment. With `between: [start, end]` the live response is fetched and only the text between
 * the two markers is replaced by the file (video-player's config inlines its preload there);
 * markers not found: the live response, unchanged, so the page shows the live code, not a break.
 */
async function rewrite(route, rule, url) {
  const name = rule.body.replace('{file}', new URL(url).pathname.split('/').pop());
  const file = inBuilt(name);
  if (!rule.between) return serve(route, file);
  const live = await route.fetch();
  const text = await live.text();
  const [start, end] = rule.between;
  const i = text.indexOf(start);
  const j = i < 0 ? -1 : text.indexOf(end, i + start.length);
  if (!file || j < 0) {
    record({ rewrite: rule.body, url, applied: false });
    return route.fulfill({ response: live, body: text });
  }
  record({ rewrite: rule.body, url, applied: true });
  return route.fulfill({ response: live, body: text.slice(0, i + start.length) + fs.readFileSync(file, 'utf8') + text.slice(j) });
}

function record(line) {
  fs.appendFileSync(path.join(OUT, 'checks.jsonl'), JSON.stringify(line) + '\n');
}

/** The listed page a main-frame navigation belongs to, or null. */
function listedOrigin(req) {
  for (let r = req; r; r = r.redirectedFrom()) if (pages.has(r.url())) return r.url();
  return null;
}

async function context() {
  const proxy = process.env.HTTPS_PROXY || process.env.https_proxy;
  const browser = await chromium.launch({ headless: true, ...(proxy ? { proxy: parseProxy(proxy) } : {}) });
  const ctx = await browser.newContext({ serviceWorkers: 'block', ignoreHTTPSErrors: false });
  const origin = new WeakMap(); // page → the listed page its last main-frame navigation came from
  await ctx.route('**/*', async route => {
    const req = route.request();
    let u;
    try { u = new URL(req.url()); } catch { return route.abort('blockedbyclient'); }
    if (u.protocol === 'data:' || u.protocol === 'blob:') return route.continue();
    const h = u.hostname.toLowerCase();
    if (serveAt && req.url().startsWith(serveAt)) return serve(route, inBuilt(req.url().slice(serveAt.length).split(/[?#]/)[0]));
    // `*` in hosts: any subresource host (allow_hosts: ['*']); blocked hosts and the navigation rule below still hold.
    if (isBlocked(h) || !(hosts.has(h) || hosts.has('*'))) return route.abort('blockedbyclient');
    if (req.isNavigationRequest() && req.frame().parentFrame() === null) {
      const from = listedOrigin(req) ?? (cfg.any_page ? req.url() : null);
      if (!from) return route.abort('blockedbyclient');
      origin.set(req.frame().page(), from);
    }
    const rw = rewrites.find(r => r.re.test(req.url()));
    if (rw) return rewrite(route, rw, req.url());
    return route.continue();
  });
  ctx.on('page', page => page.on('load', async () => {
    const from = origin.get(page) ?? null;
    let ok = !cfg.debug_check; // no check configured: the profile wants none
    if (cfg.debug_check) {
      // A string is evaluated as an expression over CDP, so the page's CSP can't refuse it.
      try { ok = (await page.evaluate(cfg.debug_check)) === true; } catch { ok = false; }
    }
    record({ page: from, url: page.url(), debug_ok: ok });
  }));
  return ctx;
}

function parseProxy(p) {
  const u = new URL(p);
  return { server: `${u.protocol}//${u.host}`, username: decodeURIComponent(u.username), password: decodeURIComponent(u.password) };
}

if (main) {
  fs.mkdirSync(OUT, { recursive: true });
  const server = await createConnection({}, context);
  await server.connect(new StdioServerTransport());
}
