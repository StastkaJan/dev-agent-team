import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Cred, InboxItem, Issue } from "./types";
import IssueDetail from "./IssueDetail";
import Tickets from "./Tickets";
import Findings from "./Findings";
import Reviews from "./Reviews";
import Workflows from "./Workflows";
import { ago, Link, num, time, until } from "./util";

type Tab = "tickets" | "reviews" | "inbox" | "issues" | "workflows" | "findings" | "creds";

const pct = (v: number | null) => (v == null ? "?" : `${Math.round(v * 100)}%`);
/// A window whose reset time has passed is empty again.
const windowNow = (v: number | null, reset: number | null) =>
  reset != null && reset <= Date.now() / 1000 ? 0 : v;

export default function App() {
  const [tab, setTab] = useState<Tab>("inbox");
  const [inbox, setInbox] = useState<InboxItem[]>([]);
  const [issues, setIssues] = useState<Issue[]>([]);
  const [creds, setCreds] = useState<Cred[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [openIssue, setOpenIssue] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);

  const [credError, setCredError] = useState<string | null>(null);
  const refreshingRef = useRef(false);
  const refreshCreds = useCallback(async () => {
    if (refreshingRef.current) return;
    refreshingRef.current = true;
    setRefreshing(true);
    try {
      await invoke("refresh_creds");
      setCredError(null);
      setCreds(await invoke<Cred[]>("creds"));
    } catch (e) {
      setCredError(String(e));
    } finally {
      refreshingRef.current = false;
      setRefreshing(false);
    }
  }, []);

  // Usage only changes when agents run; re-read it when the last reading is old.
  const credsRef = useRef<Cred[]>([]);
  credsRef.current = creds;
  useEffect(() => {
    const check = () => {
      const now = Date.now() / 1000;
      if (credsRef.current.some((c) => !c.observed_at || now - c.observed_at > 600)) refreshCreds();
    };
    const first = setTimeout(check, 2000);
    const t = setInterval(check, 60000);
    return () => { clearTimeout(first); clearInterval(t); };
  }, [refreshCreds]);

  const refresh = useCallback(async () => {
    try {
      const [i, s, c] = await Promise.all([
        invoke<InboxItem[]>("inbox"),
        invoke<Issue[]>("issues"),
        invoke<Cred[]>("creds"),
      ]);
      setInbox(i);
      setIssues(s);
      setCreds(c);
      setError(null);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, 3000);
    const unlisten = listen("inbox-changed", refresh);
    return () => {
      clearInterval(timer);
      unlisten.then((f) => f());
    };
  }, [refresh]);

  const openIn = (key: string) => { setOpenIssue(key); setTab("issues"); };

  useEffect(() => {
    document.title = inbox.length ? `(${inbox.length}) dev-agent-team` : "dev-agent-team";
  }, [inbox.length]);

  return (
    <div className="app">
      <nav>
        <button className={tab === "tickets" ? "on" : ""} onClick={() => setTab("tickets")}>
          My tickets
        </button>
        <button className={tab === "reviews" ? "on" : ""} onClick={() => setTab("reviews")}>
          Reviews
        </button>
        <button className={tab === "inbox" ? "on" : ""} onClick={() => setTab("inbox")}>
          Inbox {inbox.length > 0 && <span className="badge">{inbox.length}</span>}
        </button>
        <button className={tab === "issues" ? "on" : ""} onClick={() => { setTab("issues"); setOpenIssue(null); }}>
          Issues
        </button>
        <button className={tab === "workflows" ? "on" : ""} onClick={() => setTab("workflows")}>
          Workflows
        </button>
        <button className={tab === "findings" ? "on" : ""} onClick={() => setTab("findings")}>
          Findings
        </button>
        <button className={tab === "creds" ? "on" : ""} onClick={() => setTab("creds")}>
          Credentials
        </button>
      </nav>
      {error && <div className="error">{error}</div>}
      <main>
        {tab === "findings" && <Findings onOpenIssue={(key) => { setOpenIssue(key); setTab("issues"); }} />}
        {tab === "tickets" && <Tickets onOpenIssue={openIn} />}
        {tab === "reviews" && <Reviews issues={issues} onOpenIssue={openIn} />}
        {tab === "workflows" && <Workflows issues={issues} onOpenIssue={openIn} />}
        {tab === "inbox" &&
          (inbox.length === 0 ? (
            <p className="empty">Nothing needs you right now.</p>
          ) : (
            inbox.map((item) => <InboxCard key={item.id} item={item} onDone={refresh} onOpen={openIn} />)
          ))}
        {tab === "issues" && openIssue && <IssueDetail issueKey={openIssue} onBack={() => setOpenIssue(null)} />}
        {tab === "issues" && !openIssue && (
          <table className="clickable">
            <thead>
              <tr><th>Issue</th><th>State</th><th>Repo</th><th>Summary</th><th>Tokens</th><th>Cost</th><th>Updated</th></tr>
            </thead>
            <tbody>
              {issues.filter((i) => i.kind !== "review").map((i) => (
                <tr key={i.key} onClick={() => setOpenIssue(i.key)}>
                  <td>{i.key}</td>
                  <td><span className={`state s-${i.state.toLowerCase()}`}>{i.state}</span></td>
                  <td>{i.repo}</td>
                  <td>{i.summary}</td>
                  <td>{num(i.tokens)}</td>
                  <td>${i.cost_usd.toFixed(3)}</td>
                  <td>{ago(i.updated_at)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {tab === "creds" && (
          <>
            <div className="toolbar">
              <span className="muted">
                Updated by agent runs and automatically every 10 min (one tiny Haiku call per credential).
                {credError && <span className="error"> {credError}</span>}
              </span>
              <button disabled={refreshing} onClick={refreshCreds}>{refreshing ? "Refreshing…" : "Refresh now"}</button>
            </div>
            <table>
              <thead>
                <tr><th>Credential</th><th>State</th><th>5-hour window</th><th>Weekly window</th><th>Read</th></tr>
              </thead>
              <tbody>
                {creds.map((c) => (
                  <tr key={c.id}>
                    <td>{c.id}</td>
                    <td>
                      <span className={`state s-${c.state}`}>{c.state}</span>
                      {c.until && c.state !== "available" && <div className="muted">until {time(c.until)}</div>}
                    </td>
                    <td><Window v={windowNow(c.five_hour, c.five_hour_reset)} reset={c.five_hour_reset} /></td>
                    <td><Window v={windowNow(c.seven_day, c.seven_day_reset)} reset={c.seven_day_reset} /></td>
                    <td className={c.observed_at && Date.now() / 1000 - c.observed_at > 3600 ? "stale" : ""}>
                      {c.observed_at ? ago(c.observed_at) : "never"}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </>
        )}
      </main>
    </div>
  );
}

function Window({ v, reset }: { v: number | null; reset: number | null }) {
  return (
    <div>
      <Meter v={v} />
      <div className="muted small">{reset ? `resets in ${until(reset)}` : ""}</div>
    </div>
  );
}

function Meter({ v }: { v: number | null }) {
  const w = Math.min(100, Math.round((v ?? 0) * 100));
  return (
    <span className="meter-row">
      <span className="meter"><span style={{ width: `${w}%` }} className={w >= 90 ? "hot" : ""} /></span>
      <b>{pct(v)}</b>
    </span>
  );
}

function InboxCard({ item, onDone, onOpen }: { item: InboxItem; onDone: () => void; onOpen: (key: string) => void }) {
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const send = async (answer: string) => {
    if (!answer.trim()) return;
    setBusy(true);
    try {
      await invoke("answer", { id: item.id, text: answer });
      onDone();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const b = item.body ?? {};
  return (
    <section className={`card k-${item.kind}`}>
      <header>
        <strong>{item.title}</strong>
        <span className="muted">{item.kind.replace("_", " ")} · {ago(item.created_at)}</span>
      </header>

      {b.summary && <p>{b.summary}</p>}
      {Array.isArray(b.questions) && (
        <ol>{b.questions.map((q: string, i: number) => <li key={i}>{q}</li>)}</ol>
      )}
      {b.plan && <Plan plan={b.plan} />}
      {b.reason && <pre>{b.reason}</pre>}
      {b.url && <p><Link url={b.url} /></p>}

      {Array.isArray(b.findings) && b.findings.length > 0 && (
        <ul>{b.findings.map((f: any) => (
          <li key={f.id}><b>{f.severity}</b> <code>{f.file}{f.line ? `:${f.line}` : ""}</code> {f.comment}</li>
        ))}</ul>
      )}

      {item.kind !== "pr_ready" && item.kind !== "pr_review" && (
        <textarea
          value={text}
          onChange={(e) => setText(e.target.value)}
          placeholder={
            item.kind === "plan_review" ? "Corrections for the manager…"
              : item.kind === "escalation" ? "Direction for the manager…"
              : "Your answer…"
          }
          rows={3}
        />
      )}
      <div className="actions">
        {item.kind === "plan_review" && <button disabled={busy} onClick={() => send("approve")}>Approve</button>}
        {item.kind === "escalation" && (
          <>
            <button disabled={busy} onClick={() => send("retry")}>Retry</button>
            <button disabled={busy} onClick={() => send("stop")}>Stop</button>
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
        {item.kind !== "pr_ready" && item.kind !== "pr_review" && (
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
