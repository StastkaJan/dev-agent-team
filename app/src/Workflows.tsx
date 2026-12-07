import { useState } from "react";
import { usePackages, type Package } from "./Packages";
import { MOBILE } from "./util";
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
  { states: ["UAT_LOCAL"], title: "Browser check", actor: "agents",
    what: "Repos with uat.local: the build gate's output served to a browser on the ticket's Sample URLs, in the site's debug mode.",
    back: ["Blocker or major finding → back to Plan"] },
  { states: ["CODE_REVIEW", "VERIFY"], title: "Code review", actor: "agents", planned: true,
    what: "Whole-change review loop (same as the review track) + QA/pentest; passes straight through for now." },
  { states: ["LOCAL_REVIEW"], title: "Before PR", actor: "you",
    what: "Review the branch in the Code review tab. Nothing is pushed yet. Off with profile vcs_defaults.review_before_pr: false.",
    back: ["Request changes → manager re-plans"] },
  { states: ["PR_DRAFT"], title: "PR", actor: "agents", what: "pr_writer fills the template; squash, push, draft PR." },
  { states: ["CI_WAIT"], title: "CI", actor: "code", what: "Waits for the PR pipeline.", back: ["Red pipeline → back to Plan"] },
  { states: ["UAT"], title: "UAT", actor: "agents", what: "Repos with uat.testing_url: the CI bot's testing links checked in a browser, in the site's debug mode.",
    back: ["Blocker or major finding → back to Plan"] },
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

const LIGHT_ISSUE: Step[] = [
  ISSUE[0],
  { states: ["TRIAGE", "NEEDS_INFO"], title: "Understand", actor: "agents", what: "The lead identifies the repo and acceptance criteria; asks only blocking questions." },
  { states: ["PLANNING"], title: "Implement and check", actor: "agents", what: "One lead plans, edits source and tests, reviews its diff, and prepares PR text. Optional read-only helpers.", back: ["Host checks failures return to the lead; up to 4 attempts"] },
  ISSUE[5],
  { states: ["PR_DRAFT"], title: "Create PR", actor: "code", what: "Publish the lead's result using the existing PR integration." },
  { states: ["CI_WAIT", "UAT"], title: "CI", actor: "code", what: "Check the PR pipeline.", back: ["Failures return to the lead"] },
  { states: ["PR_READY", "PR_MONITOR"], title: "Your review", actor: "you", what: "Review the PR in the app.", back: ["Requested changes return to the lead"] },
  ISSUE[10],
];
const LIGHT_REVIEW: Step[] = [
  REVIEW[0], REVIEW[1],
  { states: ["REVIEW_LOOP"], title: "Review", actor: "agents", what: "One lead inspects the diff and affected code, verifies findings, and drafts comments. Optional read-only helpers. Claude, Codex or both, picked per run; Codex is skipped without a Codex credential." },
  REVIEW[3], REVIEW[4], REVIEW[5],
];

const ANY = ["ESCALATED", "WAITING_QUOTA", "WAITING_HOST"];

/// A package's tracks and their steps, the same choice `Workflows` makes.
const tracksOf = (p: Package) => [
  ...(p.capabilities.includes("ticket") ? [{ kind: "issue" as const, name: "Ticket → PR", steps: p.engine === "team" ? ISSUE : LIGHT_ISSUE }] : []),
  ...(p.capabilities.includes("review") ? [{ kind: "review" as const, name: "Review someone else's PR", steps: p.engine === "team" ? REVIEW : LIGHT_REVIEW }] : []),
];

/// Settings › Packages & workflows (ui.md): one package's state diagram with the runs in each
/// state; amber steps stop for you. A step opens its description and runs.
export function PackageDiagram({ pkg, issues, onOpenIssue }: { pkg: Package; issues: Issue[]; onOpenIssue: (key: string) => void }) {
  const tracks = tracksOf(pkg);
  const [kind, setKind] = useState(tracks[0]?.kind);
  const [open, setOpen] = useState<string | null>(null);
  const track = tracks.find((t) => t.kind === kind) ?? tracks[0];
  if (!track) return null;
  const mine = issues.filter((i) => (i.package ?? "team") === pkg.id && i.kind === track.kind);
  const count = (states: string[]) => mine.filter((i) => states.includes(i.state)).length;
  const step = track.steps.find((s) => s.title === open);
  const here = step ? mine.filter((i) => step.states.includes(i.state)) : [];
  return <section className="card plain diagram">
    <header><h2>{pkg.name} v{pkg.version} · state diagram</h2><span className="small muted">runs now in each state</span></header>
    {tracks.length > 1 && <div className="tabs">{tracks.map((t) =>
      <button key={t.kind} className={t.kind === track.kind ? "on" : ""} onClick={() => { setKind(t.kind); setOpen(null); }}>{t.name}</button>)}</div>}
    <div className="states">
      {track.steps.map((s, i) => <span key={s.title} className="state-hop">
        {i > 0 && <span className="arrow" aria-hidden>→</span>}
        <button className={`state-box ${s.actor === "you" ? "stop" : ""} ${open === s.title ? "on" : ""} ${s.planned ? "planned" : ""}`}
          aria-expanded={open === s.title} onClick={() => setOpen(open === s.title ? null : s.title)}>
          {s.title} <b>{count(s.states)}</b></button>
      </span>)}
    </div>
    <div className="states side">
      <span className="state-box esc">escalated <b>{count(["ESCALATED"])}</b></span>
      <span className="state-box">waiting for quota <b>{count(["WAITING_QUOTA"])}</b></span>
      <span className="state-box">waiting for a machine <b>{count(["WAITING_HOST"])}</b></span>
    </div>
    {step && <div className="state-detail">
      <span className={`actor a-${step.actor}`}>{step.actor}</span> {step.what}
      {step.back?.map((b) => <div key={b} className="loop muted small">↺ {b}</div>)}
      {here.map((x) => <div key={x.key}><a href="#" onClick={(e) => { e.preventDefault(); onOpenIssue(x.key); }}>{x.key}</a> <span className="muted">{x.summary}</span></div>)}
    </div>}
    <div className="small muted">Amber = a step that stops for you. Packages can’t drop checks below the team’s check floor. Any step can escalate or wait and resumes where it left off.</div>
  </section>;
}

export default function Workflows({ issues, onOpenIssue }: { issues: Issue[]; onOpenIssue: (key: string) => void }) {
  const { packages, error } = usePackages();
  const [open, setOpen] = useState<string | null>(null);
  const rows = packages.flatMap((p) => [
    ...(p.capabilities.includes("ticket") ? [{ p, kind: "issue" as const, name: "Ticket → PR", steps: p.engine === "team" ? ISSUE : LIGHT_ISSUE }] : []),
    ...(p.capabilities.includes("review") ? [{ p, kind: "review" as const, name: "Review someone else's PR", steps: p.engine === "team" ? REVIEW : LIGHT_REVIEW }] : []),
  ]);
  return (
    <div className="workflows">
      <p className="muted">Choose a package when starting a ticket or review. Each run keeps its package and version. {MOBILE ? "Tap" : "Click"} a row to see its flow.</p>
      {error && <div className="error">{error}</div>}
      <table className="clickable">
        <thead><tr><th>Workflow</th><th>Package</th><th>Model</th><th>Steps</th><th>Running</th><th>Escalated / waiting</th></tr></thead>
        <tbody>
          {rows.map(({ p, kind, name, steps }) => {
            const id = `${p.id}/${kind}`;
            const mine = issues.filter((i) => (i.package ?? "team") === p.id && i.kind === kind);
            const running = mine.filter((i) => i.state !== "DONE" && !ANY.includes(i.state)).length;
            const stuck = mine.filter((i) => ANY.includes(i.state)).length;
            return [
              <tr key={id} onClick={() => setOpen(open === id ? null : id)}>
                <td className="wide"><span className="caret">{open === id ? "▾" : "▸"}</span> <b>{name}</b></td>
                <td className="wide">{p.name} <span className="muted">v{p.version}</span><div className="muted small">{p.description}</div></td>
                <td data-label="Model">{p.model ?? <span className="muted">default</span>}{p.codex_model && <div className="muted small">+ {p.codex_model}</div>}</td>
                <td data-label="Steps">{steps.length}</td>
                <td data-label="Running">{running || <span className="muted">–</span>}</td>
                <td data-label="Waiting">{stuck ? <span className="state s-escalated">{stuck}</span> : <span className="muted">–</span>}</td>
              </tr>,
              open === id && <tr key={`${id}-flow`} className="flow-row"><td colSpan={6}>
                <Flow steps={steps} issues={mine} onOpenIssue={onOpenIssue} />
              </td></tr>,
            ];
          })}
        </tbody>
      </table>
      <p className="muted small">
        Any step can go to <b>ESCALATED</b> (stuck, needs your direction), <b>WAITING_QUOTA</b> (no credential left)
        or <b>WAITING_HOST</b> (its worker isn't answering or is updating)
        and resumes where it left off. Legend: <span className="actor a-code">code</span>{" "}
        <span className="actor a-agents">agents</span> <span className="actor a-you">you</span>
      </p>
    </div>
  );
}

function Flow(props: { steps: Step[]; issues: Issue[]; onOpenIssue: (k: string) => void }) {
  const [open, setOpen] = useState<string | null>(null);
  const mine = props.issues;
  const at = (s: Step) => mine.filter((i) => s.states.includes(i.state) && (i.state !== "DONE" || open === s.title));
  return (
    <section className="flow">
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
