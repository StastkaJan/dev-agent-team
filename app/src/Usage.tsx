import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ago, num } from "./util";
import QuotaChart, { quotaByModel, type QuotaSample } from "./QuotaChart";
import UsageChart, { type Kind, type Metric, type UsagePoint } from "./UsageChart";

interface ModelUsage {
  model: string;
  jobs: number;
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
  cost_usd: number;
}

interface ActionUsage {
  run: string | null;
  summary: string | null;
  role: string | null;
  jobs: number;
  tokens: number;
  cost_usd: number;
  last: number;
}

const RANGES: [string, number][] = [["24 h", 86400], ["7 days", 7 * 86400], ["30 days", 30 * 86400], ["All", 0]];

const OFFSET = -new Date().getTimezoneOffset() * 60;
/// Hourly bars for a day, daily otherwise.
const bucketFor = (range: number) => (range && range <= 86400 ? 3600 : 86400);

/// Tokens and cost by model, from every finished agent job.
export default function Usage() {
  const [range, setRange] = useState(7 * 86400);
  const [rows, setRows] = useState<ModelUsage[]>([]);
  const [actions, setActions] = useState<ActionUsage[]>([]);
  const [byRun, setByRun] = useState(true);
  const [points, setPoints] = useState<UsagePoint[]>([]);
  const [quota, setQuota] = useState<QuotaSample[]>([]);
  const [metric, setMetric] = useState<Metric | "q5" | "q7">("cost_usd");
  const quotaMetric = metric === "q5" || metric === "q7";
  const shown = quotaMetric
    ? quotaByModel(points, quota, metric === "q5" ? "five_hour" : "seven_day",
        metric === "q5" ? "five_hour_reset" : "seven_day_reset", bucketFor(range), OFFSET)
    : points;
  const TITLE = { cost_usd: "Cost", tokens: "Tokens", q5: "5 h quota used", q7: "Weekly quota used", quota: "" };
  const [kind, setKind] = useState<Kind>(() => (localStorage.getItem("dat.usage.kind") as Kind) || "bars");
  const pickKind = (k: Kind) => { setKind(k); localStorage.setItem("dat.usage.kind", k); };
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const load = () => {
      const since = range ? Math.floor(Date.now() / 1000) - range : 0;
      Promise.all([
        invoke<ModelUsage[]>("usage", { since }),
        invoke<UsagePoint[]>("usage_series", { since, bucket: bucketFor(range), offset: OFFSET }),
        invoke<QuotaSample[]>("quota_series", { since }),
        invoke<ActionUsage[]>("usage_actions", { since }),
      ])
        .then(([r, p, q, a]) => { setRows(r); setPoints(p); setQuota(q); setActions(a); setError(null); })
        .catch((e) => setError(String(e)));
    };
    load();
    const t = setInterval(load, 10000);
    return () => clearInterval(t);
  }, [range]);

  const sum = (k: keyof ModelUsage) => rows.reduce((a, r) => a + (r[k] as number), 0);
  // Per run and role from the backend; "By action" folds runs together.
  const actionRows = byRun ? actions : Object.values(actions.reduce<Record<string, ActionUsage>>((acc, a) => {
    const k = a.role ?? "";
    const t = acc[k] ??= { ...a, run: null, summary: null, jobs: 0, tokens: 0, cost_usd: 0, last: 0 };
    t.jobs += a.jobs; t.tokens += a.tokens; t.cost_usd += a.cost_usd; t.last = Math.max(t.last, a.last);
    return acc;
  }, {})).sort((a, b) => b.cost_usd - a.cost_usd);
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
      <section className="chart-card">
        <div className="toolbar"><h3>Subscription quota used</h3></div>
        <QuotaChart samples={quota} start={range ? Math.floor(Date.now() / 1000) - range : 0} end={Math.floor(Date.now() / 1000)} />
      </section>
      <section className="chart-card">
        <div className="toolbar">
          <h3>{TITLE[metric]} per {bucketFor(range) < 86400 ? "hour" : "day"} by model</h3>
          <nav className="subnav inline">
            <button className={metric === "cost_usd" ? "on" : ""} onClick={() => setMetric("cost_usd")}>Cost</button>
            <button className={metric === "tokens" ? "on" : ""} onClick={() => setMetric("tokens")}>Tokens</button>
            <button className={metric === "q5" ? "on" : ""} onClick={() => setMetric("q5")}>5 h %</button>
            <button className={metric === "q7" ? "on" : ""} onClick={() => setMetric("q7")}>Weekly %</button>
            <span className="sep" />
            <button className={kind === "bars" ? "on" : ""} onClick={() => pickKind("bars")}>Bars</button>
            <button className={kind === "lines" ? "on" : ""} onClick={() => pickKind("lines")}>Lines</button>
          </nav>
        </div>
        <UsageChart points={shown} metric={quotaMetric ? "quota" : (metric as Metric)} kind={kind} bucket={bucketFor(range)} offset={OFFSET}
          start={range ? Math.floor(Date.now() / 1000) - range : Math.min(...points.map((p) => p.t), Date.now() / 1000)}
          end={Math.floor(Date.now() / 1000)} />
        {quotaMetric && (
          <p className="muted small">
            Measured rise of the window per {bucketFor(range) < 86400 ? "hour" : "day"}, in percentage points, split across
            models by their share of that period's cost (assumes quota use follows API cost). Rises without team jobs show
            as “outside team” (your own Claude sessions); your sessions during team runs can't be separated.
          </p>
        )}
      </section>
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
      <div className="toolbar">
        <h3>What it was spent on</h3>
        <nav className="subnav inline">
          <button className={byRun ? "on" : ""} onClick={() => setByRun(true)}>By run</button>
          <button className={!byRun ? "on" : ""} onClick={() => setByRun(false)}>By action</button>
        </nav>
      </div>
      <table>
        <thead>
          <tr>{byRun && <th>Run</th>}<th>Action</th><th>Jobs</th><th>Tokens</th><th>Cost</th><th>Last</th></tr>
        </thead>
        <tbody>
          {actionRows.length === 0 && <tr><td colSpan={6} className="muted">No agent jobs in this period.</td></tr>}
          {actionRows.map((a) => (
            <tr key={`${a.run}/${a.role}`}>
              {byRun && <td>{a.run ?? <span className="muted">outside a run</span>}{a.summary && <div className="muted small">{a.summary}</div>}</td>}
              <td><code>{a.role ?? "unknown"}</code></td>
              <td>{a.jobs}</td>
              <td>{num(a.tokens)}</td>
              <td>${a.cost_usd.toFixed(2)}</td>
              <td className="nowrap">{ago(a.last)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </>
  );
}
