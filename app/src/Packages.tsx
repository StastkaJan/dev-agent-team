import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { hasChoice, hostOptions, type Hosts } from "./hosts";

export type { HostRow, Hosts } from "./hosts";

export interface Package {
  id: string;
  version: number;
  name: string;
  description: string;
  engine: "team" | "single_agent";
  capabilities: ("ticket" | "review")[];
  model: string | null;
  subagents: boolean;
  codex_model: string | null;
}
/** `claude` / `codex`: light review's reviewers. */
export interface Selection { package: string; subagents: boolean; claude: boolean; codex: boolean; instructions?: string;
  /** `""` is Default: no host is sent, the profile default applies. */ host?: string;
  /** Ticket start only: comma-separated `repo[@branch][:rw]`; `""` = the refiner decides. */ peers?: string;
  /** Ticket start only: run without peers. */ noPeers?: boolean }
const EMPTY: Selection = { package: "", subagents: false, claude: true, codex: false, instructions: "", host: "", peers: "", noPeers: false };

export function usePackages() {
  const [packages, setPackages] = useState<Package[]>([]);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    invoke<Package[]>("packages").then(setPackages).catch((e) => setError(String(e)));
  }, []);
  return { packages, error };
}

export function useHosts(repo?: string, review?: boolean) {
  const [hosts, setHosts] = useState<Hosts | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    invoke<Hosts>("hosts", { repo: repo ?? null, review: !!review })
      .then((h) => { setHosts(h); setError(null); })
      .catch((e) => setError(String(e)));
  }, [repo, review]);
  return { hosts, error };
}

/// Where the run goes. `withDefault={false}` is for a move, which needs a machine.
export function HostSelect({ capability, repo, value, onChange, disabled = false, withDefault = true }: {
  capability: "ticket" | "review"; repo?: string; value: string;
  onChange: (host: string) => void; disabled?: boolean; withDefault?: boolean;
}) {
  const { hosts, error } = useHosts(repo, capability === "review");
  if (error) return <div className="error">Hosts: {error}</div>;
  if (!hasChoice(hosts)) return null;
  const options = hostOptions(hosts, capability, withDefault);
  return <div className="package-select">
    <label>Host {" "}
      <select disabled={disabled} value={value} onChange={(e) => onChange(e.target.value)}>
        {!withDefault && value === "" && <option value="" disabled>Choose…</option>}
        {options.map((o) => <option key={o.value} value={o.value} disabled={o.disabled} title={o.title}>{o.label}</option>)}
      </select>
    </label>
  </div>;
}

export function PackageSelect({ capability, value, onChange, disabled = false }: {
  capability: "ticket" | "review"; value: Selection;
  onChange: (value: Selection) => void; disabled?: boolean;
}) {
  const { packages, error } = usePackages();
  const selected = packages.find((p) => p.id === value.package);
  return <div className="package-select">
    <label>Workflow package {" "}
      <select disabled={disabled || !packages.length} value={value.package}
        onChange={(e) => onChange({ ...value, package: e.target.value, subagents: false, claude: true, codex: false })}>
        <option value="" disabled>Choose…</option>
        {packages.filter((p) => p.capabilities.includes(capability)).map((p) =>
          <option key={p.id} value={p.id}>{p.name} · v{p.version}</option>)}
      </select>
    </label>
    {selected?.subagents && <label> {" "}
      <input type="checkbox" checked={value.subagents} disabled={disabled}
        onChange={(e) => onChange({ ...value, subagents: e.target.checked })} /> Allow subagents
    </label>}
    {capability === "review" && selected?.engine === "single_agent" && <> {" "}
      <label><input type="checkbox" checked={value.claude} disabled={disabled}
        onChange={(e) => onChange({ ...value, claude: e.target.checked })} /> Claude</label> {" "}
      {selected.codex_model && <label title="Skipped when no Codex credential is set up"><input type="checkbox" checked={value.codex} disabled={disabled}
        onChange={(e) => onChange({ ...value, codex: e.target.checked })} /> Codex ({selected.codex_model})</label>}
    </>}
    {selected && <p className="muted small">{selected.description}</p>}
    {error && <div className="error">Packages: {error}</div>}
  </div>;
}

/// Button that opens a dialog: pick the package and add instructions, then start.
export function StartButton({ capability, label, title, repo, withPeers, onStart }: {
  capability: "ticket" | "review"; label: string; title: string; repo?: string; withPeers?: boolean;
  onStart: (selection: Selection) => Promise<void>;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [selection, setSelection] = useState<Selection>(EMPTY);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const start = async () => {
    setBusy(true);
    try {
      await onStart(selection);
      dialog.current?.close();
      setSelection(EMPTY);
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  return <>
    <button onClick={() => dialog.current?.showModal()}>{label}</button>
    <dialog ref={dialog} className="start-dialog" onClick={(e) => e.stopPropagation()}>
      <h3>{title}</h3>
      <PackageSelect capability={capability} value={selection} onChange={setSelection} disabled={busy} />
      <HostSelect capability={capability} repo={repo} value={selection.host ?? ""} disabled={busy}
        onChange={(host) => setSelection({ ...selection, host })} />
      {withPeers && <>
        <label>Peer repos (repo or repo@branch, `:rw` to make one writable; comma-separated; empty = the refiner decides)
          <input type="text" value={selection.peers ?? ""} disabled={busy || !!selection.noPeers}
            placeholder="e.g. aym, prebid@feat/x"
            onChange={(e) => setSelection({ ...selection, peers: e.target.value })} />
        </label>
        <label><input type="checkbox" checked={!!selection.noPeers} disabled={busy}
          onChange={(e) => setSelection({ ...selection, noPeers: e.target.checked })} /> No peers</label>
      </>}
      <label>Instructions for the agents (optional)
        <textarea rows={5} value={selection.instructions} disabled={busy}
          placeholder="e.g. focus on security; skip naming nits; the migration is intentional"
          onChange={(e) => setSelection({ ...selection, instructions: e.target.value })} />
      </label>
      {error && <div className="error">{error}</div>}
      <div className="dialog-actions">
        <button disabled={busy} onClick={() => dialog.current?.close()}>Cancel</button>
        <button className="primary" disabled={busy || !selection.package || !(selection.claude || selection.codex)} onClick={start}>{busy ? "Starting…" : "Start"}</button>
      </div>
    </dialog>
  </>;
}
