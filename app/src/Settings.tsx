import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { packageRoutes, type Package } from "./Packages";
import Workers from "./Workers";
import { LoginUrl, ago, mcpLogin as startMcpLogin } from "./util";
import type { Connection, Issue } from "./types";
import RemoteSettings, { type RemoteInfo } from "./RemoteSettings";
import { PackageDiagram } from "./Workflows";

interface Repository {
  name: string; vcs: string; workspace: string; project: string;
  api_url: string; source: string | null; base: string;
}
/** A package's or the team's user checks (ADR 0004); unset ones are dat's default. */
interface Checks { plan_approve?: string; local_review?: boolean; remote_review?: boolean }
export interface SettingsData {
  profile: string; profiles: string[]; profile_from_env: boolean;
  app_packages: ("coding" | "reviews" | "chat")[];
  tracker: { kind: string; base_url: string; backlog_jql: string; jql: string; trigger_keyword: string };
  review_auto: boolean; repos: Repository[]; overrides: boolean;
  secrets: { key: string; configured: boolean }[];
  packages: (Package & { checks?: Checks; source?: { url: string; commit: string } })[];
  package_errors: { id: string; error: string }[];
  member?: { org: string; handle: string } | null;
  data_dir?: string;
  profile_source?: { dir: string; remote: string | null; fetched: number | null; overlay: string };
  checks_floor?: Checks; forbid?: string[]; run_on?: string | null;
  remote?: RemoteInfo;
  credentials?: { id: string; kind: string; max_concurrent: number; reserve_for_human: boolean; codex: boolean }[];
  repo_info?: Record<string, { run_on: string | null; overrides: string[] }>;
}
const changed = () => window.dispatchEvent(new Event("settings-changed"));

const FEATURES = { coding: "Coding (runs, Start → send to team)", reviews: "Reviews", chat: "Chat" } as const;
/** `plan_approve: big_only, local_review`: the checks that are on. */
const checksText = (c?: Checks) => Object.entries(c ?? {}).filter(([, v]) => v && v !== "never")
  .map(([k, v]) => typeof v === "string" ? `${k}: ${v}` : k).join(", ");
const PROVIDER: Record<string, string> = { jira: "Jira", github: "GitHub", gitlab: "GitLab", bitbucket: "Bitbucket", local: "Local" };
// Credentials each provider needs; Claude and Codex tokens are managed as subscriptions in the Subscriptions tab.
const NEEDS: Record<string, string[]> = { github: ["GITHUB_TOKEN"], gitlab: ["GITLAB_TOKEN"], bitbucket: ["BITBUCKET_EMAIL", "BITBUCKET_TOKEN"], jira: ["JIRA_EMAIL", "JIRA_TOKEN"] };
// Every provider also works with its CLI's own login (connections::resolve).
const CLI: Record<string, string> = { jira: "acli", bitbucket: "bkt", github: "gh", gitlab: "glab" };
const LOGIN: Record<string, string> = { jira: "acli jira auth login --web", bitbucket: "bkt auth login", github: "gh auth login", gitlab: "glab auth login" };
const TOKEN_PAGE: Record<string, string> = {
  jira: "https://id.atlassian.com/manage-profile/security/api-tokens", github: "https://github.com/settings/tokens",
  gitlab: "https://gitlab.com/-/user_settings/personal_access_tokens", bitbucket: "https://bitbucket.org/account/settings/api-tokens/",
};

/// `section` comes from the route (`#/settings/<section>`): workspace, secrets (Connections),
/// packages, workers (Machines), remote. Laid out as docs/ui-mockups (ui.md › Settings).
export default function Settings({ section = "workspace", issues = [], onOpenIssue }: { section?: string; issues?: Issue[]; onOpenIssue?: (key: string) => void }) {
  const [data, setData] = useState<SettingsData | null>(null);
  // The last saved settings: instant-apply switches save these, not the form's unsaved edits.
  const [saved, setSaved] = useState<SettingsData | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState(false);
  const [dirty, setDirty] = useState(false);
  const [updating, setUpdating] = useState(false);
  const [profile, setProfile] = useState("");
  const [url, setUrl] = useState("");
  const [revision, setRevision] = useState("");
  const [subdir, setSubdir] = useState("");
  const [installing, setInstalling] = useState(false);
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [doctor, setDoctor] = useState<{ name: string; ok: boolean; warn?: boolean; detail: string }[] | null>(null);
  const [mcp, setMcp] = useState<{ servers: Record<string, string>; restart_pending: boolean } | null>(null);
  const [loginUrl, setLoginUrl] = useState<string | null>(null);
  const [conns, setConns] = useState<Connection[] | null>(null);
  const [testing, setTesting] = useState(false);
  const [editRepo, setEditRepo] = useState<number | null>(null);
  const [editConn, setEditConn] = useState<string | null>(null);
  const [adding, setAdding] = useState<string | null>(null);
  const [diagram, setDiagram] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const d = await invoke<SettingsData>("settings");
      setData(d); setSaved(d); setProfile(d.profile); setError(null); setDirty(false); setEditRepo(null);
    } catch (e) { setError(String(e)); }
  }, []);
  useEffect(() => { load(); }, [load]);
  const checkSetup = useCallback(() => {
    invoke<{ name: string; ok: boolean; warn?: boolean; detail: string }[]>("settings_action", { action: "doctor", input: {} })
      .then(setDoctor).catch((e) => setError(String(e)));
  }, []);
  useEffect(() => { checkSetup(); }, [checkSetup]);
  const loadMcp = useCallback(() => {
    invoke<{ servers: Record<string, string>; restart_pending: boolean }>("mcp_status")
      .then(setMcp).catch((e) => setError(String(e)));
  }, []);
  useEffect(() => { loadMcp(); }, [loadMcp]);
  // dat answers from a test of the last 10 minutes unless `fresh` ("Test again").
  const loadConns = useCallback((fresh: boolean) => {
    setTesting(true);
    invoke<Connection[]>("connections", { fresh }).then(setConns).catch((e) => setError(String(e))).finally(() => setTesting(false));
  }, []);
  // Workspace shows the identities the connections log in as.
  useEffect(() => { if (section === "secrets" || section === "workspace") loadConns(false); }, [section, loadConns]);
  const mcpLogin = async (server: string) => {
    setBusy(true); setError(null); setNotice("");
    try {
      if (await startMcpLogin(server, setLoginUrl)) setNotice(`${server}: logged in.`);
      loadMcp();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); setLoginUrl(null); }
  };

  const run = async (action: string, input: unknown, message: string, replace = false) => {
    setBusy(true); setError(null); setNotice("");
    try {
      const result = await invoke<SettingsData>("settings_action", { action, input });
      if (action === "secret") {
        const { key } = input as { key: string };
        setDrafts(({ [key]: _, ...rest }) => rest);
        const current = await invoke<SettingsData>("settings");
        setData((d) => d && ({ ...d, secrets: current.secrets }));
      } else if (replace) { await load(); }
      else { setData((d) => d && ({ ...d, packages: result.packages, package_errors: result.package_errors })); }
      setNotice(message); changed();
      return true;
    } catch (e) { setError(String(e)); return false; }
    finally { setBusy(false); }
  };
  const patch = (fields: Partial<SettingsData>) => { setData((d) => d && ({ ...d, ...fields })); setDirty(true); };
  const repoPatch = (index: number, fields: Partial<Repository>) => {
    if (data) patch({ repos: data.repos.map((r, i) => i === index ? { ...r, ...fields } : r) });
  };
  const saveInput = (d: SettingsData) => {
    const { profile, app_packages, tracker, review_auto, repos } = d;
    return { profile, app_packages, tracker, review_auto, repos };
  };
  const save = () => data && run("save", saveInput(data), "Settings saved. The runner applies them after current steps finish.", true);
  // Features apply on click (no Save): the saved settings with just this switch changed; unsaved
  // repo or tracker edits stay in the form.
  const applyNow = async (fields: Pick<SettingsData, "app_packages"> | Pick<SettingsData, "review_auto">, message: string) => {
    if (!saved) return;
    setBusy(true); setError(null); setNotice("");
    try {
      await invoke("settings_action", { action: "save", input: saveInput({ ...saved, ...fields }) });
      setSaved({ ...saved, ...fields });
      setData((d) => d && ({ ...d, ...fields }));
      setNotice(message); changed();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };
  const removePackage = (id: string) => run("remove", { id }, `Removed ${id}.`);

  if (!data) return <div>{error ? <div className="error">{error}<button onClick={load}>Retry</button></div> : "Loading settings…"}</div>;

  const saveSecret = (key: string) => run("secret", { key, value: drafts[key] }, `${key} saved.`);
  // A plain function, not a component: an inner component would remount the input on each keystroke.
  const secretField = (k: string) => {
    const configured = !!data.secrets.find((s) => s.key === k)?.configured;
    return <div className="secret-field" key={k}>
      <code>{k}</code>
      <span className={configured ? "chip ok" : "chip"}>{configured ? "✓ set" : "not set"}</span>
      <input type="password" autoComplete="new-password" aria-label={`New value for ${k}`} placeholder={configured ? "Replace…" : k.endsWith("_EMAIL") ? "Email" : "Token"}
        value={drafts[k] ?? ""} onChange={(e) => setDrafts({ ...drafts, [k]: e.target.value })}
        onKeyDown={(e) => e.key === "Enter" && drafts[k] && saveSecret(k)} />
      <button disabled={!drafts[k]} onClick={() => saveSecret(k)}>Save</button>
      {configured && <button onClick={() => run("secret", { key: k, value: "" }, `${k} removed.`)}>Remove</button>}
    </div>;
  };
  const tokenHelp = (kind: string) => <p className="small muted">
    Use your existing <code>{CLI[kind]}</code> login (<code>{LOGIN[kind]}</code>) and leave these empty, or paste a token
    {TOKEN_PAGE[kind] && <> from <a href={TOKEN_PAGE[kind]} target="_blank" rel="noreferrer">{PROVIDER[kind]}’s token page</a></>}.
    Saved in the app’s private .env file (owner access only) and never shown again.</p>;
  const trackerForm = <div className="settings-grid">
    <label>Tracker<select value={data.tracker.kind} onChange={(e) => patch({ tracker: { ...data.tracker, kind: e.target.value } })}><option value="jira">Jira</option><option value="local">Local sandbox</option></select></label>
    <label>Jira URL<input type="url" placeholder="https://your-team.atlassian.net" value={data.tracker.base_url} onChange={(e) => patch({ tracker: { ...data.tracker, base_url: e.target.value } })} /></label>
    <label>My tickets query<input value={data.tracker.backlog_jql} onChange={(e) => patch({ tracker: { ...data.tracker, backlog_jql: e.target.value } })} /></label>
    <label>Automation query<input value={data.tracker.jql} onChange={(e) => patch({ tracker: { ...data.tracker, jql: e.target.value } })} /></label>
    <label>Trigger keyword<input value={data.tracker.trigger_keyword} onChange={(e) => patch({ tracker: { ...data.tracker, trigger_keyword: e.target.value } })} /></label>
  </div>;
  // connections::list puts the tracker first, then one row per VC provider and host.
  const connOf = (vcs: string) => conns?.find((c, i) => i > 0 && c.kind === vcs)?.name ?? PROVIDER[vcs] ?? vcs;
  const identities = conns?.filter((c) => c.identity).map((c) => `${c.identity} (${c.name})`).join(", ");
  const src = data.profile_source;
  const floor = checksText(data.checks_floor);
  const kv = (rows: [string, React.ReactNode][]) => <table className="kv-table"><tbody>
    {rows.map(([k, v]) => <tr key={k}><td className="muted">{k}</td><td>{v}</td></tr>)}</tbody></table>;
  const otherKeys = data.secrets.filter((s) => !s.key.startsWith("CLAUDE_TOKEN_") && !s.key.startsWith("CODEX_TOKEN_")
    && !Object.values(NEEDS).flat().includes(s.key)).map((s) => s.key);
  const shownPackage = data.packages.find((p) => p.id === diagram) ?? data.packages[0];

  return <div className="settings">
    {error && <div role="alert" className="error">{error}</div>}
    {notice && <p role="status" className="settings-notice">{notice}</p>}
    {dirty && <div className="card warn save-bar">
      <span>Unsaved changes to repositories or the tracker.</span>
      <span><button className="primary" disabled={busy} onClick={save}>{busy ? "Working…" : "Save changes"}</button> <button disabled={busy} onClick={load}>Discard</button></span>
    </div>}
    <fieldset disabled={busy}>
      {section === "workspace" && <>
        <div className="cards-2">
          <section className="card plain"><h2>Member</h2>
            {kv([
              ["Handle", data.member?.handle ?? <span className="muted">— (not linked to an org)</span>],
              ["Org", data.member ? data.member.org : <span className="muted">none · link one with <code>dat org login</code></span>],
              ["Identity on PRs and comments", identities || <span className="muted">{conns ? "— (no logged-in connection)" : "Checking…"}</span>],
              ["Data dir", <code>{data.data_dir ?? "—"}</code>],
            ])}
          </section>
          <section className="card plain"><h2>Team profile</h2>
            {kv([
              ["Profile", <div className="settings-row">
                <select aria-label="Active profile" value={profile} disabled={data.profile_from_env || dirty} onChange={(e) => setProfile(e.target.value)}>
                  {data.profiles.map((p) => <option key={p}>{p}</option>)}
                </select>
                <button disabled={data.profile_from_env || dirty || profile === data.profile} onClick={() => run("profile", { profile }, "Profile selected.", true)}>Switch</button>
                {data.profile_from_env && <span className="chip" title="This session's profile is set by DAT_PROFILE: remove it and restart to switch here">locked by DAT_PROFILE</span>}
              </div>],
              ["Source", src ? <><code>{src.remote ?? "this checkout"}</code> <span className="small muted">profiles/{data.profile}</span></> : "—"],
              ["Fetched", src?.fetched ? <>{ago(src.fetched)} <span className="small muted">· kept in the checkout for offline</span></> : <span className="muted">never</span>],
              ["Your changes", data.overrides
                ? <><span className="small muted">in <code>config/local/{data.profile}/</code></span> <button disabled={dirty} onClick={() => confirm("Drop your personal changes and use the team profile as it is?") && run("reset", {}, "Back to the team profile.", true)}>Reset to team profile</button></>
                : <span className="muted">none</span>],
              ["Check floor", floor ? <>{floor} <span className="chip">locked</span></> : "none"],
              ["Forbidden routes", data.forbid?.length ? <>{data.forbid.join(", ")} <span className="chip">locked</span></> : "none"],
            ])}
          </section>
        </div>
        <section className="card plain"><h2>Features</h2>
          <div className="small muted">What you use dat for. Tickets, Usage and Settings are always on.</div>
          <div className="feature-checks">
            {(["coding", "reviews", "chat"] as const).map((id) => <label key={id}>
              <input type="checkbox" checked={data.app_packages.includes(id)} onChange={(e) => applyNow({ app_packages: e.target.checked ? [...data.app_packages, id] : data.app_packages.filter((p) => p !== id) }, `${FEATURES[id]} ${e.target.checked ? "on" : "off"}.`)} /> {FEATURES[id]}
            </label>)}
            <label className="muted"><input type="checkbox" checked={data.review_auto} disabled={!data.app_packages.includes("reviews")} onChange={(e) => applyNow({ review_auto: e.target.checked }, e.target.checked ? "New review requests start automatically." : "Review requests wait for you.")} /> Start new review requests automatically</label>
          </div>
        </section>
        <section className="card plain"><header><h2>Repos</h2>
          <button onClick={() => { patch({ repos: [...data.repos, { name: "", vcs: "github", workspace: "", project: "", api_url: "", source: null, base: "" }] }); setEditRepo(data.repos.length); }}>Add repository</button></header>
          <table>
            <thead><tr><th>Repo</th><th>Connection</th><th>Default package</th><th>Default machine</th><th>Overrides</th><th></th></tr></thead>
            <tbody>{data.repos.map((r, i) => {
              const info = data.repo_info?.[r.name];
              const open = editRepo === i || !r.name;
              return [<tr key={i}>
                <td>{r.name || <span className="muted">new</span>}</td>
                <td>{connOf(r.vcs)}</td>
                <td className="muted" title="Chosen per run when you start it">—</td>
                <td>{info?.run_on ?? data.run_on ?? "local"}</td>
                <td className="muted">{info?.overrides.length ? info.overrides.join(", ") : "—"}</td>
                <td className="right">{r.name && <button aria-expanded={open} onClick={() => setEditRepo(open ? null : i)}>{open ? "Close" : "Edit"}</button>}</td>
              </tr>, open && <tr key={`${i}-edit`} className="edit-row"><td colSpan={6}><div className="settings-grid">
                <label>PR provider<select value={r.vcs} onChange={(e) => repoPatch(i, { vcs: e.target.value, api_url: "" })}>
                  <option value="github">GitHub</option><option value="gitlab">GitLab</option><option value="bitbucket">Bitbucket Cloud</option>{r.vcs === "local" && <option value="local">Local sandbox</option>}
                </select></label>
                <label>Remote project<input placeholder={r.vcs === "gitlab" ? "https://gitlab.example.com/group/project" : "owner/repository"} value={r.project || (r.workspace && r.name ? `${r.workspace}/${r.name}` : "")} onChange={(e) => repoPatch(i, { project: e.target.value, workspace: "" })} /></label>
                <label>API URL (optional)<input type="url" placeholder={r.vcs === "gitlab" ? "https://gitlab.example.com/api/v4" : r.vcs === "github" ? "https://api.github.com" : "Default provider API"} value={r.api_url} onChange={(e) => repoPatch(i, { api_url: e.target.value })} disabled={r.vcs === "local"} /></label>
                <div className="settings-row"><button onClick={() => { patch({ repos: data.repos.filter((_, n) => n !== i) }); setEditRepo(null); }}>Remove repository</button></div>
              </div></td></tr>];
            })}</tbody>
          </table>
          <p className="small muted">The app manages each checkout and uses the repository’s default branch. For GitLab, paste the repository URL to fill in the project and API URL on save.
            {data.repos.some((r) => r.vcs === "gitlab") && " GitLab “Request changes” removes your approval and posts a note; it does not set a blocking verdict."}</p>
        </section>
        <h2 className="group-title">Maintenance</h2>
        <div className="cards-2">
          <section className="card plain"><header><h2>Setup check</h2><button onClick={checkSetup}>Check again</button></header>
            {!doctor ? <p className="muted">Checking…</p> : <table><tbody>{doctor.map((c) => <tr key={c.name}>
              <td className="nowrap">{c.name}</td>
              <td><span className={`chip ${!c.ok ? "er" : c.warn ? "wt" : "ok"}`}>{!c.ok ? "needs setup" : c.warn ? "warning" : "ok"}</span></td>
              <td className={c.ok && !c.warn ? "muted" : ""}>{c.detail}</td>
            </tr>)}</tbody></table>}
          </section>
          <div className="stack">
            <section className="card plain"><header><h2>MCP servers</h2><button onClick={loadMcp}>Refresh</button></header>
              {!mcp ? <p className="muted">Checking…</p> : Object.keys(mcp.servers).length === 0 ? <p className="muted">No MCP servers configured.</p> : <table><tbody>{Object.entries(mcp.servers).map(([name, state]) => <tr key={name}>
                <td className="nowrap">{name}</td>
                <td><span className={`chip ${state === "ok" ? "ok" : "er"}`}>{state === "ok" ? "ok" : state === "needs_login" ? "needs login" : "down"}</span></td>
                <td className={state === "ok" ? "muted" : ""}>{state === "needs_login" ? <button disabled={busy} onClick={() => mcpLogin(name)}>Log in</button> : state === "ok" ? "" : state.replace(/^down:\s*/, "")}</td>
              </tr>)}</tbody></table>}
              <LoginUrl url={loginUrl} />
              {mcp?.restart_pending && <p className="muted">Restart pending (new image).</p>}
            </section>
            <section className="card plain"><header><h2>Update dat</h2>
              <button disabled={updating} onClick={() => { setUpdating(true); invoke<string>("update_dat").then((log) => setNotice(`Updating; the app restarts when done. Log: ${log}`)).catch((e) => { setUpdating(false); setError(String(e)); }); }}>{updating ? "Updating…" : "Update now"}</button></header>
              <p className="small muted">Pulls the checkout, rebuilds dat and the app, waits for running jobs, then restarts everything.</p>
            </section>
          </div>
        </div>
      </>}
      {section === "secrets" && <>
        <table>
          <thead><tr><th>Connection</th><th>Kind</th><th>Login</th><th>Repos</th><th>Status</th><th></th></tr></thead>
          <tbody>{!conns ? <tr><td colSpan={6} className="muted">Checking…</td></tr> : conns.map((c, i) => {
            const tracker = i === 0;
            // ponytail: counts by provider; two hosts of one provider count each other's repos.
            const repos = data.repos.filter((r) => r.vcs === c.kind).length;
            const fixable = c.status !== "ok" && c.auth !== "local";
            const open = editConn === c.name;
            return [<tr key={c.name}>
              <td>{c.name}{c.identity && <div className="small muted">{c.identity}</div>}</td>
              <td>{tracker ? "tracker" : "VC"} · {PROVIDER[c.kind] ?? c.kind}</td>
              <td>{c.auth === "secret" ? <><code>{c.via}</code> token</> : c.auth === "cli" ? <><code>{c.via}</code> login</> : c.auth === "local" ? "local" : <span className="muted">not connected</span>}</td>
              <td>{tracker ? "—" : repos}</td>
              <td><span className={`chip ${c.status === "ok" ? "ok" : "er"}`}>{c.status}</span>
                {c.status !== "ok" && c.detail && <div className="small er">{c.detail}</div>}
                {c.status === "ok" && c.scopes?.length ? <div className="small muted">scopes: {c.scopes.join(", ")}</div> : null}</td>
              <td className="right nowrap">
                {!fixable && <button disabled={testing || dirty} onClick={() => loadConns(true)}>{testing ? "Testing…" : "Test"}</button>}{" "}
                {(NEEDS[c.kind] || tracker) && <button className={fixable && !open ? "primary" : ""} aria-expanded={open} onClick={() => setEditConn(open ? null : c.name)}>
                  {open ? "Close" : fixable ? (c.auth === "secret" ? "Re-enter token" : "Connect") : "Edit"}</button>}
              </td>
            </tr>, open && <tr key={`${c.name}-edit`} className="edit-row"><td colSpan={6}>
              {tracker && trackerForm}
              {NEEDS[c.kind]?.map(secretField)}
              {NEEDS[c.kind] && tokenHelp(c.kind)}
            </td></tr>];
          })}</tbody>
        </table>
        <div className="settings-row">
          <button className="primary" aria-expanded={adding !== null} onClick={() => setAdding(adding === null ? "jira" : null)}>Add connection</button>
          {conns?.[0] && <span className="small muted">Tested {ago(conns[0].checked_at)}; Test checks every connection again{dirty && " (save first to test new values)"}.</span>}
        </div>
        {adding !== null && <section className="card plain"><header><h2>Add connection</h2></header>
          <label>Kind<select value={adding} onChange={(e) => setAdding(e.target.value)}>
            <option value="jira">Tracker · Jira</option><option value="github">VC · GitHub</option><option value="gitlab">VC · GitLab</option><option value="bitbucket">VC · Bitbucket</option>
          </select></label>
          {adding === "jira"
            ? <label>Jira URL<input type="url" placeholder="https://your-team.atlassian.net" value={data.tracker.kind === "jira" ? data.tracker.base_url : ""}
                onChange={(e) => patch({ tracker: { ...data.tracker, kind: "jira", base_url: e.target.value } })} /></label>
            : <p className="small">A {PROVIDER[adding]} connection serves the repos that use it: add or edit them in <a href="#/settings/workspace">Workspace › Repos</a> with PR provider {PROVIDER[adding]}.</p>}
          {NEEDS[adding].map(secretField)}
          {tokenHelp(adding)}
          <div className="settings-row">
            {dirty && <button className="primary" disabled={busy} onClick={save}>Save</button>}
            <button disabled={testing || dirty} onClick={() => loadConns(true)}>{testing ? "Testing…" : "Test"}</button>
            <span className="small muted">Test checks each login (whoami and scopes).</span>
          </div>
        </section>}
        <details className="card plain"><summary><b>Chat provider keys</b> <span className="small muted">OpenAI-compatible providers for Chat; Claude and Codex live in Subscriptions</span></summary>
          {otherKeys.map(secretField)}
        </details>
        <div className="small muted">Packages and their state diagrams: <a href="#/settings/packages">Packages &amp; workflows</a>.</div>
      </>}
      {section === "packages" && <>
        <table className="clickable">
          <thead><tr><th>Package</th><th>Routes</th><th>Checks</th><th>package check</th><th>Runs</th><th></th></tr></thead>
          <tbody>
            {data.packages.map((p) => <tr key={p.id} className={p.id === shownPackage?.id ? "on" : ""} onClick={() => setDiagram(p.id)}>
              <td><b>{p.id}@{p.version}</b> <span className="small muted">{p.name}</span>
                <div className="small muted">{p.description}</div>
                {p.source && <div className="small muted">{p.source.url} · {p.source.commit.slice(0, 12)}</div>}</td>
              <td>{packageRoutes(p).join(" · ")}</td>
              <td>{checksText(p.checks) || <span className="muted">dat default</span>}</td>
              <td><span className="chip ok">✓</span></td>
              <td>{issues.filter((i) => (i.package ?? "team") === p.id).length}</td>
              <td className="right">{!["team", "opus-light"].includes(p.id) && <button onClick={(e) => { e.stopPropagation(); removePackage(p.id); }}>Remove</button>}</td>
            </tr>)}
            {data.package_errors?.map((p) => <tr key={p.id}>
              <td><b>{p.id}</b></td><td colSpan={2} className="er small">{p.error}</td>
              <td><span className="chip er">✕</span></td><td></td>
              <td className="right"><button onClick={() => removePackage(p.id)}>Remove</button></td>
            </tr>)}
          </tbody>
        </table>
        <div className="settings-row"><button className="primary" aria-expanded={installing} onClick={() => setInstalling(!installing)}>Install package</button>
          <span className="small muted">Each run keeps its package and version; a new package applies to new runs.</span></div>
        {installing && <section className="card plain"><h2>Install from Git</h2>
          <p className="small">Paste an HTTPS repository URL from GitHub, GitLab, or another Git host. The selected folder must contain a workflow package manifest and prompts.</p>
          <label>Git repository URL<input type="url" placeholder="https://github.com/your-team/workflows.git" value={url} onChange={(e) => setUrl(e.target.value)} /></label>
          <div className="settings-row">
            <label>Branch or tag (optional)<input placeholder="Default branch" value={revision} onChange={(e) => setRevision(e.target.value)} /></label>
            <label>Package folder (optional)<input placeholder="e.g. packages/my-workflow" value={subdir} onChange={(e) => setSubdir(e.target.value)} /></label>
          </div>
          <p className="small muted">Install packages from authors you trust: their prompts guide agents that can edit your repository. Packages use the host’s existing permissions and workflows.</p>
          <button className="primary" disabled={!url.trim()} onClick={async () => { if (await run("install", { url: url.trim(), revision: revision.trim(), subdir: subdir.trim() }, "Package installed. It is now available when starting a run.")) setInstalling(false); }}>Install</button>
        </section>}
        {shownPackage && onOpenIssue && <PackageDiagram key={shownPackage.id} pkg={shownPackage} issues={issues} onOpenIssue={onOpenIssue} />}
      </>}
      {section === "remote" && <RemoteSettings info={data.remote} />}
      {/* Always mounted: unsaved worker edits and a running setup survive a tab switch. */}
      <div className="section-col" hidden={section !== "workers"}><Workers active={section === "workers"} /></div>
    </fieldset>
  </div>;
}
