import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { Connection, Issue } from "./types";
import { ago } from "./util";
import { routeOf } from "./Packages";

interface Hosts { default?: { host: string }; hosts?: { name: string; drain?: boolean; reviews?: boolean; unavailable?: string | null }[] }

/// Connection and machine strip (ui.md › Runs): each connection's last test (cached 10 min by
/// dat) and each machine and whether it takes runs; refreshed with the list.
function Strip({ stamp }: { stamp: number }) {
  const [hosts, setHosts] = useState<Hosts | null>(null);
  const [conns, setConns] = useState<Connection[]>([]);
  useEffect(() => { invoke<Hosts>("hosts", { repo: null, review: null }).then(setHosts).catch(() => setHosts(null)); }, [stamp]);
  useEffect(() => { invoke<Connection[]>("connections", { fresh: null }).then(setConns).catch(() => setConns([])); }, [stamp]);
  return (
    <div className="status-strip">
      {conns.map((c) => (
        <a key={c.name} href="#/settings/connections" className={c.status === "ok" ? "ok" : "warn"} title={c.status === "ok" ? c.identity ?? "" : c.detail ?? c.status}>
          ● {c.name}{c.status === "ok" ? "" : ` ${c.status}`}
        </a>
      ))}
      {(hosts?.hosts ?? []).map((h) => (
        <span key={h.name} className={h.drain || h.unavailable ? "warn" : "ok"}>
          ● {h.name === "local" ? "this machine" : h.name}{h.drain ? " draining" : h.unavailable ? ` ${h.unavailable}` : ""}
        </span>
      ))}
      <span className="muted">updated {ago(Math.floor(stamp / 1000))}</span>
    </div>
  );
}

/// Runs grouped by who acts next (ui.md › Navigation): waiting on you · running · suspended · recently done.
const WAITING = ["NEEDS_INFO", "PLAN_REVIEW", "LOCAL_REVIEW", "MY_REVIEW", "PR_READY"];
/// Suspended: waiting on quota, a machine or an escalation (ADR 0004); an open check waits on you.
const suspended = (i: Issue) => !!i.suspension && i.suspension.kind !== "check";
const DONE_SHOWN = 10;

export function group(issues: Issue[]) {
  const by = (states: string[]) => issues.filter((i) => states.includes(i.state));
  const done = issues.filter((i) => i.state === "DONE").sort((a, b) => b.updated_at - a.updated_at).slice(0, DONE_SHOWN);
  const running = issues.filter((i) => i.state !== "DONE" && !WAITING.includes(i.state) && !suspended(i));
  return [
    { title: "Waiting on you", runs: by(WAITING) },
    { title: "Running", runs: running },
    { title: "Suspended", runs: issues.filter(suspended) },
    { title: "Recently done", runs: done },
  ];
}

export default function Runs({ issues, onOpen }: { issues: Issue[]; onOpen: (key: string) => void }) {
  const groups = group(issues);
  const [stamp, setStamp] = useState(Date.now());
  useEffect(() => setStamp(Date.now()), [issues]);
  return (
    <div className="runs">
      <h1>Runs</h1>
      <Strip stamp={stamp} />
      {issues.length === 0 && <p className="empty">No runs yet. Start one from a ticket or a review request.</p>}
      {groups.filter((g) => g.runs.length > 0).map((g) => (
        <section key={g.title}>
          <h2 className="group-title">{g.title} · {g.runs.length}</h2>
          <div className="run-list">
            {g.runs.map((r) => (
              <button key={r.key} className="run-row" onClick={() => onOpen(r.key)}>
                <span className="run-name"><b>{r.key}</b> {r.summary ?? ""}</span>
                <span className={`chip s-${r.state.toLowerCase()}`}>{r.state.toLowerCase()}</span>
                <span className="muted">{r.suspension && suspended(r) ? `${r.suspension.kind}: ${r.suspension.reason}`
                  : `${r.package}${r.package_version ? `@${r.package_version}` : ""}${r.kind === "review" ? " · review" : ` · ${routeOf(r.route, r.package)}`}`}</span>
                <span className="muted">{r.machine ?? "this machine"}{r.repo ? ` · ${r.repo}` : ""}</span>
                <span className="cost">${r.cost_usd.toFixed(2)}</span>
              </button>
            ))}
          </div>
        </section>
      ))}
    </div>
  );
}
