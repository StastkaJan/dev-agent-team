//! Connections (ADR 0006, connectors.md › Connections): how the tracker and each VC provider
//! authenticate (a token in Settings → Connections first, else the vendor CLI's own login) and
//! the whoami test behind `dat connections`, the Runs status chips and Settings › Connections.
use crate::profile::{Profile, Repo};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;

/// How one connection authenticates. A token is never printed or stored by dat beyond `.env`.
#[derive(Debug, PartialEq)]
pub enum Auth {
    /// Settings → Connections or a repo's own token (`.env`). `key`: the token's key. `user`: the
    /// email for Basic-auth APIs (Jira, Bitbucket), else empty.
    Secret { key: String, user: String, token: String },
    /// The token the vendor CLI prints for its login (`gh`, `glab`); read each time, never stored.
    CliToken { tool: &'static str, token: String },
    /// Calls go through the vendor CLI itself (`acli`, `bkt`), which holds the login.
    Cli { tool: &'static str },
}

impl Auth {
    pub fn token(&self) -> Option<&str> {
        match self {
            Auth::Secret { token, .. } | Auth::CliToken { token, .. } => Some(token),
            Auth::Cli { .. } => None,
        }
    }
}

/// Per provider: (label, email key, token key, CLI, CLI args that print the token, login command).
type Provider = (&'static str, Option<&'static str>, &'static str, &'static str, &'static [&'static str], &'static str);

fn provider(kind: &str) -> Option<Provider> {
    Some(match kind {
        "github" => ("GitHub", None, "GITHUB_TOKEN", "gh", &["auth", "token", "--hostname"], "gh auth login"),
        "gitlab" => ("GitLab", None, "GITLAB_TOKEN", "glab", &["config", "get", "token", "--host"], "glab auth login"),
        "bitbucket" => ("Bitbucket", Some("BITBUCKET_EMAIL"), "BITBUCKET_TOKEN", "bkt", &[], "bkt auth login"),
        "jira" => ("Jira", Some("JIRA_EMAIL"), "JIRA_TOKEN", "acli", &[], "acli jira auth login --web"),
        _ => return None,
    })
}

/// A CLI's stdout when it exits 0 (stdin closed, stderr dropped); None when missing or failing.
pub fn run_cli(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(args[0]).args(&args[1..]).stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The one auth resolution (connectors.md): secret, else the CLI login, else an error naming both fixes.
/// `host` picks the `gh`/`glab` login (github.com, gitlab.example.com); others ignore it.
pub fn resolve_with(env: &HashMap<String, String>, kind: &str, host: &str, cli: &dyn Fn(&[&str]) -> Option<String>) -> Result<Auth> {
    let (label, user_key, key, tool, token_args, login) = provider(kind).with_context(|| format!("no connection kind {kind}"))?;
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
    match (user_key.map(get), get(key)) {
        (None, Some(token)) => return Ok(Auth::Secret { key: key.into(), user: String::new(), token }),
        (Some(Some(user)), Some(token)) => return Ok(Auth::Secret { key: key.into(), user, token }),
        // Half a secret pair falls back to the CLI login, as before connections existed (a member
        // with JIRA_EMAIL for the REST search and `acli` for the rest keeps working).
        (Some(Some(_)), None) | (Some(None), Some(_)) | (None | Some(None), None) => {}
    }
    let half = user_key.is_some_and(|u| get(u).is_some() != get(key).is_some());
    if token_args.is_empty() {
        if cli(&[tool, "--version"]).or_else(|| cli(&[tool, "version"])).is_some() { return Ok(Auth::Cli { tool }); }
    } else if let Some(token) = cli(&[&[tool], token_args, &[host]].concat()).filter(|t| !t.is_empty() && !t.contains(char::is_whitespace)) {
        return Ok(Auth::CliToken { tool, token });
    }
    let both = user_key.map(|u| format!("{u} and {key}")).unwrap_or_else(|| key.to_string());
    if half {
        bail!("{label}: set both {both} in Settings → Connections (only one is set), or install `{tool}` and run `{login}`");
    }
    bail!("{label} not connected: set {both} in Settings → Connections, or install `{tool}` and run `{login}`")
}

pub fn resolve(root: &Path, kind: &str, host: &str) -> Result<Auth> {
    resolve_with(&crate::config::secrets(root)?, kind, host, &run_cli)
}

/// `resolve_with` for one repo: its own token (Settings › Repos, `token_secret` and for
/// Bitbucket `user_secret`) when both halves are set, else its provider's connection.
pub fn resolve_repo_with(env: &HashMap<String, String>, repo: &Repo, host: &str, cli: &dyn Fn(&[&str]) -> Option<String>) -> Result<Auth> {
    let get = |k: &Option<String>| k.as_ref().and_then(|k| env.get(k)).filter(|v| !v.is_empty()).cloned();
    if let (Some(key), Some(token), Some((_, user_key, ..))) = (&repo.token_secret, get(&repo.token_secret), provider(&repo.vcs)) {
        let user = if user_key.is_some() { get(&repo.user_secret) } else { Some(String::new()) };
        if let Some(user) = user { return Ok(Auth::Secret { key: key.clone(), user, token }); }
    }
    resolve_with(env, &repo.vcs, host, cli)
}

/// Every call that authenticates to a repo's VC host for that repo goes through here.
pub fn resolve_for_repo(root: &Path, repo: &Repo, host: &str) -> Result<Auth> {
    resolve_repo_with(&crate::config::secrets(root)?, repo, host, &run_cli)
}

/// One row of `dat connections --json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Row {
    pub name: String,
    pub kind: String,
    /// `secret` · `cli` · `missing` · `local`.
    pub auth: String,
    /// The secret key or the CLI the auth comes from; empty when missing or local.
    pub via: String,
    /// `ok` · `expired` · `missing` · `missing scope <x>` · `error: …`.
    pub status: String,
    pub identity: Option<String>,
    pub scopes: Option<Vec<String>>,
    /// What to do when the status isn't ok.
    pub detail: Option<String>,
    pub checked_at: i64,
}

/// A connection the active profile uses: the tracker and each (VC provider, host) of its repos.
pub struct Conn {
    pub name: String,
    pub kind: String,
    /// The API base: Jira site, GitHub/GitLab API URL; empty for Bitbucket and local.
    pub api: String,
    host: String,
}

pub fn list(p: &Profile) -> Vec<Conn> {
    let mut out = Vec::new();
    match p.tracker.kind.as_str() {
        "jira" => out.push(Conn { name: "Jira".into(), kind: "jira".into(), api: p.tracker.base_url.trim_end_matches('/').into(), host: String::new() }),
        k => out.push(Conn { name: "Local tracker".into(), kind: k.into(), api: String::new(), host: String::new() }),
    }
    let vcs: BTreeMap<(String, String), String> = p.repos.values().filter_map(endpoint)
        .map(|c| ((c.kind, c.host), c.api)).rev().collect();
    out.extend(vcs.into_iter().map(|((kind, host), api)| conn(kind, host, api)));
    out
}

/// The connection a repo's calls go to (its provider and host); None for a bad API URL.
pub fn endpoint(r: &Repo) -> Option<Conn> {
    let (api, host) = match r.vcs.as_str() {
        "github" | "gitlab" => crate::hosted_vcs::api_host(r).ok().map(|(_, api, host)| (api.to_string(), host))?,
        "bitbucket" => (String::new(), "bitbucket.org".into()),
        _ => (String::new(), String::new()),
    };
    Some(conn(r.vcs.clone(), host, api))
}

fn conn(kind: String, host: String, api: String) -> Conn {
    let label = provider(&kind).map(|p| p.0.to_string()).unwrap_or_else(|| "Local repositories".into());
    let default = matches!(host.as_str(), "github.com" | "gitlab.com" | "bitbucket.org" | "");
    let name = if default { label } else { format!("{label} ({host})") };
    Conn { name, kind, api: api.trim_end_matches('/').into(), host }
}

/// The profile's connection of `kind`, else the vendor's public one: Settings' Add connection
/// tests a token before any repo uses the provider. Jira needs its site URL (`jira_url` or the tracker's).
pub fn for_kind(p: &Profile, kind: &str, jira_url: &str) -> Option<Conn> {
    if kind == "jira" && !jira_url.is_empty() { return Some(conn(kind.into(), String::new(), jira_url.into())); }
    if let Some(c) = list(p).into_iter().find(|c| c.kind == kind) { return Some(c); }
    let (host, api) = match kind {
        "github" => ("github.com", "https://api.github.com"),
        "gitlab" => ("gitlab.com", "https://gitlab.com/api/v4"),
        "bitbucket" => ("bitbucket.org", ""),
        _ => return None,
    };
    Some(conn(kind.into(), host.into(), api.into()))
}

impl Conn {
    pub fn host(&self) -> &str { &self.host }

    pub fn auth(&self, root: &Path) -> Option<Result<Auth>> {
        provider(&self.kind).map(|_| resolve(root, &self.kind, &self.host))
    }
}

/// A failed whoami as a status: refused login = `expired`, lost connection = `error: unreachable`.
pub fn status_of(e: &anyhow::Error) -> String {
    let refused = e.chain().any(|c| c.is::<crate::net::LoggedOut>()
        || c.downcast_ref::<reqwest::Error>().and_then(|r| r.status()).is_some_and(|s| s == 401 || s == 403));
    if refused { return "expired".into(); }
    if crate::net::is_offline(e) || e.chain().any(|c| c.is::<tokio::time::error::Elapsed>()) { return "error: unreachable".into(); }
    format!("error: {}", format!("{e:#}").chars().take(200).collect::<String>())
}

/// `x-oauth-scopes` (GitHub classic tokens, Bitbucket): the scopes, when the API sends them.
fn scopes(h: &reqwest::header::HeaderMap) -> Option<Vec<String>> {
    let v = h.get("x-oauth-scopes")?.to_str().ok()?;
    Some(v.split([',', ' ']).filter(|s| !s.is_empty()).map(String::from).collect())
}

/// GitHub: a classic token without `repo` can't push or open PRs. Fine-grained tokens send no scopes.
fn missing_scope(kind: &str, scopes: Option<&[String]>) -> Option<&'static str> {
    (kind == "github" && scopes.is_some_and(|s| !s.is_empty() && !s.iter().any(|x| x == "repo"))).then_some("repo")
}

/// whoami for one connection: (identity, scopes).
async fn whoami(http: &reqwest::Client, c: &Conn, auth: &Auth) -> Result<(String, Option<Vec<String>>)> {
    if let Auth::Cli { tool } = auth {
        return match *tool {
            "bkt" => {
                let v: Value = serde_json::from_str(&crate::vcs::bkt(reqwest::Method::GET, "https://api.bitbucket.org/2.0/user", None).await?)?;
                Ok((v["username"].as_str().or(v["display_name"].as_str()).unwrap_or_default().into(), None))
            }
            _ => {
                let out = tokio::process::Command::new(tool).args(["jira", "auth", "status"]).stdin(std::process::Stdio::null()).output().await?;
                let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
                if !out.status.success() { return Err(crate::net::cli_error(format!("acli jira auth status: {}", text.trim()), &text)); }
                // ponytail: acli's status text has no stable format; the line with an email is the account.
                let email = text.lines().find(|l| l.contains('@')).map(|l| l.rsplit(':').next().unwrap_or(l).trim().to_string());
                Ok((email.unwrap_or_default(), None))
            }
        };
    }
    let (url, user) = match c.kind.as_str() {
        "jira" => (format!("{}/rest/api/3/myself", c.api), true),
        "bitbucket" => ("https://api.bitbucket.org/2.0/user".into(), true),
        _ => (format!("{}/user", c.api), false),
    };
    let token = auth.token().unwrap_or_default();
    let req = match auth { Auth::Secret { user: u, .. } if user => http.get(url).basic_auth(u, Some(token)), _ => http.get(url).bearer_auth(token) };
    let res = req.header("Accept", "application/json").send().await.map_err(|e| anyhow::Error::new(e.without_url()))?;
    let status = res.status();
    if !status.is_success() { return Err(crate::net::status_error(status, format!("{} returned {status}", c.name))); }
    let scopes = scopes(res.headers());
    let v: Value = res.json().await?;
    let id = ["login", "username", "emailAddress", "displayName", "display_name"].iter().find_map(|k| v[k].as_str()).unwrap_or_default();
    Ok((id.into(), scopes))
}

/// Each connection's row; local ones without network, the others in parallel with a short timeout.
fn client() -> reqwest::Client {
    reqwest::Client::builder().user_agent("dev-agent-team").timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none()).build().unwrap_or_default()
}

pub async fn check(root: &Path, p: &Profile) -> Vec<Row> {
    let http = client();
    let tasks: Vec<_> = list(p).into_iter().map(|c| {
        let (root, http) = (root.to_path_buf(), http.clone());
        tokio::spawn(async move { probe(&root, &http, c).await })
    }).collect();
    let mut rows = Vec::new();
    for t in tasks { if let Ok(r) = t.await { rows.push(r); } }
    rows
}

fn blank(c: &Conn) -> Row {
    Row { name: c.name.clone(), kind: c.kind.clone(), auth: "local".into(), via: String::new(), status: "ok".into(),
        identity: None, scopes: None, detail: None, checked_at: crate::db::now() }
}

async fn probe(root: &Path, http: &reqwest::Client, c: Conn) -> Row {
    match c.auth(root) { None => blank(&c), Some(auth) => verify(http, &c, auth).await }
}

/// Settings' connection dialog: one connection tested now, uncached, with the token typed in the
/// dialog (not saved yet) or the login a save would use.
pub async fn test_one(c: &Conn, auth: Result<Auth>) -> Row {
    verify(&client(), c, auth).await
}

async fn verify(http: &reqwest::Client, c: &Conn, auth: Result<Auth>) -> Row {
    let mut row = blank(c);
    let auth = match auth {
        Err(e) => { (row.auth, row.status, row.detail) = ("missing".into(), "missing".into(), Some(format!("{e:#}"))); return row }
        Ok(a) => a,
    };
    (row.auth, row.via) = match &auth {
        Auth::Secret { key, .. } => ("secret".into(), key.clone()),
        Auth::CliToken { tool, .. } | Auth::Cli { tool } => ("cli".into(), tool.to_string()),
    };
    match tokio::time::timeout(Duration::from_secs(12), whoami(http, c, &auth)).await.map_err(anyhow::Error::from).and_then(|r| r) {
        Ok((id, scopes)) => {
            if let Some(s) = missing_scope(&c.kind, scopes.as_deref()) {
                row.status = format!("missing scope {s}");
                row.detail = Some(format!("give the token the `{s}` scope, or use a fine-grained token"));
            }
            (row.identity, row.scopes) = ((!id.is_empty()).then_some(id), scopes);
        }
        Err(e) => {
            row.status = status_of(&e);
            row.detail = Some(if row.status == "expired" { relogin(&c.kind, &auth) } else { format!("{e:#}") });
        }
    }
    row
}

/// The fix for a refused login, by where the login came from.
fn relogin(kind: &str, auth: &Auth) -> String {
    let Some((_, _, key, _, _, login)) = provider(kind) else { return String::new() };
    match auth {
        Auth::Secret { .. } => format!("{key} was refused: replace it in Settings → Connections"),
        Auth::CliToken { .. } | Auth::Cli { .. } => format!("log in again: `{login}`"),
    }
}

const CACHE: &str = "data/cache/connections.json";
/// connectors.md: a connection test is cached for 10 minutes; "Test again" passes `fresh`.
const CACHE_SECS: i64 = 600;

#[derive(Serialize, Deserialize)]
struct Cached { profile: String, rows: Vec<Row> }

/// Rows for the active profile: the cached test when recent, else a new one (then cached).
pub async fn rows(root: &Path, p: &Profile, fresh: bool) -> Result<Vec<Row>> {
    let path = root.join(CACHE);
    if !fresh {
        let cached: Option<Cached> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok());
        if let Some(c) = cached.filter(|c| c.profile == p.name && c.rows.iter().all(|r| crate::db::now() - r.checked_at < CACHE_SECS)) {
            return Ok(c.rows);
        }
    }
    let rows = check(root, p).await;
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, serde_json::to_vec(&Cached { profile: p.name.clone(), rows: rows.clone() })?)?;
    Ok(rows)
}

/// A saved or removed secret makes the cached test stale.
pub fn forget(root: &Path) {
    let _ = std::fs::remove_file(root.join(CACHE));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn secret_wins_then_cli_login_then_an_error_naming_both_fixes() {
        let gh = |args: &[&str]| (args == ["gh", "auth", "token", "--hostname", "github.com"]).then(|| "gho_cli".to_string());
        let none = |_: &[&str]| None;
        let e = env(&[("GITHUB_TOKEN", "ghp_secret")]);
        assert_eq!(resolve_with(&e, "github", "github.com", &gh).unwrap(), Auth::Secret { key: "GITHUB_TOKEN".into(), user: "".into(), token: "ghp_secret".into() });
        assert_eq!(resolve_with(&env(&[("GITHUB_TOKEN", "")]), "github", "github.com", &gh).unwrap(), Auth::CliToken { tool: "gh", token: "gho_cli".into() });
        assert!(resolve_with(&HashMap::new(), "github", "ghe.example.com", &gh).is_err(), "the login is per host");
        let err = format!("{:#}", resolve_with(&HashMap::new(), "gitlab", "gitlab.com", &none).unwrap_err());
        assert!(err.contains("GITLAB_TOKEN") && err.contains("glab auth login"), "{err}");
        // Jira / Bitbucket: email + token, or the CLI when it is installed.
        let acli = |args: &[&str]| (args == ["acli", "--version"]).then(String::new);
        let e = env(&[("JIRA_EMAIL", "me@x"), ("JIRA_TOKEN", "t")]);
        assert_eq!(resolve_with(&e, "jira", "", &none).unwrap(), Auth::Secret { key: "JIRA_TOKEN".into(), user: "me@x".into(), token: "t".into() });
        assert_eq!(resolve_with(&HashMap::new(), "jira", "", &acli).unwrap(), Auth::Cli { tool: "acli" });
        assert_eq!(resolve_with(&env(&[("JIRA_EMAIL", "me@x")]), "jira", "", &acli).unwrap(), Auth::Cli { tool: "acli" },
            "half a pair falls back to the CLI login");
        let half = format!("{:#}", resolve_with(&env(&[("JIRA_EMAIL", "me@x")]), "jira", "", &none).unwrap_err());
        assert!(half.contains("set both JIRA_EMAIL and JIRA_TOKEN") && half.contains("only one is set"), "{half}");
        let err = format!("{:#}", resolve_with(&HashMap::new(), "bitbucket", "", &none).unwrap_err());
        assert!(err.contains("BITBUCKET_EMAIL and BITBUCKET_TOKEN") && err.contains("bkt auth login"), "{err}");
        // A CLI that prints something odd is not a token.
        let odd = |_: &[&str]| Some("not logged in".to_string());
        assert!(resolve_with(&HashMap::new(), "github", "github.com", &odd).is_err());
    }

    #[test]
    fn a_repos_own_token_goes_before_its_connection_and_the_cli_login() {
        let gh = |args: &[&str]| (args.first() == Some(&"gh")).then(|| "gho_cli".to_string());
        let repo = |yaml: &str| serde_yaml::from_str::<Repo>(yaml).unwrap();
        let own = repo("{vcs: github, token_secret: REPO_WEB_TOKEN}");
        let all = env(&[("REPO_WEB_TOKEN", "own"), ("GITHUB_TOKEN", "conn")]);
        assert_eq!(resolve_repo_with(&all, &own, "github.com", &gh).unwrap(), Auth::Secret { key: "REPO_WEB_TOKEN".into(), user: "".into(), token: "own".into() });
        assert_eq!(resolve_repo_with(&env(&[("GITHUB_TOKEN", "conn")]), &own, "github.com", &gh).unwrap().token(), Some("conn"), "unset value: the connection");
        assert_eq!(resolve_repo_with(&HashMap::new(), &own, "github.com", &gh).unwrap(), Auth::CliToken { tool: "gh", token: "gho_cli".into() });
        assert_eq!(resolve_repo_with(&all, &repo("{vcs: github}"), "github.com", &gh).unwrap().token(), Some("conn"), "no own token");
        // Bitbucket: the repo's token needs its email too, else the connection's pair.
        let bb = repo("{vcs: bitbucket, token_secret: REPO_BB_TOKEN, user_secret: REPO_BB_EMAIL}");
        let e = env(&[("REPO_BB_TOKEN", "t"), ("REPO_BB_EMAIL", "me@x"), ("BITBUCKET_EMAIL", "team@x"), ("BITBUCKET_TOKEN", "c")]);
        assert_eq!(resolve_repo_with(&e, &bb, "bitbucket.org", &gh).unwrap(), Auth::Secret { key: "REPO_BB_TOKEN".into(), user: "me@x".into(), token: "t".into() });
        let half = env(&[("REPO_BB_TOKEN", "t"), ("BITBUCKET_EMAIL", "team@x"), ("BITBUCKET_TOKEN", "c")]);
        assert_eq!(resolve_repo_with(&half, &bb, "bitbucket.org", &gh).unwrap().token(), Some("c"));
    }

    #[test]
    fn failures_map_to_statuses() {
        assert_eq!(status_of(&crate::net::status_error(reqwest::StatusCode::UNAUTHORIZED, "x".into())), "expired");
        assert_eq!(status_of(&crate::net::cli_error("bkt".into(), "401 Unauthorized")), "expired");
        assert_eq!(status_of(&crate::net::status_error(reqwest::StatusCode::BAD_GATEWAY, "x".into())), "error: unreachable");
        assert_eq!(status_of(&anyhow::anyhow!("odd")), "error: odd");
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(missing_scope("github", Some(&s(&["read:org", "gist"]))), Some("repo"));
        assert_eq!(missing_scope("github", Some(&s(&["repo", "read:org"]))), None);
        assert_eq!(missing_scope("github", None), None, "fine-grained tokens send no scopes");
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("x-oauth-scopes", "repo, read:org".parse().unwrap());
        assert_eq!(scopes(&h), Some(s(&["repo", "read:org"])));
    }

    #[tokio::test]
    async fn the_local_profile_is_ok_without_network_and_its_test_is_cached() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "{}\n", "calc: {vcs: local}\nweb: {vcs: local}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let v = serde_json::to_value(rows(tmp.path(), &p, false).await.unwrap()).unwrap();
        let shape = |r: &Value| (r["name"].as_str().unwrap().to_string(), r["kind"].as_str().unwrap().to_string(),
            r["auth"].as_str().unwrap().to_string(), r["status"].as_str().unwrap().to_string());
        let got: Vec<_> = v.as_array().unwrap().iter().map(shape).collect();
        let want = |n: &str, k: &str| (n.to_string(), k.to_string(), "local".to_string(), "ok".to_string());
        assert_eq!(got, vec![want("Local tracker", "local"), want("Local repositories", "local")], "one row for both local repos");
        assert!(v[0]["checked_at"].as_i64().unwrap() > 0 && v[0]["identity"].is_null());
        // Within 10 minutes the cached test answers; `fresh` or a saved secret tests again.
        let path = tmp.path().join(CACHE);
        std::fs::write(&path, std::fs::read_to_string(&path).unwrap().replace("\"ok\"", "\"cached\"")).unwrap();
        assert_eq!(rows(tmp.path(), &p, false).await.unwrap()[0].status, "cached");
        assert_eq!(rows(tmp.path(), &p, true).await.unwrap()[0].status, "ok");
        std::fs::write(&path, std::fs::read_to_string(&path).unwrap().replace("\"ok\"", "\"cached\"")).unwrap();
        crate::settings::save_secret(tmp.path(), "GITHUB_TOKEN", "x").unwrap();
        assert_eq!(rows(tmp.path(), &p, false).await.unwrap()[0].status, "ok");
    }
}
