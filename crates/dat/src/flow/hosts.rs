use super::*;

/// The network or the service, not the run, is at fault (`net::is_offline`).
pub(super) fn offline(e: &anyhow::Error) -> bool {
    crate::net::is_offline(e)
}

/// A worker's status answer about its images (`RemoteExecutor::images_ready`), at most: its
/// gather is cut at 8 s.
const IMAGES_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

/// The worker of the run's agent op, if it names one.
fn op_worker(ctx: &Ctx) -> Option<&str> {
    ctx.remote_op.as_ref().and_then(|r| r.worker.as_deref())
}

/// A failed probe of `host`: the run waits for it, except for a worker that speaks another
/// protocol, which escalates at once with its own reason (spec §3.5).
pub(crate) fn probe_failed(host: &str, e: anyhow::Error) -> anyhow::Error {
    if crate::worker::escalates(&e) {
        return e;
    }
    // `why` reads after "worker <host> is": the name isn't repeated.
    if let Some((_, why)) = crate::host::worker_wait(&e) {
        return crate::host::HostUnavailable { host: host.into(), why }.into();
    }
    crate::host::HostUnavailable { host: host.into(), why: format!("unreachable: {e:#}") }.into()
}

/// The machine a run already has work on (a worktree, or one being made), where it must
/// stay (spec §3.6). A worktree is on the run's host, else (an older record) its worker.
pub fn has_work(ctx: &Ctx) -> Option<String> {
    let peer_work = ctx.peers.iter().any(|p| p.state.as_ref().is_some_and(|s| s.worktree.is_some()));
    ctx.worktree_intent.as_ref().map(|h| h.name().to_string()).or_else(|| (ctx.main.worktree.is_some() || peer_work).then(|| {
        ctx.host.as_ref().map(|h| h.name().to_string()).or_else(|| ctx.worker.clone()).unwrap_or_else(|| crate::host::LOCAL.into())
    }))
}

/// `dat move`: asks the runner to move run `key` to `on` before it has a worktree (spec §3.6).
/// A worker target is checked under the settings lock against a fresh profile read.
pub fn move_run(root: &Path, profile_name: &str, c: &Connection, key: &str, on: &str) -> Result<()> {
    let host = Host::parse(on);
    let _lock = match host.worker() {
        Some(w) => {
            let lock = crate::settings::settings_lock(root)?;
            check_worker(&profile::load(root, profile_name)?, w)?;
            check_run_key(key, w)?;
            Some(lock)
        }
        None => None,
    };
    let tx = write_tx(c)?;
    db::request_move(&tx, key, host.name())?;
    tx.commit()?;
    Ok(())
}

/// Drops the move request of `key` that was read (`to`, requested at `at`); one written since
/// then stays for the next step.
pub(super) fn consume_move(c: &Connection, key: &str, to: &Host, at: i64) -> Result<()> {
    c.execute("DELETE FROM move_requests WHERE key=?1 AND host=?2 AND requested_at=?3", params![key, to.name(), at])?;
    Ok(())
}

/// `dat hosts --json`: where a run can go (this machine first, then the workers by name) and
/// where a `Default` run goes for `repo`. A worker whose images that `repo`'s runs need (any
/// repository's, without one) were last found out of date (`worker::stale`) has
/// `unavailable`: why it takes no run.
pub fn hosts_json(root: &Path, profile: &profile::Profile, repo: Option<&str>) -> Value {
    let (host, reason) = crate::host::default_for(profile, repo);
    let mut hosts = vec![json!({"name": crate::host::LOCAL, "drain": false, "reviews": true})];
    let needed = crate::worker::stale::needed(root, profile, repo);
    hosts.extend(profile.workers.iter().map(|(name, w)| {
        let mut h = json!({"name": name, "drain": w.drain, "reviews": true});
        if let Some(why) = crate::worker::stale::load(root, name, &needed, w.paired.is_some()) {
            h["unavailable"] = json!(why);
        }
        h
    }));
    json!({"default": {"host": host.name(), "reason": reason}, "hosts": hosts})
}

/// Rejects an unknown `--on` target before the run is enqueued, and a draining one (as
/// `HostUnavailable`, so a step that places a run waits for it instead).
pub fn check_worker(profile: &profile::Profile, worker: &str) -> Result<()> {
    let w = profile.workers.get(worker).with_context(||
        format!("unknown worker {worker}: add it under `workers:` in config/local/{}/profile.yaml", profile.name))?;
    if w.drain {
        return Err(crate::host::HostUnavailable { host: worker.into(),
            why: format!("draining: it takes no new runs (`dat worker drain {worker} --undo` takes them again)") }.into());
    }
    Ok(())
}

/// Longest run key a worker takes: its job ids (`<key>-<role>-<8 chars>`) stay within the
/// worker's 128-character ids.
const MAX_WORKER_KEY: usize = 64;

/// A worker names files and ops after the run key (and job ids made from it): only
/// `[A-Za-z0-9_-]`, no dots (`worker::ops::valid_id`).
pub(crate) fn check_run_key(key: &str, worker: &str) -> Result<()> {
    anyhow::ensure!(key.len() <= MAX_WORKER_KEY && crate::worker::ops::valid_id(key),
        "run {key:?} can't run on worker {worker}: worker run keys are at most {MAX_WORKER_KEY} ASCII letters, digits, `-` and `_` \
         (no dots); start it without --on");
    Ok(())
}

/// What workers can't run (spec §11a): `setup_host` runs with this machine's Git and npm
/// access, and workers never run commands on their host. `files:` and host images travel
/// with the run (spec §6).
pub(crate) fn check_remote_repo(name: &str, repo: &profile::Repo, worker: &str) -> Result<()> {
    let _ = worker;
    anyhow::ensure!(repo.commands.setup_host.is_none(),
        "repository {name} has `setup_host`, which runs on the host with this machine's credentials, and workers never run commands on their host. \
         Move the setup to `setup:` (it runs in a container), with private credentials as a box's `files:`, or start it without --on");
    Ok(())
}

/// `check_remote_repo` for each of the run's peers, named for the peer (spec §7).
pub(crate) fn check_remote_peers(profile: &profile::Profile, peers: &[peers::Peer], worker: &str) -> Result<()> {
    for p in peers {
        let repo = profile.repos.get(&p.repo).with_context(|| format!("peer {}: no such repository", p.repo))?;
        check_remote_repo(&p.repo, repo, worker).with_context(|| format!("peer {}", p.repo))?;
    }
    Ok(())
}

/// A `host_wait` card's title, by the wait's reason (the suspension's, read after "worker <host>
/// is"): a worker updating dat answers, just not with work, so it isn't "not answering".
pub(super) fn host_wait_title(key: &str, host: &str, why: &str) -> String {
    if why.starts_with("updating") || why.starts_with("being updated") {
        format!("{key}: {host} is updating")
    } else if why.starts_with("unreachable") || why.starts_with("offline") {
        format!("{key}: {host} isn't answering")
    } else {
        format!("{key}: waiting for {host}")
    }
}

impl App {
    /// `poll` and `poll_reviews` start a `Default` run through here.
    /// The settings lock is taken before `App::db` (the order everywhere).
    pub(crate) fn start_default_run(&self, enqueue: impl FnOnce(&Connection) -> Result<String>) -> Result<String> {
        let lock = crate::settings::settings_lock(&self.root)?;
        self.db(|c| start_run_locked(&lock, &self.root, &self.profile.name, c, &HostChoice::Default, enqueue))
    }

    /// The machine this run's jobs use now (spec §3.3): its host, else (a record from before
    /// hosts, in tests) its worker, else the worker of the op a job before placement left
    /// (followed there whatever the default is now), else the default it will be placed on:
    /// while the repo is unknown, the profile default.
    pub(crate) fn run_host(&self, ctx: &Ctx) -> Host {
        ctx.host.clone()
            .or_else(|| ctx.worker.clone().map(Host::Worker))
            .or_else(|| op_worker(ctx).map(|w| Host::Worker(w.into())))
            .unwrap_or_else(|| crate::host::default_for(&self.profile, ctx.repo.as_deref()).0)
    }

    /// Spec §3.3 step 2: a `Default` choice becomes the repo's `run_on`, else the profile's,
    /// else this machine, before the run's first worktree. A draining default leaves the host
    /// unset and fails with `HostUnavailable`: the run waits for it (spec §3.5). An op a job
    /// before placement left on a worker is finished there first: the run is placed after.
    pub(crate) fn resolve_host(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        // A legacy record with only `worker` (an older binary, a test) keeps that machine.
        if ctx.host.is_some() || ctx.worker.is_some() || ctx.repo.is_none() || op_worker(ctx).is_some() {
            return Ok(());
        }
        let (host, reason) = crate::host::default_for(&self.profile, ctx.repo.as_deref());
        // A worker is placed under the settings lock (`workers_save` changes a root under it
        // once the worker has no unfinished runs), and only as this serve loaded it.
        let _lock = match host.worker() {
            Some(w) => {
                let lock = crate::settings::settings_lock(&self.root)?;
                check_worker(&self.profile, w)?;
                check_run_key(key, w)?;
                self.check_loaded_worker(w)?;
                Some(lock)
            }
            None => None,
        };
        let mut placed = ctx.clone();
        crate::host::set_host(&mut placed, host.clone());
        self.db(|c| {
            // The host and its `placed` event are one write: a host is never left without it.
            let tx = write_tx(c)?;
            tx.execute("UPDATE issues SET ctx=?2 WHERE key=?1", params![key, serde_json::to_string(&placed)?])?;
            crate::host::placed_event(&tx, key, &host, reason)?;
            tx.commit()?;
            Ok(())
        })?;
        *ctx = placed;
        Ok(())
    }

    /// Worker `w` as the settings have it now (read under the settings lock, which the caller
    /// holds) is the one this serve loaded; otherwise the run waits for the reload.
    pub(super) fn check_loaded_worker(&self, w: &str) -> Result<()> {
        let fresh = profile::load(&self.root, &self.profile.name)?;
        check_worker(&fresh, w).map_err(|e| match crate::host::wait_cause(&e) {
            Some(_) => e,
            None => crate::host::HostUnavailable { host: w.into(), why: format!("removed from the settings: {e:#}") }.into(),
        })?;
        if fresh.workers.get(w) != self.profile.workers.get(w) {
            return Err(crate::host::HostUnavailable { host: w.into(),
                why: "changed in the settings since `dat serve` loaded them: the run waits for the reload".into() }.into());
        }
        Ok(())
    }

    /// Before a step that needs the run's worker: it takes the run, and answers a probe
    /// (`HostUnavailable` otherwise, which makes the run wait).
    pub(super) async fn check_host(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<()> {
        if worker_free(state) {
            return Ok(());
        }
        self.host_ready(key, ctx).await
    }

    /// The run's machine can take its next step. A run whose repo is known gets its host
    /// placed (without a probe: the step that needs the worker probes it). Otherwise its machine
    /// is probed; an undecided run's profile default must also take new runs (spec §3.5).
    pub(super) async fn host_ready(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        // A draining worker still finishes an op it has.
        let undecided = ctx.host.is_none() && ctx.worker.is_none() && op_worker(ctx).is_none();
        if undecided && ctx.repo.is_some() {
            return self.resolve_host(key, ctx);
        }
        let Host::Worker(w) = self.run_host(ctx) else { return Ok(()) };
        if undecided {
            check_worker(&self.profile, &w)?;
        }
        check_run_key(key, &w)?;
        self.remote(&w)?.probe(PROBE_LIMIT).await.map_err(|e| probe_failed(&w, e))?;
        // An op the run has there started in the images it had then: it is settled, whatever
        // they are now. Each new job checks them itself (`agent_job`).
        if ctx.remote_op.is_some() {
            return Ok(());
        }
        self.images_ready(&w, ctx, &[]).await
    }

    /// The images the run's repository and each peer's need (`worker::stale::needed`, unioned).
    pub(super) fn run_images(&self, ctx: &Ctx) -> std::collections::BTreeSet<String> {
        let mut needed = crate::worker::stale::needed(&self.root, &self.profile, ctx.repo.as_deref());
        for p in &ctx.peers {
            needed.extend(crate::worker::stale::needed(&self.root, &self.profile, Some(&p.repo)));
        }
        needed
    }

    /// Worker `w` has the images the run needs (its agents', dat/proxy, and a stack repo's
    /// box images: `worker::stale::needed`) as this laptop's setup builds them. One out of
    /// date, or images that couldn't be judged, is a "fix it, then it goes on" wait
    /// (`HostUnavailable`): `dat worker setup` rebuilds them while the run waits, and the next
    /// probe finds it. A job checks its own images too (`job_images`).
    pub(super) async fn images_ready(&self, w: &str, ctx: &Ctx, extra: &[&str]) -> Result<()> {
        let mut needed = self.run_images(ctx);
        needed.extend(extra.iter().map(|s| s.to_string()));
        match self.remote(w)?.images_ready(IMAGES_LIMIT, &needed).await {
            Ok(None) => Ok(()),
            Ok(Some(why)) => Err(crate::host::HostUnavailable { host: w.into(), why }.into()),
            Err(e) => Err(probe_failed(w, e)),
        }
    }

    /// The images a job on a worker needs beyond the run's: its own, and dat/mcp for live calls.
    pub(super) fn job_images(agent: &Agent) -> Vec<&str> {
        let mut v = vec![agent.image.as_str()];
        if !agent.mcp.is_empty() {
            v.push("dat/mcp");
        }
        v
    }

    /// `WAITING_HOST` (spec §3.5): probe at most once a minute and resume exactly the state the
    /// run left once its machine answers; after `host_wait`, ask in the Inbox (`retry` waits
    /// again, `stop` ends the run). The wait keeps its start until the probe succeeds.
    pub(super) async fn waiting_host(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let mut wait = ctx.host_wait.clone().context("WAITING_HOST without its wait")?;
        let mut s = ctx.suspension.clone().context("WAITING_HOST without its suspension")?;
        let now = db::now();
        let host = self.run_host(ctx).name().to_string();
        if let Some(id) = ctx.inbox.clone() {
            match self.inbox_answer(&id)? {
                None => {
                    ctx.note = Some(format!("waiting for {host}: {}", s.reason));
                    return Ok(IssueState::WaitingHost);
                }
                Some(a) if a.trim().eq_ignore_ascii_case("stop") => {
                    ctx.inbox = None;
                    ctx.host_wait = None;
                    return Ok(IssueState::Done);
                }
                Some(_) => {
                    ctx.inbox = None;
                    wait.wait_started_at = now;
                    wait.next_probe = now;
                }
            }
        }
        if now >= wait.next_probe {
            match self.host_ready(key, ctx).await {
                Ok(()) => {
                    ctx.host_wait = None;
                    ctx.note = None;
                    return Ok(s.resume);
                }
                Err(e) => {
                    let Some((_, why)) = crate::host::wait_cause(&e) else { return Err(e) };
                    s.reason = why;
                    wait.next_probe = now + PROBE_EVERY;
                }
            }
        }
        if now - wait.wait_started_at >= self.profile.host_wait_secs() && ctx.inbox.is_none() {
            let work_on = has_work(ctx);
            ctx.inbox = Some(self.inbox_add(key, "host_wait", &host_wait_title(key, &host, &s.reason), json!({
                "host": host, "reason": s.reason, "resume_state": s.resume,
                "waited_secs": now - wait.wait_started_at,
                "can_move": work_on.is_none(), "move_blocked": work_on.map(|h| format!("already has work on {h}")),
                "how": "answer `retry` to wait again or `stop` to end the run; with no worktree yet, it can move to another machine",
            }))?);
        }
        ctx.note = Some(format!("waiting for {host}: {}", s.reason));
        ctx.host_wait = Some(wait);
        ctx.suspension = Some(s);
        Ok(IssueState::WaitingHost)
    }

    /// Sets the run's repo. A `Default` run that moves to another repo before any work forgets
    /// its machine, so the next step places it by the new repo's default (spec §3.3 step 2).
    pub(super) fn switch_repo(ctx: &mut Ctx, repo: Option<String>) {
        if ctx.repo != repo && ctx.host_choice == HostChoice::Default && ctx.main.worktree.is_none() && ctx.worktree_intent.is_none() {
            crate::host::unset_host(ctx);
        }
        ctx.repo = repo;
    }

    /// Applies a `dat move` request between steps (spec §3.6): the op the run left is cancelled
    /// on its own (old) machine, the host becomes the target as an explicit choice, and a host
    /// wait ends. A move that can't be applied (done, work on its machine, already there, a
    /// target it can't take, an op that can't be cancelled) is refused with a `move_refused`
    /// event and a note, and the run stays. Either way the request is consumed, and only the
    /// one read here: a newer one is left for the next step. The new host, its `moved` event
    /// and the consumed request are one write.
    pub(crate) async fn apply_move(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<()> {
        let row = self.db(|c| Ok(c.query_row("SELECT host, requested_at FROM move_requests WHERE key = ?1", [key],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).optional()?))?;
        let Some((to, at)) = row.map(|(h, at)| (Host::parse(&h), at)) else { return Ok(()) };
        // A worker is placed under the settings lock, as `resolve_host` places one (taken
        // before `App::db`, the order everywhere).
        let _lock = match to.worker().map(|_| crate::settings::settings_lock(&self.root)).transpose() {
            Ok(lock) => lock,
            Err(e) => return self.refuse_move(key, ctx, &to, at, e),
        };
        if let Err(e) = self.check_move(key, state, ctx, &to) {
            return self.refuse_move(key, ctx, &to, at, e);
        }
        // Before the op is dropped: an unplaced run is on its op's worker.
        let from = self.run_host(ctx).name().to_string();
        // The op a crashed serve left: cancelled where it runs (never waits: without a
        // connection the cancel goes out on the next one), then acked once the run forgot it.
        let op_exec = match ctx.remote_op.clone() {
            Some(r) => match self.cancel_left_op(ctx, &r).await {
                Ok(exec) => Some((r, exec)),
                Err(e) => return self.refuse_move(key, ctx, &to, at, e.context("cancelling its op")),
            },
            None => None,
        };
        ctx.remote_op = None;
        self.settled.lock().unwrap().remove(key);
        ctx.main.synced_sha = None;
        crate::host::set_host(ctx, to.clone());
        ctx.host_choice = HostChoice::Explicit(to.clone());
        let card = if state == IssueState::WaitingHost {
            let now = db::now();
            if let Some(w) = ctx.host_wait.as_mut() {
                w.wait_started_at = now;
                w.next_probe = 0;
            }
            ctx.inbox.take()
        } else {
            None
        };
        let saved = serde_json::to_string(ctx)?;
        self.db(|c| {
            let tx = write_tx(c)?;
            tx.execute("UPDATE issues SET ctx=?2 WHERE key=?1", params![key, saved])?;
            consume_move(&tx, key, &to, at)?;
            if let Some(id) = &card {
                tx.execute("UPDATE inbox SET state='closed' WHERE id=?1", [id])?;
            }
            if let Some((r, _)) = op_exec.as_ref().filter(|(r, _)| r.outcome.is_none()) {
                db::event(&tx, Some(key), Some(&r.job), "job_finished", &json!({"role": r.role, "error": format!("moved to {}", to.name())}))?;
            }
            db::event(&tx, Some(key), None, "moved", &json!({"from": from, "to": to.name()}))?;
            tx.commit()?;
            Ok(())
        })?;
        if let Some((r, exec)) = op_exec {
            if let Err(e) = exec.ack(&r.op) {
                eprintln!("{key}: ack {}: {e:#}", r.op);
            }
        }
        Ok(())
    }

    /// Cancels op `r` on the machine it runs on (its recorded worker, else the run's), unless it
    /// already ended. Returns that machine's executor, for the ack.
    async fn cancel_left_op(&self, ctx: &Ctx, r: &RemoteOp) -> Result<Arc<dyn Executor>> {
        let exec = self.op_executor(ctx, r)?;
        if r.outcome.is_none() {
            exec.cancel(&r.op).await?;
        }
        Ok(exec)
    }

    /// The run stays where it is: the reason goes in its note and a `move_refused` event, and
    /// the request (as read, at `at`) is consumed.
    fn refuse_move(&self, key: &str, ctx: &mut Ctx, to: &Host, at: i64, e: anyhow::Error) -> Result<()> {
        let reason = format!("{e:#}");
        ctx.note = Some(format!("move to {} refused: {reason}", to.name()));
        let saved = serde_json::to_string(ctx)?;
        self.db(|c| {
            let tx = write_tx(c)?;
            tx.execute("UPDATE issues SET ctx=?2 WHERE key=?1", params![key, saved])?;
            consume_move(&tx, key, to, at)?;
            db::event(&tx, Some(key), None, "move_refused", &json!({"to": to.name(), "reason": reason}))?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Why run `key` can't move to `to` now, if it can't.
    pub(super) fn check_move(&self, key: &str, state: IssueState, ctx: &Ctx, to: &Host) -> Result<()> {
        anyhow::ensure!(state != IssueState::Done, "{key} is done");
        // Where it is already: placed, or with an op left on a worker (not a default it has
        // yet to be placed on, which a move pins).
        let on = ctx.host.clone().or_else(|| ctx.worker.clone().map(Host::Worker))
            .or_else(|| op_worker(ctx).map(|w| Host::Worker(w.into())));
        anyhow::ensure!(on.as_ref() != Some(to), "{key} is already on {}", to.name());
        if let Some(h) = has_work(ctx) {
            bail!("{key} already has work on {h}");
        }
        if let Some(w) = to.worker() {
            check_worker(&self.profile, w)?;
            check_run_key(key, w)?;
            self.check_loaded_worker(w)?;
        }
        Ok(())
    }

    /// The machine that owns this run (spec §3.1).
    pub(crate) fn executor(&self, ctx: &Ctx) -> Result<Arc<dyn Executor>> {
        match self.run_host(ctx) {
            Host::Local => Ok(self.local_executor()),
            Host::Worker(name) => Ok(self.remote(&name)?),
        }
    }

    pub(super) fn local_executor(&self) -> Arc<dyn Executor> {
        self.local.clone().unwrap_or_else(|| Arc::new(LocalExecutor::new(&self.root, self.profile.boxes.clone())))
    }

    pub(crate) fn remote(&self, name: &str) -> Result<Arc<crate::worker::remote::RemoteExecutor>> {
        use crate::worker::remote::{RemoteExecutor, Transport};
        let w = self.profile.workers.get(name)
            .with_context(|| format!("worker {name} is not configured in config/local/{}/profile.yaml", self.profile.name))?;
        let mut remotes = self.remotes.lock().unwrap();
        if let Some(r) = remotes.get(name) {
            return Ok(r.clone());
        }
        let r = Arc::new(RemoteExecutor::new(name, &self.root, Transport::of(w), w.jobs)?);
        remotes.insert(name.into(), r.clone());
        Ok(r)
    }
}
