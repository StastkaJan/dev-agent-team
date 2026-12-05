import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { Package } from "./Packages";
import Workers from "./Workers";
import { LoginUrl, ago, mcpLogin as startMcpLogin } from "./util";
import type { Connection } from "./types";
import RemoteSettings from "./RemoteSettings";

interface Repository {
  name: string; vcs: string; workspace: string; project: string;
  api_url: string; source: string | null; base: string;
}
interface SettingsData {
  profile: string; profiles: string[]; profile_from_env: boolean;
  app_packages: ("coding" | "reviews" | "chat")[];
  tracker: { kind: string; base_url: string; backlog_jql: string; jql: string; trigger_keyword: string };
  review_auto: boolean; repos: Repository[]; overrides: boolean;
  secrets: { key: string; configured: boolean }[];
  packages: (Package & { source?: { url: string; commit: string } })[];
  package_errors: { id: string; error: string }[];
}
const changed = () => window.dispatchEvent(new Event("settings-changed"));

const APP_PACKAGES = {
  coding: ["Coding", "Send tickets to the team and follow implementation workflows."],
  reviews: ["PR reviews", "Review GitHub, GitLab, and Bitbucket changes."],
  chat: ["Chat", "Chat on your Claude or Codex subscriptions (in the agent container) or OpenAI-compatible providers (keys in Secrets)."],
} as const;

/// `section` comes from the route (`#/settings/<section>`): workspace, secrets (Connections),
/// repositories, packages, workers (Machines), remote.
export default function Settings({ section = "workspace" }: { section?: string }) {
  const [data, setData] = useState<SettingsData | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState(false);
  const [dirty, setDirty] = useState(false);
  const [updating, setUpdating] = useState(false);
  const [profile, setProfile] = useState("");
  const [url, setUrl] = useState("");
  const [revision, setRevision] = useState("");
  const [subdir, setSubdir] = useState("");
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [added, setAdded] = useState<string[]>([]);
  const [doctor, setDoctor] = useState<{ name: string; ok: boolean; warn?: boolean; detail: string }[] | null>(null);
  const [mcp, setMcp] = useState<{ servers: Record<string, string>; restart_pending: boolean } | null>(null);
  const [loginUrl, setLoginUrl] = useState<string | null>(null);
  const [conns, setConns] = useState<Connection[] | null>(null);
  const [testing, setTesting] = useState(false);

  const load = useCallback(async () => {
    try {
      const d = await invoke<SettingsData>("settings");
      setData(d); setProfile(d.profile); setError(null); setDirty(false);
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
  useEffect(() => { if (section === "secrets") loadConns(false); }, [section, loadConns]);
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
      } else if (replace) { setData(result); setDirty(false); setProfile(result.profile); }
      else { setData((d) => d && ({ ...d, packages: result.packages, package_errors: result.package_errors })); }
      setNotice(message); changed();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };
  const patch = (fields: Partial<SettingsData>) => { setData((d) => d && ({ ...d, ...fields })); setDirty(true); };
  const repoPatch = (index: number, fields: Partial<Repository>) => {
    if (data) patch({ repos: data.repos.map((r, i) => i === index ? { ...r, ...fields } : r) });
  };
  const save = () => {
    if (!data) return;
    const { profile, app_packages, tracker, review_auto, repos } = data;
    return run("save", { profile, app_packages, tracker, review_auto, repos }, "Settings saved. The runner applies them after current steps finish.", true);
  };
  const removePackage = (id: string) => run("remove", { id }, `Removed ${id}.`);

  // Credentials each provider needs; Claude and Codex tokens are managed as subscriptions in the Subscriptions tab.
  const needs: Record<string, string[]> = { github: ["GITHUB_TOKEN"], gitlab: ["GITLAB_TOKEN"], bitbucket: ["BITBUCKET_EMAIL", "BITBUCKET_TOKEN"], jira: ["JIRA_EMAIL", "JIRA_TOKEN"] };
  const usedBy = (key: string) => [
    ...(data && needs[data.tracker.kind]?.includes(key) ? ["Jira"] : []),
    ...(data?.repos.filter((r) => needs[r.vcs]?.includes(key)).map((r) => r.name || r.project || "new repository") ?? []),
  ];
  const others = data?.secrets.filter((s) => !s.key.startsWith("CLAUDE_TOKEN_") && !s.key.startsWith("CODEX_TOKEN_")) ?? [];
  const secretRows = others.filter((s) => usedBy(s.key).length || s.configured || added.includes(s.key)).map((s) => ({ ...s, usedBy: usedBy(s.key) }));
  const addable = others.filter((s) => !secretRows.some((r) => r.key === s.key)).map((s) => s.key);

  // Every provider also works with its CLI's own login (connections::resolve).
  const CLI: Record<string, string> = { JIRA_EMAIL: "acli", JIRA_TOKEN: "acli", BITBUCKET_EMAIL: "bkt", BITBUCKET_TOKEN: "bkt", GITHUB_TOKEN: "gh", GITLAB_TOKEN: "glab" };
  if (!data) return <div>{error ? <div className="error">{error}<button onClick={load}>Retry</button></div> : "Loading settings…"}</div>;
  return <div className="settings">
    <div className="toolbar">
      <span className="muted">Workspace: {data.profile}</span>
      {!["workers", "remote"].includes(section) && <button className="primary" disabled={busy || !dirty} onClick={save}>{busy ? "Working…" : dirty ? "Save changes" : "Saved"}</button>}
    </div>
    {error && <div role="alert" className="error">{error}</div>}
    {notice && <p role="status" className="settings-notice">{notice}</p>}
    <fieldset disabled={busy}>
      {section === "workspace" && <>
        <section className="card"><h3>Profile</h3>
          <p>Choose the workspace configuration for your role.</p>
          <div className="settings-row">
            <label>Active profile<select value={profile} disabled={data.profile_from_env || dirty} onChange={(e) => setProfile(e.target.value)}>
              {data.profiles.map((p) => <option key={p}>{p}</option>)}
            </select></label>
            <button disabled={data.profile_from_env || dirty || profile === data.profile} onClick={() => run("profile", { profile }, "Profile selected.", true)}>Switch profile</button>
          </div>
          {data.profile_from_env && <p className="muted">This session’s profile is set by DAT_PROFILE. Remove that override and restart to switch here.</p>}
          {dirty && <p className="muted">Save your changes before switching profiles.</p>}
          <p className="muted">Profiles in <code>profiles/</code> are shared with your team through Git. Your changes here are saved for you only, in <code>config/local/{data.profile}/</code>, on top of the team profile.</p>
          {data.overrides && <button disabled={dirty} onClick={() => confirm("Drop your personal changes and use the team profile as it is?") && run("reset", {}, "Back to the team profile.", true)}>Reset to team profile</button>}
        </section>
        <section className="card"><div className="toolbar"><h3>Setup check</h3><button onClick={checkSetup}>Check again</button></div>
          {!doctor ? <p className="muted">Checking…</p> : <table><tbody>{doctor.map((c) => <tr key={c.name}>
            <td className="nowrap">{c.name}</td>
            <td><span className={!c.ok ? "error" : c.warn ? "settings-warning" : "settings-configured"}>{!c.ok ? "Needs setup" : c.warn ? "Warning" : "OK"}</span></td>
            <td className={c.ok && !c.warn ? "muted" : ""}>{c.detail}</td>
          </tr>)}</tbody></table>}
        </section>
        <section className="card"><div className="toolbar"><h3>Update dat</h3>
          <button disabled={updating} onClick={() => { setUpdating(true); invoke<string>("update_dat").then((log) => setNotice(`Updating; the app restarts when done. Log: ${log}`)).catch((e) => { setUpdating(false); setError(String(e)); }); }}>{updating ? "Updating…" : "Update now"}</button></div>
          <p className="muted">Pulls the checkout, rebuilds dat and the app, waits for running jobs, then restarts everything.</p>
        </section>
        <section className="card"><div className="toolbar"><h3>MCP servers</h3><button onClick={loadMcp}>Refresh</button></div>
          {!mcp ? <p className="muted">Checking…</p> : Object.keys(mcp.servers).length === 0 ? <p className="muted">No MCP servers configured.</p> : <table><tbody>{Object.entries(mcp.servers).map(([name, state]) => <tr key={name}>
            <td className="nowrap">{name}</td>
            <td><span className={state === "ok" ? "settings-configured" : "error"}>{state === "ok" ? "OK" : state === "needs_login" ? "Needs login" : "Down"}</span></td>
            <td className={state === "ok" ? "muted" : ""}>{state === "needs_login" ? <button disabled={busy} onClick={() => mcpLogin(name)}>Log in</button> : state === "ok" ? "" : state.replace(/^down:\s*/, "")}</td>
          </tr>)}</tbody></table>}
          <LoginUrl url={loginUrl} />
          {mcp?.restart_pending && <p className="muted">Restart pending (new image).</p>}
        </section>
        <section className="card"><h3>Ticket tracker</h3>
          <label>Tracker<select value={data.tracker.kind} onChange={(e) => patch({ tracker: { ...data.tracker, kind: e.target.value } })}><option value="jira">Jira</option><option value="local">Local sandbox</option></select></label>
          <label>Jira URL<input type="url" placeholder="https://your-team.atlassian.net" value={data.tracker.base_url} onChange={(e) => patch({ tracker: { ...data.tracker, base_url: e.target.value } })} /></label>
          <label>My tickets query<input value={data.tracker.backlog_jql} onChange={(e) => patch({ tracker: { ...data.tracker, backlog_jql: e.target.value } })} /></label>
          <label>Automation query<input value={data.tracker.jql} onChange={(e) => patch({ tracker: { ...data.tracker, jql: e.target.value } })} /></label>
          <label>Trigger keyword<input value={data.tracker.trigger_keyword} onChange={(e) => patch({ tracker: { ...data.tracker, trigger_keyword: e.target.value } })} /></label>
        </section>
      </>}
      {section === "packages" && <>
        <section className="card"><h3>App packages</h3>
          <p>Ticket tracking is always available. Enable the parts you use.</p>
          {(["coding", "reviews", "chat"] as const).map((id) => <label className="settings-check" key={id}>
            <input type="checkbox" checked={data.app_packages.includes(id)} onChange={(e) => patch({ app_packages: e.target.checked ? [...data.app_packages, id] : data.app_packages.filter((p) => p !== id) })} />
            <span><b>{APP_PACKAGES[id][0]}</b> — {APP_PACKAGES[id][1]}</span>
          </label>)}
          <label className="settings-check"><input type="checkbox" checked={data.review_auto} disabled={!data.app_packages.includes("reviews")} onChange={(e) => patch({ review_auto: e.target.checked })} /> Automatically start new review requests</label>
        </section>
        <section className="card"><h3>Workflow packages</h3>
          <p>Choose one of these when starting a ticket or review.</p>
          {data.packages.map((p) => <div className="settings-package" key={p.id}>
            <div><strong>{p.name}</strong> <span className="muted">{p.id} · v{p.version} · {p.capabilities.join(", ")}{p.model && ` · ${p.model}`}</span><p>{p.description}</p>{p.source && <p className="muted small">{p.source.url} · {p.source.commit.slice(0, 12)}</p>}</div>
            {!["team", "opus-light"].includes(p.id) && <button onClick={() => removePackage(p.id)}>Remove</button>}
          </div>)}
          {data.package_errors?.map((p) => <div className="settings-package" key={p.id}><span className="error">{p.id}: {p.error}</span><button onClick={() => removePackage(p.id)}>Remove invalid package</button></div>)}
        </section>
        <section className="card"><h3>Install from Git</h3>
          <p>Paste an HTTPS repository URL from GitHub, GitLab, or another Git host. The selected folder must contain a workflow package manifest and prompts.</p>
          <label>Git repository URL<input type="url" placeholder="https://github.com/your-team/workflows.git" value={url} onChange={(e) => setUrl(e.target.value)} /></label>
          <div className="settings-row">
            <label>Branch or tag (optional)<input placeholder="Default branch" value={revision} onChange={(e) => setRevision(e.target.value)} /></label>
            <label>Package folder (optional)<input placeholder="e.g. packages/my-workflow" value={subdir} onChange={(e) => setSubdir(e.target.value)} /></label>
          </div>
          <p className="muted">Install packages from authors you trust: their prompts guide agents that can edit your repository. Packages use the host’s existing permissions and workflows.</p>
          <button disabled={!url.trim()} onClick={() => run("install", { url: url.trim(), revision: revision.trim(), subdir: subdir.trim() }, "Package installed. It is now available when starting a run.")}>Install package</button>
        </section>
      </>}
      {section === "secrets" && <section className="card"><div className="toolbar"><h3>Connections</h3>
          <button disabled={testing || dirty} onClick={() => loadConns(true)}>{testing ? "Testing…" : "Test again"}</button>{dirty && <span className="muted">Save first.</span>}</div>
        {!conns ? <p className="muted">Checking…</p> : <table><tbody>{conns.map((c) => <tr key={c.name}>
          <td className="nowrap">{c.name}</td>
          <td><span className={c.status === "ok" ? "settings-configured" : "error"}>{c.status === "ok" ? "OK" : c.status}</span></td>
          <td className="muted nowrap">{c.auth === "secret" ? <><code>{c.via}</code> token</> : c.auth === "cli" ? <><code>{c.via}</code> login</> : c.auth === "local" ? "Local" : "Not connected"}</td>
          <td className={c.status === "ok" ? "muted" : ""}>{c.status === "ok" ? [c.identity, c.scopes?.length ? `scopes: ${c.scopes.join(", ")}` : null].filter(Boolean).join(" · ") : c.detail}</td>
        </tr>)}</tbody></table>}
        {conns?.[0] && <p className="muted small">Tested {ago(conns[0].checked_at)}</p>}
        <p>Only the credentials this workspace’s tracker and repositories use. Saved values stay on this computer and are never sent back to this screen. Claude and Codex subscriptions live in the Subscriptions tab.</p>
        <table>
          <thead><tr><th>Credential</th><th>Used by</th><th>Status</th><th>New value</th><th></th></tr></thead>
          <tbody>
            {secretRows.map(({ key, configured, usedBy }) => <tr key={key}>
              <td><code>{key}</code></td>
              <td className="muted">{usedBy.length ? <details className="settings-used-by">
                <summary title={usedBy.length === 1 ? usedBy[0] : undefined}>{usedBy.length === 1 ? usedBy[0] : `${usedBy.length} repositories`}</summary>
                <div>{usedBy.map((name, i) => <div key={i}>{name}</div>)}</div>
              </details> : "Not used"}</td>
              <td><span className={configured ? "settings-configured" : "muted"}>{configured ? "Configured" : CLI[key] ? <>Not set: uses <code>{CLI[key]}</code> login</> : "Not set"}</span></td>
              <td><input type="password" autoComplete="new-password" aria-label={`New value for ${key}`} placeholder={configured ? "Replace…" : key.endsWith("_EMAIL") ? "Email" : "Token"}
                value={drafts[key] ?? ""} onChange={(e) => setDrafts({ ...drafts, [key]: e.target.value })}
                onKeyDown={(e) => e.key === "Enter" && drafts[key] && run("secret", { key, value: drafts[key] }, `${key} saved.`)} /></td>
              <td className="nowrap">
                <button disabled={!drafts[key]} onClick={() => run("secret", { key, value: drafts[key] }, `${key} saved.`)}>Save</button>{" "}
                {configured && <button onClick={() => run("secret", { key, value: "" }, `${key} removed.`)}>Remove</button>}
              </td>
            </tr>)}
          </tbody>
        </table>
        {addable.length > 0 && <div className="settings-row"><label>Add credential<select value="" onChange={(e) => setAdded([...added, e.target.value])}>
          <option value="" disabled>Choose…</option>
          {addable.map((k) => <option key={k}>{k}</option>)}
        </select></label></div>}
        <p className="muted">GitHub: a token with repository, PR, and checks access, or <code>gh auth login</code>. GitLab: a personal token with API access, or <code>glab auth login</code>. Bitbucket and Jira: set both email and token, or leave both empty and log in with <code>bkt auth login</code> / <code>acli jira auth login --web</code>. Tokens are saved in the app’s private .env file (owner access only). Managed repositories use these credentials for Git as well. Existing checkouts keep their Git authentication.</p>
      </section>}
      {section === "repositories" && <section className="card"><h3>Repositories</h3>
        <p>Choose a PR provider and remote project. The app manages the checkout and uses the repository’s default branch. For GitLab, paste the repository URL to fill in the project and API URL when you save, or enter the project and API URL separately.</p>
        <table>
          <thead><tr><th>Name</th><th>PR provider</th><th>Remote project</th><th>API URL (optional)</th><th></th></tr></thead>
          <tbody>
            {data.repos.map((r, i) => <tr key={i}>
              <td>{r.name || <span className="muted">new</span>}</td>
              <td><select aria-label="PR provider" value={r.vcs} onChange={(e) => repoPatch(i, { vcs: e.target.value, api_url: "" })}>
                <option value="github">GitHub</option><option value="gitlab">GitLab</option><option value="bitbucket">Bitbucket Cloud</option>{r.vcs === "local" && <option value="local">Local sandbox</option>}
              </select></td>
              <td><input aria-label="Remote project" placeholder={r.vcs === "gitlab" ? "https://gitlab.example.com/group/project" : "owner/repository"} value={r.project || (r.workspace && r.name ? `${r.workspace}/${r.name}` : "")} onChange={(e) => repoPatch(i, { project: e.target.value, workspace: "" })} /></td>
              <td><input type="url" aria-label="Repository API URL" placeholder={r.vcs === "gitlab" ? "https://gitlab.example.com/api/v4" : r.vcs === "github" ? "https://api.github.com" : "Default provider API"} value={r.api_url} onChange={(e) => repoPatch(i, { api_url: e.target.value })} disabled={r.vcs === "local"} /></td>
              <td><button onClick={() => patch({ repos: data.repos.filter((_, n) => n !== i) })}>Remove</button></td>
            </tr>)}
          </tbody>
        </table>
        <div className="settings-row"><button onClick={() => patch({ repos: [...data.repos, { name: "", vcs: "github", workspace: "", project: "", api_url: "", source: null, base: "" }] })}>Add repository</button></div>
        {data.repos.some((r) => r.vcs === "gitlab") && <p className="muted">GitLab “Request changes” removes your approval and posts a note. It does not set a blocking review verdict.</p>}
      </section>}
      {section === "remote" && <RemoteSettings />}
      {/* Always mounted: unsaved worker edits and a running setup survive a tab switch. */}
      <div hidden={section !== "workers"}><Workers active={section === "workers"} /></div>
    </fieldset>
  </div>;
}
