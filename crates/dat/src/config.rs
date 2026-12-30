//! `config/agents.yaml` and the credential list.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Workspace {
    /// `ro`, `rw` or `none`.
    #[serde(default = "ro")]
    pub mode: String,
    /// Read-only sub-paths overlaid on an `rw` workspace.
    #[serde(default)]
    pub readonly: Vec<WsPath>,
    /// For `ro` workspaces: the only writable sub-paths.
    #[serde(default)]
    pub writable: Vec<WsPath>,
}

impl Workspace {
    /// Whether a path is a glob (`Glob`/`AllBut`): no mount can enforce it, so the job's
    /// worktree is mounted read-write and its read-only files are put back after the job.
    pub fn has_glob(&self) -> bool {
        self.readonly.iter().chain(&self.writable).any(|p| !matches!(p, WsPath::Dir(_)))
    }

    /// The only places an expanded glob may be: read-only in an `rw` workspace (the
    /// implementer's `{tests}`) or writable in an `ro` one (the test author's, normalised).
    /// `AllBut` never leaves `Repo::workspace`.
    pub fn check_globs(&self) -> Result<()> {
        let dir = |p: &WsPath| matches!(p, WsPath::Dir(_));
        let glob = |p: &WsPath| matches!(p, WsPath::Dir(_) | WsPath::Glob(_));
        let ok = match self.mode.as_str() {
            "rw" => self.readonly.iter().all(glob) && self.writable.iter().all(dir),
            "ro" => self.readonly.iter().all(dir) && self.writable.iter().all(glob),
            _ => !self.has_glob(),
        };
        anyhow::ensure!(ok, "workspace {}: a glob may only be read-only in an `rw` workspace or writable in an `ro` one", self.mode);
        Ok(())
    }
}

/// A workspace sub-path after `{src}`/`{tests}` expansion (glob layouts spec §4): a directory,
/// the files matching a glob (`layout.tests`), or every file but those (`{src}` of `src: '.'`).
/// A directory is a plain string in YAML and JSON; a glob is `{"glob": g}` / `{"all_but": g}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "WsPathRepr", into = "WsPathRepr")]
pub enum WsPath {
    Dir(String),
    Glob(String),
    AllBut(String),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum WsPathRepr {
    Dir(String),
    Tagged(GlobRepr),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum GlobRepr {
    Glob(String),
    AllBut(String),
}

impl From<WsPathRepr> for WsPath {
    fn from(r: WsPathRepr) -> Self {
        match r {
            WsPathRepr::Dir(p) => WsPath::Dir(p),
            WsPathRepr::Tagged(GlobRepr::Glob(g)) => WsPath::Glob(g),
            WsPathRepr::Tagged(GlobRepr::AllBut(g)) => WsPath::AllBut(g),
        }
    }
}

impl From<WsPath> for WsPathRepr {
    fn from(p: WsPath) -> Self {
        match p {
            WsPath::Dir(p) => WsPathRepr::Dir(p),
            WsPath::Glob(g) => WsPathRepr::Tagged(GlobRepr::Glob(g)),
            WsPath::AllBut(g) => WsPathRepr::Tagged(GlobRepr::AllBut(g)),
        }
    }
}

impl From<&str> for WsPath {
    fn from(p: &str) -> Self {
        WsPath::Dir(p.into())
    }
}

impl From<String> for WsPath {
    fn from(p: String) -> Self {
        WsPath::Dir(p)
    }
}

impl WsPath {
    /// The path or glob as written, whichever kind it is.
    pub fn text(&self) -> &str {
        match self {
            WsPath::Dir(p) | WsPath::Glob(p) | WsPath::AllBut(p) => p,
        }
    }

    /// The git pathspecs of the files this path covers (spec §4).
    pub fn pathspecs(&self) -> Vec<String> {
        match self {
            WsPath::Dir(p) => vec![p.trim_end_matches('/').to_string()],
            WsPath::Glob(g) => vec![format!(":(glob){g}")],
            WsPath::AllBut(g) => vec![":/".into(), format!(":(exclude,glob){g}")],
        }
    }

    /// The pathspec that leaves this path out of a listing; `None` for `AllBut`, which one
    /// pathspec can't exclude.
    pub fn exclude_spec(&self) -> Option<String> {
        match self {
            WsPath::Dir(p) => Some(format!(":(exclude){}", p.trim_end_matches('/'))),
            WsPath::Glob(g) => Some(format!(":(exclude,glob){g}")),
            WsPath::AllBut(_) => None,
        }
    }
}

fn ro() -> String {
    "ro".into()
}

/// Every field optional so `defaults` and per-agent entries merge field by field.
#[derive(Debug, Clone, Default, Deserialize)]
struct RawAgent {
    image: Option<String>,
    model: Option<String>,
    prompt: Option<String>,
    tools: Option<Vec<String>>,
    workspace: Option<Workspace>,
    egress: Option<Vec<String>>,
    timeout_secs: Option<u64>,
    max_turns: Option<u32>,
    output_schema: Option<String>,
    mcp: Option<Vec<String>>,
    prefetch: Option<String>,
    mcp_max_calls: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub subagents: bool,
    pub role: String,
    pub image: String,
    pub model: String,
    pub prompt: PathBuf,
    pub tools: Vec<String>,
    pub workspace: Workspace,
    pub egress: Vec<String>,
    pub timeout_secs: u64,
    pub max_turns: u32,
    pub output_schema: PathBuf,
    // Defaulted: a worker deserializes `Agent` from laptops that may predate MCP.
    #[serde(default)]
    pub mcp: Vec<(String, String)>,
    #[serde(default)]
    pub prefetch: Option<String>,
    #[serde(default)]
    pub mcp_max_calls: u32,
}

#[cfg(test)]
pub fn test_agent(role: &str) -> Agent {
    Agent {
        subagents: false, role: role.into(), image: "dat/agent-base".into(), model: "haiku".into(),
        prompt: PathBuf::new(), tools: vec![], workspace: Workspace { mode: "none".into(), ..Default::default() },
        egress: vec![], timeout_secs: 1200, max_turns: 60, output_schema: PathBuf::new(),
        mcp: vec![], prefetch: None, mcp_max_calls: 30,
    }
}

#[derive(Deserialize)]
struct AgentsFile {
    #[serde(default)]
    defaults: RawAgent,
    agents: BTreeMap<String, RawAgent>,
}

/// Roles of the PR review track: they read someone else's code and must never write to it
/// (the job path would commit for a writable role, spec §5.2).
pub const REVIEW_ROLES: [&str; 4] = ["code_reviewer", "gap_hunter", "verifier", "codex_reviewer"];

pub fn load_agents(root: &Path) -> Result<BTreeMap<String, Agent>> {
    let path = root.join("config/agents.yaml");
    let file: AgentsFile = serde_yaml::from_str(&std::fs::read_to_string(&path)?)
        .with_context(|| format!("parsing {}", path.display()))?;
    let d = file.defaults;
    file.agents
        .into_iter()
        .map(|(role, a)| {
            let model = a.model.or(d.model.clone()).with_context(|| format!("{role}: model"))?;
            // `+host` entries extend the default allowlist, plain entries replace it.
            let egress = match a.egress {
                Some(e) if e.iter().all(|h| h.starts_with('+')) => d
                    .egress
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .chain(e.into_iter().map(|h| h[1..].to_string()))
                    .collect(),
                Some(e) => e,
                None => d.egress.clone().unwrap_or_default(),
            };
            let agent = Agent {
                image: a.image.or(d.image.clone()).unwrap_or_else(|| "dat/agent-base".into()),
                model,
                prompt: root.join(a.prompt.unwrap_or_else(|| format!("prompts/{role}.md"))),
                tools: a.tools.or(d.tools.clone()).unwrap_or_default(),
                workspace: a.workspace.or(d.workspace.clone()).unwrap_or_default(),
                egress,
                timeout_secs: a.timeout_secs.or(d.timeout_secs).unwrap_or(1200),
                max_turns: a.max_turns.or(d.max_turns).unwrap_or(60),
                output_schema: root
                    .join(a.output_schema.unwrap_or_else(|| format!("schemas/{role}.json"))),
                mcp: a.mcp.or(d.mcp.clone()).unwrap_or_default().into_iter()
                    .map(|e| e.split_once(':').map(|(s, t)| (s.to_string(), t.to_string()))
                        .with_context(|| format!("{role}: mcp entry {e:?} must be server:tool")))
                    .collect::<Result<_>>()?,
                prefetch: a.prefetch.or(d.prefetch.clone()),
                mcp_max_calls: a.mcp_max_calls.or(d.mcp_max_calls).unwrap_or(30),
                subagents: false,
                role: role.clone(),
            };
            anyhow::ensure!(!REVIEW_ROLES.contains(&role.as_str()) || (agent.workspace.mode != "rw" && agent.workspace.writable.is_empty()),
                "{role}: PR review roles are read-only (workspace mode ro or none, no writable paths)");
            anyhow::ensure!(!agent.workspace.has_glob(), "{role}: workspace globs come only from a repository's `layout` (`{{tests}}`)");
            Ok((role, agent))
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct Credential {
    pub id: String,
    /// `subscription` or `api_key`, read off the token on load.
    #[serde(default = "subscription")]
    pub kind: String,
    #[serde(default = "two")]
    pub max_concurrent: u32,
    #[serde(default)]
    pub reserve_for_human: bool,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// A Codex login (`CODEX_TOKEN_<ID>`), for Codex models (`is_codex`); set on load.
    #[serde(skip)]
    pub codex: bool,
}

fn subscription() -> String {
    "subscription".into()
}
fn two() -> u32 {
    2
}
fn yes() -> bool {
    true
}

impl Credential {
    /// The only secret an agent container gets: (variable, value).
    pub fn token(&self, root: &Path) -> Result<(String, String)> {
        let (var, v) = self.stored(root)?;
        if var == "CODEX_AUTH_JSON" {
            return Ok((var.into(), chatgpt_auth(root, &token_key(&self.id, self.codex))?));
        }
        Ok((var.into(), v))
    }

    /// The variable `token` passes the credential in, once it is in .env (a ChatGPT login
    /// readable). Never refreshes: a check that may be killed must not interrupt a refresh, which
    /// would lose a rotated refresh token and with it the login.
    pub fn token_var(&self, root: &Path) -> Result<&'static str> {
        let (var, v) = self.stored(root)?;
        if var == "CODEX_AUTH_JSON" {
            use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
            let key = token_key(&self.id, self.codex);
            serde_json::from_slice::<serde_json::Value>(&B64.decode(v.trim_start_matches(CHATGPT))?)
                .with_context(|| format!("{key}: not a Codex ChatGPT login"))?;
        }
        Ok(var)
    }

    /// The credential's variable and its .env value, as stored.
    fn stored(&self, root: &Path) -> Result<(&'static str, String)> {
        let key = token_key(&self.id, self.codex);
        let flag = if self.codex { "--codex " } else { "" };
        let v = secrets(root)?.remove(&key).filter(|v| !v.is_empty())
            .with_context(|| format!("{key} missing in .env (scripts/credentials-add.sh {flag}{})", self.id))?;
        let var = match (self.codex, is_api_key(self.codex, &v)) {
            (true, false) => "CODEX_AUTH_JSON",
            (true, true) => "CODEX_API_KEY",
            (false, true) => "ANTHROPIC_API_KEY",
            (false, false) => "CLAUDE_CODE_OAUTH_TOKEN",
        };
        Ok((var, v))
    }
}

/// .env key prefixes of credentials: a Claude login or API key, a Codex ChatGPT login or
/// OpenAI API key.
pub const CLAUDE_PREFIX: &str = "CLAUDE_TOKEN_";
pub const CODEX_PREFIX: &str = "CODEX_TOKEN_";

/// An API key, paid per use, and not the login of a plan.
fn is_api_key(codex: bool, value: &str) -> bool {
    if codex { !value.starts_with(CHATGPT) } else { value.starts_with("sk-ant-api") }
}

/// (credential id, codex) of a credential's .env key.
pub fn token_id(key: &str) -> Option<(String, bool)> {
    let (rest, codex) = match key.strip_prefix(CODEX_PREFIX) {
        Some(rest) => (rest, true),
        None => (key.strip_prefix(CLAUDE_PREFIX)?, false),
    };
    Some((rest.to_lowercase().replace('_', "-"), codex))
}

/// Prefix of a ChatGPT-plan Codex login in .env: the base64url (no padding) of the auth.json
/// `codex login` wrote.
pub const CHATGPT: &str = "codex-chatgpt:";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// An access token that expires sooner than this is refreshed before a job gets it.
const MIN_TOKEN_SECS: i64 = 6 * 3600;

static CHATGPT_REFRESH: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// auth.json for an agent container. The host keeps the login's refresh token and refreshes
/// it; a container gets the access token only, so parallel jobs (or workers) never spend one
/// refresh token twice, which makes OpenAI revoke the login.
// ponytail: in-process lock; two dat processes refreshing at once still collide (re-add the login), file lock if that bites.
/// Whether `id` is a Codex credential: its key is `CODEX_TOKEN_<ID>`.
fn codex_id(env: &HashMap<String, String>, id: &str) -> Result<bool> {
    let has = |codex| env.get(&token_key(id, codex)).is_some_and(|v| !v.is_empty());
    anyhow::ensure!(!(has(true) && has(false)), "credential {id} is in .env twice, as {} and {}", token_key(id, false), token_key(id, true));
    Ok(has(true))
}

fn chatgpt_auth(root: &Path, key: &str) -> Result<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    let _lock = CHATGPT_REFRESH.lock().unwrap_or_else(|e| e.into_inner());
    let raw = secrets(root)?.remove(key).unwrap_or_default();
    let mut auth: serde_json::Value = serde_json::from_slice(&B64.decode(raw.trim_start_matches(CHATGPT))?)
        .with_context(|| format!("{key}: not a Codex ChatGPT login"))?;
    let exp = jwt_exp(auth["tokens"]["access_token"].as_str().unwrap_or_default());
    if exp.unwrap_or(0) < crate::db::now() + MIN_TOKEN_SECS {
        for (k, v) in refresh_chatgpt(auth["tokens"]["refresh_token"].as_str().unwrap_or_default())
            .with_context(|| format!("{key}: ChatGPT login refresh failed; add it again (scripts/credentials-add.sh --codex)"))?
        {
            auth["tokens"][k] = v.into();
        }
        crate::settings::save_secret(root, key, &format!("{CHATGPT}{}", B64.encode(auth.to_string())))?;
    }
    auth["tokens"]["refresh_token"] = "".into();
    Ok(auth.to_string())
}

/// `exp` claim of a JWT, unverified.
fn jwt_exp(jwt: &str) -> Option<i64> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    let claims: serde_json::Value = serde_json::from_slice(&B64.decode(jwt.split('.').nth(1)?).ok()?).ok()?;
    claims["exp"].as_i64()
}

/// Codex's own refresh call; curl reads the body from stdin, so no token is in argv.
fn refresh_chatgpt(refresh_token: &str) -> Result<Vec<(&'static str, String)>> {
    use std::io::Write;
    anyhow::ensure!(!refresh_token.is_empty(), "no refresh token");
    let body = serde_json::json!({"client_id": CODEX_CLIENT_ID, "grant_type": "refresh_token",
        "refresh_token": refresh_token, "scope": "openid profile email"});
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new("curl")
        .args(["-sS", "--fail-with-body", "--max-time", "30", "-H", "Content-Type: application/json",
            "--data-binary", "@-", "https://auth.openai.com/oauth/token"])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        // Out of the terminal's process group: closing an agent terminal mid-refresh hangs up the
        // group, and a killed curl may have had the refresh token rotated with the reply unread.
        .process_group(0)
        .spawn().context("curl")?;
    child.stdin.take().context("stdin")?.write_all(body.to_string().as_bytes())?;
    let out = child.wait_with_output()?;
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    anyhow::ensure!(out.status.success(), "{} {}", reply["error"], String::from_utf8_lossy(&out.stderr).trim());
    let tokens: Vec<_> = ["id_token", "access_token", "refresh_token"].into_iter()
        .filter_map(|k| Some((k, reply[k].as_str()?.to_string()))).collect();
    anyhow::ensure!(tokens.iter().any(|(k, _)| *k == "access_token"), "no access token in the reply");
    Ok(tokens)
}

/// 5 h / weekly usage of a ChatGPT login (`auth_json` from `Credential::token`), read where
/// Codex's `/status` reads it; curl gets the headers on stdin, so no token is in argv.
pub fn chatgpt_usage(auth_json: &str) -> Result<dat_core::stream::RateLimitInfo> {
    use std::io::Write;
    let auth: serde_json::Value = serde_json::from_str(auth_json)?;
    let t = &auth["tokens"];
    let headers = format!("header = \"Authorization: Bearer {}\"\nheader = \"ChatGPT-Account-Id: {}\"\n",
        t["access_token"].as_str().unwrap_or_default(), t["account_id"].as_str().unwrap_or_default());
    let mut child = std::process::Command::new("curl")
        .args(["-sS", "--fail-with-body", "--max-time", "30", "-K", "-", "https://chatgpt.com/backend-api/wham/usage"])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .spawn().context("curl")?;
    child.stdin.take().context("stdin")?.write_all(headers.as_bytes())?;
    let out = child.wait_with_output()?;
    anyhow::ensure!(out.status.success(), "ChatGPT usage: {} {}",
        String::from_utf8_lossy(&out.stdout).chars().take(300).collect::<String>(), String::from_utf8_lossy(&out.stderr).trim());
    Ok(rate_limit_info(&serde_json::from_slice::<serde_json::Value>(&out.stdout)?["rate_limit"]))
}

/// The usage reply's `rate_limit` as Claude's `rate_limit_info`: primary = 5 h, secondary = weekly.
fn rate_limit_info(r: &serde_json::Value) -> dat_core::stream::RateLimitInfo {
    use dat_core::stream::{LimitStatus, RateLimitInfo, Window, Windows};
    let window = |k: &str| Some(Window { utilization: r[k]["used_percent"].as_f64()? / 100.0, resets_at: r[k]["reset_at"].as_i64()? });
    let windows = Windows { five_hour: window("primary_window"), seven_day: window("secondary_window") };
    let (resets_at, rate_limit_type) = [("five_hour", &windows.five_hour), ("seven_day", &windows.seven_day)].into_iter()
        .filter_map(|(name, w)| w.as_ref().filter(|w| w.utilization >= 1.0).map(|w| (w.resets_at, name.to_string())))
        .max_by_key(|(at, _)| *at)
        .unzip();
    let rejected = r["limit_reached"] == true || r["allowed"] == false;
    RateLimitInfo {
        status: if rejected { LimitStatus::Rejected } else { LimitStatus::Allowed },
        resets_at, rate_limit_type, utilization: None, unified_windows: windows,
    }
}

/// Models run by the Codex CLI instead of Claude Code.
// ponytail: name heuristic; an explicit `cli:` per agent if OpenAI names stop starting with gpt-.
pub fn is_codex(model: &str) -> bool {
    model.starts_with("gpt-") || model.contains("codex")
}

/// The model API hosts an agent needs on its egress allowlist (a ChatGPT plan uses chatgpt.com).
pub fn api_hosts(model: &str) -> &'static [&'static str] {
    if is_codex(model) { &["api.openai.com", "chatgpt.com"] } else { &["api.anthropic.com"] }
}

pub fn token_key(id: &str, codex: bool) -> String {
    format!("{}{}", if codex { CODEX_PREFIX } else { CLAUDE_PREFIX }, id.to_uppercase().replace('-', "_"))
}

/// All secrets in one place: `<root>/.env` (gitignored). Missing file = none.
pub fn secrets(root: &Path) -> Result<HashMap<String, String>> {
    let path = root.join(".env");
    if !path.exists() {
        return Ok(HashMap::new());
    }
    Ok(parse_env(&std::fs::read_to_string(path)?))
}

/// KEY=VALUE lines; `#` comments, blank lines and surrounding quotes allowed.
pub fn parse_env(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches(|c| c == '"' || c == '\'').to_string()))
        .collect()
}

/// `config/credentials.yaml` if present, else every `CLAUDE_TOKEN_<ID>` and `CODEX_TOKEN_<ID>`
/// in .env as a subscription with defaults. One id has one kind.
pub fn load_credentials(root: &Path) -> Result<Vec<Credential>> {
    #[derive(Deserialize)]
    struct File {
        credentials: Vec<Credential>,
    }
    let path = root.join("config/credentials.yaml");
    if path.exists() {
        let f: File = serde_yaml::from_str(&std::fs::read_to_string(&path)?)?;
        let env = secrets(root)?;
        return f.credentials.into_iter().filter(|c| c.enabled)
            .map(|c| with_token(&env, c))
            .collect();
    }
    let env = secrets(root)?;
    // `.env.example` ships `CLAUDE_TOKEN_MAIN=` empty: not a login yet.
    let mut ids: Vec<String> = env.iter().filter(|(_, v)| !v.is_empty()).filter_map(|(k, _)| token_id(k)).map(|(id, _)| id).collect();
    ids.sort();
    ids.dedup();
    ids.into_iter()
        .map(|id| with_token(&env, Credential {
            id,
            kind: subscription(),
            max_concurrent: two(),
            reserve_for_human: false,
            enabled: true,
            codex: false,
        }))
        .collect()
}

/// What the saved token says about a credential: its provider, and whether it is an API key.
fn with_token(env: &HashMap<String, String>, mut c: Credential) -> Result<Credential> {
    c.codex = codex_id(env, &c.id)?;
    if let Some(v) = env.get(&token_key(&c.id, c.codex)).filter(|v| !v.is_empty()) {
        c.kind = if is_api_key(c.codex, v) { "api_key".into() } else { subscription() };
    }
    Ok(c)
}

#[cfg(test)]
mod secrets_tests {
    use super::*;

    #[test]
    fn pr_review_roles_are_never_writable() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        for ws in ["{mode: rw}", "{mode: ro, writable: [x]}"] {
            std::fs::write(tmp.path().join("config/agents.yaml"), format!("defaults: {{}}\nagents:\n  verifier: {{model: sonnet, workspace: {ws}}}\n")).unwrap();
            let e = load_agents(tmp.path()).unwrap_err().to_string();
            assert!(e.contains("verifier") && e.contains("read-only"), "{e}");
        }
    }

    #[test]
    fn chatgpt_usage_maps_to_claude_windows() {
        use dat_core::stream::{quota, LimitStatus, Quota};
        let w = |pct, at| serde_json::json!({"used_percent": pct, "limit_window_seconds": 1, "reset_after_seconds": 1, "reset_at": at});
        let ok = rate_limit_info(&serde_json::json!({"allowed": true, "limit_reached": false, "primary_window": w(20, 100), "secondary_window": w(35, 200)}));
        assert_eq!((ok.unified_windows.five_hour.unwrap().utilization, ok.unified_windows.seven_day.unwrap().resets_at), (0.2, 200));
        assert_eq!(ok.status, LimitStatus::Allowed);
        let full = rate_limit_info(&serde_json::json!({"allowed": false, "limit_reached": true, "primary_window": w(40, 100), "secondary_window": w(100, 200)}));
        assert_eq!(quota(&full, 0.9), Quota::Exhausted { until: 200, window: "seven_day".into() });
    }

    #[test]
    fn env_file_and_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".env"),
            "# c\nCLAUDE_TOKEN_SUB_A=sk-ant-oat-x\nCLAUDE_TOKEN_SUB_B=\"sk-ant-api-y\"\nCODEX_TOKEN_OAI=sk-proj-z\nJIRA_TOKEN=j\n\n").unwrap();
        let creds: Vec<(String, bool, String)> = load_credentials(tmp.path()).unwrap().into_iter().map(|c| (c.id, c.codex, c.kind)).collect();
        assert_eq!(creds, [("oai".into(), true, "api_key".into()), ("sub-a".into(), false, "subscription".into()), ("sub-b".into(), false, "api_key".into())]);
        let c = |id: &str| Credential { id: id.into(), kind: "subscription".into(), max_concurrent: 1,
            reserve_for_human: false, enabled: true, codex: false };
        assert_eq!(Credential { codex: true, ..c("oai") }.token(tmp.path()).unwrap().0, "CODEX_API_KEY");
        assert_eq!(token_id("CODEX_TOKEN_MY_PLAN"), Some(("my-plan".into(), true)));
        assert_eq!(token_id("JIRA_TOKEN"), None);
        assert!(is_codex("gpt-6.1-sol") && is_codex("codex-mini") && !is_codex("sonnet") && !is_codex("claude-opus-5-5"));
        assert_eq!(c("sub-a").token(tmp.path()).unwrap(), ("CLAUDE_CODE_OAUTH_TOKEN".into(), "sk-ant-oat-x".into()));
        assert_eq!(c("sub-b").token(tmp.path()).unwrap().0, "ANTHROPIC_API_KEY");
        assert!(c("sub-c").token(tmp.path()).is_err());
        std::fs::write(tmp.path().join(".env"), "CLAUDE_TOKEN_X=a\nCODEX_TOKEN_X=b\n").unwrap();
        assert!(load_credentials(tmp.path()).is_err(), "one id, two kinds");
    }

    #[test]
    fn the_unfilled_env_example_holds_no_login() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".env"), include_str!("../../../.env.example")).unwrap();
        assert!(load_credentials(tmp.path()).unwrap().is_empty());
        std::fs::write(tmp.path().join(".env"), "CLAUDE_TOKEN_MAIN=\nCLAUDE_TOKEN_WORK=sk-ant-api-x\n").unwrap();
        assert_eq!(load_credentials(tmp.path()).unwrap().iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["work"]);
    }

    #[test]
    fn chatgpt_login_reaches_a_container_without_its_refresh_token() {
        let tmp = tempfile::tempdir().unwrap();
        let c = |id: &str| Credential { id: id.into(), kind: "subscription".into(), max_concurrent: 1,
            reserve_for_human: false, enabled: true, codex: false };
        // A ChatGPT login: the container's copy has no refresh token.
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
        let jwt = format!("h.{}.s", B64.encode(r#"{"exp":99999999999}"#));
        let auth = serde_json::json!({"auth_mode": "chatgpt", "tokens": {"access_token": jwt, "refresh_token": "rt", "account_id": "a"},
            "last_refresh": "2026-10-22T08:31:11Z"});
        std::fs::write(tmp.path().join(".env"), format!("CODEX_TOKEN_PLAN={CHATGPT}{}\n", B64.encode(auth.to_string()))).unwrap();
        assert!(load_credentials(tmp.path()).unwrap()[0].codex);
        let (var, value) = Credential { codex: true, ..c("plan") }.token(tmp.path()).unwrap();
        let copy: serde_json::Value = serde_json::from_str(&value).unwrap();
        assert_eq!(var, "CODEX_AUTH_JSON");
        assert_eq!((copy["tokens"]["access_token"].as_str(), copy["tokens"]["refresh_token"].as_str()), (Some(jwt.as_str()), Some("")));
        assert_eq!(copy["last_refresh"], auth["last_refresh"]);
        assert_eq!(jwt_exp(&jwt), Some(99999999999));
    }

    #[test]
    fn token_var_never_refreshes_an_expired_chatgpt_login() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
        let tmp = tempfile::tempdir().unwrap();
        // Expired, and no refresh token: a refresh would fail at once, before any network.
        let auth = serde_json::json!({"tokens": {"access_token": format!("h.{}.s", B64.encode(r#"{"exp":1}"#)), "refresh_token": ""}});
        let env = format!("CODEX_TOKEN_PLAN={CHATGPT}{}\nCODEX_TOKEN_BAD={CHATGPT}!!\n", B64.encode(auth.to_string()));
        std::fs::write(tmp.path().join(".env"), &env).unwrap();
        let c = |id: &str| Credential { id: id.into(), kind: "subscription".into(), max_concurrent: 1,
            reserve_for_human: false, enabled: true, codex: true };
        assert_eq!(c("plan").token_var(tmp.path()).unwrap(), "CODEX_AUTH_JSON");
        assert!(c("plan").token(tmp.path()).is_err(), "token refreshes");
        assert_eq!(std::fs::read_to_string(tmp.path().join(".env")).unwrap(), env, "nothing persisted");
        assert!(c("bad").token_var(tmp.path()).is_err());
        assert!(c("none").token_var(tmp.path()).is_err());
    }
}

/// GitHub / GitLab token of `repo` on `host` (e.g. github.com, gitlab.example.com): the repo's own,
/// else Settings → Connections, else the `gh` / `glab` login (`connections::resolve_for_repo`).
/// None for other providers or no login.
pub fn provider_token(root: &Path, repo: &crate::profile::Repo, host: &str) -> Result<Option<String>> {
    if !matches!(repo.vcs.as_str(), "github" | "gitlab") { return Ok(None); }
    Ok(crate::connections::resolve_for_repo(root, repo, host).ok().and_then(|a| a.token().map(String::from)))
}

/// Git asks for credentials over stdin; no token is persisted in Git config or argv.
/// A Bitbucket `bkt` login has no token for Git: None, and Git uses its own helpers.
/// `repo`: the repo the helper serves, whose own token goes first.
pub fn git_auth(root: &Path, provider: &str, host: &str, repo: Option<&crate::profile::Repo>) -> Result<Option<(String, String)>> {
    use crate::connections::Auth;
    let username = match provider { "github" => "x-access-token", "gitlab" => "oauth2", "bitbucket" => "", _ => anyhow::bail!("unknown Git provider") };
    let env = secrets(root)?;
    let cli = &crate::connections::run_cli;
    let auth = match repo.filter(|r| r.vcs == provider) {
        Some(r) => crate::connections::resolve_repo_with(&env, r, host, cli),
        None => crate::connections::resolve_with(&env, provider, host, cli),
    };
    let Ok(auth) = auth else { return Ok(None) };
    Ok(match (provider, auth) {
        ("bitbucket", Auth::Secret { user, token, .. }) => Some((user, token)),
        ("bitbucket", Auth::CliToken { .. } | Auth::Cli { .. }) | (_, Auth::Cli { .. }) => None,
        (_, Auth::Secret { token, .. } | Auth::CliToken { token, .. }) => Some((username.into(), token)),
    })
}

pub fn git_credential(root: &Path, provider: &str, host: &str, repo: Option<&str>, action: &str) -> Result<()> {
    if action != "get" { return Ok(()); }
    let input = std::io::read_to_string(std::io::stdin())?;
    let fields: HashMap<&str, &str> = input.lines().filter_map(|line| line.split_once('=')).collect();
    if fields.get("protocol") != Some(&"https") || fields.get("host") != Some(&host) { return Ok(()); }
    let profile = repo.map(|_| crate::profile::load(root, &crate::profile::active_name(root))).transpose()?;
    let repo = repo.and_then(|r| profile.as_ref()?.repos.get(r));
    if let Some((username, password)) = git_auth(root, provider, host, repo)? {
        println!("username={username}\npassword={password}\n");
    }
    Ok(())
}
