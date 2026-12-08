use super::*;

impl App {
    pub(crate) fn draft_ready(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let kept = Self::rv(ctx)?.carried.len();
        if kept > 0 {
            // The fallible reads come first: an error leaves my comments carried for the retry.
            // From this machine's pinned pass: a worker review's worktree isn't here.
            let anchors = new_side_lines(&Self::snapshot(ctx)?.full.diff);
            let r = Self::rv(ctx)?;
            for (i, c) in std::mem::take(&mut r.carried).into_iter().enumerate() {
                let anchor = match anchors.get(c["file"].as_str().unwrap_or_default()) {
                    None => "outside_diff",
                    Some(lines) if c["line"].as_u64().is_some_and(|l| lines.contains(&l)) => "line",
                    Some(_) => "file",
                };
                r.findings.push(json!({"id": format!("carried-{}", i + 1), "file": c["file"], "line": c["line"],
                    "comment": c["text"], "severity": "nit", "source": "carried", "carried_from": c["from"],
                    "anchor": anchor}));
            }
        }
        let r = Self::rv(ctx)?.clone();
        let major = r.findings.iter().filter(|f| blocks(f)).count();
        let mut summary = format!(
            "{major} blocker/major + {} nit after {} rounds (new per round: {:?}); CI {}.",
            r.findings.len() - major, r.round, r.new_per_round, r.ci
        );
        if self.is_light(ctx)? {
            summary = format!("{major} blocker/major + {} nit in one light pass; CI {}. {}",
                r.findings.len() - major, r.ci,
                ctx.lead_output.as_ref().and_then(|o| o["summary"].as_str()).unwrap_or_default());
        }
        if r.saturated {
            summary.push_str(" Still finding issues at the round cap: the PR probably needs rework.");
        }
        if !r.unread.is_empty() {
            summary.push_str(&format!(" Never opened: {}.", r.unread.join(", ")));
        }
        let outside = r.findings.iter().filter(|f| f["anchor"] == "outside_diff").count();
        if outside > 0 {
            summary.push_str(&format!(" {outside} finding(s) point outside the diff and won't be posted inline."));
        }
        if kept > 0 {
            summary.push_str(&format!(" {kept} of my comment(s) carried over from the earlier review, which wasn't posted because the PR changed."));
        }
        if let Some(why) = r.uat["not_run"].as_str() {
            summary.push_str(&format!(" Browser check not run: {why}."));
        }
        let still_open = open_previous(&r).len();
        if still_open > 0 {
            summary.push_str(&format!(" {still_open} earlier comment(s) still open."));
        }
        ctx.inbox = Some(self.inbox_add(key, "pr_review", &format!("{key}: review drafted — {}", r.info.title),
            json!({"url": r.info.url, "summary": summary, "findings": r.findings, "still_open": open_previous(&r), "models": self.models_used(key)?, "quota": self.quota_used(key)?,
                   "how": "open the issue's Code review tab to edit and submit; `skip` = don't post"}))?);
        Ok(IssueState::MyReview)
    }

    /// Waits for my review from the app; `post` / `skip` also work on the inbox card.
    pub(crate) async fn my_review(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        self.backfill_tiers(ctx);
        // Browser-check findings left unverified (e.g. the hand-off back to the loop failed): verify them.
        let r = Self::rv(ctx)?;
        if r.stage == "verify" && !r.candidates.is_empty() {
            ctx.inbox = None;
            self.db(|c| {
                c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='pr_review' AND state='open'", [key])?;
                Ok(())
            })?;
            return Ok(IssueState::ReviewLoop);
        }
        if self.uat_now_possible(ctx)? {
            // The browser check was skipped for a missing skill that is there now: run it, and
            // let the verifier see what it found before the review comes back to me.
            if Self::rv(ctx)?.uat["done"] == true { Self::rv(ctx)?.uat = Value::Null; }
            // The review is already mine: a check that can't run is said in it, not escalated.
            if let Err(e) = self.review_uat(key, ctx).await {
                let Some(b) = e.downcast_ref::<crate::flow::Blocked>() else { return Err(e) };
                Self::rv(ctx)?.uat = json!({"since": db::now(), "done": true, "not_run": format!("blocked: {}", b.summary)});
                self.save_ctx(key, ctx)?;
            }
            let r = Self::rv(ctx)?;
            if !r.candidates.is_empty() {
                r.stage = "verify".into();
                ctx.inbox = None;
                self.db(|c| {
                    c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='pr_review' AND state='open'", [key])?;
                    Ok(())
                })?;
                return Ok(IssueState::ReviewLoop);
            }
        }
        if let Some(a) = ctx.inbox.as_deref().map(|id| self.inbox_answer(id)).transpose()?.flatten() {
            match a.trim() {
                v @ ("skip" | "post") => self.submit_drafts(key, ctx, if v == "post" { "comment" } else { "skip" })?,
                _ => ctx.inbox = None,
            }
        }
        let reviews = self.pending_reviews(key)?;
        if reviews.is_empty() {
            return Ok(IssueState::MyReview);
        }
        self.post_reviews(key, ctx, IssueState::MyReview, reviews).await
    }

    /// The pr_review card's `post` / `skip` becomes a submission like the app's, in the same
    /// transaction that lets go of the card: a failed post can't lose it.
    fn submit_drafts(&self, key: &str, ctx: &mut Ctx, verdict: &str) -> Result<()> {
        let r = Self::rv(ctx)?;
        let comments: Vec<Value> = r.findings.iter()
            .map(|f| json!({"file": f["file"], "line": f["line"], "text": f["comment"],
                "source": if f["source"] == "carried" { "me" } else { "team" }}))
            .collect();
        let answer = json!({"verdict": verdict, "summary": "", "head": r.head, "comments": comments});
        ctx.inbox = None;
        let json = serde_json::to_string(ctx)?;
        let now = db::now();
        self.db(|c| {
            let tx = write_tx(c)?;
            tx.execute(
                "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at, answered_at, answer_json)
                 VALUES (?1, ?2, 'review', ?3, '{}', 'answered', ?4, ?4, ?5)",
                params![format!("{key}-review-card-{now}"), key, format!("{key}: your review"), now, answer.to_string()],
            )?;
            tx.execute("UPDATE issues SET ctx = ?2 WHERE key = ?1", params![key, json])?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Every submitted review, oldest first: "Comment only" then "Approve" posts both. Each
    /// stays open until its outcome is saved with the state it leads to, so a forge outage
    /// keeps it for the retry and a crash right after can't strand the run in `from`, the
    /// state it stays in when nothing moves the issue on.
    pub(super) async fn post_reviews(&self, key: &str, ctx: &mut Ctx, from: IssueState, reviews: Vec<(String, Value)>) -> Result<IssueState> {
        let mut state = from;
        for (id, review) in reviews {
            let head = Self::rv(ctx)?.head.clone();
            state = match review["verdict"].as_str().unwrap_or("") {
                // A skip of an earlier pass (or of an unknown one) says nothing about this one.
                "skip" if review["head"].as_str() != Some(head.as_str()) => {
                    self.finish_review(key, ctx, &id, from, state)?;
                    self.event(key, "review_ignored", json!({"verdict": "skip", "reviewed": review["head"], "now": head}))?;
                    continue;
                }
                "skip" => self.pass_done(key, ctx, "skipped")?,
                v => {
                    let comments = review["comments"].as_array().cloned().unwrap_or_default();
                    let actions = review["previous_actions"].as_array().cloned().unwrap_or_default();
                    self.post_review(key, ctx, &id, v, review["head"].as_str(), &comments, &actions).await?
                }
            };
            self.finish_review(key, ctx, &id, from, state)?;
            self.event(key, "review", review)?;
            // Done, or a refused (stale) submission: the rest waits for the next step.
            if state != IssueState::ReviewWatch { break; }
        }
        Ok(state)
    }

    /// Inline comments only (no summary comment); team-drafted ones carry the prefix.
    /// `head` is the PR head the submission was made on; none (saved by an older version) may
    /// be any earlier pass's, so it's refused like a stale one.
    #[allow(clippy::too_many_arguments)]
    async fn post_review(&self, key: &str, ctx: &mut Ctx, id: &str, verdict: &str, head: Option<&str>, comments: &[Value], actions: &[Value]) -> Result<IssueState> {
        if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
        let r = Self::rv(ctx)?;
        let live = r.info.head.clone();
        let moved = !live.is_empty() && !r.head.starts_with(&live);
        if head != Some(r.head.as_str()) || moved {
            return self.refuse_stale(key, ctx, verdict, head, &live, moved, comments);
        }
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let vcs = Vcs::for_repo(&self.root, &repo)?;
        let r = Self::rv(ctx)?.clone();
        let anchors = new_side_lines(&Self::snapshot(ctx)?.full.diff);
        let prefix = &self.profile.review.comment_prefix;
        let mut skipped = vec![];
        for c in comments {
            let file = c["file"].as_str().unwrap_or_default();
            let body = c["text"].as_str().unwrap_or_default().trim();
            let Some(lines) = anchors.get(file).filter(|_| !body.is_empty()) else {
                skipped.push(c.clone());
                continue;
            };
            let line = c["line"].as_u64().filter(|l| lines.contains(l));
            let text = if c["source"] == "team" { format!("{prefix}{body}") } else { body.to_string() };
            let mut rec = json!({"file": file, "line": line, "text": text});
            let same = |p: &Value| p["file"] == rec["file"] && p["line"] == rec["line"] && p["text"] == rec["text"];
            if Self::rv(ctx)?.posted.iter().any(same) {
                continue; // resumed after a crash mid-posting
            }
            // A team draft the member didn't edit that repeats an open earlier comment: not posted.
            if let Some(p) = duplicate_of_open(&r, c, line) {
                self.event(key, "comment_deduped", json!({"file": file, "line": line, "previous": p}))?;
                continue;
            }
            let posted = vcs.post_comment(&repo, &name, r.info.id, &r.head, file, line, &text).await?;
            rec["vcs_id"] = json!(posted.id);
            rec["thread_id"] = json!(posted.thread);
            Self::rv(ctx)?.posted.push(rec);
            self.save_ctx(key, ctx)?;
        }
        // The member's choice per open earlier comment (ADR 0031): `reply` on its thread, or
        // `resolve` it; `leave` (or nothing) posts nothing. Done ones are remembered across a crash.
        for a in actions {
            let (Some(pid), Some(action)) = (a["id"].as_str(), a["action"].as_str()) else { continue };
            let Some(p) = r.previous.iter().find(|p| p["id"] == pid) else { continue };
            let thread = p["thread_id"].as_str().unwrap_or_default();
            let done = format!("{pid}:{action}");
            if thread.is_empty() || action == "leave" || Self::rv(ctx)?.previous_done.contains(&done) { continue; }
            match action {
                "reply" => {
                    let text = a["text"].as_str().map(str::trim).filter(|t| !t.is_empty()).unwrap_or("Still not addressed.");
                    vcs.reply(&repo, &name, r.info.id, thread, text).await?;
                }
                "resolve" => vcs.resolve(&repo, &name, r.info.id, thread).await?,
                _ => continue,
            }
            Self::rv(ctx)?.previous_done.push(done);
            self.save_ctx(key, ctx)?;
        }
        if matches!(verdict, "approve" | "request_changes") && r.verdict_set.as_deref() != Some(id) {
            vcs.set_review(&repo, &name, r.info.id, &r.head, verdict).await?;
            Self::rv(ctx)?.verdict_set = Some(id.to_string());
            self.save_ctx(key, ctx)?;
        }
        self.event(key, "review_posted", json!({"verdict": verdict, "posted": Self::rv(ctx)?.posted.len(),
            "skipped": skipped, "url": r.info.url}))?;
        self.pass_done(key, ctx, verdict)
    }

    /// A submission made on another head than the PR's: posting it would put comments and a
    /// verdict on code I didn't review. Nothing is posted; my comments come back as drafts.
    #[allow(clippy::too_many_arguments)]
    fn refuse_stale(&self, key: &str, ctx: &mut Ctx, verdict: &str, sub_head: Option<&str>, live: &str, moved: bool, comments: &[Value]) -> Result<IssueState> {
        // Team drafts come back with the next pass's findings; only mine are carried.
        let kept: Vec<Value> = comments.iter()
            .filter(|c| c["source"] != "team" && !c["text"].as_str().unwrap_or_default().trim().is_empty())
            .map(|c| json!({"file": c["file"], "line": c["line"], "text": c["text"], "from": sub_head}))
            .collect();
        let n = kept.len();
        // A retry after a failed refusal (the submission is still open) carries them once.
        let carried = &mut Self::rv(ctx)?.carried;
        for c in kept {
            if !carried.contains(&c) { carried.push(c); }
        }
        self.event(key, "review_stale", json!({"reviewed": sub_head, "now": live, "kept": n, "verdict": verdict}))?;
        let short = |h: &str| h.chars().take(12).collect::<String>();
        let now = if moved { live.to_string() } else { Self::rv(ctx)?.head.clone() };
        let made_on = sub_head.map_or("an unknown head".into(), short);
        ctx.note = Some(format!("your {verdict} was made on {made_on} but the PR is now at {}: nothing posted; \
            {n} comment(s) kept as drafts for the next review", short(&now)));
        // Also a card drafted by an attempt that crashed before its state was saved.
        ctx.inbox = None;
        self.db(|c| {
            c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='pr_review' AND state='open'", [key])?;
            Ok(())
        })?;
        if moved {
            return Ok(IssueState::ReviewContext);
        }
        self.draft_ready(key, ctx)
    }

    fn pass_done(&self, key: &str, ctx: &mut Ctx, how: &str) -> Result<IssueState> {
        // ADR 0039 §4: the parts this pass showed are omitted from later passes while unchanged.
        // A skipped pass was not read, so it doesn't count.
        if how != "skipped" {
            let seen: Vec<String> = crate::tiers::fingerprints(&ctx.tiers).collect();
            ctx.reviewed.extend(seen);
        }
        let r = Self::rv(ctx)?;
        r.last_reviewed = Some(r.head.clone());
        ctx.inbox = None; // the pr_review card closes with the state change
        ctx.note = Some(format!("review {how}; watching for new commits"));
        ctx.next_check = db::now() + PR_CHECK_SECS;
        self.db(|c| {
            c.execute("UPDATE findings SET status='closed' WHERE team_id=?1 AND status='draft'", [key])?;
            Ok(())
        })?;
        Ok(IssueState::ReviewWatch)
    }
}
