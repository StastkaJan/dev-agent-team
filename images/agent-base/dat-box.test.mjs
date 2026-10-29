// node --test images/agent-base/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import net from 'node:net';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';

const CLIENT = path.join(path.dirname(new URL(import.meta.url).pathname), 'dat-box');

function run(args, env = {}) {
  return new Promise((resolve) => {
    const p = spawn(process.execPath, [CLIENT, ...args], { env: { ...process.env, ...env } });
    let out = '', err = '';
    p.stdout.on('data', (d) => (out += d));
    p.stderr.on('data', (d) => (err += d));
    p.on('close', (code) => resolve({ code, out, err }));
  });
}

// A gateway stand-in: records the request, replies with `lines`, and checks the client never half-closes.
async function server(lines) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'datbox-'));
  const sock = path.join(dir, 'box.sock');
  const seen = { req: null, eofBeforeFinal: false };
  const srv = net.createServer((c) => {
    let buf = '', done = false;
    c.on('end', () => { if (!done) seen.eofBeforeFinal = true; });
    c.on('data', async (d) => {
      buf += d;
      if (seen.req || !buf.includes('\n')) return;
      seen.req = JSON.parse(buf.slice(0, buf.indexOf('\n')));
      for (const l of lines.slice(0, -1)) { c.write(JSON.stringify(l) + '\n'); await new Promise((r) => setTimeout(r, 20)); }
      // Give a half-closing client time to show it.
      await new Promise((r) => setTimeout(r, 50));
      done = true;
      c.end(JSON.stringify(lines.at(-1)) + '\n');
    });
  });
  await new Promise((r) => srv.listen(sock, r));
  return { sock, seen, close: () => srv.close() };
}

const final = (o) => ({ exit: 0, timed_out: false, secs: 0.1, reverted: [], error: null, ...o });

test('prints out chunks in order and exits with exit', async () => {
  const s = await server([{ out: 'a' }, { out: 'b\n' }, { out: 'c\n' }, final({ exit: 3 })]);
  const r = await run(['--', 'echo', 'hi'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.equal(r.out, 'ab\nc\n');
  assert.equal(r.code, 3);
  assert.equal(s.seen.eofBeforeFinal, false, 'client must not half-close');
});

test('sends service, timeout and command', async () => {
  const s = await server([final({})]);
  const r = await run(['--service', 'db', '--timeout', '5', '--', 'echo', 'hi'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.equal(r.code, 0);
  assert.deepEqual(s.seen.req, { command: 'echo hi', service: 'db', timeout: 5 });
});

test('defaults to null service and timeout', async () => {
  const s = await server([final({})]);
  await run(['--', 'true'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.deepEqual(s.seen.req, { command: 'true', service: null, timeout: null });
});

test('DAT_BOX_CAP caps the timeout', async () => {
  const s = await server([final({})]);
  const r = await run(['--timeout', '1800', '--', 'true'], { DAT_BOX_SOCK: s.sock, DAT_BOX_CAP: '600' });
  s.close();
  assert.equal(s.seen.req.timeout, 600);
  assert.match(r.err, /600/);
});

test('[dat] lines go to stderr', async () => {
  const s = await server([{ out: '[dat] box up\n' }, { out: 'x\n' }, final({})]);
  const r = await run(['--', 'true'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.equal(r.out, 'x\n');
  assert.match(r.err, /\[dat\] box up/);
});

test('reverted, timed_out and error', async () => {
  let s = await server([final({ reverted: ['tests/a.php'] })]);
  let r = await run(['--', 'true'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.match(r.err, /dat-box: reverted read-only files: tests\/a.php/);
  assert.equal(r.code, 0);

  s = await server([final({ exit: null, timed_out: true })]);
  r = await run(['--', 'true'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.equal(r.code, 124);
  assert.match(r.err, /timed out/);

  s = await server([final({ exit: null, error: 'box failed' })]);
  r = await run(['--', 'true'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.equal(r.code, 125);
  assert.match(r.err, /box failed/);
});

test('missing socket, bad args, help', async () => {
  let r = await run(['--', 'true'], { DAT_BOX_SOCK: '/nonexistent/box.sock' });
  assert.equal(r.code, 2);
  assert.match(r.err, /dat-box isn't available in this job/);
  r = await run(['--timeout', 'x', '--', 'true']);
  assert.equal(r.code, 2);
  r = await run(['--bogus', '--', 'true']);
  assert.equal(r.code, 2);
  r = await run([]);
  assert.equal(r.code, 2);
  r = await run(['--help']);
  assert.equal(r.code, 0);
  assert.match(r.out, /dat-box \[--service <svc>\] \[--timeout <secs>\] -- <shell command>/);
});
