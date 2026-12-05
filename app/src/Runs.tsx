import type { Issue } from "./types";

/// Runs grouped by who acts next (ui.md › Navigation): waiting on you · running · suspended · recently done.
const WAITING = ["NEEDS_INFO", "PLAN_REVIEW", "LOCAL_REVIEW", "MY_REVIEW", "PR_READY"];
const SUSPENDED = ["ESCALATED", "WAITING_QUOTA", "WAITING_HOST"];
const DONE_SHOWN = 10;

export function group(issues: Issue[]) {
  const by = (states: string[]) => issues.filter((i) => states.includes(i.state));
  const done = issues.filter((i) => i.state === "DONE").sort((a, b) => b.updated_at - a.updated_at).slice(0, DONE_SHOWN);
  const running = issues.filter((i) => i.state !== "DONE" && !WAITING.includes(i.state) && !SUSPENDED.includes(i.state));
  return [
    { title: "Waiting on you", runs: by(WAITING) },
    { title: "Running", runs: running },
    { title: "Suspended", runs: by(SUSPENDED) },
    { title: "Recently done", runs: done },
  ];
}

export default function Runs({ issues, onOpen }: { issues: Issue[]; onOpen: (key: string) => void }) {
  const groups = group(issues);
  return (
    <div className="runs">
      <h1>Runs</h1>
      {issues.length === 0 && <p className="empty">No runs yet. Start one from a ticket or a review request.</p>}
      {groups.filter((g) => g.runs.length > 0).map((g) => (
        <section key={g.title}>
          <h2 className="group-title">{g.title} · {g.runs.length}</h2>
          <div className="run-list">
            {g.runs.map((r) => (
              <button key={r.key} className="run-row" onClick={() => onOpen(r.key)}>
                <span className="run-name"><b>{r.key}</b> {r.summary ?? ""}</span>
                <span className={`chip s-${r.state.toLowerCase()}`}>{r.state.toLowerCase()}</span>
                <span className="muted">{r.package}{r.kind === "review" ? " · review" : ""}</span>
                <span className="muted">{r.repo ?? ""}</span>
                <span className="cost">${r.cost_usd.toFixed(2)}</span>
              </button>
            ))}
          </div>
        </section>
      ))}
    </div>
  );
}
