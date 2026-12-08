import { useCallback, useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebLinksAddon } from "@xterm/addon-web-links";
import "@xterm/xterm/css/xterm.css";
import { ago, MOBILE } from "./util";

/// A host terminal (`term_list`): a tmux session that outlives the app. `job`: a worker's agent
/// job (ADR 0007), attached read-only and stopped by cancelling the job, not here.
interface Term { id: string; title: string; cwd: string; created: number; attached: number; job?: boolean }
type TermMsg = { data?: string; closed?: string };

/// A credential a claude/codex terminal can run on (`term_creds`, from `dat agent-term --list`).
interface TermCred {
  id: string; kind: "claude" | "codex"; reserved_for_human: boolean; state: string; usable: boolean;
  five_hour: number | null; seven_day: number | null; automatic: boolean;
}

/// claude/codex: the agent a command starts, which runs in the agent container (term/mod.rs AGENT_COMMANDS).
const agentOf = (command: string) => {
  const w = command.trim().split(/\s+/)[0];
  return w === "claude" || w === "codex" ? w : null;
};
const pct = (v: number | null) => (v == null ? "?" : `${Math.round(v * 100)}%`);
const credLabel = (c: TermCred) =>
  `${c.id} · 5h ${pct(c.five_hour)} · 7d ${pct(c.seven_day)}${c.reserved_for_human ? " · reserved for you" : ""}${c.usable ? "" : ` · ${c.state}`}`;

const PRESETS: [string, string][] = [["Shell", ""], ["claude", "claude"], ["codex", "codex"], ["dat status", "dat status"]];

const decode = (b64: string) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
const label = (t: Term) => t.title || t.id;

/// Host terminals: tabs over `term_list`, the active one attached in an xterm. The same
/// commands run on the desktop and, forwarded, on the phone (`compact`).
export default function Terminals({ compact }: { compact?: boolean }) {
  const [list, setList] = useState<Term[] | null>(null);
  const [active, setActive] = useState<string | null>(null);
  // A failed load clears with the next good one; a failed action stays until the next action.
  const [loadError, setLoadError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  // A reloaded page leaves the old page's attachments behind: detach them before attaching.
  const [reset, setReset] = useState(false);
  useEffect(() => { invoke("term_reset").catch(() => {}).finally(() => setReset(true)); }, []);

  const refresh = useCallback(async () => {
    try {
      const l = await invoke<Term[]>("term_list");
      setList(l);
      setLoadError(null);
      setActive((a) => (a && l.some((t) => t.id === a) ? a : l[0]?.id ?? null));
    } catch (e) { setLoadError(String(e)); }
  }, []);
  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, 5000);
    return () => clearInterval(timer);
  }, [refresh]);

  const close = async (t: Term) => {
    if (!confirm(`Close ${label(t)}? Whatever runs in it is stopped.`)) return;
    setActionError(null);
    try { await invoke("term_kill", { id: t.id }); } catch (e) { setActionError(String(e)); }
    refresh();
  };
  const opened = (id: string) => { setActionError(null); setCreating(false); setActive(id); refresh(); };

  const empty = list?.length === 0;
  return <div className={`terms${compact ? " compact" : ""}`}>
    <div className="terms-tabs" role="tablist" aria-label="Terminals">
      {list?.map((t) => <div key={t.id} className={`terms-tab${t.id === active && !creating ? " on" : ""}`}>
        <button role="tab" aria-selected={t.id === active && !creating} title={`${t.cwd} · opened ${ago(t.created)}`}
          onClick={() => { setActive(t.id); setCreating(false); }}>{label(t)}</button>
        {!t.job && <button className="terms-close" aria-label={`Close ${label(t)}`} title="Close" onClick={() => close(t)}>×</button>}
      </div>)}
      {list && <button className={`terms-new${creating || empty ? " on" : ""}`} onClick={() => setCreating(true)}>+ New terminal</button>}
    </div>
    {loadError && <div role="alert" className="error">{loadError} <button onClick={refresh}>Retry</button></div>}
    {actionError && <div role="alert" className="error">{actionError} <button onClick={() => setActionError(null)}>Dismiss</button></div>}
    {list && (creating || empty)
      ? <NewTerminal onOpened={opened} onCancel={empty ? undefined : () => setCreating(false)} />
      : active && reset && <TermView key={active} id={active} compact={compact} onClosed={refresh} />}
  </div>;
}

function NewTerminal({ onOpened, onCancel }: { onOpened: (id: string) => void; onCancel?: () => void }) {
  const [roots, setRoots] = useState<string[]>([]);
  const [cwd, setCwd] = useState("");
  const [command, setCommand] = useState("");
  const [title, setTitle] = useState("");
  const [credential, setCredential] = useState("");
  const [creds, setCreds] = useState<TermCred[] | null>(null);
  const [credsError, setCredsError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [rootsError, setRootsError] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    invoke<string[]>("term_roots").then((r) => { setRoots(r); setRootsError(null); setCwd((c) => c || r[0] || ""); })
      .catch((e) => setRootsError(String(e)));
  }, []);
  const agent = agentOf(command);
  // Asked for once the command is an agent's; a server without the launcher says so here.
  useEffect(() => {
    if (!agent || creds) return;
    invoke<TermCred[]>("term_creds").then((c) => { setCreds(c); setCredsError(null); }).catch((e) => setCredsError(String(e)));
  }, [agent, creds]);
  const choices = creds?.filter((c) => c.kind === agent) ?? [];
  const auto = choices.find((c) => c.automatic);
  // A pick of the other agent's kind does not carry over.
  const chosen = choices.some((c) => c.id === credential) ? credential : "";
  const open = async () => {
    setBusy(true); setError(null);
    try {
      const r = await invoke<{ id: string }>("term_new", { cwd: cwd.trim(), command: command.trim() || null, title: title.trim() || null,
        credential: agent && chosen ? chosen : null });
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
    {agent && <label><span>Subscription <span className="muted">(runs in the agent container)</span></span>
      <select value={chosen} onChange={(e) => setCredential(e.target.value)} disabled={!creds}>
        <option value="">{auto ? `Automatic (${credLabel(auto)})` : "Automatic"}</option>
        {choices.map((c) => <option key={c.id} value={c.id}>{credLabel(c)}</option>)}
      </select>
    </label>}
    {agent && credsError && <div role="alert" className="error">Subscriptions: {credsError}</div>}
    {agent && creds && choices.length === 0 && <div role="alert" className="error">No {agent} subscription is set up: see Subscriptions.</div>}
    <label><span>Title <span className="muted">(optional)</span></span>
      <input value={title} onChange={(e) => setTitle(e.target.value)} placeholder={command || "shell"} />
    </label>
    {rootsError && <div role="alert" className="error">Folders: {rootsError}</div>}
    {error && <div role="alert" className="error">{error}</div>}
    <div className="actions">
      {onCancel && <button type="button" onClick={onCancel}>Cancel</button>}
      <button type="submit" className="primary" disabled={busy || !cwd.trim()}>{busy ? "Opening…" : "Open terminal"}</button>
    </div>
  </form>;
}

/// Always dark, whatever the page theme: programs pick their colours for a dark terminal.
const THEME = {
  background: "#1c212b", foreground: "#e4e7ee", cursor: "#e4e7ee", cursorAccent: "#1c212b", selectionBackground: "#3d5a80",
  black: "#3b4252", red: "#e06c75", green: "#98c379", yellow: "#e5c07b", blue: "#61afef", magenta: "#c678dd", cyan: "#56b6c2", white: "#d7dae0",
  brightBlack: "#6b7486", brightRed: "#ff7b86", brightGreen: "#b5e890", brightYellow: "#ffd68a", brightBlue: "#82c4ff", brightMagenta: "#de9bf0", brightCyan: "#7fd4df", brightWhite: "#ffffff",
};

/// Binary input (xterm's onBinary) is a string of byte values.
const bytesOf = (s: string) => Array.from(s, (c) => c.charCodeAt(0) & 0xff);

/// Ctrl+letter → its control character (Ctrl+C → 0x03); other keys pass unchanged.
const ctrlOf = (s: string) => {
  if (s.length !== 1) return s;
  const c = s.toUpperCase().charCodeAt(0);
  if (c >= 64 && c <= 95) return String.fromCharCode(c - 64);
  if (s === " ") return "\x00";
  if (s === "?") return "\x7f";
  return s;
};

/// One attachment: xterm ↔ term_attach/term_input/term_resize, detached on unmount.
function TermView({ id, compact, onClosed }: { id: string; compact?: boolean; onClosed: () => void }) {
  const box = useRef<HTMLDivElement>(null);
  const [closed, setClosed] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const onClosedRef = useRef(onClosed);
  onClosedRef.current = onClosed;
  // The phone's key row: sticky Ctrl applies to the next key typed.
  const [ctrl, setCtrl] = useState(false);
  const ctrlRef = useRef(false);
  ctrlRef.current = ctrl;
  const termRef = useRef<Terminal | null>(null);
  const sendRef = useRef<(s: string) => void>(() => {});

  useEffect(() => {
    const el = box.current!;
    const term = new Terminal({
      fontFamily: 'ui-monospace, "JetBrains Mono", "SF Mono", Menlo, Consolas, monospace',
      fontSize: compact ? 12 : 13,
      cursorBlink: true,
      scrollback: 5000,
      theme: THEME,
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.loadAddon(new WebLinksAddon((_, url) => { invoke("open_url", { url }).catch(() => {}); }));
    term.open(el);
    termRef.current = term;
    fit.fit();
    let session: number | null = null;
    let gone = false;
    // Input goes one call at a time, so it arrives in order; typed meanwhile, batched.
    const queue: (string | number[])[] = [];
    let sending = false;
    const flush = () => {
      if (sending || !queue.length || session == null) return;
      const next = queue.shift()!;
      sending = true;
      const call = typeof next === "string"
        ? invoke("term_input", { session, data: next })
        : invoke("term_input_bytes", { session, bytes: next });
      call.catch(() => {}).finally(() => { sending = false; flush(); });
    };
    const push = (item: string | number[]) => {
      const last = queue[queue.length - 1];
      if (typeof item === "string" && typeof last === "string") queue[queue.length - 1] = last + item;
      else if (Array.isArray(item) && Array.isArray(last)) last.push(...item);
      else queue.push(item);
      flush();
    };
    const ch = new Channel<TermMsg>();
    ch.onmessage = (m) => {
      if (gone) return;
      if (m.data != null) term.write(decode(m.data));
      else if (m.closed != null) { session = null; setClosed(m.closed); onClosedRef.current(); }
    };
    const asked = { cols: term.cols, rows: term.rows };
    invoke<number>("term_attach", { id, ...asked, onData: ch }).then((s) => {
      if (gone) { invoke("term_detach", { session: s }).catch(() => {}); return; }
      session = s;
      // Resized while the attach was on its way.
      if (term.cols !== asked.cols || term.rows !== asked.rows) {
        invoke("term_resize", { session, cols: term.cols, rows: term.rows }).catch(() => {});
      }
      term.focus();
      flush();
    }).catch((e) => { if (!gone) setClosed(String(e)); });
    const typed = (s: string) => {
      if (ctrlRef.current) { ctrlRef.current = false; setCtrl(false); s = ctrlOf(s); }
      push(s);
    };
    sendRef.current = typed;
    const input = term.onData(typed);
    const binary = term.onBinary((b) => push(bytesOf(b)));
    const resized = term.onResize(({ cols, rows }) => {
      if (session != null) invoke("term_resize", { session, cols, rows }).catch(() => {});
    });
    const ro = new ResizeObserver(() => { if (el.clientWidth > 0 && el.clientHeight > 0) fit.fit(); });
    ro.observe(el);
    return () => {
      gone = true;
      ro.disconnect();
      input.dispose();
      binary.dispose();
      resized.dispose();
      if (session != null) invoke("term_detach", { session }).catch(() => {});
      termRef.current = null;
      sendRef.current = () => {};
      term.dispose();
    };
  }, [id, attempt, compact]);

  // The phone: an attachment the link took down comes back with the link, without a tap.
  useEffect(() => {
    if (!MOBILE || closed !== "disconnected") return;
    const unlisten = listen<{ state: string }>("remote-status", (e) => {
      if (e.payload.state === "connected") { setClosed(null); setAttempt((n) => n + 1); }
    });
    return () => { unlisten.then((f) => f()); };
  }, [closed]);

  return <>
    {closed != null && <div className="terms-closed" role="status">
      <span>Detached ({closed})</span>
      <button onClick={() => { setClosed(null); setAttempt((n) => n + 1); }}>Reattach</button>
    </div>}
    <div className="terms-view"><div className="terms-screen" ref={box} /></div>
    {compact && <KeyRow ctrl={ctrl} onCtrl={() => setCtrl((c) => !c)} term={termRef} send={(s) => sendRef.current(s)} />}
  </>;
}

/// Keys a phone keyboard lacks. A tap keeps the focus (and the keyboard) on the terminal.
function KeyRow({ ctrl, onCtrl, term, send }: {
  ctrl: boolean; onCtrl: () => void; term: React.RefObject<Terminal | null>; send: (s: string) => void;
}) {
  // Cursor keys follow the program's mode (DECCKM): ESC O A in full-screen apps, ESC [ A otherwise.
  const arrow = (k: string) => () => send((term.current?.modes.applicationCursorKeysMode ? "\x1bO" : "\x1b[") + k);
  const keys: [string, string, () => void][] = [
    ["Esc", "Esc", () => send("\x1b")],
    ["Tab", "Tab", () => send("\t")],
    ["Ctrl", "Ctrl", onCtrl],
    ["←", "Left", arrow("D")],
    ["↑", "Up", arrow("A")],
    ["↓", "Down", arrow("B")],
    ["→", "Right", arrow("C")],
    ["|", "Pipe", () => send("|")],
    ["~", "Tilde", () => send("~")],
  ];
  // No focus change on press; the click sends, then hands the focus back to xterm.
  const keep = (e: React.SyntheticEvent) => e.preventDefault();
  return <div className="terms-keys" role="toolbar" aria-label="Terminal keys">
    {keys.map(([k, name, f]) => <button key={name} type="button" tabIndex={-1} aria-label={name}
      aria-pressed={name === "Ctrl" ? ctrl : undefined}
      className={`${name === "Ctrl" && ctrl ? "on" : ""}${k.length === 1 && /[←↑↓→]/.test(k) ? " k-arrow" : ""}`}
      onMouseDown={keep} onPointerDown={keep} onClick={() => { f(); term.current?.focus(); }}>{k}</button>)}
  </div>;
}
