use super::*;

impl App {
    /// A review pass (spec §5.2): pinned on this machine and recorded as pending first, then
    /// checked out detached on the run's machine, then made the current pass. A retry finishes
    /// the same pending pass, so a pass never mixes heads.
    pub(crate) async fn review_context(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let vcs = Vcs::for_repo(&self.root, &repo)?;
        let info = vcs.pr_info(&repo, &name, Self::rv(ctx)?.info.id).await?;
        if info.state != "OPEN" {
            ctx.note = Some(format!("PR is {}", info.state));
            ctx.inbox = None;
            Self::rv(ctx)?.info = info;
            return Ok(IssueState::Done);
        }
        let source = repo.ensure_source(&self.root, &name).await?;
        // 1-2: pinned on this machine and recorded first; a retry finishes this same pass,
        // unless the PR has moved past its head since (Bitbucket gives a prefix; empty is
        // unknown): then a new generation is pinned, so the pass is for the PR's head.
        let moved = |head: &str| !info.head.is_empty() && !head.starts_with(&info.head);
        let pass = match Self::rv(ctx)?.pending.clone() {
            Some(p) if !moved(&p.head) => p,
            _ => {
                let gen = Self::rv(ctx)?.gen + 1;
                let last = Self::rv(ctx)?.last_reviewed.clone();
                let pins = git::fetch_pr(&source, key, gen, &vcs.fetch_ref(info.id, &info.branch), &info.dest, last.as_deref())?;
                let p = Pass { gen, head: pins.head, merge_base: pins.merge_base, since: pins.since, dest: info.dest.clone() };
                let r = Self::rv(ctx)?;
                r.gen = gen;
                r.pending = Some(p.clone());
                ctx.main.source = Some(source.clone());
                self.save_ctx(key, ctx)?;
                p
            }
        };
        // 3: an op of the previous pass, settled by `settle_remote`, never stands in for this one.
        self.drop_stale_op(key, ctx, "stale: a new review pass").await?;
        let exec = self.executor(ctx)?;
        // 4: the run's machine gets the pinned commits (nothing to do here).
        if let Some(w) = exec.worker() {
            crate::flow::check_run_key(key, w)?;
            let mut wants = vec![pass.head.clone(), pass.merge_base.clone()];
            wants.extend(pass.since.clone());
            wants.dedup();
            let depth = repo.stack.as_ref().and_then(|s| s.history_depth).unwrap_or(crate::executor::DEFAULT_HISTORY_DEPTH);
            exec.sync_code(&crate::executor::SyncSpec {
                repo: name.clone(), wants, depth, author_name: None, author_email: None,
                export: String::new(), source: source.clone(), branches: None, extra: vec![],
            }).await?;
        }
        // 5: a finished run of this key on this machine is cleaned up first (spec §5.6, key
        // reuse), so its forget can't remove the new checkout; then detached at the pinned head.
        self.finish_cleanups(key, Some(&self.run_host(ctx))).await?;
        self.prepare_review_checkout(key, ctx, &*exec, &name, &source, &pass.head).await?;
        // 0037: the repo's checks, once per pass, before it is activated. A failed check is a
        // result; an error from the gate call itself (Docker down, a lost worker) is retried.
        let checks = match review_checks_skip(&repo, exec.worker().is_some()) {
            Some(skip) => skip,
            None => self.run_gate(key, ctx, crate::executor::GateKind::Green).await?.iter()
                .map(|g| json!({"name": g.name, "ok": g.ok, "tail": crate::gates::tail(&g.output)})).collect(),
        };
        // 6: the remaining network reads, then the pass becomes the current one.
        let mut ticket = Self::rv(ctx)?.ticket.clone();
        if ticket.is_none() {
            if let Some(k) = ticket_key(&info.branch).or_else(|| ticket_key(&info.title)) {
                ticket = self.tracker.get(&k).await.ok();
            }
        }
        let ci = match vcs.ci(&repo, &name, &pass.head).await? {
            Ci::Success => "green".into(),
            Ci::Pending => "running".into(),
            Ci::None => "no status".into(),
            Ci::Failed { url } => format!("failed: {url}"),
        };
        let r = Self::rv(ctx)?;
        r.info = info;
        r.ticket = ticket;
        r.ci = ci;
        r.checks = checks;
        r.previous = carry_previous(&r.previous, &r.previous_status, std::mem::take(&mut r.posted));
        r.previous_status.clear();
        r.previous_done.clear();
        r.uat = Value::Null;
        // `carried` and `verdict_set` (#24) are left alone: they belong to my submissions.
        r.head = pass.head.clone();
        r.merge_base = pass.merge_base.clone();
        r.since = pass.since.clone();
        r.pending = None;
        r.round = 0;
        r.stage.clear();
        r.job_idx = 0;
        r.saturated = false;
        r.candidates.clear();
        r.findings.clear();
        r.rejected.clear();
        r.read.clear();
        r.new_per_round.clear();
        r.unread.clear();
        let r = r.clone();
        ctx.lead_output = None;
        ctx.main.base_sha = Some(pass.merge_base.clone());
        ctx.main.pr = Some(Pr { id: r.info.id, url: r.info.url.clone() });
        ctx.main.pr_body = Some(r.info.description.clone());
        // ADR 0018's risk tiers for the Guided view, from the pinned commits.
        self.compute_tiers(ctx);
        // Logged with the save of the activated pass: a retry before it doesn't log it twice.
        ctx.save_events.push(("review_pass", json!({"head": r.head, "gen": pass.gen, "incremental": r.since.is_some(), "ci": r.ci})));
        // Older generations are no longer read: `since` is pinned under this one.
        if let Err(e) = git::drop_review_refs(&source, key, pass.gen) {
            eprintln!("{key}: dropping old review refs: {e:#}");
        }
        Ok(IssueState::ReviewLoop)
    }
}

/// What `ReviewContext` stores instead of running the repo's checks (ADR 0037 decision 4), or
/// `None` when they run: no checks → nothing; `stack:` → not run (a review is no box state);
/// `setup_host` → not run on a worker (workers refuse it), and here only where the repo allows it,
/// because it would run the PR's install scripts on the member's machine (ADR 0042).
pub(super) fn review_checks_skip(repo: &crate::profile::Repo, worker: bool) -> Option<Vec<Value>> {
    let not_run = |why: &str| Some(vec![json!({"name": "checks", "ok": null, "tail": why})]);
    if crate::gates::check_commands(repo).next().is_none() {
        Some(vec![])
    } else if repo.stack.is_some() {
        not_run("the repository has a stack box, and reviews don't start one yet")
    } else if worker && repo.commands.setup_host.is_some() {
        not_run("the review runs on a worker, and this repository's setup_host runs only on the local host")
    } else if repo.commands.setup_host.is_some() && repo.commands.setup_host_in_reviews != Some(true) {
        not_run("this repository's setup_host would run the PR's install scripts on your machine; \
            to allow that, set `commands.setup_host_in_reviews: true` in repos.yaml")
    } else {
        None
    }
}
