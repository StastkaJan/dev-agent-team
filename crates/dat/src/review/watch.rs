use super::*;

impl App {
    /// New commits → another pass (incremental); merged/declined → done.
    /// The pass's browser check didn't run because its skill was missing, and the skill resolves
    /// now (committed, or the local profile's copy, ADR 0030); not after a light review.
    pub(super) fn uat_now_possible(&self, ctx: &mut Ctx) -> Result<bool> {
        let r = Self::rv(ctx)?.clone();
        if r.stage == "light_done" { return Ok(false) }
        // Re-run, still waiting for CI or the testing URL: try again every PR_CHECK_SECS until `uat.wait`.
        if r.uat["done"] == false {
            if db::now() < ctx.next_check { return Ok(false) }
            ctx.next_check = db::now() + PR_CHECK_SECS;
            return Ok(true);
        }
        let repo = self.repo(ctx)?.clone();
        let Some(cfg) = crate::uat::parse(&serde_json::to_value(&repo.uat)?)? else { return Ok(false) };
        // Reset by an interrupted re-run (e.g. it escalated): try again.
        if r.uat.is_null() && cfg.on_track("review") { return Ok(true) }
        if !r.uat["not_run"].as_str().is_some_and(|w| w.starts_with("skill ")) { return Ok(false) }
        let Some(skill) = cfg.skill.as_deref() else { return Ok(false) };
        Ok(self.uat_skill(ctx, skill)?.is_some())
    }

    /// Reviews whose pass activated before tiers (or ADR 0039's parts) existed get them once,
    /// here (saved with the step).
    pub(super) fn backfill_tiers(&self, ctx: &mut Ctx) {
        let never = ctx.tiers.is_empty() && ctx.tiers_missing.is_empty();
        let old = !ctx.tiers.is_empty() && ctx.tiers_version < crate::tiers::VERSION;
        if never || old { self.compute_tiers(ctx); }
    }

    pub(crate) async fn review_watch(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        self.backfill_tiers(ctx);
        // A review submitted while watching (e.g. Approve after the first pass) still gets posted.
        let reviews = self.pending_reviews(key)?;
        if !reviews.is_empty() {
            return self.post_reviews(key, ctx, IssueState::ReviewWatch, reviews).await;
        }
        if db::now() < ctx.next_check {
            return Ok(IssueState::ReviewWatch);
        }
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let r = Self::rv(ctx)?.clone();
        let info = Vcs::for_repo(&self.root, &repo)?.pr_info(&repo, &name, r.info.id).await?;
        ctx.next_check = db::now() + PR_CHECK_SECS;
        Self::rv(ctx)?.info = info.clone();
        if info.state != "OPEN" {
            ctx.note = Some(format!("PR {}", info.state.to_lowercase()));
            ctx.inbox = None;
            return Ok(IssueState::Done);
        }
        let last = r.last_reviewed.unwrap_or_default();
        if !info.head.is_empty() && !last.starts_with(&info.head) {
            self.event(key, "pr_updated", json!({"head": info.head}))?;
            return Ok(IssueState::ReviewContext);
        }
        Ok(IssueState::ReviewWatch)
    }

    /// `review.auto`: every new review request goes to the team.
    pub async fn poll_reviews(&self) -> Result<()> {
        if !self.profile.review.auto {
            return Ok(());
        }
        let (found, errors) = all_requests(&self.root, &self.profile).await;
        for (name, e) in errors {
            eprintln!("review requests {name}: {e}");
        }
        for (name, info) in found {
            let key = review_key(&name, info.id);
            let known = self.db(|c| {
                Ok(c.query_row("SELECT 1 FROM issues WHERE key = ?1", [&key], |_| Ok(())).optional()?.is_some())
            })?;
            if !known {
                self.start_default_run(|c| enqueue_review(c, &name, &info, "auto"))?;
            }
        }
        Ok(())
    }
}
