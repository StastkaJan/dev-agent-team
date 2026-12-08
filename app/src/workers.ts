// Mirrors profile::Worker::check (paired: entries included) and parse_ssh in crates/dat/src/profile/worker.rs. Both run the cases
// in crates/dat/tests/fixtures/workers/cases.json (app/scripts/workers-check.mjs, and the Rust
// test worker_validation_cases_shared_with_the_app); the save checks again in dat.
export interface PairedEntry {
  key: string;
  relay?: string | null;
  room?: string | null;
  direct?: string | null;
}

export interface WorkerRow {
  name: string;
  ssh: string | null;
  root: string;
  jobs: number;
  drain: boolean;
  command: string[] | null;
  paired?: PairedEntry | null;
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

function checkPaired(w: WorkerRow, p: PairedEntry): string | null {
  if (w.ssh !== null || w.command !== null) return "`paired` workers take no `ssh` or `command`: pairing replaced them";
  let keyOk = false;
  try { keyOk = /^[A-Za-z0-9+/]{42}[AEIMQUYcgkosw048]=$/.test(p.key) && atob(p.key).length === 32; } catch { keyOk = false; }
  if (!keyOk) return "`paired.key` must be a 32-byte key (base64)";
  const relay = p.relay ?? null;
  const room = p.room ?? null;
  const direct = p.direct ?? null;
  if (relay !== null && room !== null) {
    const rest = relay.startsWith("wss://") ? relay.slice(6) : relay.startsWith("ws://") ? relay.slice(5) : null;
    if (rest === null) return "`paired.relay`: the relay URL must start with ws:// or wss://";
    const host = rest.split("/")[0];
    if (host === "" || host.startsWith(":")) return "`paired.relay`: the relay URL has no host";
    if (/[?#\s\p{Cc}]/u.test(relay)) return "`paired.relay`: the relay URL can't have a query, a fragment or spaces";
    if (!/^[A-Za-z0-9_-]{22}$/.test(room)) return "`paired.room` is not a relay room";
  } else if (relay !== null || room !== null) return "`paired.relay` and `paired.room` come together";
  if (relay === null && direct === null) return "`paired` needs a relay or a direct address";
  if (direct !== null && (direct === "" || /[\s\p{Cc}]/u.test(direct))) return "`paired.direct` must be host:port";
  if (!w.root.startsWith("/") || /\p{Cc}/u.test(w.root)) return `\`root\` must be absolute: ${q(w.root)}`;
  if (!Number.isInteger(w.jobs) || w.jobs < 1) return "`jobs` must be at least 1";
  return null;
}

/** The first problem with worker `name`, as dat words it; `null` when it is valid. */
export function checkWorker(name: string, w: WorkerRow): string | null {
  if (!validId(name)) return `worker name ${q(name)}: use letters, digits, \`-\` and \`_\``;
  if (name === "local") return 'worker name "local" is reserved for this machine: rename the worker (and any run_on that names it)';
  if (w.paired) return checkPaired(w, w.paired);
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

/** How a row reaches its worker, for display: "ssh", "command" or "paired". */
export function transport(w: WorkerRow): "ssh" | "command" | "paired" {
  if (w.paired) return "paired";
  return w.command ? "command" : "ssh";
}

/** The endpoints of a paired row as one line: "relay wss://… · direct 192.168.1.20:7790". The
 * room is never shown: it is in the config file for anyone who needs it. */
export function endpointsText(p: PairedEntry): string {
  return [p.relay ? `relay ${p.relay}` : null, p.direct ? `direct ${p.direct}` : null].filter(Boolean).join(" · ");
}

/** How telling a removed paired worker to forget this laptop went (dat's `Unpair`). */
export interface Unpair { worker: string; outcome: "forgotten" | "kept" | "unknown" | "unreachable" | "local_error"; message: string }

/** A save's or an Unpair's feedback: only `forgotten` confirms the removal on the worker and
 * joins the notice; every other outcome is a warning that names its worker. */
export function removalFeedback(message: string, told: Unpair[]): { notice: string; warnings: string[] } {
  return {
    notice: [message, ...told.filter((u) => u.outcome === "forgotten").map((u) => u.message)].join(" "),
    warnings: told.filter((u) => u.outcome !== "forgotten").map((u) => u.message.includes(u.worker) ? u.message : `${u.worker}: ${u.message}`),
  };
}

/** The relay token warning's words for an expiry at `expiresAt` (unix seconds), at `nowMs`: the last UTC
 * day it works, the day `--expires` named (dat's `relay_token_text`). Never throws: an expiry that is
 * no date (dat drops those, but the value comes from the worker) is shown as it came. */
export function relayTokenDay(expiresAt: unknown, nowMs: number): string {
  const at = typeof expiresAt === "number" ? expiresAt * 1000 : Number.NaN;
  const date = new Date(at - 1000);
  if (!Number.isFinite(date.getTime())) return `expiry unknown (${String(expiresAt)})`;
  const day = date.toISOString().slice(0, 10);
  return `${at <= nowMs ? "expired after" : "valid through"} ${day}`;
}
