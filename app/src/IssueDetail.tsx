import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { IssueDetail as Detail, Event } from "./types";
import { ago, Link, ModelUsage, MOBILE, num, POLL_MS, QuotaUsed, time } from "./util";
import { Code } from "./Code";
import JobView from "./JobView";
import ReviewView from "./ReviewView";
import Findings from "./Findings";
import PlanReview from "./PlanReview";
import { HostSelect, routeOf } from "./Packages";
import { viaText } from "./reasons";

const hostName = (h: any): string => h === "local" ? "this machine" : h.worker;

/// Only before the run has work: a worktree stays on the machine that has it.
function MoveRun({ issueKey, review, onMoved }: { issueKey: string; review: boolean; onMoved: () => void }) {
  const [host, setHost] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const move = async () => {
    setBusy(true); setError(null);
    try { await invoke("move_run", { key: issueKey, host }); setHost(""); onMoved(); }
    catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };
  return <>
    <HostSelect capability={review ? "review" : "ticket"} withDefault={false} value={host} onChange={setHost} disabled={busy} />
    {host && <button disabled={busy} onClick={move}>{busy ? "Moving…" : "Move"}</button>}
    {error && <div role="alert" className="error">{error}</div>}
  </>;
}

export default function IssueDetail({ issueKey, onBack, initialView }: { issueKey: string; onBack: () => void; initialView?: string }) {
  const [d, setD] = useState<Detail | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [stopping, setStopping] = useState(false);
  const [stopError, setStopError] = useState<string | null>(null);
  const [job, setJob] = useState<string | null>(null);
  const [reload, setReload] = useState(0);
  type View = "overview" | "timeline" | "plan" | "review" | "findings";
  const [view, setView] = useState<View>((["timeline", "plan", "review", "findings"].includes(initialView ?? "") ? initialView : "overview") as View);

  useEffect(() => {
    const load = () =>
      invoke<Detail>("issue_detail", { key: issueKey })
        .then((v) => { setD(v); setError(null); })
        .catch((e) => setError(String(e)));
    load();
    const t = setInterval(load, POLL_MS);
    // The phone polls slowly: also reload on the host's changes and on reconnecting.
    const unlisten = MOBILE ? listen("inbox-changed", load) : null;
    return () => { clearInterval(t); unlisten?.then((f) => f()); };
  }, [issueKey, reload]);

  useEffect(() => { setStopping(false); setStopError(null); }, [issueKey]);

  if (error) return <div className="error">{error}</div>;
  if (!d) return <p className="muted">Loading…</p>;
  const ctx = d.ctx ?? {};
  const issue = ctx.issue ?? {};
  const chunks: any[] = ctx.plan?.chunks ?? [];
  const finished = new Set(d.events.filter((e) => e.kind === "job_finished").map((e) => e.job_id));
  const running = d.events.filter((e) => e.kind === "job_started" && e.job_id && !finished.has(e.job_id));

  return (
    <div className="detail">
      <a href="#/runs" className="backlink" onClick={(e) => { e.preventDefault(); onBack(); }}>← Runs</a>
      <header className="run-head">
        <div>
          <h1>{d.key}{issue.summary || ctx.review?.info?.title ? <span className="title"> · {issue.summary ?? ctx.review?.info?.title}</span> : null}</h1>
          <div className="muted small">
            <span className={`chip s-${d.state.toLowerCase()}`}>{d.state.toLowerCase()}</span>{" · "}
            {ctx.review ? "" : `route ${routeOf(ctx.route, ctx.package?.id)} · `}{d.worker ?? "this machine"}
            {" · "}{ctx.package?.id ?? "team"}{ctx.package?.version ? `@${ctx.package.version}` : ""}
            {ctx.repo ? ` · ${ctx.repo}` : ""} · ${d.cost_usd.toFixed(2)} so far
            {d.suspension && d.suspension.kind !== "check" ? ` · suspended (${d.suspension.kind}), resumes ${d.suspension.resume.toLowerCase()}` : ""}
          </div>
        </div>
        <div className="actions">
          {d.state !== "DONE" && <button disabled={stopping} onClick={async () => {
            setStopping(true); setStopError(null);
            try { await invoke("stop_action", { key: issueKey }); }
            catch (e) { setStopError(String(e)); setStopping(false); }
          }}>{stopping ? "Stopping…" : "Stop"}</button>}
        </div>
      </header>
      {stopError && <div role="alert" className="error">{stopError}</div>}
      {ctx.note && <div className="note">{ctx.note}</div>}
      {running.map((e) => (
        <div key={e.job_id} className="running" onClick={() => setJob(e.job_id)}>
          <span className="live">●</span> <b>{e.data.role}</b> is working ({ago(e.ts)}) · watch live →
        </div>
      ))}
      {job && <JobView id={job} onClose={() => setJob(null)} />}
      <nav className="tabs" aria-label="Run">
        <button className={view === "overview" ? "on" : ""} onClick={() => setView("overview")}>Overview</button>
        <button className={view === "timeline" ? "on" : ""} onClick={() => setView("timeline")}>Timeline</button>
        {(ctx.plan || d.state === "PLAN_REVIEW") && <button className={view === "plan" ? "on" : ""} onClick={() => setView("plan")}>
          Plan{d.state === "PLAN_REVIEW" && <span className="badge">!</span>}</button>}
        <button className={view === "review" ? "on" : ""} onClick={() => setView("review")}>Code review</button>
        <button className={view === "findings" ? "on" : ""} onClick={() => setView("findings")}>Findings</button>
      </nav>
      {view === "plan" && <PlanReview issueKey={d.key} plan={ctx.plan} />}
      {view === "review" && <ReviewView issueKey={d.key} />}
      {view === "findings" && <Findings issueKey={d.key} />}
      {view === "overview" && <>
      <div className="cards-2">
        <section className="card plain">
          <h3>{ctx.review ? "Pull request" : `Issue ${issue.key ?? d.key}`}</h3>
          {issue.description ? <pre className="text small">{issue.description}</pre> : <p className="muted small">No description.</p>}
          {ctx.acceptance?.length > 0 && <><div className="muted small">Acceptance</div>
            <ul className="small">{ctx.acceptance.map((a: string, i: number) => <li key={i}>{a}</li>)}</ul></>}
          {ctx.answers?.length > 0 && <><div className="muted small">Your answers</div>
            <ul className="small">{ctx.answers.map((a: string, i: number) => <li key={i}>{a}</li>)}</ul></>}
        </section>
        <section className="card plain">
          <h3>{ctx.plan ? (d.state === "PLAN_REVIEW" ? "Plan waiting for you" : "Plan") : "Plan"}</h3>
          {ctx.plan ? <>
            <p className="small">{ctx.plan.approach} <span className="muted">({ctx.plan.size})</span></p>
            <ol className="chunks small">
              {chunks.map((c, i) => {
                const status = i < ctx.chunk_idx ? "done" : i === ctx.chunk_idx && d.state === "CHUNKS" ? "active" : "todo";
                return <li key={c.id} className={`chunk c-${status}`}>{c.title} <span className="muted">
                  {status === "active" ? `· in progress: ${ctx.chunk_step || "starting"}` : status === "done" ? "· done" : ""}</span></li>;
              })}
            </ol>
          </> : <p className="muted small">No plan yet.</p>}
        </section>
      </div>
      <section className="card plain">
      <h3>Details</h3>
      <dl className="kv">
        <dt>Issue</dt><dd><Link url={issue.url} /></dd>
        <dt>Pull request</dt><dd>{ctx.pr ? <Link url={ctx.pr.url} /> : <span className="muted">not yet</span>}</dd>
        <dt>Package</dt><dd>{ctx.package?.id ?? "team"} · v{ctx.package?.version ?? 1}{ctx.package?.subagents ? " · subagents allowed" : ""}{ctx.package?.codex ? (ctx.package.claude === false ? " · Codex only" : " · + Codex") : ""}</dd>
        <dt>Repo</dt><dd>{ctx.repo ?? <span className="muted">not chosen</span>}</dd>
        <dt>Host</dt>
        <dd>
          {ctx.host ? hostName(ctx.host) : <span className="muted">default, not decided yet</span>}
          {ctx.host_choice === "default" ? "" : " · chosen"}
          {d.state !== "DONE" && (ctx.worktree || ctx.worktree_intent
            ? <> <span className="muted">stays on {ctx.host ? hostName(ctx.host) : "its machine"}: it has a worktree there</span></>
            : <MoveRun issueKey={d.key} review={!!ctx.review} onMoved={() => setReload((n) => n + 1)} />)}
        </dd>
        <dt>Branch</dt><dd><code>{ctx.branch ?? "–"}</code></dd>
        <dt>Worktree</dt><dd><code>{ctx.worktree ?? "–"}</code></dd>
        <dt>Machine</dt>
        <dd>
          {d.worker ? <>worker <code>{d.worker}</code></> : "this laptop"}
          {d.worker && d.worker_link?.via && <span className="muted"> · {viaText(d.worker_link, Date.now() / 1000)}</span>}
          {d.cancel_pending && (d.cancel_pending_why
            ? <div className="stale small">
              Stopped here; {d.cancel_pending} refused the cancel, so the job may still run there: {d.cancel_pending_why}
            </div>
            : <div className="stale small">
              Stopped here; cancel pending on {d.cancel_pending}: it goes out when {d.cancel_pending} is reachable again
            </div>
          )}
        </dd>
        {d.prev_state && <><dt>Previous state</dt><dd>{d.prev_state}</dd></>}
        <dt>Started</dt><dd>{time(d.created_at)}</dd>
        <dt>Last change</dt><dd>{ago(d.updated_at)}</dd>
        <dt>Agent cost</dt><dd>${d.cost_usd.toFixed(3)}</dd>
        <dt>Tokens</dt>
        <dd>
          {num(d.tokens.total)}{" "}
          <span className="muted">
            (in {num(d.tokens.input)}, out {num(d.tokens.output)}, cache read {num(d.tokens.cache_read)},
            cache write {num(d.tokens.cache_write)})
          </span>
        </dd>
        <dt>By model</dt><dd><ModelUsage models={d.models} /></dd>
        <dt>Quota used</dt><dd><QuotaUsed q={d.quota} /> <span className="muted small">estimate</span></dd>
      </dl>

      </section>
      </>}
      {view === "timeline" && <>
      <section>
        <h3>Timeline <span className="muted small">click a job for its transcript, input and output</span></h3>
        <ul className="timeline">
          {d.events.filter((e) => e.kind !== "job_started" || !finished.has(e.job_id)).map((e, i) => (
            <TimelineRow key={i} e={e} onOpen={setJob} />
          ))}
        </ul>
      </section>
      </>}
    </div>
  );
}

function TimelineRow({ e, onOpen }: { e: Event; onOpen: (id: string) => void }) {
  const x = e.data ?? {};
  let text: React.ReactNode;
  switch (e.kind) {
    case "state":
      text = <><b>{x.from} → {x.to}</b>{x.note && <span className="muted"> {x.note}</span>}</>;
      break;
    case "job_started":
      text = <span className="muted">{x.role} running ({x.credential})</span>;
      break;
    case "job_finished": {
      const out = x.output ?? {};
      text = (
        <>
          <b>{x.role}</b> {x.error ? <span className="error">{x.error}</span> : out.status}
          {x.models ? <> <ModelUsage models={x.models} /> <QuotaUsed q={x.quota} /></> : (
            <span className="muted">
              {" "}${(x.cost_usd ?? 0).toFixed(4)}
              {x.tokens && ` · ${num(x.tokens.input + x.tokens.output + x.tokens.cache_read + x.tokens.cache_write)} tokens (out ${num(x.tokens.output)})`}
            </span>
          )}
          {out.summary && <div className="muted">{out.summary}</div>}
        </>
      );
      break;
    }
    case "gate":
      text = <>gate <b>{x.name}</b> {x.ok ? "✓" : <span className="error">failed</span>}</>;
      break;
    case "gate_started":
      text = <span className="muted">gate <b>{x.name}</b> running…</span>;
      break;
    case "pr":
      text = <>PR {x.repo && <>({x.repo}) </>}<Link url={x.url} /> {x.draft && <span className="muted">(draft)</span>}</>;
      break;
    case "inbox":
      text = <>inbox: {x.title}</>;
      break;
    case "review":
      text = <>your review: <b>{x.verdict === "approve" ? "approved" : "changes requested"}</b>
        {x.comments?.length > 0 && <span className="muted"> ({x.comments.length} comments)</span>}</>;
      break;
    case "box_exec":
      text = <><Code lang="bash" text={`$ ${x.command}`} /> <span className="muted">in {x.service}:</span>{" "}
        {x.timed_out ? <span className="error">timed out</span> : <>exit {x.exit ?? "?"}</>}
        <span className="muted"> ({(x.secs ?? 0).toFixed(1)}s)</span>
        {x.reverted?.length > 0 && <div className="muted">reverted: {x.reverted.join(", ")}</div>}</>;
      break;
    case "box_shell_closed":
      text = <span className="muted">box shell closed
        {x.reverted?.length > 0 && <>, reverted: {x.reverted.join(", ")}</>}
        {x.restarted?.length > 0 && <>, restarted {x.restarted.join(", ")}</>}
        {x.restart_errors?.length > 0 && <span className="error"> ({x.restart_errors.join("; ")})</span>}
        {x.stopped === false && <span className="error"> (its box could not be stopped)</span>}</span>;
      break;
    default:
      text = <>{e.kind}</>;
  }
  const clickable = e.job_id && (e.kind === "job_finished" || e.kind === "job_started");
  return (
    <li className={clickable ? "clickable" : ""} onClick={() => clickable && onOpen(e.job_id!)}>
      <time title={time(e.ts)}>{new Date(e.ts * 1000).toLocaleTimeString()}</time>
      <div>{text}</div>
    </li>
  );
}
