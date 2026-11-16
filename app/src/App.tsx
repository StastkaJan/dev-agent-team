import { Fragment, lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Cred, InboxItem, Issue } from "./types";
import IssueDetail from "./IssueDetail";
import Tickets from "./Tickets";
import Reviews from "./Reviews";
import Workflows from "./Workflows";
import Usage from "./Usage";
import Settings from "./Settings";
import Credentials from "./Credentials";
import Chat from "./Chat";
import Terminals from "./Terminals";
import { HostSelect } from "./Packages";
import { ago, Link, ModelUsage, POLL_MS, QuotaUsed } from "./util";
import { codeSpans } from "./reasons";

type Tab = "tickets" | "reviews" | "chat" | "inbox" | "workflows" | "usage" | "creds" | "terminals" | "settings";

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

function Workspace({ features }: { features: AppFeatures }) {
  const { automation, inbox, inboxCount, pending, issues, creds, error, resolveInbox } = useWorkspace(features, true);
  const [tab, setTab] = useState<Tab>(automation ? "inbox" : "tickets");
  const [openIssue, setOpenIssue] = useState<string | null>(null);

  const openIn = (key: string) => setOpenIssue(key);
  const go = (t: Tab) => { setTab(t); setOpenIssue(null); };
  const shown = openIssue ? null : tab;

  return (
    <div className="app">
      <nav>
        <button className={tab === "tickets" ? "on" : ""} onClick={() => go("tickets")}>
          My tickets
        </button>
        {features.reviews && <button className={tab === "reviews" ? "on" : ""} onClick={() => go("reviews")}>
          Reviews
        </button>}
        {features.chat && <button className={tab === "chat" ? "on" : ""} onClick={() => go("chat")}>
          Chat
        </button>}
        {automation && <button className={tab === "inbox" ? "on" : ""} onClick={() => go("inbox")}>
          Inbox {inboxCount > 0 && <span className="badge">{inboxCount}</span>}
        </button>}
        {automation && <button className={tab === "workflows" ? "on" : ""} onClick={() => go("workflows")}>
          Workflows
        </button>}
        <button className={tab === "usage" ? "on" : ""} onClick={() => go("usage")}>
          Usage
        </button>
        <button className={tab === "creds" ? "on" : ""} onClick={() => go("creds")}>
          Subscriptions
        </button>
        <button className={tab === "terminals" ? "on" : ""} onClick={() => go("terminals")}>
          Terminals
        </button>
        <button className={tab === "settings" ? "on" : ""} onClick={() => go("settings")}>Settings</button>
      </nav>
      {error && <div className="error">{error}</div>}
      <main>
        {shown === "settings" && <Settings />}
        {shown === "tickets" && <Tickets coding={features.coding} issues={issues} onOpenIssue={openIn} />}
        {shown === "reviews" && <Reviews issues={issues} onOpenIssue={openIn} />}
        {features.chat && <div className="chat-host" hidden={shown !== "chat"}><Chat /></div>}
        {shown === "usage" && <Usage />}
        {shown === "terminals" && <Terminals />}
        {shown === "workflows" && <Workflows issues={issues} onOpenIssue={openIn} />}
        {shown === "inbox" &&
          <>
            {inboxCount === 0 && <p className="empty">Nothing needs you right now.</p>}
            {inbox.map((item) => <InboxCard key={item.id} item={item} resolving={pending.has(item.id)} onResolve={resolveInbox} onOpen={openIn} />)}
          </>}
        {openIssue && <IssueDetail issueKey={openIssue} onBack={() => setOpenIssue(null)} />}
        {shown === "creds" && <Credentials creds={creds} />}
      </main>
    </div>
  );
}

export function InboxCard({ item, resolving, onResolve, onOpen }: { item: InboxItem; resolving: boolean; onResolve: (id: string, action: () => Promise<unknown>) => Promise<void>; onOpen: (key: string) => void }) {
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
  return (
    <section className={`card k-${item.kind}`} hidden={busy || resolving}>
      <header>
        <strong>{item.title}</strong>
        <span className="muted">{item.kind.replace("_", " ")} · {ago(item.created_at)}</span>
      </header>

      {b.summary && <p>{b.summary}</p>}
      {Array.isArray(b.questions) && (
        <ol>{b.questions.map((q: string, i: number) => <li key={i}>{q}</li>)}</ol>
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

      {item.kind !== "pr_ready" && item.kind !== "pr_review" && item.kind !== "host_wait" && (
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
        {item.kind === "plan_review" && <button disabled={busy} onClick={() => send("approve")}>Approve</button>}
        {item.kind === "local_review" && (
          <>
            <button onClick={() => onOpen(item.issue)}>Open code review</button>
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
        {item.kind === "pr_ready" && <button disabled={busy} onClick={() => send("seen")}>Dismiss</button>}
        {item.kind === "pr_review" && (
          <>
            <button disabled={busy} onClick={() => send("skip")}>Skip (post nothing)</button>
            <button disabled={busy} onClick={() => send("post")}>Post as drafted, comment only</button>
            <button className="primary" onClick={() => onOpen(item.issue)}>Open review</button>
          </>
        )}
        {item.kind !== "pr_ready" && item.kind !== "pr_review" && item.kind !== "host_wait" && (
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
