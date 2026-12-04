import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

interface Finding {
  id: string;
  issue: string;
  repo: string | null;
  role: string | null;
  status: string | null;
  severity: string | null;
  finding: any;
}

/// Review findings for one issue, or all of them grouped by repo.
export default function Findings({ issueKey, onOpenIssue }: { issueKey?: string; onOpenIssue?: (k: string) => void }) {
  const [rows, setRows] = useState<Finding[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    invoke<Finding[]>("findings", { key: issueKey ?? null }).then(setRows).catch((e) => setError(String(e)));
  }, [issueKey]);

  if (error) return <div className="error">{error}</div>;
  if (!rows) return <p className="muted">Loading…</p>;
  if (rows.length === 0)
    return <p className="empty">No findings recorded{issueKey ? " for this issue" : ""}. Blocking findings get fixed in the chunk loop; nits land here.</p>;

  const byRepo = rows.reduce<Record<string, Finding[]>>((acc, f) => {
    (acc[f.repo ?? "?"] ??= []).push(f);
    return acc;
  }, {});
  return (
    <>
      {Object.entries(byRepo).map(([repo, list]) => (
        <section key={repo} className="card">
          <header>
            <strong>{repo}</strong>
            <span className="muted">{list.filter((f) => f.status === "deferred").length} deferred nit(s)</span>
          </header>
          <table>
            <thead>
              <tr><th>Where</th><th>Finding</th><th>Suggestion</th><th>From</th><th>Status</th></tr>
            </thead>
            <tbody>
              {list.map((f) => (
                <tr key={f.id}>
                  <td>
                    <code>{f.finding.file}{f.finding.line ? `:${f.finding.line}` : ""}</code>
                    {!issueKey && (
                      <div><a href="#" onClick={(e) => { e.preventDefault(); onOpenIssue?.(f.issue); }}>{f.issue}</a></div>
                    )}
                  </td>
                  <td>{f.finding.claim}</td>
                  <td className="muted">{f.finding.suggestion}</td>
                  <td className="muted">{f.role}</td>
                  <td><span className={`state s-${f.status}`}>{f.severity ?? f.finding.severity} · {f.status}</span></td>
                </tr>
              ))}
            </tbody>
          </table>
        </section>
      ))}
    </>
  );
}
