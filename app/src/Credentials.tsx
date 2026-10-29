import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { Cred } from "./types";
import { ago, time, until } from "./util";

const pct = (v: number | null) => (v == null ? "?" : `${Math.round(v * 100)}%`);
/// A window whose reset time has passed is empty again.
const windowNow = (v: number | null, reset: number | null) =>
  reset != null && reset <= Date.now() / 1000 ? 0 : v;
/// Subscription id ⇄ its .env key (same mapping as config.rs token_key / token_id): Claude
/// logins are CLAUDE_TOKEN_<ID>, Codex ones (scripts/credentials-add.sh --codex) CODEX_TOKEN_<ID>.
const PREFIXES = ["CLAUDE_TOKEN_", "CODEX_TOKEN_"];
const isTokenKey = (key: string) => PREFIXES.some((p) => key.startsWith(p));
const idOf = (key: string) => key.slice(key.indexOf("_TOKEN_") + "_TOKEN_".length).toLowerCase().replace(/_/g, "-");

/// Claude subscriptions: live quota per credential, plus add / replace token / remove.
export default function Credentials({ creds }: { creds: Cred[] }) {
  // .env keys of the configured tokens.
  const [tokens, setTokens] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState(false);
  const [editing, setEditing] = useState<string | null>(null);
  const [value, setValue] = useState("");
  const [newId, setNewId] = useState("");
  const [newToken, setNewToken] = useState("");
  const [refreshing, setRefreshing] = useState(false);
  const refreshingRef = useRef(false);

  const loadTokens = useCallback(() =>
    invoke<{ secrets: { key: string; configured: boolean }[] }>("settings")
      .then((d) => setTokens(d.secrets.filter((s) => isTokenKey(s.key) && s.configured).map((s) => s.key)))
      .catch((e) => setError(String(e))), []);
  useEffect(() => { loadTokens(); }, [loadTokens]);

  const refresh = useCallback(async () => {
    if (refreshingRef.current) return;
    refreshingRef.current = true;
    setRefreshing(true);
    try { await invoke("refresh_creds"); setError(null); }
    catch (e) { setError(String(e)); }
    finally { refreshingRef.current = false; setRefreshing(false); }
  }, []);

  const save = async (id: string, token: string, message: string) => {
    setBusy(true); setError(null); setNotice("");
    try {
      await invoke("settings_action", { action: "secret", input: { key: keyOf(id), value: token } });
      setEditing(null); setValue(""); setNewId(""); setNewToken("");
      setNotice(message);
      await loadTokens();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };

  const keyOf = (id: string) => tokens.find((k) => idOf(k) === id) ?? `CLAUDE_TOKEN_${id.toUpperCase().replace(/-/g, "_")}`;
  const validId = /^[a-z0-9][a-z0-9-]*$/.test(newId);
  const ids = [...new Set([...creds.map((c) => c.id), ...tokens.map(idOf)])].sort();
  return (
    <>
      <div className="toolbar">
        <span className="muted">Claude subscriptions the team runs on. Quota is updated by every agent run; “Refresh now” re-reads it with one tiny Haiku call per subscription.</span>
        <button disabled={refreshing} onClick={refresh}>{refreshing ? "Refreshing…" : "Refresh now"}</button>
      </div>
      {error && <div role="alert" className="error">{error}</div>}
      {notice && <p role="status" className="settings-notice">{notice}</p>}
      <table>
        <thead>
          <tr><th>Subscription</th><th>State</th><th>5-hour window</th><th>Weekly window</th><th>Read</th><th>Token</th></tr>
        </thead>
        <tbody>
          {ids.length === 0 && <tr><td colSpan={6} className="muted">No subscriptions yet. Add one below.</td></tr>}
          {ids.map((id) => {
            const c = creds.find((x) => x.id === id);
            const hasToken = tokens.some((k) => idOf(k) === id);
            const codex = keyOf(id).startsWith("CODEX_TOKEN_");
            return (
              <tr key={id}>
                <td>{id}{codex && <span className="muted"> (Codex)</span>}</td>
                <td>
                  {c ? <span className={`state s-${c.state}`}>{c.state}</span> : <span className="muted">new</span>}
                  {c?.until && c.state !== "available" && <div className="muted">until {time(c.until)}</div>}
                </td>
                <td>{c && <Window v={windowNow(c.five_hour, c.five_hour_reset)} reset={c.five_hour_reset} />}</td>
                <td>{c && <Window v={windowNow(c.seven_day, c.seven_day_reset)} reset={c.seven_day_reset} />}</td>
                <td className={c?.observed_at && Date.now() / 1000 - c.observed_at > 3600 ? "stale" : ""}>
                  {c?.observed_at ? ago(c.observed_at) : "never"}
                </td>
                <td className="nowrap">
                  {editing === id ? <>
                    <input type="password" autoComplete="new-password" autoFocus aria-label={`New token for ${id}`} placeholder="sk-ant-…"
                      value={value} onChange={(e) => setValue(e.target.value)} />{" "}
                    <button disabled={busy || !value} onClick={() => save(id, value, `Token for ${id} saved.`)}>Save</button>{" "}
                    <button disabled={busy} onClick={() => { setEditing(null); setValue(""); }}>Cancel</button>
                  </> : <>
                    {!hasToken && <span className="muted">no token </span>}
                    <button disabled={busy} onClick={() => { setEditing(id); setValue(""); }}>{hasToken ? "Replace" : "Set"}</button>{" "}
                    {hasToken && <button disabled={busy} onClick={() => save(id, "", `Subscription ${id} removed.`)}>Remove</button>}
                  </>}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
      <section className="card">
        <h3>Add subscription</h3>
        <div className="actions add-sub">
          <input placeholder="Name, e.g. work" value={newId} onChange={(e) => setNewId(e.target.value.toLowerCase())} />
          <input type="password" autoComplete="new-password" placeholder="Token (sk-ant-oat… or sk-ant-api…)" value={newToken} onChange={(e) => setNewToken(e.target.value)} />
          <button className="primary" disabled={busy || !validId || !newToken || ids.includes(newId)}
            onClick={() => save(newId, newToken, `Subscription ${newId} added.`)}>Add</button>
        </div>
        <p className="muted small">
          Get a subscription token with <code>claude setup-token</code> (or <code>scripts/credentials-add.sh {newId || "<name>"}</code>).
          API keys work too. Tokens are saved in the app’s private .env file and are never shown again.
          {newId && !validId && <span className="error"> Use lowercase letters, digits and dashes.</span>}
          {ids.includes(newId) && <span className="error"> {newId} exists; use Replace.</span>}
        </p>
      </section>
    </>
  );
}

function Window({ v, reset }: { v: number | null; reset: number | null }) {
  return (
    <div>
      <Meter v={v} />
      <div className="muted small">{reset ? `resets in ${until(reset)}` : ""}</div>
    </div>
  );
}

function Meter({ v }: { v: number | null }) {
  const w = Math.min(100, Math.round((v ?? 0) * 100));
  return (
    <span className="meter-row">
      <span className="meter"><span style={{ width: `${w}%` }} className={w >= 90 ? "hot" : ""} /></span>
      <b>{pct(v)}</b>
    </span>
  );
}
