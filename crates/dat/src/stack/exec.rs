use super::*;

/// Stops a timed-out gate inside the box: by marker, else (compose) by restarting its service.
/// Docker's diagnostics are scrubbed (`scrub`): compose quotes the agent's compose file.
pub(super) async fn kill_gate(root: &Path, key: &str, c: &Checkout, gate: &str) -> String {
    let (ok, out) = docker_async(&kill_args(key, c, gate), Duration::from_secs(60)).await.unwrap_or_else(|e| (false, format!("{e:#}")));
    if ok { return "its processes were killed".into(); }
    let out = scrub(root, key, out.trim());
    let Some(restart) = restart_args(key, c) else { return format!("removing its container failed: {out}") };
    eprintln!("gate {gate} in {}: kill by marker failed ({out}); restarting the service", box_name(key));
    match docker_async(&restart, Duration::from_secs(300)).await {
        Ok((true, _)) => "its service was restarted".into(),
        Ok((false, o)) => format!("restarting its service failed: {}", scrub(root, key, o.trim())),
        Err(e) => format!("restarting its service failed: {}", scrub(root, key, &format!("{e:#}"))),
    }
}

/// Runs one gate command in the run's box, creating the box first if needed.
pub async fn exec(t: &Target, name: &str, cmd: &str) -> Result<GateResult> {
    exec_timeout(t, name, cmd, EXEC_TIMEOUT).await
}

pub(super) async fn exec_timeout(t: &Target, name: &str, cmd: &str, timeout: Duration) -> Result<GateResult> {
    let c = t.target_checkout()?;
    let _lock = lock_key(&t.root, &t.key).await?;
    if let Some(failed) = ensure(t).await? {
        return Ok(failed);
    }
    // A down peer is never the branch's doing: an error that escalates, not a gate result.
    check_peers(t).await?;
    let gate = crate::runner::random_key()?[..12].to_string();
    let (ok, text) = match docker_timed(&exec_args(&t.key, &c, cmd, &gate, None, None), timeout).await? {
        (Some(ok), text) => (ok, text),
        // The tail keeps what the gate printed before it hung; the note goes last.
        (None, text) => (false, with_timeout_note(&text, &format!("timed out after {} s; {}", timeout.as_secs(),
            kill_gate(&t.root, &t.key, &c, &gate).await))),
    };
    settle_sweep(&t.root, &t.key, sweep(&t.root, &t.key).await, &t.sink)?;
    // The gate ran: its verdict stands even when its output can't be scrubbed.
    let found = { let t = t.clone(); tokio::task::spawn_blocking(move || box_secrets(&t)).await? };
    let output = match found {
        Ok(secrets) => finish_output(&text, &secrets),
        Err(e) => format!("[dat] the output is withheld: the mounted `files:` could not be read for redaction ({})",
            scrub(&t.root, &t.key, &format!("{e:#}"))),
    };
    Ok(GateResult { name: name.into(), ok, output })
}

/// Before a gate (spec §8): each peer project's containers. A down service (restarting,
/// exited non-zero, or the stack's own service missing or not running) gets one `up -d`; still
/// down after PEER_SETTLE, or a failed `up -d`, is an error that escalates, "peer <repo>: <service> is down",
/// with why `up -d` failed if it did.
/// Caller holds the key lock; the box is up.
pub(super) async fn check_peers(t: &Target) -> Result<()> {
    for c in checkouts(t)?.iter().filter(|c| !c.is_primary()) {
        let Some(compose) = &c.stack.compose else { continue };
        let Some(first) = peer_down(t, c, compose).await? else { continue };
        let up = match in_box_at(&t.key, &c.mount, &[], &compose_sh(c, compose, "", true, "up -d"), Duration::from_secs(900)).await {
            Ok((true, _)) => None,
            Ok((false, out)) => Some(scrub(&t.root, &t.key, out.trim())),
            Err(e) => Some(scrub(&t.root, &t.key, &format!("{e:#}"))),
        };
        // `up -d` leaves a service Docker is restarting alone (an nginx exits until its
        // upstream resolves): give a restart loop PEER_SETTLE to end before calling it down.
        let mut after = peer_down(t, c, compose).await?;
        let settle = Instant::now();
        while up.is_none() && after.is_some() && settle.elapsed() < PEER_SETTLE {
            tokio::time::sleep(Duration::from_secs(2)).await;
            after = peer_down(t, c, compose).await?;
        }
        recovery_verdict(&c.repo, &first, up, after)?;
    }
    Ok(())
}

const PEER_SETTLE: Duration = Duration::from_secs(60);

/// After one `up -d` for peer `repo`'s down service `first`: still down is an error; a failed
/// `up -d` is one even when the second look finds nothing down (naming `first`), with why.
pub(super) fn recovery_verdict(repo: &str, first: &str, up: Option<String>, after: Option<String>) -> Result<()> {
    match (after, up) {
        (None, None) => Ok(()),
        (Some(svc), None) => bail!("peer {repo}: {svc} is down"),
        (svc, Some(why)) => bail!("peer {repo}: {} is down (up -d failed: {why})", svc.as_deref().unwrap_or(first)),
    }
}

/// The first down service of peer `c`'s project, if any (`peers::peer_down`).
async fn peer_down(t: &Target, c: &Checkout, compose: &str) -> Result<Option<String>> {
    let failed = |out: &str| anyhow::anyhow!("peer {}: compose ps failed: {}", c.repo, scrub(&t.root, &t.key, out.trim()));
    let (ok, out) = in_box_at(&t.key, &c.mount, &[], &peer_ps(c, compose), Duration::from_secs(60)).await
        .map_err(|e| failed(&format!("{e:#}")))?;
    if !ok { return Err(failed(&out)); }
    let service = c.stack.service.as_deref().context("peer stack without `service`")?;
    crate::peers::peer_down(&ps_listing(&out), service).map_err(|e| failed(&format!("{e:#}: {out}")))
}

/// Which in-box halves of a refresh run (stop and sweep, rebuild and recreate): a running box
/// is always stopped and swept before the host checkout moves (its services write as root);
/// only a `ready` one is rebuilt, since the next `ensure` rebuilds any other.
pub(super) fn refresh_phases(running: bool, ready: bool) -> (bool, bool) {
    (running, running && ready)
}

/// Moves peer `repo` of run `t` to `sha` (the in-box half of spec §6.5): in a running box its
/// project is stopped and its mount swept back to the host user; then the host checkout moves
/// (forced, untracked files cleaned, ignored ones kept) and `state.json` records the commit;
/// then a `ready` box rebuilds and recreates the project. No running box: only the checkout.
/// Takes the key lock. Failures read "peer <repo>: <step> failed: …", scrubbed.
pub async fn refresh_peer(t: &Target, repo: &str, sha: &str) -> Result<()> {
    let _lock = lock_key(&t.root, &t.key).await?;
    let cs = checkouts(t)?;
    let c = cs.iter().find(|c| !c.is_primary() && c.repo == repo).ok_or_else(|| anyhow::anyhow!("peer {repo}: not part of this run"))?;
    let p = t.peers.iter().find(|p| p.repo_name == repo).context("peer target")?;
    let compose = c.stack.compose.as_deref().context("peer without compose")?;
    let steps = refresh_steps(c, compose);
    let failed = |step: &str, out: &str| anyhow::anyhow!("peer {repo}: {step} failed: {}", scrub(&t.root, &t.key, out.trim()));
    let run = |dir: &str, script: String, step: &'static str, timeout: Duration| {
        let dir = dir.to_string();
        async move {
            match in_box_at(&t.key, &dir, &[], &script, timeout).await {
                Ok((true, _)) => Ok(()),
                Ok((false, out)) => Err(failed(step, &out)),
                Err(e) => Err(failed(step, &format!("{e:#}"))),
            }
        }
    };
    let dir = box_dir(&t.root, &t.key);
    let running = box_running(&t.key).map_err(|e| failed("box check", &format!("{e:#}")))?;
    let ready = dir.join("ready").exists();
    let (stop, rebuild) = refresh_phases(running, ready);
    if stop {
        // A half-built box may have no project to stop: best effort there, the sweep is not.
        match run(&c.mount, steps[0].clone(), "compose stop", Duration::from_secs(300)).await {
            Err(e) if !ready => eprintln!("{}: {e:#}", box_name(&t.key)),
            r => r?,
        }
        let (uid, gid) = ids()?;
        run("/", sweep_script(uid, gid, &[&c.mount]), "sweep", Duration::from_secs(300)).await?;
    }
    let checkout = || -> Result<()> {
        // A worker has no checkout: the peer's commit came into its bare clone (spec §7).
        let git_dir = match &t.shipped {
            Some(sh) => crate::git::common_dir(sh.peer_bares.get(repo).context("peer without a bare clone")?)?,
            None => crate::git::common_dir(&p.repo.source_path().context("the repository has no `source` checkout")?)?,
        };
        crate::git::prepare_detached(&git_dir, &c.wt, sha)
    };
    checkout().map_err(|e| failed("checkout", &format!("{e:#}")))?;
    // The worktree is at `sha` now, whatever happens next: so is the box's record of it (a
    // stopped box's too; a rebuild starts over).
    if let Some(mut s) = read_state(&dir)? {
        for sp in s.peers.iter_mut().filter(|sp| sp.repo == repo) { sp.sha = Some(sha.into()); }
        write_state(&dir, &s)?;
    }
    if rebuild {
        run(&c.mount, steps[1].clone(), "compose build", Duration::from_secs(3600)).await?;
        run(&c.mount, steps[2].clone(), "compose up", Duration::from_secs(900)).await?;
    }
    Ok(())
}

/// A gate's output as the agent sees it: scrubbed first (so a secret cut by the tail leaves no fragment), then tailed.
pub(super) fn finish_output(text: &str, secrets: &[String]) -> String {
    crate::gates::tail(&crate::redact::redact(text, secrets))
}
