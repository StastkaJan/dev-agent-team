import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { InboxItem } from "./types";

/// The plan as the member approves it (workflows.md › Plan review): chunks as cards, the plan
/// reviewer's suggestions on their chunk (apply or leave), the manager's questions with answers,
/// a comment per chunk. Approve keeps the answers; anything else goes back to the manager.
interface Suggestion { id: string; chunk: string; category: string; severity: "blocking" | "nit"; claim: string; suggestion: string; rejected_by_manager?: string }
interface Question { id: string; question: string; why: string; options?: string[] }

export default function PlanReview({ issueKey, plan: stored }: { issueKey: string; plan: any }) {
  const [card, setCard] = useState<InboxItem | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const [comments, setComments] = useState<Record<string, string>>({});
  const [open, setOpen] = useState<Record<string, boolean>>({});
  const [applied, setApplied] = useState<Record<string, boolean>>({});
  const [summary, setSummary] = useState("");
  const [busy, setBusy] = useState(false);
  const [sent, setSent] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    invoke<InboxItem[]>("inbox")
      .then((items) => setCard(items.find((i) => i.issue === issueKey && i.kind === "plan_review") ?? null))
      .catch((e) => setError(String(e)))
      .finally(() => setLoaded(true));
  }, [issueKey]);

  const plan = card?.body?.plan ?? stored;
  if (!loaded) return <p className="muted">Loading plan…</p>;
  if (!plan) return <p className="muted">No plan yet.</p>;
  const suggestions: Suggestion[] = card?.body?.suggestions ?? [];
  const questions: Question[] = card?.body?.questions ?? [];
  const chunks: any[] = plan.chunks ?? [];
  const forChunk = (id: string) => suggestions.filter((s) => s.chunk === id);
  const planWide = suggestions.filter((s) => !s.chunk || !chunks.some((c) => c.id === s.chunk));

  const appliedList = suggestions.filter((s) => applied[s.id]);
  const commentList = Object.entries(comments).filter(([, t]) => t.trim()).map(([chunk, text]) => ({ chunk, text }));
  const changes = appliedList.length > 0 || commentList.length > 0 || summary.trim().length > 0;
  const answered = questions.filter((q) => answers[q.id]?.trim());

  const submit = async (verdict: "approve" | "request_changes") => {
    if (!card) return;
    setBusy(true); setError(null);
    const text = JSON.stringify({
      verdict, summary,
      answers: answered.map((q) => ({ id: q.id, question: q.question, answer: answers[q.id] })),
      comments: commentList, accepted: appliedList,
    });
    try {
      await invoke("answer", { id: card.id, text });
      setSent(verdict === "approve" ? "Approved: the team starts on the chunks." : "Sent to the manager: it revises the plan.");
    } catch (e) { setError(String(e)); } finally { setBusy(false); }
  };

  const suggestionRow = (s: Suggestion) => (
    <div key={s.id} className={`suggestion sev-${s.severity}`}>
      <div className="small">
        <span className="chip">{s.category}</span> <b>{s.severity}</b> {s.claim}
      </div>
      <div className="small">Suggestion: {s.suggestion}</div>
      {s.rejected_by_manager && <div className="muted small">Manager rejected it: {s.rejected_by_manager}</div>}
      {card && <label className="small"><input type="checkbox" checked={!!applied[s.id]}
        onChange={(e) => setApplied({ ...applied, [s.id]: e.target.checked })} /> Ask the manager to apply it</label>}
    </div>
  );

  return (
    <div className="plan-review" inert={busy}>
      {error && <div className="error" role="alert">{error}</div>}
      {sent && <div className="ok">{sent}</div>}
      <section className="plan-head">
        <p><b>Approach</b> ({plan.size}): {plan.approach}</p>
        {plan.risks?.length > 0 && <p className="muted small">Risks: {plan.risks.join("; ")}</p>}
        {!card && <p className="muted small">Not waiting for your approval: shown read-only.</p>}
      </section>

      {questions.length > 0 && (
        <section className="plan-questions">
          <h3>Questions for you ({answered.length}/{questions.length} answered)</h3>
          {questions.map((q) => (
            <div key={q.id} className="question">
              <div><b>{q.question}</b></div>
              <div className="muted small">{q.why}</div>
              {q.options?.length ? <div className="options">{q.options.map((o) => (
                <button key={o} className={answers[q.id] === o ? "primary" : undefined} disabled={!card}
                  onClick={() => setAnswers({ ...answers, [q.id]: o })}>{o}</button>
              ))}</div> : null}
              <textarea rows={2} aria-label={`Answer to ${q.question}`} placeholder="Your answer…" disabled={!card}
                value={answers[q.id] ?? ""} onChange={(e) => setAnswers({ ...answers, [q.id]: e.target.value })} />
            </div>
          ))}
        </section>
      )}

      {planWide.length > 0 && <section><h3>Plan review: the whole plan</h3>{planWide.map(suggestionRow)}</section>}

      <section className="plan-chunks">
        <h3>Chunks ({chunks.length})</h3>
        {chunks.map((c) => (
          <div key={c.id} className="chunk-card">
            <header>
              <b>{c.id}. {c.title}</b>
              <span>
                {c.repo && <span className="chip">{c.repo}</span>}{" "}
                {c.refactor ? <span className="chip">refactor</span> : null}{" "}
                <span className="chip">{c.tests ? "tests first" : "no tests"}</span>
              </span>
            </header>
            <p>{c.spec}</p>
            {c.acceptance?.length > 0 && <ul className="small">{c.acceptance.map((a: string, i: number) => <li key={i}>{a}</li>)}</ul>}
            {c.files?.length > 0 && <div className="muted small">Files: {c.files.map((f: string) => <code key={f}>{f} </code>)}</div>}
            {forChunk(c.id).map(suggestionRow)}
            {card && (open[c.id] || comments[c.id]
              ? <textarea rows={2} autoFocus aria-label={`Comment on chunk ${c.id}`} placeholder={`What to change in chunk ${c.id}…`}
                  value={comments[c.id] ?? ""} onChange={(e) => setComments({ ...comments, [c.id]: e.target.value })} />
              : <button className="chip" onClick={() => setOpen({ ...open, [c.id]: true })}>Comment on chunk</button>)}
          </div>
        ))}
      </section>

      {card && (
        <section className="verdict">
          <textarea rows={2} placeholder="Overall comment for the manager…" value={summary} onChange={(e) => setSummary(e.target.value)} />
          <div className="actions">
            <span className="muted small">{appliedList.length} suggestion(s) to apply · {commentList.length} chunk comment(s)</span>
            <button disabled={busy || changes} onClick={() => submit("approve")}
              title={changes ? "You asked for changes: send them to the manager" : undefined}>
              {answered.length ? "Approve with answers" : "Approve"}
            </button>
            <button className="primary" disabled={busy || (!changes && answered.length === 0)} onClick={() => submit("request_changes")}>
              Send to manager
            </button>
          </div>
        </section>
      )}
    </div>
  );
}
