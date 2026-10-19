//! `config/agents.yaml` and the credential list.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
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

#[derive(Debug, Clone)]
pub struct Agent {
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
    pub fn env_file(&self, root: &Path) -> PathBuf {
        root.join("secrets").join(format!("{}.env", self.id))
    }
}

/// `config/credentials.yaml` if present, else every `secrets/*.env` as a
/// subscription with defaults.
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
    let mut ids: Vec<String> = std::fs::read_dir(root.join("secrets"))?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|n| n.strip_suffix(".env").map(str::to_string))
        // jira.env / bitbucket.env live here too; only Claude logins are credentials.
        .filter(|id| {
            std::fs::read_to_string(root.join("secrets").join(format!("{id}.env")))
                .is_ok_and(|s| s.lines().any(|l| l.starts_with("CLAUDE_CODE_OAUTH_TOKEN=") || l.starts_with("ANTHROPIC_API_KEY=")))
        })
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
