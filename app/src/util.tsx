import { useEffect, useId, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";

/// The Android build (`VITE_MOBILE=1`). A build-time constant, so desktop bundles drop mobile-only code.
export const MOBILE = !!import.meta.env?.VITE_MOBILE; // `?.`: the node checks (pnpm check) bundle util without Vite.

/// How often the inbox, issues and an open issue are polled. Each poll is a round trip to the
/// host on the phone, so it polls less there and relies on `inbox-changed`, which the phone core
/// also sends on every return to Connected.
export const POLL_MS = MOBILE ? 20000 : 3000;

/// Phone layout: the mobile build on a screen under 700 px wide. Always false on the desktop.
export function useNarrow() {
  const query = "(max-width: 700px)";
  const [narrow, setNarrow] = useState(() => MOBILE && matchMedia(query).matches);
  useEffect(() => {
    if (!MOBILE) return;
    const m = matchMedia(query);
    const on = () => setNarrow(m.matches);
    m.addEventListener("change", on);
    return () => m.removeEventListener("change", on);
  }, []);
  return narrow;
}

export const ago = (ts: number) => {
  const s = Math.max(0, Date.now() / 1000 - ts);
  if (s < 90) return `${Math.round(s)}s ago`;
  if (s < 5400) return `${Math.round(s / 60)}m ago`;
  if (s < 129600) return `${Math.round(s / 3600)}h ago`;
  return `${Math.round(s / 86400)}d ago`;
};

export const until = (ts: number) => {
  const s = ts - Date.now() / 1000;
  if (s <= 0) return "now";
  const d = Math.floor(s / 86400), h = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  return d > 0 ? `${d}d ${h}h` : h > 0 ? `${h}h ${m}m` : `${m}m`;
};

/// 950 → "950", 12345 → "12.3k", 4200000 → "4.2M"
export const num = (n: number) =>
  n >= 1e6 ? `${(n / 1e6).toFixed(1)}M` : n >= 1e3 ? `${(n / 1e3).toFixed(1)}k` : `${n}`;

export const time = (ts: number) => new Date(ts * 1000).toLocaleString();

/// Opens in the browser; sandbox `local://` PRs open their generated review page.
export function Link({ url, label }: { url?: string | null; label?: string }) {
  const [error, setError] = useState<string | null>(null);
  if (!url) return null;
  return (
    <>
      <a href="#" onClick={(e) => { e.preventDefault(); invoke("open_url", { url }).catch((err) => setError(String(err))); }}>
        {label ?? url}
      </a>
      {error && <span className="error"> {error}</span>}
    </>
  );
}

/// OAuth login of an MCP server: confirm its sign-in origins, then dat opens the browser and
/// waits for the callback. `onUrl` gets the sign-in URL, to show in case no browser opened.
/// False when the user declined the origins.
export async function mcpLogin(server: string, onUrl: (url: string) => void): Promise<boolean> {
  const origins = await invoke<string[]>("mcp_login_origins", { server });
  if (!confirm(`Trust these sign-in servers for ${server}?\n\n${origins.join("\n")}`)) return false;
  const ch = new Channel<string>();
  ch.onmessage = onUrl;
  await invoke("mcp_login", { server, origins, onUrl: ch });
  return true;
}

/// The sign-in URL of a login in progress: open it again, or copy it to another browser.
export function LoginUrl({ url }: { url: string | null }) {
  const [copied, setCopied] = useState(false);
  if (!url) return null;
  return (
    <div className="muted small" style={{ overflowWrap: "anywhere" }}>
      Waiting for sign-in. Browser didn't open? <Link url={url} label="Open sign-in page" /> or{" "}
      <button className="ghost" onClick={() => navigator.clipboard.writeText(url).then(() => setCopied(true))}>{copied ? "Copied" : "Copy URL"}</button>
      <div><code>{url}</code></div>
    </div>
  );
}

type Usage = { input: number; output: number; cache_read: number; cache_write: number; cost_usd: number; jobs?: number };

/// "opus-5-5 · 123.4k tokens (out 5.2k) · $0.42" per model.
export function ModelUsage({ models }: { models?: Record<string, Usage> | null }) {
  const list = Object.entries(models ?? {}).sort((a, b) => b[1].cost_usd - a[1].cost_usd);
  if (list.length === 0) return null;
  return (
    <span className="models">
      {list.map(([m, u]) => (
        <span key={m} className="model-chip">
          <b>{m.replace(/^claude-/, "")}</b>
          {u.jobs != null && ` · ${u.jobs} job${u.jobs === 1 ? "" : "s"}`}
          {` · ${num(u.input + u.output + u.cache_read + u.cache_write)} tokens (out ${num(u.output)}) · $${u.cost_usd.toFixed(u.cost_usd < 1 ? 4 : 2)}`}
        </span>
      ))}
    </span>
  );
}

/// Estimated subscription quota a job/issue used: [5 h, weekly] percentage points.
export function QuotaUsed({ q }: { q?: [number, number] | null }) {
  if (!q || (q[0] < 0.05 && q[1] < 0.05)) return null;
  const pp = (v: number) => `${v < 10 ? v.toFixed(1) : Math.round(v)}%`;
  return (
    <span className="model-chip quota-chip" title="Estimated: measured window rise split across running jobs by cost">
      ≈ 5 h <b>{pp(q[0])}</b> · weekly <b>{pp(q[1])}</b>
    </span>
  );
}

/// Team runs (tickets or reviews) as a clickable table.
export function Runs({ runs, label, onOpen }: { runs: { key: string; state: string; summary: string | null; cost_usd: number; updated_at: number }[]; label: string; onOpen: (key: string) => void }) {
  return (
    <table className="clickable">
      <thead><tr><th>{label}</th><th>State</th><th>Title</th><th>Cost</th><th>Updated</th></tr></thead>
      <tbody>
        {runs.map((i) => (
          <tr key={i.key} onClick={() => onOpen(i.key)}>
            <td>{i.key}</td>
            <td><span className={`state s-${i.state.toLowerCase()}`}>{i.state}</span></td>
            <td className="wide">{i.summary}</td>
            <td>${i.cost_usd.toFixed(3)}</td>
            <td>{ago(i.updated_at)}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/// A modal `<dialog>`, open while mounted: the browser traps focus and Escape closes it; any close
/// calls `onClose`. Mount it with the state it edits so closing without saving drops the edits.
export function Modal({ title, onClose, children }: { title: string; onClose: () => void; children: React.ReactNode }) {
  const id = useId();
  return <dialog className="start-dialog" aria-labelledby={id} onClose={onClose} onClick={(e) => e.stopPropagation()}
    ref={(el) => { if (el && !el.open) el.showModal(); }}>
    <h3 id={id}>{title}</h3>
    {children}
  </dialog>;
}

/// A secret entry: a password field with a Show toggle. Never prefilled: saved values stay in dat.
export function SecretInput({ label, value, onChange, placeholder }: { label: string; value: string; onChange: (v: string) => void; placeholder?: string }) {
  const [shown, setShown] = useState(false);
  const id = useId();
  return <div>
    <label htmlFor={id}>{label}</label>
    <span className="secret-input">
      <input id={id} type={shown ? "text" : "password"} autoComplete="new-password" spellCheck={false} placeholder={placeholder}
        value={value} onChange={(e) => onChange(e.target.value)} />
      <button type="button" aria-pressed={shown} aria-label={`Show ${label.toLowerCase()}`} onClick={() => setShown(!shown)}>Show</button>
    </span>
  </div>;
}

/// A saved secret as Settings shows it: its last 4 characters at most.
export const masked = (s?: { configured: boolean; hint?: string | null }) => !s?.configured ? "not set" : s.hint ? `••••${s.hint}` : "set";
