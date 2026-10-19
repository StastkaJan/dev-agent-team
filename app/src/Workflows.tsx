import { useState } from "react";
import type { Issue } from "./types";

type Actor = "code" | "agents" | "you";
interface Step {
  states: string[];
  title: string;
  actor: Actor;
  what: string;
  back?: string[];
  planned?: boolean;
}

// ponytail: hand-kept in sync with flow.rs / review.rs and ARCHITECTURE.md §3, §3.5.
const ISSUE: Step[] = [
  { states: ["DETECTED"], title: "Detected", actor: "code", what: "Trigger comment on the ticket or “Send to dev team”." },
  { states: ["TRIAGE", "NEEDS_INFO"], title: "Triage", actor: "agents",
    what: "refiner: is the ticket ready? Repo, acceptance criteria, required fields.",
    back: ["Missing info → asks you (NEEDS_INFO), re-triages on your answer"] },
  { states: ["PLANNING", "PLAN_REVIEW"], title: "Plan", actor: "agents",
    what: "scout brief, manager splits the work into chunks.",
    back: ["Big ticket → you approve or correct the plan (PLAN_REVIEW)"] },
  { states: ["CHUNKS"], title: "Chunks", actor: "agents",
    what: "Per chunk: test_author writes failing tests → test_reviewer → implementer → gates green → chunk_reviewer.",
    back: ["Reviewer ⇄ author max 2 rounds, then manager tiebreak", "Gate failures: up to 3 fix rounds"] },
  { states: ["CODE_REVIEW", "VERIFY"], title: "Code review", actor: "agents", planned: true,
    what: "Whole-change review loop (same as the review track) + QA/pentest; passes straight through for now." },
  { states: ["PR_DRAFT"], title: "PR", actor: "agents", what: "pr_writer fills the template; squash, push, draft PR." },
  { states: ["CI_WAIT"], title: "CI", actor: "code", what: "Waits for the PR pipeline.", back: ["Red pipeline → back to Plan"] },
  { states: ["UAT"], title: "UAT", actor: "agents", planned: true, what: "Acceptance criteria on the testing URL in a browser." },
  { states: ["PR_READY", "PR_MONITOR"], title: "Your review", actor: "you",
    what: "Jira comment + inbox ping. Review in the app's Code review tab.",
    back: ["Request changes → manager re-plans, PR updated"] },
  { states: ["DONE"], title: "Done", actor: "code", what: "PR merged or declined." },
];

const REVIEW: Step[] = [
  { states: ["DETECTED"], title: "Detected", actor: "code",
    what: "“Review with team” on a review request, `dat review <repo> <id>`, or automatically with profile review.auto." },
  { states: ["REVIEW_CONTEXT"], title: "Context", actor: "code",
    what: "Checks out the PR head, merge base, ticket from branch/title, CI status. After new commits: only the commits since your last review." },
  { states: ["REVIEW_LOOP"], title: "Review rounds", actor: "agents",
    what: "Round 1: code_reviewer passes, one lens each, independent: correctness, blast radius, ticket fit, simplicity (+ security when the diff touches it). Every finding → verifier in a fresh context: real, relevant, own severity, duplicate. Rounds 2+: gap_hunter sees what's known and rejected and must find what was missed, starting with changed files nobody opened.",
    back: ["Another round until one adds no new blocker/major and every changed file was opened (min 2, max 4 rounds)",
           "Cap reached while still finding things → flagged: PR probably needs rework"] },
  { states: ["MY_REVIEW"], title: "Your review", actor: "you",
    what: "Drafted inline comments in the Code review tab: edit, delete, add. Approve / Request changes / Comment only / Skip. Nothing is posted before this." },
  { states: ["REVIEW_WATCH"], title: "Posted, watching", actor: "code",
    what: "Posts inline comments only (team-drafted ones carry the profile's prefix), sets your verdict.",
    back: ["New commits → Context again (incremental pass, re-checks your previous comments)"] },
  { states: ["DONE"], title: "Done", actor: "code", what: "PR merged or declined." },
];

const ANY = ["ESCALATED", "WAITING_QUOTA"];

export default function Workflows({ issues, onOpenIssue }: { issues: Issue[]; onOpenIssue: (key: string) => void }) {
  return (
    <div className="workflows">
      <Flow name="Ticket → PR" kind="issue" steps={ISSUE} issues={issues} onOpenIssue={onOpenIssue} />
      <Flow name="Review someone else's PR" kind="review" steps={REVIEW} issues={issues} onOpenIssue={onOpenIssue} />
      <p className="muted small">
        Any step can go to <b>ESCALATED</b> (stuck, needs your direction) or <b>WAITING_QUOTA</b> (no credential left)
        and resumes where it left off. Legend: <span className="actor a-code">code</span>{" "}
        <span className="actor a-agents">agents</span> <span className="actor a-you">you</span>
      </p>
    </div>
  );
}

function Flow(props: { name: string; kind: Issue["kind"]; steps: Step[]; issues: Issue[]; onOpenIssue: (k: string) => void }) {
  const [open, setOpen] = useState<string | null>(null);
  const mine = props.issues.filter((i) => i.kind === props.kind);
  const at = (s: Step) => mine.filter((i) => s.states.includes(i.state) && (i.state !== "DONE" || open === s.title));
  const stuck = mine.filter((i) => ANY.includes(i.state));
  return (
    <section className="flow">
      <h3>{props.name} {stuck.length > 0 && <span className="state s-escalated">{stuck.length} escalated / waiting</span>}</h3>
      <div className="lane">
        {props.steps.map((s, i) => {
          const here = at(s);
          const live = here.length > 0 && !s.states.includes("DONE");
          return (
            <div key={s.title} className="lane-item">
              {i > 0 && <span className="arrow">→</span>}
              <div className={`step ${live ? "live" : ""} ${s.planned ? "planned" : ""}`}
                onClick={() => setOpen(open === s.title ? null : s.title)}>
                <header>
                  <b>{s.title}</b>
                  {live && <span className="badge">{here.length}</span>}
                </header>
                <span className={`actor a-${s.actor}`}>{s.actor}</span>
                {s.planned && <span className="muted small"> planned</span>}
                <p>{s.what}</p>
                {s.back?.map((b) => <p key={b} className="loop">↺ {b}</p>)}
                {open === s.title && here.map((x) => (
                  <div key={x.key} className="step-item" onClick={(e) => { e.stopPropagation(); props.onOpenIssue(x.key); }}>
                    {x.key} <span className="muted">{x.summary}</span>
                  </div>
                ))}
              </div>
            </div>
          );
        })}
      </div>
    </section>
  );
}
