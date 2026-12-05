import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { packageRoutes, type Package } from "./Packages";
import Workers from "./Workers";
import { LoginUrl, Modal, SecretInput, ago, masked, mcpLogin as startMcpLogin } from "./util";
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
  secrets: Secret[];
  packages: (Package & { checks?: Checks; source?: { url: string; commit: string } })[];
  package_errors: { id: string; error: string }[];
  member?: { org: string; handle: string } | null;
  data_dir?: string;
  profile_source?: { dir: string; remote: string | null; fetched: number | null; overlay: string };
  checks_floor?: Checks; forbid?: string[]; run_on?: string | null;
  remote?: RemoteInfo;
  credentials?: { id: string; kind: string; max_concurrent: number; reserve_for_human: boolean; codex: boolean }[];
  repo_info?: Record<string, { run_on: string | null; overrides: string[]; token_secret?: string | null; user_secret?: string | null }>;
}
/** A saved secret: never its value, at most its last 4 characters. */
type Secret = { key: string; configured: boolean; hint?: string | null };
/** What a token dialog edits: a connection (by kind, `conn` for an existing one), a repo's own token, or one key. */
type TokenTarget = { kind: string; conn?: string; repo?: string; key?: string; adding?: boolean };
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
  const [doctor, setDoctor] = useState<{ name: string; ok: boolean; warn?: boolean; detail: string }[] | null>(null);
  const [mcp, setMcp] = useState<{ servers: Record<string, string>; restart_pending: boolean } | null>(null);
  const [loginUrl, setLoginUrl] = useState<string | null>(null);
  const [conns, setConns] = useState<Connection[] | null>(null);
  const [testing, setTesting] = useState(false);
  const [editRepo, setEditRepo] = useState<number | null>(null);
  const [editConn, setEditConn] = useState<string | null>(null);
  const [dialog, setDialog] = useState<TokenTarget | null>(null);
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
      if (replace) { await load(); }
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

  const secret = (key?: string | null) => data.secrets.find((s) => s.key === key);
  // A secret saved in a dialog: only the secrets and repo tokens reload, unsaved form edits stay.
  const secretSaved = async (message: string) => {
    setDialog(null); setNotice(message); setError(null);
    const current = await invoke<SettingsData>("settings");
    setData((d) => d && ({ ...d, secrets: current.secrets, repo_info: current.repo_info }));
    setSaved((d) => d && ({ ...d, secrets: current.secrets, repo_info: current.repo_info }));
    loadConns(false); changed();
  };
  // The Jira URL from Add connection applies at once, like the feature switches.
  const saveJiraUrl = async (base_url: string) => {
    if (!saved || (saved.tracker.kind === "jira" && saved.tracker.base_url === base_url)) return;
    const tracker = { ...saved.tracker, kind: "jira", base_url };
    await invoke("settings_action", { action: "save", input: saveInput({ ...saved, tracker }) });
    setSaved({ ...saved, tracker }); setData((d) => d && ({ ...d, tracker }));
  };
  /** The connection login a repo without its own token uses, as the Login column shows it. */
  const connLogin = (c?: Connection) => !c ? <span className="muted">checking…</span>
    : c.auth === "secret" ? <><code>{c.via}</code> {masked(secret(c.via))}</>
    : c.auth === "cli" ? <><code>{c.via}</code> login</> : c.auth === "local" ? "local" : <span className="muted">not connected</span>;
  const repoToken = (r: Repository) => {
    const own = data.repo_info?.[r.name]?.token_secret;
    if (r.vcs === "local") return <span className="muted">—</span>;
    if (own) return <>own token <span className="nowrap">{masked(secret(own))}</span></>;
    // One provider token serves every repo of that provider without its own (decided 2026-12-05).
    const sharing = data.repos.filter((x) => x.vcs === r.vcs && !data.repo_info?.[x.name]?.token_secret).length;
    return <>{connLogin(conns?.find((c, i) => i > 0 && c.kind === r.vcs))}{" "}
      <span className="small muted nowrap">· shared by {sharing} repo{sharing === 1 ? "" : "s"}</span></>;
  };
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
  const otherKeys = data.secrets.filter((s) => !/^(CLAUDE_TOKEN_|CODEX_TOKEN_|REPO_)/.test(s.key)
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
                {data.profile_from_env && <span className="chip" title="This session's profile is set by DAT_PROFILE: remove it and restart to switch here">DAT_PROFILE</span>}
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
            <thead><tr><th>Repo</th><th>Connection</th><th>Token</th><th>Default machine</th><th>Overrides</th><th></th></tr></thead>
            <tbody>{data.repos.map((r, i) => {
              const info = data.repo_info?.[r.name];
              const open = editRepo === i || !r.name;
              return [<tr key={i}>
                <td>{r.name || <span className="muted">new</span>}</td>
                <td>{connOf(r.vcs)}</td>
                <td>{repoToken(r)}</td>
                <td>{info?.run_on ?? data.run_on ?? "local"}</td>
                <td className="muted">{info?.overrides.length ? info.overrides.join(", ") : "—"}</td>
                <td className="right nowrap">
                  {r.vcs !== "local" && saved?.repos.some((s) => s.name === r.name && s.vcs === r.vcs) &&
                    <button aria-label={`Set token for ${r.name}`} onClick={() => setDialog({ kind: r.vcs, repo: r.name })}>{info?.token_secret ? "Token" : "Set token"}</button>}{" "}
                  {r.name && <button aria-expanded={open} onClick={() => setEditRepo(open ? null : i)}>{open ? "Close" : "Edit"}</button>}</td>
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
          <p className="small muted">A repo uses its connection’s token unless you give it its own (Set token), kept in your private .env, never in the team profile.
            The app manages each checkout and uses the repository’s default branch. For GitLab, paste the repository URL to fill in the project and API URL on save.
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
            const open = tracker && editConn === c.name;
            const own = data.repos.filter((r) => r.vcs === c.kind && data.repo_info?.[r.name]?.token_secret).map((r) => r.name);
            return [<tr key={c.name}>
              <td>{c.name}{c.identity && <div className="small muted">{c.identity}</div>}</td>
              <td>{tracker ? "tracker" : "VC"} · {PROVIDER[c.kind] ?? c.kind}</td>
              <td>{connLogin(c)}</td>
              <td>{tracker ? "—" : repos}{own.length > 0 && <div className="small muted">own token: {own.join(", ")}</div>}</td>
              <td><span className={`chip ${c.status === "ok" ? "ok" : "er"}`}>{c.status}</span>
                {c.status !== "ok" && c.detail && <div className="small er">{c.detail}</div>}
                {c.status === "ok" && c.scopes?.length ? <details className="small muted"><summary>{c.scopes.length} scope{c.scopes.length === 1 ? "" : "s"}</summary>{c.scopes.join(", ")}</details> : null}</td>
              <td className="right nowrap">
                {!fixable && <button disabled={testing || dirty} onClick={() => loadConns(true)}>{testing ? "Testing…" : "Test"}</button>}{" "}
                {tracker && <button aria-expanded={open} onClick={() => setEditConn(open ? null : c.name)}>{open ? "Close" : "Tracker"}</button>}{" "}
                {NEEDS[c.kind] && <button className={fixable ? "primary" : ""} aria-label={`${c.auth === "secret" ? "Edit token" : "Set token"} for ${c.name}`} onClick={() => setDialog({ kind: c.kind, conn: c.name })}>
                  {fixable ? (c.auth === "secret" ? "Re-enter token" : "Connect") : c.auth === "secret" ? "Edit" : "Set token"}</button>}
              </td>
            </tr>, open && <tr key={`${c.name}-edit`} className="edit-row"><td colSpan={6}>{trackerForm}</td></tr>];
          })}</tbody>
        </table>
        <div className="settings-row">
          <button className="primary" onClick={() => setDialog({ kind: "jira", adding: true })}>Add connection</button>
          {conns?.[0] && <span className="small muted">Tested {ago(conns[0].checked_at)}; Test checks every connection again{dirty && " (save first to test new values)"}.</span>}
        </div>
        <details className="card plain"><summary><b>Chat provider keys</b> <span className="small muted">OpenAI-compatible providers for Chat; Claude and Codex live in Subscriptions</span></summary>
          <table><tbody>{otherKeys.map((k) => <tr key={k}>
            <td><code>{k}</code></td><td>{masked(secret(k))}</td>
            <td className="right"><button aria-label={`Set ${k}`} onClick={() => setDialog({ kind: "", key: k })}>{secret(k)?.configured ? "Edit" : "Set"}</button></td>
          </tr>)}</tbody></table>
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
    {dialog && <TokenDialog target={dialog} secrets={data.secrets} repoInfo={data.repo_info} jiraUrl={data.tracker.kind === "jira" ? data.tracker.base_url : ""}
      onSaveJiraUrl={saveJiraUrl} onSaved={secretSaved} onClose={() => setDialog(null)} />}
  </div>;
}

const KIND_NAME: Record<string, string> = { jira: "Tracker · Jira", github: "VC · GitHub", gitlab: "VC · GitLab", bitbucket: "VC · Bitbucket" };

/// The only place a token is typed (ui.md › Settings): add or replace a connection's token, a
/// repo's own token, or one other key. Its edits live here, so closing without Save changes nothing.
function TokenDialog({ target, secrets, repoInfo, jiraUrl, onSaveJiraUrl, onSaved, onClose }: {
  target: TokenTarget; secrets: Secret[]; repoInfo: SettingsData["repo_info"]; jiraUrl: string;
  onSaveJiraUrl: (url: string) => Promise<void>; onSaved: (message: string) => void; onClose: () => void;
}) {
  const [kind, setKind] = useState(target.kind);
  const [url, setUrl] = useState(jiraUrl);
  const [user, setUser] = useState("");
  const [token, setToken] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<Connection | null>(null);
  const secret = (key?: string | null) => secrets.find((s) => s.key === key);
  const own = target.repo ? repoInfo?.[target.repo] : undefined;
  // The keys this dialog writes and what is saved under them now.
  const [userKey, tokenKey] = target.key ? [undefined, target.key]
    : target.repo ? [kind === "bitbucket" ? own?.user_secret ?? "a repo email" : undefined, own?.token_secret ?? undefined]
    : NEEDS[kind]?.length === 2 ? NEEDS[kind] : [undefined, NEEDS[kind]?.[0]];
  const savedToken = secret(tokenKey);
  const savedUser = secret(userKey);
  const title = target.key ? `Set ${target.key}` : target.repo ? `Token for ${target.repo}` : target.adding ? "Add connection" : `${PROVIDER[kind]} connection`;
  const urlChanged = kind === "jira" && !target.repo && url.trim().replace(/\/+$/, "") !== jiraUrl;
  const canSave = target.repo ? !!token && (kind !== "bitbucket" || !!user || !!savedUser?.configured) : !!token || !!user || urlChanged;
  const act = async (f: () => Promise<void>) => {
    setBusy(true); setError(null);
    try { await f(); } catch (e) { setError(String(e)); } finally { setBusy(false); }
  };
  const test = () => act(async () => {
    setResult(await invoke<Connection>("settings_action", { action: "connection-test",
      input: { kind, conn: target.conn, repo: target.repo, base_url: kind === "jira" ? url.trim() : "", user: user.trim(), token } }));
  });
  const secretAction = (key: string, value: string) => invoke("settings_action", { action: "secret", input: { key, value } });
  const save = () => act(async () => {
    if (target.repo) {
      await invoke("settings_action", { action: "repo-token", input: { repo: target.repo, token, user: user.trim() } });
      return onSaved(`${target.repo} uses its own token now.`);
    }
    if (urlChanged) await onSaveJiraUrl(url.trim().replace(/\/+$/, ""));
    if (user && userKey) await secretAction(userKey, user.trim());
    if (token && tokenKey) await secretAction(tokenKey, token);
    onSaved(target.key ? `${target.key} saved.` : `${PROVIDER[kind]} connection saved.`);
  });
  const remove = () => act(async () => {
    if (target.repo) {
      await invoke("settings_action", { action: "repo-token", input: { repo: target.repo, token: "" } });
      return onSaved(`${target.repo} uses its connection’s token again.`);
    }
    for (const k of [userKey, tokenKey]) if (k && secret(k)?.configured) await secretAction(k, "");
    onSaved(target.key ? `${target.key} removed.` : `${PROVIDER[kind]} token removed; the ${CLI[kind]} login is used if there is one.`);
  });
  const keep = (s?: Secret) => s?.configured ? `Saved (${masked(s)}); leave empty to keep it` : undefined;
  return <Modal title={title} onClose={onClose}>
    {target.adding && <label>Kind<select value={kind} onChange={(e) => { setKind(e.target.value); setResult(null); }}>
      {Object.entries(KIND_NAME).map(([k, name]) => <option key={k} value={k}>{name}</option>)}
    </select></label>}
    {target.repo && <p className="small muted">Used for {target.repo} only: its API calls, fetch and push. Without one it uses the {PROVIDER[kind]} connection.</p>}
    {kind === "jira" && !target.repo && <label>Jira URL<input type="url" placeholder="https://your-team.atlassian.net" value={url} onChange={(e) => setUrl(e.target.value)} /></label>}
    {target.adding && kind !== "jira" && <p className="small muted">A {PROVIDER[kind]} connection serves the repos that use it: add them in Workspace › Repos with PR provider {PROVIDER[kind]}.</p>}
    {userKey && <label>Account email<input type="email" autoComplete="off" placeholder={keep(savedUser) ?? "you@example.com"} value={user} onChange={(e) => setUser(e.target.value)} /></label>}
    <SecretInput label={target.key ? "Value" : "Token"} value={token} onChange={setToken} placeholder={keep(savedToken) ?? "Paste the token"} />
    {!target.key && <p className="small muted">
      {TOKEN_PAGE[kind] && <>Create one on <a href={TOKEN_PAGE[kind]} target="_blank" rel="noreferrer">{PROVIDER[kind]}’s token page</a>. </>}
      {!target.repo && <>Or leave it empty and use your <code>{CLI[kind]}</code> login (<code>{LOGIN[kind]}</code>). </>}
      Saved in the app’s private .env file and never shown again.</p>}
    {result && <p className="dialog-result" role="status"><span className={`chip ${result.status === "ok" ? "ok" : "er"}`}>{result.status}</span>
      {result.identity && <> as <b>{result.identity}</b></>}{result.detail && <span className="small er"> {result.detail}</span>}</p>}
    {error && <div role="alert" className="error">{error}</div>}
    <div className="dialog-actions">
      {(target.repo ? !!own?.token_secret : !!savedToken?.configured) &&
        <button disabled={busy} onClick={remove} style={{ marginRight: "auto" }}>{target.repo ? "Use the connection’s token" : "Remove"}</button>}
      <button onClick={onClose}>Cancel</button>
      {!target.key && <button disabled={busy || (kind === "jira" && !url.trim())} onClick={test}>{busy ? "Working…" : "Test"}</button>}
      <button className="primary" disabled={busy || !canSave} onClick={save}>Save</button>
    </div>
  </Modal>;
}
