import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ago, time } from "./util";

/// `dat remote devices --json`, with the key fingerprint the app adds.
interface Device { name: string; fingerprint?: string; paired_at: number; last_seen: number | null }
/// `dat remote pair --json`: the `dat-pair:` text, its expiry (unix seconds) and a QR code.
interface Pairing { code: string; exp: number; svg?: string }

/// SVG as an image source: an `<img>` runs no script, unlike markup put into the page.
const svgSrc = (svg: string) => {
  let bin = "";
  for (const b of new TextEncoder().encode(svg)) bin += String.fromCharCode(b);
  return `data:image/svg+xml;base64,${btoa(bin)}`;
};

export default function RemoteSettings() {
  const [devices, setDevices] = useState<Device[] | null>(null);
  const [pairing, setPairing] = useState<Pairing | null>(null);
  const [now, setNow] = useState(() => Date.now() / 1000);
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState(false);
  // A failed load clears with the next good one; a failed action stays until the next action.
  const [loadError, setLoadError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  const load = useCallback(() => {
    invoke<Device[]>("remote_devices").then((d) => { setDevices(d); setLoadError(null); }).catch((e) => setLoadError(String(e)));
  }, []);
  useEffect(() => { load(); }, [load]);
  const left = pairing ? Math.max(0, Math.round(pairing.exp - now)) : 0;
  const waiting = pairing != null && left > 0;
  // While a code is valid: tick the countdown and pick up the phone once it pairs.
  useEffect(() => {
    if (!waiting) return;
    const tick = setInterval(() => setNow(Date.now() / 1000), 1000);
    const poll = setInterval(load, 3000);
    return () => { clearInterval(tick); clearInterval(poll); };
  }, [waiting, load]);

  const act = async (f: () => Promise<unknown>) => {
    setActionError(null);
    try { await f(); } catch (e) { setActionError(String(e)); }
  };
  const pair = async () => {
    setBusy(true); setCopied(false);
    await act(async () => { setPairing(await invoke<Pairing>("remote_pair")); setNow(Date.now() / 1000); });
    setBusy(false);
  };
  const revoke = async (name: string) => {
    if (!confirm(`Revoke ${name}? It can't connect again until you pair it anew.`)) return;
    await act(() => invoke("remote_revoke", { name }));
    load();
  };
  const copy = () => act(async () => { if (pairing) { await navigator.clipboard.writeText(pairing.code); setCopied(true); } });
  const openFile = () => act(() => invoke("open_config"));

  return <>
    {loadError && <div role="alert" className="error">{loadError}</div>}
    {actionError && <div role="alert" className="error">{actionError} <button onClick={() => setActionError(null)}>Dismiss</button></div>}
    <section className="card"><div className="toolbar"><h3>Paired phones</h3><button onClick={load}>Refresh</button></div>
      {!devices ? <p className="muted">Loading…</p> : devices.length === 0 ? <p className="muted">No phone is paired yet.</p> :
        <table>
          <thead><tr><th>Name</th><th>Fingerprint</th><th>Paired</th><th>Last seen</th><th></th></tr></thead>
          <tbody>{devices.map((d) => <tr key={d.name}>
            <td>{d.name}</td>
            <td><code>{d.fingerprint ?? "?"}</code></td>
            <td className="nowrap">{time(d.paired_at)}</td>
            <td className="nowrap">{d.last_seen ? ago(d.last_seen) : <span className="muted">never</span>}</td>
            <td className="right"><button onClick={() => revoke(d.name)}>Revoke</button></td>
          </tr>)}</tbody>
        </table>}
    </section>
    <section className="card"><div className="toolbar"><h3>Pair a phone</h3>
      <button className={pairing ? "" : "primary"} disabled={busy} onClick={pair}>{busy ? "Opening…" : pairing ? "New code" : "Pair a phone"}</button></div>
      <p>Scan the code with the dev-agent-team app on your phone, or paste the text into it. A code works once, for 5 minutes.</p>
      {pairing && <div className="remote-pairing">
        {pairing.svg && <img className="remote-qr" alt="Pairing QR code" src={svgSrc(pairing.svg)} />}
        <div className="remote-code">
          <code>{pairing.code}</code>
          <div className="settings-row">
            <button onClick={copy}>{copied ? "Copied" : "Copy"}</button>
            {left > 0
              ? <span className="muted">Valid for {Math.floor(left / 60)}:{String(left % 60).padStart(2, "0")}</span>
              : <span className="settings-warning">Expired: open a new code.</span>}
          </div>
        </div>
      </div>}
    </section>
    <section className="card"><h3>Reaching this host</h3>
      <p className="muted">Phones reach this host on <code>remote.listen</code> (<code>config/local/&lt;profile&gt;/profile.yaml</code>).</p>
      <button onClick={openFile}>Open config file</button>
    </section>
  </>;
}
