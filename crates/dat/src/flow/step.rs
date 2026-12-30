use super::*;

/// Each file of a unified diff with the path its old version had (renames differ).
fn diff_paths(diff: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            if let Some((a, b)) = rest.split_once(" b/") { out.push((b.to_string(), a.to_string())); }
        } else if let (Some(from), Some(last)) = (line.strip_prefix("rename from "), out.last_mut()) {
            last.1 = from.to_string();
        }
    }
    out
}

#[cfg(test)]
pub(crate) static STOP_HANDOFF: std::sync::Mutex<Option<(PathBuf, StopHook)>> = std::sync::Mutex::new(None);
#[cfg(test)]
pub(crate) type StopHook = Box<dyn FnOnce() -> Result<()> + Send>;

impl App {
    /// Submitted reviews still to act on, oldest first, with their inbox IDs. Left open: the
    /// review track closes each one with `finish_review` once its outcome is saved.
    pub(crate) fn pending_reviews(&self, key: &str) -> Result<Vec<(String, Value)>> {
        self.db(|c| {
            let mut s = c.prepare(
                "SELECT id, answer_json FROM inbox WHERE team_id = ?1 AND kind = 'review' AND state = 'answered' ORDER BY created_at, id",
            )?;
            let rows: Vec<(String, String)> =
                s.query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows.into_iter().filter_map(|(id, a)| Some((id, serde_json::from_str(&a).ok()?))).collect())
        })
    }

    /// Closes submission `id` and saves ctx and the state it leads to (`from` → `to`) in one
    /// transaction: a crash leaves either all (done) or none (posted again, deduped by
    /// `Review.posted`).
    pub(crate) fn finish_review(&self, key: &str, ctx: &Ctx, id: &str, from: IssueState, to: IssueState) -> Result<()> {
        if !crate::workflow::allowed(ctx.track(), from, to) {
            if cfg!(test) { panic!("illegal transition {from:?} -> {to:?} ({:?} track)", ctx.track()); }
            return self.escalate_illegal(key, from, to, None, ctx);
        }
        // A PR closed while posting ends the run here: its cleanup goes with the DONE, as in `save`.
        let intent = if to == IssueState::Done { self.cleanup_intent(key, ctx) } else { None };
        self.db(|c| {
            let tx = write_tx(c)?;
            tx.execute("UPDATE inbox SET state = 'closed' WHERE id = ?1", [id])?;
            let prev = if from == to {
                tx.query_row("SELECT prev_state FROM issues WHERE key = ?1", [key], |r| r.get::<_, Option<String>>(0))?
                    .as_deref().map(parse_state).transpose()?
            } else { Some(from) };
            write_state(&tx, key, from, to, prev, ctx, intent.as_ref())?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Cancellation wraps the whole step, including gates and semaphore waits.
    pub(super) async fn step_cancellable(&self, key: &str) -> Result<()> {
        let cancelled = async {
            loop {
                if self.db(|c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM stop_requests WHERE key=?1)", [key], |r| r.get::<_, bool>(0))?))? {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        };
        tokio::select! {
            biased;
            result = cancelled => result?,
            result = self.step(key) => return result,
        }
        let (state, _, mut ctx) = self.load(key)?;
        ctx.note = Some("Stopped by user".into());
        // A worker run's op: the dropped call (if any) cancelled it, but its result may have
        // been stored before (a cancel racing the follow). The run is over: acked either way. It
        // stays in the ctx saved with DONE, so a review's cleanup row records it (with its
        // worker) and cancels it should this process die before the ack; cleared after.
        let op = ctx.remote_op.clone();
        // The step future and its containers have been dropped before closing the run.
        self.db(|c| {
            c.execute(
                "INSERT INTO events (ts, team_id, job_id, kind, json)
                 SELECT ?2, s.team_id, s.job_id, 'job_finished', json_object('role', json_extract(s.json, '$.role'), 'error', 'stopped by user')
                 FROM events s WHERE s.team_id=?1 AND s.kind='job_started' AND s.job_id IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM events f WHERE f.kind='job_finished' AND f.job_id=s.job_id)",
                params![key, db::now()],
            )?;
            Ok(())
        })?;
        // On the op's own worker: a run stopped before placement has no other record of it.
        // Cancelled there unless it ended: a call that lost its worker (a run parked in
        // WAITING_HOST) left it running. Never waits: its pending marker is written now and the
        // cancel goes out in the background, or once the worker answers. Before DONE: a crash
        // here leaves the run and its stop request to do this again, and a workers-save sees
        // either the unfinished run or the marker (it reads them in that order). A cancel that
        // can't be made durable keeps the run, its op and the stop request: the next step tries
        // again (no worker needed). A machine that can't be resolved (a hand-removed worker)
        // has nowhere to queue it: the stop goes on, as before.
        let exec = match &op {
            Some(r) => {
                let exec = self.op_executor(&ctx, r);
                if let (Ok(x), None) = (&exec, &r.outcome) {
                    if let Err(e) = x.cancel(&r.op).await {
                        let on = r.worker.clone().unwrap_or_else(|| self.run_host(&ctx).name().to_string());
                        let e = e.context(format!("couldn't queue the cancel of {} on {on}", r.op));
                        let (_, _, mut saved) = self.load(key)?;
                        saved.note = Some(format!("Stopping: {e:#}; retried until it can be queued"));
                        self.save_ctx(key, &saved)?;
                        return Err(e);
                    }
                }
                Some(exec)
            }
            None => None,
        };
        #[cfg(test)]
        if let Some(hook) = STOP_HANDOFF.lock().unwrap().take_if(|(root, _)| *root == self.root).map(|(_, h)| h) {
            hook()?;
        }
        self.save(key, state, IssueState::Done, Some(state), &ctx)?;
        if let (Some(r), Some(exec)) = (op, exec) {
            if let Err(e) = exec.and_then(|exec| exec.ack(&r.op)) {
                eprintln!("{key}: ack {}: {e:#}", r.op);
            }
            // Ops saved before `RemoteOp.worker` existed, or started before placement, name no worker.
            let worker = r.worker.clone().or_else(|| ctx.worker.clone()).or_else(|| self.run_host(&ctx).worker().map(String::from));
            ctx.remote_op = None;
            ctx.stopped_op = worker.map(|w| StoppedOp { op: r.op.clone(), worker: w });
            // Only while still DONE: a run re-enqueued under the key meanwhile keeps its own ctx.
            self.db(|c| {
                c.execute("UPDATE issues SET ctx=?2 WHERE key=?1 AND state=?3",
                    params![key, serde_json::to_string(&ctx)?, state_str(IssueState::Done)])?;
                Ok(())
            })?;
        }
        self.db(|c| {
            c.execute("DELETE FROM stop_requests WHERE key=?1", [key])?;
            c.execute("DELETE FROM move_requests WHERE key=?1", [key])?;
            Ok(())
        })
    }

    pub async fn step(&self, key: &str) -> Result<()> {
        let (state, prev, mut ctx) = self.load(key)?;
        let track = ctx.track();
        let resume = |s: IssueState| Some(crate::workflow::resume_state(s, prev, track));
        let features = self.profile.features();
        if (ctx.review.is_some() && !features.reviews) || (ctx.review.is_none() && !features.coding) {
            return Ok(());
        }
        ctx.note = None;
        self.apply_move(key, state, &mut ctx).await?;
        let mut changes_requested = false;
        let mut approved = false;
        // Review track consumes my reviews itself (MY_REVIEW posts them).
        // The issue track keeps them in ctx; they close with the step's save.
        let reviews = if ctx.review.is_some() { vec![] } else { self.pending_reviews(key)? };
        for (id, review) in reviews {
            ctx.close_on_save.push(id);
            ctx.save_events.push(("review", review.clone()));
            if review["verdict"] == "request_changes" {
                ctx.feedback.push(review_feedback(&review));
                changes_requested = true;
            } else {
                let opened: Vec<String> = review["opened"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
                let unopened = if state == IssueState::LocalReview { crate::tiers::unopened(&ctx.tiers, &opened) } else { vec![] };
                if review["verdict"] == "approve" && !unopened.is_empty() {
                    // ADR 0018: an approval that didn't open every must-read hunk doesn't count.
                    ctx.note = Some(format!("approval refused: must-read hunk(s) not opened: {}", unopened.join(", ")));
                    ctx.save_events.push(("approval_refused", json!({"unopened": unopened})));
                    continue;
                }
                approved |= review["verdict"] == "approve";
                self.db(|c| {
                    c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='pr_ready' AND state='open'", [key])?;
                    Ok(())
                })?;
            }
        }
        use IssueState::*;
        // The Code review tab answers LOCAL_REVIEW as well as its inbox item does.
        if state == LocalReview && (changes_requested || approved) {
            // ADR 0039 §4: what this review covered is omitted from the next one while unchanged.
            let seen: Vec<String> = crate::tiers::fingerprints(&ctx.tiers).collect();
            ctx.reviewed.extend(seen);
            self.local_review_answered(key, &mut ctx, if changes_requested { "request_changes" } else { "approve" })?;
            self.db(|c| {
                c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='local_review' AND state='open'", [key])?;
                Ok(())
            })?;
            ctx.inbox = None;
        }
        if let Some(next) = workflow::reviews_taken(state, changes_requested, approved) {
            if next == Planning {
                ctx.planning_rounds = if ctx.package.as_ref().is_some_and(|p| p.id != "team") {
                    0
                } else { ctx.planning_rounds.saturating_sub(1) };
            }
            return self.save(key, state, next, resume(state), &ctx);
        }
        let result = self.handle(key, state, &mut ctx).await;
        let outcome = match result {
            Ok(next) => workflow::Outcome::Next(next),
            // A worker's own outage is `WAITING_HOST`'s, below.
            Err(e) if offline(&e) && crate::host::wait_cause(&e).is_none() => workflow::Outcome::Offline(format!("{e:#}")),
            Err(e) => match (e.downcast_ref::<NoQuota>(), crate::host::wait_cause(&e)) {
                (Some(q), _) => {
                    ctx.quota_role = Some(q.role.clone());
                    workflow::Outcome::NoQuota(q.why.clone())
                }
                (None, Some((host, why))) => workflow::Outcome::HostWait { host: host.to_string(), why },
                (None, None) => workflow::Outcome::Failed(format!("{e:#}")),
            },
        };
        let now = db::now();
        let facts = workflow::Facts { now, offline_since: ctx.offline_since, card_open: ctx.inbox.is_some() };
        let d = workflow::after(ctx.track(), state, prev, outcome, &facts);
        self.apply(key, state, d, &mut ctx)
    }

    /// Carries out the outer step's decision: the run's fields, an escalation card, the write.
    fn apply(&self, key: &str, state: IssueState, d: workflow::Decision, ctx: &mut Ctx) -> Result<()> {
        use dat_core::model::SuspensionKind;
        if let Some(note) = d.note { ctx.note = Some(note); }
        ctx.offline_since = d.offline_since;
        let Some(s) = d.suspend else { return self.save(key, state, d.next, d.prev, ctx) };
        match s.kind {
            SuspensionKind::Escalation => return self.save_escalation(key, state, d.prev, ctx, &s.reason),
            SuspensionKind::Host => ctx.host_wait = Some(crate::host::HostWait { wait_started_at: s.since, next_probe: s.since + PROBE_EVERY }),
            SuspensionKind::Quota | SuspensionKind::Check => {}
        }
        ctx.suspension = Some(s);
        self.save(key, state, d.next, d.prev, ctx)
    }

    async fn handle(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<IssueState> {
        use IssueState::*;
        if state == WaitingHost {
            return self.waiting_host(key, ctx).await;
        }
        match self.resolve_host(key, ctx) {
            // A state that needs no worker waits for nobody, and doesn't fail on its placement:
            // the host is placed (or the run escalates, once) when a state needs the worker.
            Err(_) if worker_free(state) => {}
            r => r?,
        }
        self.check_host(key, state, ctx).await?;
        // A worker run after a serve restart: settle its op or its worktree before anything else.
        self.settle_remote(key, state, ctx).await?;
        if ctx.review.is_some() && matches!(state, ReviewLoop | MyReview | WaitingQuota | Escalated)
            && self.review_closed(ctx).await? {
            return Ok(Done);
        }
        // Waiting states remain usable even if a package needs repairing.
        if !matches!(state, NeedsInfo | PlanReview | LocalReview | Escalated | WaitingQuota | Done) {
            if let Some(p) = &ctx.package { p.package(&self.root)?; }
        }
        Ok(match state {
            Detected if ctx.review.is_some() => ReviewContext,
            Detected => Triage,
            Triage => self.triage(key, ctx).await?,
            NeedsInfo | PlanReview | LocalReview | Escalated => {
                let next = self.waiting_for_me(key, state, ctx).await?;
                // An answer that resumes an escalated issue run past triage: preflight first.
                if state == Escalated && ctx.review.is_none() && ctx.repo.is_some() && !matches!(next, Escalated | Triage | Done) {
                    self.preflight(key, ctx).await?;
                }
                next
            }
            Planning if ctx.route() != Route::Full => self.light_work(key, ctx).await?,
            Planning => self.planning(key, ctx).await?,
            Chunks => self.chunks(key, ctx).await?,
            UatLocal => self.uat_local(key, ctx).await?,
            CodeReview => self.self_review(key, ctx).await?,
            Verify => self.before_pr(key, ctx)?,
            PrDraft => self.pr_draft(key, ctx).await?,
            CiWait => self.ci_wait(key, ctx).await?,
            Uat => self.issue_uat(key, ctx).await?,
            // Without `remote_review` the run ends once its PR is ready, unwatched (ADR 0004).
            PrReady => match self.pr_ready(key, ctx).await? {
                PrMonitor if !self.checks(ctx)?.remote_review => Done,
                next => next,
            },
            PrMonitor => self.pr_monitor(ctx).await?,
            WaitingQuota => {
                let (_, prev, _) = self.load(key)?;
                let fallback = if ctx.review.is_some() { ReviewContext } else { Triage };
                if self.quota_available(ctx)? { prev.unwrap_or(fallback) } else { WaitingQuota }
            }
            WaitingHost => WaitingHost, // `waiting_host`, above
            Done => Done,
            ReviewContext => self.review_context(key, ctx).await?,
            ReviewLoop if self.is_light(ctx)? => self.light_review(key, ctx).await?,
            ReviewLoop => self.review_loop_rounds(key, ctx).await?,
            MyReview => self.my_review(key, ctx).await?,
            ReviewWatch => self.review_watch(key, ctx).await?,
        })
    }

    pub(crate) fn is_light(&self, ctx: &Ctx) -> Result<bool> {
        Ok(ctx.package.as_ref().map(|s| s.package(&self.root)).transpose()?
            .is_some_and(|p| p.engine == crate::packages::Engine::SingleAgent))
    }

    async fn light_work(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        if ctx.planning_rounds >= MAX_PLANNING_ROUNDS { bail!("lead reached the {MAX_PLANNING_ROUNDS}-attempt limit; needs direction"); }
        self.ensure_worktree(key, ctx).await?;
        self.refresh_peers(key, ctx).await?;
        let repo = self.repo(ctx)?.clone();
        // Save the attempt before the call so restarts cannot reset the retry cap.
        ctx.planning_rounds += 1;
        self.save_ctx(key, ctx)?;
        let out = self.agent(key, ctx, "lead", json!({
            "issue": ctx.issue, "acceptance_criteria": ctx.acceptance, "answers": ctx.answers,
            "feedback": ctx.feedback, "previous_result": ctx.lead_output, "base_sha": ctx.main.base_sha,
            "existing_pr": ctx.existing_pr,
            "required_sections": repo.pr.required_sections, "fields": ctx.fields,
            "commands": {"test": repo.commands.test, "lint": repo.commands.lint,
                "typecheck": repo.commands.typecheck, "build": repo.commands.build},
        })).await;
        let out = match out {
            Err(e) if e.downcast_ref::<NoQuota>().is_some() => {
                ctx.planning_rounds -= 1;
                return Err(e);
            }
            // Big tasks outgrow one job: continue from the committed work in the next round.
            Err(e) if e.downcast_ref::<OutOfTurns>().is_some() => {
                self.event(key, "out_of_turns", json!({"role": "lead"}))?;
                ctx.feedback.push("Your previous run ran out of turns before finishing. Its changes are committed \
                    (see `git diff` against base_sha in /work). Do not redo them: continue the remaining work, \
                    then return the structured output.".into());
                ctx.feedback.extend(e.downcast_ref::<OutOfTurns>().into_iter().flat_map(OutOfTurns::hints));
                self.save_ctx(key, ctx)?;
                return Ok(IssueState::Planning);
            }
            result => result?,
        };
        ctx.plan = Some(json!({"approach": out["summary"], "chunks": []}));
        ctx.lead_output = Some(out);
        ctx.feedback.clear();
        self.save_ctx(key, ctx)?;
        let results = self.run_gate(key, ctx, GateKind::Green).await?;
        for r in &results {
            self.gate_event(key, ctx, r)?;
            if !r.ok { ctx.feedback.push(format!("{} failed:\n{}", r.name, r.output)); }
        }
        if !ctx.feedback.is_empty() {
            let rounds = self.profile.routes.bounds(ctx.route()).map_or(u32::MAX, |(_, r)| r);
            if ctx.route.is_some() && ctx.planning_rounds >= rounds {
                return self.promote(ctx, workflow::Trigger::GatesExhausted { rounds });
            }
            return Ok(IssueState::Planning);
        }
        if let Some(t) = self.work_trigger(ctx).await? {
            return self.promote(ctx, t);
        }
        match ctx.route() {
            Route::Quick => self.before_pr(key, ctx),
            Route::Standard | Route::Full => self.after_gates(ctx),
        }
    }

    /// The routes this run may take: its package's, minus the profile's forbidden ones. A run
    /// without a package is the team's, which allows every route.
    pub(crate) fn routes(&self, ctx: &Ctx) -> Result<Vec<Route>> {
        let mut forbid = self.profile.routes.forbid.clone();
        // A floor that always checks the plan allows only the route that has one (workflows.md).
        if self.profile.checks_floor.plan_approve == Some(crate::packages::PlanApprove::Always) {
            forbid.extend([Route::Quick, Route::Standard]);
        }
        let forbid = &forbid;
        Ok(match &ctx.package {
            Some(s) => s.package(&self.root)?.allowed_routes(forbid),
            None => Route::ALL.into_iter().filter(|r| !forbid.contains(r)).collect(),
        })
    }

    /// ADR 0022: green work on a light route too big for it (over `max_diff_lines`), or on `quick`
    /// touching a must-read hunk (review.md's tier rules, from the diff alone so a worker's run
    /// is checked too). Runs without a route of their own are never promoted.
    async fn work_trigger(&self, ctx: &Ctx) -> Result<Option<workflow::Trigger>> {
        let (Some(route), Some(base)) = (ctx.route, ctx.main.base_sha.as_ref()) else { return Ok(None) };
        let Some((max, _)) = self.profile.routes.bounds(route) else { return Ok(None) };
        let diff = self.executor(ctx)?.diff(&Self::wt(ctx)?, base, false).await?;
        let rules = self.repo(ctx).map(|r| r.review_tiers.clone()).unwrap_or_default();
        let hunks = crate::tiers::classify(&diff, &rules, &BTreeMap::new());
        let must_read = hunks.iter().find(|h| h.tier == crate::tiers::Tier::MustRead).map(|h| h.id.as_str());
        Ok(workflow::work_trigger(route, workflow::changed_lines(&diff), max, must_read))
    }

    /// Move the run to a heavier route and plan again on it, keeping its committed work, with the
    /// trigger as feedback (ADR 0022). Nothing heavier allowed escalates, as before routes.
    pub(crate) fn promote(&self, ctx: &mut Ctx, trigger: workflow::Trigger) -> Result<IssueState> {
        let from = ctx.route();
        let pick = if let workflow::Trigger::Member(r) = trigger { Some(r) } else { None };
        let Some(to) = workflow::promote(from, &self.routes(ctx)?, pick) else {
            bail!("{trigger} on the {from} route, and no heavier route is allowed for this run");
        };
        ctx.save_events.push(("route_promoted", json!({"from": from, "to": to, "trigger": trigger.to_string()})));
        ctx.route = Some(to);
        ctx.planning_rounds = 0;
        ctx.feedback.push(format!("This run moved from the {from} route to {to} because {trigger}. \
            The work so far is committed in /work: keep what is right and finish the rest."));
        Ok(IssueState::Planning)
    }

    /// The run's user checks (ADR 0004): its package's, else the built-in ones (`big_only` plan
    /// check, the profile's `review_before_pr`, PR monitoring), never below the check floor. A
    /// package below the floor is refused.
    pub(crate) fn checks(&self, ctx: &Ctx) -> Result<crate::packages::RunChecks> {
        let builtin = crate::packages::RunChecks { plan_approve: crate::packages::PlanApprove::BigOnly,
            local_review: self.profile.vcs_defaults.review_before_pr, remote_review: true };
        let floor = &self.profile.checks_floor;
        let declared = match &ctx.package {
            Some(s) => { let p = s.package(&self.root)?; p.keeps_floor(floor)?; p.checks.unwrap_or_default() }
            None => Default::default(),
        };
        Ok(declared.resolve(builtin, floor))
    }

    /// PR_DRAFT, or LOCAL_REVIEW first when the run's checks want the branch looked at before a push.
    pub(crate) fn before_pr(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        if !self.checks(ctx)?.local_review {
            return Ok(IssueState::PrDraft);
        }
        self.compute_tiers(ctx);
        ctx.local_review_since = Some(db::now());
        ctx.inbox = Some(self.inbox_add(key, "local_review", &format!("{key}: code ready, review before PR"),
            json!({"how": "check the Code review tab; answer `approve` to push, or give corrections",
                "pr": ctx.main.pr, "continues": ctx.existing_pr.is_some(), "incremental": ctx.main.pushed_sha.is_some(),
                "must_read": ctx.tiers.iter().filter(|h| h.tier == crate::tiers::Tier::MustRead).count(),
                "findings": ctx.self_review.as_ref().map_or(0, |s| s.findings.len())}))?);
        Ok(IssueState::LocalReview)
    }

    /// ADR 0018's entry measure: minutes from the `local_review` card to my answer.
    fn local_review_answered(&self, key: &str, ctx: &mut Ctx, verdict: &str) -> Result<()> {
        if let Some(since) = ctx.local_review_since.take() {
            let must_read = ctx.tiers.iter().filter(|h| h.tier == crate::tiers::Tier::MustRead).count();
            self.event(key, "local_review_answered", json!({"verdict": verdict, "secs": db::now() - since,
                "hunks": ctx.tiers.len(), "must_read": must_read}))?;
        }
        Ok(())
    }

    /// ADR 0018 tiers of the primary repo's branch against its base, from this machine's
    /// worktree. What can't be computed is said in `tiers_missing`, never silently left out.
    pub(crate) fn compute_tiers(&self, ctx: &mut Ctx) {
        ctx.tiers.clear();
        ctx.tiers_missing.clear();
        ctx.trace = None;
        ctx.tiers_version = crate::tiers::VERSION;
        // A PR review: the pinned pass's commits in the source checkout on this machine (its
        // worktree may be on a worker). Someone else's PR has no chunks, so no trace.
        if let Some(r) = ctx.review.as_ref().filter(|r| !r.head.is_empty()) {
            let (head, base) = (r.head.clone(), r.merge_base.clone());
            let Some(src) = ctx.main.source.clone().filter(|s| s.is_dir()) else {
                ctx.tiers_missing.push("risk tiers: no checkout of this PR on this machine".into());
                return;
            };
            let rules = self.repo(ctx).map(|r| r.review_tiers.clone()).unwrap_or_default();
            let diff = match git::review_diff(&src, &base, &head) {
                Ok(d) => d,
                Err(e) => { ctx.tiers_missing.push(format!("risk tiers: {e:#}")); return; }
            };
            let mut facts = BTreeMap::new();
            for (file, old_path) in diff_paths(&diff) {
                let old_text = git::show_file(&src, &base, &old_path);
                facts.insert(file.clone(), crate::tiers::FileFacts {
                    old_lines: Some(old_text.as_deref().map_or(0, |t| t.lines().count())), new_text: git::show_file(&src, &head, &file), old_text });
            }
            ctx.tiers = crate::tiers::classify(&diff, &rules, &facts);
            crate::tiers::mark_reviewed(&mut ctx.tiers, &ctx.reviewed);
            ctx.tiers_missing.push("trace: not available (someone else's PR has no chunks)".into());
            let none = crate::tiers::signals_unavailable(&diff);
            if !none.is_empty() { ctx.tiers_missing.push(format!("structure signals: not available for {}", none.join(", "))); }
            return;
        }
        // The same base as the app's diff: after a push, only what came since it (ADR 0039 §0).
        let base = ctx.main.pushed_sha.clone().or(ctx.main.base_sha.clone());
        let (Some(wt), Some(base)) = (ctx.main.worktree.clone().filter(|w| w.is_dir()), base) else {
            ctx.tiers_missing.push("risk tiers: the branch isn't checked out on this machine".into());
            return;
        };
        let rules = self.repo(ctx).map(|r| r.review_tiers.clone()).unwrap_or_default();
        let diff = match git::review_diff(&wt, &base, "HEAD") {
            Ok(d) => d,
            Err(e) => { ctx.tiers_missing.push(format!("risk tiers: {e:#}")); return; }
        };
        let mut facts = BTreeMap::new();
        for (file, old_path) in diff_paths(&diff) {
            let old_text = git::show_file(&wt, &base, &old_path);
            facts.insert(file.clone(), crate::tiers::FileFacts {
                old_lines: Some(old_text.as_deref().map_or(0, |t| t.lines().count())), new_text: std::fs::read_to_string(wt.join(&file)).ok(), old_text });
        }
        ctx.tiers = crate::tiers::classify(&diff, &rules, &facts);
        crate::tiers::mark_reviewed(&mut ctx.tiers, &ctx.reviewed);
        match trace_of(ctx, &wt, &base, &diff) {
            Ok(Some(t)) => {
                // A tool-verified `skip` (whitespace only) needs no test.
                for h in ctx.tiers.iter_mut().filter(|h| h.tier != crate::tiers::Tier::Skip && !h.reasons.iter().any(|r| r.starts_with("lockfile")) && t.untraced.contains(&h.id)) {
                    h.tier = crate::tiers::Tier::MustRead;
                    h.rule = None;
                    h.reasons.push("not explained by any test".into());
                    h.rank = crate::tiers::rank_of(&h.reasons);
                }
                ctx.trace = Some(t);
            }
            Ok(None) => ctx.tiers_missing.push("trace: not available (the run built no chunks)".into()),
            Err(e) => ctx.tiers_missing.push(format!("trace: not available ({e:#})")),
        }
        let none = crate::tiers::signals_unavailable(&diff);
        if !none.is_empty() { ctx.tiers_missing.push(format!("structure signals: not available for {}", none.join(", "))); }
        if !ctx.peers.is_empty() { ctx.tiers_missing.push("risk tiers: only the primary repo's hunks are tiered".into()); }
    }

    /// Whether the job a run waits with could start now, on the model its role has now.
    fn quota_available(&self, ctx: &mut Ctx) -> Result<bool> {
        // A wait stored without its role, or a role that can't be read: the job itself says what it needs.
        let Some(agent) = ctx.quota_role.as_deref().and_then(|r| self.role_agent(ctx, r).ok()) else { return Ok(true) };
        let codex = crate::config::is_codex(&agent.model);
        let states = self.cred_states()?;
        if pool::select(&self.creds, Some(codex), &states, &self.running.lock().unwrap(), None, db::now()).is_some() {
            return Ok(true);
        }
        // The login went, or the role's provider changed, while the run waited: asked for once.
        if let (Some(why), Some(s)) = (pool::login_problem(&self.creds, codex, &states), ctx.suspension.as_mut()) {
            if s.reason != why {
                self.ask_login(codex, &why)?;
                s.reason = why;
            }
        }
        Ok(false)
    }

    pub(super) async fn waiting_for_me(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<IssueState> {
        use IssueState::*;
        let Some(answer) = ctx.inbox.as_deref().map(|id| self.inbox_answer(id)).transpose()?.flatten() else {
            return Ok(state);
        };
        ctx.inbox = None;
        let a = answer.trim();
        // The plan screen's structured answer: approve keeps the answers for the jobs; comments
        // or applied suggestions go back to the manager as one feedback text.
        let plan_text;
        let a = match (state == PlanReview).then(|| plan_answer(a)).flatten() {
            Some(p) => {
                if p.approve {
                    if !p.answers.is_empty() {
                        ctx.answers.extend(p.answers.iter().cloned());
                        if let Some(b) = ctx.brief.as_mut().and_then(Value::as_object_mut) {
                            b.insert("member_answers".into(), json!(p.answers));
                        }
                    }
                    "approve"
                } else {
                    plan_text = p.text;
                    plan_text.as_str()
                }
            }
            None => a,
        };
        if state == Escalated {
            // An explicit retry/direction (or `peers:`) grants another bounded attempt: a fresh
            // budget for a lead, one more replan for the team (its rounds also catch replan loops).
            // A run escalated by the cap holds MAX + 1 (planning() counts before it checks).
            ctx.planning_rounds = if ctx.route() != Route::Full {
                0
            } else { ctx.planning_rounds.min(MAX_PLANNING_ROUNDS).saturating_sub(1) };
            // ADR 0021: and the chunk's loops and lead one more go.
            ctx.chunk_rounds.clear();
            ctx.chunk_lead.calls = ctx.chunk_lead.calls.saturating_sub(1);
        }
        if matches!(state, NeedsInfo | PlanReview | Escalated) && ctx.review.is_none() {
            if let Some(parsed) = peers::parse_answer(a) {
                return self.answer_peers(key, state, ctx, parsed?).await;
            }
        }
        // Where the refusals that ask for it reach the requester: the plan card and an escalation.
        if matches!(state, PlanReview | Escalated) && ctx.review.is_none() && ctx.repo.is_some() && !ctx.peers.is_empty() {
            if let Some(repo) = peers::parse_readonly(a) {
                return self.answer_readonly(key, ctx, &repo?);
            }
        }
        // ADR 0022: a member's `route: <r>` moves the run to a heavier route and plans again.
        if matches!(state, LocalReview | Escalated) && ctx.review.is_none() && ctx.repo.is_some() {
            if let Some(r) = a.strip_prefix("route:") {
                let pick = r.parse::<Route>().map_err(anyhow::Error::msg)?;
                return self.promote(ctx, workflow::Trigger::Member(pick));
            }
        }
        // ADR 0021: the chunk lead escalated: a direction goes back to it with the chunk's state;
        // a retry reruns the step.
        if state == Escalated && std::mem::take(&mut ctx.chunk_lead.escalated) {
            if a.eq_ignore_ascii_case("retry") {
                ctx.chunk_lead.stuck = None;
            } else if !a.eq_ignore_ascii_case("stop") {
                ctx.chunk_lead.answer = Some(a.into());
                return Ok(Chunks);
            }
        }
        // The stored prev only matters to a retry or a review's answer.
        let prev = if a.eq_ignore_ascii_case("retry") || ctx.review.is_some() { self.load(key)?.1 } else { None };
        let facts = workflow::AnswerFacts { track: ctx.track(), repo_known: ctx.repo.is_some(), untouched: Self::untouched(ctx), prev };
        let d = workflow::answer(state, a, facts);
        if state == LocalReview {
            // The card's `approve` opens no hunk: with must-read hunks it can't approve (ADR 0018).
            let unopened = crate::tiers::unopened(&ctx.tiers, &[]);
            if d.next == PrDraft && !unopened.is_empty() {
                let why = format!("approval refused: open the {} must-read hunk(s) in the Code review tab and approve there", unopened.len());
                self.event(key, "approval_refused", json!({"unopened": unopened}))?;
                ctx.note = Some(why.clone());
                ctx.inbox = Some(self.inbox_add(key, "local_review", &format!("{key}: code ready, review before PR"),
                    json!({"how": why, "pr": ctx.main.pr}))?);
                return Ok(LocalReview);
            }
            self.local_review_answered(key, ctx, if d.next == PrDraft { "approve" } else { "request_changes" })?;
        }
        ctx.answers.extend(d.answer);
        ctx.feedback.extend(d.feedback);
        if state == Escalated { self.ask_again(key, ctx, d.next)?; }
        Ok(d.next)
    }

    /// A retry back into a state that waits for the member: the escalation closed its card, so
    /// the same question is put again.
    fn ask_again(&self, key: &str, ctx: &mut Ctx, state: IssueState) -> Result<()> {
        let kind = match state {
            IssueState::NeedsInfo => "needs_info",
            IssueState::PlanReview => "plan_review",
            IssueState::LocalReview => "local_review",
            IssueState::MyReview => "pr_review",
            _ => return Ok(()),
        };
        let (title, body): (String, String) = self.db(|c| Ok(c.query_row(
            "SELECT title, body_json FROM inbox WHERE team_id=?1 AND kind=?2 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            params![key, kind], |r| Ok((r.get(0)?, r.get(1)?)))?)).with_context(|| format!("no earlier {kind} card to put again"))?;
        ctx.inbox = Some(self.inbox_add(key, kind, &title, serde_json::from_str(&body)?)?);
        Ok(())
    }
}
