import { useEffect, useRef, useState } from "react";
import { Code } from "./Code";
import { invoke } from "@tauri-apps/api/core";
import { ModelUsage, QuotaUsed, num } from "./util";

interface Entry {
  kind: "init" | "text" | "thinking" | "tool" | "result" | "done" | "error";
  title: string;
  body: string;
  is_error: boolean;
}
interface Job {
  id: string;
  input: any;
  finished: any;
  entries: Entry[];
  next: number;
  more: boolean;
}

/// One agent job: live transcript (polled while running), full input and output.
export default function JobView({ id, onClose }: { id: string; onClose: () => void }) {
  const [entries, setEntries] = useState<Entry[]>([]);
  const [job, setJob] = useState<Job | null>(null);
  const [tab, setTab] = useState<"transcript" | "input" | "output">("transcript");
  const [error, setError] = useState<string | null>(null);
  const next = useRef(0);
  const bottom = useRef<HTMLDivElement>(null);
  const follow = useRef(true);

  useEffect(() => {
    let stop = false;
    const poll = async () => {
      try {
        const j = await invoke<Job>("job", { id, from: next.current });
        if (stop) return;
        next.current = j.next;
        setJob(j);
        if (j.entries.length) setEntries((e) => [...e, ...j.entries]);
        if (!j.finished || j.more) setTimeout(poll, j.more ? 0 : 2000);
      } catch (e) {
        setError(String(e));
      }
    };
    poll();
    return () => { stop = true; };
  }, [id]);

  useEffect(() => {
    if (follow.current) bottom.current?.scrollIntoView({ block: "end" });
  }, [entries.length]);

  const f = job?.finished;
  const role = f?.role ?? id.split("-").slice(2, -1).join("-");
  const tokens = f?.tokens ? f.tokens.input + f.tokens.output + f.tokens.cache_read + f.tokens.cache_write : null;

  return (
    <div className="overlay" onClick={onClose}>
      <div className="panel" onClick={(e) => e.stopPropagation()}>
        <header className="panel-head">
          <div>
            <b>{role}</b> <span className="muted">{id}</span>
            <div className="muted small">
              {!f ? <span className="live">● running</span> : f.error ? <span className="error">{f.error}</span> : f.output?.status}
              {f?.models ? <> · <ModelUsage models={f.models} /> <QuotaUsed q={f.quota} /></> : <>
                {f && ` · $${(f.cost_usd ?? 0).toFixed(4)}`}
                {tokens != null && ` · ${num(tokens)} tokens`}
              </>}
              {f?.credential && ` · ${f.credential}`}
            </div>
          </div>
          <button onClick={onClose}>Close</button>
        </header>
        <nav className="subnav">
          {(["transcript", "input", "output"] as const).map((t) => (
            <button key={t} className={tab === t ? "on" : ""} onClick={() => setTab(t)}>{t}</button>
          ))}
        </nav>
        {error && <div className="error">{error}</div>}
        <div
          className="panel-body"
          onScroll={(e) => {
            const el = e.currentTarget;
            follow.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
          }}
        >
          {tab === "transcript" && (
            <>
              {entries.length === 0 && <p className="muted">No transcript yet.</p>}
              {entries.map((e, i) => <EntryRow key={i} e={e} />)}
              <div ref={bottom} />
            </>
          )}
          {tab === "input" && <pre className="json"><Code text={JSON.stringify(job?.input, null, 2) ?? ""} lang="json" /></pre>}
          {tab === "output" && (
            f?.output ? <pre className="json"><Code text={JSON.stringify(f.output, null, 2)} lang="json" /></pre> : <p className="muted">Not finished yet.</p>
          )}
        </div>
      </div>
    </div>
  );
}

function EntryRow({ e }: { e: Entry }) {
  const [open, setOpen] = useState(e.kind === "text");
  const collapsible = e.kind === "tool" || e.kind === "result" || e.kind === "thinking" || e.kind === "init";
  return (
    <div className={`entry e-${e.kind} ${e.is_error ? "e-error" : ""}`}>
      <div className="entry-title" onClick={() => collapsible && setOpen(!open)}>
        {collapsible && <span className="caret">{open ? "▾" : "▸"}</span>} {e.title}
      </div>
      {open && e.body && <pre><Code text={e.body} lang={e.kind === "tool" ? "json" : ""} /></pre>}
    </div>
  );
}
