import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { PackageSelect, defaultSelection } from "./Packages";
import type { Issue } from "./types";
import { ago, Link } from "./util";

interface Request {
  repo: string;
  key: string;
  team_state: string | null;
  pr: { id: number; url: string; title: string; author: string; branch: string };
}

/// PRs by others where I'm a reviewer (§3.5): hand one to the team, follow its passes.
export default function Reviews({ issues, onOpenIssue }: { issues: Issue[]; onOpenIssue: (key: string) => void }) {
  const [selection, setSelection] = useState(defaultSelection);
  const [requests, setRequests] = useState<Request[] | null>(null);
  const [errors, setErrors] = useState<{ repo: string; error: string }[]>([]);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const [loading, setLoading] = useState(false);
  const load = useCallback(() => {
    setLoading(true);
    invoke<{ requests: Request[]; errors: { repo: string; error: string }[] }>("review_requests")
      .then((r) => { setRequests(r.requests); setErrors(r.errors); setError(null); })
      .catch((e) => setError(String(e)))
      .finally(() => setLoading(false));
  }, []);
  useEffect(() => {
    invoke<{ requests: Request[] } | null>("cached", { name: "review_requests" })
      .then((c) => c && setRequests((r) => r ?? c.requests));
    load();
  }, [load]);

  const start = async (r: Request) => {
    setBusy(r.key);
    try {
      await invoke("start_review", { repo: r.repo, id: r.pr.id, ...selection });
      load();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(null);
    }
  };

  const reviews = issues.filter((i) => i.kind === "review");
  return (
    <>
      <div className="toolbar">
        <h3>Review requests</h3>
        <button disabled={loading} onClick={load}>{loading ? "Updating…" : "Reload"}</button>
      </div>
      <PackageSelect capability="review" value={selection} onChange={setSelection} disabled={busy !== null} />
      {error && <div className="error">{error}</div>}
      {errors.map((e) => <div key={e.repo} className="muted small">{e.repo}: {e.error}</div>)}
      {requests === null ? <p className="muted">Loading…</p> : requests.length === 0 ? (
        <p className="muted">No open PRs waiting for your review.</p>
      ) : (
        <table>
          <thead><tr><th>PR</th><th>Repo</th><th>Author</th><th>Title</th><th>Team</th><th></th></tr></thead>
          <tbody>
            {requests.map((r) => {
              const active = !!r.team_state && r.team_state !== "DONE";
              return (
                <tr key={r.key}>
                  <td><Link url={r.pr.url} label={`#${r.pr.id}`} /></td>
                  <td>{r.repo}</td>
                  <td>{r.pr.author}</td>
                  <td>{r.pr.title}</td>
                  <td>{r.team_state ? <span className={`state s-${r.team_state.toLowerCase()}`}>{r.team_state}</span> : "–"}</td>
                  <td>
                    {active
                      ? <button onClick={() => onOpenIssue(r.key)}>Open</button>
                      : <button disabled={busy === r.key} onClick={() => start(r)}>Review with team</button>}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}

      <h3>Team reviews</h3>
      {reviews.length === 0 ? <p className="muted">None yet.</p> : (
        <table className="clickable">
          <thead><tr><th>Review</th><th>State</th><th>Title</th><th>Cost</th><th>Updated</th></tr></thead>
          <tbody>
            {reviews.map((i) => (
              <tr key={i.key} onClick={() => onOpenIssue(i.key)}>
                <td>{i.key}</td>
                <td><span className={`state s-${i.state.toLowerCase()}`}>{i.state}</span></td>
                <td>{i.summary}</td>
                <td>${i.cost_usd.toFixed(3)}</td>
                <td>{ago(i.updated_at)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </>
  );
}
