import { Fragment, lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Cred, InboxItem, Issue } from "./types";
import IssueDetail from "./IssueDetail";
import Tickets from "./Tickets";
import Reviews from "./Reviews";
import Usage from "./Usage";
import Settings from "./Settings";
import Credentials from "./Credentials";
import Chat from "./Chat";
import Terminals from "./Terminals";
import Runs from "./Runs";
import { HostSelect } from "./Packages";
import { ago, Link, MOBILE, ModelUsage, POLL_MS, QuotaUsed } from "./util";
import { codeSpans } from "./reasons";

// Vite folds the constant, so the desktop bundle has no mobile chunk (nor the barcode scanner).
const MobileApp = import.meta.env.VITE_MOBILE ? lazy(() => import("./Mobile")) : null;

export default function App() {
  if (MobileApp) return <Suspense fallback={null}><MobileApp /></Suspense>;
  return <DesktopApp />;
}

export interface AppFeatures { tickets: boolean; coding: boolean; reviews: boolean; chat: boolean }

/// The enabled app packages (`app_packages`), reloaded on `settings-changed`.
export function useFeatures() {
  const [features, setFeatures] = useState<AppFeatures | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(() => {
    setError(null);
    invoke<AppFeatures>("app_packages").then(setFeatures).catch((e) => setError(String(e)));
  }, []);
  useEffect(() => {
    load();
    window.addEventListener("settings-changed", load);
    return () => window.removeEventListener("settings-changed", load);
  }, [load]);
  return { features, error, load };
}

function DesktopApp() {
  const { features, error, load } = useFeatures();
  if (!features) return <main>{error
    ? <div className="error">{error} <button onClick={load}>Retry</button></div>
    : <p className="muted">Loading app packages…</p>}</main>;
  return <Workspace features={features} />;
}

/// Inbox, issues and (desktop) subscriptions, polled every `POLL_MS` and on `inbox-changed`.
export function useWorkspace(features: AppFeatures, withCreds: boolean) {
  const automation = features.coding || features.reviews;
  const [inbox, setInbox] = useState<InboxItem[]>([]);
  const [pending, setPending] = useState(new Set<string>());
  // Ignore refreshes started before an action; keep cards mounted so failed actions retain drafts.
  const inboxRevision = useRef(0);
  const pendingInbox = useRef(new Set<string>());
  const [issues, setIssues] = useState<Issue[]>([]);
  const [creds, setCreds] = useState<Cred[]>([]);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    if (pendingInbox.current.size) return;
    const revision = inboxRevision.current;
    try {
      const [i, s, c] = await Promise.all([
        automation ? invoke<InboxItem[]>("inbox") : Promise.resolve<InboxItem[]>([]),
        automation ? invoke<Issue[]>("issues") : Promise.resolve<Issue[]>([]),
        withCreds ? invoke<Cred[]>("creds") : Promise.resolve<Cred[]>([]),
      ]);
      if (revision !== inboxRevision.current) return;
      const visible = s.filter((issue) => issue.kind === "review" ? features.reviews : features.coding);
      const keys = new Set(visible.map((issue) => issue.key));
      setInbox(i.filter((item) => keys.has(item.issue)));
      setIssues(visible);
      setCreds(c);
      setError(null);
    } catch (e) {
      if (revision === inboxRevision.current) setError(String(e));
    }
  }, [automation, withCreds, features.coding, features.reviews]);

  const resolveInbox = async (id: string, action: () => Promise<unknown>) => {
    if (pendingInbox.current.has(id)) return;
    pendingInbox.current.add(id);
    inboxRevision.current++;
    setPending(new Set(pendingInbox.current));
    try {
      await action();
      setInbox((items) => items.filter((item) => item.id !== id));
    } finally {
      pendingInbox.current.delete(id);
      inboxRevision.current++;
      setPending(new Set(pendingInbox.current));
      void refresh();
    }
  };
  const inboxCount = inbox.filter((item) => !pending.has(item.id)).length;

  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, POLL_MS);
    const unlisten = listen("inbox-changed", refresh);
    return () => {
      clearInterval(timer);
      unlisten.then((f) => f());
    };
  }, [refresh, automation]);

  useEffect(() => {
    document.title = inboxCount ? `(${inboxCount}) dev-agent-team` : "dev-agent-team";
  }, [inboxCount]);

  return { automation, inbox, inboxCount, pending, issues, creds, error, refresh, resolveInbox };
}

/// Hash routes (ui.md › Navigation): `#/inbox`, `#/runs`, `#/runs/<key>`, `#/start/tickets`,
/// `#/start/reviews`, `#/chat`, `#/terminals`, `#/usage`, `#/settings/<section>`. Back and deep links work.
function useRoute(fallback: string): [string[], (to: string) => void] {
  const read = () => (window.location.hash.replace(/^#\/?/, "") || fallback).split("/").map(decodeURIComponent);
  const [route, setRoute] = useState(read);
  useEffect(() => {
    const on = () => setRoute(read());
    window.addEventListener("hashchange", on);
    return () => window.removeEventListener("hashchange", on);
  }, []);
  return [route, (to: string) => { window.location.hash = `#/${to}`; }];
}

function Workspace({ features }: { features: AppFeatures }) {
  const { automation, inbox, inboxCount, pending, issues, creds, error, resolveInbox } = useWorkspace(features, true);
  const [route, go] = useRoute(automation ? "inbox" : "start/tickets");
  const [page, sub] = route;
  const openRun = (key: string, view?: string) => go(`runs/${encodeURIComponent(key)}${view ? `/${view}` : ""}`);
  const link = (to: string, label: React.ReactNode, on = page === to.split("/")[0]) => (
    <a href={`#/${to}`} className={on ? "on" : ""} aria-current={on ? "page" : undefined}>{label}</a>
  );
  const startTab = sub === "reviews" && features.reviews ? "reviews" : "tickets";
  // Repositories moved into Workspace › Repos (docs/ui-mockups); old links land there.
  const settingsTab = !sub || sub === "repositories" ? "workspace" : sub;
  /// ui.md › Settings sections; the route name, the label, and Settings' own section id.
  const SETTINGS: [string, string, string | null][] = [["workspace", "Workspace", "workspace"], ["connections", "Connections", "secrets"],
    ["subscriptions", "Subscriptions", null], ["packages", "Packages & workflows", "packages"],
    ["machines", "Machines", "workers"], ["remote", "Remote", "remote"], ["setup", "Setup", "setup"]];
  const inner = SETTINGS.find(([r]) => r === settingsTab)?.[2];

  return (
    <div className="app sidebar-app">
      <nav className="sidebar" aria-label="Main">
        <div className="brand">dat</div>
        <div className="nav-group">Work</div>
        {automation && link("inbox", <>Needs you {inboxCount > 0 && <span className="badge">{inboxCount}</span>}</>)}
        {link("runs", "Runs")}
        {link("start/tickets", "Start", page === "start")}
        {features.chat && link("chat", "Chat")}
        <div className="nav-group">Tools</div>
        {link("terminals", "Terminals")}
        <div className="nav-group">Admin</div>
        {link("usage", "Usage")}
        {link("settings", "Settings")}
      </nav>
      <div className="content">
        {error && <div className="error">{error}</div>}
        <main>
          {page === "inbox" && <>
            <h1>Needs you</h1>
            {inboxCount === 0 && <p className="empty">Nothing needs you right now.</p>}
            {inbox.map((item) => <InboxCard key={item.id} item={item} resolving={pending.has(item.id)} onResolve={resolveInbox} onOpen={openRun} />)}
          </>}
          {page === "runs" && !sub && <Runs issues={issues} onOpen={openRun} />}
          {page === "runs" && sub && <IssueDetail key={`${sub}/${route[2] ?? ""}`} issueKey={sub} initialView={route[2]} onBack={() => go("runs")} />}
          {page === "start" && <>
            <h1>Start</h1>
            <div className="subtabs" role="tablist">
              {link("start/tickets", "Tickets", startTab === "tickets")}
              {features.reviews && link("start/reviews", "Review requests", startTab === "reviews")}
            </div>
            {startTab === "tickets" && <Tickets compact coding={features.coding} issues={issues} onOpenIssue={openRun} />}
            {startTab === "reviews" && <Reviews compact issues={issues} onOpenIssue={openRun} />}
          </>}
          {features.chat && <div className="chat-host" hidden={page !== "chat"}><Chat /></div>}
          {page === "terminals" && <Terminals />}
          {page === "usage" && <Usage />}
          {page === "settings" && <>
            <h1>Settings</h1>
            <div className="subtabs" role="tablist">
              {SETTINGS.map(([r, label]) => <Fragment key={r}>{link(`settings/${r}`, label, settingsTab === r)}</Fragment>)}
            </div>
            {/* One instance: unsaved edits survive a section switch. */}
            <div hidden={!inner}><Settings section={inner ?? "workspace"} issues={issues} onOpenIssue={automation ? openRun : undefined} /></div>
            {settingsTab === "subscriptions" && <Credentials creds={creds} />}
          </>}
        </main>
      </div>
    </div>
  );
}

export function InboxCard({ item, resolving, onResolve, onOpen }: { item: InboxItem; resolving: boolean; onResolve: (id: string, action: () => Promise<unknown>) => Promise<void>; onOpen: (key: string, view?: string) => void }) {
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const send = async (answer: string) => {
    if (!answer.trim()) return;
    setBusy(true);
    setError(null);
    try {
      await onResolve(item.id, () => invoke("answer", { id: item.id, text: answer }));
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const [moveTo, setMoveTo] = useState("");
  const move = async () => {
    setBusy(true);
    setError(null);
    try {
      await onResolve(item.id, () => invoke("move_run", { key: item.issue, host: moveTo }));
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const b = item.body ?? {};
  const takesText = !["pr_ready", "pr_review", "host_wait", "relogin"].includes(item.kind);
  return (
    <section className={`card k-${item.kind}`} hidden={busy || resolving}>
      <header>
        <div>
          <strong>{item.title}</strong>
          <div className="muted small">run {item.issue} · {ago(item.created_at)}</div>
        </div>
        <span className={`chip s-${item.kind}`}>{item.kind}</span>
      </header>

      {b.summary && <p>{b.summary}</p>}
      {item.kind === "local_review" && typeof b.must_read === "number" && (
        <p className="muted small">{b.must_read} must-read hunk(s) to open · {b.findings ?? 0} verified finding(s)</p>
      )}
      {Array.isArray(b.questions) && (
        <ol>{b.questions.map((q: string | { question: string }, i: number) => <li key={i}>{typeof q === "string" ? q : q.question}</li>)}</ol>
      )}
      {b.repos && <p className="small">{b.repos}</p>}
      {b.plan && <Plan plan={b.plan} />}
      {item.kind === "plan_review" && b.how && <p className="muted small">{codeSpans(String(b.how)).map((p, i) => p.code ? <code key={i}>{p.text}</code> : <Fragment key={i}>{p.text}</Fragment>)}</p>}
      {b.reason && item.kind !== "host_wait" && <pre>{codeSpans(String(b.reason)).map((p, i) => p.code ? <code key={i}>{p.text}</code> : <Fragment key={i}>{p.text}</Fragment>)}</pre>}
      {Array.isArray(b.prs) && b.prs.length > 0
        ? <ul>{b.prs.map((r: any) => <li key={r.repo}>{r.repo}: <Link url={r.url} /></li>)}</ul>
        : b.url && <p><Link url={b.url} /></p>}
      {item.kind === "host_wait" && (
        <p className="muted small">Waiting {Math.round(b.waited_secs / 60)} min for {b.host}{b.reason ? `: ${b.reason}` : ""}; resumes {b.resume_state}.</p>
      )}
      {b.models && <p className="muted small">Spent so far: <ModelUsage models={b.models} /> <QuotaUsed q={b.quota} /></p>}

      {Array.isArray(b.findings) && b.findings.length > 0 && (
        <ul>{b.findings.map((f: any) => (
          <li key={f.id}><b>{f.severity}</b> <code>{f.file}{f.line ? `:${f.line}` : ""}</code> {f.comment}</li>
        ))}</ul>
      )}

      {takesText && (
        <textarea
          value={text}
          onChange={(e) => setText(e.target.value)}
          placeholder={
            item.kind === "plan_review" ? "Corrections for the manager…"
              : item.kind === "local_review" ? "Changes you want before the PR…"
              : item.kind === "escalation" ? "Direction for the manager…"
              : item.kind === "ci_failure" ? "Paste the failed CI step's output…"
              : "Your answer…"
          }
          rows={3}
        />
      )}
      <div className="actions">
        {item.kind === "plan_review" && <>
          <button className="primary" onClick={() => onOpen(item.issue, "plan")}>
            Open plan{(b.questions?.length || b.suggestions?.length) ? ` (${b.questions?.length ?? 0} question(s), ${b.suggestions?.length ?? 0} suggestion(s))` : ""}
          </button>
          <button disabled={busy} onClick={() => send("approve")}>Approve</button>
        </>}
        {item.kind === "local_review" && (
          <>
            <button onClick={() => onOpen(item.issue, "review")}>Open code review</button>
            <button disabled={busy} onClick={() => send("approve")}>
              {b.pr ? `Approve, push to PR #${b.pr.id}` : "Approve, open a new PR"}
            </button>
          </>
        )}
        {(item.kind === "escalation" || item.kind === "ci_failure") && (
          <>
            <button disabled={busy} onClick={() => send("retry")}>Retry</button>
            <button disabled={busy} onClick={() => send("stop")}>Stop</button>
          </>
        )}
        {item.kind === "host_wait" && (
          <>
            <button disabled={busy} onClick={() => send("retry")}>Retry</button>
            <button disabled={busy} onClick={() => send("stop")}>Stop</button>
            {b.can_move
              ? <>
                  <HostSelect capability="ticket" withDefault={false} value={moveTo} onChange={setMoveTo} disabled={busy} />
                  {moveTo && <button disabled={busy} onClick={move}>Move</button>}
                </>
              : <span className="muted">{b.move_blocked}</span>}
          </>
        )}
        {(item.kind === "pr_ready" || item.kind === "relogin") && <button disabled={busy} onClick={() => send("seen")}>Dismiss</button>}
        {item.kind === "relogin" && !MOBILE && <button className="primary" onClick={() => { location.hash = "/settings/subscriptions"; }}>Open Subscriptions</button>}
        {item.kind === "pr_review" && (
          <>
            <button disabled={busy} onClick={() => send("skip")}>Skip (post nothing)</button>
            <button disabled={busy} onClick={() => send("post")}>Post as drafted, comment only</button>
            <button className="primary" onClick={() => onOpen(item.issue, "review")}>Open review</button>
          </>
        )}
        {takesText && (
          <button className="primary" disabled={busy || !text.trim()} onClick={() => send(text)}>
            Send
          </button>
        )}
      </div>
      {error && <div className="error">{error}</div>}
    </section>
  );
}

function Plan({ plan }: { plan: any }) {
  return (
    <div className="plan">
      <p>
        <b>Approach</b> ({plan.size}): {plan.approach}
      </p>
      <ol>
        {(plan.chunks ?? []).map((c: any) => (
          <li key={c.id}>
            <b>{c.title}</b>
            <p className="muted">{c.spec}</p>
          </li>
        ))}
      </ol>
      {plan.risks?.length > 0 && (
        <p className="muted">Risks: {plan.risks.join("; ")}</p>
      )}
    </div>
  );
}
