import { Fragment, useCallback, useEffect, useRef, useState } from "react";
import { Code } from "./Code";
import { Channel, invoke } from "@tauri-apps/api/core";
import { checkWorker, endpointsText, relayTokenDay, removalFeedback, transport, type Unpair, type WorkerRow } from "./workers";

// The shapes of `dat settings --action workers`, `dat worker status|check --json` and the
// `dat worker setup|add --pair --json` lines. Worker-supplied text (details, errors, log lines) is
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
interface WorkerStatus {
  name: string; drain: boolean; jobs: number; reachable: boolean; rtt_ms?: number; error?: string; capacity?: Capacity;
  paired?: boolean; via?: "direct" | "relay";
  release?: string | null; update?: WorkerUpdate;
  /** A paired worker's relay token that expires within 14 days, or has expired (from its welcome). */
  relay_token?: { id?: string | null; expires_at: number };
}
/** A paired worker's open update attempt; `state` may be one this app doesn't know (a newer worker). */
interface WorkerUpdate { state: string; to: string; mode: string; waiting_for?: number; retrying?: boolean }
const jobs = (n: number) => `${n} ${n === 1 ? "job" : "jobs"}`;
function updateText(u: WorkerUpdate): string {
  const w = u.waiting_for;
  const what = u.state === "fetching" ? (u.retrying ? "retrying download" : "downloading")
    : u.state === "building" ? (u.retrying ? "retrying image build" : "building images")
    : u.state === "applying" ? "applying"
    : u.state === "draining" ? (u.mode === "optional"
      ? (w === undefined ? "waiting for an idle moment" : `waiting for an idle moment, ${jobs(w)} running`)
      : (w === undefined ? "waiting for running jobs" : `waiting for ${jobs(w)}`))
    : null;
  return `updating to ${u.to}${what ? ` (${what})` : ""}`;
}
/** How telling a dropped paired worker to forget this laptop went; only `forgotten` removed it there. */
interface CheckReport { name: string; ok: boolean; checks: Check[] }
type SetupLine = { step: string; state: "run" | "ok" | "warn" | "fail" | "info"; detail: string } | { log: string };
interface SetupDone { done: true; ok: boolean; error?: string }
/** A pairing's end; `cancelled` only when this attempt was cancelled, `code_used` when dat had the code. */
interface PairDone extends SetupDone { cancelled?: boolean; code_used?: boolean }
// `old_fingerprint`/`new_fingerprint` come only with --replace-key, which the app never passes.
type PairLine = { fingerprint: string; worker: string };
interface PairState { name: string; jobs: number; code: string; running: boolean; first: PairLine | null; error: string | null; attempt: string }
const CODE_PREFIX = "dat-worker-pair:v1:";
const codeProblem = (code: string) => code.trim() === "" ? "Paste the code the worker printed."
  : code.trim().startsWith(CODE_PREFIX) ? null : `That is not a worker pairing code: one starts with ${CODE_PREFIX}`;

/** This machine's facts in the `doctor` rows: shown here under Machines, not in Workspace › Setup check. */
const isImage = (c: { name: string }) => c.name.startsWith("Image ") || c.name.startsWith("Box image ");
export const isMachineCheck = (c: { name: string }) => isImage(c) || c.name === "Docker version" || c.name === "Agent network";
/// MCP rows of the setup check: shown in Chat › MCP servers instead.
export const isMcpCheck = (c: { name: string }) => c.name.startsWith("MCP ");

const gib = (b: number) => `${(b / 2 ** 30).toFixed(1)} GiB`;
const blank = (): WorkerRow => ({ name: "", ssh: null, root: "~/dat-worker", jobs: 3, drain: false, command: null });
const MARK: Record<string, string> = { run: "…", ok: "✓", warn: "!", fail: "✗", info: "·" };

/** The relay token's warning: the worker's owner swaps the token there. */
function RelayTokenLine({ t }: { t?: WorkerStatus["relay_token"] }) {
  if (!t) return null;
  return <div className="settings-warning">Relay token {relayTokenDay(t.expires_at, Date.now())}: ask an org admin for a new machine token, then run <code>dat worker connector relay token --token-file &lt;file&gt;</code> on the worker.</div>;
}

/** One check: name, a chip, and its detail (the fix when it needs setup). */
const checkRow = (x: Check, n: number) => <tr key={n}>
  <td className="nowrap">{x.name}</td>
  <td className="nowrap"><span className={`chip ${!x.ok ? "er" : x.warn ? "wt" : "ok"}`}>{!x.ok ? "needs setup" : x.warn ? "warning" : "ok"}</span></td>
  <td className={x.ok && !x.warn ? "muted" : ""}>{x.detail}</td>
</tr>;

function StatusCell({ s }: { s?: WorkerStatus }) {
  if (!s) return <span className="muted">Checking…</span>;
  const c = s.capacity;
  if (!c || c.error) return <div className="settings-worker-status">
    <div><span className="dot down" />{s.reachable ? "Reachable, no status" : "Unreachable"}</div>
    <div className="muted small">{s.error ?? c?.error}</div>
    <RelayTokenLine t={s.relay_token} />
  </div>;
  const failing = c.checks.filter((x) => !x.ok);
  return <div className="settings-worker-status">
    <div><span className="dot up" />Reachable{s.via ? ` · via ${s.via}` : ""} · {s.rtt_ms} ms · dat {s.release ?? c.version}</div>
    {s.update && <div className="muted">{updateText(s.update)}</div>}
    <RelayTokenLine t={s.relay_token} />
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
  const [saving, setSaving] = useState(false);
  const [status, setStatus] = useState<Record<string, WorkerStatus>>({});
  const [checks, setChecks] = useState<Record<string, CheckReport | string | null>>({});
  const [setup, setSetup] = useState<{ name: string; lines: SetupLine[]; done: boolean; ok?: boolean } | null>(null);
  const [warnings, setWarnings] = useState<string[]>([]);
  const [pair, setPair] = useState<PairState | null>(null);
  // -1 = the local row.
  const [details, setDetails] = useState<number | null>(null);
  const [local, setLocal] = useState<Check[] | null>(null);
  const [quick, setQuick] = useState({ name: "", code: "" });
  const [eps, setEps] = useState<{ name: string; code: string; running: boolean; error: string | null } | null>(null);
  const help = useRef<HTMLDialogElement>(null);
  const pairDialog = useRef<HTMLDialogElement>(null);
  const epsDialog = useRef<HTMLDialogElement>(null);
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
  const loadLocal = useCallback(() => {
    setLocal(null);
    invoke<Check[]>("settings_action", { action: "doctor", input: {} })
      .then((all) => setLocal(all.filter(isMachineCheck))).catch((e) => setError(String(e)));
  }, []);
  useEffect(() => { loadLocal(); }, [loadLocal]);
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

  const docker = local?.find((c) => c.name === "Docker version")?.detail;
  const localBad = local?.filter((c) => isImage(c) && !c.ok).length ?? 0;
  const problems = rows.map((r, i) => checkWorker(r.name, r)
    ?? (rows.findIndex((o) => o.name === r.name) !== i ? `two workers are named ${r.name}` : null));
  const edit = (i: number, fields: Partial<WorkerRow>) => { setRows(rows.map((r, n) => n === i ? { ...r, ...fields } : r)); setDirty(true); };
  const saved = (name: string) => !!data?.workers.some((w) => w.name === name);
  // `form`: the Save button's save (it shows "Saving…"), not a Drain/Undrain.
  const save = async (next: WorkerRow[], message: string, form = false) => {
    if (!data) return;
    setBusy(true); setSaving(form); setError(null); setNotice(""); setWarnings([]);
    try {
      // A paired worker the save drops is told to forget this laptop (up to ~16 s each).
      const { unpaired, ...d } = await invoke<WorkersData & { unpaired?: Unpair[] }>("settings_action",
        { action: "workers-save", input: { profile: data.profile, revision: data.revision, workers: next } });
      const told = unpaired ?? [];
      setData(d); setRows(d.workers); setDirty(false);
      const { notice, warnings } = removalFeedback(message, told);
      setNotice(notice);
      setWarnings(warnings);
      window.dispatchEvent(new Event("settings-changed"));
      refresh();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); setSaving(false); }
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
  const openPair = () => {
    setPair({ name: "", jobs: 3, code: "", running: false, first: null, error: null, attempt: "" });
    pairDialog.current?.showModal();
  };
  // `p`: the Add machine card passes its name and code before `pair` state has them.
  const runPair = async (p: PairState | null = pair) => {
    if (!p) return;
    const { name, jobs } = p;
    const code = p.code.trim();
    const onEvent = new Channel<PairLine>();
    onEvent.onmessage = (line) => setPair((p) => p && { ...p, first: line });
    // Names this attempt, so a Cancel stops it even before it started, and no other.
    const attempt = crypto.randomUUID();
    setPair({ ...p, running: true, first: null, error: null, attempt });
    setError(null); setNotice(""); setWarnings([]);
    try {
      const r = await invoke<PairDone>("worker_pair", { name, attempt, code, jobs, onEvent });
      if (r.ok) {
        pairDialog.current?.close();
        setPair(null);
        // A worker that just revoked this laptop's key may refuse it for about a minute after a re-pairing.
        setNotice(`Paired ${name}. If ${name} had just dropped this laptop, it may refuse it for about a minute.`);
        await load();
        window.dispatchEvent(new Event("settings-changed"));
        refresh();
        return;
      }
      const error = !r.cancelled ? r.error ?? "The pairing failed."
        : r.code_used ? `Cancelled. If ${name}'s owner already confirmed, paste the same code again within 5 minutes to finish.`
        : "Cancelled before the code was used.";
      setPair((p) => p && { ...p, running: false, error });
    } catch (e) {
      setPair((p) => p && { ...p, running: false, error: String(e) });
    }
  };
  const cancelPair = async () => {
    if (!pair?.running) { pairDialog.current?.close(); setPair(null); return; }
    try { await invoke("worker_pair_cancel", { name: pair.name, attempt: pair.attempt }); }
    catch (e) { setPair((p) => p && { ...p, error: String(e) }); }
  };
  const openEndpoints = (name: string) => {
    setEps({ name, code: "", running: false, error: null });
    epsDialog.current?.showModal();
  };
  const runEndpoints = async () => {
    if (!eps) return;
    const { name } = eps;
    setEps({ ...eps, running: true, error: null });
    setError(null); setNotice(""); setWarnings([]);
    try {
      const out = await invoke<string>("worker_update_endpoints", { name, code: eps.code.trim() });
      epsDialog.current?.close();
      setEps(null);
      setNotice(out.trim() || `Updated ${name}'s endpoints.`);
      await load();
      window.dispatchEvent(new Event("settings-changed"));
      refresh();
    } catch (e) { setEps((x) => x && { ...x, running: false, error: String(e) }); }
  };
  // The save path (Unpair needs a clean form): its structured outcome tells a confirmed
  // removal on the worker from one that only happened here.
  const unpair = async (name: string) => {
    if (!data || !confirm(`Unpair ${name}? It is removed here, and ${name} is told to forget this laptop.`)) return;
    await save(data.workers.filter((w) => w.name !== name), `Removed ${name} here.`);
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
  const quickName = quick.name.trim();
  const quickProblem = quickName === "" ? null : checkWorker(quickName, { ...blank(), name: quickName, ssh: "a@b", jobs: 1 }) ?? codeProblem(quick.code);
  return <section className="settings-workers">
    {error && <div role="alert" className="error">{error} {error.includes("reload") && <button onClick={load}>Reload</button>}</div>}
    {notice && <p role="status" className="settings-notice">{notice}</p>}
    {warnings.map((w, n) => <p key={n} role="alert" className="settings-warning">{w}</p>)}
    {dirty && <div className="card warn save-bar"><span>Unsaved machine changes, saved for you only in <code>config/local/{data.profile}/profile.yaml</code>.</span>
      <span><button className="primary" disabled={busy || problems.some(Boolean)}
        onClick={() => save(rows, "Machines saved. `dat serve` picks them up after its current steps.", true)}>{saving ? "Saving…" : busy ? "Working…" : "Save machines"}</button> <button disabled={busy} onClick={load}>Discard</button></span></div>}
    <table>
      <thead><tr><th>Machine</th><th>Link</th><th>Slots</th><th>Capabilities</th><th>Version</th><th>Status</th><th></th></tr></thead>
      <tbody>
        <tr><td><b>local</b> <span className="small muted">this machine</span></td><td>local</td><td className="muted">—</td>
          <td className="small muted">{docker ? `docker ${docker}` : "—"}</td><td className="muted">—</td>
          <td><span className="chip">runs here</span>{!!localBad && <span className="chip er">{localBad} image{localBad === 1 ? "" : "s"} missing</span>}</td>
          <td className="right"><button aria-expanded={details === -1} onClick={() => setDetails(details === -1 ? null : -1)}>{details === -1 ? "Close" : "Details"}</button></td></tr>
        {details === -1 && <tr className="edit-row"><td colSpan={7}>
          {!local ? <span className="muted">Checking…</span> : <>
            <table><tbody>{local.filter((c) => !isImage(c)).map(checkRow)}</tbody></table>
            <h3>Images</h3>
            <table><tbody>{local.filter(isImage).map((c, n) => checkRow({ ...c, name: c.name.replace(/^(Box image|Image) /, "") }, n))}</tbody></table>
          </>}
          <div className="settings-worker-actions"><button onClick={loadLocal}>Check again</button></div>
        </td></tr>}
        {rows.map((r, i) => {
        const report = checks[r.name];
        const how = transport(r);
        const s = saved(r.name) && !dirty ? status[r.name] : undefined;
        const c = s?.capacity && !s.capacity.error ? s.capacity : undefined;
        const open = details === i || !saved(r.name) || !!problems[i];
        const failing = c?.checks.filter((x) => !x.ok) ?? [];
        const chip = !saved(r.name) || dirty ? ["", "not saved"] : !s ? ["", "checking…"]
          : !c ? ["er", s.reachable ? "reachable, no status" : "unreachable"]
          : s.update ? ["wt", updateText(s.update)]
          : failing.length ? ["er", `needs setup · ${failing.map((x) => x.name).join(", ")}`]
          : s.relay_token ? ["wt", `relay token ${relayTokenDay(s.relay_token.expires_at, Date.now())}`]
          : r.drain ? ["wt", "draining"] : ["ok", "ok"];
        return <Fragment key={i}>
          <tr>
            <td><b>{r.name || <span className="muted">new</span>}</b></td>
            <td>{how === "paired" && r.paired ? <>via {s?.via ?? "pairing"}<div className="muted small settings-worker-endpoints">{endpointsText(r.paired)}</div></>
              : how === "command" && r.command ? <span className="muted" title={r.command.join(" ")}>custom <code>command:</code></span>
              : r.ssh ? <>ssh · <code>{r.ssh}</code></> : <span className="muted">—</span>}</td>
            <td>{c ? `${c.jobs.mine} / ${r.jobs}` : `— / ${r.jobs}`}</td>
            <td className="small">{c ? `${c.arch} · ${c.docker ? `docker ${c.docker}` : "no docker"}${c.sysbox ? " · sysbox" : ""} · ${gib(c.boxes.budget)} for boxes` : <span className="muted">—</span>}</td>
            <td>{s?.release ?? c?.version ?? <span className="muted">—</span>}</td>
            <td><span className={`chip ${chip[0]}`}>{chip[1]}</span>{r.drain && chip[1] !== "draining" && <span className="chip wt">draining</span>}</td>
            <td className="right">{saved(r.name) && !problems[i] && <button aria-expanded={open} onClick={() => setDetails(open ? null : i)}>{open ? "Close" : "Details"}</button>}</td>
          </tr>
          {open && <tr className="edit-row"><td colSpan={7}>
            {saved(r.name) && !dirty && <StatusCell s={status[r.name]} />}
            <div className="settings-grid">
              <label>Name<input className="name" disabled={busy} value={r.name} onChange={(e) => edit(i, { name: e.target.value })} /></label>
              {how === "paired" ? <label>Root<input className="root" readOnly title={`${r.root} (from the pairing; display only)`} value={r.root} /></label> : <>
                {how !== "command" && <label>SSH target<input className="ssh" disabled={busy} placeholder="user@host[:port]" value={r.ssh ?? ""} onChange={(e) => edit(i, { ssh: e.target.value || null })} /></label>}
                <label>Root<input className="root" disabled={busy} value={r.root} onChange={(e) => edit(i, { root: e.target.value })} /></label>
              </>}
              <label>Jobs at once<input className="jobs" disabled={busy} type="number" min={1} value={r.jobs} onChange={(e) => edit(i, { jobs: Number(e.target.value) })} /></label>
            </div>
            {problems[i] && <div className="settings-field-error">{problems[i]}</div>}
            <div className="settings-worker-actions">
              <button disabled={dirty || !saved(r.name)} onClick={() => test(r.name)}>Test connection</button>
              {how === "paired"
                ? <button disabled title="A paired machine is set up on its own: see How to add a PC">Set up</button>
                : <button disabled={dirty || !saved(r.name) || setupRunning} onClick={() => runSetup(r.name)}>Set up</button>}
              <button disabled={dirty || busy || !saved(r.name)} onClick={() => save(rows.map((w, n) => n === i ? { ...w, drain: !w.drain } : w),
                r.drain ? `${r.name} takes new runs again.` : `${r.name} is draining: no new runs; its runs finish.`)}>{r.drain ? "Undrain" : "Drain"}</button>
              {how === "paired" && <button disabled={dirty || busy || !saved(r.name)} onClick={() => openEndpoints(r.name)}>Update endpoints…</button>}
              {how === "paired"
                ? <button disabled={dirty || busy || !saved(r.name)} onClick={() => unpair(r.name)}>Unpair</button>
                : <button disabled={busy} onClick={() => { setRows(rows.filter((_, n) => n !== i)); setDirty(true); setDetails(null); }}>Remove</button>}
            </div>
            {how === "paired" && <div className="muted small">Its images are built on that machine.</div>}
            {report !== undefined && (report === null ? <span className="muted">Testing {r.name}…</span>
              : typeof report === "string" ? <span className="error">{report}</span>
              : <table><tbody>{report.checks.map(checkRow)}</tbody></table>)}
          </td></tr>}
        </Fragment>;
      })}</tbody>
    </table>
    <div className="settings-row"><button onClick={refresh}>Refresh status</button><span className="small muted">A drained machine takes no new runs; the runs already there finish.</span></div>
    <section className="card plain"><h2>Add machine</h2>
      <div className="small muted">On the machine: <code>dat worker setup --local --systemd</code>, then <code>dat worker pair</code>. Paste the code it prints.</div>
      <div className="add-machine">
        <input placeholder="Name, e.g. gpu-box" aria-label="Machine name" value={quick.name} onChange={(e) => setQuick({ ...quick, name: e.target.value })} />
        <input placeholder="Pairing code" aria-label="Pairing code" spellCheck={false} value={quick.code} onChange={(e) => setQuick({ ...quick, code: e.target.value })} />
        <button className="primary" disabled={busy || dirty || !quickName || !!quickProblem} onClick={() => {
          const p: PairState = { name: quickName, jobs: 3, code: quick.code.trim(), running: false, first: null, error: null, attempt: "" };
          setPair(p); setQuick({ name: "", code: "" }); pairDialog.current?.showModal(); runPair(p);
        }}>Pair</button>
      </div>
      {quickProblem && <div className="settings-field-error">{quickProblem}</div>}
      <div className="small muted">Next: both sides show a fingerprint; confirm they match.</div>
      <div className="settings-row">
        <button disabled={busy} onClick={() => { setRows([...rows, blank()]); setDirty(true); }}>Add SSH worker</button>
        <button disabled={busy || dirty} onClick={openPair}>Pair with more options…</button>
        <button onClick={() => { help.current?.showModal(); help.current?.scrollTo(0, 0); }}>How to add a PC</button>
        <button onClick={openFile}>Open config file</button>
      </div>
      <p className="small muted">Set up checks an SSH worker, copies this laptop’s dat when the versions differ, builds dat’s images there and starts its daemon. It never runs sudo: it prints the commands that need it.</p>
    </section>
    {setup && <div className="settings-worker-setup">
      <h4>Set up {setup.name} {setup.done ? (setup.ok ? <span className="settings-configured">done</span> : <span className="error">needs attention</span>) : <span className="muted">running…</span>}</h4>
      <pre className="settings-worker-log">{setup.lines.map((l) => "log" in l ? `    ${l.log}` : `${MARK[l.state] ?? "·"} ${l.step}: ${l.detail}`).join("\n")}</pre>
    </div>}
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
      <p><strong>Add SSH worker</strong>, then fill in Name, SSH target (<code>you@&lt;pc-ip&gt;</code> or <code>you@&lt;pc-ip&gt;:port</code>), Root (e.g. <code>~/dat-worker</code>) and Jobs, and press <strong>Save machines</strong>.</p>
      <h4>Then press Set up</h4>
      <p>It copies this laptop’s dat to <code>~/.local/bin/dat</code> (same architecture only), starts the worker’s daemon, checks Docker, Sysbox, git and the mount and prints a fix for anything missing, and builds dat’s images there. It never runs sudo: it prints the commands that need it. Running it again is safe.</p>
      <h4>If dat isn’t found after the copy</h4>
      <p>The PC’s <code>~/.local/bin</code> isn’t on PATH for ssh commands (common on Debian and Ubuntu). Add <code>export PATH="$HOME/.local/bin:$PATH"</code> to the PC’s <code>~/.bashrc</code>, or use <strong>Open config file</strong> and give the worker a <code>command:</code> with dat’s full path:</p>
      <pre><Code lang="yaml" text="command: [ssh, you@<pc-ip>, /home/you/.local/bin/dat, --root, /home/you/dat-worker, worker, rpc]" /></pre>
      <h4>Pair a PC that you can’t reach over SSH</h4>
      <ol>
        <li>On the PC, run <code>loginctl enable-linger</code>, so the worker keeps running after you log out. Then unpack this laptop’s release tarball and run <code>&lt;unpacked&gt;/dev-agent-team/target/release/dat --root /home/owner/dat-worker worker setup --local --systemd</code>. It installs dat, builds its images and starts the worker and its connector.</li>
        <li>Still on the PC, naming its worker root: <code>dat --root /home/owner/dat-worker worker connector relay init &lt;relay url&gt; --token-file &lt;file&gt;</code> (the machine token from your org admin, for the hosted relay; leave <code>--token-file</code> out for a relay of your own). The tarball puts no <code>dat</code> on PATH: here and below, <code>dat</code> is the installed one, <code>~/.local/share/dat-worker/current/dev-agent-team/target/release/dat</code> (its home is elsewhere when <code>DAT_WORKER_HOME</code> or <code>XDG_DATA_HOME</code> is set).</li>
        <li>Then: <code>dat --root /home/owner/dat-worker worker pair</code>. It prints a code.</li>
        <li>Here: Add machine, enter a name and paste the code, then read the fingerprint it shows to the PC’s owner, who confirms it there.</li>
      </ol>
      <p>More in docs/features/workers.md (Paired workers).</p>
      <h4>Drain</h4>
      <p>A drained worker takes no new runs; the runs already there finish. Undrain takes new runs again.</p>
      <p className="muted small">More in docs/MANUAL.md, chapter 8 (LAN workers).</p>
      <div className="dialog-actions"><button onClick={() => help.current?.close()}>Close</button></div>
    </dialog>
    <dialog ref={pairDialog} className="start-dialog" onClick={(e) => e.stopPropagation()}
      onCancel={(e) => { if (pair?.running) e.preventDefault(); else setPair(null); }}>
      {pair && (() => {
        const nameProblem = pair.name === "" ? "Give it a name." : checkWorker(pair.name, { ...blank(), name: pair.name, ssh: "a@b", jobs: 1 });
        const jobsProblem = Number.isInteger(pair.jobs) && pair.jobs >= 1 && pair.jobs <= 64 ? null : "Jobs at once must be 1 to 64.";
        const codeErr = codeProblem(pair.code);
        return <>
          <h3>Pair a worker</h3>
          <p className="muted">On the PC, <code>dat --root &lt;worker root&gt; worker pair</code> prints a code. Paste it here.</p>
          <label>Name <input disabled={pair.running} aria-label="Worker name" value={pair.name} onChange={(e) => setPair({ ...pair, name: e.target.value })} /></label>
          <label>Jobs at once (1 to 64) <input type="number" min={1} max={64} disabled={pair.running} value={pair.jobs} onChange={(e) => setPair({ ...pair, jobs: Number(e.target.value) })} /></label>
          <label>Pairing code
            <textarea rows={4} disabled={pair.running} spellCheck={false} placeholder={`${CODE_PREFIX}…`} value={pair.code} onChange={(e) => setPair({ ...pair, code: e.target.value })} />
          </label>
          {pair.name !== "" && nameProblem && <div className="settings-field-error">{nameProblem}</div>}
          {jobsProblem && <div className="settings-field-error">{jobsProblem}</div>}
          {pair.code !== "" && codeErr && <div className="settings-field-error">{codeErr}</div>}
          {pair.first && <div className="pair-confirm">
            <p>Read this to the worker’s owner:</p>
            <p className="pair-fingerprint">{pair.first.fingerprint}</p>
            <p>They confirm it on {pair.first.worker} with <code>y</code>. It may show this laptop’s name spelled a little differently: the fingerprint is what to compare.</p>
            {pair.running && <p className="muted">Waiting for the owner (up to 5 minutes)…</p>}
          </div>}
          {pair.running && !pair.first && <p className="muted">Connecting to the worker…</p>}
          {pair.error && <div role="alert" className="error pair-error">{pair.error}</div>}
          {dirty && <p className="muted">Save before testing, setting up, pairing or unpairing a worker.</p>}
          <div className="dialog-actions">
            <button onClick={cancelPair}>{pair.running ? "Cancel pairing" : "Cancel"}</button>
            <button className="primary" disabled={pair.running || dirty || !!nameProblem || !!jobsProblem || !!codeErr} onClick={() => runPair()}>Pair</button>
          </div>
        </>;
      })()}
    </dialog>
    <dialog ref={epsDialog} className="start-dialog" onClick={(e) => e.stopPropagation()}
      onCancel={(e) => { if (eps?.running) e.preventDefault(); else setEps(null); }}>
      {eps && <>
        <h3>Update {eps.name}’s endpoints</h3>
        <p className="muted">On {eps.name}, <code>dat --root &lt;worker root&gt; worker pair --endpoints</code> prints a code with its new relay, room or address. Paste it here; nothing on the worker changes.</p>
        <label>Endpoints code
          <textarea rows={4} disabled={eps.running} spellCheck={false} placeholder={`${CODE_PREFIX}…`} value={eps.code} onChange={(e) => setEps({ ...eps, code: e.target.value })} />
        </label>
        {eps.code !== "" && codeProblem(eps.code) && <div className="settings-field-error">{codeProblem(eps.code)}</div>}
        {eps.running && <p className="muted">Connecting to {eps.name} at its new endpoints…</p>}
        {eps.error && <div role="alert" className="error pair-error">{eps.error}</div>}
        <div className="dialog-actions">
          <button disabled={eps.running} onClick={() => { epsDialog.current?.close(); setEps(null); }}>Cancel</button>
          <button className="primary" disabled={eps.running || dirty || !!codeProblem(eps.code)} onClick={runEndpoints}>Update</button>
        </div>
      </>}
    </dialog>
  </section>;
}
