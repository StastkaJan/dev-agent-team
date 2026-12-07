import { useEffect, useState } from "react";
import { filteredSummary, pieceKey, type Snippet, type Snippets } from "./guided";
import { Link } from "./util";
import { Markdown } from "./Chat";

/// ADR 0039 §3: the Guided review as steps, one on screen at a time (docs/ui-mockups #review).
export interface Finding { id?: string; file: string; line?: number | null; severity?: string; comment?: string; anchor?: string }
export default function GuidedReview(props: {
  title: string | null;
  ticket: { key: string; title?: string | null; url?: string | null } | null;
  body: string | null;
  snippets: Snippets;
  shown: Set<string>;
  onShow: (s: Snippet) => void;
  renderSnippet: (s: Snippet) => React.ReactNode;
  /// Own runs: the trace panel; PRs: null with `traceWhy`.
  trace: React.ReactNode;
  traceWhy: string;
  findings: Finding[];
  rejected: Finding[];
  /// The diff lines around `file:line`, or null when they aren't in the diff.
  renderAround: (file: string, line: number) => React.ReactNode;
  evidence: React.ReactNode;
  /// Nothing to show under Evidence (no CI, checks or gates).
  noEvidence: boolean;
  missing: string[];
}) {
  const { snippets, shown } = props;
  const seen = (s: Snippet) => s.pieces.length > 0 && s.pieces.every((p) => shown.has(pieceKey(p)));
  const mustReadDone = snippets.mustRead.filter(seen).length;
  const [visited, setVisited] = useState<Set<number>>(new Set([0]));
  const steps: { label: string; why?: string; done: boolean }[] = [
    { label: "Intent", done: visited.has(0) },
    { label: "Trace", why: props.trace ? undefined : props.traceWhy, done: visited.has(1) },
    { label: `Tests ${snippets.tests.filter(seen).length}/${snippets.tests.length}`, why: snippets.tests.length ? undefined : "no test changes to read",
      done: snippets.tests.every(seen) && visited.has(2) },
    { label: `Must-read ${mustReadDone}/${snippets.mustRead.length}`, why: snippets.mustRead.length ? undefined : "nothing must-read",
      done: mustReadDone === snippets.mustRead.length && visited.has(3) },
    { label: `Skim ${snippets.skim.length}`, why: snippets.skim.length ? undefined : "nothing left to skim", done: visited.has(4) },
    { label: `Findings ${props.findings.length}`, why: props.findings.length ? undefined : "the reviewers kept no findings", done: visited.has(5) },
    { label: "Evidence", why: props.noEvidence ? "no CI, checks or gate results" : undefined, done: visited.has(6) },
  ];
  // A step with nothing in it is done by definition: shown ✓, not clickable.
  for (const s of steps) if (s.why) s.done = true;
  const enabled = (i: number) => !steps[i].why;
  const [step, setStepState] = useState(0);
  const setStep = (i: number) => { setStepState(i); setVisited((v) => new Set(v).add(i)); };
  const move = (d: 1 | -1) => {
    for (let i = step + d; i >= 0 && i < steps.length; i += d) if (enabled(i)) return setStep(i);
  };
  const [focus, setFocus] = useState<{ list: "tests" | "mustRead" | "skim"; index: number } | null>(null);
  const showFinding = (f: Finding) => {
    for (const [list, stepIndex] of [["mustRead", 3], ["tests", 2], ["skim", 4]] as const) {
      const index = snippets[list].findIndex((s) => s.file === f.file);
      if (index >= 0) { setFocus({ list, index }); return setStep(stepIndex); }
    }
  };

  const walk = (list: "tests" | "mustRead" | "skim", table: boolean) =>
    <Walk key={list} snippets={snippets[list]} seen={seen} onShow={props.onShow} renderSnippet={props.renderSnippet} table={table}
      start={focus?.list === list ? focus.index : 0} />;

  const bySeverity = (sev: string) => props.findings.filter((f) => (f.severity ?? "minor") === sev);
  const severities = [...new Set(props.findings.map((f) => f.severity ?? "minor"))]
    .sort((a, b) => rankSeverity(a) - rankSeverity(b)).filter((s) => s !== "nit");
  const findingRow = (f: Finding, i: number) => (
    <li key={f.id ?? i} className="finding">
      <div><code>{f.file}{f.line ? `:${f.line}` : ""}</code> {f.comment}{" "}
        {f.anchor !== "outside_diff" && <button className="link" onClick={() => showFinding(f)}>open in its step</button>}</div>
      {f.line ? props.renderAround(f.file, f.line) : null}
    </li>
  );

  return (
    <section className="guided">
      <nav className="steps" aria-label="Review steps">
        {steps.map((s, i) => (
          <button key={i} className={i === step ? "cur" : s.why ? "done" : s.done ? "done" : undefined} disabled={!enabled(i)}
            title={s.why} aria-current={i === step ? "step" : undefined} onClick={() => setStep(i)}>
            {i + 1} {s.label}{s.done && i !== step ? " ✓" : ""}
          </button>
        ))}
      </nav>

      <div className="card plain guided-step">
        {step === 0 && <>
          <h2>{props.title ?? "Intent"}</h2>
          {props.ticket && <div className="small">Ticket: {props.ticket.url ? <Link url={props.ticket.url} label={props.ticket.key} /> : <b>{props.ticket.key}</b>} {props.ticket.title}</div>}
          {props.body ? <div className="guided-md"><Markdown text={props.body} /></div> : <p className="muted small">No description.</p>}
          <p>
            To read: <b>{snippets.mustRead.length}</b> must-read, <b>{snippets.tests.length}</b> test and <b>{snippets.skim.length}</b> skim snippet(s).
            {snippets.filtered.length > 0 && <> Filtered out: {filteredSummary(snippets.filtered)}.</>}
          </p>
          {props.missing.map((m) => <div key={m} className="muted small">Missing: {m}</div>)}
          {snippets.filtered.length > 0 && (
            <details>
              <summary>Filtered changes ({snippets.filtered.length})</summary>
              {snippets.filtered.map((s) => (
                <details key={s.key} className="must-read-item">
                  <summary><code>{s.file} › {s.symbol}</code> <span className="muted small">{s.filtered}</span></summary>
                  {s.pieces.length > 0 && props.renderSnippet(s)}
                </details>
              ))}
            </details>
          )}
        </>}
        {step === 1 && props.trace}
        {step === 2 && walk("tests", true)}
        {step === 3 && walk("mustRead", true)}
        {step === 4 && walk("skim", false)}
        {step === 5 && <>
          <h2>Findings</h2>
          {props.findings.length === 0 && <p className="muted small">The reviewers kept no findings.</p>}
          {severities.map((sev) => <div key={sev}><b>{sev}</b><ul>{bySeverity(sev).map(findingRow)}</ul></div>)}
          {bySeverity("nit").length > 0 && <details><summary>{bySeverity("nit").length} nit(s)</summary><ul>{bySeverity("nit").map(findingRow)}</ul></details>}
          {props.rejected.length > 0 && (
            <details><summary className="muted">{props.rejected.length} rejected by the verifier</summary>
              <ul>{props.rejected.map(findingRow)}</ul>
            </details>
          )}
        </>}
        {step === 6 && <><h2>Evidence</h2>{props.evidence}</>}
        <div className="actions">
          <button disabled={!steps.slice(0, step).some((_, i) => enabled(i))} onClick={() => move(-1)}>Back</button>
          <button className="primary" disabled={!steps.slice(step + 1).some((_, i) => enabled(step + 1 + i))} onClick={() => move(1)}>Next step</button>
        </div>
      </div>
    </section>
  );
}

const rankSeverity = (s: string) => ["blocker", "critical", "major", "minor", "previous", "nit"].indexOf(s) + 1 || 9;

/// One snippet at a time; showing it marks it read. With `table`, the mockup's list above it.
function Walk({ snippets, seen, onShow, renderSnippet, table, start }: {
  snippets: Snippet[]; seen: (s: Snippet) => boolean; onShow: (s: Snippet) => void;
  renderSnippet: (s: Snippet) => React.ReactNode; table: boolean; start: number;
}) {
  const [i, setI] = useState(Math.min(start, snippets.length - 1));
  useEffect(() => { setI(Math.min(start, snippets.length - 1)); }, [start]);
  const cur = snippets[i];
  useEffect(() => { if (cur) onShow(cur); }, [cur?.key]);
  if (!cur) return <p className="muted small">Nothing here.</p>;
  return <>
    {table && (
      <table className="snippet-table"><tbody>
        {snippets.map((s, k) => (
          <tr key={s.key} className={k === i ? "cur" : undefined} onClick={() => setI(k)}>
            <td>{seen(s) ? "✓" : "○"}</td>
            <td><button className="link"><code>{s.file} › {s.symbol}</code></button></td>
            <td className="muted small">{s.reasons.join(" · ")}</td>
          </tr>
        ))}
      </tbody></table>
    )}
    <div className="snippet-nav">
      <button disabled={i === 0} onClick={() => setI(i - 1)}>‹ Prev</button>
      <span className="muted small">{i + 1} of {snippets.length}</span>
      <button disabled={i === snippets.length - 1} onClick={() => setI(i + 1)}>Next ›</button>
    </div>
    {renderSnippet(cur)}
  </>;
}
