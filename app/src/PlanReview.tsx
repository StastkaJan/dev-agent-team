import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { InboxItem } from "./types";
import { useNarrow } from "./util";
import { Sheet } from "./ReviewView";

/// The plan as the member reviews it (workflows.md › Plan review), laid out like the code review:
/// the plan and each chunk as a "file" of numbered lines, comments on lines, the plan reviewer's
/// suggestions as prefilled team comments on their chunk, the manager's questions above, a sticky
/// verdict. Approve keeps the answers; anything else goes back to the manager.
interface Suggestion { id: string; chunk: string; category: string; severity: "blocking" | "nit"; claim: string; suggestion: string; rejected_by_manager?: string }
interface Question { id: string; question: string; why: string; options?: string[] }
interface Line { kind: string; text: string }
/// `id` is the chunk id; "" is the plan-wide section.
interface Section { id: string; head: string; chips: string[]; lines: Line[] }
interface Comment {
  section: string;
  /// 1-based line in the section; null = on the section head.
  line: number | null;
  text: string;
  /// Set on a plan reviewer's suggestion: kept at submit = accepted.
  sug?: Suggestion;
}

/// Spec text, one line per source line and sentence, so a comment can point at one claim.
const sentences = (text: string): string[] =>
  String(text ?? "").split("\n").flatMap((l) => l.trim().split(/(?<=[.!?])\s+(?=[A-Z0-9`"(])/)).filter((s) => s.trim());

function sectionsOf(plan: any): Section[] {
  const head: Line[] = [
    ...sentences(plan.approach).map((text) => ({ kind: "approach", text })),
    ...(plan.merge_order?.length ? [{ kind: "merge", text: `Merge order: ${plan.merge_order.join(" → ")}` }] : []),
    ...(plan.risks ?? []).map((text: string) => ({ kind: "risk", text })),
  ];
  return [
    { id: "", head: "Plan", chips: plan.size ? [plan.size] : [], lines: head },
    ...(plan.chunks ?? []).map((c: any) => ({
      id: String(c.id), head: `${c.id}. ${c.title}`,
      chips: [c.repo, c.refactor && "refactor", c.tests ? "tests first" : "no tests"].filter(Boolean),
      lines: [
        ...sentences(c.spec).map((text) => ({ kind: "spec", text })),
        ...(c.acceptance ?? []).map((text: string) => ({ kind: "accept", text })),
        ...(c.files ?? []).map((text: string) => ({ kind: "file", text })),
      ],
    })),
  ];
}

const teamText = (s: Suggestion) => `${s.claim}\nSuggestion: ${s.suggestion}`;
const rowId = (section: string, line: number | null) => `plan-${section || "plan"}-${line ?? "head"}`;
const scrollTo = (id: string) => document.getElementById(id)?.scrollIntoView({ block: "center", behavior: "smooth" });

export default function PlanReview({ issueKey, plan: stored }: { issueKey: string; plan: any }) {
  const [card, setCard] = useState<InboxItem | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const [comments, setComments] = useState<Comment[]>([]);
  const [draft, setDraft] = useState<Comment | null>(null);
  /// The comment being edited, as it was: put back when the edit is dropped.
  const [editing, setEditing] = useState<Comment | null>(null);
  const [focus, setFocus] = useState<Comment | null>(null);
  const [summary, setSummary] = useState("");
  const [busy, setBusy] = useState(false);
  const [sent, setSent] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const narrow = useNarrow();
  const [sheet, setSheet] = useState(false);
  const [query, setQuery] = useState("");
  const [matchIndex, setMatchIndex] = useState(0);
  const searchInput = useRef<HTMLInputElement>(null);

  useEffect(() => {
    invoke<InboxItem[]>("inbox")
      .then((items) => {
        const c = items.find((i) => i.issue === issueKey && i.kind === "plan_review") ?? null;
        setCard(c);
        const chunks: any[] = (c?.body?.plan ?? stored)?.chunks ?? [];
        // A suggestion on an unknown chunk is about the whole plan.
        setComments(((c?.body?.suggestions ?? []) as Suggestion[]).map((s) => ({
          section: chunks.some((ch) => String(ch.id) === s.chunk) ? s.chunk : "", line: null, text: teamText(s), sug: s })));
      })
      .catch((e) => setError(String(e)))
      .finally(() => setLoaded(true));
  }, [issueKey]);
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

  const plan = card?.body?.plan ?? stored;
  if (!loaded) return <p className="muted">Loading plan…</p>;
  if (!plan) return <p className="muted">No plan yet.</p>;
  const sections = sectionsOf(plan);
  const questions: Question[] = card?.body?.questions ?? [];
  const answered = questions.filter((q) => answers[q.id]?.trim());
  const writable = !!card && !sent;

  const q = query.trim().toLowerCase();
  const matches = q ? sections.flatMap((s) => s.lines.flatMap((l, li) => (l.text.toLowerCase().includes(q) ? [{ s: s.id, l: li + 1 }] : []))) : [];
  const hit = matches.length ? matches[matchIndex % matches.length] : undefined;
  const moveMatch = (d: number) => {
    if (!matches.length) return;
    const i = (matchIndex + d + matches.length) % matches.length;
    setMatchIndex(i);
    scrollTo(rowId(matches[i].s, matches[i].l));
  };

  // Document order: section order, head comments first, then by line.
  const ordered = sections.flatMap((s) => comments.filter((c) => c.section === s.id).sort((a, b) => (a.line ?? 0) - (b.line ?? 0)));
  const at = focus ? ordered.indexOf(focus) : -1;
  const step = (d: 1 | -1) => {
    if (!ordered.length) return;
    const c = ordered[at < 0 ? (d > 0 ? 0 : ordered.length - 1) : (at + d + ordered.length) % ordered.length];
    setFocus(c);
    scrollTo(rowId(c.section, c.line));
  };
  const lineText = (c: { section: string; line: number | null }) => {
    const s = sections.find((x) => x.id === c.section);
    return c.line == null ? s?.head ?? "" : s?.lines[c.line - 1]?.text ?? "";
  };
  const where = (c: Comment) => `${c.section ? `chunk ${c.section}` : "plan"}${c.line != null ? `:${c.line}` : ""}`;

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
    setDraft(null); setEditing(null);
  };
  const remove = (c: Comment) => setComments(comments.filter((x) => x !== c));

  const kept = comments.filter((c) => c.sug);
  const own = comments.filter((c) => !c.sug);
  const blocked = comments.length > 0 || !!summary.trim();
  const submit = async (verdict: "approve" | "request_changes") => {
    if (!card) return;
    setBusy(true); setError(null);
    const text = JSON.stringify({
      verdict, summary,
      answers: answered.map((x) => ({ id: x.id, question: x.question, answer: answers[x.id] })),
      comments: own.map((c) => ({ chunk: c.section, text: c.line == null ? c.text : `on "${lineText(c)}": ${c.text}` })),
      // An edited suggestion is sent as the member's wording of it.
      accepted: kept.map((c) => ({ id: c.sug!.id, chunk: c.sug!.chunk, claim: c.sug!.claim,
        suggestion: c.text === teamText(c.sug!) ? c.sug!.suggestion : c.text })),
    });
    try {
      await invoke("answer", { id: card.id, text });
      setSent(verdict === "approve" ? "Approved: the team starts on the chunks." : "Sent to the manager: it revises the plan.");
      setSheet(false);
    } catch (e) { setError(String(e)); } finally { setBusy(false); }
  };

  const nav = (
    <span className="comment-nav">
      <span className="muted">{at >= 0 ? `${at + 1}/` : ""}{comments.length} comment(s)</span>
      <button disabled={!ordered.length} onClick={() => step(-1)} title="Previous comment">‹</button>
      <button disabled={!ordered.length} onClick={() => step(1)} title="Next comment">›</button>
    </span>
  );
  const verdict = <>
    {sent && <div className="ok">{sent}</div>}
    {writable && <>
      <textarea rows={3} placeholder="Overall comment for the manager…" value={summary} onChange={(e) => setSummary(e.target.value)} />
      <div className="actions">
        {!narrow && nav}
        <span className="muted small">{kept.length} suggestion(s) kept · {own.length} comment(s)</span>
        <button disabled={busy || !!draft || blocked} onClick={() => submit("approve")}
          title={blocked ? "You have comments or kept suggestions: send them with Request changes, or remove them to approve" : undefined}>
          {answered.length ? "Approve with answers" : "Approve"}
        </button>
        <button className="primary" disabled={busy || !!draft || (!blocked && answered.length === 0)} onClick={() => submit("request_changes")}>
          Request changes
        </button>
      </div>
    </>}
  </>;

  const commentRow = (c: Comment, inSheet = false) => (
    <div key={`${where(c)}-${c.text}`} className={`line-comment${c.sug ? " team" : ""}${c === focus ? " focused" : ""}`}>
      {inSheet && <div className="muted small"><code>{where(c)}</code></div>}
      {c.sug && <span className="muted small">team · {c.sug.severity} · {c.sug.category} · </span>}
      <span className="plan-comment-text">{c.text}</span>
      {c.sug?.rejected_by_manager && <div className="muted small">Manager rejected it: {c.sug.rejected_by_manager}</div>}
      {writable && <span className={inSheet ? "comment-actions" : undefined}>
        {inSheet && <button onClick={() => { setFocus(c); setSheet(false); scrollTo(rowId(c.section, c.line)); }}>show</button>}
        <button onClick={() => editComment(c)}>edit</button><button onClick={() => remove(c)}>remove</button>
      </span>}
    </div>
  );
  /// The comments under a head or line: inline on the desktop, a one-line marker on the phone.
  const under = (section: string, line: number | null) => {
    const here = comments.filter((c) => c.section === section && c.line === line);
    const editor = !narrow && draft && draft.section === section && draft.line === line && (
      <div className="line-comment editing">
        <textarea autoFocus rows={2} value={draft.text} onChange={(e) => setDraft({ ...draft, text: e.target.value })}
          placeholder={`Comment on ${where(draft)}`} aria-label={`Comment on ${where(draft)}`} />
        <div className="actions">
          <button onClick={cancelDraft}>Cancel</button>
          <button className="primary" disabled={!draft.text.trim()} onClick={addComment}>Add comment</button>
        </div>
      </div>
    );
    return <>
      {narrow && here.length > 0 && (
        <button className={`line-marker${focus && here.includes(focus) ? " focused" : ""}`}
          onClick={() => (writable ? newDraft({ section, line, text: "" }) : setFocus(here[0]))}>
          <span className="badge">{here.length}</span>
          <span className="line-marker-text">{here[0].sug ? `team · ${here[0].sug.severity} · ` : ""}{here[0].text}</span>
        </button>
      )}
      {!narrow && here.map((c) => commentRow(c))}
      {editor}
    </>;
  };

  return (
    <div className="review plan-doc" inert={busy}>
      {error && <div className="error" role="alert">{error}</div>}
      {questions.length > 0 && (
        <details className="must-read" open>
          <summary>Questions for you: {answered.length}/{questions.length} answered</summary>
          {questions.map((x) => (
            <div key={x.id} className="must-read-item plan-question">
              <div><b>{x.question}</b></div>
              {x.why && <div className="muted small">{x.why}</div>}
              {x.options?.length ? <div className="plan-options">{x.options.map((o) => (
                <button key={o} className={`chip${answers[x.id] === o ? " on" : ""}`} disabled={!writable} aria-pressed={answers[x.id] === o}
                  onClick={() => setAnswers({ ...answers, [x.id]: o })}>{o}</button>
              ))}</div> : null}
              <textarea rows={2} aria-label={`Answer to ${x.question}`} placeholder="Your answer…" disabled={!writable}
                value={answers[x.id] ?? ""} onChange={(e) => setAnswers({ ...answers, [x.id]: e.target.value })} />
            </div>
          ))}
        </details>
      )}
      <section>
        <div className="toolbar">
          <span>
            Plan{plan.size ? <> · <b>{plan.size}</b></> : null} · {sections.length - 1} chunk(s){card ? ` · ${kept.length} suggestion(s) from the plan reviewer` : ""}
            {!card && <span className="muted"> · not waiting for your approval: read-only</span>}
          </span>
        </div>
      </section>

      <div className="diff-search" role="search" aria-label="Search plan">
        <input ref={searchInput} type="search" aria-label="Search in plan" placeholder="Search in plan…" value={query}
          onChange={(e) => { setQuery(e.target.value); setMatchIndex(0); }}
          onKeyDown={(e) => {
            if (e.key === "Enter") { e.preventDefault(); moveMatch(e.shiftKey ? -1 : 1); }
            if (e.key === "Escape") { setQuery(""); setMatchIndex(0); e.currentTarget.blur(); }
          }} />
        <span role="status">{q ? `${hit ? matches.indexOf(hit) + 1 : 0}/${matches.length} lines` : ""}</span>
        <button aria-label="Previous match" title="Previous match (Shift+Enter)" disabled={!matches.length} onClick={() => moveMatch(-1)}>↑</button>
        <button aria-label="Next match" title="Next match (Enter)" disabled={!matches.length} onClick={() => moveMatch(1)}>↓</button>
      </div>

      {sections.map((s) => {
        const count = comments.filter((c) => c.section === s.id).length;
        return (
          <section key={s.id || "plan"} className="file">
            <div className="file-head plan-head-line" id={rowId(s.id, null)}>
              <b>{s.head}</b> {s.chips.map((c) => <span key={c} className="chip">{c}</span>)}
              {count > 0 && <span className="badge">{count}</span>}
              {writable && <button className="chip" onClick={() => newDraft({ section: s.id, line: null, text: "" })}>
                {s.id ? "Comment on chunk" : "Comment on plan"}</button>}
            </div>
            {under(s.id, null)}
            <div className="hunk">
              {s.lines.map((l, li) => {
                const n = li + 1;
                const current = hit?.s === s.id && hit.l === n;
                return (
                  <div key={li}>
                    <div id={rowId(s.id, n)}
                      className={`dl dl-plan plan-${l.kind}${narrow ? " dl-narrow" : ""}${q && l.text.toLowerCase().includes(q) ? " dl-search-match" : ""}${current ? " dl-search-current" : ""}`}
                      onClick={writable ? () => newDraft({ section: s.id, line: n, text: "" }) : undefined}
                      title={writable ? "Comment on this line" : undefined}>
                      <span className="ln">{n}</span>
                      <span className="plan-kind">{l.kind}</span>
                      <code>{l.text}</code>
                    </div>
                    {under(s.id, n)}
                  </div>
                );
              })}
            </div>
          </section>
        );
      })}

      {(writable || sent) && (narrow ? (
        <div className="sheet-bar">
          <button className="sheet-open" onClick={() => setSheet(true)}>{comments.length} comment(s) · Review ▴</button>
          <button disabled={!ordered.length} onClick={() => step(-1)} aria-label="Previous comment">‹</button>
          <button disabled={!ordered.length} onClick={() => step(1)} aria-label="Next comment">›</button>
        </div>
      ) : <section className="verdict">{verdict}</section>)}

      {narrow && draft && (
        <Sheet title={<>Comment on <code>{where(draft)}</code></>} onClose={cancelDraft}>
          <div className="muted small">{lineText(draft)}</div>
          {comments.filter((c) => c.section === draft.section && c.line === draft.line).map((c) => commentRow(c, true))}
          <textarea autoFocus rows={4} value={draft.text} placeholder="Your comment…" aria-label={`Comment on ${where(draft)}`}
            onChange={(e) => setDraft({ ...draft, text: e.target.value })} />
          <div className="actions">
            <button onClick={cancelDraft}>Cancel</button>
            <button className="primary" disabled={!draft.text.trim()} onClick={addComment}>Add comment</button>
          </div>
        </Sheet>
      )}
      {narrow && sheet && !draft && (
        <Sheet title="Your plan review" onClose={() => setSheet(false)}>
          {ordered.length === 0
            ? <p className="muted small">No comments yet. Tap a line in the plan to comment on it.</p>
            : ordered.map((c) => commentRow(c, true))}
          {verdict}
        </Sheet>
      )}
    </div>
  );
}
