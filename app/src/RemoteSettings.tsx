import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ago, time } from "./util";

/// `dat remote devices --json`, with the key fingerprint the app adds.
interface Device { name: string; fingerprint?: string; paired_at: number; last_seen: number | null }
/// `dat remote pair --json`: the `dat-pair:` text, its expiry (unix seconds) and a QR code.
interface Pairing { code: string; exp: number; svg?: string; fingerprint?: string }
/// The settings JSON's `remote`: listen addresses, the address a pairing code carries, the relay.
export interface RemoteInfo { listen: string[]; pairing_addr: string | null; relay: { url: string; room: string } | { error: string } | null }

/// SVG as an image source: an `<img>` runs no script, unlike markup put into the page.
const svgSrc = (svg: string) => {
  let bin = "";
  for (const b of new TextEncoder().encode(svg)) bin += String.fromCharCode(b);
  return `data:image/svg+xml;base64,${btoa(bin)}`;
};

export default function RemoteSettings({ info }: { info?: RemoteInfo }) {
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

  const relay = info?.relay;
  return <>
    {loadError && <div role="alert" className="error">{loadError}</div>}
    {actionError && <div role="alert" className="error">{actionError} <button onClick={() => setActionError(null)}>Dismiss</button></div>}
    <div className="cards-2">
      <section className="card plain"><h2>Phone access</h2>
        <table className="kv-table"><tbody>
          <tr><td className="muted">Listen</td><td>{info?.listen.length ? info.listen.map((a) => <code key={a}>{a} </code>) : <span className="muted">not set (<code>remote.listen</code>)</span>}</td></tr>
          <tr><td className="muted">Pairing address</td><td>{info?.pairing_addr ?? <span className="muted">{relay && "url" in relay ? "none: phones pair through the relay" : "none"}</span>}</td></tr>
          <tr><td className="muted">Relay</td><td>{!relay ? <span className="muted">none (<code>dat remote relay init &lt;url&gt;</code>)</span>
            : "error" in relay ? <span className="er">{relay.error}</span>
            : <>{relay.url.replace(/^wss?:\/\//, "")} · room {relay.room}</>}</td></tr>
        </tbody></table>
        <p className="small muted">Set in <code>config/local/&lt;profile&gt;/profile.yaml</code>.</p>
        <div className="actions"><button onClick={openFile}>Open config file</button>
          <button className={pairing ? "" : "primary"} disabled={busy} onClick={pair}>{busy ? "Opening…" : pairing ? "New code" : "Pair a phone"}</button></div>
      </section>
      <section className="card plain remote-pair"><h2>Pairing code</h2>
        {!pairing ? <p className="muted">Press <b>Pair a phone</b>, then scan the code with the dev-agent-team app on your phone or paste the text into it. A code works once, for 5 minutes.</p> : <>
          {pairing.svg && <img className="remote-qr" alt="Pairing QR code" src={svgSrc(pairing.svg)} />}
          <code className="remote-code-text">{pairing.code}</code>
          <div className="small muted">{left > 0
            ? <>expires in {Math.floor(left / 60)}:{String(left % 60).padStart(2, "0")}</>
            : <span className="settings-warning">Expired: open a new code.</span>}
            {pairing.fingerprint && <> · fingerprint <b>{pairing.fingerprint}</b></>}</div>
          <div><button onClick={copy}>{copied ? "Copied" : "Copy"}</button></div>
        </>}
      </section>
    </div>
    <section className="card plain"><header><h2>Paired phones</h2><button onClick={load}>Refresh</button></header>
      {!devices ? <p className="muted">Loading…</p> : devices.length === 0 ? <p className="muted">No phone is paired yet.</p> :
        <table>
          <thead><tr><th>Device</th><th>Fingerprint</th><th>Paired</th><th>Last seen</th><th></th></tr></thead>
          <tbody>{devices.map((d) => <tr key={d.name}>
            <td>{d.name}</td>
            <td><code>{d.fingerprint ?? "?"}</code></td>
            <td className="nowrap">{time(d.paired_at)}</td>
            <td className="nowrap">{d.last_seen ? ago(d.last_seen) : <span className="muted">never</span>}</td>
            <td className="right"><button onClick={() => revoke(d.name)}>Revoke</button></td>
          </tr>)}</tbody>
        </table>}
    </section>
  </>;
}
