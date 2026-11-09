import { useEffect, useState } from "react";
import { InboxCard, useFeatures, useWorkspace, type AppFeatures } from "./App";
import Connect, { STATE_LABEL, useRemoteStatus, type RemoteStatus } from "./Connect";
import IssueDetail from "./IssueDetail";
import Reviews from "./Reviews";
import Workflows from "./Workflows";
import Terminals from "./Terminals";

type Tab = "inbox" | "reviews" | "workflows" | "terminals";

/// How long the phone may be without its host before the connection screen replaces the tabs.
const GRACE_MS = 3000;

/// The Android app: the connection gate, then Inbox, Reviews, Workflows and Terminals in a bottom bar.
/// Every call here is one the host forwards (dat_remote::REMOTE_COMMANDS / TERM_COMMANDS).
export default function MobileApp() {
  const { status, setStatus, error, retry } = useRemoteStatus();
  const [showHost, setShowHost] = useState(false);
  const [tab, setTab] = useState<Tab>("inbox");
  const connected = status?.state === "connected";
  const [away, setAway] = useState(false);
  useEffect(() => {
    setAway(false);
    if (!status || connected) return;
    const t = setTimeout(() => setAway(true), GRACE_MS);
    return () => clearTimeout(t);
  }, [connected, !!status]);

  if (!status) {
    return error ? <div className="app mobile"><main>
      <div role="alert" className="error">Can't read the connection state: {error} <button onClick={retry}>Retry</button></div>
    </main></div> : null;
  }
  const gate = status.state === "unpaired" || status.state === "refused" || status.state === "incompatible" || away;
  if (gate || showHost) {
    return <div className="app mobile">
      <main><Connect status={status} onStatus={(s) => { setStatus(s); if (s.state === "unpaired") setShowHost(false); }}
        // An event may already have moved past the pairing's (or switch's) answer: only fill in
        // a still-unpaired state or one for another host.
        onPaired={(s) => setStatus((cur) => (!cur || cur.state === "unpaired" || cur.host_id !== s.host_id ? s : cur))}
        onBack={gate ? undefined : () => setShowHost(false)} /></main>
    </div>;
  }
  // Keyed by host: switching hosts reloads features, inbox and terminals from the new one.
  return <Home key={status.host_id ?? ""} status={status} tab={tab} setTab={setTab} onHost={() => setShowHost(true)} />;
}

function Home({ status, tab, setTab, onHost }: { status: RemoteStatus; tab: Tab; setTab: (t: Tab) => void; onHost: () => void }) {
  const { features, error, load } = useFeatures();
  const connected = status.state === "connected";
  // Calls fail while the link is down; ask again once it's back.
  useEffect(() => { if (connected && !features) load(); }, [connected]);
  const typing = useKeyboardOpen();
  return <div className={`app mobile${typing ? " typing" : ""}`}>
    <header className={`m-head${connected ? "" : " m-away"}`}>
      <b>dev-agent-team</b>
      <button className="m-host" onClick={onHost} aria-label={`Host ${status.host_name ?? ""}: ${STATE_LABEL[status.state]}${connected && status.via === "relay" ? " via relay" : ""}`}>
        <span className={`dot d-${status.state}`} aria-hidden />
        {connected ? `${status.host_name ?? "host"}${status.via === "relay" ? " · via relay" : ""}` : `${STATE_LABEL[status.state]}${status.state === "reconnecting" && status.detail ? ` (${status.detail})` : ""}`}
      </button>
    </header>
    {features
      ? <Tabs features={features} connected={connected} tab={tab} setTab={setTab} />
      : <main>{error && connected
        ? <div className="error">{error} <button onClick={load}>Retry</button></div>
        : <p className="muted">Loading…</p>}</main>}
  </div>;
}

function Tabs({ features, connected, tab, setTab }: { features: AppFeatures; connected: boolean; tab: Tab; setTab: (t: Tab) => void }) {
  const { automation, inbox, inboxCount, pending, issues, error, resolveInbox } = useWorkspace(features, false);
  const [openIssue, setOpenIssue] = useState<string | null>(null);
  const go = (t: Tab) => { setTab(t); setOpenIssue(null); };
  const tabs = ([
    ["inbox", "Inbox", automation],
    ["reviews", "Reviews", features.reviews],
    ["workflows", "Workflows", automation],
    ["terminals", "Terminals", true],
  ] as [Tab, string, boolean][]).filter(([, , on]) => on);
  // The chosen tab, or the first enabled one (Inbox is hidden without coding and reviews).
  const current = tabs.some(([t]) => t === tab) ? tab : tabs[0][0];
  const shown = openIssue ? null : current;
  return <>
    {error && connected && <div className="error">{error}</div>}
    <main className={shown === "terminals" ? "m-terms" : ""}>
      {shown === "inbox" && <>
        {inboxCount === 0 && <p className="empty">Nothing needs you right now.</p>}
        {inbox.map((item) => <InboxCard key={item.id} item={item} resolving={pending.has(item.id)} onResolve={resolveInbox} onOpen={setOpenIssue} />)}
      </>}
      {shown === "reviews" && <Reviews issues={issues} onOpenIssue={setOpenIssue} />}
      {shown === "workflows" && <Workflows issues={issues} onOpenIssue={setOpenIssue} />}
      {shown === "terminals" && <Terminals compact />}
      {openIssue && <IssueDetail issueKey={openIssue} onBack={() => setOpenIssue(null)} />}
    </main>
    <nav className="m-tabs">
      {tabs.map(([t, name]) =>
        <button key={t} className={current === t ? "on" : ""} aria-current={current === t ? "page" : undefined} onClick={() => go(t)}>
          {name}{t === "inbox" && inboxCount > 0 && <span className="badge">{inboxCount}</span>}
        </button>)}
    </nav>
  </>;
}

/// Whether the on-screen keyboard is up: the visual viewport is well below the tallest seen
/// for this orientation. The bottom bar hides then, so the terminal keeps the room.
function useKeyboardOpen() {
  const [open, setOpen] = useState(false);
  useEffect(() => {
    const vv = window.visualViewport;
    if (!vv) return;
    let tallest = 0;
    let wide = innerWidth;
    const check = () => {
      if (innerWidth !== wide) { wide = innerWidth; tallest = 0; }
      tallest = Math.max(tallest, vv.height);
      setOpen(vv.height < tallest * 0.8);
    };
    check();
    vv.addEventListener("resize", check);
    return () => vv.removeEventListener("resize", check);
  }, []);
  return open;
}
