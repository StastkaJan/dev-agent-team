// Self-check of browser.mjs through a real MCP client: `node browser.test.mjs` (needs the image's
// node_modules, or NODE_PATH at one with @playwright/mcp, @modelcontextprotocol/sdk, playwright).
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';

const here = path.dirname(fileURLToPath(import.meta.url));
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'dat-uat-'));
const built = path.join(tmp, 'built');
fs.mkdirSync(built);
fs.writeFileSync(path.join(built, 'app.js'), 'window.built = true;');
fs.writeFileSync(path.join(built, 'config.js'), 'window.rewritten = true;');
fs.writeFileSync(path.join(built, 'mod-1.js'), 'window.mod = "built";');
fs.writeFileSync(path.join(built, 'preload.js'), 'window.preload = "built";');
fs.writeFileSync(path.join(tmp, 'secret.txt'), 'outside');

const site = http.createServer((req, res) => {
  res.setHeader('content-type', req.url.endsWith('.js') ? 'application/javascript' : 'text/html');
  if (req.url.startsWith('/config.js')) return res.end('window.rewritten = false;');
  if (req.url.startsWith('/mod-1.js')) return res.end('window.mod = "live";');
  if (req.url.startsWith('/spliced.js')) return res.end('window.a = 1; /*S*/window.preload = "live";/*E*/ window.b = 2;');
  res.end(`<script>window.dbg = location.search.includes('dbg=1')</script>
    <script src="https://uat-local.invalid/app.js"></script><script src="/config.js"></script>
    <script src="https://uat-local.invalid/..%2fsecret.txt"></script><script src="/mod-1.js"></script>
    <script src="/spliced.js"></script><p>hello</p>`);
}).listen(0, '127.0.0.1');
await new Promise(r => site.once('listening', r));
const base = `http://127.0.0.1:${site.address().port}`;
const listed = `${base}/page.html?dbg=1`;

const out = path.join(tmp, 'out');
fs.writeFileSync(path.join(tmp, 'input.json'), JSON.stringify({ browser: {
  pages: [listed, `${base}/plain.html`], hosts: ['127.0.0.1'], block_hosts: ['data.example'],
  debug_check: 'window.dbg === true', serve_at: 'https://uat-local.invalid/',
  rewrite: [{ match: '/config\\.js', body: 'config.js' }, { match: '/mod-[0-9]+\\.js', body: '{file}' },
    { match: '/spliced\\.js', body: 'preload.js', between: ['/*S*/', '/*E*/'] }] } }));

const client = new Client({ name: 'selftest', version: '1' });
await client.connect(new StdioClientTransport({ command: process.execPath, args: [path.join(here, 'browser.mjs')],
  env: { ...process.env, DAT_UAT_INPUT: path.join(tmp, 'input.json'), DAT_UAT_OUT: out, DAT_UAT_BUILT: built, HTTPS_PROXY: '' } }));
const call = (name, args) => client.callTool({ name, arguments: args });
const text = r => r.content.map(c => c.text || '').join('\n');
const checks = () => fs.readFileSync(path.join(out, 'checks.jsonl'), 'utf8').trim().split('\n').map(l => JSON.parse(l));

try {
  const names = (await client.listTools()).tools.map(t => t.name);
  assert.ok(names.includes('browser_navigate') && names.includes('browser_evaluate'), names.join(','));

  await call('browser_navigate', { url: listed });
  const ev = text(await call('browser_evaluate', { function: '() => [window.built, window.rewritten, window.mod, window.preload, window.a, window.b]' }));
  assert.match(ev, /true,\s*true,\s*"built",\s*"built",\s*1,\s*2/, `served from the build, rewritten, spliced: ${ev}`);
  assert.deepEqual(checks().at(-1), { page: listed, url: listed, debug_ok: true });
  assert.ok(checks().some(c => c.rewrite === 'preload.js' && c.applied === true));

  await call('browser_navigate', { url: `${base}/plain.html` });
  assert.equal(checks().at(-1).debug_ok, false, 'no debug mode: not ok');

  const before = checks().length;
  const r = await call('browser_navigate', { url: `${base}/elsewhere.html` });
  assert.match(text(r), /ERR_BLOCKED_BY_CLIENT|blocked/i, `an unlisted page is refused: ${text(r)}`);
  assert.ok(checks().slice(before).every(c => !c.url.includes('elsewhere')));

  // ADR 0040: with `any_page`, any page on an allowed host opens; other hosts stay refused.
  fs.writeFileSync(path.join(tmp, 'any.json'), JSON.stringify({ browser: { pages: [listed], hosts: ['127.0.0.1'], any_page: true } }));
  const free = new Client({ name: 'selftest-any', version: '1' });
  await free.connect(new StdioClientTransport({ command: process.execPath, args: [path.join(here, 'browser.mjs')],
    env: { ...process.env, DAT_UAT_INPUT: path.join(tmp, 'any.json'), DAT_UAT_OUT: path.join(tmp, 'out-any'), DAT_UAT_BUILT: built, HTTPS_PROXY: '' } }));
  try {
    const open = await free.callTool({ name: 'browser_navigate', arguments: { url: `${base}/elsewhere.html` } });
    assert.doesNotMatch(text(open), /ERR_BLOCKED_BY_CLIENT/i, `any page on an allowed host opens: ${text(open)}`);
    const off = await free.callTool({ name: 'browser_navigate', arguments: { url: 'http://localhost:9/x' } });
    assert.match(text(off), /ERR_BLOCKED_BY_CLIENT|blocked/i, `another host is refused: ${text(off)}`);
  } finally { await free.close(); }

  const { inBuilt } = await import(path.join(here, 'browser.mjs') + '?selftest');
  assert.ok(inBuilt('app.js', built));
  for (const bad of ['../secret.txt', '..%2fsecret.txt', '%2e%2e/secret.txt', 'nope.js']) assert.equal(inBuilt(bad, built), null, bad);
  console.log('browser.mjs selftest: ok');
} finally {
  await client.close();
  site.close();
  fs.rmSync(tmp, { recursive: true, force: true });
}
