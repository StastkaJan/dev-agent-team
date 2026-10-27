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
    pub readonly: Vec<String>,
    /// For `ro` workspaces: the only writable sub-paths.
    #[serde(default)]
    pub writable: Vec<String>,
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
}

#[derive(Deserialize)]
struct AgentsFile {
    #[serde(default)]
    defaults: RawAgent,
    agents: BTreeMap<String, RawAgent>,
}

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
                subagents: false,
                role: role.clone(),
            };
            Ok((role, agent))
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct Credential {
    pub id: String,
    #[serde(default = "subscription")]
    pub kind: String,
    #[serde(default = "two")]
    pub max_concurrent: u32,
    #[serde(default)]
    pub reserve_for_human: bool,
    #[serde(default = "yes")]
    pub enabled: bool,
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
        let key = token_key(&self.id);
        let v = secrets(root)?.remove(&key).filter(|v| !v.is_empty())
            .with_context(|| format!("{key} missing in .env (scripts/credentials-add.sh {})", self.id))?;
        let var = if v.starts_with("sk-ant-api") { "ANTHROPIC_API_KEY" } else { "CLAUDE_CODE_OAUTH_TOKEN" };
        Ok((var.into(), v))
    }
}

fn token_key(id: &str) -> String {
    format!("CLAUDE_TOKEN_{}", id.to_uppercase().replace('-', "_"))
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

/// `config/credentials.yaml` if present, else every `CLAUDE_TOKEN_<ID>` in .env
/// as a subscription with defaults.
pub fn load_credentials(root: &Path) -> Result<Vec<Credential>> {
    #[derive(Deserialize)]
    struct File {
        credentials: Vec<Credential>,
    }
    let path = root.join("config/credentials.yaml");
    if path.exists() {
        let f: File = serde_yaml::from_str(&std::fs::read_to_string(&path)?)?;
        return Ok(f.credentials.into_iter().filter(|c| c.enabled).collect());
    }
    let mut ids: Vec<String> = secrets(root)?
        .into_keys()
        .filter_map(|k| k.strip_prefix("CLAUDE_TOKEN_").map(|id| id.to_lowercase().replace('_', "-")))
        .collect();
    ids.sort();
    Ok(ids
        .into_iter()
        .map(|id| Credential {
            id,
            kind: subscription(),
            max_concurrent: two(),
            reserve_for_human: false,
            enabled: true,
        })
        .collect())
}

#[cfg(test)]
mod secrets_tests {
    use super::*;

    #[test]
    fn env_file_and_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".env"),
            "# c\nCLAUDE_TOKEN_SUB_A=sk-ant-oat-x\nCLAUDE_TOKEN_SUB_B=\"sk-ant-api-y\"\nJIRA_TOKEN=j\n\n").unwrap();
        let ids: Vec<String> = load_credentials(tmp.path()).unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, ["sub-a", "sub-b"]);
        let c = |id: &str| Credential { id: id.into(), kind: "subscription".into(), max_concurrent: 1,
            reserve_for_human: false, enabled: true };
        assert_eq!(c("sub-a").token(tmp.path()).unwrap(), ("CLAUDE_CODE_OAUTH_TOKEN".into(), "sk-ant-oat-x".into()));
        assert_eq!(c("sub-b").token(tmp.path()).unwrap().0, "ANTHROPIC_API_KEY");
        assert!(c("sub-c").token(tmp.path()).is_err());
    }
}

/// GitHub / GitLab token: `GITHUB_TOKEN` / `GITLAB_TOKEN` in .env, else the token of
/// the logged-in `gh` / `glab` CLI for `host` (e.g. github.com, gitlab.example.com).
pub fn provider_token(root: &Path, provider: &str, host: &str) -> Result<Option<String>> {
    let (key, cli): (&str, &[&str]) = match provider {
        "github" => ("GITHUB_TOKEN", &["gh", "auth", "token", "--hostname"]),
        "gitlab" => ("GITLAB_TOKEN", &["glab", "config", "get", "token", "--host"]),
        _ => return Ok(None),
    };
    if let Some(token) = secrets(root)?.remove(key).filter(|v| !v.is_empty()) {
        return Ok(Some(token));
    }
    let out = std::process::Command::new(cli[0]).args(&cli[1..]).arg(host)
        .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output();
    Ok(out.ok().filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|t| !t.is_empty() && !t.contains(char::is_whitespace)))
}

/// Git asks for credentials over stdin; no token is persisted in Git config or argv.
pub fn git_auth(root: &Path, provider: &str, host: &str) -> Result<Option<(String, String)>> {
    let env = secrets(root)?;
    let (token, username) = match provider {
        "github" => (provider_token(root, provider, host)?, "x-access-token".to_string()),
        "gitlab" => (provider_token(root, provider, host)?, "oauth2".to_string()),
        "bitbucket" => (env.get("BITBUCKET_TOKEN").cloned(), env.get("BITBUCKET_EMAIL").cloned().unwrap_or_default()),
        _ => anyhow::bail!("unknown Git provider"),
    };
    Ok(token.filter(|token| !token.is_empty() && !username.is_empty()).map(|token| (username, token)))
}

pub fn git_credential(root: &Path, provider: &str, host: &str, action: &str) -> Result<()> {
    if action != "get" { return Ok(()); }
    let input = std::io::read_to_string(std::io::stdin())?;
    let fields: HashMap<&str, &str> = input.lines().filter_map(|line| line.split_once('=')).collect();
    if fields.get("protocol") != Some(&"https") || fields.get("host") != Some(&host) { return Ok(()); }
    if let Some((username, password)) = git_auth(root, provider, host)? {
        println!("username={username}\npassword={password}\n");
    }
    Ok(())
}
