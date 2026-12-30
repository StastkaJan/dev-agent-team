//! `dat agent-term`: an interactive `claude` or `codex` for a host terminal, inside the agent
//! container instead of on the host. It gets the hardening and egress allowlist of an
//! implementer job, a dat credential (never the host's ~/.claude or ~/.codex), and the
//! terminal's folder at /work. `dat remote serve` starts it for terminals whose command starts
//! with `claude` or `codex`.

use crate::config::{self, Agent, Credential};
use crate::runner::{self, ContainerCleanup};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The role whose image, limits and egress an agent terminal takes: it edits code in a worktree.
const TEMPLATE: &str = "implementer";

/// Label of agent terminal containers. Not `dat.job`: a restarted serve removes those as
/// orphans, and a terminal outlives it.
const LABEL: &str = "dat.term";

/// Skips Claude Code's first-run screens in the throwaway HOME: onboarding, trusting /work and,
/// for an API key, the "use this key?" prompt.
const CLAUDE_SETUP: &str = r#"k=""; [ -n "$ANTHROPIC_API_KEY" ] && k=$(printf %s "$ANTHROPIC_API_KEY" | tail -c 20); printf '{"hasCompletedOnboarding":true,"projects":{"/work":{"hasTrustDialogAccepted":true}},"customApiKeyResponses":{"approved":["%s"],"rejected":[]}}' "$k" > "$HOME/.claude.json" || exit 122"#;

/// A ChatGPT login goes to $HOME/.codex/auth.json, never into argv (as for Codex jobs).
const CODEX_SETUP: &str = r#"if [ -n "$CODEX_AUTH_JSON" ]; then mkdir -p "$HOME/.codex" && printf %s "$CODEX_AUTH_JSON" > "$HOME/.codex/auth.json" || exit 122; fi; unset CODEX_AUTH_JSON"#;

/// The script's own exits, before the agent runs: the setup above failed, or the folder is gone.
const SETUP_FAILED: i32 = 122;
const FOLDER_GONE: i32 = 121;

/// Whether `command` runs Codex (else Claude): its first word.
pub fn is_codex_command(command: &str) -> Result<bool> {
    match command.split_whitespace().next() {
        Some("claude") => Ok(false),
        Some("codex") => Ok(true),
        _ => bail!("an agent terminal runs `claude` or `codex`, not {command:?}"),
    }
}

/// Credential and config folders under HOME: an agent terminal never gets one, nor a folder
/// holding one. Named exclusions, not a secret detector: a grant still hands over all it holds.
const PROTECTED: &[&str] = &[".ssh", ".gnupg", ".aws", ".kube", ".docker", ".claude", ".codex", ".config",
    // keyrings too: a symlink's target is protected only when named.
    ".local/share", ".local/share/keyrings", ".password-store", ".android", ".cargo", ".gradle", ".mozilla", ".pki"];

/// The credential folders, canonical: `PROTECTED` under HOME, `from_env` (`env_protected`), and
/// where the service sockets are (the user's runtime folder with an ssh agent's, docker's,
/// containerd's, podman's, X's). Not all of /run: udisks mounts other disks in /run/media.
fn protected_dirs(homes: &[PathBuf], from_env: &[PathBuf]) -> Vec<PathBuf> {
    let runtime = format!("/run/user/{}", rustix::process::getuid().as_raw());
    homes.iter().flat_map(|h| PROTECTED.iter().map(move |p| h.join(p)))
        .chain(from_env.iter().filter(|p| p.is_absolute()).cloned())
        .chain([runtime.as_str(), "/run/docker.sock", "/var/run/docker.sock", "/run/containerd", "/run/podman", "/tmp/.X11-unix"].map(PathBuf::from))
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p)).collect()
}

/// Credential folders the environment names: $XDG_CONFIG_HOME, and the folder of the ssh agent's
/// socket (OpenSSH's /tmp/ssh-XXXX, a password manager's).
fn env_protected(xdg_config: Option<&OsStr>, ssh_auth_sock: Option<&OsStr>) -> Vec<PathBuf> {
    let sock_dir = ssh_auth_sock.and_then(|s| Path::new(s).parent()).filter(|d| d.parent().is_some());
    xdg_config.map(PathBuf::from).into_iter().chain(sock_dir.map(Path::to_path_buf)).filter(|p| p.is_absolute()).collect()
}

/// What an agent terminal binds at /work: a whole dat worktree or a whole grant, never a folder
/// in one. An agent already working there could swap a subfolder for a symlink between the check
/// and docker's bind; the unit's parent is out of every agent's reach.
#[derive(Debug, PartialEq)]
pub enum Mount {
    /// Its git dir (the pin beside it, which no agent mounts) is mounted too.
    DatWorktree(PathBuf),
    Grant(PathBuf),
}

impl Mount {
    pub fn path(&self) -> &Path {
        match self {
            Mount::DatWorktree(p) | Mount::Grant(p) => p,
        }
    }
}

/// Where an agent terminal runs: `mount` at /work, starting in /work/<rel>.
#[derive(Debug, PartialEq)]
pub struct Workdir {
    pub mount: Mount,
    /// The requested folder relative to the mount; empty when it is the mount.
    pub rel: PathBuf,
}

impl Workdir {
    fn new(cwd: &Path, mount: Mount) -> Result<Workdir> {
        let m = mount.path();
        // Docker's `-v src:dst:mode` splits on these.
        anyhow::ensure!(!m.to_string_lossy().contains([':', ',']), "{} has `:` or `,`, which a Docker mount can't take", m.display());
        let rel = cwd.strip_prefix(m).context("the mount covers the folder")?.to_path_buf();
        anyhow::ensure!(rel.to_str().is_some(), "{} is not valid UTF-8", cwd.display());
        Ok(Workdir { mount, rel })
    }
}

/// The dat worktree `cwd` is in: `data/worktrees/<key>`, `data/worktrees/chat/<repo>` or a
/// writable peer's `data/worktrees/peers/<repo>/<key>` (spec §8), a folder with a `.git`. Never
/// the collections themselves: they hold every job's files and the `.gitdir` pins host git
/// trusts. Nor a read-only peer's: it belongs to the run's box.
fn dat_worktree_of(cwd: &Path, worktrees: &Path, root: &Path) -> Option<PathBuf> {
    let rel = cwd.strip_prefix(worktrees).ok()?;
    let mut parts = rel.components();
    let first = parts.next()?.as_os_str();
    let wt = if first == "chat" {
        worktrees.join("chat").join(parts.next()?.as_os_str())
    } else if first == "peers" {
        let (repo, key) = (parts.next()?.as_os_str().to_str()?, parts.next()?.as_os_str().to_str()?);
        if !writable_peer(root, repo, key) { return None; }
        worktrees.join("peers").join(repo).join(key)
    } else {
        worktrees.join(first)
    };
    std::fs::symlink_metadata(wt.join(".git")).is_ok().then_some(wt)
}

/// Run `key` has peer `repo` writable (its ctx in the dat root's database, opened read-only).
fn writable_peer(root: &Path, repo: &str, key: &str) -> bool {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(c) = rusqlite::Connection::open_with_flags(root.join("data/state.db"), flags) else { return false };
    let ctx = c.query_row("SELECT ctx FROM issues WHERE key = ?1", [key], |r| r.get::<_, String>(0));
    ctx.ok().and_then(|t| serde_json::from_str::<crate::flow::Ctx>(&t).ok())
        .is_some_and(|ctx| ctx.peers.iter().any(|p| p.repo == repo && p.state.is_some()))
}

/// Where an agent terminal may open: in one dat worktree, or in a folder of `grants` (the
/// person's `remote.agent_terminal_dirs`, and repo checkouts outside the dat root). Never a
/// folder holding the dat root (its .env has every credential) or its data, anything else inside
/// them (the worktree collections, dat's own clones), HOME or above, or a folder holding or in a
/// credential folder (`protected_dirs`). `hint` ends the refusal of a folder no grant covers.
pub fn check_cwd(cwd: &Path, root: &Path, homes: &[PathBuf], from_env: &[PathBuf], grants: &[PathBuf], hint: &str) -> Result<Workdir> {
    let cwd = std::fs::canonicalize(cwd).with_context(|| format!("folder {}", cwd.display()))?;
    anyhow::ensure!(cwd.is_dir(), "{} is not a folder", cwd.display());
    let root = std::fs::canonicalize(root).with_context(|| format!("dat root {}", root.display()))?;
    anyhow::ensure!(!root.starts_with(&cwd), "{} holds the dat root and its credentials: open the agent in a repository or worktree", cwd.display());
    // dat's own folders, also where data/ or a part of it is a symlink to another disk.
    let mut dat = vec![root.clone()];
    dat.extend(["data", "data/worktrees", "data/repos"].iter().filter_map(|d| std::fs::canonicalize(root.join(d)).ok()));
    let inside = dat.iter().any(|d| cwd.starts_with(d));
    if let Some(d) = dat.iter().find(|d| !inside && d.starts_with(&cwd)) {
        bail!("{} holds dat's data ({}): open the agent in a repository or worktree", cwd.display(), d.display());
    }
    // HOME and the passwd home, when they differ: both have credential folders.
    let mut canon_homes: Vec<PathBuf> = vec![];
    for h in homes.iter().filter_map(|h| std::fs::canonicalize(h).ok()) {
        if !canon_homes.contains(&h) {
            canon_homes.push(h);
        }
    }
    let homes = canon_homes;
    let protected = protected_dirs(&homes, from_env);
    let overlap = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    if inside {
        let worktrees = root.join("data/worktrees");
        let worktrees = std::fs::canonicalize(&worktrees).unwrap_or(worktrees);
        let wt = dat_worktree_of(&cwd, &worktrees, &root).with_context(|| format!(
            "{} is inside dat's own folder: an agent terminal opens there only in a dat worktree", cwd.display()))?;
        // A credential folder moved into it (~/.ssh a symlink to it) stays out. One holding the
        // dat root (~/.local/share holds a release install) doesn't close its worktrees.
        if let Some(p) = protected.iter().find(|p| p.starts_with(&wt) || (wt.starts_with(p) && !root.starts_with(p))) {
            bail!("{} holds or is in {}, which has credentials", wt.display(), p.display());
        }
        return Workdir::new(&cwd, Mount::DatWorktree(wt));
    }
    // Without it, neither HOME nor its credential folders can be told apart.
    if homes.is_empty() {
        bail!("{} is not a dat worktree, and your home folder is unknown (no HOME, no passwd entry): agent terminals open only in dat worktrees", cwd.display());
    }
    anyhow::ensure!(!homes.iter().any(|h| h.starts_with(&cwd)), "{} is your home folder or above it: open the agent in a project folder", cwd.display());
    if let Some(p) = protected.iter().find(|p| overlap(&cwd, p)) {
        bail!("{} holds or is in {}, which has credentials", cwd.display(), p.display());
    }
    // A grant of `/`, HOME or above, anything holding or inside dat's folders, or holding a
    // credential folder (bound whole, it would hand that over too) grants nothing.
    let usable = |g: &Path| g.parent().is_some() && !dat.iter().any(|d| overlap(g, d))
        && !homes.iter().any(|h| h.starts_with(g)) && !protected.iter().any(|p| overlap(g, p));
    // Grants by target, each with the spellings it was listed as (deduplicated, not ordered).
    let mut targets: Vec<(PathBuf, Vec<&Path>)> = vec![];
    for g in grants {
        let Ok(c) = std::fs::canonicalize(g) else { continue };
        match targets.iter_mut().find(|(t, _)| *t == c) {
            Some((_, names)) => names.push(g),
            None => targets.push((c, vec![g])),
        }
    }
    // A grant reached through another usable grant or dat's folders is ignored: some step of one
    // of its spellings resolves in there, where an agent could make it a symlink to anywhere.
    let outer = |i: usize| -> Option<String> {
        targets[i].1.iter().flat_map(|s| canonical_prefixes(s)).find_map(|at| {
            if let Some((o, _)) = targets.iter().enumerate().find(|&(j, (o, _))| j != i && usable(o) && at.starts_with(o)).map(|(_, o)| o) {
                return Some(format!("the grant {}", o.display()));
            }
            dat.iter().find(|d| at.starts_with(d)).map(|d| format!("dat's folder {}", d.display()))
        })
    };
    let mut covering = vec![];
    let mut ignored = None;
    for (i, (t, names)) in targets.iter().enumerate().filter(|(_, (t, _))| cwd.starts_with(t)) {
        match outer(i) {
            Some(o) => ignored = ignored.or(Some((names[0], o, t))),
            None => covering.push(t.clone()),
        }
    }
    // The outermost: no other grant holds its parent, so no agent can swap it for a symlink.
    if let Some(g) = covering.iter().filter(|g| usable(g)).min_by_key(|g| g.components().count()) {
        return Workdir::new(&cwd, Mount::Grant(g.clone()));
    }
    if let Some((g, o, t)) = ignored {
        bail!("{} is granted by {}, which is ignored: it is inside {o}, where an agent could make it a symlink to anywhere: remove it and grant {} by its own path",
            cwd.display(), g.display(), t.display());
    }
    if let Some(g) = covering.first() {
        bail!("{} is granted by {}, which is too broad (`/`, your home or above, it holds or is in dat's folders, or it holds a credential folder): grant the project folder", cwd.display(), g.display());
    }
    // A typo or an unmounted disk: the person thinks a folder granted that isn't.
    let missing: Vec<String> = grants.iter().filter(|g| std::fs::symlink_metadata(g).is_err()).map(|g| g.display().to_string()).collect();
    if !missing.is_empty() {
        bail!("{} is not enabled for agent terminals (granted by {}, which does not exist){hint}", cwd.display(), missing.join(", "));
    }
    bail!("{} is not enabled for agent terminals{hint}", cwd.display())
}

/// The canonical path of each successive prefix of `p` (`/a`, `/a/b`, ...), as far as they exist.
fn canonical_prefixes(p: &Path) -> Vec<PathBuf> {
    let mut at = PathBuf::new();
    p.components().map_while(|c| {
        at.push(c);
        std::fs::canonicalize(&at).ok()
    }).collect()
}

/// `docker run` arguments of an agent terminal. Pure, so the access rules are testable.
pub fn docker_args(name: &str, uid_gid: &str, token_var: &str, proxy_key: &str, template: &Agent, wd: &Workdir,
    git_dir: Option<&Path>, root_labels: &[String], codex: bool, command: &str) -> Vec<String> {
    let mut args = runner::base_args(name, uid_gid, token_var, proxy_key);
    for a in args.iter_mut().filter(|a| *a == "dat.job") {
        *a = LABEL.into();
    }
    args.extend(root_labels.iter().cloned());
    args.extend(["-it", "-e", "TERM=xterm-256color", "-e", "COLORTERM=truecolor", "-e", "DISABLE_AUTOUPDATER=1"].map(String::from));
    args.extend(["-v".into(), format!("{}:/work:rw", wd.mount.path().display())]);
    // A worktree's .git file points into its source repo: read-only at the same path, as for jobs.
    if let Some(g) = git_dir {
        args.extend(["-v".into(), format!("{}:{}:ro", g.display(), g.display())]);
    }
    let setup = if codex { CODEX_SETUP } else { CLAUDE_SETUP };
    // The shell goes to the folder, not runc's workdir: an agent may have made it a symlink since
    // the check, and the shell resolves it inside the container.
    let cd = match wd.rel.to_str() {
        Some("") | None => String::new(),
        Some(rel) => {
            let dir = crate::worker::setup::shell_quote(&format!("/work/{rel}"));
            format!("cd -- {dir} || {{ echo \"dat: \"{dir}\" is gone or not a folder\" >&2; exit {FOLDER_GONE}; }}\n")
        }
    };
    args.extend(["-w", "/work", "--entrypoint", "sh", &template.image, "-c", &format!("{setup}\n{cd}{command}")].map(String::from));
    args
}

/// The credential `pick` takes without a choice: one reserved for humans first, else the pool's.
pub(crate) fn automatic(creds: &[Credential], states: &HashMap<String, crate::db::CredState>, codex: bool) -> Option<String> {
    let human: Vec<Credential> = creds.iter().filter(|c| c.reserve_for_human).cloned().collect();
    let none = HashMap::new();
    crate::pool::select(&human, Some(codex), states, &none, None, crate::db::now())
        .or_else(|| crate::pool::select(creds, Some(codex), states, &none, None, crate::db::now()))
}

pub(crate) fn states(conn: &rusqlite::Connection, creds: &[Credential]) -> Result<HashMap<String, crate::db::CredState>> {
    creds.iter().map(|c| Ok((c.id.clone(), crate::db::cred_state(conn, &c.id)?))).collect()
}

/// The credential to run on: `chosen` (it must be of the agent's kind; a person may pick one
/// out of quota), else `automatic`.
fn pick(conn: &rusqlite::Connection, creds: &[Credential], codex: bool, chosen: Option<&str>) -> Result<Credential> {
    let kind = if codex { "Codex" } else { "Claude" };
    let id = match chosen {
        Some(id) => {
            let c = creds.iter().find(|c| c.id == id).with_context(|| format!("no enabled credential {id}; see `dat creds`"))?;
            anyhow::ensure!(c.codex == codex, "credential {id} is not a {kind} login");
            id.to_string()
        }
        None => automatic(creds, &states(conn, creds)?, codex)
            .with_context(|| format!("no usable {kind} credential; see `dat creds`"))?,
    };
    Ok(creds.iter().find(|c| c.id == id).expect("checked above").clone())
}

/// The credentials a person can pick from (`--list`), with their quota and which one each
/// kind gets automatically.
pub fn list(root: &Path, conn: &rusqlite::Connection) -> Result<serde_json::Value> {
    let creds = config::load_credentials(root)?;
    let states = states(conn, &creds)?;
    let auto = [false, true].map(|codex| automatic(&creds, &states, codex));
    let now = crate::db::now();
    Ok(creds.iter().map(|c| {
        let s = &states[&c.id];
        serde_json::json!({
            "id": c.id, "kind": if c.codex { "codex" } else { "claude" }, "reserved_for_human": c.reserve_for_human,
            "state": s.state, "usable": crate::pool::usable(s, now),
            "five_hour": crate::pool::window_now(s.five_hour, s.five_hour_reset, now),
            "seven_day": crate::pool::window_now(s.seven_day, s.seven_day_reset, now),
            "automatic": auto[c.codex as usize].as_deref() == Some(c.id.as_str()),
        })
    }).collect())
}

/// What an agent terminal runs with, once every check before the container passed.
struct Prepared {
    codex: bool,
    cwd: Workdir,
    template: Agent,
    cred: Credential,
}

/// The checks before the container: the command, the folder, the role, the credential.
fn prepare(root: &Path, conn: &rusqlite::Connection, cwd: &Path, command: &str, credential: Option<&str>) -> Result<Prepared> {
    let codex = is_codex_command(command)?;
    let name = crate::profile::active_name(root);
    let profile = crate::profile::load(root, &name)?;
    let homes = crate::profile::home_dirs();
    let (mut grants, bad) = profile.remote.agent_dirs(homes.first().map(PathBuf::as_path));
    grants.extend(profile.repos.values().filter_map(|r| r.source_path()));
    let mut hint = format!(": add it to remote.agent_terminal_dirs in config/local/{name}/profile.yaml (the agent gets read and write access to it)");
    if !bad.is_empty() {
        hint += &format!("; these entries there are skipped: {}", bad.join(", "));
    }
    let from_env = env_protected(std::env::var_os("XDG_CONFIG_HOME").as_deref(), std::env::var_os("SSH_AUTH_SOCK").as_deref());
    let cwd = check_cwd(cwd, root, &homes, &from_env, &grants, &hint)?;
    let agents = config::load_agents(root)?;
    let template = agents.get(TEMPLATE).with_context(|| format!("role {TEMPLATE} is missing in config/agents.yaml"))?.clone();
    let cred = pick(conn, &config::load_credentials(root)?, codex, credential)?;
    // Not `token`: it may refresh a ChatGPT login, and `--check` may be killed (remote server/term/mod.rs).
    runner::check_token_var(cred.token_var(root)?)?;
    Ok(Prepared { codex, cwd, template, cred })
}

/// Whether `run` would start: `dat remote serve` asks before it opens the terminal, so a
/// refusal is an error where the person asked, not a terminal that ends at once.
pub fn check(root: &Path, conn: &rusqlite::Connection, cwd: &Path, command: &str, credential: Option<&str>) -> Result<()> {
    prepare(root, conn, cwd, command, credential).map(|_| ())
}

/// Runs the agent in the terminal until it exits, then returns its exit code. A hangup (the
/// terminal was closed) or a stop removes the container; the allowlist goes either way.
pub async fn run(root: &Path, conn: &rusqlite::Connection, cwd: &Path, command: &str, credential: Option<&str>) -> Result<i32> {
    let Prepared { codex, cwd, template, cred } = prepare(root, conn, cwd, command, credential)?;
    // Before `token`: a closed terminal mid-refresh must not kill dat between getting a ChatGPT
    // login's rotated tokens and saving them. A hangup now is seen once docker runs.
    use tokio::signal::unix::{signal, SignalKind};
    let (mut hup, mut term) = (signal(SignalKind::hangup())?, signal(SignalKind::terminate())?);
    let token = cred.token(root)?;
    let template = &template;
    runner::ensure_network(root)?;

    let key = runner::random_key()?;
    let allow = root.join("data/proxy/allow").join(&key);
    // The template's model only tells egress which API hosts to keep; the person picks the model.
    let model = if codex { "gpt-5" } else { "sonnet" };
    std::fs::write(&allow, runner::egress(&template.egress, model).join("\n"))?;
    let name = format!("dat-term-{}", &key[..12]);
    let _cleanup = ContainerCleanup { name: name.clone(), allow, grant: None };
    let uid_gid = format!("{}:{}", runner::id("-u")?, runner::id("-g")?);
    let git_dir = git_dir(&cwd.mount);
    let args = docker_args(&format!("term-{}", &key[..12]), &uid_gid, &token.0, &key, template, &cwd, git_dir.as_deref(),
        &runner::root_labels(root), codex, command);
    eprintln!("dat: {} in {} (credential {}, egress via dat-proxy)", if codex { "codex" } else { "claude" }, template.image, cred.id);
    let mut child = tokio::process::Command::new("docker").args(&args).env(&token.0, &token.1).kill_on_drop(true).spawn()
        .context("can't run docker")?;
    tokio::select! {
        st = child.wait() => launched(st?.code().unwrap_or(1)),
        // `_cleanup` removes the container: without its client it would run on.
        _ = hup.recv() => Ok(129),
        _ = term.recv() => Ok(143),
    }
}

/// The git dir mounted beside `mount`: only a dat worktree's, from its pin, which sits beside it
/// where its agent can't write. A grant's `<grant>.gitdir` may have been planted by an agent
/// that could write its parent.
fn git_dir(mount: &Mount) -> Option<PathBuf> {
    match mount {
        Mount::DatWorktree(wt) => runner::worktree_git_dir(wt),
        Mount::Grant(_) => None,
    }
}

/// The agent's exit code, or an error when it is docker's own: no container ran (no image yet,
/// docker down, a mount refused), and the terminal must keep the reason on screen.
fn launched(code: i32) -> Result<i32> {
    match code {
        125..=127 => bail!("docker could not start the container (exit {code}, its message is above): check the image, e.g. run scripts/update.sh"),
        FOLDER_GONE => bail!("the folder is gone or not a folder (removed or replaced since it was checked): open the terminal again"),
        SETUP_FAILED => bail!("the agent's setup in the container failed (its message is above)"),
        _ => Ok(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template() -> Agent {
        let mut a = config::test_agent("implementer");
        a.image = "dat/agent-base".into();
        a
    }

    #[test]
    fn commands() {
        assert!(!is_codex_command("claude --resume").unwrap());
        assert!(is_codex_command("  codex").unwrap());
        assert!(is_codex_command("bash").is_err());
        assert!(is_codex_command("claudex").is_err());
    }

    #[test]
    fn args_are_a_job_container_with_the_folder() {
        let a = docker_args("term-x", "1000:1000", "CLAUDE_CODE_OAUTH_TOKEN", "k1", &template(),
            &Workdir { mount: Mount::DatWorktree("/w/t".into()), rel: "src".into() }, Some(Path::new("/src/.git")), &["--label".into(), "dat.root=/r".into()], false, "claude --resume");
        let s = a.join(" ");
        for want in ["--read-only", "--cap-drop ALL", "no-new-privileges", "--network dat-agents", "-e CLAUDE_CODE_OAUTH_TOKEN ",
            "HTTPS_PROXY=http://k1:x@dat-proxy:3128", "--label dat.term", "--label dat.root=/r", "-it",
            "-v /w/t:/work:rw", "-v /src/.git:/src/.git:ro", "-w /work --entrypoint sh dat/agent-base -c"] {
            assert!(s.contains(want), "{want} missing in {s}");
        }
        assert!(!a.iter().any(|x| x == "dat.job"), "recovery would remove it: {s}");
        // The token's value never reaches argv, only its name.
        assert!(!s.contains("CLAUDE_CODE_OAUTH_TOKEN="));
        let script = a.last().unwrap();
        assert!(script.starts_with(r#"k="""#) && script.contains("\ncd -- '/work/src' || { echo") && script.ends_with("exit 121; }\nclaude --resume"), "{script}");
        assert!(!a.iter().any(|x| x.contains("/.claude:") || x.contains("/.codex:")), "no host config: {s}");
    }

    #[test]
    fn the_shell_goes_to_the_folder_quoted() {
        let wd = Workdir { mount: Mount::Grant("/w".into()), rel: "it's $(x)".into() };
        let a = docker_args("t", "1:1", "CLAUDE_CODE_OAUTH_TOKEN", "k", &template(), &wd, None, &[], false, "claude");
        let script = a.last().unwrap();
        assert!(script.contains("\ncd -- '/work/it'\\''s $(x)' || {"), "{script}");
        // The script runs (its setup writing to a throwaway HOME, never the host's): a missing
        // folder is its own exit, with the reason.
        let home = tempfile::tempdir().unwrap();
        let out = std::process::Command::new("sh").arg("-c").arg(script.replace("/work/", "/nonexistent-dat/"))
            .env_clear().env("HOME", home.path()).env("PATH", "/usr/bin:/bin").output().unwrap();
        assert!(home.path().join(".claude.json").is_file());
        assert_eq!(out.status.code(), Some(FOLDER_GONE), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("dat: /nonexistent-dat/it's $(x) is gone or not a folder"), "{out:?}");
        assert!(a.join(" ").contains("-w /work --entrypoint"));
    }

    #[test]
    fn dockers_own_exit_codes_are_a_launch_failure() {
        assert_eq!(launched(0).unwrap(), 0);
        assert_eq!(launched(1).unwrap(), 1);
        assert_eq!(launched(130).unwrap(), 130);
        for code in [125, 126, 127] {
            assert!(format!("{:#}", launched(code).unwrap_err()).contains("docker could not start the container"), "{code}");
        }
        assert!(format!("{:#}", launched(FOLDER_GONE).unwrap_err()).contains("the folder is gone"));
        assert!(format!("{:#}", launched(SETUP_FAILED).unwrap_err()).contains("setup in the container failed"));
        for setup in [CLAUDE_SETUP, CODEX_SETUP] {
            assert!(setup.contains(&format!("|| exit {SETUP_FAILED}")) && !setup.contains("exit 1;") && !setup.ends_with("exit 1"), "{setup}");
        }
    }

    #[test]
    fn codex_script_writes_its_login() {
        let a = docker_args("t", "1:1", "CODEX_AUTH_JSON", "k", &template(), &Workdir { mount: Mount::Grant("/w".into()), rel: PathBuf::new() }, None, &[], true, "codex");
        assert!(a.last().unwrap().starts_with(CODEX_SETUP) && a.last().unwrap().ends_with("\ncodex"));
        assert!(a.join(" ").contains("-w /work --entrypoint"));
        assert!(!a.join(" ").contains(":ro"));
    }

    /// A tmp layout: `home/` with `dat/` (the root) and projects in it.
    struct Layout { _t: tempfile::TempDir, home: PathBuf, root: PathBuf }

    fn layout() -> Layout {
        let t = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(t.path()).unwrap().join("home");
        let root = home.join("dat");
        for d in ["data/worktrees/ABC-1/.git", "data/worktrees/ABC-1/src", "data/worktrees/chat/atlas/.git", "data/worktrees/chat/.git",
            "data/repos/gitlab/acme/atlas.git", "data/worktrees/junk"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for d in ["p/atlas/src", "p/atlas-other", ".ssh", ".config/x", ".local/share/x", ".cargo", ".android", "xdg/x", "secrets"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        Layout { _t: t, home, root }
    }

    fn check(l: &Layout, cwd: &str, grants: &[&str]) -> Result<Workdir> {
        let grants: Vec<PathBuf> = grants.iter().map(|g| l.home.join(g)).collect();
        check_cwd(&l.home.join(cwd), &l.root, &[l.home.clone()], &[], &grants, ": grant it")
    }

    fn err(l: &Layout, cwd: &str, grants: &[&str]) -> String {
        format!("{:#}", check(l, cwd, grants).unwrap_err())
    }

    #[test]
    fn a_granted_folder_and_its_subfolders_open_but_not_its_namesakes() {
        let l = layout();
        let atlas = check(&l, "p/atlas", &["p/atlas"]).unwrap();
        assert_eq!(atlas, Workdir { mount: Mount::Grant(l.home.join("p/atlas")), rel: PathBuf::new() });
        let src = check(&l, "p/atlas/src/../src", &["p/atlas"]).unwrap();
        assert_eq!(src, Workdir { mount: Mount::Grant(l.home.join("p/atlas")), rel: "src".into() });
        // A prefix of the name is not the folder.
        assert!(err(&l, "p/atlas-other", &["p/atlas"]).ends_with("is not enabled for agent terminals: grant it"));
        assert!(err(&l, "p/atlas", &[]).contains("not enabled"));
    }

    #[test]
    fn inside_the_dat_root_only_a_single_worktree_opens() {
        let l = layout();
        let abc = l.root.join("data/worktrees/ABC-1");
        assert_eq!(check(&l, "dat/data/worktrees/ABC-1", &[]).unwrap(), Workdir { mount: Mount::DatWorktree(abc), rel: PathBuf::new() });
        let chat = check(&l, "dat/data/worktrees/chat/atlas", &[]).unwrap();
        assert_eq!(chat.mount, Mount::DatWorktree(l.root.join("data/worktrees/chat/atlas")));
        // The collections hold every job's files and the pins host git trusts; dat's clones and
        // a folder without a .git aren't worktrees. A grant changes none of that.
        for cwd in ["dat/data/worktrees", "dat/data/worktrees/chat", "dat/data/worktrees/junk", "dat/data/repos/gitlab/acme/atlas.git", "dat/data"] {
            assert!(err(&l, cwd, &["dat/data", "dat/data/repos/gitlab/acme/atlas.git"]).contains("inside dat's own folder"), "{cwd}");
        }
    }

    /// Peer worktrees (`data/worktrees/peers/<repo>/<key>`) belong to a run's box, not to an
    /// agent terminal: neither one nor the collection opens.
    #[test]
    fn a_peer_worktree_does_not_open() {
        let l = layout();
        std::fs::create_dir_all(l.root.join("data/worktrees/peers/pr/ABC-1/.git")).unwrap();
        for cwd in ["dat/data/worktrees/peers/pr/ABC-1", "dat/data/worktrees/peers/pr", "dat/data/worktrees/peers"] {
            assert!(err(&l, cwd, &[]).contains("inside dat's own folder"), "{cwd}");
        }
    }

    /// Spec §8: a writable peer's worktree opens (to resolve a conflict there); a read-only
    /// one of the same run, or one of a run that doesn't have it writable, stays refused.
    #[test]
    fn a_terminal_opens_in_a_writable_peer_worktree() {
        let l = layout();
        for (repo, key) in [("pr", "ABC-1"), ("ro", "ABC-1"), ("pr", "ABC-2")] {
            std::fs::create_dir_all(l.root.join(format!("data/worktrees/peers/{repo}/{key}/src"))).unwrap();
            std::fs::create_dir_all(l.root.join(format!("data/worktrees/peers/{repo}/{key}/.git"))).unwrap();
        }
        let c = crate::db::open(&l.root.join("data/state.db")).unwrap();
        let ctx = |writable: bool| serde_json::json!({"repo": "atlas", "peers": [
            {"repo": "pr", "ref": "master", "state": if writable { serde_json::json!({"branch": "feat/x"}) } else { serde_json::Value::Null }},
            {"repo": "ro", "ref": "master"}]}).to_string();
        c.execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('ABC-1', 'CHUNKS', 0, 0, ?1), ('ABC-2', 'CHUNKS', 0, 0, ?2)",
            [ctx(true), ctx(false)]).unwrap();
        drop(c);
        let pr = l.root.join("data/worktrees/peers/pr/ABC-1");
        assert_eq!(check(&l, "dat/data/worktrees/peers/pr/ABC-1/src", &[]).unwrap(), Workdir { mount: Mount::DatWorktree(pr), rel: "src".into() });
        for cwd in ["dat/data/worktrees/peers/ro/ABC-1", "dat/data/worktrees/peers/pr/ABC-2", "dat/data/worktrees/peers/pr", "dat/data/worktrees/peers"] {
            assert!(err(&l, cwd, &[]).contains("inside dat's own folder"), "{cwd}");
        }
    }

    #[test]
    fn the_git_dir_is_mounted_for_a_dat_worktree_never_for_a_grant() {
        let l = layout();
        let pin = |dir: &Path, to: &str| std::fs::write(crate::git::pin_path(dir), to).unwrap();
        pin(&l.root.join("data/worktrees/ABC-1"), "/src/atlas/.git/worktrees/ABC-1");
        for cwd in ["dat/data/worktrees/ABC-1", "dat/data/worktrees/ABC-1/src"] {
            assert_eq!(git_dir(&check(&l, cwd, &[]).unwrap().mount), Some(PathBuf::from("/src/atlas/.git")), "{cwd}");
        }
        // Planted beside a grant by an agent that could write its parent.
        pin(&l.home.join("p/atlas"), "/etc/x/worktrees/atlas");
        assert_eq!(git_dir(&check(&l, "p/atlas/src", &["p/atlas"]).unwrap().mount), None);
    }

    #[test]
    fn a_folder_opens_in_the_whole_unit_that_covers_it() {
        let l = layout();
        // A subfolder could be swapped for a symlink by an agent working in the grant between
        // the check and docker's bind: the worktree is bound and the agent starts in its folder.
        let src = check(&l, "dat/data/worktrees/ABC-1/src", &[]).unwrap();
        assert_eq!(src, Workdir { mount: Mount::DatWorktree(l.root.join("data/worktrees/ABC-1")), rel: "src".into() });
        // Nested grants: the outermost, whose parent no agent can write.
        let src = check(&l, "p/atlas/src", &["p/atlas/src", "p/atlas", "p/atlas-other"]).unwrap();
        assert_eq!(src, Workdir { mount: Mount::Grant(l.home.join("p/atlas")), rel: "src".into() });
        // Granted through a symlink: the real folder is bound.
        std::os::unix::fs::symlink(l.home.join("p/atlas"), l.home.join("atlas-link")).unwrap();
        assert_eq!(check(&l, "p/atlas/src", &["atlas-link"]).unwrap().mount, Mount::Grant(l.home.join("p/atlas")));
        // A grant that holds a credential folder (~/.ssh moved in, symlinked back) is bound whole,
        // so it grants nothing; an inner one still does.
        std::fs::create_dir_all(l.home.join("p/keys/ssh")).unwrap();
        std::fs::create_dir_all(l.home.join("p/keys/proj")).unwrap();
        std::fs::remove_dir(l.home.join(".ssh")).unwrap();
        std::os::unix::fs::symlink(l.home.join("p/keys/ssh"), l.home.join(".ssh")).unwrap();
        assert!(err(&l, "p/keys/proj", &["p/keys"]).contains("too broad"));
        assert_eq!(check(&l, "p/keys/proj", &["p/keys", "p/keys/proj"]).unwrap().mount, Mount::Grant(l.home.join("p/keys/proj")));
    }

    #[test]
    fn a_grant_inside_another_is_ignored_so_an_agent_cant_point_it_elsewhere() {
        let l = layout();
        // An agent in p/atlas replaced p/atlas/sub with a symlink to a folder nobody granted.
        std::fs::create_dir(l.home.join("victim")).unwrap();
        std::os::unix::fs::symlink(l.home.join("victim"), l.home.join("p/atlas/sub")).unwrap();
        // Granted on its own, it is the person's choice.
        assert_eq!(check(&l, "p/atlas/sub", &["p/atlas/sub"]).unwrap().mount, Mount::Grant(l.home.join("victim")));
        // Ignored, and the refusal says why and what to grant instead.
        let e = err(&l, "p/atlas/sub", &["p/atlas", "p/atlas/sub"]);
        let want = format!("remove it and grant {} by its own path", l.home.join("victim").display());
        assert!(e.contains("which is ignored: it is inside the grant") && e.contains(&want), "{e}");
        // Also granted directly: still ignored while the spelling inside p/atlas is listed.
        assert!(err(&l, "victim", &["p/atlas", "p/atlas/sub", "victim"]).contains("is ignored"));
        assert_eq!(check(&l, "victim", &["p/atlas", "victim"]).unwrap().mount, Mount::Grant(l.home.join("victim")));
        // Two spellings of one folder, through a symlink outside any grant: both open it.
        std::os::unix::fs::symlink(l.home.join("p/atlas-other"), l.home.join("other-link")).unwrap();
        for grants in [["p/atlas-other", "other-link"], ["other-link", "p/atlas-other"]] {
            assert_eq!(check(&l, "other-link", &grants).unwrap().mount, Mount::Grant(l.home.join("p/atlas-other")), "{grants:?}");
        }
    }

    #[test]
    fn an_entry_with_dot_dot_is_skipped_and_the_folder_still_opens_in_either_order() {
        let l = layout();
        for yaml in ["agent_terminal_dirs: [~/p/atlas/src/.., ~/p/atlas]", "agent_terminal_dirs: [~/p/atlas, ~/p/atlas/src/..]"] {
            let r: crate::profile::Remote = serde_yaml::from_str(yaml).unwrap();
            let (dirs, bad) = r.agent_dirs(Some(&l.home));
            assert_eq!((dirs.len(), bad.len()), (1, 1), "{yaml}");
            let wd = check_cwd(&l.home.join("p/atlas/src"), &l.root, &[l.home.clone()], &[], &dirs, "").unwrap();
            assert_eq!(wd.mount, Mount::Grant(l.home.join("p/atlas")), "{yaml}");
        }
    }

    #[test]
    fn a_grant_spelled_through_another_grant_is_ignored_however_spelled() {
        let l = layout();
        std::fs::create_dir_all(l.home.join("victim/.git")).unwrap();
        std::fs::create_dir(l.home.join("x")).unwrap();
        std::os::unix::fs::symlink(l.home.join("victim"), l.home.join("p/sub")).unwrap();
        // A repo source `x/../p/sub`: no `..` check for sources, but its step `x/../p` is in p.
        let e = err(&l, "victim", &["p", "x/../p/sub"]);
        assert!(e.contains(&format!("it is inside the grant {}", l.home.join("p").display())), "{e}");
        // Through an alias of a granted folder.
        std::os::unix::fs::symlink(l.home.join("p"), l.home.join("alias")).unwrap();
        assert!(err(&l, "victim", &["p", "alias/sub"]).contains("which is ignored: it is inside the grant"));
        // Through dat's own folder, out to elsewhere.
        std::os::unix::fs::symlink(l.home.join("victim"), l.root.join("data/out")).unwrap();
        assert!(err(&l, "victim", &["dat/data/out"]).contains("it is inside dat's folder"));
        assert!(check(&l, "victim", &["victim"]).is_ok());
    }

    #[test]
    fn aliases_under_two_grants_cant_reach_a_folder_neither_granted() {
        let l = layout();
        // Agents in a and b each made their `sub` a symlink to the same ungranted folder.
        for d in ["a", "b", "victim"] {
            std::fs::create_dir(l.home.join(d)).unwrap();
        }
        for d in ["a/sub", "b/sub"] {
            std::os::unix::fs::symlink(l.home.join("victim"), l.home.join(d)).unwrap();
        }
        let e = err(&l, "victim", &["a", "b", "a/sub", "b/sub"]);
        assert!(e.contains("which is ignored: it is inside the grant"), "{e}");
        assert!(check(&l, "a", &["a", "b", "a/sub", "b/sub"]).is_ok());
    }

    #[test]
    fn a_grant_that_does_not_exist_is_named_in_the_refusal() {
        let l = layout();
        // A typo: the person thinks p/atlas granted.
        let e = err(&l, "p/atlas", &["p/atlasm"]);
        assert!(e.contains(&format!("(granted by {}, which does not exist): grant it", l.home.join("p/atlasm").display())), "{e}");
    }

    #[test]
    fn the_root_home_and_credential_folders_never_open() {
        let l = layout();
        assert!(err(&l, "dat", &["dat"]).contains("holds the dat root"));
        assert!(err(&l, "", &[""]).contains("holds the dat root"));
        assert!(err(&l, ".ssh", &[".ssh"]).contains("which has credentials"));
        assert!(err(&l, ".config/x", &[".config"]).contains("which has credentials"));
        for cwd in [".local/share/x", ".cargo", ".android"] {
            assert!(err(&l, cwd, &[cwd]).contains("which has credentials"), "{cwd}");
        }
        // $XDG_CONFIG_HOME elsewhere, and the runtime folders with service sockets.
        let e = check_cwd(&l.home.join("xdg/x"), &l.root, &[l.home.clone()], &[l.home.join("xdg")], &[l.home.join("xdg")], "").unwrap_err();
        assert!(format!("{e:#}").contains("which has credentials"), "{e:#}");
        // `/run` holds the sockets' folders.
        let e = check_cwd(Path::new("/run"), &l.root, &[l.home.clone()], &[], &[PathBuf::from("/run")], "").unwrap_err();
        assert!(format!("{e:#}").contains("which has credentials"), "{e:#}");
    }

    #[test]
    fn the_ssh_agent_and_x_sockets_stay_closed_and_so_does_tmp() {
        let l = layout();
        // An ssh agent's socket folder, from $SSH_AUTH_SOCK.
        std::fs::create_dir_all(l.home.join("p/agent")).unwrap();
        let env = env_protected(None, Some(l.home.join("p/agent/agent.42").as_os_str()));
        assert_eq!(env, [l.home.join("p/agent")]);
        let e = check_cwd(&l.home.join("p/agent"), &l.root, &[l.home.clone()], &env, &[l.home.join("p")], "").unwrap_err();
        assert!(format!("{e:#}").contains("which has credentials"), "{e:#}");
        // A grant holding it grants nothing.
        let e = check_cwd(&l.home.join("p/atlas"), &l.root, &[l.home.clone()], &env, &[l.home.join("p")], "").unwrap_err();
        assert!(format!("{e:#}").contains("too broad"), "{e:#}");
        assert!(env_protected(Some(OsStr::new("rel")), Some(OsStr::new("/sock"))).is_empty());
        // /tmp holds the X socket (a root and home outside it, unlike the layout's or a checkout's
        // that may be in /tmp too).
        let root = Path::new("/usr/share");
        let e = check_cwd(Path::new("/tmp"), root, &[PathBuf::from("/usr")], &[], &[PathBuf::from("/tmp")], "").unwrap_err();
        assert!(format!("{e:#}").contains("which has credentials"), "{e:#}");
    }

    #[test]
    fn the_socket_folders_are_protected_but_not_disks_in_run_media() {
        let runtime = PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()));
        let p = protected_dirs(&[], &[]);
        let canon = |s: &str| std::fs::canonicalize(s).unwrap_or_else(|_| s.into());
        for want in [runtime.clone(), canon("/run/docker.sock"), canon("/var/run/docker.sock"), canon("/run/containerd"), canon("/run/podman")] {
            assert!(p.contains(&want), "{want:?} in {p:?}");
        }
        let disk = Path::new("/run/media/u/Data/proj");
        assert!(!p.iter().any(|p| disk.starts_with(p) || p.starts_with(disk)), "{p:?}");
        if runtime.is_dir() {
            let l = layout();
            let e = check_cwd(&runtime, &l.root, &[l.home.clone()], &[], &[runtime.clone()], "").unwrap_err();
            assert!(format!("{e:#}").contains("which has credentials"), "{e:#}");
        }
    }

    #[test]
    fn a_keyring_symlinked_elsewhere_stays_closed() {
        let l = layout();
        std::fs::create_dir_all(l.home.join("secrets/keys")).unwrap();
        std::os::unix::fs::symlink(l.home.join("secrets/keys"), l.home.join(".local/share/keyrings")).unwrap();
        assert!(err(&l, "secrets/keys", &["secrets/keys"]).contains("which has credentials"));
        assert!(err(&l, "secrets", &["secrets"]).contains("which has credentials"));
    }

    #[test]
    fn a_credential_folder_moved_into_a_worktree_keeps_it_closed() {
        let l = layout();
        let keys = l.root.join("data/worktrees/ABC-1/keys");
        std::fs::create_dir(&keys).unwrap();
        std::fs::remove_dir(l.home.join(".ssh")).unwrap();
        std::os::unix::fs::symlink(&keys, l.home.join(".ssh")).unwrap();
        for cwd in ["dat/data/worktrees/ABC-1", "dat/data/worktrees/ABC-1/src"] {
            assert!(err(&l, cwd, &[]).contains("which has credentials"), "{cwd}");
        }
        assert!(check(&l, "dat/data/worktrees/chat/atlas", &[]).is_ok());
    }

    #[test]
    fn a_dat_root_in_local_share_still_opens_its_worktrees() {
        let t = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(t.path()).unwrap();
        let root = home.join(".local/share/dev-agent-team");
        std::fs::create_dir_all(root.join("data/worktrees/ABC-1/.git")).unwrap();
        std::fs::create_dir_all(home.join(".local/share/x")).unwrap();
        assert!(check_cwd(&root.join("data/worktrees/ABC-1"), &root, &[home.clone()], &[], &[], "").is_ok());
        assert!(check_cwd(&home.join(".local/share/x"), &root, &[home.clone()], &[], &[home.join(".local/share/x")], "").is_err());
    }

    #[test]
    fn a_data_folder_on_another_disk_is_still_dats_own() {
        let t = tempfile::tempdir().unwrap();
        let outer = std::fs::canonicalize(t.path()).unwrap();
        let (home, disk) = (outer.join("home"), outer.join("disk/data"));
        let root = home.join("dat");
        for d in ["worktrees/ABC-1/.git", "worktrees/ABC-1/src", "repos/gitlab/atlas.git"] {
            std::fs::create_dir_all(disk.join(d)).unwrap();
        }
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&disk, root.join("data")).unwrap();
        let check = |cwd: &Path, grants: &[PathBuf]| check_cwd(cwd, &root, &[home.clone()], &[], grants, "");
        let src = check(&disk.join("worktrees/ABC-1/src"), &[]).unwrap();
        assert_eq!(src, Workdir { mount: Mount::DatWorktree(disk.join("worktrees/ABC-1")), rel: "src".into() });
        // The collections and dat's clones stay closed; a grant there grants nothing.
        for cwd in ["worktrees", "repos/gitlab/atlas.git"] {
            let e = check(&disk.join(cwd), &[disk.join(cwd)]).unwrap_err();
            assert!(format!("{e:#}").contains("inside dat's own folder"), "{cwd}: {e:#}");
        }
        let e = check(&outer.join("disk"), &[outer.join("disk")]).unwrap_err();
        assert!(format!("{e:#}").contains("holds dat's data"), "{e:#}");
    }

    #[test]
    fn without_a_home_folder_only_dat_worktrees_open() {
        let l = layout();
        let grants = [l.home.join("p/atlas"), l.home.join("secrets")];
        for cwd in ["p/atlas", ".ssh", "secrets"] {
            let e = check_cwd(&l.home.join(cwd), &l.root, &[], &[], &grants, "").unwrap_err();
            assert!(format!("{e:#}").contains("home folder is unknown"), "{cwd}: {e:#}");
        }
        assert!(check_cwd(&l.root.join("data/worktrees/ABC-1"), &l.root, &[], &[], &grants, "").is_ok());
    }

    #[test]
    fn with_home_and_the_passwd_home_apart_both_are_protected() {
        let l = layout();
        // HOME=/tmp/x-like: the real home (the layout's) comes from passwd.
        let other = l.home.join("p/atlas-other");
        let both = [other.clone(), l.home.clone()];
        let e = check_cwd(&l.home.join(".ssh"), &l.root, &both, &[], &[l.home.join(".ssh")], "").unwrap_err();
        assert!(format!("{e:#}").contains("which has credentials"), "{e:#}");
        let e = check_cwd(&l.home.join("secrets"), &l.root, &both, &[], &[l.home.clone()], "").unwrap_err();
        assert!(format!("{e:#}").contains("too broad"), "{e:#}");
        assert!(check_cwd(&l.home.join("secrets"), &l.root, &both, &[], &[l.home.join("secrets")], "").is_ok());
    }

    #[test]
    fn a_grant_too_broad_grants_nothing() {
        let l = layout();
        // `secrets` would be fine on its own, but a grant of HOME is no grant.
        assert!(err(&l, "secrets", &[""]).contains("which is too broad"));
        assert!(check(&l, "secrets", &["", "secrets"]).is_ok());
        // A grant holding the dat root: it would hand out .env if opened itself.
        let t = tempfile::tempdir().unwrap();
        let outer = std::fs::canonicalize(t.path()).unwrap();
        let (root, proj) = (outer.join("work/dat"), outer.join("work/proj"));
        let home = outer.join("home");
        for d in [&root, &proj, &home] { std::fs::create_dir_all(d).unwrap(); }
        let e = check_cwd(&proj, &root, &[home.clone()], &[], &[outer.join("work")], "").unwrap_err();
        assert!(format!("{e:#}").contains("too broad"), "{e:#}");
    }
}
