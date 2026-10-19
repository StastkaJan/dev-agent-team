import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { num } from "./util";

interface ModelUsage {
  model: string;
  jobs: number;
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
  cost_usd: number;
}

const RANGES: [string, number][] = [["24 h", 86400], ["7 days", 7 * 86400], ["30 days", 30 * 86400], ["All", 0]];

/// Tokens and cost by model, from every finished agent job.
export default function Usage() {
  const [range, setRange] = useState(7 * 86400);
  const [rows, setRows] = useState<ModelUsage[]>([]);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const load = () =>
      invoke<ModelUsage[]>("usage", { since: range ? Math.floor(Date.now() / 1000) - range : 0 })
        .then((r) => { setRows(r); setError(null); })
        .catch((e) => setError(String(e)));
    load();
    const t = setInterval(load, 10000);
    return () => clearInterval(t);
  }, [range]);

  const sum = (k: keyof ModelUsage) => rows.reduce((a, r) => a + (r[k] as number), 0);
  const total = (r: ModelUsage) => r.input + r.output + r.cache_read + r.cache_write;
  return (
    <>
      <div className="toolbar">
        <span className="muted">
          Cost is the API list-price equivalent; subscriptions are not billed per token.
        </span>
        <nav className="subnav inline">
          {RANGES.map(([label, secs]) => (
            <button key={label} className={range === secs ? "on" : ""} onClick={() => setRange(secs)}>{label}</button>
          ))}
        </nav>
      </div>
      {error && <div className="error">{error}</div>}
      <table>
        <thead>
          <tr><th>Model</th><th>Jobs</th><th>Input</th><th>Output</th><th>Cache read</th><th>Cache write</th><th>Total tokens</th><th>Cost</th></tr>
        </thead>
        <tbody>
          {rows.length === 0 && <tr><td colSpan={8} className="muted">No agent jobs in this period.</td></tr>}
          {rows.map((r) => (
            <tr key={r.model}>
              <td><code>{r.model}</code></td>
              <td>{r.jobs}</td>
              <td>{num(r.input)}</td>
              <td>{num(r.output)}</td>
              <td>{num(r.cache_read)}</td>
              <td>{num(r.cache_write)}</td>
              <td>{num(total(r))}</td>
              <td>${r.cost_usd.toFixed(2)}</td>
            </tr>
          ))}
          {rows.length > 1 && (
            <tr className="total">
              <td><b>Total</b></td>
              <td>{sum("jobs")}</td>
              <td>{num(sum("input"))}</td>
              <td>{num(sum("output"))}</td>
              <td>{num(sum("cache_read"))}</td>
              <td>{num(sum("cache_write"))}</td>
              <td>{num(rows.reduce((a, r) => a + total(r), 0))}</td>
              <td><b>${sum("cost_usd").toFixed(2)}</b></td>
            </tr>
          )}
        </tbody>
      </table>
    </>
  );
}
