use super::*;

/// The read-only base of resumed op `r` when it can't be taken again: a `mode: ro` role's is a
/// snapshot of the worktree when the op started, which now holds the job's work. `None`: take it now.
pub(super) fn kept_readonly_base(r: Option<&RemoteOp>, ws: &crate::config::Workspace) -> Option<Option<String>> {
    r.filter(|_| ws.mode == "ro").map(|r| r.readonly_base.clone())
}

/// `ctx` after a rebase onto `onto`: what was pushed is rewritten, but the remote branch still
/// holds it. The lease moves into `remote_tip` before `pushed_sha` goes, also for a run saved
/// before `remote_tip` existed (Grill round 2, item 4); a continued PR's branch holds `onto`.
pub(super) fn rebased(r: &mut RepoState, onto: &str, continues_existing_pr: bool) {
    r.remote_tip = push_lease(r, continues_existing_pr);
    r.base_sha = Some(onto.to_string());
    r.pushed_sha = None;
    if continues_existing_pr { r.remote_tip = Some(onto.to_string()); }
}

/// A push recorded as under way (`Ctx::publishing`) that the remote branch now holds: it went
/// through before a crash lost the save after it, so it is the lease (Grill round 2, item 5).
/// Anything else keeps the lease, so a branch someone else moved still refuses the push.
pub(super) fn adopt_interrupted_push(r: &mut RepoState, remote_now: Option<&str>) {
    if let Some(p) = r.publishing.take() {
        if remote_now == Some(p.as_str()) { r.remote_tip = Some(p); }
    }
}

/// The push lease (`Ctx::remote_tip`). A run saved before the field had none: then its last
/// push, or a continued PR's base (the tip it last built on); else the branch must not exist.
pub(super) fn push_lease(r: &RepoState, continues_existing_pr: bool) -> Option<String> {
    r.remote_tip.clone().or_else(|| r.pushed_sha.clone()).or_else(|| continues_existing_pr.then(|| r.base_sha.clone()).flatten())
}

/// A role's read-only paths as pathspecs: the whole tree but `writable` for `mode: ro`, else
/// `readonly` (glob layouts spec §4). A writable path no pathspec can exclude (`AllBut`, which
/// `Repo::workspace` never leaves there) stays read-only: a bigger put-back, never a smaller one.
pub(super) fn readonly_specs(ws: &crate::config::Workspace) -> Vec<String> {
    match ws.mode.as_str() {
        "ro" => std::iter::once(":/".to_string()).chain(ws.writable.iter().filter_map(|w| w.exclude_spec())).collect(),
        "rw" => ws.readonly.iter().flat_map(|p| p.pathspecs()).collect(),
        _ => vec![],
    }
}

impl App {
    /// What a job's read-only paths go back to (`put_back_readonly`); `None` for a role without
    /// read-only paths, or outside `agent_shell` repos for a role whose paths are all
    /// directories (its mounts keep them; a glob's can't). A role with a `readonly` list:
    /// its checkpoint (`sha`), HEAD, so what a gate's service wrote there before the job is put
    /// back too. A `mode: ro` role (the whole tree but `writable`): the worktree at job start,
    /// as uncommitted changes from before the job there are the run's own (a lockfile setup
    /// wrote) and must reach the commit. The box is swept first: `add -A` can't read a
    /// root-owned file a stack service left since the last gate.
    pub(super) async fn readonly_base(&self, key: &str, ctx: &Ctx, exec: &dyn Executor, wt: &Path, sha: &str, ws: &crate::config::Workspace) -> Result<Option<String>> {
        let shell = self.profile.repos.get(&work_repo(ctx)).is_some_and(|r| r.stack.as_ref().is_some_and(|s| s.agent_shell));
        if !(shell || ws.has_glob()) || readonly_specs(ws).is_empty() { return Ok(None); }
        Ok(Some(match ws.mode.as_str() {
            "ro" => {
                exec.sweep(key, self.box_sink(key)).await?;
                exec.snapshot_tree(wt).await?
            }
            _ => sha.to_string(),
        }))
    }

    /// `agent_shell` repos (spec §4.2): the role's read-only paths can't have changed in its own
    /// job (its container can't write them, and the box shell puts them back), so a change there
    /// is something else's: a stack service the last gate started, or code the gates ran. It is
    /// put back (to `readonly_base`) before the job's work is committed, not committed with it:
    /// failing the job instead would throw its work away for something it didn't do.
    /// A role with a glob path (glob layouts spec §5.2): no mount stops it, so this is where
    /// its own changes to the other role's files go back, in every repo.
    async fn put_back_readonly(&self, key: &str, exec: &dyn Executor, wt: &Path, base: &str, role: &str,
        ws: &crate::config::Workspace) -> Result<usize> {
        let back = exec.put_back(wt, base, &readonly_specs(ws)).await?;
        if back > 0 {
            // Only the count: a name may hold a mounted value.
            self.event(key, "readonly_put_back", json!({"role": role, "count": back}))?;
        }
        Ok(back)
    }

    /// `put_back_readonly`. When it fails for a glob role, its tree is never the next job's
    /// start (Grill round 1, F: a `mode: ro` base is a snapshot of the tree): the job's work goes
    /// (back to `checkpoint`) before the error.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn put_back_or_discard(&self, key: &str, exec: &dyn Executor, wt: &Path, base: &str, role: &str,
        ws: &crate::config::Workspace, checkpoint: Option<&str>) -> Result<usize> {
        let e = match self.put_back_readonly(key, exec, wt, base, role, ws).await {
            Ok(n) => return Ok(n),
            Err(e) => e,
        };
        match (ws.has_glob(), checkpoint) {
            (true, Some(sha)) => {
                exec.reset_to(wt, sha).await.with_context(|| format!("{e:#}; discarding the job's work failed too"))?;
                Err(e.context("the job's work was discarded"))
            }
            _ => Err(e),
        }
    }

    /// Box repos: a running stack may have created root-owned files since the last gate, which
    /// would break host git (`add -A`, `clean`). Sweep before git touches the worktree.
    pub(super) async fn sweep_box(&self, key: &str, ctx: &Ctx) -> Result<()> {
        if self.profile.repos.get(&work_repo(ctx)).is_some_and(|r| r.stack.is_some()) {
            self.executor(ctx)?.sweep(key, self.box_sink(key)).await?;
        }
        Ok(())
    }

    /// A verdict about agent op `op` is persisted (its job's `job_finished`): the run forgets
    /// the op, then the executor its stored result. In that order: no run ever names an op
    /// whose result is gone, so an acked op is never resumed.
    pub(super) fn forget_op(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor, op: Option<&str>) -> Result<()> {
        if ctx.remote_op.is_some() {
            ctx.remote_op = None;
            self.save_ctx(key, ctx)?;
        }
        match op {
            Some(op) => exec.ack(op),
            None => Ok(()),
        }
    }

    /// Drops uncommitted work in the work repo's worktree (a lost or stale job's), as `recover`
    /// does for runs on this machine.
    pub(super) async fn discard_work(&self, key: &str, ctx: &Ctx, exec: &dyn Executor) -> Result<()> {
        if let (_, Some(w)) = self.work_opt(ctx)? {
            self.sweep_box(key, ctx).await?;
            let head = exec.head(&w).await?;
            exec.reset_to(&w, &head).await?;
        }
        Ok(())
    }

    /// Follows the run's agent op that has no verdict yet to its end. Its outcome is stored in
    /// `ctx.remote_op` (the next call of its role uses it), then acked; an op the worker no
    /// longer has (a daemon restart, a cleaned-up op) is lost and its job redone. A lost worker
    /// is an error, and the op stays for the next attempt.
    pub(super) async fn settle_op(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor) -> Result<()> {
        let Some(r) = ctx.remote_op.clone().filter(|r| r.outcome.is_none()) else { return Ok(()) };
        let op_exec = self.op_executor(ctx, &r)?;
        let mut cred = self.db(|c| db::cred_state(c, &r.credential))?;
        // Its calls are answered again with the same key, expiry and budget. A grant swept meanwhile
        // leaves the job's calls refused, and it still finishes.
        if let Some(g) = &r.mcp_grant {
            if let Err(e) = op_exec.mcp_restore(&r.op, g) {
                eprintln!("{key}: MCP grant of op {}: {e:#}", r.op);
            }
        }
        let out = op_exec.resume_job(&r.op, &r.job, &mut |_: &str, sig: &Signal| pool::apply(&mut cred, sig, db::now()), self.box_sink(key)).await;
        match out {
            Ok(o) => {
                self.db(|c| db::save_cred_state(c, &cred))?;
                ctx.remote_op = Some(RemoteOp { outcome: Some(o), ..r.clone() });
                self.save_ctx(key, ctx)?;
            }
            // The drain refused this op's (re)start: the daemon creates nothing then, and it
            // dedupes a start of an op it has before it checks the drain, so the op never
            // existed (its start was lost with the connection). Forgotten quietly: no job ran,
            // so none was lost and no work goes; the run waits, and starts the stage afresh.
            Err(e) if crate::worker::refused_op(&e) == Some(r.op.as_str()) => {
                self.forget_op(key, ctx, exec, Some(&r.op))?;
                return Err(e);
            }
            Err(e) if !crate::worker::settled_err(&e) => return Err(e),
            Err(e) => {
                let error = format!("{e:#}");
                self.db(|c| {
                    db::event(c, Some(key), Some(&r.job), "job_lost", &json!({"job": r.job, "role": r.role, "error": error}))?;
                    // Its job_started (before the restart) gets its end; the redo is a new job.
                    db::event(c, Some(key), Some(&r.job), "job_finished", &json!({
                        "role": r.role, "credential": r.credential, "error": format!("lost: {error}"), "cost_usd": 0.0}))
                })?;
                ctx.remote_op = None;
                self.save_ctx(key, ctx)?;
                op_exec.ack(&r.op)?;
                return self.discard_work(key, ctx, exec).await;
            }
        }
        op_exec.ack(&r.op)
    }

    /// A PR review's checkout at `head` on the run's machine (spec §5.2 step 5). The intent is
    /// stored first, as `ensure_worktree` does, so a lost answer counts as work there.
    pub(crate) async fn prepare_review_checkout(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor, repo_name: &str,
        source: &Path, head: &str) -> Result<PathBuf> {
        ctx.worktree_intent = Some(self.run_host(ctx));
        self.save_ctx(key, ctx)?;
        let made = exec.prepare_worktree(&WorktreeSpec {
            key: key.into(), repo_name: repo_name.into(), branch: String::new(), start: head.into(),
            source: Some(source.to_path_buf()), detached: true,
        }).await;
        let wt = match made {
            Ok(wt) => wt,
            Err(e) => {
                // A definite answer: no checkout was made. A lost worker keeps the intent.
                // A refused op here is the prepare itself (its one op; a path is no blob).
                if crate::worker::settled_err(&e) || crate::worker::refused_op(&e).is_some() {
                    ctx.worktree_intent = None;
                    self.save_ctx(key, ctx)?;
                }
                return Err(e);
            }
        };
        let at = exec.head(&wt).await?;
        anyhow::ensure!(at == head, "{key}: the review checkout is at {at}, not {head}");
        // A checkout this serve prepared has nothing of a previous one to settle.
        self.settled.lock().unwrap().insert(key.to_string());
        ctx.main.worktree = Some(wt.clone());
        ctx.worktree_intent = None;
        self.save_ctx(key, ctx)?;
        Ok(wt)
    }

    /// The executor of op `r`: its recorded worker's (run host spec §6.2: MCP grants are restored
    /// and revoked there), else the run's, for an op saved before ops named their worker.
    pub(super) fn op_executor(&self, ctx: &Ctx, r: &RemoteOp) -> Result<Arc<dyn Executor>> {
        match &r.worker {
            Some(w) => Ok(self.remote(w)?),
            None => self.executor(ctx),
        }
    }

    /// Ends the run's recorded op, settled or not, without using it: its job gets its end, the
    /// executor forgets it. Reviewers are read-only, so there's no work to discard. The end
    /// and the op's removal from the run are one write, so a retry doesn't end the job twice.
    pub(crate) async fn drop_stale_op(&self, key: &str, ctx: &mut Ctx, why: &str) -> Result<()> {
        let Some(r) = ctx.remote_op.clone() else { return Ok(()) };
        let exec = self.op_executor(ctx, &r)?;
        if r.outcome.is_none() {
            exec.cancel(&r.op).await?;
        }
        let mut next = ctx.clone();
        next.remote_op = None;
        let saved = serde_json::to_string(&next)?;
        self.db(|c| {
            let tx = write_tx(c)?;
            db::event(&tx, Some(key), Some(&r.job), "job_finished",
                &json!({"role": r.role, "credential": r.credential, "error": why, "cost_usd": 0.0}))?;
            tx.execute("UPDATE issues SET ctx=?2 WHERE key=?1", params![key, saved])?;
            tx.commit()?;
            Ok(())
        })?;
        ctx.remote_op = None;
        exec.ack(&r.op)
    }

    /// After a `dat serve` restart, before anything touches a worker run's worktree: follow the
    /// agent op it left running to its end (the next call of that role uses the outcome), or,
    /// with no op, drop uncommitted work, as `recover` does here. Only after a restart: a
    /// worktree this serve made (or saw settled) keeps what setup and the gates wrote. Waiting
    /// states never need the worker: an op left there is followed once the run moves on.
    pub(crate) async fn settle_remote(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<()> {
        use IssueState::*;
        if self.run_host(ctx).worker().is_none() {
            return Ok(());
        }
        let waiting = worker_free(state);
        let pending = !waiting && ctx.remote_op.as_ref().is_some_and(|r| r.outcome.is_none());
        let fresh = !self.settled.lock().unwrap().contains(key);
        let mark = || { self.settled.lock().unwrap().insert(key.to_string()); };
        if pending {
            let exec = self.executor(ctx)?;
            self.settle_op(key, ctx, &*exec).await?;
            mark();
            return Ok(());
        }
        if !fresh {
            return Ok(());
        }
        // The first step of this serve that sees the run. Its worktree is made only by
        // `ensure_worktree`, which marks the run settled: one that exists now is a prior serve's.
        if ctx.main.worktree.is_none() {
            mark();
            return Ok(());
        }
        // A review checkout (spec §5.6): its reviewers are read-only and every pass's detached
        // prepare forces it, so there is nothing to drop. A pending op was settled above.
        if matches!(state, ReviewContext | ReviewLoop) {
            mark();
            return Ok(());
        }
        if !matches!(state, Planning | Chunks | CodeReview | Verify | PrDraft) {
            return Ok(()); // left for the first step that uses the worktree
        }
        if ctx.remote_op.is_none() {
            let exec = self.executor(ctx)?;
            self.discard_work(key, ctx, &*exec).await?;
        }
        mark();
        Ok(())
    }

    /// Commits the agent's work; for a worker run, also fetches back the repo it committed in
    /// (spec §5, writable peers §5.3).
    pub(super) async fn checkpoint(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor, wt: &Path, message: &str) -> Result<()> {
        exec.commit_all(wt, message).await?;
        let repo = ctx.repos().into_iter().find(|(_, s)| s.worktree.as_deref() == Some(wt)).map(|(n, _)| n.to_string())
            .unwrap_or_else(|| work_repo(ctx));
        self.fetch_back(key, ctx, exec, &repo).await
    }

    /// Worker runs: `repo`'s run branch into `refs/dat/run/<key>` of this machine's clone of
    /// it, then its `synced_sha` (writable peers §5.3: one git dir per repo, so no ref clash).
    pub(super) async fn fetch_back(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor, repo: &str) -> Result<()> {
        if exec.worker().is_none() {
            return Ok(());
        }
        let st = ctx.repo_state(repo).with_context(|| format!("{repo} is read-only in this run"))?;
        let spec = FetchSpec {
            repo: repo.into(), key: key.into(), branch: st.branch.clone().context("branch")?,
            source: self.profile.repos.get(repo).with_context(|| format!("repo {repo} not in profile"))?
                .source_path().context("repository checkout")?,
        };
        if let Some(sha) = exec.fetch_commits(&spec).await? {
            let multi = ctx.has_writable_peers();
            let st = ctx.repo_state_mut(repo).context("repo state")?;
            let changed = st.synced_sha.as_ref() != Some(&sha);
            st.synced_sha = Some(sha.clone());
            // Where the checkpoint is: the Code review pane reads it there (spec §5.5).
            st.source = Some(spec.source.clone());
            if changed {
                let mut e = json!({"sha": sha, "worker": exec.worker()});
                if multi { e["repo"] = json!(repo); }
                self.event(key, "synced", e)?;
            }
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }

    /// Where a worktree starts or restarts: the branch itself here; for a worker, this
    /// machine's fresh commit of it, synced there first with the repository's base (a
    /// continued PR's diffs and merge bases need it) (spec §5).
    pub(super) async fn start_point(&self, exec: &dyn Executor, name: &str, repo: &profile::Repo, branch: &str) -> Result<String> {
        if exec.worker().is_none() {
            return Ok(branch.to_string());
        }
        let source = repo.source_path().context("repository checkout")?;
        let sha = git::fresh_start(&source, branch)?;
        let mut wants = vec![sha.clone()];
        let base = repo.base_branch()?;
        if base != branch {
            let b = git::fresh_start(&source, &base)?;
            if b != sha {
                wants.push(b);
            }
        }
        let depth = repo.stack.as_ref().and_then(|s| s.history_depth).unwrap_or(DEFAULT_HISTORY_DEPTH);
        exec.sync_code(&SyncSpec {
            repo: name.into(), wants, depth,
            author_name: git::config_get(&source, "user.name"), author_email: git::config_get(&source, "user.email"),
            export: String::new(), source, branches: None, extra: vec![],
        }).await?;
        Ok(sha)
    }

    /// Worker runs: each checked-out peer's commit into the worker's bare clone of its repo
    /// (spec §7).
    pub(crate) async fn sync_peers(&self, _key: &str, ctx: &Ctx, exec: &dyn Executor) -> Result<()> {
        for p in &ctx.peers {
            if let Some(sha) = &p.sha {
                self.sync_peer(&p.repo, sha, exec).await?;
            }
        }
        Ok(())
    }

    /// `sha` of peer `repo` into the worker's bare clone of it, with that repo's own `history_depth`.
    pub(super) async fn sync_peer(&self, name: &str, sha: &str, exec: &dyn Executor) -> Result<()> {
        let repo = self.profile.repos.get(name).with_context(|| format!("peer {name}: no such repository"))?;
        let source = repo.source_path().with_context(|| format!("peer {name}: repository checkout"))?;
        let depth = repo.stack.as_ref().and_then(|s| s.history_depth).unwrap_or(DEFAULT_HISTORY_DEPTH);
        exec.sync_code(&SyncSpec {
            repo: name.into(), wants: vec![sha.into()], depth,
            author_name: git::config_get(&source, "user.name"), author_email: git::config_get(&source, "user.email"),
            export: String::new(), source, branches: None, extra: vec![],
        }).await.with_context(|| format!("peer {name}"))
    }

    /// Worker runs: every profile repository's branch tips into the worker's own read-only
    /// `/refs` copy, through the tunnel (spec §11a). Returns the names synced. One that fails is
    /// left out, as one that fails to fetch is left stale here, with a `refs_skipped` event
    /// saying why.
    pub(super) async fn sync_refs(&self, key: &str, ctx: &Ctx, exec: &dyn Executor) -> Vec<String> {
        let mut names = vec![];
        let skipped = |repo: &str, reason: String| {
            eprintln!("refs: {repo} left out of worker {}: {reason}", exec.worker().unwrap_or_default());
            if let Err(e) = self.event(key, "refs_skipped", json!({"repo": repo, "reason": reason})) {
                eprintln!("refs: event lost: {e:#}");
            }
        };
        for (name, dir) in runner::refs(&self.root, &self.profile).await {
            let branches = match git::branch_tips(&dir) {
                Ok(b) if b.is_empty() => continue,
                Ok(b) => b,
                Err(e) => {
                    skipped(&name, format!("{e:#}"));
                    continue;
                }
            };
            // The peers' commits too, so `git -C /refs/<repo> show <sha>:<path>` works there (spec §7),
            // and each writable repo's last fetched-back commit (its `refs/dat/run/<key>` here).
            let mut extra: Vec<String> = ctx.peers.iter().filter(|p| p.repo == name).filter_map(|p| p.sha.clone()).collect();
            if ctx.has_writable_peers() {
                extra.extend(ctx.repos().into_iter().filter(|(n, _)| *n == name).filter_map(|(_, s)| s.synced_sha.clone()));
            }
            extra.sort();
            extra.dedup();
            let mut wants: Vec<String> = branches.values().chain(&extra).cloned().collect();
            wants.sort();
            wants.dedup();
            let spec = SyncSpec { repo: name.clone(), wants, depth: REFS_DEPTH, author_name: None, author_email: None,
                export: String::new(), source: dir, branches: Some(branches), extra };
            match exec.sync_code(&spec).await {
                Ok(()) => names.push(name),
                Err(e) => skipped(&name, format!("{e:#}")),
            }
        }
        names
    }

    /// The squashed run branch where the PR expects it. Push and PR stay on this machine; a
    /// worker run's commits come from `refs/dat/run/<key>` (spec §3.1, §11a).
    /// `name`: the repo whose branch goes (the primary, or a writable peer).
    pub(super) async fn publish(&self, key: &str, ctx: &mut Ctx, name: &str, repo: &profile::Repo, exec: &dyn Executor) -> Result<()> {
        let primary = ctx.repo.as_deref() == Some(name);
        let st = ctx.repo_state(name).context("repo state")?;
        let branch = st.branch.clone().context("branch")?;
        let continues = primary && ctx.existing_pr.is_some();
        let remote = match primary {
            true => ctx.existing_pr.as_ref().and_then(|p| p["branch"].as_str()).unwrap_or(&branch).to_string(),
            false => branch.clone(),
        };
        if exec.worker().is_none() {
            if repo.vcs != "local" {
                let wt = st.worktree.clone().context("no worktree")?;
                let sha = git::rev_parse(&wt, &format!("refs/heads/{branch}^{{commit}}"))?;
                self.intend_push(key, ctx, name, &wt, &remote, &sha)?;
                let st = ctx.repo_state_mut(name).context("repo state")?;
                st.remote_tip = Some(git::push(&wt, &branch, &remote, push_lease(st, continues).as_deref())?);
                st.publishing = None;
            }
            return Ok(());
        }
        self.fetch_back(key, ctx, exec, name).await?;
        let st = ctx.repo_state(name).context("repo state")?;
        let sha = st.synced_sha.clone().context("nothing was fetched back from the worker")?;
        let source = repo.source_path().context("repository checkout")?;
        // The worker owns only the run's commits: what it hands back must build on the run's
        // start (for a continued PR, the PR head it was synced from), or the push would drop
        // history it was never given.
        let base = st.base_sha.clone().context("base_sha")?;
        anyhow::ensure!(git::valid_sha(&base) && git::is_ancestor(&source, &base, &sha),
            "worker {}: refusing to publish {sha} for {key}: it does not contain the run's start {base}",
            exec.worker().unwrap_or_default());
        if repo.vcs == "local" {
            // The local VCS reads PR branches from the source checkout.
            git::update_ref(&source, &format!("refs/heads/{branch}"), &sha)
        } else {
            let run_ref = format!("refs/dat/run/{key}");
            let sha = git::rev_parse(&source, &format!("{run_ref}^{{commit}}"))?;
            self.intend_push(key, ctx, name, &source, &remote, &sha)?;
            let st = ctx.repo_state_mut(name).context("repo state")?;
            st.remote_tip = Some(git::push_ref(&source, &run_ref, &remote, push_lease(st, continues).as_deref())?);
            st.publishing = None;
            Ok(())
        }
    }

    /// Before a push of `sha` to `remote`: a push an earlier attempt recorded and the remote now
    /// holds is adopted as the lease, then this one is recorded, saved before it goes.
    fn intend_push(&self, key: &str, ctx: &mut Ctx, name: &str, repo: &Path, remote: &str, sha: &str) -> Result<()> {
        let st = ctx.repo_state_mut(name).context("repo state")?;
        if st.publishing.is_some() {
            adopt_interrupted_push(st, git::remote_branch_tip(repo, remote)?.as_deref());
        }
        st.publishing = Some(sha.to_string());
        self.save_ctx(key, ctx)
    }

    pub(crate) fn wt(ctx: &Ctx) -> Result<PathBuf> {
        ctx.main.worktree.clone().context("no worktree")
    }
}
