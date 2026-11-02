// Mirrors profile::Worker::check and parse_ssh in crates/dat/src/profile.rs. Both run the cases
// in crates/dat/tests/fixtures/workers/cases.json (app/scripts/workers-check.mjs, and the Rust
// test worker_validation_cases_shared_with_the_app); the save checks again in dat.
export interface WorkerRow {
  name: string;
  ssh: string | null;
  root: string;
  jobs: number;
  drain: boolean;
  command: string[] | null;
}

const validId = (s: string) => s.length >= 1 && s.length <= 128 && /^[A-Za-z0-9_-]+$/.test(s);
const q = (s: string) => JSON.stringify(s);

/** `user@host[:port]`, or the error dat gives. */
export function parseSsh(s: string): string | null {
  const usage = `\`ssh\` ${q(s)}: use user@host[:port]`;
  if (!s || s.startsWith("-") || /[\s\p{Cc}]/u.test(s)) return usage;
  const at = s.indexOf("@");
  if (at < 0) return usage;
  const user = s.slice(0, at);
  const rest = s.slice(at + 1);
  const colon = rest.lastIndexOf(":");
  let host = rest;
  if (colon >= 0) {
    host = rest.slice(0, colon);
    const port = rest.slice(colon + 1);
    if (!/^\+?[0-9]+$/.test(port) || Number(port) < 1 || Number(port) > 65535) return `\`ssh\` ${q(s)}: bad port`;
  }
  const plain = (t: string, extra: string) => t.length > 0 && [...t].every((c) => /[A-Za-z0-9.-]/.test(c) || c === extra);
  if (!(plain(user, "_") && plain(host, ".") && !host.startsWith("-") && !user.startsWith("-"))) return usage;
  return null;
}

/** The first problem with worker `name`, as dat words it; `null` when it is valid. */
export function checkWorker(name: string, w: WorkerRow): string | null {
  if (!validId(name)) return `worker name ${q(name)}: use letters, digits, \`-\` and \`_\``;
  if (name === "local") return 'worker name "local" is reserved for this machine: rename the worker (and any run_on that names it)';
  if (w.ssh !== null) {
    const e = parseSsh(w.ssh);
    if (e) return e;
  }
  if (w.command !== null) {
    if (!w.command[0]) return "`command` must not be empty";
  } else if (w.ssh === null) return "set `ssh: user@host[:port]`";
  const r = w.root;
  const parts = r.split("/");
  const ok = (r.startsWith("/") || r.startsWith("~/")) && /^[A-Za-z0-9/._~-]*$/.test(r) && !parts.includes("..")
    && parts.slice(1).some((c) => c !== "" && c !== ".");
  if (!ok) return `\`root\` must be a directory below \`/\` or \`~/\`, without spaces or shell characters: ${q(r)}`;
  if (!Number.isInteger(w.jobs) || w.jobs < 1) return "`jobs` must be at least 1";
  return null;
}
