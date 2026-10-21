import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

export interface Package {
  id: string;
  version: number;
  name: string;
  description: string;
  engine: "team" | "single_agent";
  capabilities: ("ticket" | "review")[];
  model: string | null;
  subagents: boolean;
}
export interface Selection { package: string; subagents: boolean }
export const defaultSelection: Selection = { package: "team", subagents: false };

export function usePackages() {
  const [packages, setPackages] = useState<Package[]>([]);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    invoke<Package[]>("packages").then(setPackages).catch((e) => setError(String(e)));
  }, []);
  return { packages, error };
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
        onChange={(e) => onChange({ package: e.target.value, subagents: false })}>
        {!packages.length && <option value="team">Dev team (default)</option>}
        {packages.filter((p) => p.capabilities.includes(capability)).map((p) =>
          <option key={p.id} value={p.id}>{p.name} · v{p.version}</option>)}
      </select>
    </label>
    {selected?.subagents && <label> {" "}
      <input type="checkbox" checked={value.subagents} disabled={disabled}
        onChange={(e) => onChange({ ...value, subagents: e.target.checked })} /> Allow subagents
    </label>}
    {selected && <p className="muted small">{selected.description}</p>}
    {error && <div className="error">Packages: {error}</div>}
  </div>;
}
