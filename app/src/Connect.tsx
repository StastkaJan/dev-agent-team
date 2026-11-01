import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

/// The phone's link to its host (`remote_status` + the `remote-status` event).
export interface RemoteStatus {
  state: "unpaired" | "connecting" | "connected" | "reconnecting" | "refused" | "incompatible";
  detail?: string | null;
  host_name?: string | null;
}

export function useRemoteStatus() {
  const [status, setStatus] = useState<RemoteStatus | null>(null);
  useEffect(() => {
    let live = true;
    const unlisten = listen<RemoteStatus>("remote-status", (e) => setStatus(e.payload));
    invoke<RemoteStatus>("remote_status").then((s) => live && setStatus((cur) => cur ?? s)).catch(() => {});
    return () => { live = false; unlisten.then((f) => f()); };
  }, []);
  return [status, setStatus] as const;
}

export const STATE_LABEL: Record<RemoteStatus["state"], string> = {
  unpaired: "Not paired",
  connecting: "Connecting…",
  connected: "Connected",
  reconnecting: "Reconnecting…",
  refused: "Refused by the host",
  incompatible: "Incompatible host",
};

/// Pairing and the host link: shown while unpaired, after 3 s without a connection, or on request.
export default function Connect({ status, onStatus, onBack }: {
  status: RemoteStatus | null;
  onStatus: (s: RemoteStatus) => void;
  onBack?: () => void;
}) {
  const state = status?.state;
  const paired = !!state && state !== "unpaired";
  const [forgetting, setForgetting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const forget = async () => {
    if (!confirm(`Forget ${status?.host_name ?? "the host"}? You need a new pairing code from the host to connect again.`)) return;
    setForgetting(true); setError(null);
    try {
      await invoke("remote_forget");
      onStatus({ state: "unpaired" });
    } catch (e) { setError(String(e)); }
    finally { setForgetting(false); }
  };

  return <div className="connect">
    {onBack && <button className="back" onClick={onBack}>Back</button>}
    <header className="connect-head">
      <h1>dev-agent-team</h1>
      <p className="muted">Your inbox, reviews and terminals from the host, on this phone.</p>
    </header>

    {paired && <section className="card connect-host">
      <div className="connect-row">
        <span className={`dot d-${state}`} aria-hidden />
        <div className="connect-name">
          <b>{status?.host_name ?? "Host"}</b>
          <div className="muted small">{STATE_LABEL[state!]}{state === "reconnecting" && status?.detail ? ` (attempt ${status.detail})` : ""}</div>
        </div>
      </div>
      {state === "refused" && <p className="connect-warn">This phone isn't paired any more — pair again.
        {status?.detail && <span className="muted small"> ({status.detail})</span>}</p>}
      {state === "incompatible" && <p className="connect-warn">Update the app.
        {status?.detail && <span className="muted small"> ({status.detail})</span>}</p>}
      {(state === "connecting" || state === "reconnecting") &&
        <p className="muted small">Check that the host runs <code>dat remote serve</code> and that this phone can reach it (Tailscale on?).</p>}
      {error && <div role="alert" className="error">{error}</div>}
      <div className="actions">
        <button disabled={forgetting} onClick={forget}>{forgetting ? "Forgetting…" : "Forget host"}</button>
      </div>
    </section>}

    {(!paired || state === "refused") && <PairForm onPaired={onStatus} />}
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
