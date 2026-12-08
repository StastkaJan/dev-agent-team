//! Org/person-specific conventions (ARCHITECTURE.md §10). `profiles/default`
//! is merged under the active profile key by key.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod boxes;
mod remote;
mod repo;
mod worker;
pub use boxes::*;
pub use remote::*;
pub use repo::*;
pub use worker::*;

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
    /// Stop in LOCAL_REVIEW before pushing: I approve the branch in the app first.
    #[serde(default = "yes")]
    pub review_before_pr: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlanReview {
    pub max_chunks: usize,
    #[serde(default)]
    pub label: String,
}

/// `routes:` (ADR 0022): routes the team forbids (its check floor) and the light routes' bounds.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Routes {
    pub forbid: Vec<crate::workflow::Route>,
    pub quick: RouteBounds,
    pub standard: RouteBounds,
}

/// A light route's bounds; unset: the defaults of `Routes::bounds`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RouteBounds {
    /// Over this many changed lines the run promotes.
    pub max_diff_lines: Option<usize>,
    /// Lead attempts with failing gates before the run promotes.
    pub rounds: Option<u32>,
}

impl Routes {
    /// `(max_diff_lines, rounds)` of `route`; `None` for `full`, which has no heavier route.
    /// The defaults are guesses until the eval set tunes them (workflows.md).
    pub fn bounds(&self, route: crate::workflow::Route) -> Option<(usize, u32)> {
        use crate::workflow::Route;
        let (b, lines, rounds) = match route {
            Route::Quick => (&self.quick, 40, 2),
            Route::Standard => (&self.standard, 300, 3),
            Route::Full => return None,
        };
        Some((b.max_diff_lines.unwrap_or(lines), b.rounds.unwrap_or(rounds)))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Profile {
    pub name: String,
    #[serde(default = "crate::app_packages::defaults")]
    pub app_packages: Vec<crate::app_packages::AppPackage>,
    pub tracker: Tracker,
    pub vcs_defaults: VcsDefaults,
    pub plan_review: PlanReview,
    #[serde(default)]
    pub routes: Routes,
    /// The checks every package keeps at least (ADR 0004); unset: none required.
    #[serde(default)]
    pub checks_floor: crate::packages::Checks,
    #[serde(default)]
    pub pr: PrRules,
    #[serde(default)]
    pub review: ReviewRules,
    #[serde(default)]
    pub boxes: Boxes,
    /// LAN workers (spec §7.1); only in config/local/<profile>/profile.yaml.
    #[serde(default)]
    pub workers: BTreeMap<String, Worker>,
    /// Phone access (Android app); only in config/local/<profile>/profile.yaml.
    #[serde(default)]
    pub remote: Remote,
    /// Where runs go by default: `local` or a worker. Only in config/local/<profile>/profile.yaml.
    #[serde(default)]
    pub run_on: Option<String>,
    /// Minutes a run waits for its machine (`WAITING_HOST`) before it goes to the Inbox.
    #[serde(default = "fifteen")]
    pub host_wait: u64,
    /// The knowledge catalogue and the executable assets every job applies (ADR 0016).
    #[serde(default)]
    pub knowledge: Option<crate::knowledge::Cfg>,
    #[serde(skip)]
    pub dir: PathBuf,
    #[serde(skip)]
    pub repos: BTreeMap<String, Repo>,
}

/// `remote.relay`: the relay's URL and the secret that owns this host's room on it.
#[derive(Clone, Deserialize)]
pub struct RelayCfg {
    pub url: String,
    pub secret: String,
}

impl std::fmt::Debug for RelayCfg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayCfg").field("url", &self.url).field("secret", &"<redacted>").finish()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    /// AI review of the team's own branch before it waits for me (CODE_REVIEW).
    pub self_review: bool,
}

impl Default for ReviewRules {
    fn default() -> Self {
        Self { auto: false, min_rounds: 2, max_rounds: 4, max_nits: 2, comment_prefix: "🤖 Claude: ".into(), self_review: true }
    }
}

fn fifteen() -> u64 {
    15
}

fn local_dir() -> String {
    "data/local/issues".into()
}
fn yes() -> bool {
    true
}
/// Deep-merge `over` into `base` (maps merge, everything else replaces, `null` deletes).
pub(crate) fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Mapping(b), Value::Mapping(o)) => {
            for (k, v) in o {
                if v.is_null() {
                    b.remove(&k);
                    continue;
                }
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

/// Smallest overlay that `merge`s `base` into `want`; `None` when equal.
pub(crate) fn diff(base: &Value, want: &Value) -> Option<Value> {
    match (base, want) {
        (Value::Mapping(b), Value::Mapping(w)) => {
            let mut out = serde_yaml::Mapping::new();
            for (k, v) in w {
                match b.get(k) {
                    Some(old) => if let Some(d) = diff(old, v) { out.insert(k.clone(), d); },
                    None => { out.insert(k.clone(), v.clone()); }
                }
            }
            for k in b.keys().filter(|k| !w.contains_key(*k)) {
                out.insert(k.clone(), Value::Null);
            }
            (!out.is_empty()).then_some(Value::Mapping(out))
        }
        (b, w) if b == w => None,
        (_, w) => Some(w.clone()),
    }
}

/// Personal Settings for a shared profile: `config/local/<name>/` (gitignored), holding
/// only what differs from `profiles/<name>/`, so team profiles stay clean in Git.
pub fn overlay_dir(root: &Path, name: &str) -> PathBuf {
    root.join("config/local").join(name)
}

/// `file` (profile.yaml or repos.yaml) as the team wrote it, and with personal overrides.
pub fn layered(root: &Path, name: &str, file: &str) -> Result<(Value, Value)> {
    let team = read_yaml(&root.join("profiles").join(name).join(file))?;
    let mut mine = team.clone();
    merge(&mut mine, read_yaml(&overlay_dir(root, name).join(file))?);
    Ok((team, mine))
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

/// `run_on` names this machine or a configured worker.
fn check_run_on(workers: &BTreeMap<String, Worker>, v: &str) -> Result<()> {
    anyhow::ensure!(v == crate::host::LOCAL || workers.contains_key(v), "run_on {v}: no such worker; use {}",
        std::iter::once("`local`".to_string()).chain(workers.keys().cloned()).collect::<Vec<_>>().join(", "));
    Ok(())
}

/// Every role's workspace paths expand on every repository's layout: a path built on a glob
/// `tests` that can't be (`{tests}/fixtures`) is a config error at start, not at the job.
pub fn check_layouts(p: &Profile, agents: &BTreeMap<String, crate::config::Agent>) -> Result<()> {
    for (name, repo) in p.repos.iter().filter(|(_, r)| r.layout.tests_glob().is_some()) {
        for (role, a) in agents {
            repo.workspace(&a.workspace).with_context(|| format!("repository {name}: layout, role {role}"))?;
        }
    }
    Ok(())
}

pub fn load(root: &Path, name: &str) -> Result<Profile> {
    let dir = root.join("profiles").join(name);
    let (team, mine) = layered(root, name, "profile.yaml")?;
    let mut doc = read_yaml(&root.join("profiles/default/profile.yaml"))?;
    // Machine names and SSH targets are personal: never in a layer the team shares.
    for (layer, file) in [(&doc, "profiles/default/profile.yaml".to_string()), (&team, format!("profiles/{name}/profile.yaml"))] {
        anyhow::ensure!(layer.get("workers").is_none(), "{file}: workers belong in config/local/{name}/profile.yaml");
        anyhow::ensure!(layer.get("remote").is_none(), "{file}: remote belongs in config/local/{name}/profile.yaml");
        anyhow::ensure!(layer.get("run_on").is_none(), "{file}: run_on belongs in config/local/{name}/profile.yaml");
    }
    merge(&mut doc, mine);
    merge(&mut doc, Value::Mapping([("name".into(), name.into())].into_iter().collect()));
    let mut p: Profile = serde_yaml::from_value(doc).context("profile.yaml")?;
    p.boxes.check().context("profile.yaml: boxes")?;
    for (n, w) in &p.workers {
        w.check(n).with_context(|| format!("profile.yaml: workers.{n}"))?;
    }
    if let Some(v) = &p.run_on {
        check_run_on(&p.workers, v).context("profile.yaml")?;
    }
    let (team_repos, repos) = layered(root, name, "repos.yaml")?;
    if let Some(m) = team_repos.as_mapping() {
        for (repo, v) in m {
            for key in ["run_on", "token_secret", "user_secret"] {
                anyhow::ensure!(v.get(key).is_none(),
                    "profiles/{name}/repos.yaml: {}.{key} belongs in config/local/{name}/repos.yaml", repo.as_str().unwrap_or("?"));
            }
        }
    }
    p.repos = serde_yaml::from_value(repos).context("repos.yaml")?;
    for (name, r) in p.repos.iter_mut() {
        if let Some(v) = &r.run_on {
            check_run_on(&p.workers, v).with_context(|| format!("repository {name}"))?;
        }
        r.check_stack().with_context(|| format!("repository {name}: stack"))?;
        r.check_registries().with_context(|| format!("repository {name}: registries"))?;
        crate::uat::parse(&serde_json::to_value(&r.uat)?).with_context(|| format!("repository {name}"))?;
        r.layout.check().with_context(|| format!("repository {name}: layout"))?;
        if r.workspace.is_empty() {
            r.workspace = p.vcs_defaults.workspace.clone();
        }
        if r.source.is_none() {
            r.source = p.vcs_defaults.source_dir.as_ref().map(|d| format!("{}/{name}", d.trim_end_matches('/')));
        }
        // Relative paths are relative to the bundle root (e.g. the e2e sandbox).
        if let Some(s) = r.source.as_deref().filter(|s| !s.starts_with('/') && !s.starts_with("~/")) {
            r.source = Some(root.join(s).to_string_lossy().into_owned());
        }
        // A checkout that isn't on this machine (another user's path, or none set):
        // the app clones and manages its own copy, so shared profiles stay portable.
        let present = r.source_path().is_some_and(|s| s.join("HEAD").is_file() || s.join(".git").exists());
        if r.vcs != "local" && !present {
            if let Ok(managed) = r.managed_source(root, name) {
                r.source = Some(managed.to_string_lossy().into_owned());
            }
        }
    }
    p.dir = dir;
    Ok(p)
}

impl Profile {
    /// Where a run with a `Default` choice goes (spec §3.3 step 2): the repo's `run_on`, else
    /// the profile's, else this machine.
    pub fn default_host(&self, repo: Option<&str>) -> (crate::host::Host, &'static str) {
        use crate::host::Host;
        if let Some(v) = repo.and_then(|r| self.repos.get(r)).and_then(|r| r.run_on.as_deref()) {
            return (Host::parse(v), "repo default");
        }
        (self.run_on.as_deref().map_or(Host::Local, Host::parse), "profile default")
    }

    pub fn host_wait_secs(&self) -> i64 {
        self.host_wait as i64 * 60
    }

    pub fn features(&self) -> crate::app_packages::Features {
        crate::app_packages::features(&self.app_packages)
    }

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

/// A minimal bundle with profile `t`; `local` is its config/local/t/profile.yaml.
#[cfg(test)]
pub(crate) fn test_bundle(root: &Path, local: &str, repos: &str) {
    std::fs::create_dir_all(root.join("profiles/default")).unwrap();
    std::fs::write(root.join("profiles/default/profile.yaml"),
        "tracker: {kind: local, trigger_keyword: '@claude'}\nvcs_defaults: {branch: 'w-{{issue_key}}'}\nplan_review: {max_chunks: 3}\n").unwrap();
    std::fs::create_dir_all(root.join("profiles/t")).unwrap();
    std::fs::write(root.join("profiles/t/repos.yaml"), repos).unwrap();
    std::fs::create_dir_all(root.join("config/local/t")).unwrap();
    std::fs::write(root.join("config/local/t/profile.yaml"), local).unwrap();
}

#[cfg(test)]
mod tests;
