use super::*;

/// Where an agent reads each other repo of the run: each peer's checkout is mounted read-only at
/// `/peers/<repo>` (`runner::peer_checkouts`), its `path`; every configured repo's git data is at
/// `/refs/<repo>` too, so a peer's `read` command shows a file at its committed revision. A peer
/// chunk's `/work` is its peer; the primary is listed then (no `/peers` checkout, only `read`), at
/// its run branch, so the job reads the primary's changes so far. On a worker (`remote`) a writable repo's branch
/// is the worker's own: it is read at its last fetched-back commit (`synced_sha`, which
/// `sync_refs` sends to `/refs`).
pub(super) fn add_peer_context(input: &mut Value, ctx: &Ctx, remote: bool) {
    let Some(obj) = input.as_object_mut() else { return };
    let work = work_repo(ctx);
    let at = |s: &RepoState| match remote {
        true => s.synced_sha.clone().or_else(|| s.branch.clone()),
        false => s.branch.clone(),
    };
    let primary = match (ctx.chunk_repo.is_some(), &ctx.repo, &ctx.main.branch, at(&ctx.main)) {
        (true, Some(repo), Some(branch), Some(at)) => Some(json!({"repo": repo, "branch": branch, "read": format!("git -C /refs/{repo} show {at}:<path>")})),
        _ => None,
    };
    let list: Vec<Value> = primary.into_iter().chain(ctx.peers.iter().filter(|p| p.repo != work).filter_map(|p| {
        // A writable peer moves with the run's commits: read it at its branch, not a pinned sha.
        if let Some(at) = p.state.as_ref().filter(|s| s.branch.is_some()).and_then(at) {
            return Some(json!({"repo": p.repo, "ref": p.r#ref, "sha": p.sha, "path": format!("/peers/{}", p.repo), "read": format!("git -C /refs/{} show {at}:<path>", p.repo)}));
        }
        let sha = p.sha.as_deref()?;
        Some(json!({"repo": p.repo, "ref": p.r#ref, "sha": sha, "path": format!("/peers/{}", p.repo), "read": format!("git -C /refs/{} show {sha}:<path>", p.repo)}))
    })).collect();
    if list.is_empty() { return; }
    obj.insert("peers".into(), json!(list));
    obj.insert("peers_note".into(), json!("Peer repos run in the same box beside /work. Read a peer's files at its `path` (/peers/<repo>, read-only). \
        A repo listed without `path` (the primary, in a chunk in a peer) has no checkout here: use its `read` command, which shows a file at its committed revision \
        (with Bash, `read` works for any listed repo). Their stacks are not yours to change."));
}

impl App {
    /// A `peers:` answer (D8): the run's peers become `args`, fixed from now on. A box with the
    /// old peers goes, and the baseline runs again with the new ones (D1). NEEDS_INFO re-triages,
    /// PLAN_REVIEW re-plans, ESCALATED re-plans once the repo is known. An invalid list fails the
    /// step with the reason.
    pub(super) async fn answer_peers(&self, key: &str, state: IssueState, ctx: &mut Ctx, args: Vec<peers::PeerArg>) -> Result<IssueState> {
        use IssueState::*;
        match ctx.repo.as_deref() {
            Some(primary) => peers::validate(&self.profile, primary, &args)?,
            None => peers::check_known(&self.profile, &args)?,
        }
        self.set_peers(key, ctx, peers::from_args(&args)).await?;
        ctx.peers_fixed = true;
        self.event(key, "peers", json!({"list": peers::describe(&ctx.peers), "via": "answer"}))?;
        Ok(match state {
            PlanReview => {
                let list = Some(peers::describe(&ctx.peers)).filter(|l| !l.is_empty()).unwrap_or_else(|| "none".into());
                ctx.feedback.push(format!("Requester changed the peers to: {list}. Keep the plan unless the change affects it."));
                Planning
            }
            Escalated if ctx.repo.is_some() => Planning,
            _ => Triage,
        })
    }

    /// `readonly: <repo>` at plan review or an escalation (P16): the peer stays read-only for the rest of the run and
    /// the plan goes back to the manager. Refused for a peer that has commits of this run. One
    /// switched with none yet (a red Setup at the switch) goes back to its base, detached.
    pub(super) fn answer_readonly(&self, key: &str, ctx: &mut Ctx, repo: &str) -> Result<IssueState> {
        let remote = self.executor(ctx)?.worker().is_some();
        let p = ctx.peers.iter_mut().find(|p| p.repo == repo).with_context(|| format!("{repo} is not a peer of this run"))?;
        if let Some(st) = &p.state {
            let wt = st.worktree.as_deref().context("no worktree")?;
            // On a worker the laptop knows the branch's head as its last synced commit.
            let head = match remote {
                true => st.synced_sha.clone(),
                false => git::head(wt).ok(),
            };
            if st.pr.is_some() || head.is_none() || head != st.base_sha {
                bail!("{}", peers::cant_drop(repo));
            }
            if !remote {
                git::detach_from(st.source.as_deref().context("no source")?, wt, st.branch.as_deref().unwrap_or_default())?;
            }
            p.state = None;
        }
        (p.readonly, p.rw) = (true, false);
        self.event(key, "peer_readonly", json!({"repo": repo}))?;
        ctx.feedback.push(format!("Requester: {repo} stays read-only; don't change it"));
        Ok(IssueState::Planning)
    }

    /// Every writer of `ctx.peers` after the run started (a `peers:` answer, the refiner's pick)
    /// goes through here. A peer kept on the same branch keeps its checkout. A changed set takes
    /// down the box with the old peers and runs the baseline again (D1). Applied to `ctx` only once
    /// accepted: a refusal changes nothing.
    pub(super) async fn set_peers(&self, key: &str, ctx: &mut Ctx, want: Vec<peers::Peer>) -> Result<()> {
        // A kept peer keeps its checkout; a `:rw` asked for it now pre-marks it (P9).
        let want: Vec<peers::Peer> = want.into_iter()
            .map(|p| match ctx.peers.iter().find(|c| c.repo == p.repo && self.same_ref(c, &p.r#ref)) {
                Some(c) if p.rw => peers::Peer { rw: true, readonly: false, ..c.clone() },
                Some(c) => c.clone(),
                None => p,
            })
            .collect();
        // Writable peers hold commits of this run: they stay, on their branch (spec §4.2).
        for p in ctx.peers.iter().filter(|p| peers::is_writable(p)) {
            if !want.iter().any(|w| w.repo == p.repo && peers::is_writable(w)) {
                bail!("{}", peers::cant_drop(&p.repo));
            }
        }
        let mut next = ctx.clone();
        // Only a different set of checkouts takes the box down; a pre-mark moves nothing.
        let marks = |v: &[peers::Peer]| v.iter().map(|p| peers::Peer { rw: false, readonly: false, ..p.clone() }).collect::<Vec<_>>();
        let changed = marks(&next.peers) != marks(&want);
        next.peers = want;
        if changed {
            if next.main.worktree.is_some() {
                self.executor(&next)?.teardown(key).await?;
            }
            next.main.baseline_ok = None;
            for p in next.peers.iter_mut().filter_map(|p| p.state.as_mut()) {
                p.baseline_ok = None;
            }
            next.peers_green.clear();
            next.peers_stale = true;
        }
        *ctx = next;
        Ok(())
    }

    /// `want` names `have`'s branch. No branch means the repo's base branch, which the first
    /// checkout writes into `ref` (D6): it matches a stored ref equal to that base.
    fn same_ref(&self, have: &peers::Peer, want: &str) -> bool {
        have.r#ref == want || want.is_empty()
            && self.profile.repos.get(&have.repo).and_then(|r| r.base_branch().ok()).is_some_and(|b| b == have.r#ref)
    }

    /// Peer `i`'s clone, and the commit its `ref` (the repo's base branch when empty, D6) is at
    /// after a fetch; the ref is written back. A branch that's gone asks for another one.
    async fn resolve_peer(&self, ctx: &mut Ctx, i: usize) -> Result<(profile::Repo, PathBuf, String)> {
        let name = ctx.peers[i].repo.clone();
        let repo = self.profile.repos.get(&name).with_context(|| format!("peer {name}: no such repository"))?.clone();
        let source = repo.ensure_source(&self.root, &name).await?;
        if ctx.peers[i].r#ref.is_empty() {
            ctx.peers[i].r#ref = repo.base_branch()?;
        }
        let r#ref = ctx.peers[i].r#ref.clone();
        let not_found = || anyhow::anyhow!("peer {name}: branch {ref} not found; answer `peers: {name}@<branch>` or `peers: none`");
        let sha = match git::branch_start(&source, &r#ref) {
            Ok(sha) => sha.ok_or_else(not_found)?,
            // With an origin a gone branch fails the fetch: ask origin whether that's why.
            // Any other fetch error is reported as it is (F20).
            Err(e) => match git::origin_lacks_branch(&source, &r#ref) {
                Ok(true) => return Err(not_found()),
                _ => return Err(e),
            },
        };
        Ok((repo, source, sha))
    }

    /// Peer worktrees (peer repos spec §6.1): those of peers the run no longer has go; each
    /// peer without a commit gets one, its `ref` (the repo's base branch when empty, D6)
    /// resolved after a fetch. A new worktree is a detached checkout of the peer's clone; an
    /// existing one moves through the executor's refresh, so a box using it is stopped first
    /// (ruling F29). A branch that's gone asks for another one. On a worker the commits go
    /// into its bare clones first, and its daemon makes the worktrees (`prepare_peer_worktrees`).
    /// After a change of the set (`peers_stale`) a worker prunes its dropped ones even when no
    /// peer needs a checkout: its runner mounts every peer worktree it finds at `/peers`.
    pub(crate) async fn ensure_peer_checkouts(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        let exec = self.executor(ctx)?;
        let remote = exec.worker().is_some();
        let wanted: Vec<String> = ctx.peers.iter().map(|p| p.repo.clone()).collect();
        if !remote {
            for wt in peers::stale_worktrees(&self.root, key, &wanted) {
                git::remove_worktree(&wt)?;
            }
        }
        // Writable peers have their own worktree on their own branch: never re-checked-out here.
        let all_checked_out = ctx.peers.iter().all(|p| p.sha.is_some() || peers::is_writable(p));
        if remote && all_checked_out && ctx.peers_stale {
            exec.prepare_peer_worktrees(&crate::executor::PeerWorktreeSpec { key: key.into(), peers: vec![], keep: wanted }).await?;
        }
        if ctx.peers_stale && (!remote || all_checked_out) {
            ctx.peers_stale = false;
            self.save_ctx(key, ctx)?;
        }
        if all_checked_out { return Ok(()); }
        if remote {
            // Its `prepare_peer_worktrees` prunes the dropped ones as well.
            self.checkout_peers_on_worker(key, ctx, &*exec).await?;
            if ctx.peers_stale {
                ctx.peers_stale = false;
                self.save_ctx(key, ctx)?;
            }
            return Ok(());
        }
        for i in 0..ctx.peers.len() {
            if ctx.peers[i].sha.is_some() || peers::is_writable(&ctx.peers[i]) { continue; }
            let name = ctx.peers[i].repo.clone();
            let (repo, source, sha) = self.resolve_peer(ctx, i).await?;
            let r#ref = ctx.peers[i].r#ref.clone();
            let wt = peers::worktree(&self.root, &name, key);
            if std::fs::symlink_metadata(&wt).is_ok() {
                let mut spec = self.gate_spec(key, ctx)?;
                spec.peers.push(crate::stack::PeerTarget { repo_name: name.clone(), repo, wt, files: vec![], sha: None });
                exec.refresh_peer(&spec, &name, &sha, self.box_sink(key)).await?;
            } else {
                git::prepare_detached(&git::common_dir(&source)?, &wt, &sha)?;
            }
            ctx.peers[i].sha = Some(sha.clone());
            self.event(key, "peer_checked_out", json!({"repo": name, "ref": r#ref, "sha": sha}))?;
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }

    /// `ensure_peer_checkouts` on a worker: each peer without a commit is synced there and gets
    /// its worktree from the daemon (which tears down a box before it moves an old one); the
    /// peers that have one stay as they are.
    async fn checkout_peers_on_worker(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor) -> Result<()> {
        let mut fresh = vec![];
        for i in 0..ctx.peers.len() {
            if ctx.peers[i].sha.is_some() || peers::is_writable(&ctx.peers[i]) { continue; }
            let (_, _, sha) = self.resolve_peer(ctx, i).await?;
            fresh.push((i, sha));
        }
        // Only the new commits travel: a copy of the run with just those peers, at their commits.
        let mut probe = ctx.clone();
        probe.peers = fresh.iter().map(|(i, sha)| peers::Peer { sha: Some(sha.clone()), ..ctx.peers[*i].clone() }).collect();
        self.sync_peers(key, &probe, exec).await?;
        let keep = ctx.peers.iter().filter(|p| p.sha.is_some() || peers::is_writable(p)).map(|p| p.repo.clone()).collect();
        let want = fresh.iter().map(|(i, sha)| crate::executor::PeerCheckout { repo: ctx.peers[*i].repo.clone(), sha: sha.clone(), branch: None, reset: false }).collect();
        exec.prepare_peer_worktrees(&crate::executor::PeerWorktreeSpec { key: key.into(), peers: want, keep }).await?;
        for (i, sha) in fresh {
            let (name, r#ref) = (ctx.peers[i].repo.clone(), ctx.peers[i].r#ref.clone());
            ctx.peers[i].sha = Some(sha.clone());
            self.event(key, "peer_checked_out", json!({"repo": name, "ref": r#ref, "sha": sha}))?;
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }

    /// A refresh point (peer repos spec §6.5, D2): each peer whose branch moved, or whose
    /// worktree isn't clean, is moved to the branch's head, in the box too. A failed fetch
    /// keeps the commit (logged). Never called within a chunk: its rounds see one commit.
    pub(crate) async fn refresh_peers(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        if ctx.peers.is_empty() && !ctx.peers_stale { return Ok(()); }
        self.ensure_peer_checkouts(key, ctx).await?;
        for i in 0..ctx.peers.len() {
            let p = ctx.peers[i].clone();
            if peers::is_writable(&p) { continue; }
            let Some(from) = p.sha.clone() else { continue };
            let repo = self.profile.repos.get(&p.repo).with_context(|| format!("peer {}: no such repository", p.repo))?;
            let source = repo.ensure_source(&self.root, &p.repo).await?;
            let to = match git::branch_start(&source, &p.r#ref) {
                Ok(Some(sha)) => sha,
                Ok(None) => {
                    self.event(key, "peer_fetch_failed", json!({"repo": p.repo, "error": format!("branch {} not found", p.r#ref)}))?;
                    from.clone()
                }
                Err(e) => {
                    self.event(key, "peer_fetch_failed", json!({"repo": p.repo, "error": format!("{e:#}")}))?;
                    from.clone()
                }
            };
            // One git can't read (a service's root-owned file) is as good as dirty: the
            // refresh sweeps the mount first.
            let exec = self.executor(ctx)?;
            let clean = match exec.is_clean(&peers::worktree_beside(&Self::wt(ctx)?, &p.repo, key)).await {
                Ok(clean) => clean,
                Err(e) => {
                    self.event(key, "peer_status_failed", json!({"repo": p.repo, "error": format!("{e:#}")}))?;
                    false
                }
            };
            if to == from && clean { continue; }
            let spec = self.gate_spec(key, ctx)?;
            // A worker has the commit before it moves its checkout there.
            let moved = if exec.worker().is_some() && to != from { self.sync_peer(&p.repo, &to, &*exec).await } else { Ok(()) };
            if let Err(e) = match moved { Ok(()) => exec.refresh_peer(&spec, &p.repo, &to, self.box_sink(key)).await, Err(e) => Err(e) } {
                // Its checkout may have moved before the failure: forget the commit, so the
                // next refresh point redoes the whole refresh (`ensure_peer_checkouts`, F29).
                ctx.peers[i].sha = None;
                self.save_ctx(key, ctx)?;
                return Err(e);
            }
            ctx.peers[i].sha = Some(to.clone());
            self.event(key, "peer_updated", json!({"repo": p.repo, "from": from, "to": to}))?;
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }

    /// Triage's peers (spec §4, D9): the refiner's pick, filtered (a `peers_dropped` event for
    /// each entry dropped), unless they're fixed. Returns a question for the requester when the
    /// run can't go on with them; the peers then stay as they were.
    pub(super) async fn refiner_peers(&self, key: &str, ctx: &mut Ctx, pick: &Value) -> Result<Option<String>> {
        let Some(primary) = ctx.repo.clone() else { return Ok(None) };
        let ch = peers::from_refiner(&self.profile, &primary, pick, &ctx.peers, ctx.peers_fixed);
        for (repo, why) in &ch.dropped {
            self.event(key, "peers_dropped", json!({"repo": repo, "why": why}))?;
        }
        // A question leaves the peers as they are: the requester's answer sets them.
        if ch.question.is_some() {
            return Ok(ch.question);
        }
        self.set_peers(key, ctx, ch.peers).await?;
        if !ctx.peers.is_empty() {
            self.event(key, "peers", json!({"list": peers::describe(&ctx.peers)}))?;
        }
        Ok(None)
    }
}
