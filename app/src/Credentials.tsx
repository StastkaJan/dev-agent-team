import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { Cred } from "./types";
import { Modal, SecretInput, ago, time, until } from "./util";
import QuotaChart, { type QuotaSample } from "./QuotaChart";

const pct = (v: number | null) => (v == null ? "?" : `${Math.round(v * 100)}%`);
/// A window whose reset time has passed is empty again.
const windowNow = (v: number | null, reset: number | null) =>
  reset != null && reset <= Date.now() / 1000 ? 0 : v;
/// Subscription id ⇄ its .env key (same mapping as config.rs token_key / token_id): Claude
/// logins are CLAUDE_TOKEN_<ID>, Codex ones (scripts/credentials-add.sh --codex) CODEX_TOKEN_<ID>.
const PREFIXES = ["CLAUDE_TOKEN_", "CODEX_TOKEN_"];
const isTokenKey = (key: string) => PREFIXES.some((p) => key.startsWith(p));
const idOf = (key: string) => key.slice(key.indexOf("_TOKEN_") + "_TOKEN_".length).toLowerCase().replace(/_/g, "-");

/// Per kind: name, .env prefix, token placeholder, how to get one.
const KINDS = {
  claude: { name: "Claude", prefix: "CLAUDE_TOKEN_", placeholder: "sk-ant-api… or sk-ant-oat…" },
  codex: { name: "Codex", prefix: "CODEX_TOKEN_", placeholder: "sk-… or codex-chatgpt:…" },
} as const;
type Kind = keyof typeof KINDS;

/// Claude and Codex (ChatGPT) subscriptions: live quota per credential, plus add / replace token / remove.
export default function Credentials({ creds }: { creds: Cred[] }) {
  // .env keys of the configured tokens.
  const [tokens, setTokens] = useState<string[]>([]);
  // config/credentials.yaml per credential: kind, job limit, reserve.
  const [limits, setLimits] = useState<Record<string, { kind: string; max_concurrent: number; reserve_for_human: boolean }>>({});
  // The open dialog: add a credential, replace one's token, or confirm deleting it.
  const [dialog, setDialog] = useState<{ type: "add" } | { type: "token" | "delete"; id: string } | null>(null);
  const [samples, setSamples] = useState<QuotaSample[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState(false);
  const [value, setValue] = useState("");
  const [newId, setNewId] = useState("");
  const [newToken, setNewToken] = useState("");
  const [newKind, setNewKind] = useState<Kind>("claude");
  const [refreshing, setRefreshing] = useState(false);
  const refreshingRef = useRef(false);

  const loadTokens = useCallback(() =>
    invoke<{ secrets: { key: string; configured: boolean }[]; credentials?: { id: string; kind: string; max_concurrent: number; reserve_for_human: boolean }[] }>("settings")
      .then((d) => {
        setTokens(d.secrets.filter((s) => isTokenKey(s.key) && s.configured).map((s) => s.key));
        setLimits(Object.fromEntries((d.credentials ?? []).map((c) => [c.id, c])));
      })
      .catch((e) => setError(String(e))), []);
  useEffect(() => { loadTokens(); }, [loadTokens]);
  // The last 24 h of quota readings (ui.md › Settings → Subscriptions: quota chart per credential).
  useEffect(() => {
    invoke<QuotaSample[]>("quota_series", { since: Math.floor(Date.now() / 1000) - 86400 }).then(setSamples).catch(() => setSamples([]));
  }, [creds]);

  const refresh = useCallback(async () => {
    if (refreshingRef.current) return;
    refreshingRef.current = true;
    setRefreshing(true);
    try { await invoke("refresh_creds"); setError(null); }
    catch (e) { setError(String(e)); }
    finally { refreshingRef.current = false; setRefreshing(false); }
  }, []);

  const save = async (id: string, token: string, message: string, kind?: Kind) => {
    setBusy(true); setError(null); setNotice("");
    try {
      await invoke("settings_action", { action: "secret", input: { key: keyOf(id, kind), value: token } });
      close();
      setNotice(message);
      await loadTokens();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };

  const close = () => { setDialog(null); setValue(""); setNewId(""); setNewToken(""); setNewKind("claude"); setError(null); };
  const open = (d: NonNullable<typeof dialog>) => { close(); setDialog(d); };
  // Settings › Subscriptions › Delete (credential-remove): pool entry and token both go.
  const remove = async (id: string) => {
    setBusy(true); setError(null); setNotice("");
    try {
      await invoke("settings_action", { action: "credential-remove", input: { id } });
      close(); setNotice(`Subscription ${id} deleted.`);
      await loadTokens();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };
  const keyOf = (id: string, kind: Kind = "claude") =>
    tokens.find((k) => idOf(k) === id) ?? `${KINDS[kind].prefix}${id.toUpperCase().replace(/-/g, "_")}`;
  const kindOf = (id: string): Kind => (keyOf(id).startsWith(KINDS.codex.prefix) ? "codex" : "claude");
  const validId = /^[a-z0-9][a-z0-9-]*$/.test(newId);
  const ids = [...new Set([...creds.map((c) => c.id), ...tokens.map(idOf)])].sort();
  const now = Math.floor(Date.now() / 1000);
  return (
    <>
      {error && !dialog && <div role="alert" className="error">{error}</div>}
      {notice && <p role="status" className="settings-notice">{notice}</p>}
      <table>
        <thead>
          <tr><th>Credential</th><th>Kind</th><th>5-hour window</th><th>7-day window</th><th>Jobs</th><th>Status</th><th></th></tr>
        </thead>
        <tbody>
          {ids.length === 0 && <tr><td colSpan={7} className="muted">No model login yet. Add an API key or a subscription below.</td></tr>}
          {ids.map((id) => {
            const c = creds.find((x) => x.id === id);
            const hasToken = tokens.some((k) => idOf(k) === id);
            const kind = KINDS[kindOf(id)];
            const l = limits[id];
            const state = c?.state ?? "new";
            const tone = state === "available" ? "ok" : state === "saturating" ? "wt" : ["exhausted", "invalid"].includes(state) ? "er" : "";
            return (
              <tr key={id}>
                <td>{id}{l?.reserve_for_human && <div className="small muted">reserve_for_human</div>}</td>
                <td><span className="nowrap">{kind.name} {l?.kind === "api_key" ? "API key" : "subscription"}</span></td>
                <td>{c ? <Window v={windowNow(c.five_hour, c.five_hour_reset)} reset={c.five_hour_reset} /> : <span className="muted">—</span>}</td>
                <td>{c ? <Window v={windowNow(c.seven_day, c.seven_day_reset)} reset={c.seven_day_reset} /> : <span className="muted">—</span>}</td>
                <td className="nowrap" title="Jobs at once (max_concurrent); jobs in use aren't recorded per credential">{l ? `max ${l.max_concurrent}` : <span className="muted">—</span>}</td>
                <td className="nowrap" title={`Quota read ${c?.observed_at ? ago(c.observed_at) : "never"}`}>
                  <span className={`chip ${tone}`}>{state}{c?.until && state !== "available" ? ` · until ${time(c.until)}` : ""}</span>
                  {c?.observed_at && now - c.observed_at > 3600 && <span className="small muted"> read {ago(c.observed_at)}</span>}
                </td>
                <td className="right nowrap">
                  <button className={state === "invalid" || !hasToken ? "primary" : ""} disabled={busy} aria-label={`${hasToken ? "Replace token of" : "Set token for"} ${id}`}
                    onClick={() => open({ type: "token", id })}>{state === "invalid" ? "Re-login" : hasToken ? "Edit" : "Set token"}</button>{" "}
                  {(hasToken || l) && <button disabled={busy} aria-label={`Delete ${id}`} onClick={() => open({ type: "delete", id })}>Delete</button>}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
      <div className="small muted">Selection: the run’s sticky credential → the one with most free slots → reserve. None usable ⇒ the run waits for quota. Refresh re-reads every quota (one tiny Haiku call per Claude subscription, the ChatGPT usage endpoint for Codex); every agent run updates it too.</div>
      <div className="settings-row"><button className="primary" onClick={() => open({ type: "add" })}>Add credential</button>
        <button disabled={refreshing} onClick={refresh}>{refreshing ? "Refreshing…" : "Refresh quotas"}</button></div>
      {dialog?.type === "add" && <Modal title="Add credential" onClose={close}>
        <label>Kind<select value={newKind} onChange={(e) => setNewKind(e.target.value as Kind)}>
          <option value="claude">Claude</option>
          <option value="codex">Codex (ChatGPT)</option>
        </select></label>
        <label>Name<input placeholder="e.g. work" value={newId} onChange={(e) => setNewId(e.target.value.toLowerCase())} /></label>
        <SecretInput label="API key or token" value={newToken} onChange={setNewToken} placeholder={KINDS[newKind].placeholder} />
        <p className="muted small">
          {newKind === "claude"
            ? <>Paste an API key from platform.claude.com/settings/keys, and set a monthly spend limit there: dat has no cost limit yet.
              To use your own Claude plan instead, paste the token from <code>claude setup-token</code> (or
              run <code>scripts/credentials-add.sh {newId || "<name>"}</code>), if Anthropic’s terms allow your use.</>
            : <>Paste an API key from platform.openai.com/api-keys, and set a budget there: dat has no cost limit yet. To use your own ChatGPT plan
              instead, run <code>scripts/credentials-add.sh --codex {newId || "<name>"}</code>: a login made just for the team, not the one your
              own <code>codex</code> uses (each refreshes it and logs the other out).</>} Tokens are saved in the app’s private .env file and are never shown again.
          {newId && !validId && <span className="error"> Use lowercase letters, digits and dashes.</span>}
          {ids.includes(newId) && <span className="error"> {newId} exists; use its Edit.</span>}
        </p>
        {error && <div role="alert" className="error">{error}</div>}
        <div className="dialog-actions">
          <button onClick={close}>Cancel</button>
          <button className="primary" disabled={busy || !validId || !newToken || ids.includes(newId)}
            onClick={() => save(newId, newToken, `${newId} added.`, newKind)}>Add</button>
        </div>
      </Modal>}
      {dialog?.type === "token" && <Modal title={`Token for ${dialog.id}`} onClose={close}>
        <SecretInput label="New token" value={value} onChange={setValue} placeholder={KINDS[kindOf(dialog.id)].placeholder} />
        <p className="muted small">Replaces the saved token; jobs started after this use the new one.</p>
        {error && <div role="alert" className="error">{error}</div>}
        <div className="dialog-actions">
          <button onClick={close}>Cancel</button>
          <button className="primary" disabled={busy || !value} onClick={() => save(dialog.id, value, `Token for ${dialog.id} saved.`)}>Save</button>
        </div>
      </Modal>}
      {dialog?.type === "delete" && (() => {
        const id = dialog.id;
        // credential-remove refuses the last enabled credential; say so before asking.
        const last = Object.keys(limits).length === 1 && !!limits[id];
        return <Modal title={`Delete ${id}?`} onClose={close}>
          {last
            ? <p>{id} is the last enabled credential. Add another one before deleting it, or new jobs have nothing to run on.</p>
            : <ul className="small">
              <li>{id} leaves the credential pool.</li>
              <li>Its token is deleted from dat’s secrets (.env); to use it again, add it anew.</li>
              <li>Runs in progress on it keep their current job; new jobs use the other credentials.</li>
            </ul>}
          {error && <div role="alert" className="error">{error}</div>}
          <div className="dialog-actions">
            <button onClick={close}>{last ? "Close" : "Cancel"}</button>
            {!last && <button className="primary" disabled={busy} onClick={() => remove(id)}>Delete {id}</button>}
          </div>
        </Modal>;
      })()}
      <section className="card plain"><h2>Quota over 24 h</h2>
        <QuotaChart samples={samples} start={now - 86400} end={now} />
      </section>
    </>
  );
}

function Window({ v, reset }: { v: number | null; reset: number | null }) {
  return <span className="nowrap"><Meter v={v} />{reset ? <span className="muted small"> · resets in {until(reset)}</span> : ""}</span>;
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
