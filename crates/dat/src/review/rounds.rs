use super::*;

impl App {
    /// Rounds of review → verify until a round adds nothing and every changed
    /// file was opened (§3.5 stop rule). Progress is saved after every job.
    pub(crate) async fn review_loop_rounds(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let rules = self.profile.review.clone();
        loop {
            if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
            let r = Self::rv(ctx)?.clone();
            let snap = Self::snapshot(ctx)?;
            let diff = snap.pass().diff.clone();
            let mut changed: Vec<String> = snap.pass().changed.iter().filter(|f| !ignored(f)).cloned().collect();

            if r.stage == "verify" {
                if self.verify_round(key, ctx, &diff).await? { return Ok(IssueState::Done); }
                let r = Self::rv(ctx)?;
                let new = r.new_per_round.last().copied().unwrap_or(0);
                r.unread = changed.iter().filter(|f| !r.read.contains(*f)).cloned().collect();
                r.round += 1;
                r.stage.clear();
                r.job_idx = 0;
                let stop = stop_after(r.round, rules.min_rounds, rules.max_rounds, new, r.unread.len());
                let event = json!({"round": r.round, "new": new, "unread": r.unread, "kept": r.findings.len()});
                self.event(key, "review_round", event)?;
                if let Some(saturated) = stop {
                    if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
                    Self::rv(ctx)?.saturated = saturated;
                    return self.draft_ready(key, ctx);
                }
                self.save_ctx(key, ctx)?;
                continue;
            }

            // The browser check joins the first round it can run in (CI green, a testing URL).
            self.review_uat(key, ctx).await?;
            let r = Self::rv(ctx)?.clone();
            let mut jobs: Vec<(&str, &str, &str)> = vec![];
            if r.round == 0 {
                jobs.extend(LENSES.iter().map(|(l, f)| ("code_reviewer", *l, *f)));
                if security_relevant(&diff) {
                    jobs.push(("code_reviewer", SECURITY.0, SECURITY.1));
                }
            } else {
                jobs.push(("gap_hunter", "gaps", "Whatever the earlier rounds missed."));
            }
            if !changed.is_empty() {
                let n = changed.len();
                changed.rotate_left(r.round as usize % n); // a different reading order each round
            }
            for (i, (role, lens, focus)) in jobs.iter().enumerate().skip(r.job_idx) {
                if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
                let later = r.round > 0;
                let input = json!({
                    "lens": lens, "focus": focus, "pr": Self::pr_json(&r), "ticket": Self::ticket_json(&r),
                    "ci": r.ci, "checks": r.checks, "diff": diff, "changed_files": changed, "incremental": r.since.is_some(),
                    "revisions": Self::revisions(&r), "previous": r.previous,
                    "known": if later { r.findings.iter().map(brief).collect() } else { vec![] },
                    "rejected": if later { r.rejected.iter().map(brief).collect() } else { vec![] },
                    "unread_files": if later { r.unread.clone() } else { vec![] },
                });
                let out = self.agent(key, ctx, role, input).await?;
                let stream = out["_job"].as_str().map(|j| self.root.join("data/jobs").join(j).join("stream.jsonl"));
                let read = stream.and_then(|p| std::fs::read_to_string(p).ok()).map(|s| files_read(&s)).unwrap_or_default();
                let rv = Self::rv(ctx)?;
                for mut f in out["payload"]["findings"].as_array().cloned().unwrap_or_default() {
                    f["source"] = json!(lens);
                    f["round"] = json!(rv.round);
                    rv.candidates.push(f);
                }
                rv.read.extend(read);
                for st in out["payload"]["previous_status"].as_array().cloned().unwrap_or_default() {
                    if let Some(id) = st["id"].as_str().filter(|id| rv.previous.iter().any(|p| p["id"] == *id)) {
                        rv.previous_status.insert(id.to_string(), json!({"status": st["status"], "note": st["note"]}));
                    }
                }
                rv.job_idx = i + 1;
                self.save_ctx(key, ctx)?;
            }
            Self::rv(ctx)?.stage = "verify".into();
            self.save_ctx(key, ctx)?;
        }
    }

    /// The review track's browser check (ADR 0030), for repos whose `uat.tracks` has `review`.
    /// Runs once per pass, in the first round where CI is green on the head and the CI bot's
    /// testing URL is there; gives up after `uat.wait`. Its findings join this round's candidates.
    pub(super) async fn review_uat(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        let repo = self.repo(ctx)?.clone();
        let Some(cfg) = crate::uat::parse(&serde_json::to_value(&repo.uat)?)? else { return Ok(()) };
        if !cfg.on_track("review") || Self::rv(ctx)?.uat["done"] == true { return Ok(()) }
        let now = db::now();
        let name = ctx.repo.clone().unwrap_or_default();
        let r = Self::rv(ctx)?.clone();
        let since = r.uat["since"].as_i64().unwrap_or(now);
        let give_up = now - since >= cfg.wait_secs() as i64;
        let not_run = |why: String| json!({"since": since, "done": true, "not_run": why});
        let decided: Option<Value> = 'check: {
            let Some(t) = &cfg.testing_url else { break 'check Some(not_run("no uat.testing_url (local mode runs on the issue track)".into())) };
            if let Some(sec) = t.pr_comment.requires_section.as_deref().filter(|s| !r.info.description.contains(*s)) {
                break 'check Some(not_run(format!("the PR body has no `{sec}`")));
            }
            let vcs = Vcs::for_repo(&self.root, &repo)?;
            if r.ci != "green" {
                let ci = vcs.ci(&repo, &name, &r.head).await?;
                if ci != Ci::Success {
                    break 'check give_up.then(|| not_run(format!("CI not green on the head within {} min", cfg.wait_secs() / 60)));
                }
            }
            match cfg.testing_urls(&vcs.pr_comments(&repo, &name, r.info.id).await?) {
                Err(why) if give_up || why.contains("not set") || why.contains("not on uat.hosts") => Some(not_run(why)),
                Err(_) => None,
                Ok(pages) => {
                    let context = json!({"title": r.info.title, "description": r.info.description});
                    let (findings, why) = self.run_uat(key, ctx, &cfg, &pages, context, None).await?;
                    let rv = Self::rv(ctx)?;
                    for mut f in findings {
                        f["round"] = json!(rv.round);
                        rv.candidates.push(f);
                    }
                    Some(json!({"since": since, "done": true, "not_run": why}))
                }
            }
        };
        Self::rv(ctx)?.uat = decided.unwrap_or_else(|| json!({"since": since, "done": false}));
        self.save_ctx(key, ctx)
    }

    pub(crate) async fn light_review(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let r = Self::rv(ctx)?.clone();
        if r.stage == "light_done" { return self.draft_ready(key, ctx); }
        let snap = Self::snapshot(ctx)?;
        let diff = snap.pass().diff.clone();
        let changed = snap.pass().changed.clone();
        let input = json!({
            "pr": Self::pr_json(&r), "ticket": Self::ticket_json(&r), "ci": r.ci, "checks": r.checks,
            "diff": diff, "changed_files": changed, "previous": r.previous,
            "incremental": r.since.is_some(), "revisions": Self::revisions(&r),
        });
        let sel = ctx.package.clone().context("light review without a package")?;
        // A finished reviewer's findings wait in `candidates` (`job_idx` counts reviewers),
        // so a restart doesn't run it again.
        let reviewers = [(sel.claude, "code_reviewer", "lead", "Claude"), (sel.codex, "codex_reviewer", "codex", "Codex")];
        for (i, (on, role, source, name)) in reviewers.into_iter().enumerate().skip(r.job_idx) {
            if !on { continue; }
            let summary = if role == "codex_reviewer" && !self.creds.iter().any(|c| c.codex) {
                "skipped, no Codex credential.".to_string()
            } else {
                let out = self.agent(key, ctx, role, input.clone()).await?;
                for mut f in out["payload"]["findings"].as_array().cloned().unwrap_or_default() {
                    f["source"] = json!(source);
                    Self::rv(ctx)?.candidates.push(f);
                }
                out["summary"].as_str().unwrap_or_default().to_string()
            };
            let before = ctx.lead_output.as_ref().and_then(|o| o["summary"].as_str()).map(|s| format!("{s} ")).unwrap_or_default();
            ctx.lead_output = Some(json!({"summary": format!("{before}{name}: {summary}")}));
            Self::rv(ctx)?.job_idx = i + 1;
            self.save_ctx(key, ctx)?;
        }
        if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
        let anchors = new_side_lines(&diff);
        let mut findings: Vec<Value> = vec![];
        // ponytail: dedupe by exact claim text; Claude and Codex word the same issue differently, so both drafts show.
        for mut f in std::mem::take(&mut Self::rv(ctx)?.candidates) {
            if findings.iter().any(|old| same_claim(old, &f)) { continue; }
            if !blocks(&f) && findings.iter().filter(|f| !blocks(f)).count() >= self.profile.review.max_nits { continue; }
            f["id"] = json!(format!("light-{}", findings.len() + 1));
            f["anchor"] = json!(match anchors.get(f["file"].as_str().unwrap_or_default()) {
                None => "outside_diff",
                Some(lines) if f["line"].as_u64().is_some_and(|l| lines.contains(&l)) => "line",
                Some(_) => "file",
            });
            f["comment"] = json!(format!("{}\n\n{}\n\n{}", f["claim"].as_str().unwrap_or_default(),
                f["evidence"].as_str().unwrap_or_default(), f["suggestion"].as_str().unwrap_or_default()));
            self.db(|c| {
                c.execute("INSERT OR REPLACE INTO findings (id, team_id, repo, source_role, json, verdict_severity, status)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'draft')",
                    params![format!("{key}-{}", f["id"].as_str().unwrap()), key, ctx.repo, f["source"].as_str(), f.to_string(), f["severity"].as_str()])?;
                Ok(())
            })?;
            findings.push(f);
        }
        let rv = Self::rv(ctx)?;
        rv.round = 1;
        rv.new_per_round = vec![findings.iter().filter(|f| blocks(f)).count()];
        rv.findings = findings;
        rv.stage = "light_done".into();
        self.save_ctx(key, ctx)?;
        self.draft_ready(key, ctx)
    }

    /// Each candidate in a fresh verifier context (real / relevant / important).
    pub(crate) async fn verify_round(&self, key: &str, ctx: &mut Ctx, diff: &str) -> Result<bool> {
        let anchors = new_side_lines(diff);
        let max_nits = self.profile.review.max_nits;
        {
            let r = Self::rv(ctx)?;
            while r.new_per_round.len() <= r.round as usize {
                r.new_per_round.push(0);
            }
        }
        loop {
            let r = Self::rv(ctx)?.clone();
            let Some(c) = r.candidates.first().cloned() else { return Ok(false) };
            if r.findings.iter().chain(&r.rejected).chain(&r.previous.iter().map(previous_as_finding).collect::<Vec<_>>()).any(|k| same_claim(k, &c)) {
                Self::rv(ctx)?.candidates.remove(0);
                self.save_ctx(key, ctx)?;
                continue;
            }
            let fid = format!("r{}-{}", r.round + 1, r.findings.len() + r.rejected.len() + 1);
            let input = json!({
                "finding": {"claim": c["claim"], "file": c["file"], "line": c["line"], "evidence": c["evidence"],
                            "suggestion": c["suggestion"], "severity": c["severity"]},
                "pr": Self::pr_json(&r), "ticket": Self::ticket_json(&r), "diff": diff,
                "revisions": Self::revisions(&r), "checks": r.checks,
                // Earlier posted comments, as `p…` ids: a candidate making one of their points is a duplicate.
                "known": r.findings.iter().map(brief).chain(r.previous.iter().map(|p| brief(&previous_as_finding(p)))).collect::<Vec<_>>(),
            });
            if self.review_closed(ctx).await? { return Ok(true); }
            let out = self.agent(key, ctx, "verifier", input).await?;
            let v = &out["payload"];
            let mut f = c.clone();
            f["id"] = json!(fid);
            f["severity"] = v["severity"].clone();
            f["verdict"] = v.clone();
            f["reason"] = v["reason"].clone();
            if let Some(file) = v["file"].as_str().filter(|s| !s.is_empty()) {
                f["file"] = json!(file);
                f["line"] = v["line"].clone();
            }
            let r = Self::rv(ctx)?;
            let nits = r.findings.iter().filter(|x| !blocks(x)).count();
            let dup = v["duplicate_of"].as_str().is_some_and(|d| !d.is_empty());
            let mut keep = v["real"] == true && v["relevant"] == true && !dup;
            if let Some(p) = v["duplicate_of"].as_str().filter(|d| r.previous.iter().any(|p| p["id"] == *d)) {
                f["reason"] = json!(format!("already posted as {p}, still open"));
                let note = r.previous_status.get(p).and_then(|s| s["note"].as_str()).unwrap_or_default().to_string();
                r.previous_status.insert(p.to_string(), json!({"status": "open", "note": note}));
            }
            if keep && !blocks(&f) && nits >= max_nits {
                keep = false;
                f["reason"] = json!(format!("nit over the cap of {max_nits}"));
            }
            let file = f["file"].as_str().unwrap_or_default().to_string();
            f["anchor"] = json!(match anchors.get(&file) {
                None => "outside_diff",
                Some(lines) if f["line"].as_u64().is_some_and(|l| lines.contains(&l)) => "line",
                Some(_) => "file",
            });
            if keep {
                f["comment"] = v["comment"].clone();
                if blocks(&f) {
                    *r.new_per_round.last_mut().unwrap() += 1;
                }
                r.findings.push(f.clone());
            } else {
                r.rejected.push(f.clone());
            }
            r.candidates.remove(0);
            self.db(|c| {
                c.execute(
                    "INSERT OR REPLACE INTO findings (id, team_id, repo, source_role, json, verdict_real,
                       verdict_relevant, verdict_severity, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![format!("{key}-{fid}"), key, ctx.repo, f["source"].as_str(), f.to_string(),
                        v["real"] == true, v["relevant"] == true, f["severity"].as_str(),
                        if keep { "draft" } else { "rejected" }],
                )?;
                Ok(())
            })?;
            if keep { self.guardrail_check(key, ctx.repo.as_deref(), &f)?; }
            self.save_ctx(key, ctx)?;
        }
    }
}
