import { useCallback, useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebLinksAddon } from "@xterm/addon-web-links";
import "@xterm/xterm/css/xterm.css";
import { ago } from "./util";

/// A host terminal (`term_list`): a tmux session that outlives the app.
interface Term { id: string; title: string; cwd: string; created: number; attached: number }
type TermMsg = { data?: string; closed?: string };

const PRESETS: [string, string][] = [["Shell", ""], ["claude", "claude"], ["codex", "codex"], ["dat status", "dat status"]];

const decode = (b64: string) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
const label = (t: Term) => t.title || t.id;

/// Host terminals: tabs over `term_list`, the active one attached in an xterm. The same
/// commands run on the desktop and, forwarded, on the phone (`compact`).
export default function Terminals({ compact }: { compact?: boolean }) {
  const [list, setList] = useState<Term[] | null>(null);
  const [active, setActive] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);

  const refresh = useCallback(async () => {
    try {
      const l = await invoke<Term[]>("term_list");
      setList(l);
      setError(null);
      setActive((a) => (a && l.some((t) => t.id === a) ? a : l[0]?.id ?? null));
    } catch (e) { setError(String(e)); }
  }, []);
  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, 5000);
    return () => clearInterval(timer);
  }, [refresh]);

  const close = async (t: Term) => {
    if (!confirm(`Close ${label(t)}? Whatever runs in it is stopped.`)) return;
    try { await invoke("term_kill", { id: t.id }); } catch (e) { setError(String(e)); }
    refresh();
  };
  const opened = (id: string) => { setCreating(false); setActive(id); refresh(); };

  const empty = list?.length === 0;
  return <div className={`terms${compact ? " compact" : ""}`}>
    <div className="terms-tabs" role="tablist" aria-label="Terminals">
      {list?.map((t) => <div key={t.id} className={`terms-tab${t.id === active && !creating ? " on" : ""}`}>
        <button role="tab" aria-selected={t.id === active && !creating} title={`${t.cwd} · opened ${ago(t.created)}`}
          onClick={() => { setActive(t.id); setCreating(false); }}>{label(t)}</button>
        <button className="terms-close" aria-label={`Close ${label(t)}`} title="Close" onClick={() => close(t)}>×</button>
      </div>)}
      {list && <button className={`terms-new${creating || empty ? " on" : ""}`} onClick={() => setCreating(true)}>+ New terminal</button>}
    </div>
    {error && <div role="alert" className="error">{error} <button onClick={refresh}>Retry</button></div>}
    {list && (creating || empty)
      ? <NewTerminal onOpened={opened} onCancel={empty ? undefined : () => setCreating(false)} />
      : active && <TermView key={active} id={active} compact={compact} onClosed={refresh} />}
  </div>;
}

function NewTerminal({ onOpened, onCancel }: { onOpened: (id: string) => void; onCancel?: () => void }) {
  const [roots, setRoots] = useState<string[]>([]);
  const [cwd, setCwd] = useState("");
  const [command, setCommand] = useState("");
  const [title, setTitle] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    invoke<string[]>("term_roots").then((r) => { setRoots(r); setCwd((c) => c || r[0] || ""); }).catch((e) => setError(String(e)));
  }, []);
  const open = async () => {
    setBusy(true); setError(null);
    try {
      const r = await invoke<{ id: string }>("term_new", { cwd: cwd.trim(), command: command.trim() || null, title: title.trim() || null });
      onOpened(r.id);
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };
  return <form className="card terms-form" onSubmit={(e) => { e.preventDefault(); open(); }}>
    <h3>New terminal</h3>
    <label>Folder
      <input list="term-roots" value={cwd} onChange={(e) => setCwd(e.target.value)} placeholder="/home/you/project" spellCheck={false} />
      <datalist id="term-roots">{roots.map((r) => <option key={r} value={r} />)}</datalist>
    </label>
    {/* Not a label: it would hand clicks on its text to the first preset. */}
    <div className="terms-field"><span>Run <span className="muted">(empty: your shell)</span></span>
      <span className="terms-presets" role="radiogroup" aria-label="Presets">
        {PRESETS.map(([name, cmd]) => <button type="button" key={name} role="radio" aria-checked={command === cmd}
          className={command === cmd ? "chip on" : "chip"} onClick={() => setCommand(cmd)}>{name}</button>)}
      </span>
      <input aria-label="Command" value={command} onChange={(e) => setCommand(e.target.value)} placeholder="Shell" spellCheck={false} />
    </div>
    <label><span>Title <span className="muted">(optional)</span></span>
      <input value={title} onChange={(e) => setTitle(e.target.value)} placeholder={command || "shell"} />
    </label>
    {error && <div role="alert" className="error">{error}</div>}
    <div className="actions">
      {onCancel && <button type="button" onClick={onCancel}>Cancel</button>}
      <button type="submit" className="primary" disabled={busy || !cwd.trim()}>{busy ? "Opening…" : "Open terminal"}</button>
    </div>
  </form>;
}

const cssVar = (name: string) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

/// One attachment: xterm ↔ term_attach/term_input/term_resize, detached on unmount.
function TermView({ id, compact, onClosed }: { id: string; compact?: boolean; onClosed: () => void }) {
  const box = useRef<HTMLDivElement>(null);
  const [closed, setClosed] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const onClosedRef = useRef(onClosed);
  onClosedRef.current = onClosed;

  useEffect(() => {
    const el = box.current!;
    const term = new Terminal({
      fontFamily: 'ui-monospace, "JetBrains Mono", "SF Mono", Menlo, Consolas, monospace',
      fontSize: compact ? 12 : 13,
      cursorBlink: true,
      scrollback: 5000,
      theme: { background: cssVar("--panel"), foreground: cssVar("--text"), cursor: cssVar("--text"), selectionBackground: cssVar("--accent") + "55" },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.loadAddon(new WebLinksAddon((_, url) => { invoke("open_url", { url }).catch(() => {}); }));
    term.open(el);
    fit.fit();
    let session: number | null = null;
    let gone = false;
    // Keystrokes go one call at a time, so they arrive in order; typed meanwhile, batched.
    let pending = "", sending = false;
    const flush = () => {
      if (sending || !pending || session == null) return;
      const data = pending;
      pending = "";
      sending = true;
      invoke("term_input", { session, data }).catch(() => {}).finally(() => { sending = false; flush(); });
    };
    const ch = new Channel<TermMsg>();
    ch.onmessage = (m) => {
      if (m.data != null) term.write(decode(m.data));
      else if (m.closed != null && !gone) { session = null; setClosed(m.closed); onClosedRef.current(); }
    };
    invoke<number>("term_attach", { id, cols: term.cols, rows: term.rows, onData: ch }).then((s) => {
      if (gone) { invoke("term_detach", { session: s }).catch(() => {}); return; }
      session = s;
      term.focus();
      flush();
    }).catch((e) => { if (!gone) setClosed(String(e)); });
    const input = term.onData((d) => { pending += d; flush(); });
    const resized = term.onResize(({ cols, rows }) => {
      if (session != null) invoke("term_resize", { session, cols, rows }).catch(() => {});
    });
    const ro = new ResizeObserver(() => { if (el.clientWidth > 0 && el.clientHeight > 0) fit.fit(); });
    ro.observe(el);
    return () => {
      gone = true;
      ro.disconnect();
      input.dispose();
      resized.dispose();
      if (session != null) invoke("term_detach", { session }).catch(() => {});
      term.dispose();
    };
  }, [id, attempt, compact]);

  return <div className="terms-view">
    {closed != null && <div className="terms-closed" role="status">
      <span>Detached ({closed})</span>
      <button onClick={() => { setClosed(null); setAttempt((n) => n + 1); }}>Reattach</button>
    </div>}
    <div className="terms-screen" ref={box} />
  </div>;
}
