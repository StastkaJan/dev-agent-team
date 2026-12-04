import { Fragment, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";
import { blocks, inline } from "./markdown";
import { Code } from "./Code";
import { StartButton } from "./Packages";
import { LoginUrl, mcpLogin } from "./util";

/// A Claude or Codex login of a subscription provider (as `dat agent-term --list`).
interface Sub { id: string; state: string; usable: boolean; automatic: boolean; reserved_for_human: boolean;
  five_hour: number | null; seven_day: number | null }
interface Provider { id: string; name: string; configured: boolean; key?: string; models: string[]; subscription?: boolean; credentials?: Sub[] }
interface Turn { role: "user" | "assistant"; content: string; thinking?: string; thoughtMs?: number; meta?: string }
type Event = { type: "text" | "thinking"; delta: string } | { type: "reset" };
interface Done { credential?: string; cost_usd?: number }
interface Thread { id: string; title: string; at: number; turns: Turn[] }

const LEVELS = ["off", "low", "medium", "high"];
/// Model, thinking and system prompt survive restarts like an editor setting.
const saved = (k: string, d: string) => localStorage.getItem(`chat.${k}`) ?? d;
const persist = (k: string, v: string) => localStorage.setItem(`chat.${k}`, v);
// ponytail: whole history in one localStorage key, capped at 100 threads; move to state.db if it outgrows that.
const loadThreads = (): Thread[] => { try { return JSON.parse(saved("threads", "[]")); } catch { return []; } };
const loadSubs = (): Record<string, string> => { try { return JSON.parse(saved("credentials", "{}")); } catch { return {}; } };
const pct = (v: number | null) => (v == null ? "?" : `${Math.round(v * 100)}%`);
const subLabel = (c: Sub) => `${c.id}${c.reserved_for_human ? " (yours)" : ""}${c.usable ? "" : ` · ${c.state}`}`;
const titleOf = (turns: Turn[]) => turns.find((t) => t.role === "user")?.content.split("\n")[0] ?? "New thread";

/// Zed-style agent thread: streamed markdown replies, thinking blocks, model picker in the composer.
export default function Chat() {
  const [providers, setProviders] = useState<Provider[]>([]);
  const [provider, setProvider] = useState(() => saved("provider", "claude"));
  const mcpProvider = provider === "claude" || provider === "codex";
  const [model, setModel] = useState(() => saved("model", "sonnet"));
  const [thinking, setThinking] = useState(() => saved("thinking", "off"));
  const [system, setSystem] = useState(() => saved("system", ""));
  // Chosen subscription per subscription provider; none: automatic.
  const [subs, setSubs] = useState(loadSubs);
  const [showSystem, setShowSystem] = useState(false);
  const [mcpOn, setMcpOn] = useState<string[]>(() => { try { return JSON.parse(saved("mcp", "[]")); } catch { return []; } });
  // Skills switched off; every other one, new ones included, is on.
  const [skillsOff, setSkillsOff] = useState<string[]>(() => { try { return JSON.parse(saved("skillsOff", "[]")); } catch { return []; } });
  const [threads, setThreads] = useState(loadThreads);
  const [threadId, setThreadId] = useState<string | null>(() => saved("current", "") || null);
  const [turns, setTurns] = useState<Turn[]>(() => threads.find((t) => t.id === threadId)?.turns ?? []);
  const [draft, setDraft] = useState("");
  const [live, setLive] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [editing, setEditing] = useState<number | null>(null);
  const thread = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const input = useRef<HTMLTextAreaElement>(null);

  const loadProviders = () => invoke<Provider[]>("chat_providers").then(setProviders).catch((e) => setError(String(e)));
  useEffect(() => { loadProviders(); }, []);
  useEffect(() => { persist("provider", provider); persist("model", model); persist("thinking", thinking); persist("system", system);
    persist("credentials", JSON.stringify(subs)); persist("mcp", JSON.stringify(mcpOn));
    persist("skillsOff", JSON.stringify(skillsOff)); },
    [provider, model, thinking, system, subs, mcpOn, skillsOff]);
  // save finished turns; a thread gets its id with the first message
  useEffect(() => {
    // opened, not changed: keep its place and date
    if (live || !turns.length || threads.some((t) => t.turns === turns)) return;
    const id = threadId ?? crypto.randomUUID();
    if (!threadId) setThreadId(id);
    setThreads((ts) => {
      const next = [{ id, title: titleOf(turns), at: Date.now(), turns }, ...ts.filter((t) => t.id !== id)].slice(0, 100);
      persist("threads", JSON.stringify(next));
      return next;
    });
  }, [turns, live]);
  useEffect(() => { persist("current", threadId ?? ""); }, [threadId]);
  useLayoutEffect(() => {
    if (stick.current && thread.current) thread.current.scrollTop = thread.current.scrollHeight;
  }, [turns, live, error]);
  useLayoutEffect(() => {
    const t = input.current;
    if (t) { t.style.height = "auto"; t.style.height = `${Math.min(t.scrollHeight, 240)}px`; }
  }, [draft]);

  const current = providers.find((p) => p.id === provider);
  const providerName = current?.name ?? provider;
  // A pick that is gone (removed, or of another provider) falls back to automatic.
  const credential = current?.credentials?.some((c) => c.id === subs[provider]) ? subs[provider] : "";
  const autoSub = current?.credentials?.find((c) => c.automatic);

  const run = async (history: Turn[]) => {
    stick.current = true;
    setEditing(null); setError(null); setLive(true);
    setTurns([...history, { role: "assistant", content: "" }]);
    const started = Date.now();
    const update = (f: (t: Turn) => Turn) => setTurns((ts) => [...ts.slice(0, -1), f(ts[ts.length - 1])]);
    const onEvent = new Channel<Event>();
    onEvent.onmessage = (e) => {
      if (e.type === "reset") update((t) => ({ ...t, content: "", thinking: undefined, thoughtMs: undefined }));
      else if (e.type === "thinking") update((t) => ({ ...t, thinking: (t.thinking ?? "") + e.delta }));
      else update((t) => ({ ...t, content: t.content + e.delta,
        thoughtMs: t.thinking && t.thoughtMs == null ? Date.now() - started : t.thoughtMs }));
    };
    try {
      const done = await invoke<Done>("chat", {
        request: { provider, model, system, thinking, mcp: mcpProvider ? mcpOn : [], skills_off: skillsOff, credential: current?.subscription && credential ? credential : null, messages: history.map(({ role, content }) => ({ role, content })) },
        onEvent,
      });
      const meta = [model, done.credential && `via ${done.credential}`, done.cost_usd != null && `$${done.cost_usd.toFixed(4)}`]
        .filter(Boolean).join(" · ");
      update((t) => ({ ...t, meta }));
    } catch (e) {
      setError(String(e));
      // keep whatever streamed before a stop; drop an empty reply
      setTurns((ts) => ts[ts.length - 1].content ? ts : ts.slice(0, -1));
    } finally {
      setLive(false);
      input.current?.focus();
    }
  };

  const send = () => {
    if (!draft.trim() || !model || live) return;
    run([...turns, { role: "user", content: draft }]);
    setDraft("");
  };
  const stop = () => invoke("chat_stop");
  const retry = () => {
    const history = turns[turns.length - 1]?.role === "assistant" ? turns.slice(0, -1) : turns;
    if (history.length) run(history);
  };
  const open = (t: Thread | null) => {
    if (live) return;
    stick.current = true;
    setThreadId(t?.id ?? null); setTurns(t?.turns ?? []); setError(null); setNotice(null); setEditing(null); input.current?.focus();
  };
  const remove = (id: string) => {
    setThreads((ts) => { const next = ts.filter((t) => t.id !== id); persist("threads", JSON.stringify(next)); return next; });
    if (id === threadId) open(null);
  };

  const title = titleOf(turns);
  return (
    <div className="chat">
      <header className="chat-head">
        <span className="chat-title" title={title}>{title}</span>
        <button className={`ghost${system ? " on" : ""}`} title="System prompt" onClick={() => setShowSystem(!showSystem)}>
          System prompt{system && " ·"}
        </button>
        {turns.length > 0 && !live && <StartButton capability="ticket" label="Build & PR" title={`Build: ${title}`}
          onStart={async (selection) => {
            const conversation = turns.map((t) => `## ${t.role === "user" ? "Developer" : "Assistant"}\n\n${t.content}`).join("\n\n");
            const key = await invoke<string>("start_chat", { summary: title, conversation, ...selection });
            setNotice(`${key} handed to the dev team; follow it in My tickets → Running; questions and the PR land in the Inbox.`);
          }} />}
        <History threads={threads} current={threadId} disabled={live} onOpen={open} onRemove={remove} />
        <button className="ghost icon" title="New thread" disabled={live} onClick={() => open(null)}><Icon d="M8 3v10M3 8h10" /></button>
      </header>
      {showSystem && <div className="chat-system">
        <textarea rows={3} autoFocus value={system} onChange={(e) => setSystem(e.target.value)}
          placeholder="Instructions sent with every message in this thread" />
      </div>}

      <div className="chat-thread" ref={thread}
        onScroll={(e) => { const t = e.currentTarget; stick.current = t.scrollHeight - t.scrollTop - t.clientHeight < 40; }}>
        {turns.length === 0 && <div className="chat-empty">
          <h2>New thread</h2>
          <p>{providerName} · {model}{current?.subscription && ` · ${credential || (autoSub ? `automatic (${autoSub.id})` : "automatic")}`}{thinking !== "off" && ` · thinking ${thinking}`}</p>
          {current?.subscription && <p className="muted small">Runs in the agent container: repositories read-only, network only to the model’s API.</p>}
          <p className="muted small">Enter to send · Shift+Enter for a new line · Esc to stop</p>
        </div>}
        {turns.map((t, i) => t.role === "user"
          ? editing === i
            ? <EditBox key={i} text={t.content} onCancel={() => setEditing(null)}
                onSend={(text) => run([...turns.slice(0, i), { role: "user", content: text }])} />
            : <div key={i} className="chat-user" title={live ? "" : "Click to edit"} onClick={() => !live && setEditing(i)}>{t.content}</div>
          : <div key={i} className={`chat-assistant${i === turns.length - 1 ? " last" : ""}`}>
              {t.thinking && <Thinking text={t.thinking} ms={t.thoughtMs} live={live && i === turns.length - 1 && !t.content} />}
              <Markdown text={t.content} done={!(live && i === turns.length - 1)} />
              {live && i === turns.length - 1 && !t.content && !t.thinking && <span className="chat-pulse">Generating…</span>}
              {!(live && i === turns.length - 1) && <div className="chat-actions">
                <span className="muted">{t.meta}</span>
                <button className="ghost icon" title="Copy" onClick={() => navigator.clipboard.writeText(t.content)}><Icon d="M5 5h8v8H5zM3 11V3h8" /></button>
                {i === turns.length - 1 && <button className="ghost icon" title="Regenerate" onClick={retry}><Icon d="M13 8a5 5 0 1 1-1.5-3.5M13 3v2.5h-2.5" /></button>}
              </div>}
            </div>)}
        {notice && <div role="status" className="chat-notice">{notice}</div>}
        {error && <div role="alert" className="chat-error">
          <span>{error}</span>
          {!live && turns.length > 0 && <button className="ghost" onClick={retry}>Retry</button>}
        </div>}
      </div>

      <div className="chat-composer">
        <textarea ref={input} rows={1} value={draft} autoFocus
          placeholder={`Message ${model || "the model"}…`}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); send(); }
            if (e.key === "Escape" && live) stop();
          }} />
        <div className="chat-composer-bar">
          <ModelPicker providers={providers} provider={provider} model={model} onReload={loadProviders}
            onPick={(p, m) => { setProvider(p); setModel(m); input.current?.focus(); }} />
          {current?.subscription && <SubscriptionPicker subs={current.credentials ?? []} chosen={credential}
            onPick={(id) => { setSubs((s) => ({ ...s, [provider]: id })); input.current?.focus(); }} />}
          <button className={`ghost${thinking !== "off" ? " on" : ""}`} title="Thinking effort (click to change)"
            onClick={() => setThinking(LEVELS[(LEVELS.indexOf(thinking) + 1) % LEVELS.length])}>
            <Icon d="M6 13h4M6.5 11h3M8 2a4 4 0 0 0-2.5 7.1V11h5V9.1A4 4 0 0 0 8 2z" /> {thinking === "off" ? "Thinking off" : `Thinking ${thinking}`}
          </button>
          <McpPicker on={mcpProvider ? mcpOn : null} onToggle={(n) => setMcpOn((l) => l.includes(n) ? l.filter((x) => x !== n) : [...l, n])}
            onError={setError} onNotice={setNotice} />
          <SkillsPicker off={provider === "claude" ? skillsOff : null} onError={setError}
            onToggle={(id) => setSkillsOff((l) => l.includes(id) ? l.filter((x) => x !== id) : [...l, id])} />
          <span className="spacer" />
          {live
            ? <button className="chat-send stop" title="Stop (Esc)" onClick={stop}><Icon d="M4.5 4.5h7v7h-7z" fill /></button>
            : <button className="chat-send" title="Send (Enter)" disabled={!draft.trim() || !model} onClick={send}><Icon d="M8 13V3M3.5 7.5 8 3l4.5 4.5" /></button>}
        </div>
      </div>
    </div>
  );
}

function History({ threads, current, disabled, onOpen, onRemove }: {
  threads: Thread[]; current: string | null; disabled: boolean; onOpen: (t: Thread) => void; onRemove: (id: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const q = query.trim().toLowerCase();
  const hits = threads.filter((t) => !q || t.title.toLowerCase().includes(q)
    || t.turns.some((x) => x.content.toLowerCase().includes(q)));
  return (
    <span className="chat-picker">
      <button className="ghost" title="Past threads" disabled={disabled} onClick={() => setOpen(!open)}>History</button>
      {open && <>
        <div className="chat-backdrop" onClick={() => setOpen(false)} />
        <div className="chat-popover down" role="listbox">
          <input autoFocus placeholder="Search threads…" value={query} onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setOpen(false);
              if (e.key === "Enter" && hits[0]) { onOpen(hits[0]); setOpen(false); }
            }} />
          <div className="chat-popover-list">
            {!hits.length && <div className="chat-popover-hint">{q ? "No matching thread" : "No threads yet"}</div>}
            {hits.map((t) =>
              <div key={t.id} className="chat-history-row">
                <button className={t.id === current ? "on" : ""} title={t.title} onClick={() => { onOpen(t); setOpen(false); }}>
                  <span className="chat-history-title">{t.title}</span><span className="muted small">{new Date(t.at).toLocaleString([], { dateStyle: "short", timeStyle: "short" })}</span>
                </button>
                <button className="ghost icon" title="Delete thread" onClick={() => onRemove(t.id)}><Icon d="M4 4l8 8M12 4l-8 8" /></button>
              </div>)}
          </div>
        </div>
      </>}
    </span>
  );
}

function EditBox({ text, onSend, onCancel }: { text: string; onSend: (t: string) => void; onCancel: () => void }) {
  const [value, setValue] = useState(text);
  return (
    <div className="chat-user editing">
      <textarea autoFocus rows={Math.min(10, value.split("\n").length + 1)} value={value} onChange={(e) => setValue(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); if (value.trim()) onSend(value); }
          if (e.key === "Escape") onCancel();
        }} />
      <div className="chat-edit-bar">
        <span className="muted small">Sending restarts the thread from here</span>
        <button className="ghost" onClick={onCancel}>Cancel</button>
        <button className="ghost on" disabled={!value.trim()} onClick={() => onSend(value)}>Send</button>
      </div>
    </div>
  );
}

function Thinking({ text, ms, live }: { text: string; ms?: number; live: boolean }) {
  const [open, setOpen] = useState<boolean | null>(null);
  const shown = open ?? live;
  return (
    <div className="chat-thinking">
      <button className="ghost" onClick={() => setOpen(!shown)}>
        <span className={`chev${shown ? " open" : ""}`}>›</span>
        {live ? <span className="chat-pulse">Thinking…</span> : ms != null ? `Thought for ${Math.max(1, Math.round(ms / 1000))}s` : "Thought"}
      </button>
      {shown && <div className="chat-thinking-body">{text}</div>}
    </div>
  );
}

function ModelPicker({ providers, provider, model, onPick, onReload }: {
  providers: Provider[]; provider: string; model: string; onPick: (p: string, m: string) => void; onReload: () => void;
}) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const q = query.trim().toLowerCase();
  const pick = (p: string, m: string) => { onPick(p, m); setOpen(false); setQuery(""); };
  const name = providers.find((p) => p.id === provider)?.name.replace(/ \(.*\)$/, "") ?? provider;
  return (
    <span className="chat-picker">
      <button className="ghost" title="Change model" onClick={() => setOpen(!open)}>{name} · {model || "pick a model"} <span className="chev down">›</span></button>
      {open && <>
        <div className="chat-backdrop" onClick={() => setOpen(false)} />
        <div className="chat-popover" role="listbox">
          <input autoFocus placeholder="Search or type a model ID…" value={query} onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setOpen(false);
              if (e.key === "Enter" && q) {
                const hit = providers.filter((p) => p.configured).flatMap((p) => p.models.filter((m) => m.toLowerCase().includes(q)).map((m) => [p.id, m]))[0];
                pick(...((hit ?? [provider, query.trim()]) as [string, string]));
              }
            }} />
          <div className="chat-popover-list">
            {providers.map((p) => {
              const models = p.models.filter((m) => m.toLowerCase().includes(q));
              const custom = p.configured && q && !p.models.some((m) => m.toLowerCase() === q);
              if (q && !models.length && !custom) return null;
              return (
                <Fragment key={p.id}>
                  <div className="chat-popover-group">{p.name}</div>
                  {!p.configured && <div className="chat-popover-hint">{p.subscription ? "Add one in Subscriptions" : p.key ? `Add ${p.key} in Settings → Secrets` : "Not running"}</div>}
                  {p.configured && models.map((m) =>
                    <button key={m} className={p.id === provider && m === model ? "on" : ""} onClick={() => pick(p.id, m)}>{m}</button>)}
                  {custom && <button onClick={() => pick(p.id, query.trim())}>Use “{query.trim()}”</button>}
                </Fragment>
              );
            })}
          </div>
          <button className="chat-popover-foot" onClick={onReload}>Reload providers</button>
        </div>
      </>}
    </span>
  );
}

/// Which subscription replies run on: Automatic (reserved-for-you first, then the pool, switching on
/// quota) or one chosen login, also when it is out of quota.
function SubscriptionPicker({ subs, chosen, onPick }: { subs: Sub[]; chosen: string; onPick: (id: string) => void }) {
  const [open, setOpen] = useState(false);
  const auto = subs.find((c) => c.automatic);
  const pick = (id: string) => { onPick(id); setOpen(false); };
  return (
    <span className="chat-picker">
      <button className={`ghost${chosen ? " on" : ""}`} title="Subscription the reply runs on" onClick={() => setOpen(!open)}>
        {chosen || "Automatic"} <span className="chev down">›</span>
      </button>
      {open && <>
        <div className="chat-backdrop" onClick={() => setOpen(false)} />
        <div className="chat-popover" role="listbox" onKeyDown={(e) => e.key === "Escape" && setOpen(false)}>
          <div className="chat-popover-list">
            <div className="chat-popover-group">Subscription</div>
            <button className={chosen ? "" : "on"} onClick={() => pick("")}>
              Automatic{auto ? ` (now ${auto.id})` : ""} <span className="muted small">switches on quota</span>
            </button>
            {subs.map((c) =>
              <button key={c.id} className={c.id === chosen ? "on" : ""} onClick={() => pick(c.id)}>
                {subLabel(c)} <span className="muted small">5h {pct(c.five_hour)} · 7d {pct(c.seven_day)}</span>
              </button>)}
            {!subs.length && <div className="chat-popover-hint">Add one in Subscriptions</div>}
          </div>
        </div>
      </>}
    </span>
  );
}

interface Skill { id: string; source: string; description: string }

/// Skills the chat loads (Claude only): dat's own `skills/` and each profile repo's `.claude/skills`.
function SkillsPicker({ off, onToggle, onError }: { off: string[] | null; onToggle: (id: string) => void; onError: (e: string) => void }) {
  const [open, setOpen] = useState(false);
  const [skills, setSkills] = useState<Skill[] | null>(null);
  useEffect(() => { invoke<Skill[]>("chat_skills").then(setSkills).catch((e) => onError(String(e))); }, [open]);
  const on = off === null ? 0 : (skills ?? []).filter((s) => !off.includes(s.id)).length;
  return (
    <span className="chat-picker">
      <button className={`ghost${on ? " on" : ""}`} title="Skills" onClick={() => setOpen(!open)}>Skills{on > 0 && ` · ${on}`}</button>
      {open && <>
        <div className="chat-backdrop" onClick={() => setOpen(false)} />
        <div className="chat-popover" role="dialog">
          <div className="chat-popover-list">
            {!skills && <div className="chat-popover-hint">Checking…</div>}
            {skills && !skills.length && <div className="chat-popover-hint">No skills yet: add skills/&lt;name&gt;/SKILL.md, or .claude/skills in a profile repository</div>}
            {off === null && !!skills?.length && <div className="chat-popover-hint">Skills need a Claude model</div>}
            {skills?.map((s, i) => <Fragment key={s.id}>
              {s.source !== skills[i - 1]?.source && <div className="chat-popover-group">{s.source === "dat" ? "dat" : `${s.source} repository`}</div>}
              <label className="chat-history-row" title={s.description}>
                {off !== null && <input type="checkbox" checked={!off.includes(s.id)} onChange={() => onToggle(s.id)} />}
                <span className="chat-history-title">{s.id.split(":").pop()}</span>
                <span className="muted small">{s.description}</span>
              </label>
            </Fragment>)}
          </div>
        </div>
      </>}
    </span>
  );
}

type McpStatus = { servers: Record<string, string>; restart_pending: boolean };
interface McpTool { name: string; description: string; read_only_hint: boolean | null; listed: boolean; asserted_read_only: boolean }

/// MCP servers of the active profile: state, log in, add, choose tools, use in this chat (Claude and Codex subscriptions).
function McpPicker({ on, onToggle, onError, onNotice }: {
  on: string[] | null; onToggle: (name: string) => void; onError: (e: string) => void; onNotice: (n: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [mcp, setMcp] = useState<McpStatus | null>(null);
  const [form, setForm] = useState<{ name: string; url: string; auth: string; token: string } | null>(null);
  const [picking, setPicking] = useState<{ server: string; tools: McpTool[]; chosen: Record<string, boolean> } | null>(null);
  const [busy, setBusy] = useState(false);
  const [loginUrl, setLoginUrl] = useState<string | null>(null);
  const load = () => invoke<McpStatus>("mcp_status").then(setMcp).catch((e) => onError(String(e)));
  useEffect(() => { if (open) load(); }, [open]);
  const act = async (f: () => Promise<void>) => {
    setBusy(true);
    try { await f(); } catch (e) { onError(String(e)); } finally { setBusy(false); load(); }
  };
  const login = (server: string) => act(async () => {
    try { if (await mcpLogin(server, setLoginUrl)) onNotice(`${server}: logged in.`); }
    finally { setLoginUrl(null); }
  });
  const add = () => form && act(async () => {
    await invoke("mcp_add", { ...form });
    onNotice(`${form.name}: added.${form.auth === "oauth" ? " Log in from the MCP menu," : ""} then choose its tools.`);
    setForm(null);
  });
  const pickTools = (server: string) => act(async () => {
    const tools = await invoke<McpTool[]>("mcp_tools", { server });
    // Chosen = listed now; the asserted-read-only marker is kept for those, new unhinted ones need a tick of their own.
    setPicking({ server, tools, chosen: Object.fromEntries(tools.map((t) => [t.name, t.listed])) });
  });
  // Every change saves at once: ticking a box is the choice.
  const saveTools = (chosen: Record<string, boolean>) => picking && act(async () => {
    setPicking({ ...picking, chosen });
    const names = picking.tools.filter((t) => chosen[t.name])
      .map((t) => (t.read_only_hint === true ? t.name : `!${t.name}`));
    await invoke("mcp_allow", { server: picking.server, tools: names });
    onNotice(`${picking.server}: ${names.length} tool${names.length === 1 ? "" : "s"} available.`);
  });
  const set = (k: string, v: string) => setForm((f) => f && { ...f, [k]: v });
  const servers = Object.entries(mcp?.servers ?? {});
  const used = on?.filter((n) => mcp?.servers[n] !== undefined).length ?? 0;
  return (
    <span className="chat-picker">
      <button className={`ghost${used ? " on" : ""}`} title="MCP servers" onClick={() => setOpen(!open)}>MCP{used > 0 && ` · ${used}`}</button>
      {open && <>
        <div className="chat-backdrop" onClick={() => setOpen(false)} />
        <div className="chat-popover" role="dialog">
          {picking ? <>
            <div className="chat-popover-group">{picking.server} tools
              <button className="ghost" disabled={busy} onClick={() => saveTools(Object.fromEntries(picking.tools.map((t) => [t.name, t.read_only_hint === true])))}>All read-only</button>
            </div>
            <div className="chat-popover-list">
              {!picking.tools.length && <div className="chat-popover-hint">The server offers no tools</div>}
              {picking.tools.map((t) => {
                const blocked = t.read_only_hint === false;
                return <label key={t.name} className="chat-history-row" title={t.description}>
                  <input type="checkbox" disabled={blocked || busy} checked={!!picking.chosen[t.name]}
                    onChange={() => saveTools({ ...picking.chosen, [t.name]: !picking.chosen[t.name] })} />
                  <span className="chat-history-title">{t.name}</span>
                  <span className="muted small">{blocked ? "writes" : t.read_only_hint ? "read-only" : "unverified"}</span>
                </label>;
              })}
            </div>
            <div className="chat-edit-bar">
              <span className="muted small">Unverified = server does not say it is read-only</span>
              <button className="ghost on" onClick={() => setPicking(null)}>Done</button>
            </div>
          </> : <>
            <div className="chat-popover-list">
              {!mcp && <div className="chat-popover-hint">Checking…</div>}
              {mcp && !servers.length && <div className="chat-popover-hint">No MCP servers yet</div>}
              {on === null && servers.length > 0 && <div className="chat-popover-hint">Chat tools need a Claude or Codex subscription</div>}
              {servers.map(([name, state]) => <div key={name} className="chat-history-row">
                {on !== null && <input type="checkbox" disabled={state !== "ok"} checked={on.includes(name)} title="Use in this chat" onChange={() => onToggle(name)} />}
                <span className="chat-history-title">{name}</span>
                {state === "needs_login" ? <button disabled={busy} onClick={() => login(name)}>Log in</button>
                  : state === "ok" ? <button disabled={busy} onClick={() => pickTools(name)}>Tools…</button>
                  : <span className="muted small" title={state}>{state.replace(/^down:\s*/, "")}</span>}
              </div>)}
              <LoginUrl url={loginUrl} />
            </div>
            {form ? <div className="chat-system">
              <input autoFocus placeholder="name (letters, digits, -)" value={form.name} onChange={(e) => set("name", e.target.value)} />
              <input placeholder="https://host/mcp" value={form.url} onChange={(e) => set("url", e.target.value)} />
              <select value={form.auth} onChange={(e) => set("auth", e.target.value)}>
                <option value="none">No auth</option><option value="bearer">Bearer token</option><option value="oauth">OAuth login</option>
              </select>
              {form.auth === "bearer" && <input type="password" placeholder="token" value={form.token} onChange={(e) => set("token", e.target.value)} />}
              <div className="chat-edit-bar">
                <button className="ghost" onClick={() => setForm(null)}>Cancel</button>
                <button className="ghost on" disabled={busy || !form.name || !form.url} onClick={add}>Add</button>
              </div>
            </div> : <button className="chat-popover-foot" onClick={() => setForm({ name: "", url: "", auth: "none", token: "" })}>Add server…</button>}
          </>}
        </div>
      </>}
    </span>
  );
}

function Markdown({ text, done = true }: { text: string; done?: boolean }) {
  return <>{blocks(text).map((b, i) => {
    switch (b.kind) {
      case "code": return <CodeBlock key={i} lang={b.lang} text={b.text} done={done} />;
      case "h": { const H = `h${Math.min(b.level + 2, 6)}` as "h3"; return <H key={i}><Inl text={b.text} /></H>; }
      case "ul": return <ul key={i}>{b.items.map((x, j) => <li key={j}><Inl text={x} /></li>)}</ul>;
      case "ol": return <ol key={i}>{b.items.map((x, j) => <li key={j}><Inl text={x} /></li>)}</ol>;
      case "quote": return <blockquote key={i}><Inl text={b.text} /></blockquote>;
      case "hr": return <hr key={i} />;
      case "table": return <table key={i} className="chat-table"><thead><tr>{b.head.map((c, j) => <th key={j}><Inl text={c} /></th>)}</tr></thead>
        <tbody>{b.rows.map((r, j) => <tr key={j}>{r.map((c, k) => <td key={k}><Inl text={c} /></td>)}</tr>)}</tbody></table>;
      default: return <p key={i}><Inl text={b.text} /></p>;
    }
  })}</>;
}

function Inl({ text }: { text: string }) {
  return <>{inline(text).map((x, i) => {
    switch (x.t) {
      case "code": return <Code key={i} text={x.text} />;
      case "b": return <strong key={i}>{x.text}</strong>;
      case "i": return <em key={i}>{x.text}</em>;
      case "a": return <a key={i} href={x.href} onClick={(e) => { e.preventDefault(); openUrl(x.href); }}>{x.text}</a>;
      default: return <Fragment key={i}>{x.text}</Fragment>;
    }
  })}</>;
}

/// A file the model proposed, written by dat on the user's click: ```dat-config:<file> (a personal settings
/// file; dat validates it and keeps the old one on error) or ```dat-skill:<name> (the team's skills/ folder).
function proposal(lang: string, content: string) {
  const [kind, name] = [lang.slice(0, lang.indexOf(":")), lang.slice(lang.indexOf(":") + 1)];
  if (kind === "dat-config") return { head: `Settings: ${name}`, button: "Apply", done: "Applied", title: `Replace your personal ${name} with this`,
    confirm: `Replace your personal ${name} with this content?`, action: "overlay", input: { file: name, content } };
  if (kind === "dat-skill") return { head: `Skill: ${name}`, button: "Save skill", done: "Saved", title: `Save as skills/${name}/SKILL.md, shared with the team`,
    confirm: `Save skill ${name} to skills/${name}/SKILL.md? It replaces one of that name and is shared with the team once committed.`,
    action: "skill", input: { name, content } };
}

function CodeBlock({ lang, text, done = true }: { lang: string; text: string; done?: boolean }) {
  const [copied, setCopied] = useState(false);
  const [result, setResult] = useState("");
  const p = done ? proposal(lang, text) : undefined;
  return (
    <div className="chat-code">
      <div className="chat-code-head">
        <span>{p ? p.head : lang || "text"}</span>
        {p && <button className="ghost" title={result || p.title} disabled={result === p.done}
          onClick={() => confirm(p.confirm) && invoke("settings_action", { action: p.action, input: p.input })
            .then(() => setResult(p.done)).catch((e) => setResult(String(e)))}>{result === p.done ? p.done : p.button}</button>}
        <button className="ghost" onClick={() => { navigator.clipboard.writeText(text); setCopied(true); setTimeout(() => setCopied(false), 1200); }}>
          {copied ? "Copied" : "Copy"}
        </button>
      </div>
      <pre><Code text={text} lang={lang} /></pre>
      {p && result && result !== p.done && <p className="error small">{result}</p>}
    </div>
  );
}

function Icon({ d, fill }: { d: string; fill?: boolean }) {
  return <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true" fill={fill ? "currentColor" : "none"}
    stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round"><path d={d} /></svg>;
}
