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

/// `cwd` canonical and inside `allowed` (repo checkouts, data/worktrees), and not holding the dat
/// root: its .env has every credential.
pub fn check_cwd(cwd: &Path, root: &Path, allowed: &[PathBuf]) -> Result<PathBuf> {
    let cwd = std::fs::canonicalize(cwd).with_context(|| format!("folder {}", cwd.display()))?;
    anyhow::ensure!(cwd.is_dir(), "{} is not a folder", cwd.display());
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    anyhow::ensure!(!root.starts_with(&cwd), "{} holds the dat root and its credentials: open the agent in a repository or worktree", cwd.display());
    let inside = allowed.iter().filter_map(|a| std::fs::canonicalize(a).ok()).any(|a| cwd.starts_with(a));
    anyhow::ensure!(inside, "{} is not in a repository checkout or a dat worktree: an agent terminal only gets those", cwd.display());
    // Docker's `-v src:dst:mode` splits on these.
    anyhow::ensure!(!cwd.to_string_lossy().contains([':', ',']), "{} has `:` or `,`, which a Docker mount can't take", cwd.display());
    Ok(cwd)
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
    cwd: PathBuf,
    template: Agent,
    cred: Credential,
    token: (String, String),
}

/// The checks before the container: the command, the folder, the role, the credential.
fn prepare(root: &Path, conn: &rusqlite::Connection, cwd: &Path, command: &str, credential: Option<&str>) -> Result<Prepared> {
    let codex = is_codex_command(command)?;
    let profile = crate::profile::load(root, &crate::profile::active_name(root))?;
    let mut allowed: Vec<PathBuf> = profile.repos.values().filter_map(|r| r.source_path()).collect();
    allowed.push(root.join("data/worktrees"));
    let cwd = check_cwd(cwd, root, &allowed)?;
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
    let git_dir = runner::worktree_git_dir(&cwd);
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

    #[test]
    fn cwd_must_be_a_repo_or_worktree_and_not_hold_the_root() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("dat");
        let wt = root.join("data/worktrees/ABC-1");
        let repo = t.path().join("repo");
        let home_dir = t.path().join("elsewhere");
        for d in [&wt, &repo, &home_dir] { std::fs::create_dir_all(d).unwrap(); }
        let allowed = [repo.clone(), root.join("data/worktrees")];
        assert_eq!(check_cwd(&wt, &root, &allowed).unwrap(), std::fs::canonicalize(&wt).unwrap());
        assert!(check_cwd(&repo.join("."), &root, &allowed).is_ok());
        assert!(check_cwd(&home_dir, &root, &allowed).is_err());
        // A repo source that is a parent of the root would mount .env.
        assert!(check_cwd(t.path(), &root, &[t.path().to_path_buf()]).is_err());
        assert!(check_cwd(&root, &root, &[t.path().to_path_buf()]).is_err());
    }
}
