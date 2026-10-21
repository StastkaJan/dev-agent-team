import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { PackageSelect, defaultSelection, type Selection } from "./Packages";
import { ago, Link } from "./util";

interface Ticket {
  key: string;
  summary: string;
  status: string;
  url: string;
  labels: string[];
  team_state: string | null;
  triggered: boolean;
  priority: string;
  priority_rank: number | null;
  created: string;
  updated: string;
  due: string;
}

type SortKey = "tracker" | "key" | "status" | "summary" | "team" | "priority" | "created" | "updated" | "due";
type TeamFilter = "any" | "with" | "without";
interface View {
  text: string;
  statuses: string[];
  projects: string[];
  priorities: string[];
  team: TeamFilter;
  sort: SortKey;
  desc: boolean;
}
const DEFAULT_VIEW: View = { text: "", statuses: [], projects: [], priorities: [], team: "any", sort: "tracker", desc: false };
const STORE = "dat.tickets.view";

const project = (key: string) => key.split("-")[0];
const NONE = "no priority";
const prio = (t: Ticket) => t.priority || NONE;

/// Jira writes offsets as +0200; WebKit only parses +02:00.
const parse = (iso: string) => new Date(iso.length === 10 ? `${iso}T00:00:00` : iso.replace(/([+-]\d{2})(\d{2})$/, "$1:$2"));
const day = (iso: string) => (iso && !isNaN(+parse(iso)) ? parse(iso).toLocaleDateString() : "");
const overdue = (t: Ticket) => !!t.due && new Date(`${t.due}T23:59:59`) < new Date();
/// Empty values sort last in either direction.
const emptyLast = (a: string, b: string, desc: boolean) =>
  !a && !b ? 0 : !a ? (desc ? -1 : 1) : !b ? (desc ? 1 : -1) : a.localeCompare(b);

/// The team is working on it right now (finished runs don't count).
const isActive = (t: Ticket) => !!t.team_state && t.team_state !== "DONE";
/// Natural order for keys: PL-99 before PL-100.
const keyCmp = (a: string, b: string) =>
  project(a).localeCompare(project(b)) || (+a.split("-")[1] || 0) - (+b.split("-")[1] || 0);

function loadView(): View {
  try {
    return { ...DEFAULT_VIEW, ...JSON.parse(localStorage.getItem(STORE) ?? "{}") };
  } catch {
    return DEFAULT_VIEW;
  }
}

export default function Tickets({ onOpenIssue }: { onOpenIssue: (key: string) => void }) {
  const [selection, setSelection] = useState(defaultSelection);
  const [tickets, setTickets] = useState<Ticket[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [view, setViewState] = useState<View>(loadView);
  const [open, setOpen] = useState<string | null>(null);

  const setView = (patch: Partial<View>) =>
    setViewState((v) => {
      const next = { ...v, ...patch };
      localStorage.setItem(STORE, JSON.stringify(next));
      return next;
    });

  const load = useCallback(async () => {
    setLoading(true);
    try {
      setTickets(await invoke<Ticket[]>("tickets"));
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    // Last list right away, live list behind it.
    invoke<Ticket[] | null>("cached", { name: "tickets" }).then((c) => c && setTickets((t) => t ?? c));
    load();
  }, [load]);

  if (open) {
    const t = (tickets ?? []).find((x) => x.key === open);
    return <TicketDetail selection={selection} onSelection={setSelection} ticketKey={open} row={t} onBack={() => setOpen(null)} onOpenIssue={onOpenIssue} onSent={load} />;
  }

  const all = tickets ?? [];
  const statuses = [...new Set(all.map((t) => t.status).filter(Boolean))].sort();
  const projects = [...new Set(all.map((t) => project(t.key)))].sort();
  const priorities = [...new Set(all.map(prio))].sort((a, b) => {
    const rank = (p: string) => all.find((t) => prio(t) === p)?.priority_rank ?? 99;
    return rank(a) - rank(b);
  });
  const q = view.text.trim().toLowerCase();
  const shown = all
    .map((t, i) => ({ t, i }))
    .filter(({ t }) =>
      (!q || `${t.key} ${t.summary} ${t.status} ${t.labels.join(" ")}`.toLowerCase().includes(q)) &&
      (view.statuses.length === 0 || view.statuses.includes(t.status)) &&
      (view.projects.length === 0 || view.projects.includes(project(t.key))) &&
      (view.priorities.length === 0 || view.priorities.includes(prio(t))) &&
      (view.team === "any" || (view.team === "with") === isActive(t)),
    )
    .sort((a, b) => {
      const c =
        view.sort === "key" ? keyCmp(a.t.key, b.t.key)
        : view.sort === "status" ? a.t.status.localeCompare(b.t.status)
        : view.sort === "summary" ? a.t.summary.localeCompare(b.t.summary)
        : view.sort === "team" ? (a.t.team_state ?? "~").localeCompare(b.t.team_state ?? "~")
        : view.sort === "priority" ? (a.t.priority_rank ?? 99) - (b.t.priority_rank ?? 99)
        : view.sort === "created" ? emptyLast(a.t.created, b.t.created, view.desc)
        : view.sort === "updated" ? emptyLast(a.t.updated, b.t.updated, view.desc)
        : view.sort === "due" ? emptyLast(a.t.due, b.t.due, view.desc)
        : 0;
      return (view.desc ? -1 : 1) * (c || a.i - b.i);
    })
    .map(({ t }) => t);

  const toggle = (list: string[], v: string) => (list.includes(v) ? list.filter((x) => x !== v) : [...list, v]);
  const header = (key: SortKey, label: string) => (
    <th className="sortable" onClick={() => setView(view.sort === key ? { desc: !view.desc } : { sort: key, desc: false })}>
      {label} {view.sort === key ? (view.desc ? "▼" : "▲") : ""}
    </th>
  );
  const filtered = view.text || view.statuses.length || view.projects.length || view.priorities.length ||
    view.team !== "any" || view.sort !== "tracker";

  return (
    <>
      <div className="toolbar">
        <input className="search" placeholder="Search key, summary, status, labels…" value={view.text}
          onChange={(e) => setView({ text: e.target.value })} />
        <span className="muted">{shown.length} of {all.length}</span>
        {filtered ? <button onClick={() => setView(DEFAULT_VIEW)}>Reset</button> : null}
        <button disabled={loading} onClick={load}>{loading ? "Loading…" : "Reload"}</button>
      </div>
      <PackageSelect capability="ticket" value={selection} onChange={setSelection} />
      <div className="filters">
        <span className="muted">Project</span>
        {projects.map((p) => (
          <button key={p} className={`chip ${view.projects.includes(p) ? "on" : ""}`}
            onClick={() => setView({ projects: toggle(view.projects, p) })}>{p}</button>
        ))}
        <span className="muted sep">Priority</span>
        {priorities.map((p) => (
          <button key={p} className={`chip ${view.priorities.includes(p) ? "on" : ""}`}
            onClick={() => setView({ priorities: toggle(view.priorities, p) })}>{p}</button>
        ))}
        <span className="muted sep">Status</span>
        {statuses.map((st) => (
          <button key={st} className={`chip ${view.statuses.includes(st) ? "on" : ""}`}
            onClick={() => setView({ statuses: toggle(view.statuses, st) })}>{st}</button>
        ))}
        <span className="muted sep">Dev team</span>
        {(["any", "with", "without"] as TeamFilter[]).map((v) => (
          <button key={v} className={`chip ${view.team === v ? "on" : ""}`} onClick={() => setView({ team: v })}>
            {v === "any" ? "any" : v === "with" ? "with team" : "not with team"}
          </button>
        ))}
      </div>
      {error && <div className="error">{error}</div>}
      {tickets && shown.length === 0 && <p className="empty">No tickets match.</p>}
      {shown.length > 0 && (
        <table className="clickable">
          <thead>
            <tr>
              {header("key", "Ticket")}
              {header("priority", "Priority")}
              {header("status", "Status")}
              {header("summary", "Summary")}
              {header("due", "Due")}
              {header("updated", "Updated")}
              {header("created", "Created")}
              {header("team", "Dev team")}
              <th className="sortable right" onClick={() => setView({ sort: "tracker", desc: false })}>
                {view.sort === "tracker" ? "recently updated first" : "↺ tracker order"}
              </th>
            </tr>
          </thead>
          <tbody>
            {shown.map((t) => (
              <tr key={t.key} onClick={() => setOpen(t.key)}>
                <td onClick={(e) => e.stopPropagation()}><Link url={t.url} label={t.key} /></td>
                <td><span className={`prio p-${(t.priority || "none").toLowerCase()}`}>{t.priority || "–"}</span></td>
                <td>{t.status}</td>
                <td>
                  {t.summary}
                  {t.labels.length > 0 && <div className="muted small">{t.labels.join(", ")}</div>}
                </td>
                <td className={`nowrap ${overdue(t) ? "error" : ""}`} title={overdue(t) ? "overdue" : ""}>{day(t.due)}</td>
                <td className="nowrap" title={t.updated}>{t.updated && !isNaN(+parse(t.updated)) ? ago(+parse(t.updated) / 1000) : ""}</td>
                <td className="nowrap muted" title={t.created}>{day(t.created)}</td>
                <td onClick={(e) => e.stopPropagation()}>
                  {t.team_state ? (
                    <a href="#" onClick={(e) => { e.preventDefault(); onOpenIssue(t.key); }}>
                      <span className={`state s-${t.team_state.toLowerCase()}`}>{t.team_state}</span>
                    </a>
                  ) : (
                    <span className="muted">–</span>
                  )}
                </td>
                <td className="right" onClick={(e) => e.stopPropagation()}><SendButton selection={selection} ticket={t} onSent={load} /></td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </>
  );
}

/// Two clicks: starting a run spends quota.
function SendButton({ ticket, onSent, selection }: { ticket: Ticket; onSent: () => void; selection: Selection }) {
  const [armed, setArmed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!armed) return;
    const t = setTimeout(() => setArmed(false), 4000);
    return () => clearTimeout(t);
  }, [armed]);
  useEffect(() => setArmed(false), [selection]);

  const active = ticket.team_state && ticket.team_state !== "DONE";
  if (active) return null;

  const send = async () => {
    if (!armed) return setArmed(true);
    setBusy(true);
    try {
      await invoke("start_ticket", { key: ticket.key, ...selection });
      setError(null);
      onSent();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
      setArmed(false);
    }
  };

  return (
    <>
      <button className={armed ? "primary" : ""} disabled={busy} onClick={send}>
        {busy ? "Sending…" : armed ? "Confirm" : ticket.team_state === "DONE" ? "Run again" : "Send to dev team"}
      </button>
      {error && <div className="error">{error}</div>}
    </>
  );
}

interface FullTicket {
  key: string;
  summary: string;
  description: string;
  status: string;
  labels: string[];
  url: string;
  team_state: string | null;
  comments: { author: string; by_me: boolean; body: string; created: string }[];
}

function TicketDetail(props: {
  selection: Selection;
  onSelection: (selection: Selection) => void;
  ticketKey: string;
  row?: Ticket;
  onBack: () => void;
  onOpenIssue: (key: string) => void;
  onSent: () => void;
}) {
  const [t, setT] = useState<FullTicket | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(() => {
    invoke<FullTicket>("ticket", { key: props.ticketKey }).then(setT).catch((e) => setError(String(e)));
  }, [props.ticketKey]);
  useEffect(load, [load]);

  return (
    <div className="detail">
      <button className="back" onClick={props.onBack}>← My tickets</button>
      {error && <div className="error">{error}</div>}
      {!t && !error && <p className="muted">Loading…</p>}
      {t && (
        <>
          <header className="detail-head">
            <h2>{t.key} <span className="title">{t.summary}</span></h2>
            <span className="state">{t.status || "no status"}</span>
          </header>
          <dl className="facts">
            <dt>Ticket</dt><dd><Link url={t.url} /></dd>
            <dt>Labels</dt><dd>{t.labels.length ? t.labels.join(", ") : <span className="muted">none</span>}</dd>
            <dt>Dev team</dt>
            <dd>
              {t.team_state ? (
                <a href="#" onClick={(e) => { e.preventDefault(); props.onOpenIssue(t.key); }}>
                  <span className={`state s-${t.team_state.toLowerCase()}`}>{t.team_state}</span> open progress →
                </a>
              ) : <span className="muted">not with the team</span>}{" "}
              {props.row && <PackageSelect capability="ticket" value={props.selection} onChange={props.onSelection} />}
              {props.row && <SendButton selection={props.selection} ticket={{ ...props.row, team_state: t.team_state }} onSent={() => { load(); props.onSent(); }} />}
            </dd>
          </dl>
          <section>
            <h3>Description</h3>
            {t.description ? <pre className="text">{t.description}</pre> : <p className="muted">No description.</p>}
          </section>
          <section>
            <h3>Comments ({t.comments.length})</h3>
            {t.comments.length === 0 && <p className="muted">No comments.</p>}
            {t.comments.map((c, i) => (
              <div key={i} className={`comment ${c.by_me ? "mine" : ""}`}>
                <div className="muted small">
                  <b>{c.author || (c.by_me ? "you" : "someone")}</b>
                  {c.created && ` · ${new Date(c.created).toLocaleString()}`}
                </div>
                <pre className="text">{c.body}</pre>
              </div>
            ))}
          </section>
        </>
      )}
    </div>
  );
}
