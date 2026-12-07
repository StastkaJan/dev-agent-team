import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { LoginUrl, mcpLogin } from "./util";

type McpStatus = { servers: Record<string, string>; restart_pending: boolean };
interface McpTool { name: string; description: string; read_only_hint: boolean | null; listed: boolean; asserted_read_only: boolean }

/// MCP servers of the active profile: state, log in, add, choose tools, use in this chat (Claude and Codex subscriptions).
/// Lives in the Chat header (it used to be a Settings card too); pipeline agents use the same servers.
export default function McpServers({ on, onToggle, onError, onNotice }: {
  on: string[] | null; onToggle: (name: string) => void; onError: (e: string) => void; onNotice: (n: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [mcp, setMcp] = useState<McpStatus | null>(null);
  const [form, setForm] = useState<{ name: string; url: string; auth: string; token: string } | null>(null);
  const [picking, setPicking] = useState<{ server: string; tools: McpTool[]; chosen: Record<string, boolean> } | null>(null);
  const [busy, setBusy] = useState(false);
  const [loginUrl, setLoginUrl] = useState<string | null>(null);
  // Config problems the setup check finds (a role naming an unknown server/tool): shown here.
  const [problems, setProblems] = useState<{ name: string; detail: string }[]>([]);
  const load = () => {
    invoke<McpStatus>("mcp_status").then(setMcp).catch((e) => onError(String(e)));
    invoke<{ name: string; ok: boolean; detail: string }[]>("settings_action", { action: "doctor", input: {} })
      .then((rows) => setProblems(rows.filter((r) => r.name.startsWith("MCP ") && !r.ok))).catch(() => setProblems([]));
  };
  // Loaded at mount too: the header button shows the count.
  useEffect(() => { load(); }, [open]);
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
    onNotice(`${form.name}: added.${form.auth === "oauth" ? " Log in from MCP servers," : ""} then choose its tools.`);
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
  const needLogin = servers.filter(([, s]) => s === "needs_login").length;
  const down = servers.filter(([, s]) => s !== "ok" && s !== "needs_login").length;
  const label = [`${servers.length} server${servers.length === 1 ? "" : "s"}`, used > 0 && `${used} in use`,
    needLogin > 0 && `${needLogin} needs login`, down > 0 && `${down} down`].filter(Boolean).join(" · ");
  return (
    <span className="chat-picker">
      <button className={`ghost${used ? " on" : ""}`} aria-expanded={open} onClick={() => setOpen(!open)}>
        MCP servers{mcp && <span className={needLogin || down ? "" : "muted"}> · {label}</span>}</button>
      {open && <>
        <div className="chat-backdrop" onClick={() => setOpen(false)} />
        <div className="chat-popover down" role="dialog" aria-label="MCP servers">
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
              {mcp?.restart_pending && <div className="chat-popover-hint">Restart pending (new image).</div>}
              <div className="chat-popover-hint">Used by this chat and by agents in runs.</div>
              {problems.map((p) => <div key={p.name} className="error small">{p.name}: {p.detail}</div>)}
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
