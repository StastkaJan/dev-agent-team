import { useState } from "react";
import { until } from "./util";
import type { UsagePoint } from "./UsageChart";

export interface QuotaSample {
  ts: number;
  credential: string;
  five_hour: number | null;
  seven_day: number | null;
  five_hour_reset: number | null;
  seven_day_reset: number | null;
}

const WINDOWS = [
  { key: "five_hour", reset: "five_hour_reset", label: "5 h" },
  { key: "seven_day", reset: "seven_day_reset", label: "weekly" },
] as const;
/// The pool stops starting jobs on a credential at this utilization (pool.rs SATURATE_AT).
const SATURATE_AT = 0.9;
const W = 760, H = 200, L = 48, R = 8, T = 8, B = 24;

type Pt = [number, number];

/// One window's readings as a step line (a value holds until the next reading;
/// nothing is interpolated); drops to 0 at each reset that passed before the
/// next reading (or before `end`).
export function windowLine(samples: QuotaSample[], key: "five_hour" | "seven_day", reset: "five_hour_reset" | "seven_day_reset", end: number): Pt[] {
  const pts: Pt[] = [];
  samples.forEach((s, i) => {
    const v = s[key];
    if (v == null) return;
    if (pts.length) pts.push([s.ts, pts[pts.length - 1][1]]);
    pts.push([s.ts, v]);
    const r = s[reset];
    const next = samples[i + 1]?.ts ?? end;
    if (r != null && r > s.ts && r < next) pts.push([r, v], [r, 0]);
  });
  // the last value holds until now (or until its reset, already added above)
  if (pts.length && pts[pts.length - 1][0] < end) pts.push([end, pts[pts.length - 1][1]]);
  return pts;
}

/// Value of a line at time t (last point at or before t).
const valueAt = (pts: Pt[], t: number) => {
  let v: number | null = null;
  for (const [x, y] of pts) if (x <= t) v = y;
  return v;
};

export default function QuotaChart({ samples, start, end }: { samples: QuotaSample[]; start: number; end: number }) {
  const [hover, setHover] = useState<number | null>(null);
  const creds = [...new Set(samples.map((s) => s.credential))].sort();
  if (creds.length === 0) return <p className="muted">No quota readings yet (recorded with every agent run).</p>;

  // the axis spans the chosen range; `start` 0 ("All") starts at the first reading
  const first = Math.min(...samples.map((s) => s.ts));
  const lo = start > 0 ? start : first;
  const plotW = W - L - R, plotH = H - T - B;
  const x = (t: number) => L + ((Math.max(t, lo) - lo) / Math.max(end - lo, 1)) * plotW;
  const y = (v: number) => T + plotH - v * plotH;
  const series = creds.flatMap((c, ci) => WINDOWS.map((w) => ({
    name: `${c} · ${w.label}`, slot: ci + 1, dashed: w.key === "seven_day",
    pts: windowLine(samples.filter((s) => s.credential === c), w.key, w.reset, end),
  })));
  const ticks = [0, 0.25, 0.5, 0.75, 1];
  const span = end - lo;
  const fmtT = (t: number) => {
    const d = new Date(t * 1000);
    return span <= 2 * 86400 ? d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
      : d.toLocaleDateString([], { day: "numeric", month: "numeric" });
  };
  // ticks on whole local hours/days, at most ~8
  const off = -new Date().getTimezoneOffset() * 60;
  const step = [3600, 7200, 4 * 3600, 6 * 3600, 12 * 3600, 86400, 2 * 86400, 7 * 86400, 30 * 86400]
    .find((st) => span / st <= 8) ?? 30 * 86400;
  const xTicks: number[] = [];
  for (let t = Math.ceil((lo + off) / step) * step - off; t <= end; t += step) xTicks.push(t);
  const hoverT = hover == null ? null : lo + ((hover - L) / plotW) * span;

  return (
    <div className="viz">
      <div className="legend">
        {series.map((s) => (
          <span key={s.name}><i className={`sw-line s${s.slot}${s.dashed ? " dashed" : ""}`} />{s.name}</span>
        ))}
        <span className="muted"><i className="sw-line ref" />pool stops at {SATURATE_AT * 100}%</span>
      </div>
      <div className="viz-plot">
        <svg viewBox={`0 0 ${W} ${H}`} role="img" aria-label="Subscription quota utilization over time"
          onMouseMove={(e) => {
            const r = (e.currentTarget as SVGSVGElement).getBoundingClientRect();
            const px = ((e.clientX - r.left) / r.width) * W;
            setHover(px >= L && px <= W - R ? px : null);
          }}
          onMouseLeave={() => setHover(null)}>
          {ticks.map((v) => (
            <g key={v}>
              <line className="grid" x1={L} x2={W - R} y1={y(v)} y2={y(v)} />
              <text className="tick" x={L - 6} y={y(v) + 4} textAnchor="end">{v * 100}%</text>
            </g>
          ))}
          <line className="ref" x1={L} x2={W - R} y1={y(SATURATE_AT)} y2={y(SATURATE_AT)} />
          {xTicks.map((t) => (
            <text key={t} className="tick" x={x(t)} y={H - 6}
              textAnchor={x(t) < L + 30 ? "start" : x(t) > W - R - 30 ? "end" : "middle"}>{fmtT(t)}</text>
          ))}
          {series.map((s) => {
            const p = s.pts.filter(([t]) => t >= lo);
            const last = s.pts[s.pts.length - 1];
            return (
              <g key={s.name}>
                <polyline className={`line s${s.slot}${s.dashed ? " dashed" : ""}`}
                  points={[...(s.pts.length && s.pts[0][0] < lo ? [[lo, valueAt(s.pts, lo) ?? 0]] : []), ...p]
                    .map(([t, v]) => `${x(t)},${y(v)}`).join(" ")} />
                {last && <circle className={`dot s${s.slot}`} cx={x(last[0])} cy={y(last[1])} r={4} />}
              </g>
            );
          })}
          {hover != null && <line className="cross" x1={hover} x2={hover} y1={T} y2={T + plotH} />}
        </svg>
        {hoverT != null && (
          <div className="viz-tip" style={{ left: `${(hover! / W) * 100}%`,
            transform: hover! > W / 2 ? "translateX(calc(-100% - 12px))" : "translateX(12px)" }}>
            <b>{new Date(hoverT * 1000).toLocaleString([], { dateStyle: "short", timeStyle: "short" })}</b>
            {series.map((s) => {
              const v = valueAt(s.pts, hoverT);
              return (
                <div key={s.name}><i className={`sw-line s${s.slot}${s.dashed ? " dashed" : ""}`} /><em>{s.name}</em>
                  <span>{v == null ? "–" : `${Math.round(v * 100)}%`}</span></div>
              );
            })}
          </div>
        )}
      </div>
      <p className="muted small">
        Readings come with every agent run (and “Refresh now”); use outside the team (your own Claude sessions)
        shows up at the next reading.{" "}
        {first > lo + (end - lo) * 0.02 && <>No readings before {new Date(first * 1000).toLocaleString([], { dateStyle: "short", timeStyle: "short" })}. </>}
        {creds.map((c) => {
          const s = samples.filter((x) => x.credential === c).at(-1)!;
          const now = Date.now() / 1000;
          const cur = (v: number | null, r: number | null) => (r != null && r <= now ? "0%" : v == null ? "?" : `${Math.round(v * 100)}%`);
          return <span key={c}><b>{c}</b> now: 5 h {cur(s.five_hour, s.five_hour_reset)}
            {s.five_hour_reset && s.five_hour_reset > now && ` (resets in ${until(s.five_hour_reset)})`},
            weekly {cur(s.seven_day, s.seven_day_reset)}
            {s.seven_day_reset && s.seven_day_reset > now && ` (resets in ${until(s.seven_day_reset)})`}. </span>;
        })}
      </p>
    </div>
  );
}

export const OUTSIDE = "outside team";

/// Quota a window actually rose per bucket, split across models by their cost
/// share in that bucket (assumes quota use ~ API list cost). A rise in a bucket
/// with no team jobs (your own sessions) shows as OUTSIDE.
export function quotaByModel(usage: UsagePoint[], samples: QuotaSample[], key: "five_hour" | "seven_day",
  reset: "five_hour_reset" | "seven_day_reset", bucket: number, offset: number): UsagePoint[] {
  const bucketOf = (ts: number) => Math.floor((ts + offset) / bucket) * bucket - offset;
  const rise = new Map<number, number>();
  const byCred = new Map<string, QuotaSample[]>();
  samples.forEach((s) => byCred.set(s.credential, [...(byCred.get(s.credential) ?? []), s]));
  for (const list of byCred.values()) {
    for (let i = 1; i < list.length; i++) {
      const a = list[i - 1], b = list[i];
      const av = a[key], bv = b[key];
      if (bv == null) continue;
      // new window (reset moved on): everything in it is new use
      const fresh = a[reset] != null && b[reset] != null && b[reset]! > a[reset]!;
      const d = fresh || av == null ? bv : Math.max(0, bv - av);
      if (d > 0) rise.set(bucketOf(b.ts), (rise.get(bucketOf(b.ts)) ?? 0) + d * 100);
    }
  }
  const out: UsagePoint[] = [];
  for (const [t, d] of rise) {
    const here = usage.filter((p) => p.t === t);
    const cost = here.reduce((a, p) => a + p.cost_usd, 0);
    if (cost <= 0) out.push({ t, model: OUTSIDE, tokens: 0, cost_usd: 0, quota: d });
    else here.forEach((p) => out.push({ ...p, quota: (d * p.cost_usd) / cost }));
  }
  return out;
}
