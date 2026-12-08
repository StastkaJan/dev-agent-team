use super::*;

/// `run` with the prompt and schema already loaded. `on_line` sees each raw stream line with
/// its signal: a worker forwards the raw lines into the laptop's transcript.
pub async fn run_with(job: &Job<'_>, schema: &str, prompt: &str, on_line: impl FnMut(&str, &Signal)) -> Result<Outcome> {
    run_with_docker("docker", FREEZE, job, schema, prompt, None, on_line).await
}

/// `run_with`, the container in a tmux session of `host` (a worker's job, ADR 0007).
pub async fn run_in(job: &Job<'_>, schema: &str, prompt: &str, host: &crate::worker::tmux::Host, on_line: impl FnMut(&str, &Signal)) -> Result<Outcome> {
    run_with_docker("docker", FREEZE, job, schema, prompt, Some(host), on_line).await
}

/// Follows agent job `id`, which a previous daemon started in its tmux session, to its outcome:
/// its stdout past the `seen` lines already sent goes to `on_line`, redacted as `run_with`
/// would with the login read back from the running container. Cancelled (dropped), it ends
/// the session and removes the container and `allow`, as a fresh job's cancel does.
pub async fn adopt(docker: &str, tmux: std::sync::Arc<dat_remote::server::term::Tmux>, job_dir: &Path, id: &str, seen: usize,
    allow: PathBuf, on_line: impl FnMut(&str, &Signal)) -> Result<Outcome> {
    use crate::worker::tmux::{Adopt, Job as SessionJob, Spool};
    let spool = Spool::of(job_dir);
    let a: Adopt = serde_json::from_str(&std::fs::read_to_string(spool.adopt()).context("the job can't be followed on")?)?;
    let session = dat_remote::server::term::job_session(id).context("invalid job id")?;
    let name = format!("dat-{id}");
    let job = SessionJob::adopt(tmux, &session, spool);
    let _cleanup = Adopted { docker: docker.to_string(), name: name.clone(), allow };
    let env = docker_call(docker, &["inspect", "-f", "{{range .Config.Env}}{{println .}}{{end}}", &name], FREEZE.call).await?;
    let prefix = format!("{}=", a.token_var);
    let token = String::from_utf8_lossy(&env.stdout).lines().find_map(|l| l.strip_prefix(&prefix).map(str::to_string))
        .filter(|_| env.status.success()).context("its container is gone, so its output can't be redacted")?;
    let left = (a.deadline - crate::db::now()).max(1) as u64;
    let r = Reading { id, job_dir, timeout: std::time::Duration::from_secs(left), token: &token, mcp_key: None };
    read(docker, &r, Proc::Session(job, seen), on_line).await
}

/// `ContainerCleanup` of an adopted job, with the daemon's docker.
struct Adopted {
    docker: String,
    name: String,
    allow: PathBuf,
}

impl Drop for Adopted {
    fn drop(&mut self) {
        docker_call_sync(&self.docker, &["rm", "-f", &self.name], FREEZE.call);
        let _ = std::fs::remove_file(&self.allow);
        let _ = std::fs::remove_file(self.allow.with_extension("registries"));
    }
}

/// Starts the container's session: a fresh spool, `adopt.json` when a restarted daemon may follow
/// the job on (`host.adoptable` and nothing else the daemon holds in memory: MCP, a Codex
/// schema, the browser's checks).
fn start_session(docker: &str, job: &Job<'_>, host: &crate::worker::tmux::Host, args: &[String], codex: bool) -> Result<Proc> {
    use crate::worker::tmux::{script, Adopt, Job as SessionJob, Spool};
    let name = dat_remote::server::term::job_session(job.id).context("invalid job id")?;
    let spool = Spool::of(job.job_dir);
    let text = script(&spool, &job.job_dir.join("stream.jsonl"), docker, args);
    let mut env = vec![(job.token.0.as_str(), job.token.1.as_str())];
    env.extend(job.mcp.map(|m| ("DAT_MCP_KEY", m.key.as_str())));
    let session = SessionJob::start(host.tmux.clone(), &name, job.job_dir, spool, &text, &env)?;
    if host.adoptable && job.mcp.is_none() && !codex && !has_browser(job.agent) {
        let a = Adopt { token_var: job.token.0.clone(), deadline: crate::db::now() + job.agent.timeout_secs as i64 };
        std::fs::write(Spool::of(job.job_dir).adopt(), serde_json::to_string(&a)?)?;
    }
    Ok(Proc::Session(session, 0))
}

pub(super) async fn run_with_docker(docker: &str, limits: FreezeLimits, job: &Job<'_>, schema: &str, prompt: &str,
    host: Option<&crate::worker::tmux::Host>, on_line: impl FnMut(&str, &Signal)) -> Result<Outcome> {
    let a = job.agent;
    check_token_var(&job.token.0)?;
    let run_box = job.worktree.and_then(|wt| wt.file_name()?.to_str().filter(|k| crate::stack::valid_key(k)).map(crate::stack::box_name));
    let mut freeze = BoxFreeze::none(docker, limits);
    if let Some(b) = &run_box {
        ensure_image(docker, &a.image, limits).await?;
        // job_dir is <root>/data/jobs/<id>.
        if let Some(root) = job.job_dir.ancestors().nth(3) {
            freeze = BoxFreeze::pause(docker, b, &root.display().to_string(), limits).await?;
        }
    }
    if let Some(wt) = job.worktree {
        bind_sources(a, wt)?;
    }
    let model = job.model_override.unwrap_or(&a.model);
    let codex = crate::config::is_codex(model);
    anyhow::ensure!(!(codex && a.subagents), "{model}: helper subagents need a Claude model");
    anyhow::ensure!(!(codex && job.mcp.is_some()), "{model}: MCP servers need a Claude model");
    if codex {
        std::fs::write(job.job_dir.join("schema.json"), strict_schema(&serde_json::from_str(schema)?).to_string())?;
    }
    if has_browser(a) {
        anyhow::ensure!(!codex, "{model}: the browser needs a Claude model (its browser is an MCP server)");
        prepare_browser(job)?;
    }
    let allow = allow_dir(job.job_dir).join(job.proxy_key);
    std::fs::write(&allow, egress(&a.egress, model).join("\n"))?;
    let name = format!("dat-{}", job.id);
    let _cleanup = ContainerCleanup { name: name.clone(), allow,
        grant: job.mcp.filter(|m| m.endpoint.is_none()).map(|m| mcp_grant_path(job.job_dir, &m.key)) };
    // A container a killed start left `created` would block the name.
    let _ = docker_call(docker, &["rm", "-f", &name], limits.call).await;
    let uid_gid = format!("{}:{}", id("-u")?, id("-g")?);
    let args = docker_args(job, &uid_gid, schema, prompt);
    let proc = match host {
        Some(h) => start_session(docker, job, h, &args, codex)?,
        None => {
            let mut child = tokio::process::Command::new(docker)
                .args(&args)
                .env(&job.token.0, &job.token.1)
                .envs(job.mcp.map(|m| ("DAT_MCP_KEY", m.key.as_str())))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            // Drained from the start (a full pipe would stall the agent): the reason an agent
            // that ends without a result gives.
            let stderr = StderrTail::spawn(child.stderr.take());
            Proc::Child(child, stderr)
        }
    };
    let mut starting = Starting { docker, name: &name, proc: Some(proc), limit: limits.call };
    let started = wait_started(docker, &name, starting.proc.as_mut().expect("just set"), limits.start).await;
    let proc = starting.proc.take().expect("just set");
    if !started {
        // Never thaw the box while this container could still resolve its mounts: it goes
        // first, and so does the `docker run` that could still create it.
        let _ = docker_call(docker, &["rm", "-f", &name], limits.call).await;
        proc.stop(limits.call).await;
        let _ = docker_call(docker, &["rm", "-f", &name], limits.call).await;
        freeze.unpause();
        anyhow::bail!("agent container did not start within {} s; box was kept frozen until it was removed", limits.start.as_secs());
    }
    freeze.unpause();
    let mut out = read(docker, &Reading::of(job), proc, on_line).await?;
    if a.role == BROWSER_ROLE {
        attach_checks(&mut out, job.job_dir);
    }
    if codex {
        out.output = out.output.map(|o| from_strict(o, &serde_json::from_str(schema).unwrap_or_default()));
        // Codex reports tokens but no per-model breakdown or cost.
        let mut usage = serde_json::to_value(out.tokens)?;
        usage["cost_usd"] = 0.0.into();
        out.models = serde_json::json!({ model: usage });
    }
    Ok(out)
}

/// Smallest real CLI call: its rate_limit_events carry the credential's
/// current 5h/7d windows. Direct API calls with subscription tokens are refused.
pub async fn probe(root: &Path, cred_id: &str, token: &(String, String), mut on_signal: impl FnMut(&Signal)) -> Result<()> {
    ensure_network(root)?;
    let key = random_key()?;
    let allow = root.join("data/proxy/allow").join(&key);
    std::fs::write(&allow, "api.anthropic.com")?;
    let uid_gid = format!("{}:{}", id("-u")?, id("-g")?);
    let mut args = base_args(&format!("probe-{cred_id}-{}", &key[..6]), &uid_gid, &token.0, &key);
    args.extend(
        ["dat/agent-base", "-p", "ok", "--model", "haiku", "--output-format", "stream-json", "--verbose",
         "--max-turns", "1", "--tools", "", "--no-session-persistence", "--setting-sources", "user"]
            .map(String::from),
    );
    let name = args[args.iter().position(|a| a == "--name").unwrap() + 1].clone();
    let cmd = tokio::process::Command::new("docker").args(&args).env(&token.0, &token.1).kill_on_drop(true).output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(120), cmd).await;
    let _ = std::fs::remove_file(&allow);
    let Ok(out) = out else {
        let _ = std::process::Command::new("docker").args(["rm", "-f", &name]).output();
        anyhow::bail!("probe of {cred_id} timed out");
    };
    for line in String::from_utf8_lossy(&out?.stdout).lines() {
        on_signal(&parse_line(line));
    }
    Ok(())
}

/// data/jobs/<id> → data/proxy/allow
fn allow_dir(job_dir: &Path) -> PathBuf {
    job_dir.parent().and_then(Path::parent).unwrap_or(job_dir).join("proxy/allow")
}

/// data/jobs/<id> -> data/mcp/grants/<key>.json
fn mcp_grant_path(job_dir: &Path, key: &str) -> PathBuf {
    job_dir.parent().and_then(Path::parent).unwrap_or(job_dir).join("mcp/grants").join(format!("{key}.json"))
}
