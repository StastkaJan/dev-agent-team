use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Layout {
    #[serde(default = "src")]
    pub src: String,
    #[serde(default = "tests")]
    pub tests: String,
}

/// A repo without `layout:` gets the same defaults as one with an empty `layout:`, not "".
impl Default for Layout {
    fn default() -> Self {
        Self { src: src(), tests: tests() }
    }
}

/// A value holds glob characters: `*`, `?` or `[` (glob layouts spec §3).
pub fn is_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

impl Layout {
    /// `tests` when it is a glob: test files sit beside the code, and `src` (`.`) is everything
    /// else. Only with `src: '.'` (Grill round 1, K): a directory layout whose names hold `?` or
    /// `[` (`spec[1]`) stays a directory layout, as before.
    pub fn tests_glob(&self) -> Option<&str> {
        (self.src == "." && is_glob(&self.tests)).then_some(self.tests.as_str())
    }

    /// Plain paths, or a glob `tests` with `src: '.'`. A `*` anywhere else is a glob meant as one:
    /// an error, not a directory named `*`.
    pub fn check(&self) -> Result<()> {
        let Some(g) = self.tests_glob() else {
            for (k, v) in [("src", &self.src), ("tests", &self.tests)] {
                anyhow::ensure!(!v.contains('*'), "`{k}` {v:?} is a glob: only `tests` may be one, and then `src` must be '.' (every file but the tests)");
            }
            return Ok(());
        };
        anyhow::ensure!(!g.starts_with('/') && !g.split('/').any(|c| c == ".." || c.is_empty()) && !g.contains([':', ',', '\\']),
            "`tests` {g:?} must be a relative glob without `..`, `:`, `,` or `\\`");
        // In a pathspec glob `*` stops at `/`: `*.test.ts` would be the root's files only.
        anyhow::ensure!(g.contains('/'), "`tests` {g:?} matches files at the repository root only; for test files anywhere use `**/{g}`");
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Commands {
    /// Runs on the host in the worktree, with the user's own git/npm access (private
    /// dependencies), before `setup`. Must not run package scripts (e.g. `npm ci --ignore-scripts`).
    pub setup_host: Option<String>,
    /// Why `setup_host` must run on the host (e.g. private git dependencies only the member's
    /// login can fetch). Recorded once, it stops the setup check's warning for this repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_host_why: Option<String>,
    /// Whether a PR review may run `setup_host` too, on the host, with the PR's own install scripts
    /// (ADR 0042). Unset or false: such a review reports its checks as not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_host_in_reviews: Option<bool>,
    pub setup: Option<String>,
    pub test: Option<String>,
    pub lint: Option<String>,
    pub typecheck: Option<String>,
    pub build: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    /// `github`, `gitlab`, `bitbucket`, or `local`.
    pub vcs: String,
    /// Overrides the profile's `run_on` for this repository; only in config/local/<profile>/repos.yaml.
    #[serde(default)]
    pub run_on: Option<String>,
    /// Remote owner/repository or GitLab namespace/project; defaults to workspace/name.
    #[serde(default)]
    pub project: String,
    /// Optional self-hosted REST API base URL.
    #[serde(default)]
    pub api_url: String,
    /// Bitbucket workspace, e.g. acme.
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
    /// `none` or a map, parsed by `crate::uat`.
    #[serde(default)]
    pub uat: Value,
    /// Risk-tier settings for `local_review` (ADR 0018, 0035): `sensitive_paths`,
    /// `max_file_lines`, `max_nesting`. A repo may add must-read paths, never remove rules.
    #[serde(default)]
    pub review_tiers: crate::tiers::Rules,
    #[serde(default)]
    pub egress: Vec<String>,
    /// `name=ip` entries for the gate container's /etc/hosts: it has no DNS, only the proxy resolves.
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Gates run in a Sysbox box (stack/) instead of `image`.
    #[serde(default)]
    pub stack: Option<Stack>,
    /// `server:tool` (or `server:*`) entries from mcp.yaml every agent of a run on this repo gets.
    #[serde(default)]
    pub mcp: Vec<String>,
    /// Private package registries this repo's gates install from, through dat-proxy's mirror
    /// (ADR 0023). Only the profile declares them, never the worktree.
    #[serde(default)]
    pub registries: Vec<Registry>,
    /// The repo's own token (Settings › Repos): the key of a secret in `.env`, used for this
    /// repo instead of its provider's connection (`connections::resolve_for_repo`). Personal:
    /// only in config/local/<profile>/repos.yaml.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_secret: Option<String>,
    /// The email key that goes with `token_secret` where the API needs one (Bitbucket).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_secret: Option<String>,
}

/// A `registries:` entry. `secret` names the credential in dat's secrets (`.env`): a token
/// (sent as `Bearer`) or `user:password` (sent as HTTP Basic, e.g. Private Packagist's
/// `token:<token>`). Only dat-proxy gets it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    pub name: String,
    pub kind: RegistryKind,
    /// The upstream, `https://`: a private npm registry, `https://registry.npmjs.org` for
    /// private scoped packages, or a Private Packagist / Satis URL.
    pub url: String,
    pub secret: String,
    /// npm only: the `@scope` served from this registry; without it, it is the default registry.
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegistryKind {
    Npm,
    Composer,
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
        let patterns = s.patterns();
        anyhow::ensure!(patterns.iter().all(|f| relative(f)), "`files` must be relative paths inside the repository");
        if let Some(f) = s.files.iter().find_map(|f| match f { FileEntry::Mapped { path, .. } if path.contains(['*', '?', '[']) => Some(path), _ => None }) {
            anyhow::bail!("`files`: {f:?} maps a single file; no globs in `path` of a `from` entry");
        }
        if let Some(f) = patterns.iter().find(|f| f.starts_with(':')) {
            anyhow::bail!("`files`: {f:?} is a magic git pathspec; list file paths or globs");
        }
        anyhow::ensure!(
            s.preload_images.iter().all(|i| match i {
                PreloadImage::Built { context, .. } => relative(context),
                PreloadImage::Plain(_) => true,
            }),
            "`preload_images` contexts must be relative paths inside the repository"
        );
        anyhow::ensure!(s.cache.is_empty() || s.compose.is_some(), "`cache` needs `compose`");
        anyhow::ensure!(!s.agent_shell || s.compose.is_some(), "agent_shell needs `compose`");
        let absolute = |p: &str| p.starts_with('/') && p != "/" && !p.split('/').any(|c| c == "..") && !p.contains([':', '"', '\\']);
        anyhow::ensure!(s.cache.values().flatten().all(|p| absolute(p)), "`cache` paths must be absolute container paths");
        Ok(())
    }

    pub fn check_registries(&self) -> Result<()> {
        for (i, r) in self.registries.iter().enumerate() {
            let n = &r.name;
            anyhow::ensure!(!n.is_empty() && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "registry name {n:?}: lowercase letters, digits and `-` only (it is a path segment of the mirror URL)");
            anyhow::ensure!(!self.registries[..i].iter().any(|o| &o.name == n), "registry {n:?} is listed twice");
            let host = r.url.strip_prefix("https://").map(|rest| rest.split('/').next().unwrap_or(""));
            anyhow::ensure!(host.is_some_and(|h| !h.is_empty() && !h.contains('@')) && !r.url.contains([' ', '?', '#']),
                "registry {n}: `url` must be an https:// URL without credentials, query or spaces; the token goes in `secret`");
            anyhow::ensure!(!r.secret.is_empty() && !r.secret.contains(['=', ' ']), "registry {n}: `secret` names a key in dat's secrets");
            match (r.kind, &r.scope) {
                (RegistryKind::Npm, Some(s)) => anyhow::ensure!(s.len() > 1 && s.starts_with('@') && !s.contains(['/', ':', '=', ' ']),
                    "registry {n}: `scope` is an npm scope like `@acme`"),
                (RegistryKind::Composer, Some(_)) => anyhow::bail!("registry {n}: `scope` is for npm registries"),
                (RegistryKind::Npm | RegistryKind::Composer, None) => {}
            }
        }
        anyhow::ensure!(self.registries.is_empty() || self.stack.is_none(),
            "`registries` serve the gate container; repositories with `stack` (boxes) don't get the mirror");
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
        let managed = source.starts_with(root.join("data/repos"));
        if source.join("HEAD").is_file() || source.join(".git").exists() {
            // A clone from before the repo had its own token asks for the connection's: point its
            // helper at this repo so fetch and push use the repo's token.
            if managed && self.token_secret.is_some() {
                let helpers = std::process::Command::new("git").arg("-C").arg(&source).args(["config", "--local", "--get-all", "credential.helper"]).output()?;
                let helpers = String::from_utf8_lossy(&helpers.stdout);
                if helpers.contains(" git-credential ") && !helpers.contains(" --repo ") {
                    if let Some(helper) = self.credential_helper(root, name, &self.git_host()?)? { set_helper(&source, &helper)?; }
                }
            }
            return Ok(source);
        }
        anyhow::ensure!(!source.exists() && managed, "repository checkout is missing: {}", source.display());
        let host = self.git_host()?;
        let helper = self.credential_helper(root, name, &host)?;
        let parent = source.parent().context("repository directory")?;
        std::fs::create_dir_all(parent)?;
        let staging = tempfile::tempdir_in(parent)?;
        let mut failures = Vec::new();
        let mut cloned = None;
        for (i, (remote, helper)) in clone_attempts(&host, &self.remote(name), helper).into_iter().enumerate() {
            let checkout = staging.path().join(format!("repository-{i}"));
            let mut command = tokio::process::Command::new("git");
            command.args(["-c", "core.hooksPath=/dev/null"]);
            if let Some(helper) = &helper {
                command.args(["-c", "credential.helper=", "-c", &format!("credential.helper={helper}")]);
            }
            command.args(["clone", "--bare", "--"]).arg(&remote).arg(&checkout)
                .env("GIT_TERMINAL_PROMPT", "0").env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes -oConnectTimeout=15").kill_on_drop(true);
            match tokio::time::timeout(std::time::Duration::from_secs(120), command.output()).await {
                Ok(Ok(output)) if output.status.success() => { cloned = Some((checkout, helper)); break; }
                Ok(Ok(output)) => failures.push(format!("{remote}: {}", clone_error(&output.stderr))),
                Ok(Err(error)) => failures.push(format!("{remote}: {error}")),
                Err(_) => failures.push(format!("{remote}: timed out")),
            }
        }
        let Some((checkout, helper)) = cloned else {
            anyhow::bail!("could not clone the repository; check your Git/SSH authentication\n{}", failures.join("\n"));
        };
        if let Some(helper) = helper { set_helper(&checkout, &helper)?; }
        if let Err(error) = std::fs::rename(&checkout, &source) {
            if !source.join("HEAD").is_file() { return Err(error.into()); }
        }
        Ok(source)
    }

    /// The Git host of the repo's remote (with a port for self-hosted APIs on one).
    fn git_host(&self) -> Result<String> {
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
        Ok(host)
    }

    /// dat as Git's credential helper for this repo, when there is a token to give.
    fn credential_helper(&self, root: &Path, name: &str, host: &str) -> Result<Option<String>> {
        if crate::config::git_auth(root, &self.vcs, host, Some(self))?.is_none() { return Ok(None); }
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        Ok(Some(format!("!{} --root {} git-credential --provider {} --host {} --repo {}",
            quote(&std::env::current_exe()?.to_string_lossy()), quote(&root.to_string_lossy()), quote(&self.vcs), quote(host), quote(name))))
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

    /// One agent workspace path, typed (glob layouts spec §4). With a glob `tests`: `{tests}`
    /// is the test files, `{src}` every other file, and `{tests}/qa` the top-level `qa`;
    /// anything else built on the glob is an error.
    pub fn expand_path(&self, path: &crate::config::WsPath) -> Result<crate::config::WsPath> {
        use crate::config::WsPath;
        let WsPath::Dir(t) = path else { anyhow::bail!("{:?}: workspace globs come only from the repository's `layout`", path.text()) };
        let Some(g) = self.layout.tests_glob() else { return Ok(WsPath::Dir(self.expand(t))) };
        Ok(match t.as_str() {
            "{tests}" => WsPath::Glob(g.into()),
            "{src}" => WsPath::AllBut(g.into()),
            "{tests}/qa" => WsPath::Dir("qa".into()),
            t if t.contains("{src}") || t.contains("{tests}") =>
                anyhow::bail!("workspace path {t:?} can't be built on the glob `tests: {g}`; use `{{src}}`, `{{tests}}` or `{{tests}}/qa`"),
            t => WsPath::Dir(t.into()),
        })
    }

    /// An agent's workspace with this repo's layout. A role whose read-only path is `AllBut`
    /// (every file but the tests) becomes `mode: ro` with the tests writable: the same files,
    /// in the form the guard and put-back handle as the whole tree.
    pub fn workspace(&self, ws: &crate::config::Workspace) -> Result<crate::config::Workspace> {
        use crate::config::WsPath;
        let expand = |v: &[WsPath]| v.iter().map(|p| self.expand_path(p)).collect::<Result<Vec<_>>>();
        let mut out = crate::config::Workspace { mode: ws.mode.clone(), readonly: expand(&ws.readonly)?, writable: expand(&ws.writable)? };
        if let Some(g) = out.readonly.iter().find_map(|p| match p { WsPath::AllBut(g) => Some(g.clone()), _ => None }) {
            anyhow::ensure!(out.mode == "rw" && out.readonly.len() == 1 && out.writable.is_empty(),
                "`{{src}}` with the glob `tests: {g}` must be the only path of an `rw` workspace");
            out = crate::config::Workspace { mode: "ro".into(), readonly: vec![], writable: vec![WsPath::Glob(g)] };
        }
        out.check_globs()?;
        Ok(out)
    }

    pub fn has_uat(&self) -> bool {
        !(self.uat.is_null() || self.uat.as_str() == Some("none"))
    }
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

/// Makes dat the managed checkout's only credential helper.
fn set_helper(checkout: &Path, helper: &str) -> Result<()> {
    for args in [["config", "--local", "--replace-all", "credential.helper", ""], ["config", "--local", "--add", "credential.helper", helper]] {
        let configured = std::process::Command::new("git").arg("-C").arg(checkout).args(args).output()?;
        anyhow::ensure!(configured.status.success(), "could not configure managed repository authentication");
    }
    Ok(())
}

/// Remotes a first clone tries, in order: HTTPS with the managed token's credential helper
/// when there is one, then SSH with the user's keys. SSH goes first no more: every background
/// fetch through a passphrase-protected agent key pops a desktop passphrase prompt.
pub(super) fn clone_attempts(host: &str, path: &str, helper: Option<String>) -> Vec<(String, Option<String>)> {
    let mut attempts = Vec::new();
    if let Some(helper) = helper { attempts.push((format!("https://{host}/{path}.git"), Some(helper))); }
    attempts.push((format!("git@{host}:{path}.git"), None));
    attempts
}

/// Git's own reason for a failed clone: its `fatal:`/`error:` lines, else its last line.
pub(super) fn clone_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let reasons: Vec<&str> = lines.iter().copied().filter(|l| l.starts_with("fatal:") || l.starts_with("error:")).collect();
    if !reasons.is_empty() { reasons.join(" ") } else { lines.last().copied().unwrap_or("git failed").to_string() }
}
