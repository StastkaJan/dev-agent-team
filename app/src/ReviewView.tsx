import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { parseDiff, type DiffFile, type DiffLine } from "./diff";
import { Link } from "./util";

interface Review {
  diff: string;
  base: string;
  branch: string | null;
  pr_url: string | null;
  incremental: boolean;
  pr_body: string | null;
  pr_review: boolean;
  provider?: string;
  drafts: any[];
}
interface Comment {
  file: string;
  /// null = file-level comment (anchor line not in the diff).
  line: number | null;
  text: string;
  /// "team" = drafted by the review loop (gets the profile prefix when posted).
  source?: "team";
  severity?: string;
}

const fromDrafts = (drafts: any[]): Comment[] =>
  drafts.filter((f) => f.anchor !== "outside_diff" && f.comment)
    .map((f) => ({ file: f.file, line: f.anchor === "line" ? f.line : null, text: f.comment, source: "team", severity: f.severity }));

/// Code review of the team's branch: diff, PR text, line comments, verdict.
export default function ReviewView({ issueKey }: { issueKey: string }) {
  const [review, setReview] = useState<Review | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [comments, setComments] = useState<Comment[]>([]);
  const [draft, setDraft] = useState<Comment | null>(null);
  const [summary, setSummary] = useState("");
  const [sent, setSent] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  /// Comment the prev/next buttons last jumped to.
  const [focus, setFocus] = useState<Comment | null>(null);

  const load = () =>
    invoke<Review>("review", { key: issueKey })
      .then((r) => { setReview(r); setError(null); if (r.drafts.length) setComments((c) => (c.length ? c : fromDrafts(r.drafts))); })
      .catch((e) => setError(String(e)));
  useEffect(() => { load(); }, [issueKey]);

  if (error) return <p className="muted">{error}</p>;
  if (!review) return <p className="muted">Loading diff…</p>;
  const files = parseDiff(review.diff);
  // Diff order: file order, file-level comments first, then by line.
  const ordered = files.flatMap((f) =>
    comments.filter((c) => c.file === f.path).sort((a, b) => (a.line ?? -1) - (b.line ?? -1)));
  const at = focus ? ordered.indexOf(focus) : -1;
  const step = (d: 1 | -1) => {
    if (!ordered.length) return;
    setFocus(ordered[at < 0 ? (d > 0 ? 0 : ordered.length - 1) : (at + d + ordered.length) % ordered.length]);
  };
  const nav = (
    <span className="comment-nav">
      <span className="muted">{at >= 0 ? `${at + 1}/` : ""}{comments.length} line comment(s)</span>
      <button disabled={!ordered.length} onClick={() => step(-1)} title="Previous comment">‹</button>
      <button disabled={!ordered.length} onClick={() => step(1)} title="Next comment">›</button>
    </span>
  );

  type Verdict = "approve" | "request_changes" | "comment" | "skip";
  const submit = async (verdict: Verdict) => {
    setBusy(true);
    try {
      await invoke("submit_review", { key: issueKey, verdict, summary, comments });
      setSent(review.pr_review
        ? verdict === "skip" ? "Skipped: nothing posted." : `Submitted: ${comments.length} comment(s) get posted, verdict ${verdict}.`
        : verdict === "approve"
        ? "Approved."
        : "Changes requested. The selected workflow addresses your comments and updates the PR.");
      setComments([]);
      setSummary("");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const addComment = () => {
    if (draft?.text.trim()) setComments([...comments, { ...draft, text: draft.text.trim() }]);
    setDraft(null);
  };

  return (
    <div className="review">
      {review.pr_review && review.provider === "gitlab" && <p className="muted">GitLab: “Request changes” removes your approval and posts a note; it does not set a blocking review verdict.</p>}
      <section>
        <div className="toolbar">
          <span>
            <code>{review.branch}</code> vs <code>{review.base.slice(0, 8)}</code>
            {review.incremental && <> (only what came after the last push to the PR)</>} ·{" "}
            {files.length} files, +{files.reduce((a, f) => a + f.adds, 0)} −{files.reduce((a, f) => a + f.dels, 0)}
            {review.pr_url && <> · <Link url={review.pr_url} label="PR" /></>}
          </span>
          <button onClick={load}>Reload diff</button>
        </div>
        {review.pr_body && (
          <details>
            <summary>PR description</summary>
            <pre className="text">{review.pr_body}</pre>
          </details>
        )}
      </section>

      {review.pr_review && <OutsideDiff drafts={review.drafts} />}
      {files.length === 0 && <p className="muted">No changes on the branch yet.</p>}
      {files.map((f) => (
        <FileDiff
          key={f.path}
          file={f}
          comments={comments.filter((c) => c.file === f.path)}
          focus={focus?.file === f.path ? focus : null}
          draft={draft?.file === f.path ? draft : null}
          onLine={(line) => setDraft({ file: f.path, line, text: "" })}
          onDraft={(text) => draft && setDraft({ ...draft, text })}
          onSave={addComment}
          onCancel={() => setDraft(null)}
          onDelete={(c) => setComments(comments.filter((x) => x !== c))}
          onEdit={(c) => { setComments(comments.filter((x) => x !== c)); setDraft(c); }}
        />
      ))}

      {review.pr_review ? (
        <section className="verdict">
          {sent && <div className="ok">{sent}</div>}
          <p className="muted small">
            Inline comments only, no summary comment. Comments drafted by the team are prefixed when posted. Nothing is posted before you submit.
          </p>
          <div className="actions">
            {nav}
            <button disabled={busy} onClick={() => submit("skip")}>Skip</button>
            <button disabled={busy || comments.length === 0} onClick={() => submit("comment")}>Comment only</button>
            <button disabled={busy} onClick={() => submit("approve")}>Approve</button>
            <button className="primary" disabled={busy || comments.length === 0} onClick={() => submit("request_changes")}>
              Request changes
            </button>
          </div>
        </section>
      ) : (
      <section className="verdict">
        {sent && <div className="ok">{sent}</div>}
        <textarea rows={3} placeholder="Overall comment for the team…" value={summary} onChange={(e) => setSummary(e.target.value)} />
        <div className="actions">
          {nav}
          <button disabled={busy} onClick={() => submit("approve")}>Approve</button>
          <button
            className="primary"
            disabled={busy || (!summary.trim() && comments.length === 0)}
            onClick={() => submit("request_changes")}
          >
            Request changes
          </button>
        </div>
      </section>
      )}
    </div>
  );
}

/// Verified findings that point outside the diff: can't go inline, shown for you to act on.
function OutsideDiff({ drafts }: { drafts: any[] }) {
  const out = drafts.filter((f) => f.anchor === "outside_diff");
  if (out.length === 0) return null;
  return (
    <section className="outside">
      <b>Outside the diff</b> <span className="muted small">(not posted; add a comment on a changed line if it matters)</span>
      <ul>{out.map((f) => <li key={f.id}><b>{f.severity}</b> <code>{f.file}{f.line ? `:${f.line}` : ""}</code> {f.comment}</li>)}</ul>
    </section>
  );
}

function FileDiff(props: {
  file: DiffFile;
  comments: Comment[];
  focus: Comment | null;
  draft: Comment | null;
  onLine: (line: number) => void;
  onDraft: (text: string) => void;
  onSave: () => void;
  onCancel: () => void;
  onDelete: (c: Comment) => void;
  onEdit: (c: Comment) => void;
}) {
  const { file, comments, draft, focus } = props;
  const [open, setOpen] = useState(true);
  const ref = useRef<HTMLElement>(null);
  useEffect(() => { if (focus) setOpen(true); }, [focus]);
  useEffect(() => {
    if (focus && open) ref.current?.querySelector(".focused")?.scrollIntoView({ block: "center", behavior: "smooth" });
  }, [focus, open]);
  const lineNo = (l: DiffLine) => l.new ?? l.old ?? 0;
  return (
    <section className="file" ref={ref}>
      <div className="file-head" onClick={() => setOpen(!open)}>
        <span className="caret">{open ? "▾" : "▸"}</span> <b>{file.path}</b>{" "}
        <span className="add-n">+{file.adds}</span> <span className="del-n">−{file.dels}</span>
        {comments.length > 0 && <span className="badge">{comments.length}</span>}
      </div>
      {open && comments.filter((c) => c.line == null).map((c, ci) => (
        <div key={`f${ci}`} className={`line-comment${c === focus ? " focused" : ""}`}>
          <span className="muted small">file · </span>{c.text} <button onClick={() => props.onEdit(c)}>edit</button><button onClick={() => props.onDelete(c)}>remove</button>
        </div>
      ))}
      {open && draft && draft.line == null && (
        <div className="line-comment editing">
          <textarea autoFocus rows={2} value={draft.text} onChange={(e) => props.onDraft(e.target.value)} />
          <div className="actions">
            <button onClick={props.onCancel}>Cancel</button>
            <button className="primary" onClick={props.onSave}>Save comment</button>
          </div>
        </div>
      )}
      {open && file.hunks.map((h, hi) => (
        <div key={hi} className="hunk">
          <div className="hunk-head">{h.header}</div>
          {h.lines.map((l, li) => {
            const n = lineNo(l);
            const here = comments.filter((c) => c.line === n && l.kind !== "del");
            return (
              <div key={li}>
                <div className={`dl dl-${l.kind}`} onClick={() => props.onLine(n)} title="Comment on this line">
                  <span className="ln">{l.old ?? ""}</span>
                  <span className="ln">{l.new ?? ""}</span>
                  <span className="sign">{l.kind === "add" ? "+" : l.kind === "del" ? "−" : " "}</span>
                  <code>{l.text || " "}</code>
                </div>
                {here.map((c, ci) => (
                  <div key={ci} className={`line-comment${c === focus ? " focused" : ""}`}>
                    {c.source === "team" && <span className="muted small">team · {c.severity} · </span>}
                    {c.text} <button onClick={() => props.onEdit(c)}>edit</button><button onClick={() => props.onDelete(c)}>remove</button>
                  </div>
                ))}
                {draft && draft.line === n && l.kind !== "del" && (
                  <div className="line-comment editing">
                    <textarea autoFocus rows={2} value={draft.text} onChange={(e) => props.onDraft(e.target.value)}
                      placeholder={`Comment on ${file.path}:${n}`} />
                    <div className="actions">
                      <button onClick={props.onCancel}>Cancel</button>
                      <button className="primary" onClick={props.onSave}>Add comment</button>
                    </div>
                  </div>
                )}
              </div>
            );
          })}
        </div>
      ))}
    </section>
  );
}
