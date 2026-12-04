import { useState } from "react";
import { num } from "./util";

export interface UsagePoint {
  t: number;
  model: string;
  tokens: number;
  cost_usd: number;
  /// Percentage points of a quota window (see quotaByModel).
  quota?: number;
}
export type Metric = "cost_usd" | "tokens" | "quota";
export type Kind = "bars" | "lines";

// Categorical slots (validated light + dark, see styles.css --series-*); a model
// keeps its slot whatever else is on screen.
const FAMILY = ["opus", "sonnet", "haiku"];
export const slot = (model: string, all: string[]) => {
  const f = FAMILY.findIndex((x) => model.includes(x));
  if (f >= 0) return f + 1;
  const others = all.filter((m) => !FAMILY.some((x) => m.includes(x))).sort();
  return Math.min(4 + others.indexOf(model), 8);
};
const short = (m: string) => m.replace(/^claude-/, "");

const W = 760, H = 220, L = 48, R = 8, T = 8, B = 24, GAP = 2, MAX_BAR = 24;

/// Stacked columns per time bucket, one segment per model.
export default function UsageChart(props: { points: UsagePoint[]; start: number; end: number; bucket: number; offset: number; metric: Metric; kind: Kind }) {
  const { points, bucket, metric, kind } = props;
  const [hover, setHover] = useState<number | null>(null);
  const models = [...new Set(points.map((p) => p.model))];
  models.sort((a, b) => slot(a, models) - slot(b, models));

  // same local-time alignment as the usage_series query
  const first = Math.floor((props.start + props.offset) / bucket) * bucket - props.offset;
  const buckets: number[] = [];
  for (let t = first; t <= props.end; t += bucket) buckets.push(t);
  const at = new Map<string, number>();
  for (const p of points) {
    const k = `${p.t}|${p.model}`;
    at.set(k, (at.get(k) ?? 0) + (p[metric] ?? 0));
  }
  const value = (t: number, m: string) => at.get(`${t}|${m}`) ?? 0;
  const totals = buckets.map((t) => models.reduce((a, m) => a + value(t, m), 0));
  // stacked bars scale to the day's total; lines to the largest single model value
  const peak = kind === "bars" ? Math.max(...totals, 0)
    : Math.max(0, ...buckets.flatMap((t) => models.map((m) => value(t, m))));
  const max = niceMax(peak);
  const ticks = [0, max / 2, max];

  const plotW = W - L - R, plotH = H - T - B;
  const band = plotW / Math.max(buckets.length, 1);
  const barW = Math.min(MAX_BAR, band * 0.7);
  const y = (v: number) => (max ? (v / max) * plotH : 0);
  const fmt = (v: number) => metric === "cost_usd" ? `$${v < 10 ? v.toFixed(2) : Math.round(v)}`
    : metric === "quota" ? `${v === 0 ? 0 : v < 10 ? +v.toFixed(1) : Math.round(v)}%` : num(Math.round(v));
  const label = (t: number) => {
    const d = new Date(t * 1000);
    return bucket < 86400 ? d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
      : d.toLocaleDateString([], { day: "numeric", month: "numeric" });
  };
  const every = Math.ceil(buckets.length / 10);

  if (models.length === 0) return <p className="muted">No agent jobs in this period.</p>;
  return (
    <div className="viz">
      {models.length > 1 && (
        <div className="legend">
          {models.map((m) => (
            <span key={m}><i className={`sw s${slot(m, models)}`} />{short(m)}</span>
          ))}
        </div>
      )}
      <div className="viz-plot">
        <svg viewBox={`0 0 ${W} ${H}`} role="img"
          aria-label={`${metric === "cost_usd" ? "Cost" : "Tokens"} per ${bucket < 86400 ? "hour" : "day"} by model`}
          onMouseLeave={() => setHover(null)}>
          {ticks.map((v) => (
            <g key={v}>
              <line className="grid" x1={L} x2={W - R} y1={T + plotH - y(v)} y2={T + plotH - y(v)} />
              <text className="tick" x={L - 6} y={T + plotH - y(v) + 4} textAnchor="end">{fmt(v)}</text>
            </g>
          ))}
          {kind === "lines" && models.map((m) => {
            const xy = buckets.map((t, i) => [L + i * band + band / 2, T + plotH - y(value(t, m))]);
            const [ex, ey] = xy[xy.length - 1];
            return (
              <g key={m}>
                <polyline className={`line s${slot(m, models)}`} points={xy.map((p) => p.join(",")).join(" ")} />
                <circle className={`dot s${slot(m, models)}`} cx={ex} cy={ey} r={4} />
                {hover != null && <circle className={`dot s${slot(m, models)}`} cx={xy[hover][0]} cy={xy[hover][1]} r={4} />}
              </g>
            );
          })}
          {buckets.map((t, i) => {
            const x = L + i * band + (band - barW) / 2;
            let base = T + plotH;
            const segs = kind === "bars" ? models.map((m) => ({ m, v: value(t, m) })).filter((s) => s.v > 0) : [];
            return (
              <g key={t}>
                {segs.map((s, si) => {
                  const h = Math.max(y(s.v) - (si > 0 ? GAP : 0), 1);
                  const top = base - (si > 0 ? GAP : 0) - h;
                  base = top;
                  const last = si === segs.length - 1;
                  return <path key={s.m} className={`bar s${slot(s.m, models)}`} d={col(x, top, barW, h, last ? 4 : 0)} />;
                })}
                {i % every === 0 && <text className="tick" x={L + i * band + band / 2} y={H - 6} textAnchor="middle">{label(t)}</text>}
                <rect className="hit" x={L + i * band} y={T} width={band} height={plotH} onMouseEnter={() => setHover(i)} />
              </g>
            );
          })}
          {hover != null && (
            <line className="cross" x1={L + hover * band + band / 2} x2={L + hover * band + band / 2} y1={T} y2={T + plotH} />
          )}
        </svg>
        {hover != null && (
          <div className="viz-tip" style={{ left: `${((L + hover * band + band / 2) / W) * 100}%`,
            transform: hover > buckets.length / 2 ? "translateX(calc(-100% - 12px))" : "translateX(12px)" }}>
            <b>{bucket < 86400 ? new Date(buckets[hover] * 1000).toLocaleString([], { dateStyle: "short", timeStyle: "short" })
              : new Date(buckets[hover] * 1000).toLocaleDateString()}</b>
            {models.slice().reverse().map((m) => (
              <div key={m}><i className={`sw s${slot(m, models)}`} /><em>{short(m)}</em><span>{fmt(value(buckets[hover], m))}</span></div>
            ))}
            <div className="tip-total">Total <span>{fmt(totals[hover])}</span></div>
          </div>
        )}
      </div>
    </div>
  );
}

/// Column with the top corners rounded (data end), square at the baseline.
function col(x: number, y: number, w: number, h: number, r: number) {
  r = Math.min(r, w / 2, h);
  return `M${x},${y + h}V${y + r}Q${x},${y} ${x + r},${y}H${x + w - r}Q${x + w},${y} ${x + w},${y + r}V${y + h}Z`;
}

function niceMax(v: number) {
  if (v <= 0) return 1;
  const p = 10 ** Math.floor(Math.log10(v));
  return ([1, 2, 4, 5, 10].find((m) => m * p >= v) ?? 10) * p;
}
