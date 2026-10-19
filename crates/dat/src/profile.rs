//! Org/person-specific conventions (ARCHITECTURE.md §10). `profiles/default`
//! is merged under the active profile key by key.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct Tracker {
    /// `jira` or `local` (issues from data/local/issues/*.yaml, for tests).
    pub kind: String,
    #[serde(default)]
    pub base_url: String,
    /// Issues the team works on (still need the trigger comment or `dat start`).
    #[serde(default)]
    pub jql: String,
    /// "My tickets" list in the app.
    #[serde(default)]
    pub backlog_jql: String,
    /// `local` tracker: folder with <KEY>.yaml issues, relative to the bundle root.
    #[serde(default = "local_dir")]
    pub local_dir: String,
    pub trigger_keyword: String,
    #[serde(default)]
    pub comment_on_pr: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VcsDefaults {
    pub branch: String,
    /// Repo `workspace` when a repo doesn't set one.
    #[serde(default)]
    pub workspace: String,
    /// Repo `source` = `<source_dir>/<repo name>` when a repo doesn't set one.
    pub source_dir: Option<String>,
    #[serde(default = "yes")]
    pub draft_until_uat: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlanReview {
    pub max_chunks: usize,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Profile {
    pub name: String,
    pub tracker: Tracker,
    pub vcs_defaults: VcsDefaults,
    pub plan_review: PlanReview,
    #[serde(default)]
    pub pr: PrRules,
    #[serde(default)]
    pub review: ReviewRules,
    #[serde(skip)]
    pub dir: PathBuf,
    #[serde(skip)]
    pub repos: BTreeMap<String, Repo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PrRules {
    #[serde(default)]
    pub required_fields: Vec<String>,
    #[serde(default)]
    pub required_sections: Vec<String>,
}

/// Review track (§3.5): PRs where I'm a reviewer.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ReviewRules {
    /// Start every new review request automatically (else: button / `dat review`).
    pub auto: bool,
    pub min_rounds: u32,
    pub max_rounds: u32,
    /// Nits kept in the draft review, at most.
    pub max_nits: usize,
    /// Marks comments the team drafted, so the author knows.
    pub comment_prefix: String,
}

impl Default for ReviewRules {
    fn default() -> Self {
        Self { auto: false, min_rounds: 2, max_rounds: 4, max_nits: 2, comment_prefix: "🤖 Claude: ".into() }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Layout {
    #[serde(default = "src")]
    pub src: String,
    #[serde(default = "tests")]
    pub tests: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Commands {
    pub setup: Option<String>,
    pub test: Option<String>,
    pub lint: Option<String>,
    pub typecheck: Option<String>,
    pub build: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Repo {
    /// `bitbucket` or `local`.
    pub vcs: String,
    /// Bitbucket workspace, e.g. carodaio.
    #[serde(default)]
    pub workspace: String,
    /// Local checkout worktrees are created from.
    pub source: Option<String>,
    #[serde(default = "master")]
    pub base: String,
    #[serde(default)]
    pub layout: Layout,
    /// Toolchain image for gates.
    #[serde(default = "agent_base")]
    pub image: String,
    #[serde(default)]
    pub commands: Commands,
    #[serde(default)]
    pub pr: PrRules,
    /// `none` or a map, see profiles/r2b2/repos.yaml.
    #[serde(default)]
    pub uat: Value,
    #[serde(default)]
    pub egress: Vec<String>,
}

impl Repo {
    pub fn source_path(&self) -> Option<PathBuf> {
        let s = self.source.as_deref()?;
        Some(match s.strip_prefix("~/") {
            Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
            None => PathBuf::from(s),
        })
    }

    /// `{src}` / `{tests}` in agent workspace paths → this repo's layout.
    pub fn expand(&self, path: &str) -> String {
        path.replace("{src}", &self.layout.src).replace("{tests}", &self.layout.tests)
    }

    pub fn has_uat(&self) -> bool {
        !(self.uat.is_null() || self.uat.as_str() == Some("none"))
    }
}

fn local_dir() -> String {
    "data/local/issues".into()
}
fn yes() -> bool {
    true
}
fn src() -> String {
    "src".into()
}
fn tests() -> String {
    "tests".into()
}
fn master() -> String {
    "master".into()
}
fn agent_base() -> String {
    "dat/agent-base".into()
}

/// Deep-merge `over` into `base` (maps merge, everything else replaces).
fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Mapping(b), Value::Mapping(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(slot) => merge(slot, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (slot, v) => *slot = v,
    }
}

fn read_yaml(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(Value::Mapping(Default::default()));
    }
    serde_yaml::from_str(&std::fs::read_to_string(path)?)
        .with_context(|| format!("parsing {}", path.display()))
}

pub fn active_name(root: &Path) -> String {
    std::env::var("DAT_PROFILE").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
        std::fs::read_to_string(root.join("config/active_profile"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "default".into())
    })
}

pub fn load(root: &Path, name: &str) -> Result<Profile> {
    let dir = root.join("profiles").join(name);
    let mut doc = read_yaml(&root.join("profiles/default/profile.yaml"))?;
    merge(&mut doc, read_yaml(&dir.join("profile.yaml"))?);
    merge(&mut doc, Value::Mapping([("name".into(), name.into())].into_iter().collect()));
    let mut p: Profile = serde_yaml::from_value(doc).context("profile.yaml")?;
    p.repos = serde_yaml::from_value(read_yaml(&dir.join("repos.yaml"))?).context("repos.yaml")?;
    for (name, r) in p.repos.iter_mut() {
        if r.workspace.is_empty() {
            r.workspace = p.vcs_defaults.workspace.clone();
        }
        if r.source.is_none() {
            r.source = p.vcs_defaults.source_dir.as_ref().map(|d| format!("{}/{name}", d.trim_end_matches('/')));
        }
    }
    p.dir = dir;
    Ok(p)
}

impl Profile {
    /// Template from the profile, else from default.
    pub fn template(&self, root: &Path, name: &str) -> Result<String> {
        let own = self.dir.join("templates").join(name);
        let path = if own.exists() { own } else { root.join("profiles/default/templates").join(name) };
        std::fs::read_to_string(&path).with_context(|| format!("template {}", path.display()))
    }

    pub fn branch(&self, issue_key: &str) -> String {
        render(&self.vcs_defaults.branch, &[("issue_key", issue_key)])
    }
}

/// `{{name}}` substitution; unknown placeholders stay as-is.
pub fn render(template: &str, vars: &[(&str, &str)]) -> String {
    vars.iter()
        .fold(template.to_string(), |s, (k, v)| s.replace(&format!("{{{{{k}}}}}"), v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_and_render() {
        let mut base: Value = serde_yaml::from_str("a: {x: 1, y: 2}\nb: [1]").unwrap();
        merge(&mut base, serde_yaml::from_str("a: {y: 3}\nb: [2]").unwrap());
        assert_eq!(base, serde_yaml::from_str::<Value>("a: {x: 1, y: 3}\nb: [2]").unwrap());
        assert_eq!(render("shelly-{{issue_key}} {{other}}", &[("issue_key", "PL-1")]), "shelly-PL-1 {{other}}");
    }

    #[test]
    fn loads_repo_profiles() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let p = load(&root, "r2b2").unwrap();
        assert_eq!(p.branch("PL-7"), "shelly-PL-7");
        let vp = &p.repos["video-player"];
        assert_eq!(vp.expand("{tests}"), "test");
        assert!(vp.has_uat());
        assert!(!p.repos["api-data"].has_uat());
        let d = load(&root, "default").unwrap();
        assert_eq!(d.tracker.trigger_keyword, "@claude");
    }
}
