import { Fragment, useCallback, useEffect, useRef, useState } from "react";
import { Code } from "./Code";
import { Channel, invoke } from "@tauri-apps/api/core";
import { checkWorker, type WorkerRow } from "./workers";

// The shapes of `dat settings --action workers`, `dat worker status|check --json` and the
// `dat worker setup --json` lines. Worker-supplied text (details, errors, log lines) is
// untrusted: it is only ever rendered as React text.
interface WorkersData { profile: string; file: string; exists: boolean; revision: string; workers: WorkerRow[] }
interface Check { name: string; ok: boolean; warn?: boolean; detail: string }
interface Capacity {
  error?: string;
  version: string; protocol: number; arch: string; docker: string | null; sysbox: boolean;
  boxes: { budget: number; used: number; max: number; running: number; mine: { key: string; repo: string; memory: number; running: boolean }[] };
  jobs: { running: number; mine: number; max: number | null }; ops: number;
  images: Record<string, string>; repos: Record<string, { ok: boolean; why?: string }>; checks: Check[];
}
interface WorkerStatus { name: string; drain: boolean; jobs: number; reachable: boolean; rtt_ms?: number; error?: string; capacity?: Capacity }
interface CheckReport { name: string; ok: boolean; checks: Check[] }
type SetupLine = { step: string; state: "run" | "ok" | "warn" | "fail" | "info"; detail: string } | { log: string };
interface SetupDone { done: true; ok: boolean; error?: string }

const gib = (b: number) => `${(b / 2 ** 30).toFixed(1)} GiB`;
const blank = (): WorkerRow => ({ name: "", ssh: null, root: "~/dat-worker", jobs: 3, drain: false, command: null });
const MARK: Record<string, string> = { run: "…", ok: "✓", warn: "!", fail: "✗", info: "·" };

function StatusCell({ s }: { s?: WorkerStatus }) {
  if (!s) return <span className="muted">Checking…</span>;
  const c = s.capacity;
  if (!c || c.error) return <div className="settings-worker-status">
    <div><span className="dot down" />{s.reachable ? "Reachable, no status" : "Unreachable"}</div>
    <div className="muted small">{s.error ?? c?.error}</div>
  </div>;
  const failing = c.checks.filter((x) => !x.ok);
  return <div className="settings-worker-status">
    <div><span className="dot up" />Reachable · {s.rtt_ms} ms · dat {c.version}</div>
    <div className="muted">{c.docker ? `Docker ${c.docker}` : "No Docker"} · {c.sysbox ? "Sysbox" : "no Sysbox"} · boxes {c.boxes.running}/{c.boxes.max} ({gib(c.boxes.used)} of {gib(c.boxes.budget)}) · jobs {c.jobs.mine}/{s.jobs}{c.jobs.running > c.jobs.mine ? ` (${c.jobs.running} on the worker)` : ""}</div>
    {Object.keys(c.repos).length > 0 && <div>{Object.entries(c.repos).map(([n, r]) =>
      <span key={n} className={r.ok ? "settings-configured" : "settings-warning"} title={r.why}>{r.ok ? "✓" : "✗"} {n} </span>)}</div>}
    {failing.length > 0 && <div className="settings-warning">Needs setup: {failing.map((x) => x.name).join(", ")}</div>}
  </div>;
}

/** Stays mounted while Settings shows other tabs (`active` false), so edits and a running
 * setup survive a tab switch; status polls only while it is shown. */
export default function Workers({ active }: { active: boolean }) {
  const [data, setData] = useState<WorkersData | null>(null);
  const [rows, setRows] = useState<WorkerRow[]>([]);
  const [dirty, setDirty] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState<Record<string, WorkerStatus>>({});
  const [checks, setChecks] = useState<Record<string, CheckReport | string | null>>({});
  const [setup, setSetup] = useState<{ name: string; lines: SetupLine[]; done: boolean; ok?: boolean } | null>(null);
  const help = useRef<HTMLDialogElement>(null);
  const polling = useRef(false);
  const pending = useRef(false);
  const dirtyRef = useRef(false);
  dirtyRef.current = dirty;

  const load = useCallback(async () => {
    try {
      const d = await invoke<WorkersData>("settings_action", { action: "workers", input: {} });
      setData(d); setRows(d.workers); setDirty(false); setError(null);
    } catch (e) { setError(String(e)); }
  }, []);
  // A refresh asked for while a poll is in flight runs once that poll ends, so a just-saved
  // worker doesn't wait for the next tick.
  const refresh = useCallback(async () => {
    if (polling.current) { pending.current = true; return; }
    polling.current = true;
    try {
      do {
        pending.current = false;
        try {
          const all = await invoke<WorkerStatus[]>("worker_status");
          setStatus(Object.fromEntries(all.map((s) => [s.name, s])));
        } catch (e) { setError(String(e)); }
      } while (pending.current);
    } finally { polling.current = false; }
  }, []);
  useEffect(() => { load(); }, [load]);
  // Live status while this tab is shown (once on showing, then every 30 s); `dat worker status`
  // bounds each worker to 15 s.
  useEffect(() => {
    if (!active) return;
    refresh();
    const t = window.setInterval(refresh, 30_000);
    return () => window.clearInterval(t);
  }, [active, refresh]);
  // Other tabs' saves rewrite the same file: take them in unless this form has edits.
  useEffect(() => {
    const reload = () => { if (!dirtyRef.current) load(); };
    window.addEventListener("settings-changed", reload);
    return () => window.removeEventListener("settings-changed", reload);
  }, [load]);

  const problems = rows.map((r, i) => checkWorker(r.name, r)
    ?? (rows.findIndex((o) => o.name === r.name) !== i ? `two workers are named ${r.name}` : null));
  const edit = (i: number, fields: Partial<WorkerRow>) => { setRows(rows.map((r, n) => n === i ? { ...r, ...fields } : r)); setDirty(true); };
  const saved = (name: string) => !!data?.workers.some((w) => w.name === name);
  const save = async (next: WorkerRow[], message: string) => {
    if (!data) return;
    setBusy(true); setError(null); setNotice("");
    try {
      const d = await invoke<WorkersData>("settings_action", { action: "workers-save", input: { profile: data.profile, revision: data.revision, workers: next } });
      setData(d); setRows(d.workers); setDirty(false); setNotice(message);
      window.dispatchEvent(new Event("settings-changed"));
      refresh();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };
  const test = async (name: string) => {
    setChecks((c) => ({ ...c, [name]: null }));
    try { const r = await invoke<CheckReport>("worker_check", { name }); setChecks((c) => ({ ...c, [name]: r })); }
    catch (e) { setChecks((c) => ({ ...c, [name]: String(e) })); }
  };
  const runSetup = async (name: string) => {
    const onEvent = new Channel<SetupLine>();
    onEvent.onmessage = (line) => setSetup((s) => s && s.name === name ? { ...s, lines: [...s.lines, line] } : s);
    setSetup({ name, lines: [], done: false });
    const fail = (detail: string): SetupLine => ({ step: "setup", state: "fail", detail });
    try {
      const r = await invoke<SetupDone>("worker_setup", { name, onEvent });
      // Setup that couldn't start ends with `{"done": true, "ok": false, "error": …}`.
      setSetup((s) => s && { ...s, done: true, ok: r.ok, lines: r.error ? [...s.lines, fail(r.error)] : s.lines });
    } catch (e) {
      setSetup((s) => s && { ...s, done: true, ok: false, lines: [...s.lines, fail(String(e))] });
    }
    refresh();
  };
  const openFile = async () => {
    try { await invoke("open_config"); if (!dirtyRef.current) load(); }
    catch (e) { setError(String(e)); }
  };

  if (!data) return <section className="card"><h3>Workers</h3>
    {error ? <div role="alert" className="error">{error}</div> : <p className="muted">Loading workers…</p>}
    <button onClick={openFile}>Open config file</button>
  </section>;
  const setupRunning = setup !== null && !setup.done;
  return <section className="card settings-workers">
    <div className="toolbar"><h3>Workers</h3>
      <div className="settings-row">
        <button onClick={() => { help.current?.showModal(); help.current?.scrollTo(0, 0); }}>How to add a PC</button>
        <button onClick={openFile}>Open config file</button>
        <button onClick={refresh}>Refresh status</button>
        <button className="primary" disabled={busy || !dirty || problems.some(Boolean)}
          onClick={() => save(rows, "Workers saved. `dat serve` picks them up after its current steps.")}>{dirty ? "Save workers" : "Saved"}</button>
      </div>
    </div>
    <p>Other Linux PCs on your network that run issue-track jobs and boxes for this laptop. They are saved for you only, in <code>config/local/{data.profile}/profile.yaml</code>; the rest of that file stays as it is.</p>
    {error && <div role="alert" className="error">{error} {error.includes("reload") && <button onClick={load}>Reload</button>}</div>}
    {notice && <p role="status" className="settings-notice">{notice}</p>}
    <table>
      <thead><tr><th>Name</th><th>SSH target</th><th>Root</th><th>Jobs</th><th>Status</th><th></th></tr></thead>
      <tbody>{rows.map((r, i) => {
        const report = checks[r.name];
        return <Fragment key={i}>
          <tr>
            <td><input className="name" disabled={busy} aria-label="Worker name" value={r.name} onChange={(e) => edit(i, { name: e.target.value })} /></td>
            <td>{r.command
              ? <span className="muted" title={r.command.join(" ")}>custom <code>command:</code></span>
              : <input className="ssh" disabled={busy} aria-label="SSH target" placeholder="user@host[:port]" value={r.ssh ?? ""} onChange={(e) => edit(i, { ssh: e.target.value || null })} />}</td>
            <td><input className="root" disabled={busy} aria-label="Worker root" value={r.root} onChange={(e) => edit(i, { root: e.target.value })} /></td>
            <td><input className="jobs" disabled={busy} aria-label="Jobs at once" type="number" min={1} value={r.jobs} onChange={(e) => edit(i, { jobs: Number(e.target.value) })} /></td>
            <td>{r.drain && <div className="settings-warning">Draining</div>}
              {saved(r.name) && !dirty ? <StatusCell s={status[r.name]} /> : <span className="muted">Save to see its status</span>}</td>
            <td><div className="settings-worker-actions">
              <button disabled={dirty || !saved(r.name)} onClick={() => test(r.name)}>Test connection</button>
              <button disabled={dirty || !saved(r.name) || setupRunning} onClick={() => runSetup(r.name)}>Set up</button>
              <button disabled={dirty || busy || !saved(r.name)} onClick={() => save(rows.map((w, n) => n === i ? { ...w, drain: !w.drain } : w),
                r.drain ? `${r.name} takes new runs again.` : `${r.name} is draining: no new runs; its runs finish.`)}>{r.drain ? "Undrain" : "Drain"}</button>
              <button disabled={busy} onClick={() => { setRows(rows.filter((_, n) => n !== i)); setDirty(true); }}>Remove</button>
            </div></td>
          </tr>
          {problems[i] && <tr><td colSpan={6} className="settings-field-error">{problems[i]}</td></tr>}
          {report !== undefined && <tr><td colSpan={6}>{report === null ? <span className="muted">Testing {r.name}…</span>
            : typeof report === "string" ? <span className="error">{report}</span>
            : <table><tbody>{report.checks.map((x, n) => <tr key={n}>
                <td className="nowrap">{x.name}</td>
                <td className="nowrap"><span className={!x.ok ? "error" : x.warn ? "settings-warning" : "settings-configured"}>{!x.ok ? "Needs setup" : x.warn ? "Warning" : "OK"}</span></td>
                <td className={x.ok && !x.warn ? "muted" : ""}>{x.detail}</td>
              </tr>)}</tbody></table>}</td></tr>}
        </Fragment>;
      })}</tbody>
    </table>
    <div className="settings-row">
      <button disabled={busy} onClick={() => { setRows([...rows, blank()]); setDirty(true); }}>Add worker</button>
      {dirty && <span className="muted">Save before testing or setting up a worker.</span>}
    </div>
    {setup && <div className="settings-worker-setup">
      <h4>Set up {setup.name} {setup.done ? (setup.ok ? <span className="settings-configured">done</span> : <span className="error">needs attention</span>) : <span className="muted">running…</span>}</h4>
      <pre className="settings-worker-log">{setup.lines.map((l) => "log" in l ? `    ${l.log}` : `${MARK[l.state] ?? "·"} ${l.step}: ${l.detail}`).join("\n")}</pre>
    </div>}
    <p className="muted">Set up checks a worker over SSH, copies this laptop’s dat when the versions differ, builds dat’s images there and starts its daemon. It never runs sudo: it prints the commands that need it. A drained worker takes no new runs; the runs already there finish.</p>
    <dialog ref={help} className="start-dialog help-dialog" onClick={(e) => e.stopPropagation()}>
      <h3>How to add a PC</h3>
      <h4>Before you start (on the PC, once)</h4>
      <ol>
        <li>Log in over ssh with a key, no password: <code>ssh-copy-id you@&lt;pc-ip&gt;</code>, then run <code>ssh you@&lt;pc-ip&gt;</code> once by hand to accept the host key. Set up uses <code>BatchMode=yes</code>, so it can’t answer prompts.</li>
        <li>Linux, with the same CPU architecture as this laptop (e.g. both x86_64).</li>
        <li>Docker 28 or newer usable by your user (<code>sudo usermod -aG docker $USER</code>, then log in again), Sysbox and git.</li>
        <li>A worker folder whose <code>data/worktrees</code> is on a <code>nosuid,nodev</code> mount. Set up prints the exact <code>mount</code> and fstab lines; <code>/tmp</code> usually already qualifies.</li>
      </ol>
      <h4>Add it here</h4>
      <p><strong>Add worker</strong>, then fill in Name, SSH target (<code>you@&lt;pc-ip&gt;</code> or <code>you@&lt;pc-ip&gt;:port</code>), Root (e.g. <code>~/dat-worker</code>) and Jobs, and press <strong>Save workers</strong>.</p>
      <h4>Then press Set up</h4>
      <p>It copies this laptop’s dat to <code>~/.local/bin/dat</code> (same architecture only), starts the worker’s daemon, checks Docker, Sysbox, git and the mount and prints a fix for anything missing, and builds dat’s images there. It never runs sudo: it prints the commands that need it. Running it again is safe.</p>
      <h4>If dat isn’t found after the copy</h4>
      <p>The PC’s <code>~/.local/bin</code> isn’t on PATH for ssh commands (common on Debian and Ubuntu). Add <code>export PATH="$HOME/.local/bin:$PATH"</code> to the PC’s <code>~/.bashrc</code>, or use <strong>Open config file</strong> and give the worker a <code>command:</code> with dat’s full path:</p>
      <pre><Code lang="yaml" text="command: [ssh, you@<pc-ip>, /home/you/.local/bin/dat, --root, /home/you/dat-worker, worker, rpc]" /></pre>
      <h4>Drain</h4>
      <p>A drained worker takes no new runs; the runs already there finish. Undrain takes new runs again.</p>
      <p className="muted small">More in docs/MANUAL.md, chapter 8 (LAN workers).</p>
      <div className="dialog-actions"><button onClick={() => help.current?.close()}>Close</button></div>
    </dialog>
  </section>;
}
