import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { parseDiff, searchDiff, type DiffFile, type DiffLine, type DiffMatch, type Hunk } from "./diff";
import { Link, useNarrow } from "./util";
import { buildSnippets, hunkStart, openedIds, pieceKey, type Snippet, type Tier } from "./guided";
import GuidedReview from "./GuidedReview";

/// A writable peer's diff in a multi-repo run.
interface RepoReview { repo: string; diff: string; base: string; branch: string | null; pr_url: string | null; since?: string | null; error?: string }
/// ADR 0018: a chunk's acceptance criteria, the test hunks and code hunks its commits wrote.
interface TraceChunk { chunk: string; criteria: string[]; tests: string[]; hunks: string[] }
interface Gate { repo: string; name: string; ok: boolean; ts: number }
interface Review {
  diff: string;
  base: string;
  branch: string | null;
  pr_url: string | null;
  incremental: boolean;
  pr_body: string | null;
  /// ADR 0039 Intent step: the PR's title and the linked ticket.
  pr_title?: string | null;
  ticket?: { key: string; title?: string | null; url?: string | null } | null;
  /// Review track: findings the verifier rejected.
  rejected?: any[];
  pr_review: boolean;
  provider?: string;
  drafts: any[];
  /// Review track: comments posted on an earlier pass and still open (ADR 0031).
  still_open?: StillOpen[];
  /// Review track: CI as the pass read it ("green", "running", "no status", "failed: <url>").
  ci?: string | null;
  checks?: { name: string; ok: boolean | null; tail: string }[];
  /// Review track: why the browser check didn't run.
  uat_not_run?: string | null;
  /// Review track: the browser check ran on `pages` pages and reported `findings` (before the verifier).
  uat_ran?: { pages: number; findings: number } | null;
  /// Review track: the PR head this diff is of.
  head?: string | null;
  /// The hunks with their risk tier (ADR 0018); issue runs need every must-read one opened to approve, PR reviews only show it.
  tiers?: Tier[];
  /// What the tiers or structure signals couldn't cover.
  tiers_missing?: string[];
  /// Issue runs: criterion → tests → hunks; `untraced` hunks no tested chunk wrote.
  trace?: { chunks: TraceChunk[]; untraced: string[] } | null;
  /// Issue runs: each repo's latest result per gate, and the evidence the pack lacks.
  evidence?: Gate[];
  evidence_missing?: string[];
  /// "worktree": a local issue run; "pr": the full PR diff at the current pass;
  /// "checkpoint": a worker issue run's last commit fetched back to this machine.
  scope: "worktree" | "pr" | "checkpoint";
  since?: string | null;
  checkpoint?: string | null;
  /// Multi-repo runs: the writable peers' diffs, and the primary's name.
  peers?: RepoReview[];
  repo?: string | null;
}
interface StillOpen { id: string; file: string; line: number | null; text: string; note?: string | null }
type PreviousAction = { action: "leave" | "reply" | "resolve"; text: string };

interface Comment {
  file: string;
  /// null = file-level comment (anchor line not in the diff).
  line: number | null;
  text: string;
  /// "team" = drafted by the review loop (gets the profile prefix when posted).
  source?: "team";
  severity?: string;
  /// Multi-repo runs: the repo whose diff `file` belongs to.
  repo?: string;
}

const fromDrafts = (drafts: any[]): Comment[] =>
  drafts.filter((f) => f.anchor !== "outside_diff" && f.comment)
    .map((f) => ({ file: f.file, line: f.anchor === "line" ? f.line : null, text: f.comment, source: f.source === "carried" ? undefined : "team", severity: f.severity, repo: f.repo }));

/// Code review of the team's branch: diff, PR text, line comments, verdict.
export default function ReviewView({ issueKey, preview }: { issueKey: string; preview?: { repo: string; id: number } }) {
  const [review, setReview] = useState<Review | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [comments, setComments] = useState<Comment[]>([]);
  const [draft, setDraft] = useState<Comment | null>(null);
  /// The comment being edited, as it was: put back when the edit is dropped.
  const [editing, setEditing] = useState<Comment | null>(null);
  const [summary, setSummary] = useState("");
  /// What to do with each earlier comment still open: leave (default), reply on its thread, resolve.
  const [previous, setPrevious] = useState<Record<string, PreviousAction>>({});
  const [sent, setSent] = useState<string | null>(null);
  /// Must-read hunk ids opened from the panel (ADR 0018), multi-repo runs: the approval sends them.
  const [opened, setOpened] = useState<string[]>([]);
  /// Guided (ADR 0039): pieces of hunks shown in a step; a hunk is opened when all its pieces were.
  const [seenPieces, setSeenPieces] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);
  /// Comment the prev/next buttons last jumped to.
  const [focus, setFocus] = useState<Comment | null>(null);
  /// Phone: comments and the verdict live in a bottom sheet; the diff gets the whole width.
  const narrow = useNarrow();
  const [sheet, setSheet] = useState(false);
  /// PR reviews: Guided (ADR 0039 steps over function snippets, safe and reviewed changes filtered) or the classic Full diff; last choice kept.
  const [mode, setModeState] = useState<"guided" | "full">(() => localStorage.getItem("dat.prReviewMode") === "full" ? "full" : "guided");
  const setMode = (m: "guided" | "full") => { localStorage.setItem("dat.prReviewMode", m); setModeState(m); };

  const load = () =>
    invoke<Review>(preview ? "review_preview" : "review", preview ?? { key: issueKey })
      .then((r) => { setReview(r); setError(null); if (r.drafts.length) setComments((c) => (c.length ? c : fromDrafts(r.drafts))); })
      .catch((e) => setError(String(e)));
  useEffect(() => { load(); }, [issueKey, preview?.repo, preview?.id]);

  /// Multi-repo runs: which repo's diff is shown (the primary's name, or a peer's).
  const [picked, setPicked] = useState<string | null>(null);
  const multi = !!review?.peers?.length;
  const active = review?.peers?.find((p) => p.repo === picked);
  const shown = active ?? review;
  const activeRepo = multi ? active?.repo ?? review?.repo ?? "" : undefined;
  /// A comment on the diff shown; one with no repo is on the primary's.
  const onShown = (c: Comment) => !multi || (c.repo ?? review?.repo) === activeRepo;
  const files = useMemo(() => parseDiff(shown?.diff ?? ""), [shown?.diff]);
  const [query, setQuery] = useState("");
  const [matchIndex, setMatchIndex] = useState(0);
  const searchInput = useRef<HTMLInputElement>(null);
  const matches = useMemo(() => searchDiff(files, query), [files, query]);
  const hit = matches[matchIndex % (matches.length || 1)];
  const moveMatch = (direction: number) => setMatchIndex((i) => (i + direction + matches.length) % (matches.length || 1));
  useEffect(() => {
    const find = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "f") {
        event.preventDefault();
        searchInput.current?.focus();
        searchInput.current?.select();
      }
    };
    document.addEventListener("keydown", find);
    return () => document.removeEventListener("keydown", find);
  }, []);
  const [highlighted, setHighlighted] = useState<{ files: DiffFile[]; html: string[][][] } | null>(null);
  useEffect(() => {
    if (!files.length) return;
    const worker = new Worker(new URL("./review-highlight.worker.ts", import.meta.url), { type: "module" });
    let active = true;
    worker.onmessage = ({ data }: MessageEvent<string[][][]>) => {
      if (active) setHighlighted({ files, html: data });
      worker.terminate();
    };
    worker.onerror = () => worker.terminate();
    worker.postMessage(files);
    return () => { active = false; worker.terminate(); };
  }, [files]);

  if (error && !review) return <p className="muted">{error}</p>;
  if (!review) return <p className="muted">Loading diff…</p>;
  // Diff order: file order, file-level comments first, then by line.
  const ordered = files.flatMap((f) =>
    comments.filter((c) => c.file === f.path && onShown(c)).sort((a, b) => (a.line ?? -1) - (b.line ?? -1)));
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
    setSent(null);
    try {
      setError(null);
      if (preview) await invoke("submit_pr_review", { ...preview, verdict, comments, head: review.head ?? "" });
      else await invoke("submit_review", { key: issueKey, verdict, summary, comments, head: review.head ?? null,
        previous_actions: Object.entries(previous).filter(([, a]) => a.action !== "leave").map(([id, a]) => ({ id, ...a })), opened: openedAll });
      setSent(review.pr_review
        ? verdict === "skip" ? "Skipped: nothing posted." : preview
          ? `Posted ${comments.length} comment(s), verdict ${verdict}.`
          : `Submitted: ${comments.length} comment(s) get posted, verdict ${verdict}.`
        : verdict === "approve"
        ? "Approved."
        : "Changes requested. The selected workflow addresses your comments and updates the PR.");
      setComments([]);
      setSummary("");
      setPrevious({});
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const stillOpen = !preview ? review.still_open ?? [] : [];
  const earlier = stillOpen.length > 0 && (
    <details className="still-open" open>
      <summary>Still open from last review ({stillOpen.length})</summary>
      {stillOpen.map((p) => {
        const a = previous[p.id] ?? { action: "leave", text: "" };
        const set = (next: Partial<PreviousAction>) => setPrevious({ ...previous, [p.id]: { ...a, ...next } });
        return (
          <div key={p.id} className="still-open-item">
            <div className="small"><code>{p.file}{p.line != null ? `:${p.line}` : ""}</code> {p.text}</div>
            {p.note && <div className="muted small">Reviewer: {p.note}</div>}
            <label className="small">
              <select aria-label={`What to do with ${p.id}`} value={a.action}
                onChange={(e) => set({ action: e.target.value as PreviousAction["action"] })}>
                <option value="leave">Leave (post nothing)</option>
                <option value="reply">Reply on its thread</option>
                <option value="resolve">Resolve</option>
              </select>
            </label>
            {a.action === "reply" && (
              <textarea rows={2} aria-label={`Reply to ${p.id}`} placeholder="Still not addressed: …"
                value={a.text} onChange={(e) => set({ text: e.target.value })} />
            )}
          </div>
        );
      })}
    </details>
  );

  // Someone else's PR: the pack is a view (Guided tab), never a gate on Approve.
  const guided = !preview && (!review.pr_review || mode === "guided");
  const tiers = guided ? review.tiers ?? [] : [];
  // ADR 0039: a stepper over function snippets; multi-repo runs keep the must-read list over the whole diff.
  const stepper = guided && !multi && tiers.length > 0;
  const snippets = stepper ? buildSnippets(files, tiers) : null;
  const mustRead = tiers.filter((t) => t.tier === "must-read");
  const openedAll = stepper ? openedIds(tiers, seenPieces) : opened;
  const unopened = mustRead.filter((t) => !openedAll.includes(t.id));
  const openHunk = (t: Tier) => {
    setOpened((o) => (o.includes(t.id) ? o : [...o, t.id]));
    (document.getElementById(`hunk-${t.id}`) ?? document.getElementById(`file-${t.file}`))?.scrollIntoView({ block: "start", behavior: "smooth" });
  };
  const tierPanel = guided && !stepper && (tiers.length > 0 || (review.tiers_missing?.length ?? 0) > 0) && (
    <details className="must-read" open={unopened.length > 0}>
      <summary>
        Must-read: {mustRead.length - unopened.length}/{mustRead.length} opened
        <span className="muted small"> · {tiers.filter((t) => t.tier === "skim").length} skim · {tiers.filter((t) => t.tier === "skip").length} skip</span>
      </summary>
      {mustRead.map((t) => (
        <div key={t.id} className="must-read-item">
          <button className={opened.includes(t.id) ? undefined : "primary"} onClick={() => openHunk(t)}
            aria-label={`Open ${t.id}`}>{opened.includes(t.id) ? "Opened" : "Open"}</button>{" "}
          <code>{t.id}</code> <span className="muted small">{t.reasons.join(" · ")}</span>
        </div>
      ))}
      {review.tiers_missing?.map((m) => <div key={m} className="muted small">Missing: {m}</div>)}
    </details>
  );

  const hunkLink = (id: string) => {
    const t = tiers.find((x) => x.id === id);
    return t ? <button key={id} className="link" onClick={() => openHunk(t)}>{id}</button> : <code key={id}>{id}</code>;
  };
  const ids = (list: string[]) => list.map((id, i) => <span key={id}>{i > 0 && ", "}{hunkLink(id)}</span>);
  const trace = !preview && !review.pr_review ? review.trace : null;
  const tracePanel = trace && (
    <details className="must-read" open={trace.untraced.length > 0}>
      <summary>
        Trace: {trace.chunks.length} chunk(s)
        {trace.untraced.length > 0 && <span className="gap"> · {trace.untraced.length} hunk(s) not explained by any test</span>}
      </summary>
      {trace.chunks.map((c) => (
        <div key={c.chunk} className="must-read-item">
          <strong>Chunk {c.chunk}</strong>
          <ul>{c.criteria.length ? c.criteria.map((a) => <li key={a}>{a}</li>) : <li className="gap">Gap: no acceptance criterion</li>}</ul>
          <div>→ Tests: {c.tests.length ? ids(c.tests) : <span className="gap">Gap: no test</span>}</div>
          <div>→ Code: {c.hunks.length ? ids(c.hunks) : <span className="muted">none</span>}</div>
        </div>
      ))}
      {trace.untraced.length > 0 && <div className="must-read-item"><span className="gap">Not explained by any test:</span> {ids(trace.untraced)}</div>}
    </details>
  );
  const evidence = !preview && !review.pr_review ? review.evidence ?? [] : [];
  const evidencePanel = (evidence.length > 0 || (review.evidence_missing?.length ?? 0) > 0) && !preview && !review.pr_review && (
    <details className="must-read">
      <summary>Evidence: {evidence.filter((g) => g.ok).length}/{evidence.length} gates passed</summary>
      {evidence.map((g) => (
        <div key={`${g.repo}/${g.name}`} className="must-read-item">
          <span className={g.ok ? "ok" : "gap"}>{g.ok ? "passed" : "failed"}</span> {review.peers?.length ? `${g.repo}: ` : ""}<code>{g.name}</code>
          <span className="muted small"> · {new Date(g.ts * 1000).toLocaleString()}</span>
        </div>
      ))}
      {review.evidence_missing?.map((m) => <div key={m} className="muted small">Missing: {m}</div>)}
    </details>
  );

  const ciFailed = review.ci?.startsWith("failed: ") ? review.ci.slice("failed: ".length) : null;
  const flags = review.pr_review && (<>
    {review.ci && review.ci !== "green" && (
      <div className="error" role="status">
        {ciFailed ? <>CI failed: <Link url={ciFailed} label="failing job" /></> : `CI ${review.ci} on this head.`}
      </div>
    )}
    {review.checks?.filter((c) => c.ok === false).map((c) => (
      <details key={c.name} className="error" role="status">
        <summary>Check <code>{c.name}</code> failed on this head.</summary>
        <pre className="small">{c.tail}</pre>
      </details>
    ))}
    {!!review.checks?.some((c) => c.ok) && (
      <div className="muted small">Checks passed: {review.checks.filter((c) => c.ok).map((c) => c.name).join(", ")}</div>
    )}
    {review.checks?.filter((c) => c.ok === null).map((c) => <div key={c.name} className="muted small">Checks not run: {c.tail}</div>)}
    {review.uat_not_run && <div className="muted small">Browser check not run: {review.uat_not_run}</div>}
    {review.uat_ran && <div className="muted small">Browser check ran on {review.uat_ran.pages} page(s): {review.uat_ran.findings} finding(s) reported, checked by the verifier (kept ones are under Findings).</div>}
  </>);

  const verdict = review.pr_review ? <>
    {sent && <div className="ok">{sent}</div>}
    {earlier}
    <p className="muted small">
      Inline comments only, no summary comment. Comments drafted by the team are prefixed when posted. Nothing is posted before you submit.
    </p>
    <div className="actions">
      {!narrow && nav}
      <button disabled={busy || !!draft} onClick={() => submit("skip")}>Skip</button>
      <button disabled={busy || !!draft || comments.length === 0} onClick={() => submit("comment")}>Comment only</button>
      <button disabled={busy || !!draft} title={unopened.length ? `${unopened.length} must-read hunk(s) not opened` : undefined}
        onClick={() => (!unopened.length || confirm(`${unopened.length} must-read hunk(s) not opened. Approve anyway?`)) && submit("approve")}>
        {unopened.length ? `Approve (${unopened.length} must-read unopened)` : "Approve"}</button>
      <button className="primary" disabled={busy || !!draft || comments.length === 0} onClick={() => submit("request_changes")}>
        Request changes
      </button>
    </div>
  </> : <>
    {sent && <div className="ok">{sent}</div>}
    <textarea rows={3} placeholder="Overall comment for the team…" value={summary} onChange={(e) => setSummary(e.target.value)} />
    <div className="actions">
      {!narrow && nav}
      <button disabled={busy || !!draft || unopened.length > 0} onClick={() => submit("approve")}
        title={unopened.length ? `Open the ${unopened.length} must-read hunk(s) first` : undefined}>
        {unopened.length ? `Approve (${unopened.length} must-read unopened)` : "Approve"}</button>
      <button
        className="primary"
        disabled={busy || !!draft || (!summary.trim() && comments.length === 0)}
        onClick={() => submit("request_changes")}
      >
        Request changes
      </button>
    </div>
  </>;

  const restored = () => (editing ? [...comments, editing] : comments);
  /// Whether the open draft may go: nothing typed (or an unchanged edit), or the user agrees.
  const mayDrop = () => !draft?.text.trim() || draft.text === editing?.text || confirm("Discard the comment you're writing?");
  const editComment = (c: Comment) => {
    if (!mayDrop()) return;
    setComments(restored().filter((x) => x !== c)); setEditing(c); setDraft(c);
  };
  const newDraft = (d: Comment) => { if (!mayDrop()) return; setComments(restored()); setEditing(null); setDraft(d); };
  const cancelDraft = () => { setComments(restored()); setEditing(null); setDraft(null); };

  const addComment = () => {
    if (draft?.text.trim()) setComments([...comments, { ...draft, text: draft.text.trim() }]);
    setDraft(null);
    setEditing(null);
  };

  /// ADR 0039: one snippet = its pieces of the diff, each shown as a hunk under the snippet's title.
  const renderSnippet = (sn: Snippet) => {
    const f = files[sn.pieces[0]?.fi ?? -1];
    if (!f) return <p className="muted small">{sn.file}: no lines in the diff.</p>;
    const hunks = sn.pieces.map((p) => {
      const lines = f.hunks[p.hi].lines.slice(p.from, p.to);
      const nums = lines.map((l) => l.new ?? l.old ?? 0).filter((n) => n > 0);
      return { header: `${sn.symbol} · lines ${Math.min(...nums)}–${Math.max(...nums)}`, lines };
    });
    const file = { ...f, hunks, adds: hunks.flatMap((h) => h.lines).filter((l) => l.kind === "add").length, dels: hunks.flatMap((h) => h.lines).filter((l) => l.kind === "del").length };
    const lineSet = new Set(hunks.flatMap((h) => h.lines).filter((l) => l.kind !== "del").map((l) => l.new));
    const mine = (c: Comment | null) => c && c.file === sn.file && (c.line == null || lineSet.has(c.line)) && onShown(c) ? c : null;
    return (
      <FileDiff
        key={sn.key}
        title={`${sn.file} › ${sn.symbol}`}
        tier={sn.filtered ? "skip" : sn.tier}
        reasons={sn.filtered ? [sn.filtered] : sn.reasons}
        file={file}
        highlighted={highlighted?.files === files ? sn.pieces.map((p) => highlighted.html[p.fi][p.hi].slice(p.from, p.to)) : undefined}
        comments={comments.filter((c) => mine(c))}
        focus={mine(focus)}
        draft={!narrow ? mine(draft) : null}
        narrow={narrow}
        onLine={(line) => newDraft({ file: sn.file, line, text: "", repo: activeRepo })}
        onDraft={(text) => draft && setDraft({ ...draft, text })}
        onSave={addComment}
        onCancel={cancelDraft}
        onDelete={(c) => setComments(comments.filter((x) => x !== c))}
        onEdit={editComment}
      />
    );
  };

  /// ADR 0039 Findings: the diff lines around a finding's line (±4), commentable like a snippet.
  const renderAround = (path: string, line: number) => {
    const fi = files.findIndex((f) => f.path === path);
    const f = files[fi];
    for (const [hi, h] of (f?.hunks ?? []).entries()) {
      const li = h.lines.findIndex((l) => l.new === line && l.kind !== "del");
      if (li < 0) continue;
      const from = Math.max(0, li - 4);
      const to = Math.min(h.lines.length, li + 5);
      const lines = h.lines.slice(from, to);
      const near = new Set(lines.filter((l) => l.kind !== "del").map((l) => l.new));
      const mine = (c: Comment | null) => c && c.file === path && c.line != null && near.has(c.line) && onShown(c) ? c : null;
      return (
        <FileDiff
          key={`${path}:${line}`}
          title={`${path}:${line}`}
          file={{ ...f, hunks: [{ header: `lines ${lines.find((l) => l.new)?.new ?? line}–${[...lines].reverse().find((l) => l.new)?.new ?? line}`, lines }], adds: lines.filter((l) => l.kind === "add").length, dels: lines.filter((l) => l.kind === "del").length }}
          highlighted={highlighted?.files === files ? [highlighted.html[fi][hi].slice(from, to)] : undefined}
          comments={comments.filter((c) => mine(c))}
          focus={mine(focus)}
          draft={!narrow ? mine(draft) : null}
          narrow={narrow}
          onLine={(l) => newDraft({ file: path, line: l, text: "", repo: activeRepo })}
          onDraft={(text) => draft && setDraft({ ...draft, text })}
          onSave={addComment}
          onCancel={cancelDraft}
          onDelete={(c) => setComments(comments.filter((x) => x !== c))}
          onEdit={editComment}
        />
      );
    }
    return <p className="muted small">Line {line} isn't in the diff.</p>;
  };

  return (
    <div className="review" inert={busy}>
      {error && <div className="error" role="alert">{error}</div>}
      {flags}
      {review.pr_review && !preview && (
        <div className="repo-tabs" role="tablist" aria-label="Review view">
          {(["guided", "full"] as const).map((m) => (
            <button key={m} role="tab" aria-selected={mode === m} className={mode === m ? "primary" : undefined} onClick={() => setMode(m)}>
              {m === "guided" ? "Guided" : "Full diff"}
            </button>
          ))}
        </div>
      )}
      {tierPanel}
      {!stepper && tracePanel}
      {!stepper && evidencePanel}
      {review.pr_review && review.provider === "gitlab" && <p className="muted">GitLab: “Request changes” removes your approval and posts a note; it does not set a blocking review verdict.</p>}
      <section>
        <div className="toolbar">
          <span>
            {multi && <span className="repo-tabs" role="tablist" aria-label="Repository">
              {[review.repo ?? "", ...review.peers!.map((p) => p.repo)].map((name) => (
                <button key={name} role="tab" aria-selected={name === activeRepo} className={name === activeRepo ? "primary" : undefined}
                  onClick={() => setPicked(name === review.repo ? null : name)}>
                  {name} <span className="muted small">{comments.filter((c) => (c.repo ?? review.repo) === name).length || ""}</span>
                </button>
              ))}{" "}
            </span>}
            <code>{shown!.branch}</code> vs <code>{preview ? shown!.base : shown!.base.slice(0, 8)}</code>
            {!preview && review.scope === "pr" && <> (the full PR diff at the team's current pass{review.since ? <>; that pass looked only at commits since <code>{review.since.slice(0, 8)}</code></> : null})</>}
            {review.scope === "checkpoint" && <> (the last checkpoint fetched from the worker, <code>{review.checkpoint?.slice(0, 8)}</code>)</>}
            {review.scope === "worktree" && review.incremental && <> (only what came after the last push to the PR)</>} ·{" "}
            {files.length} files, +{files.reduce((a, f) => a + f.adds, 0)} −{files.reduce((a, f) => a + f.dels, 0)}
            {shown!.pr_url && <> · <Link url={shown!.pr_url} label="PR" /></>}
          </span>
          <button onClick={load}>Reload diff</button>
        </div>
        {review.pr_body && !stepper && (
          <details>
            <summary>PR description</summary>
            <pre className="text">{review.pr_body}</pre>
          </details>
        )}
      </section>

      {!stepper && <div className="diff-search" role="search" aria-label="Search diff">
        <input ref={searchInput} type="search" aria-label="Search in diff" placeholder="Search in diff…" value={query}
          onChange={(e) => { setQuery(e.target.value); setMatchIndex(0); }}
          onKeyDown={(e) => {
            if (e.key === "Enter") { e.preventDefault(); moveMatch(e.shiftKey ? -1 : 1); }
            if (e.key === "Escape") { setQuery(""); setMatchIndex(0); e.currentTarget.blur(); }
          }} />
        <span role="status">{query ? `${hit ? matches.indexOf(hit) + 1 : 0}/${matches.length} lines` : ""}</span>
        <button aria-label="Previous match" title="Previous match (Shift+Enter)" disabled={!matches.length} onClick={() => moveMatch(-1)}>↑</button>
        <button aria-label="Next match" title="Next match (Enter)" disabled={!matches.length} onClick={() => moveMatch(1)}>↓</button>
      </div>}
      {review.pr_review && <OutsideDiff drafts={review.drafts} />}
      {active?.error && <p className="error" role="alert">{active.repo}: {active.error}</p>}
      {files.length === 0 && !active?.error && <p className="muted">No changes on the branch yet.</p>}
      {snippets && <GuidedReview
        title={review.pr_title ?? null} ticket={review.ticket ?? null} body={review.pr_body}
        snippets={snippets} shown={seenPieces}
        onShow={(sn) => setSeenPieces((old) => sn.pieces.every((p) => old.has(pieceKey(p))) ? old : new Set([...old, ...sn.pieces.map(pieceKey)]))}
        renderSnippet={renderSnippet}
        trace={tracePanel || null} traceWhy={review.pr_review ? "no trace for someone else's PR (it has no chunks)" : "this run built no trace"}
        findings={review.drafts} rejected={review.rejected ?? []} renderAround={renderAround}
        noEvidence={review.pr_review ? !review.ci && !review.checks?.length && !review.uat_not_run && !review.uat_ran : !evidencePanel}
        evidence={review.pr_review ? flags || <p className="muted small">CI green, no checks configured.</p> : evidencePanel || <p className="muted small">No gate results yet.</p>}
        missing={review.tiers_missing ?? []}
      />}
      {!snippets && files.map((f, fi) => (
        <FileDiff
          key={f.path}
          anchor={`file-${f.path}`}
          file={f}
          query={query.toLowerCase()}
          searchHit={hit?.file === fi ? hit : undefined}
          highlighted={highlighted?.files === files ? highlighted.html[fi] : undefined}
          comments={comments.filter((c) => c.file === f.path && onShown(c))}
          focus={focus?.file === f.path ? focus : null}
          draft={!narrow && draft?.file === f.path ? draft : null}
          narrow={narrow}
          onLine={(line) => newDraft({ file: f.path, line, text: "", repo: activeRepo })}
          onDraft={(text) => draft && setDraft({ ...draft, text })}
          onSave={addComment}
          onCancel={cancelDraft}
          onDelete={(c) => setComments(comments.filter((x) => x !== c))}
          onEdit={editComment}
        />
      ))}

      {narrow ? (
        <div className="sheet-bar">
          <button className="sheet-open" onClick={() => setSheet(true)}>{comments.length} comment(s) · Review ▴</button>
          <button disabled={!ordered.length} onClick={() => step(-1)} aria-label="Previous comment">‹</button>
          <button disabled={!ordered.length} onClick={() => step(1)} aria-label="Next comment">›</button>
        </div>
      ) : <section className="verdict">{verdict}</section>}

      {narrow && draft && (
        <Sheet title={<>Comment on <code>{draft.file}{draft.line != null ? `:${draft.line}` : ""}</code></>} onClose={cancelDraft}>
          {comments.filter((c) => c.file === draft.file && c.line === draft.line && onShown(c)).map((c, i) => (
            <CommentRow key={i} c={c} onEdit={() => editComment(c)}
              onDelete={() => setComments(comments.filter((x) => x !== c))} />
          ))}
          <textarea autoFocus rows={4} value={draft.text} placeholder="Your comment…"
            onChange={(e) => setDraft({ ...draft, text: e.target.value })} />
          <div className="actions">
            <button onClick={cancelDraft}>Cancel</button>
            <button className="primary" disabled={!draft.text.trim()} onClick={addComment}>Add comment</button>
          </div>
        </Sheet>
      )}
      {narrow && sheet && !draft && (
        <Sheet title="Your review" onClose={() => setSheet(false)}>
          {ordered.length === 0
            ? <p className="muted small">No comments yet. Tap a line in the diff to comment on it.</p>
            : ordered.map((c, i) => (
              <CommentRow key={i} c={c} where onShow={() => { setPicked(c.repo && c.repo !== review.repo ? c.repo : null); setFocus(c); setSheet(false); }}
                onEdit={() => editComment(c)}
                onDelete={() => setComments(comments.filter((x) => x !== c))} />
            ))}
          {verdict}
        </Sheet>
      )}
    </div>
  );
}

/// Phone: a panel over the bottom of the screen; tapping above it closes it.
export function Sheet({ title, onClose, children }: { title: React.ReactNode; onClose: () => void; children: React.ReactNode }) {
  return (
    <div className="sheet-backdrop" onClick={onClose}>
      <div className="sheet" role="dialog" aria-modal onClick={(e) => e.stopPropagation()}>
        <header className="sheet-head">
          <b>{title}</b>
          <button onClick={onClose} aria-label="Close">×</button>
        </header>
        <div className="sheet-body">{children}</div>
      </div>
    </div>
  );
}

function CommentRow({ c, where, onShow, onEdit, onDelete }: {
  c: Comment; where?: boolean; onShow?: () => void; onEdit: () => void; onDelete: () => void;
}) {
  return (
    <div className="line-comment">
      {where && <div className="muted small"><code>{c.repo ? `${c.repo}: ` : ""}{c.file}{c.line != null ? `:${c.line}` : ""}</code></div>}
      {c.source === "team" && <span className="muted small">team · {c.severity} · </span>}
      {c.text}
      <div className="comment-actions">
        {onShow && <button onClick={onShow}>show</button>}
        <button onClick={onEdit}>edit</button>
        <button onClick={onDelete}>remove</button>
      </div>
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
  /// Guided snippets: `file › definition` instead of the path.
  title?: string;
  defaultOpen?: boolean;
  tier?: "must-read" | "skim" | "skip";
  reasons?: string[];
  /// Element id to scroll to; whole files use `file-<path>`, guided snippets `hunk-<tier id>`.
  anchor?: string;
  query?: string;
  searchHit?: DiffMatch;
  highlighted?: string[][];
  comments: Comment[];
  focus: Comment | null;
  draft: Comment | null;
  onLine?: (line: number | null) => void;
  onDraft: (text: string) => void;
  onSave: () => void;
  onCancel: () => void;
  onDelete: (c: Comment) => void;
  onEdit: (c: Comment) => void;
  narrow?: boolean;
}) {
  const { file, highlighted, comments, draft, focus, narrow, query, searchHit } = props;
  const [open, setOpen] = useState(props.defaultOpen ?? true);
  // Reuse the code elements so typing a comment does not replace every row's syntax spans.
  const code = useMemo(() => file.hunks.map((h, hi) => h.lines.map((l, li) => highlighted
    ? <code dangerouslySetInnerHTML={{ __html: highlighted[hi][li] || " " }} />
    : <code>{l.text || " "}</code>)), [file, highlighted]);
  const ref = useRef<HTMLElement>(null);
  useEffect(() => { if (focus) setOpen(true); }, [focus]);
  useEffect(() => {
    if (focus && open) ref.current?.querySelector(".focused")?.scrollIntoView({ block: "center", behavior: "smooth" });
  }, [focus, open]);
  useEffect(() => { if (searchHit) setOpen(true); }, [searchHit]);
  useEffect(() => {
    if (searchHit && open) ref.current?.querySelector(".dl-search-current")?.scrollIntoView({ block: "center" });
  }, [searchHit, open]);
  const lineNo = (l: DiffLine) => l.new ?? l.old ?? 0;
  return (
    <section className="file" ref={ref} id={props.anchor}>
      <div className="file-head" onClick={() => setOpen(!open)}>
        <span className="caret">{open ? "▾" : "▸"}</span> <b>{props.title ?? file.path}</b>{" "}
        <span className="add-n">+{file.adds}</span> <span className="del-n">−{file.dels}</span>
        {props.tier && <span className={`chip tier-${props.tier}`}>{props.tier}</span>}
        {props.reasons?.length ? <span className="muted small"> {props.reasons.join(" · ")}</span> : null}
        {comments.length > 0 && <span className="badge">{comments.length}</span>}
        {props.onLine && <button className="chip" onClick={(e) => { e.stopPropagation(); setOpen(true); props.onLine?.(null); }}>Comment on file</button>}
      </div>
      {open && narrow && comments.filter((c) => c.line == null).map((c, ci) => (
        <Marker key={`f${ci}`} comments={[c]} focus={focus} label="file" onClick={() => props.onEdit(c)} />
      ))}
      {open && !narrow && comments.filter((c) => c.line == null).map((c, ci) => (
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
                <div className={`dl dl-${l.kind}${narrow ? " dl-narrow" : ""}${query && l.text.toLowerCase().includes(query) ? " dl-search-match" : ""}${searchHit?.hunk === hi && searchHit.line === li ? " dl-search-current" : ""}`} onClick={() => l.kind !== "del" && props.onLine?.(n)} title={props.onLine && l.kind !== "del" ? "Comment on this line" : undefined}>
                  {narrow ? <span className="ln">{l.new ?? l.old ?? ""}</span> : <>
                    <span className="ln">{l.old ?? ""}</span>
                    <span className="ln">{l.new ?? ""}</span>
                  </>}
                  <span className="sign">{l.kind === "add" ? "+" : l.kind === "del" ? "−" : " "}</span>
                  {code[hi][li]}
                </div>
                {narrow && here.length > 0 && <Marker comments={here} focus={focus} onClick={() => props.onLine?.(n)} />}
                {!narrow && here.map((c, ci) => (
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

/// Phone: a one-line stand-in for the comments on a line; tapping opens them in the sheet.
function Marker({ comments, focus, label, onClick }: { comments: Comment[]; focus: Comment | null; label?: string; onClick: () => void }) {
  return (
    <button className={`line-marker${focus && comments.includes(focus) ? " focused" : ""}`} onClick={onClick}>
      <span className="badge">{comments.length}</span>
      <span className="line-marker-text">{label ? `${label} · ` : ""}{comments[0].text}</span>
    </button>
  );
}
