// Parse every ```mermaid block in the given markdown files with mermaid.parse in headless Chromium.
import { createRequire } from 'module';
import fs from 'fs';
const require = createRequire((process.env.MMV || '/tmp/mmv') + '/package.json');
const { chromium } = require('playwright-core');
// CHROME= wins; else the first Playwright Chromium in ~/.cache/ms-playwright, else a system Chromium.
const pwDir = `${process.env.HOME}/.cache/ms-playwright`;
const candidates = [
  ...(fs.existsSync(pwDir) ? fs.readdirSync(pwDir).filter(d => d.startsWith('chromium-')).sort().reverse()
    .flatMap(d => [`${pwDir}/${d}/chrome-linux64/chrome`, `${pwDir}/${d}/chrome-linux/chrome`]) : []),
  '/usr/bin/chromium-browser', '/usr/bin/chromium', '/usr/bin/google-chrome',
];
const exe = process.env.CHROME || candidates.find(p => fs.existsSync(p));
if (!exe) { console.error('no Chromium found: set CHROME= to a Chromium/Chrome binary'); process.exit(2); }
const blocks = [];
for (const f of process.argv.slice(2)) {
  const lines = fs.readFileSync(f, 'utf8').split('\n');
  let start = -1, buf = [];
  lines.forEach((l, i) => {
    if (start < 0 && l.trim() === '```mermaid') { start = i + 1; buf = []; }
    else if (start >= 0 && l.trim() === '```') { blocks.push({ f, line: start, src: buf.join('\n') }); start = -1; }
    else if (start >= 0) buf.push(l);
  });
}
const browser = await chromium.launch({ executablePath: exe });
const page = await browser.newPage();
await page.setContent('<html><body></body></html>');
await page.addScriptTag({ path: (process.env.MMV || '/tmp/mmv') + '/node_modules/mermaid/dist/mermaid.min.js' });
const res = await page.evaluate(async (blocks) => {
  mermaid.initialize({ startOnLoad: false });
  const out = [];
  for (const b of blocks) {
    try { await mermaid.parse(b.src); } catch (e) { out.push(`${b.f}:${b.line}: ${String(e.message || e).split('\n').slice(0, 4).join(' | ')}`); }
  }
  return out;
}, blocks);
await browser.close();
console.log(`${blocks.length} blocks, ${res.length} errors`);
res.forEach(r => console.log(r));
process.exit(res.length ? 1 : 0);
