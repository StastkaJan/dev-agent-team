import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

/// The phone's link to its host (`remote_status` + the `remote-status` event).
export interface RemoteStatus {
  state: "unpaired" | "connecting" | "connected" | "reconnecting" | "refused" | "incompatible";
  /// For "reconnecting": "attempt N" or "attempt N: <why>" (host offline, relay busy).
  detail?: string | null;
  host_name?: string | null;
  /// While connected: straight to the host, or through its relay.
  via?: "direct" | "relay" | null;
  /// The active saved host's id (`SavedHost.id`); none while unpaired.
  host_id?: string | null;
  /// Goes up with every status the phone sends: of two, the higher one is current.
  seq: number;
}

/// A host this phone has paired with (`remote_hosts` + the `remote-hosts` event), oldest first.
/// One is active at a time: the one `remote_status` describes.
export interface SavedHost {
  /// The host's public key.
  id: string;
  host_name: string;
  /// This phone's name on that host.
  device_name: string;
  active: boolean;
}

export function useSavedHosts() {
  const [hosts, setHosts] = useState<SavedHost[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let live = true;
    const unlisten = listen<SavedHost[]>("remote-hosts", (e) => { setHosts(e.payload); setError(null); });
    invoke<SavedHost[]>("remote_hosts")
      .then((h) => live && setHosts((cur) => cur ?? h))
      .catch((e) => live && setError(String(e)));
    return () => { live = false; unlisten.then((f) => f()); };
  }, []);
  return { hosts, error };
}

/// The status from events and from command answers alike; `offer` keeps the newest by `seq`, so a
/// late answer can't undo the events after it.
export function useRemoteStatus() {
  const [status, setStatus] = useState<RemoteStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const offer = (s: RemoteStatus) => setStatus((cur) => (cur && cur.seq >= s.seq ? cur : s));
  useEffect(() => {
    let live = true;
    const unlisten = listen<RemoteStatus>("remote-status", (e) => offer(e.payload));
    setError(null);
    invoke<RemoteStatus>("remote_status")
      .then((s) => live && offer(s))
      .catch((e) => live && setError(String(e)));
    return () => { live = false; unlisten.then((f) => f()); };
  }, [attempt]);
  return { status, offer, error, retry: () => setAttempt((n) => n + 1) };
}

export const STATE_LABEL: Record<RemoteStatus["state"], string> = {
  unpaired: "Not paired",
  connecting: "Connecting…",
  connected: "Connected",
  reconnecting: "Reconnecting…",
  refused: "Refused by the host",
  incompatible: "Incompatible host",
};

/// Pairing and the saved hosts: shown while unpaired, after 3 s without a connection, or on request.
/// One card per host; the active one carries the live link, the others a "Connect" button.
export default function Connect({ status, onStatus, onPaired, onBack }: {
  status: RemoteStatus | null;
  /// The status after a forget: the next saved host, or unpaired.
  onStatus: (s: RemoteStatus) => void;
  /// `remote_pair`'s or `remote_select`'s answer, kept unless a newer status (by `seq`) came first.
  onPaired: (s: RemoteStatus) => void;
  onBack?: () => void;
}) {
  const state = status?.state;
  const paired = !!state && state !== "unpaired";
  const { hosts, error: hostsError } = useSavedHosts();
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<{ id: string; text: string } | null>(null);
  const [pairing, setPairing] = useState(false);

  // Until the list loads, the status stands in for the active host.
  const list: SavedHost[] = hosts ?? (paired
    ? [{ id: status?.host_id ?? "", host_name: status?.host_name ?? "Host", device_name: "", active: true }]
    : []);
  const isActive = (h: SavedHost) => paired && (status?.host_id ? h.id === status.host_id : h.active);

  const act = async (h: SavedHost, run: () => Promise<void>) => {
    setBusy(h.id); setError(null);
    try { await run(); } catch (e) { setError({ id: h.id, text: String(e) }); }
    finally { setBusy(null); }
  };
  const forget = (h: SavedHost) => {
    if (!confirm(`Forget ${h.host_name || "the host"}? You need a new pairing code from the host to connect again.`)) return;
    const active = isActive(h);
    return act(h, async () => {
      await invoke("remote_forget", { id: h.id });
      // Forgetting the active host moves on to the next saved one, or to unpaired.
      if (active) onStatus(await invoke<RemoteStatus>("remote_status"));
    });
  };
  const select = (h: SavedHost) => act(h, async () => onPaired(await invoke<RemoteStatus>("remote_select", { id: h.id })));

  return <div className="connect">
    {onBack && <button className="back" onClick={onBack}>Back</button>}
    <header className="connect-head">
      <h1>dev-agent-team</h1>
      <p className="muted">Your inbox, reviews and terminals from the host, on this phone.</p>
    </header>

    {hostsError && <div role="alert" className="error">Can't list the saved hosts: {hostsError}</div>}
    {list.map((h) => {
      const active = isActive(h);
      const err = error?.id === h.id ? error.text : null;
      return <section key={h.id} className={`card connect-host${active ? "" : " idle"}`}>
        <div className="connect-row">
          <span className={`dot d-${active ? state : "idle"}`} aria-hidden />
          <div className="connect-name">
            <b>{h.host_name || "Host"}</b>
            <div className="muted small">{active
              ? <>{STATE_LABEL[state!]}{state === "connected" && status?.via === "relay" ? " via relay" : ""}{state === "reconnecting" && status?.detail ? ` (${status.detail})` : ""}</>
              : h.device_name ? `Paired as ${h.device_name}` : "Paired"}</div>
          </div>
        </div>
        {active && state === "refused" && <p className="connect-warn">This phone isn't paired any more — pair again.
          {status?.detail && <span className="muted small"> ({status.detail})</span>}</p>}
        {active && state === "incompatible" && <p className="connect-warn">Update the app.
          {status?.detail && <span className="muted small"> ({status.detail})</span>}</p>}
        {active && (state === "connecting" || state === "reconnecting") &&
          <p className="muted small">Check that the host runs <code>dat remote serve</code> and that this phone can reach it (Tailscale on, or a relay set up with <code>dat remote relay init</code>?).</p>}
        {err && <div role="alert" className="error">{err}</div>}
        <div className="actions">
          {!active && <button className="primary" disabled={!!busy} onClick={() => select(h)}>{busy === h.id ? "Connecting…" : "Connect"}</button>}
          <button disabled={!!busy || !h.id} onClick={() => forget(h)}>Forget</button>
        </div>
      </section>;
    })}

    {list.length === 0 || !paired || state === "refused"
      ? <PairForm onPaired={onPaired} />
      : <>
        <button className="connect-another" onClick={() => setPairing((p) => !p)}>{pairing ? "Cancel pairing" : "Pair another host"}</button>
        {pairing && <PairForm onPaired={(s) => { setPairing(false); onPaired(s); }} />}
      </>}
  </div>;
}

function PairForm({ onPaired }: { onPaired: (s: RemoteStatus) => void }) {
  const [code, setCode] = useState("");
  const [name, setName] = useState("Android phone");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const pair = async (text: string) => {
    if (!text.trim()) return;
    setBusy(true); setError(null);
    try {
      onPaired(await invoke<RemoteStatus>("remote_pair", { code: text.trim(), name: name.trim() || "Android phone" }));
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };

  const scanQr = async () => {
    setError(null);
    try {
      // Mobile-only: this module is only in the VITE_MOBILE bundle.
      const scanner = await import("@tauri-apps/plugin-barcode-scanner");
      let perm = await scanner.checkPermissions();
      if (perm !== "granted") perm = await scanner.requestPermissions();
      if (perm !== "granted") { setError("Camera permission denied. Allow it in the app settings, or paste the code."); return; }
      const r = await scanner.scan({ formats: [scanner.Format.QRCode] });
      setCode(r.content);
      await pair(r.content);
    } catch (e) {
      if (!String(e).includes("cancel")) setError(`Scan: ${e}`);
    }
  };

  return <section className="card connect-pair">
    <h3>Pair with your host</h3>
    <p className="muted small">On the computer: Settings → Remote → Pair a phone. Then scan the QR code, or paste the code text.</p>
    <button className="connect-scan primary" disabled={busy} onClick={scanQr}>Scan QR</button>
    <label>Pairing code
      <textarea rows={3} value={code} spellCheck={false} autoCapitalize="off" autoCorrect="off"
        placeholder="dat-pair:v1:…" onChange={(e) => setCode(e.target.value)} />
    </label>
    <label>Device name
      <input value={name} onChange={(e) => setName(e.target.value)} placeholder="Android phone" />
    </label>
    {error && <div role="alert" className="error">{error}</div>}
    <div className="actions">
      <button className="primary" disabled={busy || !code.trim()} onClick={() => pair(code)}>{busy ? "Pairing…" : "Pair"}</button>
    </div>
  </section>;
}
