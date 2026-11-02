import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { StartButton, type Selection } from "./Packages";
import type { Issue } from "./types";
import { Link, Runs } from "./util";

interface Request {
  repo: string;
  key: string;
  team_state: string | null;
  pr: { id: number; url: string; title: string; author: string; branch: string };
}

/// PRs by others where I'm a reviewer (§3.5): hand one to the team, follow its passes.
export default function Reviews({ issues, onOpenIssue }: { issues: Issue[]; onOpenIssue: (key: string) => void }) {
  const [requests, setRequests] = useState<Request[] | null>(null);
  const [errors, setErrors] = useState<{ repo: string; error: string }[]>([]);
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

  const start = async (r: Request, selection: Selection) => {
    await invoke("start_review", { repo: r.repo, id: r.pr.id, ...selection });
    load();
  };

  const reviews = issues.filter((i) => i.kind === "review");
  const running = reviews.filter((i) => i.state !== "DONE");
  const finished = reviews.filter((i) => i.state === "DONE");
  const isActive = (r: Request) => !!r.team_state && r.team_state !== "DONE";
  const sorted = requests && [...requests].sort((a, b) => +isActive(b) - +isActive(a));
  return (
    <>
      {running.length > 0 && <>
        <h3>Running</h3>
        <Runs runs={running} label="Review" onOpen={onOpenIssue} />
      </>}
      <div className="toolbar">
        <h3>Review requests</h3>
        <button disabled={loading} onClick={load}>{loading ? "Updating…" : "Reload"}</button>
      </div>
      {error && <div className="error">{error}</div>}
      {errors.map((e) => <div key={e.repo} className="muted small">{e.repo}: {e.error}</div>)}
      {sorted === null ? <p className="muted">Loading…</p> : sorted.length === 0 ? (
        <p className="muted">No open PRs waiting for your review.</p>
      ) : (
        <table>
          <thead><tr><th>PR</th><th>Repo</th><th>Author</th><th>Title</th><th>Team</th><th></th></tr></thead>
          <tbody>
            {sorted.map((r) => {
              const active = isActive(r);
              return (
                <tr key={r.key}>
                  <td><Link url={r.pr.url} label={`#${r.pr.id}`} /></td>
                  <td>{r.repo}</td>
                  <td data-label="by">{r.pr.author}</td>
                  <td className="wide">{r.pr.title}</td>
                  <td>{r.team_state ? <span className={`state s-${r.team_state.toLowerCase()}`}>{r.team_state}</span> : "–"}</td>
                  <td>
                    {active
                      ? <button onClick={() => onOpenIssue(r.key)}>Open</button>
                      : <StartButton capability="review" label="Review with team" title={`Review #${r.pr.id}: ${r.pr.title}`} repo={r.repo}
                          onStart={(s) => start(r, s)} />}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}

      <h3>Finished reviews</h3>
      {finished.length === 0 ? <p className="muted">None yet.</p> : <Runs runs={finished} label="Review" onOpen={onOpenIssue} />}
    </>
  );
}
