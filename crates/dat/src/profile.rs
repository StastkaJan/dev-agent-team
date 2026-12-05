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

/// `remote:` in the profile: where `dat remote serve` listens.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Remote {
    pub listen: Vec<String>,
    pub max_terminals: usize,
    /// Also take phones through this relay (`dat remote relay init <url>`).
    pub relay: Option<RelayCfg>,
    /// Folders a claude/codex terminal may open in, besides the dat worktrees: each grants the
    /// agent container read and write access to it and everything below. Absolute or `~/`.
    pub agent_terminal_dirs: Vec<String>,
}

impl Default for Remote {
    fn default() -> Self {
        Remote { listen: vec![], max_terminals: 8, relay: None, agent_terminal_dirs: vec![] }
    }
}

impl Remote {
    /// `agent_terminal_dirs` as paths, `~/` expanded against `home`, and the entries that are
    /// not one, each with why. Those are skipped: a typo stops neither `dat remote serve` nor
    /// every agent terminal.
    pub fn agent_dirs(&self, home: Option<&Path>) -> (Vec<PathBuf>, Vec<String>) {
        let (mut dirs, mut bad) = (vec![], vec![]);
        for d in &self.agent_terminal_dirs {
            // Taken as written, never normalized: `p/link/..` is not `p` when link is a symlink.
            if d.split('/').any(|part| part == "." || part == "..") {
                bad.push(format!("{d:?} (has a `.` or `..` part)"));
                continue;
            }
            match d.strip_prefix("~/") {
                Some(rest) => match home {
                    Some(h) => dirs.push(h.join(rest)),
                    None => bad.push(format!("{d:?} (your home folder is unknown)")),
                },
                None if Path::new(d).is_absolute() => dirs.push(PathBuf::from(d)),
                None => bad.push(format!("{d:?} (not absolute or `~/...`)")),
            }
        }
        (dirs, bad)
    }
}

/// HOME, else the home folder of this user's passwd entry (a bare environment has no HOME).
pub fn home_dir() -> Option<PathBuf> {
    home_dirs().into_iter().next()
}

/// HOME and this user's passwd home, when they differ (a script's HOME=/tmp/x, `sudo -E`):
/// the credential folders of both are protected.
pub fn home_dirs() -> Vec<PathBuf> {
    let passwd = || passwd_home(&std::fs::read_to_string("/etc/passwd").ok()?, rustix::process::getuid().as_raw());
    homes_of(std::env::var_os("HOME"), passwd())
}

fn homes_of(env: Option<std::ffi::OsString>, passwd: Option<PathBuf>) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = env.filter(|h| !h.is_empty()).map(PathBuf::from).into_iter().collect();
    homes.extend(passwd.filter(|p| !homes.contains(p)));
    homes
}

/// The home folder of `uid` in /etc/passwd's `name:pw:uid:gid:gecos:home:shell` lines.
fn passwd_home(passwd: &str, uid: u32) -> Option<PathBuf> {
    passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 7 && f[2].parse() == Ok(uid)).then(|| PathBuf::from(f[5]))
    }).filter(|h| h.is_absolute())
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
    pub files: Vec<FileEntry>,
    /// Agents run shell commands in the box through a per-job socket (needs `compose`).
    #[serde(default)]
    pub agent_shell: bool,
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
    /// Compose service → container dirs kept between runs (e.g. a package manager's cache),
    /// bind-mounted from the repo's box cache volume.
    #[serde(default)]
    pub cache: BTreeMap<String, Vec<String>>,
}

/// A `stack.files` entry: a git-ignored pattern from the checkout, or one file from outside it
/// (`from`, `~` expanded) mounted at `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FileEntry {
    Pattern(String),
    Mapped { path: String, from: String },
}

impl Stack {
    /// Every entry's repo-relative path or glob.
    pub fn patterns(&self) -> Vec<String> {
        self.files.iter().map(|f| match f { FileEntry::Pattern(p) | FileEntry::Mapped { path: p, .. } => p.clone() }).collect()
    }

    /// The `{path, from}` entries, `from` with a leading `~` expanded.
    pub fn mapped(&self) -> Vec<(String, PathBuf)> {
        let home = std::env::var("HOME").unwrap_or_default();
        self.files.iter().filter_map(|f| match f {
            FileEntry::Mapped { path, from } => Some((path.clone(), match from.strip_prefix("~/") {
                Some(rest) => Path::new(&home).join(rest),
                None if from == "~" => PathBuf::from(&home),
                None => PathBuf::from(from),
            })),
            FileEntry::Pattern(_) => None,
        }).collect()
    }
}

/// A `files: {from}` source must be a regular file only its owner can touch, and dat must be
/// able to read it: its values are redacted from what the box prints.
pub fn check_from_file(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let m = std::fs::metadata(p).with_context(|| format!("files `from` {}", p.display()))?;
    anyhow::ensure!(m.is_file(), "files `from` {} must be a regular file", p.display());
    let mode = m.permissions().mode() & 0o777;
    anyhow::ensure!(mode == 0o600 || mode == 0o400, "files `from` {} must have mode 0600 or 0400", p.display());
    std::fs::File::open(p).with_context(|| format!("files `from` {}: dat can't read it", p.display()))?;
    Ok(())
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

/// A LAN worker this laptop can run issue-track runs on (spec §7.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    /// `user@host[:port]`; required unless `command` is set.
    #[serde(default)]
    pub ssh: Option<String>,
    /// The dat root on the worker: absolute or `~/…`.
    pub root: String,
    /// Agent jobs at once on that worker.
    #[serde(default = "three")]
    pub jobs: usize,
    /// No new runs; existing runs finish (placement honours it, Plan 3).
    #[serde(default)]
    pub drain: bool,
    /// Instead of ssh: argv of a process speaking the RPC on stdio, e.g. a loopback
    /// `[dat, worker, rpc, --root, /tmp/w]`. Replaces the transport entirely (tests, unusual setups).
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Reached through its connector instead of ssh (relay spec §10.1); written by pairing.
    #[serde(default)]
    pub paired: Option<Paired>,
}

/// A worker reached through its connector (relay spec §10.1): pinned at pairing, never edited by hand.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paired {
    /// The worker's static key, base64 of 32 bytes: the pin.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<String>,
}

impl Paired {
    pub fn key_bytes(&self) -> Option<[u8; 32]> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(&self.key).ok()?.try_into().ok()
    }

    pub fn endpoints(&self) -> dat_remote::endpoint::Endpoints {
        dat_remote::endpoint::Endpoints::new(self.direct.as_deref().unwrap_or(""), self.relay.as_deref(), self.room.as_deref())
    }
}

fn three() -> usize {
    3
}

fn fifteen() -> u64 {
    15
}

/// `s` as one word for both a POSIX shell and fish: single-quoted runs, with each `'` and `\`
/// outside them as `\'` and `\\` (fish reads a backslash inside single quotes, sh doesn't).
pub(crate) fn login_quote(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\'' | '\\' => {
                out.push('\'');
                out.push('\\');
                out.push(c);
                out.push('\'');
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// `user@host[:port]` → (`user@host`, port). Nothing ssh could read as an option gets through.
fn parse_ssh(s: &str) -> Result<(String, Option<u16>)> {
    let usage = || format!("`ssh` {s:?}: use user@host[:port]");
    anyhow::ensure!(!s.is_empty() && !s.starts_with('-') && !s.chars().any(|c| c.is_whitespace() || c.is_control()), usage());
    let (user, rest) = s.split_once('@').with_context(usage)?;
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, Some(p.parse::<u16>().ok().filter(|p| *p > 0).with_context(|| format!("`ssh` {s:?}: bad port"))?)),
        None => (rest, None),
    };
    let plain = |t: &str, extra: char| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == extra);
    anyhow::ensure!(plain(user, '_') && plain(host, '.') && !host.starts_with('-') && !user.starts_with('-'), usage());
    Ok((format!("{user}@{host}"), port))
}

/// Where the transport's `dat` sits in a `command:`: the last argument named `dat` (by file
/// name) before the first `worker` `rpc` pair. Not the first: an ssh key may be `/keys/dat`.
fn command_dat(c: &[String]) -> Option<usize> {
    let rpc = c.windows(2).position(|p| p[0] == "worker" && p[1] == "rpc")?;
    (0..rpc).rev().find(|&i| Path::new(&c[i]).file_name().is_some_and(|f| f == "dat"))
}

impl Worker {
    pub fn check(&self, name: &str) -> Result<()> {
        // Names become data/workers/<name> on this machine.
        anyhow::ensure!(crate::worker::ops::valid_id(name), "worker name {name:?}: use letters, digits, `-` and `_`");
        anyhow::ensure!(name != crate::host::LOCAL, "worker name \"local\" is reserved for this machine: rename the worker (and any run_on that names it)");
        if let Some(p) = &self.paired {
            anyhow::ensure!(self.ssh.is_none() && self.command.is_none(), "`paired` workers take no `ssh` or `command`: pairing replaced them");
            anyhow::ensure!(p.key_bytes().is_some(), "`paired.key` must be a 32-byte key (base64)");
            match (&p.relay, &p.room) {
                (Some(u), Some(r)) => {
                    dat_remote::endpoint::check_relay_url(u).map_err(|e| anyhow::anyhow!("`paired.relay`: {e}"))?;
                    anyhow::ensure!(dat_remote::endpoint::valid_room(r), "`paired.room` is not a relay room");
                }
                (None, None) => {}
                _ => anyhow::bail!("`paired.relay` and `paired.room` come together"),
            }
            anyhow::ensure!(p.relay.is_some() || p.direct.is_some(), "`paired` needs a relay or a direct address");
            if let Some(d) = &p.direct {
                anyhow::ensure!(!d.is_empty() && !d.chars().any(|c| c.is_whitespace() || c.is_control()), "`paired.direct` must be host:port");
            }
            // The root comes from the worker's pairing reply and never reaches a shell.
            anyhow::ensure!(self.root.starts_with('/') && !self.root.chars().any(char::is_control), "`root` must be absolute: {:?}", self.root);
        } else {
            if let Some(s) = &self.ssh {
                parse_ssh(s)?;
            }
            match &self.command {
                Some(c) => anyhow::ensure!(c.first().is_some_and(|p| !p.is_empty()), "`command` must not be empty"),
                None => anyhow::ensure!(self.ssh.is_some(), "set `ssh: user@host[:port]`"),
            }
            // The root goes through the worker's login shell (ssh), so it stays shell-safe.
            let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~');
            anyhow::ensure!(
                (self.root.starts_with('/') || self.root.starts_with("~/")) && self.root.chars().all(safe) && !self.root.split('/').any(|c| c == "..")
                    // At least one real directory: never the worker's home or `/` itself.
                    && self.root.split('/').skip(1).any(|c| !c.is_empty() && c != "."),
                "`root` must be a directory below `/` or `~/`, without spaces or shell characters: {:?}", self.root
            );
        }
        anyhow::ensure!(self.jobs >= 1, "`jobs` must be at least 1");
        Ok(())
    }

    /// `[-p <port>] user@host` for the fixes dat prints (`ssh-copy-id …`); `None` for `command:`.
    pub fn ssh_args(&self) -> Option<String> {
        if self.command.is_some() || self.paired.is_some() {
            return None;
        }
        let (target, port) = parse_ssh(self.ssh.as_deref()?).ok()?;
        Some(match port {
            Some(p) => format!("-p {p} {target}"),
            None => target,
        })
    }

    /// The `dat` the transport runs on the worker: `dat` over ssh, a `command:`'s own otherwise.
    pub fn worker_dat(&self) -> Option<String> {
        self.paired.is_none().then_some(())?;
        match &self.command {
            None => Some("dat".into()),
            Some(c) => command_dat(c).map(|i| c[i].clone()),
        }
    }

    /// argv that runs `script` in a shell where the transport runs `dat` (setup, spec §9): ssh
    /// with the transport's options, or a `command:`'s part before its `dat … worker rpc`. ssh
    /// hands the remote login shell one string, which may be fish or another non-POSIX shell,
    /// so an ssh prefix gets `sh -c <script>`, the script quoted for both (`login_quote`); no
    /// prefix runs `sh -c` on this machine (loopback); any other prefix runs `sh -c` through
    /// it, as argv. `None` when a `command:` has no such `dat`.
    pub fn shell_argv(&self, script: &str) -> Option<Vec<String>> {
        self.paired.is_none().then_some(())?;
        let remote = || format!("sh -c {}", login_quote(script));
        let Some(c) = &self.command else {
            let (target, port) = parse_ssh(self.ssh.as_deref()?).ok()?;
            let mut a: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"].map(String::from).to_vec();
            if let Some(p) = port {
                a.extend(["-p".into(), p.to_string()]);
            }
            a.extend(["--".into(), target, remote()]);
            return Some(a);
        };
        let mut a = c[..command_dat(c)?].to_vec();
        match a.first() {
            Some(p) if Path::new(p).file_name().is_some_and(|f| f == "ssh") => a.push(remote()),
            _ => a.extend(["sh".into(), "-c".into(), script.into()]),
        }
        Some(a)
    }

    /// The transport (spec §4.1): ssh to `dat worker rpc` on the worker, or `command`.
    pub fn transport_argv(&self) -> Vec<String> {
        if let Some(c) = &self.command {
            return c.clone();
        }
        let (target, port) = parse_ssh(self.ssh.as_deref().unwrap_or_default()).unwrap_or_default();
        let mut a: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=2"]
            .map(String::from).to_vec();
        if let Some(p) = port {
            a.extend(["-p".into(), p.to_string()]);
        }
        // `--`: the destination is never read as an option.
        a.extend(["--".into(), target, "dat".into(), "worker".into(), "rpc".into(), "--root".into(), self.root.clone()]);
        a
    }

    /// This entry as the YAML a save writes: only the fields that are set, `jobs` always.
    pub fn to_yaml(&self) -> Value {
        let mut m = serde_yaml::Mapping::new();
        if let Some(s) = &self.ssh {
            m.insert("ssh".into(), s.as_str().into());
        }
        m.insert("root".into(), self.root.as_str().into());
        m.insert("jobs".into(), Value::Number(serde_yaml::Number::from(self.jobs as u64)));
        if self.drain {
            m.insert("drain".into(), true.into());
        }
        if let Some(c) = &self.command {
            m.insert("command".into(), Value::Sequence(c.iter().map(|a| a.as_str().into()).collect()));
        }
        if let Some(p) = &self.paired {
            m.insert("paired".into(), serde_yaml::to_value(p).unwrap_or(Value::Null));
        }
        Value::Mapping(m)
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
    /// Overrides the profile's `run_on` for this repository; only in config/local/<profile>/repos.yaml.
    #[serde(default)]
    pub run_on: Option<String>,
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
    /// Risk-tier settings for `local_review` (ADR 0018, 0035): `sensitive_paths`,
    /// `max_file_lines`, `max_nesting`. A repo may add must-read paths, never remove rules.
    #[serde(default)]
    pub review_tiers: crate::tiers::Rules,
    #[serde(default)]
    pub egress: Vec<String>,
    /// `name=ip` entries for the gate container's /etc/hosts: it has no DNS, only the proxy resolves.
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Gates run in a Sysbox box (stack.rs) instead of `image`.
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

/// Makes dat the managed checkout's only credential helper.
fn set_helper(checkout: &Path, helper: &str) -> Result<()> {
    for args in [["config", "--local", "--replace-all", "credential.helper", ""], ["config", "--local", "--add", "credential.helper", helper]] {
        let configured = std::process::Command::new("git").arg("-C").arg(checkout).args(args).output()?;
        anyhow::ensure!(configured.status.success(), "could not configure managed repository authentication");
    }
    Ok(())
}

/// Remotes a first clone tries, in order: SSH with the user's keys, then HTTPS with the
/// managed token's credential helper when there is one. An API token may lack Git scopes, and
/// SSH needs nothing from dat.
fn clone_attempts(host: &str, path: &str, helper: Option<String>) -> Vec<(String, Option<String>)> {
    let mut attempts = vec![(format!("git@{host}:{path}.git"), None)];
    if let Some(helper) = helper { attempts.push((format!("https://{host}/{path}.git"), Some(helper))); }
    attempts
}

/// Git's own reason for a failed clone: its `fatal:`/`error:` lines, else its last line.
fn clone_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let reasons: Vec<&str> = lines.iter().copied().filter(|l| l.starts_with("fatal:") || l.starts_with("error:")).collect();
    if !reasons.is_empty() { reasons.join(" ") } else { lines.last().copied().unwrap_or("git failed").to_string() }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_repo_without_layout_gets_the_default_dirs() {
        let r: super::Repo = serde_yaml::from_str("vcs: local").unwrap();
        assert_eq!(r.expand("{src}|{tests}"), "src|tests");
    }

    /// ADR 0022: the light routes' bounds default, one may be set alone, `full` has none.
    #[test]
    fn route_bounds_default_and_override_one_field() {
        use crate::workflow::Route;
        assert_eq!(super::Routes::default().bounds(Route::Quick), Some((40, 2)));
        let r: super::Routes = serde_yaml::from_str("forbid: [full]\nstandard: {max_diff_lines: 500}\n").unwrap();
        assert_eq!((r.bounds(Route::Standard), r.bounds(Route::Full), r.forbid), (Some((500, 3)), None, vec![Route::Full]));
        assert!(serde_yaml::from_str::<super::Routes>("quick: {max_lines: 5}\n").is_err(), "a typo is refused");
    }

    /// Glob layouts spec §3: a value is a glob when it holds `*`, `?` or `[`; only `tests` may
    /// be one, and then `src` is '.'.
    #[test]
    fn glob_layouts_are_detected_and_checked() {
        let layout = |src: &str, tests: &str| super::Layout { src: src.into(), tests: tests.into() };
        for g in ["**/*_test.go", "src/?.spec.ts", "t[0-9]/x"] { assert!(super::is_glob(g), "{g}"); }
        for d in ["tests", "backend/tests", "."] { assert!(!super::is_glob(d), "{d}"); }
        assert_eq!(layout(".", "**/*_test.go").tests_glob(), Some("**/*_test.go"));
        assert_eq!(layout("src", "tests").tests_glob(), None);
        for ok in [layout("src", "tests"), layout(".", "tests"), layout(".", "**/*_test.go"), layout(".", "**/*.test.ts")] {
            ok.check().unwrap();
        }
        for (bad, why) in [(layout("src/*", "tests"), "'.'"), (layout("src", "**/*_test.go"), "'.'"),
            (layout("**/*.go", "**/*_test.go"), "'.'"), (layout(".", "/abs/*_test.go"), "relative"),
            (layout(".", "../*_test.go"), "relative"), (layout(".", "a:b/*_test.go"), "relative"), (layout(".", "x/*,x"), "relative")] {
            let e = bad.check().unwrap_err().to_string();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
        // Grill round 1, J: `*` doesn't cross `/` in a pathspec glob: one without `/` would only
        // match the root. Refused, with the glob that means "anywhere".
        let e = layout(".", "*.test.ts").check().unwrap_err().to_string();
        assert!(e.contains("**/*.test.ts"), "{e}");
        // Grill round 1, K: a directory layout with `?` or `[` in a name loads as before.
        for dirs in [layout("app", "spec[1]"), layout("src?", "tests"), layout("[x]", "t")] {
            dirs.check().unwrap();
            assert_eq!(dirs.tests_glob(), None, "{dirs:?}");
        }
        assert_eq!(layout(".", "spec[1]/x").tests_glob(), Some("spec[1]/x"), "with src '.' it is a glob");
        let tmp = tempfile::tempdir().unwrap();
        test_bundle(tmp.path(), "{}\n", "go: {vcs: local, layout: {src: pkg, tests: '**/*_test.go'}}\n");
        let e = format!("{:#}", load(tmp.path(), "t").unwrap_err());
        assert!(e.contains("repository go") && e.contains("layout"), "{e}");
    }

    /// Glob layouts spec §3–4: role paths expand to typed paths; the test author's `{src}` is
    /// normalised to `mode: ro` with the tests writable; `{tests}/qa` is the top-level `qa`.
    #[test]
    fn workspace_paths_expand_on_a_glob_layout() {
        use crate::config::{Workspace, WsPath};
        let ws = |mode: &str, ro: &[&str], w: &[&str]| Workspace { mode: mode.into(),
            readonly: ro.iter().map(|s| WsPath::from(*s)).collect(), writable: w.iter().map(|s| WsPath::from(*s)).collect() };
        let go: super::Repo = serde_yaml::from_str("vcs: local\nlayout: {src: '.', tests: '**/*_test.go'}").unwrap();
        let g = || WsPath::Glob("**/*_test.go".into());
        let implementer = go.workspace(&ws("rw", &["{tests}"], &[])).unwrap();
        assert_eq!((implementer.mode.as_str(), implementer.readonly, implementer.writable), ("rw", vec![g()], vec![]));
        let author = go.workspace(&ws("rw", &["{src}"], &[])).unwrap();
        assert_eq!((author.mode.as_str(), author.readonly, author.writable), ("ro", vec![], vec![g()]));
        let qa = go.workspace(&ws("ro", &[], &["{tests}/qa"])).unwrap();
        assert_eq!((qa.mode.as_str(), qa.writable), ("ro", vec![WsPath::Dir("qa".into())]));
        assert_eq!(go.expand_path(&"{src}".into()).unwrap(), WsPath::AllBut("**/*_test.go".into()));
        assert_eq!(go.expand_path(&"docs".into()).unwrap(), WsPath::Dir("docs".into()));
        for (bad, why) in [(ws("rw", &["{tests}/fixtures"], &[]), "can't be built"), (ws("rw", &["{src}/x"], &[]), "can't be built"),
            (ws("rw", &["{src}", "docs"], &[]), "only path"), (ws("ro", &[], &["{src}"]), "glob may only"),
            (ws("ro", &["{tests}"], &[]), "glob may only"), (ws("rw", &[], &["{tests}"]), "glob may only")] {
            let e = go.workspace(&bad).unwrap_err().to_string();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
        assert!(go.expand_path(&WsPath::Glob("x*".into())).is_err(), "globs come only from the layout");
        // Directory layouts: as today, textual.
        let dirs: super::Repo = serde_yaml::from_str("vcs: local\nlayout: {src: app, tests: spec}").unwrap();
        let w = dirs.workspace(&ws("ro", &[], &["{tests}/qa"])).unwrap();
        assert_eq!(w.writable, vec![WsPath::Dir("spec/qa".into())]);
        assert_eq!(dirs.workspace(&ws("rw", &["{src}"], &[])).unwrap().readonly, vec![WsPath::Dir("app".into())]);
        // Load time: a role path a glob layout can't build names the repo and the role.
        let tmp = tempfile::tempdir().unwrap();
        test_bundle(tmp.path(), "{}\n", "go: {vcs: local, layout: {src: '.', tests: '**/*_test.go'}}\ncalc: {vcs: local}\n");
        let p = load(tmp.path(), "t").unwrap();
        let agent = |w: Workspace| crate::config::Agent { workspace: w, ..crate::config::test_agent("r") };
        super::check_layouts(&p, &[("implementer".to_string(), agent(ws("rw", &["{tests}"], &[])))].into()).unwrap();
        let e = format!("{:#}", super::check_layouts(&p, &[("qa2".to_string(), agent(ws("ro", &[], &["{tests}/fixtures"])))].into()).unwrap_err());
        assert!(e.contains("repository go") && e.contains("role qa2"), "{e}");
    }

    #[test]
    fn run_on_is_personal_and_names_a_machine() {
        use crate::host::Host;
        let tmp = tempfile::tempdir().unwrap();
        let workers = "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n  lab: {ssh: mrc@lab.lan, root: ~/w}\n";
        test_bundle(tmp.path(), &format!("{workers}run_on: desk\n"), "aym: {vcs: local}\ncalc: {vcs: local}\n");
        let local_repos = tmp.path().join("config/local/t/repos.yaml");
        std::fs::write(&local_repos, "aym: {run_on: lab}\n").unwrap();
        let p = load(tmp.path(), "t").unwrap();
        assert_eq!(p.default_host(Some("aym")), (Host::Worker("lab".into()), "repo default"));
        assert_eq!(p.default_host(Some("calc")), (Host::Worker("desk".into()), "profile default"));
        assert_eq!(p.default_host(None), (Host::Worker("desk".into()), "profile default"));
        std::fs::write(&local_repos, "aym: {run_on: local}\n").unwrap();
        assert_eq!(load(tmp.path(), "t").unwrap().default_host(Some("aym")), (Host::Local, "repo default"));

        // The team layers never name machines.
        let team = tmp.path().join("profiles/t/profile.yaml");
        std::fs::write(&team, "run_on: desk\n").unwrap();
        let e = load(tmp.path(), "t").unwrap_err().to_string();
        assert!(e.contains("profiles/t/profile.yaml: run_on belongs in config/local/t/profile.yaml"), "{e}");
        std::fs::remove_file(&team).unwrap();
        let team_repos = tmp.path().join("profiles/t/repos.yaml");
        std::fs::write(&team_repos, "aym: {vcs: local, run_on: desk}\ncalc: {vcs: local}\n").unwrap();
        let e = load(tmp.path(), "t").unwrap_err().to_string();
        assert!(e.contains("profiles/t/repos.yaml: aym.run_on belongs in config/local/t/repos.yaml"), "{e}");
        std::fs::write(&team_repos, "aym: {vcs: local, token_secret: REPO_AYM_TOKEN}\ncalc: {vcs: local}\n").unwrap();
        let e = load(tmp.path(), "t").unwrap_err().to_string();
        assert!(e.contains("aym.token_secret belongs in config/local/t/repos.yaml"), "a repo's own token is personal: {e}");
        std::fs::write(&team_repos, "aym: {vcs: local}\ncalc: {vcs: local}\n").unwrap();

        // Only `local` or a configured worker.
        std::fs::write(&local_repos, "aym: {run_on: gone}\n").unwrap();
        let e = format!("{:#}", load(tmp.path(), "t").unwrap_err());
        assert!(e.contains("repository aym") && e.contains("run_on gone") && e.contains("`local`, desk, lab"), "{e}");

        // Nothing set: this machine.
        std::fs::write(&local_repos, "{}\n").unwrap();
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"), workers).unwrap();
        assert_eq!(load(tmp.path(), "t").unwrap().default_host(Some("aym")), (Host::Local, "profile default"));
    }

    use super::*;

    /// A managed clone made before the repo had its own token: its helper gets `--repo`, so Git
    /// asks dat for this repo's token, not the connection's.
    #[tokio::test]
    async fn an_old_clone_asks_for_the_repos_own_token() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("data/repos/github/o/web.git");
        let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).output().unwrap().status.success());
        git(&["init", "-q", "--bare", source.to_str().unwrap()]);
        git(&["-C", source.to_str().unwrap(), "config", "--add", "credential.helper", "!'dat' git-credential --provider 'github' --host 'github.com'"]);
        std::fs::write(tmp.path().join(".env"), "REPO_WEB_TOKEN=own\n").unwrap();
        let repo: Repo = serde_yaml::from_str(&format!("{{vcs: github, project: o/web, source: {}, token_secret: REPO_WEB_TOKEN}}", source.display())).unwrap();
        repo.ensure_source(tmp.path(), "web").await.unwrap();
        let out = std::process::Command::new("git").args(["-C", source.to_str().unwrap(), "config", "--get-all", "credential.helper"]).output().unwrap();
        let helpers = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(helpers.lines().last().unwrap().ends_with("--repo 'web'"), "{helpers}");
    }

    #[test]
    fn clone_tries_ssh_before_the_managed_token() {
        assert_eq!(clone_attempts("gitlab.example", "g/r", None), [("git@gitlab.example:g/r.git".to_string(), None)]);
        assert_eq!(clone_attempts("gitlab.example", "g/r", Some("!h".into())), [
            ("git@gitlab.example:g/r.git".to_string(), None),
            ("https://gitlab.example/g/r.git".to_string(), Some("!h".to_string())),
        ]);
    }

    #[test]
    fn clone_error_keeps_gits_reason() {
        assert_eq!(clone_error(b"Cloning into bare repository 'x'...\nfatal: Authentication failed for 'https://h/r.git/'\n"),
            "fatal: Authentication failed for 'https://h/r.git/'");
        assert_eq!(clone_error(b"Cloning...\nPermission denied (publickey).\n"), "Permission denied (publickey).");
        assert_eq!(clone_error(b""), "git failed");
    }

    #[test]
    fn home_is_first_and_the_passwd_home_follows_when_it_differs() {
        let (u, x) = (PathBuf::from("/home/u"), PathBuf::from("/tmp/x"));
        assert_eq!(homes_of(Some("/tmp/x".into()), Some(u.clone())), [x.clone(), u.clone()]);
        assert_eq!(homes_of(Some("/home/u".into()), Some(u.clone())), [u.clone()]);
        assert_eq!(homes_of(Some("".into()), Some(u.clone())), [u.clone()]);
        assert_eq!(homes_of(None, Some(u.clone())), [u]);
        assert_eq!(homes_of(Some("/tmp/x".into()), None), [x]);
        assert!(homes_of(None, None).is_empty());
    }

    #[test]
    fn the_passwd_home_is_the_users_entry() {
        let pw = "root:x:0:0:root:/root:/bin/bash\nu:x:1000:1000:U:/home/u:/bin/bash\nodd:x:1001:1001::rel:/bin/sh\n";
        assert_eq!(passwd_home(pw, 1000), Some(PathBuf::from("/home/u")));
        assert_eq!(passwd_home(pw, 0), Some(PathBuf::from("/root")));
        assert_eq!(passwd_home(pw, 1001), None);
        assert_eq!(passwd_home(pw, 7), None);
    }

    #[test]
    fn agent_terminal_dirs_are_absolute_or_under_home_and_a_bad_one_is_skipped() {
        let r: Remote = serde_yaml::from_str("agent_terminal_dirs: [~/p/aym, p/typo, /srv/x]").unwrap();
        let home = Path::new("/home/u");
        let (dirs, bad) = r.agent_dirs(Some(home));
        assert_eq!(dirs, [PathBuf::from("/home/u/p/aym"), PathBuf::from("/srv/x")]);
        assert_eq!(bad.len(), 1);
        assert!(bad[0].contains("\"p/typo\"") && bad[0].contains("not absolute"), "{bad:?}");
        let (dirs, bad) = r.agent_dirs(None);
        assert_eq!(dirs, [PathBuf::from("/srv/x")]);
        assert!(bad[0].contains("~/p/aym") && bad[0].contains("home folder is unknown"), "{bad:?}");
        assert_eq!(Remote::default().agent_dirs(None), (vec![], vec![]));
        let dots: Remote = serde_yaml::from_str("agent_terminal_dirs: [/srv/p/src/.., /srv/p, ~/./x]").unwrap();
        let (dirs, bad) = dots.agent_dirs(Some(home));
        assert_eq!(dirs, [PathBuf::from("/srv/p")]);
        assert_eq!(bad.len(), 2, "{bad:?}");
        assert!(bad[0].contains("/srv/p/src/..") && bad[0].contains("`.` or `..`"), "{bad:?}");
    }

    #[test]
    fn setup_runs_shell_commands_where_the_transport_goes() {
        let w: Worker = serde_yaml::from_str("{ssh: 'mrc@desk:2222', root: ~/w}").unwrap();
        // ssh hands the login shell (maybe fish) one string: it runs `sh -c <script>`.
        assert_eq!(w.shell_argv("uname -m").unwrap(), ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-p", "2222", "--", "mrc@desk", "sh -c 'uname -m'"]);
        assert_eq!(w.worker_dat().as_deref(), Some("dat"));
        let poc: Worker = serde_yaml::from_str("{root: /tmp/w, command: [ssh, -i, /k, -p, '2222', --, u@h, dat, --root, /tmp/w, worker, rpc]}").unwrap();
        assert_eq!(poc.shell_argv("true").unwrap(), ["ssh", "-i", "/k", "-p", "2222", "--", "u@h", "sh -c 'true'"]);
        assert_eq!(poc.worker_dat().as_deref(), Some("dat"));
        let lo: Worker = serde_yaml::from_str("{root: /tmp/w, command: [/x/target/debug/dat, worker, rpc, --root, /tmp/w]}").unwrap();
        assert_eq!(lo.shell_argv("true").unwrap(), ["sh", "-c", "true"]);
        assert_eq!(lo.worker_dat().as_deref(), Some("/x/target/debug/dat"));
        let dx: Worker = serde_yaml::from_str("{root: /w, command: [docker, exec, -i, box, dat, worker, rpc, --root, /w]}").unwrap();
        assert_eq!(dx.shell_argv("true").unwrap(), ["docker", "exec", "-i", "box", "sh", "-c", "true"]);
        let key: Worker = serde_yaml::from_str("{root: /w, command: [ssh, -i, /keys/dat, u@h, dat, worker, rpc, --root, /w]}").unwrap();
        assert_eq!(key.shell_argv("true").unwrap(), ["ssh", "-i", "/keys/dat", "u@h", "sh -c 'true'"]);
        assert_eq!(key.worker_dat().as_deref(), Some("dat"));
        let odd: Worker = serde_yaml::from_str("{root: /w, command: [nc, host, '9000']}").unwrap();
        assert!(odd.shell_argv("true").is_none() && odd.worker_dat().is_none());
    }

    #[test]
    fn a_login_shell_hands_the_script_to_sh_unchanged() {
        let script = r#"printf '%s|' ~/w "a'b" 'c\d' "$HOME" \e; echo"#;
        let w: Worker = serde_yaml::from_str("{ssh: u@h, root: ~/w}").unwrap();
        let remote = w.shell_argv(script).unwrap().pop().unwrap();
        assert!(remote.starts_with("sh -c '"), "{remote}");
        // The login shell reads the string, then the inner sh expands `~` and `$HOME`.
        let run = |login: &str| std::process::Command::new(login).arg("-c").arg(&remote).env("HOME", "/h").output();
        let out = run("sh").unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "/h/w|a'b|c\\d|/h|e|\n", "{}", String::from_utf8_lossy(&out.stderr));
        if let Ok(fish) = run("fish") {
            assert_eq!(String::from_utf8_lossy(&fish.stdout), "/h/w|a'b|c\\d|/h|e|\n", "fish: {}", String::from_utf8_lossy(&fish.stderr));
        }
    }

    #[test]
    fn remote_settings_are_personal() {
        let tmp = tempfile::tempdir().unwrap();
        test_bundle(tmp.path(), "{}\n", "{}\n");
        let entry = "remote: {listen: [x]}\n";
        std::fs::write(tmp.path().join("profiles/t/profile.yaml"), entry).unwrap();
        let e = load(tmp.path(), "t").unwrap_err().to_string();
        assert!(e.contains("remote belongs in config/local/t/profile.yaml"), "{e}");
        std::fs::remove_file(tmp.path().join("profiles/t/profile.yaml")).unwrap();
        let default = tmp.path().join("profiles/default/profile.yaml");
        let base = std::fs::read_to_string(&default).unwrap();
        std::fs::write(&default, format!("{base}{entry}")).unwrap();
        let e = load(tmp.path(), "t").unwrap_err().to_string();
        assert!(e.contains("profiles/default/profile.yaml: remote belongs in config/local/t/profile.yaml"), "{e}");
        std::fs::write(&default, base).unwrap();
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"), entry).unwrap();
        let p = load(tmp.path(), "t").unwrap();
        assert_eq!(p.remote.listen, vec!["x".to_string()]);
        assert_eq!(p.remote.max_terminals, 8);
    }

    #[test]
    fn workers_belong_in_the_local_layer() {
        let tmp = tempfile::tempdir().unwrap();
        test_bundle(tmp.path(), "{}\n", "{}\n");
        let entry = "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n";
        std::fs::write(tmp.path().join("profiles/t/profile.yaml"), entry).unwrap();
        let e = load(tmp.path(), "t").unwrap_err().to_string();
        assert!(e.contains("workers belong in config/local/t/profile.yaml"), "{e}");
        std::fs::remove_file(tmp.path().join("profiles/t/profile.yaml")).unwrap();
        let default = tmp.path().join("profiles/default/profile.yaml");
        let base = std::fs::read_to_string(&default).unwrap();
        std::fs::write(&default, format!("{base}{entry}")).unwrap();
        let e = load(tmp.path(), "t").unwrap_err().to_string();
        assert!(e.contains("profiles/default/profile.yaml: workers belong in config/local/t/profile.yaml"), "{e}");
        std::fs::write(&default, base).unwrap();
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"), entry).unwrap();
        let p = load(tmp.path(), "t").unwrap();
        assert_eq!(p.workers["desk"].jobs, 3);
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"), "workers:\n  desk: {ssh: nohost, root: ~/w}\n").unwrap();
        let e = format!("{:#}", load(tmp.path(), "t").unwrap_err());
        assert!(e.contains("workers.desk") && e.contains("user@host"), "{e}");
    }

    #[test]
    fn worker_validation_cases_shared_with_the_app() {
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("../tests/fixtures/workers/cases.json")).unwrap();
        assert!(cases.len() > 30);
        for c in cases {
            let w: Worker = serde_json::from_value(c["worker"].clone()).unwrap();
            let got = w.check(c["name"].as_str().unwrap());
            match c["error"].as_str() {
                None => assert!(got.is_ok(), "{c}: {got:?}"),
                Some(want) => assert!(got.as_ref().is_err_and(|e| e.to_string().contains(want)), "{c}: {got:?}"),
            }
        }
    }

    #[test]
    fn a_paired_worker_has_no_shell_and_serializes_its_pin() {
        let w: Worker = serde_yaml::from_str(
            "{root: /home/o/dat-worker, paired: {key: AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=, relay: 'wss://relay.example', room: AAAAAAAAAAAAAAAAAAAAAA}}").unwrap();
        w.check("desk").unwrap();
        assert_eq!((w.shell_argv("true"), w.worker_dat(), w.ssh_args()), (None, None, None));
        assert_eq!(w.paired.as_ref().unwrap().key_bytes(), Some([1u8; 32]));
        let eps = w.paired.as_ref().unwrap().endpoints();
        assert_eq!((eps.direct, eps.relay), (None, Some(("wss://relay.example".into(), "AAAAAAAAAAAAAAAAAAAAAA".into()))));
        let back: Worker = serde_yaml::from_value(w.to_yaml()).unwrap();
        assert_eq!(back, w);
        assert!(serde_yaml::from_str::<Worker>("{root: /w, paired: {key: x, extra: 1}}").is_err(), "deny_unknown_fields");
    }

    #[test]
    fn workers_serialize_only_what_is_set() {
        let w: Worker = serde_yaml::from_str("{ssh: mrc@desk.lan, root: ~/w}").unwrap();
        let back: Worker = serde_yaml::from_value(w.to_yaml()).unwrap();
        assert_eq!(back, w);
        let text = serde_yaml::to_string(&w.to_yaml()).unwrap();
        assert!(text.contains("jobs: 3") && !text.contains("drain") && !text.contains("command"), "{text}");
        let c: Worker = serde_yaml::from_str("{root: /w, drain: true, command: [dat, worker, rpc]}").unwrap();
        assert_eq!(serde_yaml::from_value::<Worker>(c.to_yaml()).unwrap(), c);
    }

    #[test]
    fn worker_entries_validate() {
        let w = |yaml: &str| serde_yaml::from_str::<Worker>(yaml).unwrap();
        assert!(w("{ssh: mrc@desk-pc.lan, root: ~/dat-worker}").check("desk-pc").is_ok());
        assert!(w("{ssh: mrc@10.0.0.5:2222, root: /srv/dat, jobs: 1}").check("lab").is_ok());
        assert!(w("{root: /tmp/w, command: [dat, worker, rpc, --root, /tmp/w]}").check("loop").is_ok());
        let bad = |yaml: &str, name: &str| w(yaml).check(name).unwrap_err().to_string();
        assert!(bad("{ssh: mrc@desk, root: ~/w}", "a b").contains("worker name"));
        // Names become data/workers/<name>: no dots, no separators.
        assert!(bad("{ssh: mrc@desk, root: ~/w}", "..").contains("worker name"));
        assert!(bad("{ssh: mrc@desk, root: ~/w}", "a/b").contains("worker name"));
        assert!(bad("{root: ~/w}", "x").contains("ssh"));
        assert!(bad("{ssh: desk, root: ~/w}", "x").contains("user@host"));
        assert!(bad("{ssh: 'mrc@desk:99999', root: ~/w}", "x").contains("port"));
        assert!(bad("{ssh: mrc@-oProxyCommand=x, root: ~/w}", "x").contains("user@host"));
        assert!(bad("{ssh: '-oProxyCommand=x@desk', root: ~/w}", "x").contains("user@host"));
        assert!(bad("{ssh: '', root: ~/w}", "x").contains("user@host"));
        assert!(bad("{ssh: 'mrc@desk pc', root: ~/w}", "x").contains("user@host"));
        assert!(bad("{ssh: \"mrc@desk\\npc\", root: ~/w}", "x").contains("user@host"));
        assert!(bad("{ssh: mrc@desk, root: dat}", "x").contains("root"));
        assert!(bad("{ssh: mrc@desk, root: '~/my dat'}", "x").contains("root"));
        assert!(bad("{ssh: mrc@desk, root: \"/w\\nx\"}", "x").contains("root"));
        // The worker's home or filesystem root is never the dat root.
        for root in ["/", "~/", "//", "~//", "/./", "~/."] {
            assert!(bad(&format!("{{ssh: mrc@desk, root: '{root}'}}"), "x").contains("root"), "{root}");
        }
        assert!(w("{ssh: mrc@desk, root: /w/}").check("x").is_ok());
        assert!(bad("{ssh: mrc@desk, root: ~/w, jobs: 0}", "x").contains("jobs"));
        assert!(bad("{root: /w, command: []}", "x").contains("command"));
        assert!(serde_yaml::from_str::<Worker>("{ssh: a@b, root: /w, typo: 1}").is_err());
    }

    #[test]
    fn ssh_is_the_default_transport() {
        let w: Worker = serde_yaml::from_str("{ssh: 'mrc@desk-pc.lan:2222', root: ~/dat-worker}").unwrap();
        assert_eq!(w.transport_argv().join(" "),
            "ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=10 -o ServerAliveCountMax=2 -p 2222 -- mrc@desk-pc.lan dat worker rpc --root ~/dat-worker");
        let w: Worker = serde_yaml::from_str("{root: /tmp/w, command: [/bin/dat, worker, rpc, --root, /tmp/w]}").unwrap();
        assert_eq!(w.transport_argv(), ["/bin/dat", "worker", "rpc", "--root", "/tmp/w"]);
    }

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

    fn stack_repo(extra: &str) -> Repo {
        serde_yaml::from_str(&format!("vcs: gitlab\nstack:\n  service: app\n{extra}")).unwrap()
    }

    #[test]
    fn stack_files_take_path_from_entries() {
        let r = stack_repo("  compose: c.yml\n  files: [.env.local, {path: .env.box, from: ~/x}]\n");
        r.check_stack().unwrap();
        let s = r.stack.unwrap();
        assert_eq!(s.patterns(), [".env.local", ".env.box"]);
        let m = s.mapped();
        assert_eq!(m.len(), 1);
        assert!(m[0].1.starts_with(std::env::var("HOME").unwrap()));
    }

    #[test]
    fn agent_shell_needs_compose() {
        let e = stack_repo("  dockerfile: D\n  agent_shell: true\n").check_stack().unwrap_err().to_string();
        assert!(e.contains("agent_shell needs `compose`"), "{e}");
        stack_repo("  compose: c.yml\n  agent_shell: true\n").check_stack().unwrap();
    }

    #[test]
    fn mapped_path_has_no_glob() {
        let e = stack_repo("  compose: c.yml\n  files: [{path: 'a/*.env', from: x}]\n").check_stack().unwrap_err().to_string();
        assert!(e.contains("no globs"), "{e}");
    }

    #[test]
    fn from_file_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("s");
        std::fs::write(&f, "x").unwrap();
        let mode = |m| std::fs::set_permissions(&f, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o644);
        assert!(check_from_file(&f).unwrap_err().to_string().contains("mode 0600 or 0400"));
        mode(0o600);
        check_from_file(&f).unwrap();
        mode(0o400);
        check_from_file(&f).unwrap();
        assert!(check_from_file(d.path()).is_err());
        // Grill X-10: private but unreadable for dat, so never redacted.
        for m in [0o200, 0o000] {
            mode(m);
            assert!(check_from_file(&f).is_err(), "{m:o}");
        }
        mode(0o600);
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
        assert!(plain.registries.is_empty());
        let mode = |m: &str| serde_yaml::from_str::<Repo>(&format!("vcs: local\nstack: {{dockerfile: D, network: {m}}}")).map(|r| r.stack.unwrap().network);
        assert_eq!(mode("proxy").unwrap(), NetworkMode::Proxy);
        assert_eq!(mode("open").unwrap(), NetworkMode::Open);
        for junk in ["direct", "Open", "''", "[open]"] { assert!(mode(junk).is_err(), "{junk} accepted"); }
        serde_yaml::from_str::<Repo>("vcs: local\nstack: {compose: c.yml, service: app, cache: {app: [/root/.cache/composer]}}").unwrap().check_stack().unwrap();
        for p in ["root/.cache", "/", "/a/../etc", "/a:b", "''"] {
            let err = bad(&format!("vcs: local\nstack: {{compose: c.yml, service: app, cache: {{app: ['{p}']}}}}"));
            assert!(err.contains("cache"), "{p:?}: {err}");
        }
        assert!(bad("vcs: local\nstack: {dockerfile: D, cache: {app: [/x]}}").contains("compose"));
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

    #[test]
    fn registries_parse_and_are_checked() {
        let repo: Repo = serde_yaml::from_str("vcs: local\nregistries:\n  - {name: gh, kind: npm, url: 'https://npm.pkg.github.com', secret: NPM_GH, scope: '@acme'}\n  - {name: packagist, kind: composer, url: 'https://repo.packagist.com/acme/', secret: PACKAGIST}\n").unwrap();
        repo.check_registries().unwrap();
        assert_eq!(repo.registries[0], Registry { name: "gh".into(), kind: RegistryKind::Npm, url: "https://npm.pkg.github.com".into(),
            secret: "NPM_GH".into(), scope: Some("@acme".into()) });
        assert_eq!((repo.registries[1].kind, repo.registries[1].scope.as_deref()), (RegistryKind::Composer, None));
        let bad = |entry: &str| serde_yaml::from_str::<Repo>(&format!("vcs: local\nregistries: [{entry}]")).unwrap().check_registries().unwrap_err().to_string();
        assert!(bad("{name: Gh, kind: npm, url: 'https://a.example', secret: S}").contains("lowercase"));
        assert!(bad("{name: a, kind: npm, url: 'http://a.example', secret: S}").contains("https://"));
        assert!(bad("{name: a, kind: npm, url: 'https://u:p@a.example', secret: S}").contains("without credentials"));
        assert!(bad("{name: a, kind: npm, url: 'https://a.example', secret: ''}").contains("secret"));
        assert!(bad("{name: a, kind: npm, url: 'https://a.example', secret: S, scope: acme}").contains("scope"));
        assert!(bad("{name: a, kind: composer, url: 'https://a.example', secret: S, scope: '@a'}").contains("scope"));
        assert!(bad("{name: a, kind: npm, url: 'https://a.example', secret: S}, {name: a, kind: npm, url: 'https://b.example', secret: T}").contains("twice"));
        assert!(serde_yaml::from_str::<Repo>("vcs: local\nregistries: [{name: a, kind: cargo, url: 'https://a.example', secret: S}]").is_err());
        assert!(serde_yaml::from_str::<Repo>("vcs: local\nregistries: [{name: a, kind: npm, url: 'https://a.example', secret: S, token: x}]").is_err());
        let boxed: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: D}\nregistries: [{name: a, kind: npm, url: 'https://a.example', secret: S}]").unwrap();
        assert!(boxed.check_registries().unwrap_err().to_string().contains("stack"));
    }
}
