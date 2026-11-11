// node --test images/agent-base/dat-box.test.mjs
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
      const enc = (l) => (typeof l === 'string' ? l : JSON.stringify(l)) + '\n';
      for (const l of lines.slice(0, -1)) { c.write(enc(l)); await new Promise((r) => setTimeout(r, 20)); }
      // Give a half-closing client time to show it.
      await new Promise((r) => setTimeout(r, 50));
      done = true;
      c.end(enc(lines.at(-1)));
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
  assert.deepEqual(s.seen.req, { command: 'echo hi', repo: null, service: 'db', timeout: 5 });
});

test('defaults to the stack service and 480 s', async () => {
  const s = await server([final({})]);
  await run(['--', 'true'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.deepEqual(s.seen.req, { command: 'true', repo: null, service: null, timeout: 480 });
});

// Bash's own limit (1800 s at most) also covers the lock wait and a cold box start: leave 120 s for them.
test('timeouts stay 120 s under the agent limit', async () => {
  const sent = async (args, env = {}) => {
    const s = await server([final({})]);
    const r = await run([...args, '--', 'true'], { DAT_BOX_SOCK: s.sock, ...env });
    s.close();
    return [s.seen.req.timeout, r.err];
  };
  let [t, err] = await sent(['--timeout', '1800']);
  assert.equal(t, 1680);
  assert.match(err, /capped at 1680/);
  [t, err] = await sent(['--timeout', '1680']);
  assert.equal(t, 1680);
  assert.doesNotMatch(err, /capped/);
  [t, err] = await sent(['--timeout', '1800'], { DAT_BOX_CAP: '600' });
  assert.equal(t, 480);
  assert.match(err, /capped at 480/);
  [t] = await sent([], { DAT_BOX_CAP: '300' });
  assert.equal(t, 180);
  [t] = await sent(['--timeout', '100'], { DAT_BOX_CAP: '90' });
  assert.equal(t, 60, 'never under 60 s');
});

test('a bad reply is a dat error', async () => {
  const s = await server([{ out: 'x\n' }, 'not json']);
  const r = await run(['--', 'true'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.equal(r.code, 125);
  assert.match(r.err, /\[dat\] bad reply from gateway/);
  assert.doesNotMatch(r.err, /SyntaxError|at JSON\.parse/);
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

test('--repo goes into the request', async () => {
  const s = await server([final({ exit: 0 })]);
  const r = await run(['--repo', 'pr', '--service', 'worker', '--', 'ls'], { DAT_BOX_SOCK: s.sock });
  s.close();
  assert.equal(r.code, 0);
  assert.equal(s.seen.req.repo, 'pr');
  assert.equal(s.seen.req.service, 'worker');
  const s2 = await server([final({ exit: 0 })]);
  await run(['--', 'ls'], { DAT_BOX_SOCK: s2.sock });
  s2.close();
  assert.equal(s2.seen.req.repo, null);
});

test('missing socket, bad args, help', async () => {
  let r = await run(['--', 'true'], { DAT_BOX_SOCK: '/nonexistent/box.sock' });
  assert.equal(r.code, 2);
  assert.match(r.err, /dat-box isn't available in this job/);
  r = await run(['--timeout', 'x', '--', 'true']);
  assert.equal(r.code, 2);
  for (const args of [['--service', '--timeout', '5', '--', 'true'], ['--service', '-x', '--', 'true'], ['--service'],
    ['--repo', '--', 'true'], ['--repo', '-x', '--', 'true'], ['--repo'],
    ['--timeout', '-5', '--', 'true'], ['--timeout', '--', 'true'], ['--timeout']]) {
    r = await run(args, { DAT_BOX_SOCK: '/nonexistent/box.sock' });
    assert.equal(r.code, 2, JSON.stringify(args));
    assert.match(r.err, /usage: dat-box/, JSON.stringify(args));
  }
  r = await run(['--bogus', '--', 'true']);
  assert.equal(r.code, 2);
  r = await run([]);
  assert.equal(r.code, 2);
  r = await run(['--help']);
  assert.equal(r.code, 0);
  assert.match(r.out, /dat-box \[--repo <peer>\] \[--service <svc>\] \[--timeout <secs>\] -- '<shell command>'/);
  assert.match(r.out, /one quoted argument/);
  assert.match(r.out, /Default timeout 480 s, at most 1680 s/);
});

// Codex review: exiting right after the final line dropped stderr still queued for a slow reader.
test('large stderr reaches a slow reader in full', async () => {
  const big = '[dat] ' + 'e'.repeat(1_000_000) + '\n';
  const s = await server([{ out: big }, final({ exit: 0, reverted: ['tests/a.php'] })]);
  const r = await new Promise((resolve) => {
    const p = spawn(process.execPath, [CLIENT, '--', 'true'], { env: { ...process.env, DAT_BOX_SOCK: s.sock } });
    let err = '', code = null, left = 2;
    const done = () => --left || resolve({ code, err });
    p.stderr.on('data', (d) => (err += d)).on('end', done).pause();
    setTimeout(() => p.stderr.resume(), 300);
    p.stdout.resume();
    p.on('exit', (c) => { code = c; done(); });
  });
  s.close();
  assert.equal(r.code, 0);
  assert.equal(r.err.length, big.length + 'dat-box: reverted read-only files: tests/a.php\n'.length);
  assert.ok(r.err.startsWith(big));
});
