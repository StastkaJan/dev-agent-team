//! Org/person-specific conventions (ARCHITECTURE.md §10). `profiles/default`
//! is merged under the active profile key by key.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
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
    #[serde(default = "crate::app_packages::defaults")]
    pub app_packages: Vec<crate::app_packages::AppPackage>,
    pub tracker: Tracker,
    pub vcs_defaults: VcsDefaults,
    pub plan_review: PlanReview,
    #[serde(default)]
    pub pr: PrRules,
    #[serde(default)]
    pub review: ReviewRules,
    #[serde(default)]
    pub boxes: Boxes,
    #[serde(skip)]
    pub dir: PathBuf,
    #[serde(skip)]
    pub repos: BTreeMap<String, Repo>,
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
}

impl Default for ReviewRules {
    fn default() -> Self {
        Self { auto: false, min_rounds: 2, max_rounds: 4, max_nits: 2, comment_prefix: "🤖 Claude: ".into() }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Layout {
    #[serde(default = "src")]
    pub src: String,
    #[serde(default = "tests")]
    pub tests: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Commands {
    /// Runs on the host in the worktree, with the user's own git/npm access (private
    /// dependencies), before `setup`. Must not run package scripts (e.g. `npm ci --ignore-scripts`).
    pub setup_host: Option<String>,
    pub setup: Option<String>,
    pub test: Option<String>,
    pub lint: Option<String>,
    pub typecheck: Option<String>,
    pub build: Option<String>,
}

/// Project-defined runtime for gates, run in a Sysbox box (stack.rs).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stack {
    pub compose: Option<String>,
    pub dockerfile: Option<String>,
    /// Compose service the gate commands run in.
    pub service: Option<String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    #[serde(default)]
    pub preload_images: Vec<PreloadImage>,
    /// Gitignored files from the source checkout, mounted read-only into the box only.
    #[serde(default)]
    pub files: Vec<String>,
    /// Shell run in the box as box root before `compose up`.
    pub prepare: Option<String>,
    #[serde(default = "box_memory")]
    pub memory: String,
    #[serde(default = "box_cpus")]
    pub cpus: f64,
    #[serde(default = "two")]
    pub max_boxes: usize,
    /// How the box reaches the internet. The repo's `egress:` is the box allowlist in
    /// `proxy` mode; in both modes it is the agent containers' allowlist.
    #[serde(default)]
    pub network: NetworkMode,
    /// Commits of history a worker fetches the first time (spec §5); default 20.
    #[serde(default)]
    pub history_depth: Option<u32>,
}

/// `stack.network`. `proxy`: through dat-proxy, allowlisted hosts only (registries plus the
/// repo's `egress:`). `open`: the public internet through a per-box egress container, with
/// private and host addresses dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Proxy,
    Open,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PreloadImage {
    Plain(String),
    /// Image built from `context`; a branch that changes the context builds it in its box.
    Built { image: String, context: String, #[serde(default)] build_args: BTreeMap<String, String> },
}

impl PreloadImage {
    pub fn image(&self) -> &str {
        match self {
            Self::Plain(i) | Self::Built { image: i, .. } => i,
        }
    }
}

/// Per-machine box limits; set them in the local profile layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Boxes {
    /// Total `stack.memory` of running boxes, e.g. `16g`. Default: half of RAM.
    pub memory_budget: Option<String>,
    pub max: usize,
}

impl Default for Boxes {
    fn default() -> Self {
        Self { memory_budget: None, max: 2 }
    }
}

impl Boxes {
    pub fn check(&self) -> Result<()> {
        if let Some(b) = &self.memory_budget { parse_bytes(b).context("`memory_budget`")?; }
        anyhow::ensure!(self.max >= 1, "`max` must be at least 1");
        Ok(())
    }
}

/// `512m`, `1.5g`, `2048` (bytes).
pub fn parse_bytes(s: &str) -> Result<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, unit) = match s.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        Some((i, _)) => s.split_at(i),
        None => (s.as_str(), ""),
    };
    let mult: u64 = match unit {
        "" | "b" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => anyhow::bail!("size {s:?}: use k, m or g"),
    };
    let n: f64 = num.parse().with_context(|| format!("size {s:?}"))?;
    anyhow::ensure!(n > 0.0, "size {s:?} must be positive");
    Ok((n * mult as f64) as u64)
}

fn box_memory() -> String {
    "8g".into()
}
fn box_cpus() -> f64 {
    4.0
}
fn two() -> usize {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    /// `github`, `gitlab`, `bitbucket`, or `local`.
    pub vcs: String,
    /// Remote owner/repository or GitLab namespace/project; defaults to workspace/name.
    #[serde(default)]
    pub project: String,
    /// Optional self-hosted REST API base URL.
    #[serde(default)]
    pub api_url: String,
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
    /// Gates run in a Sysbox box (stack.rs) instead of `image`.
    #[serde(default)]
    pub stack: Option<Stack>,
}

impl Repo {
    pub fn check_stack(&self) -> Result<()> {
        let Some(s) = &self.stack else { return Ok(()) };
        anyhow::ensure!(s.compose.is_some() != s.dockerfile.is_some(), "set exactly one of `compose` or `dockerfile`");
        anyhow::ensure!(s.compose.is_none() || s.service.is_some(), "`compose` needs `service` (where gate commands run)");
        anyhow::ensure!(self.commands.setup_host.is_none(), "`setup_host` runs on the host; use `setup` (it runs in the box)");
        parse_bytes(&s.memory).context("`memory`")?;
        anyhow::ensure!(s.cpus > 0.0 && s.max_boxes > 0, "`cpus` and `max_boxes` must be positive");
        let relative = |p: &str| !p.is_empty() && !p.starts_with('/') && !p.split('/').any(|c| c == "..");
        anyhow::ensure!(s.files.iter().all(|f| relative(f)), "`files` must be relative paths inside the repository");
        if let Some(f) = s.files.iter().find(|f| f.starts_with(':')) {
            anyhow::bail!("`files`: {f:?} is a magic git pathspec; list file paths or globs");
        }
        anyhow::ensure!(
            s.preload_images.iter().all(|i| match i {
                PreloadImage::Built { context, .. } => relative(context),
                PreloadImage::Plain(_) => true,
            }),
            "`preload_images` contexts must be relative paths inside the repository"
        );
        Ok(())
    }

    pub fn remote(&self, name: &str) -> String {
        if self.project.is_empty() { format!("{}/{name}", self.workspace) } else { self.project.clone() }
    }

    pub fn base_branch(&self) -> Result<String> {
        if !self.base.is_empty() { return Ok(self.base.clone()); }
        crate::git::default_branch(&self.source_path().context("repository checkout")?)
    }

    pub async fn ensure_source(&self, root: &Path, name: &str) -> Result<PathBuf> {
        let source = self.source_path().context("repository checkout")?;
        if source.join("HEAD").is_file() || source.join(".git").exists() { return Ok(source); }
        anyhow::ensure!(!source.exists() && source.starts_with(root.join("data/repos")), "repository checkout is missing: {}", source.display());
        let mut host = if !self.api_url.is_empty() {
            let url = reqwest::Url::parse(&self.api_url)?;
            let host = url.host_str().context("PR provider host")?;
            url.port().map_or_else(|| host.to_string(), |port| format!("{host}:{port}"))
        } else {
            match self.vcs.as_str() {
                "github" => "github.com".into(), "gitlab" => "gitlab.com".into(), "bitbucket" => "bitbucket.org".into(),
                _ => anyhow::bail!("local repositories need an existing checkout"),
            }
        };
        if host == "api.github.com" { host = "github.com".into(); }
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let helper = if crate::config::git_auth(root, &self.vcs, &host)?.is_some() {
            Some(format!("!{} --root {} git-credential --provider {} --host {}",
                quote(&std::env::current_exe()?.to_string_lossy()), quote(&root.to_string_lossy()), quote(&self.vcs), quote(&host)))
        } else { None };
        let remote = if helper.is_some() { format!("https://{host}/{}.git", self.remote(name)) }
            else { format!("git@{host}:{}.git", self.remote(name)) };
        let parent = source.parent().context("repository directory")?;
        std::fs::create_dir_all(parent)?;
        let staging = tempfile::tempdir_in(parent)?;
        let checkout = staging.path().join("repository");
        let mut command = tokio::process::Command::new("git");
        command.args(["-c", "core.hooksPath=/dev/null"]);
        if let Some(helper) = &helper {
            command.args(["-c", "credential.helper=", "-c", &format!("credential.helper={helper}")]);
        }
        command.args(["clone", "--bare", "--"]).arg(&remote).arg(&checkout)
            .env("GIT_TERMINAL_PROMPT", "0").env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes").kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_secs(120), command.output()).await.context("repository clone timed out")??;
        anyhow::ensure!(output.status.success(), "could not clone {remote}; check your Git/SSH authentication");
        if let Some(helper) = helper {
            let configured = std::process::Command::new("git").arg("-C").arg(&checkout).args(["config", "--local", "--replace-all", "credential.helper", ""]).output()?;
            anyhow::ensure!(configured.status.success(), "could not configure managed repository authentication");
            let configured = std::process::Command::new("git").arg("-C").arg(&checkout).args(["config", "--local", "--add", "credential.helper", &helper]).output()?;
            anyhow::ensure!(configured.status.success(), "could not configure managed repository authentication");
        }
        if let Err(error) = std::fs::rename(&checkout, &source) {
            if !source.join("HEAD").is_file() { return Err(error.into()); }
        }
        Ok(source)
    }

    /// Checkout the app clones and owns: `<root>/data/repos/<vcs>[/<host-port>]/<remote>.git`.
    pub fn managed_source(&self, root: &Path, name: &str) -> Result<PathBuf> {
        let mut dir = root.join("data/repos").join(&self.vcs);
        if !self.api_url.is_empty() {
            let url = reqwest::Url::parse(&self.api_url)?;
            let host = format!("{}-{}", url.host_str().context("provider host")?, url.port_or_known_default().unwrap_or(443));
            dir = dir.join(host.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-"));
        }
        Ok(dir.join(format!("{}.git", self.remote(name))))
    }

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

pub fn load(root: &Path, name: &str) -> Result<Profile> {
    let dir = root.join("profiles").join(name);
    let mut doc = read_yaml(&root.join("profiles/default/profile.yaml"))?;
    merge(&mut doc, layered(root, name, "profile.yaml")?.1);
    merge(&mut doc, Value::Mapping([("name".into(), name.into())].into_iter().collect()));
    let mut p: Profile = serde_yaml::from_value(doc).context("profile.yaml")?;
    p.boxes.check().context("profile.yaml: boxes")?;
    p.repos = serde_yaml::from_value(layered(root, name, "repos.yaml")?.1).context("repos.yaml")?;
    for (name, r) in p.repos.iter_mut() {
        r.check_stack().with_context(|| format!("repository {name}: stack"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_and_render() {
        let mut base: Value = serde_yaml::from_str("a: {x: 1, y: 2}\nb: [1]").unwrap();
        merge(&mut base, serde_yaml::from_str("a: {y: 3}\nb: [2]").unwrap());
        assert_eq!(base, serde_yaml::from_str::<Value>("a: {x: 1, y: 3}\nb: [2]").unwrap());
        let mut d: Value = serde_yaml::from_str("a: {x: 1}").unwrap();
        merge(&mut d, serde_yaml::from_str("a: {x: null}").unwrap());
        assert_eq!(d, serde_yaml::from_str::<Value>("a: {}").unwrap());
        let team: Value = serde_yaml::from_str("r1: {vcs: github, base: main}\nr2: {vcs: gitlab}").unwrap();
        let want: Value = serde_yaml::from_str("r1: {vcs: github, base: dev}\nr3: {vcs: bitbucket}").unwrap();
        let overlay = diff(&team, &want).unwrap();
        assert_eq!(overlay, serde_yaml::from_str::<Value>("r1: {base: dev}\nr3: {vcs: bitbucket}\nr2: null").unwrap());
        let mut merged = team.clone();
        merge(&mut merged, overlay);
        assert_eq!(merged, want);
        assert!(diff(&want, &want).is_none());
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
        assert!(d.features().coding && d.features().reviews);
        let account = load(&root, "account-manager").unwrap();
        assert!(account.features().tickets);
        assert!(!account.features().coding && !account.features().reviews);
        assert!(account.repos.is_empty());
    }

    #[test]
    fn boxes_limits_validate() {
        assert!(Boxes::default().check().is_ok());
        assert!(Boxes { memory_budget: Some("16g".into()), max: 1 }.check().is_ok());
        assert!(Boxes { memory_budget: Some("lots".into()), max: 2 }.check().is_err());
        assert!(Boxes { memory_budget: None, max: 0 }.check().unwrap_err().to_string().contains("at least 1"));
    }

    #[test]
    fn stack_config_parses_and_validates() {
        let repo: Repo = serde_yaml::from_str(r#"
vcs: gitlab
stack:
  compose: docker-compose.yml
  service: app
  workdir: /var/docker/backend
  user: "1000"
  preload_images:
    - ssp-rabbit
    - {image: ssp-app, context: _docker/app, build_args: {DOCKER_UID: "1000"}}
  files: [.env, "backend/src/*/config/config.local.neon"]
  prepare: mkdir -p .worktrees.d
  memory: 10g
  cpus: 8
"#).unwrap();
        repo.check_stack().unwrap();
        let s = repo.stack.as_ref().unwrap();
        assert_eq!(s.max_boxes, 2);
        assert_eq!(s.preload_images[0], PreloadImage::Plain("ssp-rabbit".into()));
        assert_eq!(s.preload_images[1].image(), "ssp-app");
        assert_eq!(parse_bytes(&s.memory).unwrap(), 10 << 30);
        assert_eq!(s.network, NetworkMode::Proxy, "proxy is the default");

        let bad = |yaml: &str| serde_yaml::from_str::<Repo>(yaml).unwrap().check_stack().unwrap_err().to_string();
        assert!(bad("vcs: local\nstack: {compose: a.yml, dockerfile: Dockerfile, service: app}").contains("exactly one"));
        assert!(bad("vcs: local\nstack: {compose: a.yml}").contains("service"));
        assert!(bad("vcs: local\ncommands: {setup_host: x}\nstack: {dockerfile: Dockerfile}").contains("setup_host"));
        assert!(bad("vcs: local\nstack: {dockerfile: Dockerfile, files: [../etc/passwd]}").contains("files"));
        for magic in [":(exclude)x", ":!x", ":/x"] {
            let err = bad(&format!("vcs: local\nstack: {{dockerfile: Dockerfile, files: ['{magic}']}}"));
            assert!(err.contains("pathspec"), "{magic}: {err}");
        }
        for ctx in ["../elsewhere", "_docker/../../x", "/etc", "/abs/context", ""] {
            let err = bad(&format!("vcs: local\nstack: {{dockerfile: Dockerfile, preload_images: [{{image: i, context: '{ctx}'}}]}}"));
            assert!(err.contains("preload_images"), "{ctx:?}: {err}");
        }
        serde_yaml::from_str::<Repo>("vcs: local\nstack: {dockerfile: Dockerfile, preload_images: [{image: i, context: _docker/app}]}").unwrap().check_stack().unwrap();
        assert!(bad("vcs: local\nstack: {dockerfile: Dockerfile, memory: lots}").contains("memory"));
        assert!(serde_yaml::from_str::<Repo>("vcs: local\nstack: {dockerfile: D, typo: 1}").is_err());
        let plain: Repo = serde_yaml::from_str("vcs: local").unwrap();
        plain.check_stack().unwrap();
        let mode = |m: &str| serde_yaml::from_str::<Repo>(&format!("vcs: local\nstack: {{dockerfile: D, network: {m}}}")).map(|r| r.stack.unwrap().network);
        assert_eq!(mode("proxy").unwrap(), NetworkMode::Proxy);
        assert_eq!(mode("open").unwrap(), NetworkMode::Open);
        for junk in ["direct", "Open", "''", "[open]"] { assert!(mode(junk).is_err(), "{junk} accepted"); }
        // `egress:` with `open` is fine: it still applies to the agent containers.
        serde_yaml::from_str::<Repo>("vcs: local\negress: [x.example]\nstack: {dockerfile: D, network: open}").unwrap().check_stack().unwrap();
    }

    #[test]
    fn byte_sizes() {
        assert_eq!(parse_bytes("512m").unwrap(), 512 << 20);
        assert_eq!(parse_bytes("1.5g").unwrap(), 3 << 29);
        assert_eq!(parse_bytes("2048").unwrap(), 2048);
        assert!(parse_bytes("").is_err());
        assert!(parse_bytes("8x").is_err());
    }

    #[test]
    fn repos_round_trip_as_json_for_workers() {
        let repo: Repo = serde_yaml::from_str(r#"
vcs: gitlab
source: /src/aym
uat: {url: "https://uat"}
commands: {test: "npm test"}
stack:
  compose: docker-compose.yml
  service: app
  preload_images: [ssp-rabbit, {image: ssp-app, context: _docker/app, build_args: {UID: "1000"}}]
  network: open
  history_depth: 50
"#).unwrap();
        let back: Repo = serde_json::from_value(serde_json::to_value(&repo).unwrap()).unwrap();
        assert_eq!(format!("{back:?}"), format!("{repo:?}"));
        assert_eq!(back.stack.unwrap().history_depth, Some(50));
        let plain: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: D}").unwrap();
        assert_eq!(plain.stack.unwrap().history_depth, None);
    }
}
