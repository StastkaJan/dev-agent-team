//! `dat agent-term`: an interactive `claude` or `codex` for a host terminal, inside the agent
//! container instead of on the host. It gets the hardening and egress allowlist of an
//! implementer job, a dat credential (never the host's ~/.claude or ~/.codex), and the
//! terminal's folder at /work. `dat remote serve` starts it for terminals whose command starts
//! with `claude` or `codex`.

use crate::config::{self, Agent, Credential};
use crate::runner::{self, ContainerCleanup};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The role whose image, limits and egress an agent terminal takes: it edits code in a worktree.
const TEMPLATE: &str = "implementer";

/// Label of agent terminal containers. Not `dat.job`: a restarted serve removes those as
/// orphans, and a terminal outlives it.
const LABEL: &str = "dat.term";

/// Skips Claude Code's first-run screens in the throwaway HOME: onboarding, trusting /work and,
/// for an API key, the "use this key?" prompt.
const CLAUDE_SETUP: &str = r#"k=""; [ -n "$ANTHROPIC_API_KEY" ] && k=$(printf %s "$ANTHROPIC_API_KEY" | tail -c 20); printf '{"hasCompletedOnboarding":true,"projects":{"/work":{"hasTrustDialogAccepted":true}},"customApiKeyResponses":{"approved":["%s"],"rejected":[]}}' "$k" > "$HOME/.claude.json" || exit 1"#;

/// A ChatGPT login goes to $HOME/.codex/auth.json, never into argv (as for Codex jobs).
const CODEX_SETUP: &str = r#"if [ -n "$CODEX_AUTH_JSON" ]; then mkdir -p "$HOME/.codex" && printf %s "$CODEX_AUTH_JSON" > "$HOME/.codex/auth.json" || exit 1; fi; unset CODEX_AUTH_JSON"#;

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
    ".local/share/keyrings", ".password-store"];

/// The folder an agent terminal mounts at /work.
#[derive(Debug, PartialEq)]
pub struct Workdir {
    pub path: PathBuf,
    /// The folder is a dat worktree itself (not a folder in one): its git dir may be mounted.
    pub dat_worktree: bool,
}

/// The dat worktree `cwd` is in: `data/worktrees/<key>` or `data/worktrees/chat/<repo>`, a
/// folder with a `.git`. Never the collections themselves: they hold every job's files and the
/// `.gitdir` pins host git trusts.
fn dat_worktree_of(cwd: &Path, worktrees: &Path) -> Option<PathBuf> {
    let rel = cwd.strip_prefix(worktrees).ok()?;
    let mut parts = rel.components();
    let first = parts.next()?.as_os_str();
    let wt = if first == "chat" { worktrees.join("chat").join(parts.next()?.as_os_str()) } else { worktrees.join(first) };
    std::fs::symlink_metadata(wt.join(".git")).is_ok().then_some(wt)
}

/// Where an agent terminal may open: in one dat worktree, or in a folder of `grants` (the
/// person's `remote.agent_terminal_dirs`, and repo checkouts outside the dat root). Never a
/// folder holding the dat root (its .env has every credential), anything else inside it (the
/// worktree collections, dat's own clones), HOME or above, or a credential folder (`PROTECTED`).
/// `hint` ends the refusal of a folder no grant covers: how to grant it.
pub fn check_cwd(cwd: &Path, root: &Path, home: Option<&Path>, grants: &[PathBuf], hint: &str) -> Result<Workdir> {
    let cwd = std::fs::canonicalize(cwd).with_context(|| format!("folder {}", cwd.display()))?;
    anyhow::ensure!(cwd.is_dir(), "{} is not a folder", cwd.display());
    // Docker's `-v src:dst:mode` splits on these.
    anyhow::ensure!(!cwd.to_string_lossy().contains([':', ',']), "{} has `:` or `,`, which a Docker mount can't take", cwd.display());
    let root = std::fs::canonicalize(root).with_context(|| format!("dat root {}", root.display()))?;
    anyhow::ensure!(!root.starts_with(&cwd), "{} holds the dat root and its credentials: open the agent in a repository or worktree", cwd.display());
    if cwd.starts_with(&root) {
        let wt = dat_worktree_of(&cwd, &root.join("data/worktrees")).with_context(|| format!(
            "{} is inside dat's own folder: an agent terminal opens there only in a dat worktree", cwd.display()))?;
        return Ok(Workdir { dat_worktree: wt == cwd, path: cwd });
    }
    let home = home.and_then(|h| std::fs::canonicalize(h).ok());
    if let Some(h) = &home {
        anyhow::ensure!(!h.starts_with(&cwd), "{} is your home folder or above it: open the agent in a project folder", cwd.display());
        for p in PROTECTED {
            let p = h.join(p);
            let p = std::fs::canonicalize(&p).unwrap_or(p);
            anyhow::ensure!(!cwd.starts_with(&p) && !p.starts_with(&cwd), "{} holds or is in {}, which has credentials", cwd.display(), p.display());
        }
    }
    // A grant of `/`, HOME or above, or anything holding or inside the dat root grants nothing.
    let usable = |g: &Path| g.parent().is_some() && !root.starts_with(g) && !g.starts_with(&root)
        && !home.as_ref().is_some_and(|h| h.starts_with(g));
    let covering: Vec<PathBuf> = grants.iter().filter_map(|g| std::fs::canonicalize(g).ok()).filter(|g| cwd.starts_with(g)).collect();
    if covering.iter().any(|g| usable(g)) {
        return Ok(Workdir { path: cwd, dat_worktree: false });
    }
    if let Some(g) = covering.first() {
        bail!("{} is granted by {}, which is too broad (`/`, your home or above, or it holds or is in the dat root): grant the project folder", cwd.display(), g.display());
    }
    bail!("{} is not enabled for agent terminals{hint}", cwd.display())
}

/// `docker run` arguments of an agent terminal. Pure, so the access rules are testable.
pub fn docker_args(name: &str, uid_gid: &str, token_var: &str, proxy_key: &str, template: &Agent, cwd: &Path,
    git_dir: Option<&Path>, root_labels: &[String], codex: bool, command: &str) -> Vec<String> {
    let mut args = runner::base_args(name, uid_gid, token_var, proxy_key);
    for a in args.iter_mut().filter(|a| *a == "dat.job") {
        *a = LABEL.into();
    }
    args.extend(root_labels.iter().cloned());
    args.extend(["-it", "-e", "TERM=xterm-256color", "-e", "COLORTERM=truecolor", "-e", "DISABLE_AUTOUPDATER=1"].map(String::from));
    args.extend(["-v".into(), format!("{}:/work:rw", cwd.display())]);
    // A worktree's .git file points into its source repo: read-only at the same path, as for jobs.
    if let Some(g) = git_dir {
        args.extend(["-v".into(), format!("{}:{}:ro", g.display(), g.display())]);
    }
    let setup = if codex { CODEX_SETUP } else { CLAUDE_SETUP };
    args.extend(["-w", "/work", "--entrypoint", "sh", &template.image, "-c", &format!("{setup}\n{command}")].map(String::from));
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
    token: (String, String),
}

/// The checks before the container: the command, the folder, the role, the credential.
fn prepare(root: &Path, conn: &rusqlite::Connection, cwd: &Path, command: &str, credential: Option<&str>) -> Result<Prepared> {
    let codex = is_codex_command(command)?;
    let name = crate::profile::active_name(root);
    let profile = crate::profile::load(root, &name)?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut grants = profile.remote.agent_dirs(home.as_deref())?;
    grants.extend(profile.repos.values().filter_map(|r| r.source_path()));
    let hint = format!(": add it to remote.agent_terminal_dirs in config/local/{name}/profile.yaml (the agent gets read and write access to it)");
    let cwd = check_cwd(cwd, root, home.as_deref(), &grants, &hint)?;
    let agents = config::load_agents(root)?;
    let template = agents.get(TEMPLATE).with_context(|| format!("role {TEMPLATE} is missing in config/agents.yaml"))?.clone();
    let cred = pick(conn, &config::load_credentials(root)?, codex, credential)?;
    let token = cred.token(root)?;
    runner::check_token_var(&token.0)?;
    Ok(Prepared { codex, cwd, template, cred, token })
}

/// Whether `run` would start: `dat remote serve` asks before it opens the terminal, so a
/// refusal is an error where the person asked, not a terminal that ends at once.
pub fn check(root: &Path, conn: &rusqlite::Connection, cwd: &Path, command: &str, credential: Option<&str>) -> Result<()> {
    prepare(root, conn, cwd, command, credential).map(|_| ())
}

/// Runs the agent in the terminal until it exits, then returns its exit code. A hangup (the
/// terminal was closed) or a stop removes the container; the allowlist goes either way.
pub async fn run(root: &Path, conn: &rusqlite::Connection, cwd: &Path, command: &str, credential: Option<&str>) -> Result<i32> {
    let Prepared { codex, cwd, template, cred, token } = prepare(root, conn, cwd, command, credential)?;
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
    // Only a dat worktree's pin, which sits beside it where its agent can't write. Any other
    // folder's `<cwd>.gitdir` may have been planted by an agent that could write its parent.
    let git_dir = if cwd.dat_worktree { runner::worktree_git_dir(&cwd.path) } else { None };
    let cwd = cwd.path;
    let args = docker_args(&format!("term-{}", &key[..12]), &uid_gid, &token.0, &key, template, &cwd, git_dir.as_deref(),
        &runner::root_labels(root), codex, command);
    eprintln!("dat: {} in {} (credential {}, egress via dat-proxy)", if codex { "codex" } else { "claude" }, template.image, cred.id);
    let mut child = tokio::process::Command::new("docker").args(&args).env(&token.0, &token.1).kill_on_drop(true).spawn()
        .context("can't run docker")?;
    use tokio::signal::unix::{signal, SignalKind};
    let (mut hup, mut term) = (signal(SignalKind::hangup())?, signal(SignalKind::terminate())?);
    tokio::select! {
        st = child.wait() => Ok(st?.code().unwrap_or(1)),
        // `_cleanup` removes the container: without its client it would run on.
        _ = hup.recv() => Ok(129),
        _ = term.recv() => Ok(143),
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
        let a = docker_args("term-x", "1000:1000", "CLAUDE_CODE_OAUTH_TOKEN", "k1", &template(), Path::new("/w/t"),
            Some(Path::new("/src/.git")), &["--label".into(), "dat.root=/r".into()], false, "claude --resume");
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
        assert!(script.starts_with(r#"k="""#) && script.ends_with("\nclaude --resume"), "{script}");
        assert!(!a.iter().any(|x| x.contains("/.claude:") || x.contains("/.codex:")), "no host config: {s}");
    }

    #[test]
    fn codex_script_writes_its_login() {
        let a = docker_args("t", "1:1", "CODEX_AUTH_JSON", "k", &template(), Path::new("/w"), None, &[], true, "codex");
        assert!(a.last().unwrap().starts_with(CODEX_SETUP) && a.last().unwrap().ends_with("\ncodex"));
        assert!(!a.join(" ").contains(":ro"));
    }

    /// A tmp layout: `home/` with `dat/` (the root) and projects in it.
    struct Layout { _t: tempfile::TempDir, home: PathBuf, root: PathBuf }

    fn layout() -> Layout {
        let t = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(t.path()).unwrap().join("home");
        let root = home.join("dat");
        for d in ["data/worktrees/ABC-1/.git", "data/worktrees/ABC-1/src", "data/worktrees/chat/aym/.git", "data/worktrees/chat/.git",
            "data/repos/gitlab/r2b2/aym.git", "data/worktrees/junk"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for d in ["p/aym/src", "p/aym-other", ".ssh", ".config/x", "secrets"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        Layout { _t: t, home, root }
    }

    fn check(l: &Layout, cwd: &str, grants: &[&str]) -> Result<Workdir> {
        let grants: Vec<PathBuf> = grants.iter().map(|g| l.home.join(g)).collect();
        check_cwd(&l.home.join(cwd), &l.root, Some(&l.home), &grants, ": grant it")
    }

    fn err(l: &Layout, cwd: &str, grants: &[&str]) -> String {
        format!("{:#}", check(l, cwd, grants).unwrap_err())
    }

    #[test]
    fn a_granted_folder_and_its_subfolders_open_but_not_its_namesakes() {
        let l = layout();
        let aym = check(&l, "p/aym", &["p/aym"]).unwrap();
        assert_eq!(aym, Workdir { path: l.home.join("p/aym"), dat_worktree: false });
        assert_eq!(check(&l, "p/aym/src/../src", &["p/aym"]).unwrap().path, l.home.join("p/aym/src"));
        // A prefix of the name is not the folder.
        assert!(err(&l, "p/aym-other", &["p/aym"]).ends_with("is not enabled for agent terminals: grant it"));
        assert!(err(&l, "p/aym", &[]).contains("not enabled"));
    }

    #[test]
    fn inside_the_dat_root_only_a_single_worktree_opens() {
        let l = layout();
        let wt = check(&l, "dat/data/worktrees/ABC-1", &[]).unwrap();
        assert!(wt.dat_worktree);
        assert!(check(&l, "dat/data/worktrees/chat/aym", &[]).unwrap().dat_worktree);
        // A folder in a worktree opens, but its git dir is not the worktree's to mount.
        assert!(!check(&l, "dat/data/worktrees/ABC-1/src", &[]).unwrap().dat_worktree);
        // The collections hold every job's files and the pins host git trusts; dat's clones and
        // a folder without a .git aren't worktrees. A grant changes none of that.
        for cwd in ["dat/data/worktrees", "dat/data/worktrees/chat", "dat/data/worktrees/junk", "dat/data/repos/gitlab/r2b2/aym.git", "dat/data"] {
            assert!(err(&l, cwd, &["dat/data", "dat/data/repos/gitlab/r2b2/aym.git"]).contains("inside dat's own folder"), "{cwd}");
        }
    }

    #[test]
    fn the_root_home_and_credential_folders_never_open() {
        let l = layout();
        assert!(err(&l, "dat", &["dat"]).contains("holds the dat root"));
        assert!(err(&l, "", &[""]).contains("holds the dat root"));
        assert!(err(&l, ".ssh", &[".ssh"]).contains("which has credentials"));
        assert!(err(&l, ".config/x", &[".config"]).contains("which has credentials"));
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
        for d in [&root, &proj] { std::fs::create_dir_all(d).unwrap(); }
        let e = check_cwd(&proj, &root, None, &[outer.join("work")], "").unwrap_err();
        assert!(format!("{e:#}").contains("too broad"), "{e:#}");
    }
}
