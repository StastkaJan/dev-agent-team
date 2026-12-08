use super::*;

impl App {
    /// CODE_REVIEW: review the branch like someone else's PR. Blocker/major findings go back
    /// to PLANNING once; whatever is left waits for me in LOCAL_REVIEW.
    pub(crate) async fn self_review(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        if !self.profile.review.self_review {
            return self.before_pr(key, ctx);
        }
        // Reviewers may use the box shell: on the peers' newest commits (spec §6.5).
        self.refresh_peers(key, ctx).await?;
        Self::wt(ctx)?;
        // After a push, only what came since it, as in the Code review tab.
        if ctx.main.pushed_sha.clone().or(ctx.main.base_sha.clone()).is_none() {
            return self.before_pr(key, ctx);
        }
        // One review for the run: with writable peers, every writable repo's diff, labelled,
        // its paths under the repo's name (spec §5.4).
        let multi = ctx.has_writable_peers();
        let primary = ctx.repo.clone().unwrap_or_default();
        let repos: Vec<String> = ctx.active_repos().into_iter().map(|(n, _)| n.to_string()).collect();
        // Every read first, on the machine that has the worktree: a failed RPC loses no state.
        let exec = self.executor(ctx)?;
        let (mut diff, mut changed, mut heads) = (String::new(), vec![], vec![]);
        for name in &repos {
            let st = ctx.repo_state(name).context("repo state")?;
            let (Some(rwt), Some(base)) = (st.worktree.clone(), st.pushed_sha.clone().or(st.base_sha.clone())) else { continue };
            let head = exec.head(&rwt).await?;
            if !multi {
                diff = exec.diff(&rwt, &base, false).await?;
                changed = exec.changed_files(&rwt, &base).await?.into_iter().filter(|f| !ignored(f)).collect();
                heads.push(head);
                continue;
            }
            let d = exec.diff_prefixed(&rwt, &base, name).await?;
            if !d.trim().is_empty() {
                if !diff.is_empty() { diff.push('\n'); }
                diff.push_str(&format!("=== {name} ===\n{d}"));
            }
            changed.extend(exec.changed_files(&rwt, &base).await?.into_iter().filter(|f| !ignored(f)).map(|f| format!("{name}/{f}")));
            heads.push(format!("{name}={head}"));
        }
        let head = heads.join(",");
        let mut sr = ctx.self_review.take().unwrap_or_default();
        if sr.head != head {
            sr = SelfReview { head: head.clone(), auto_fixes: sr.auto_fixes, ..Default::default() };
        }
        if sr.done || diff.trim().is_empty() {
            ctx.self_review = Some(sr);
            return self.after_self_review(key, ctx);
        }
        let title = ctx.issue.as_ref().map_or(key, |i| i.summary.as_str());
        let pr = json!({"title": title, "description": ctx.main.pr_body.clone().unwrap_or_default(),
            "author": "dev team", "branch": ctx.main.branch, "dest": null, "url": null});
        let ticket = ctx.issue.as_ref().map_or(Value::Null, |t| json!({"key": t.key, "summary": t.summary,
            "description": t.description, "url": t.url}));

        let mut jobs: Vec<(&str, &str)> = LENSES.to_vec();
        if security_relevant(&diff) {
            jobs.push(SECURITY);
        }
        for (i, (lens, focus)) in jobs.iter().enumerate().skip(sr.job_idx) {
            let input = json!({"lens": lens, "focus": focus, "pr": pr, "ticket": ticket, "ci": "gates green",
                "diff": diff, "changed_files": changed, "incremental": ctx.main.pushed_sha.is_some(),
                "previous": [], "known": [], "rejected": [], "unread_files": []});
            ctx.self_review = Some(sr.clone());
            let out = self.agent(key, ctx, "code_reviewer", input).await?;
            for mut f in out["payload"]["findings"].as_array().cloned().unwrap_or_default() {
                f["source"] = json!(lens);
                if multi { split_repo(&repos, &primary, &mut f); }
                sr.candidates.push(f);
            }
            sr.job_idx = i + 1;
            ctx.self_review = Some(sr.clone());
            self.save_ctx(key, ctx)?;
        }
        if !sr.structure_done && self.agents.contains_key("structure_reviewer") {
            // The signals code measured (ADR 0035), from this machine's worktree when it has one.
            self.compute_tiers(ctx);
            let signals: Vec<Value> = ctx.tiers.iter().flat_map(|h| h.reasons.iter().filter(|r| r.starts_with("structure:"))
                .map(move |r| json!({"at": h.id, "signal": r.trim_start_matches("structure: ")}))).collect();
            let input = json!({"diff": diff, "changed_files": changed, "ticket": ticket, "signals": signals,
                "signals_missing": ctx.tiers_missing});
            ctx.self_review = Some(sr.clone());
            let out = self.agent(key, ctx, "structure_reviewer", input).await?;
            let mut found = structure_candidates(&out);
            if multi { for f in &mut found { split_repo(&repos, &primary, f); } }
            sr.candidates.extend(found);
            sr.structure_done = true;
            ctx.self_review = Some(sr.clone());
            self.save_ctx(key, ctx)?;
        }

        let anchors = new_side_lines(&diff);
        let max_nits = self.profile.review.max_nits;
        while let Some(c) = sr.candidates.first().cloned() {
            if sr.findings.iter().chain(&sr.rejected).any(|k| same_claim(k, &c)) {
                sr.candidates.remove(0);
                continue;
            }
            let n = sr.findings.len() + sr.rejected.len() + 1;
            let fid = match c["repo"].as_str().filter(|_| multi) {
                Some(r) => format!("{r}:self-{n}"),
                None => format!("self-{n}"),
            };
            let input = json!({
                "finding": {"claim": c["claim"], "file": prefixed(&c), "line": c["line"], "evidence": c["evidence"],
                            "suggestion": c["suggestion"], "severity": c["severity"], "kind": c["kind"]},
                "pr": pr, "ticket": ticket, "diff": diff,
                "known": sr.findings.iter().map(brief).collect::<Vec<_>>(),
            });
            ctx.self_review = Some(sr.clone());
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
                if multi { split_repo(&repos, &primary, &mut f); }
            }
            f["anchor"] = json!(match anchors.get(&prefixed(&f)) {
                None => "outside_diff",
                Some(lines) if f["line"].as_u64().is_some_and(|l| lines.contains(&l)) => "line",
                Some(_) => "file",
            });
            let dup = v["duplicate_of"].as_str().is_some_and(|d| !d.is_empty());
            let structure = c["kind"] == "structure";
            // ADR 0035: a shape that reaches outside the diff never blocks; 3 kept per round at most.
            if structure && c["outside_diff"] == true { f["severity"] = json!("nit"); }
            let over_cap = structure && sr.findings.iter().filter(|x| x["kind"] == "structure").count() >= MAX_STRUCTURE;
            if over_cap { f["reason"] = json!(format!("over the cap of {MAX_STRUCTURE} structure findings")); }
            let nits = sr.findings.iter().filter(|x| !blocks(x)).count();
            let keep = v["real"] == true && v["relevant"] == true && !dup && !over_cap && (blocks(&f) || nits < max_nits);
            if keep { f["comment"] = v["comment"].clone(); }
            // Stored like the review track's, so ADR 0024 counts the team's own runs too.
            let repo = f["repo"].as_str().map(String::from).or(ctx.repo.clone());
            self.db(|c| {
                c.execute("INSERT OR REPLACE INTO findings (id, team_id, repo, source_role, json, verdict_real, verdict_relevant,
                    verdict_severity, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![format!("{key}-{fid}"), key, repo, f["source"].as_str(), f.to_string(), v["real"] == true,
                        v["relevant"] == true, f["severity"].as_str(), if keep { "kept" } else { "rejected" }])?;
                Ok(())
            })?;
            if keep {
                self.guardrail_check(key, repo.as_deref(), &f)?;
                sr.findings.push(f);
            } else {
                sr.rejected.push(f);
            }
            sr.candidates.remove(0);
            ctx.self_review = Some(sr.clone());
            self.save_ctx(key, ctx)?;
        }
        sr.done = true;
        self.event(key, "self_review", json!({"head": sr.head, "kept": sr.findings.len(), "rejected": sr.rejected.len()}))?;
        ctx.self_review = Some(sr);
        self.after_self_review(key, ctx)
    }

    fn after_self_review(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let multi = ctx.has_writable_peers();
        let sr = ctx.self_review.as_mut().context("no self review")?;
        let must: Vec<&Value> = sr.findings.iter().filter(|f| blocks(f)).collect();
        // ponytail: one automatic fix round per run; after that the findings are mine to judge.
        if !must.is_empty() && sr.auto_fixes < 1 {
            let mut text = "Review of your branch found problems; fix them:".to_string();
            for f in &must {
                let repo = f["repo"].as_str().filter(|_| multi).map(|r| format!("[{r}] ")).unwrap_or_default();
                text.push_str(&format!("\n- {repo}{}:{}: {}", f["file"].as_str().unwrap_or("?"),
                    f["line"].as_u64().map_or("?".into(), |l| l.to_string()), f["comment"].as_str().unwrap_or_default()));
            }
            sr.auto_fixes += 1;
            ctx.feedback.push(text);
            // ADR 0022: on `standard` a confirmed blocking finding means the route was too light.
            if ctx.route == Some(crate::workflow::Route::Standard) {
                return self.promote(ctx, crate::workflow::Trigger::BlockingFinding);
            }
            return Ok(IssueState::Planning);
        }
        self.before_pr(key, ctx)
    }
}

/// The team's own branch before I see it (CODE_REVIEW): one round of lens passes, then a
/// verifier per finding. Survivors show as drafts in the Code review tab.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SelfReview {
    /// Head these findings are for; a new head starts over.
    pub head: String,
    pub job_idx: usize,
    pub candidates: Vec<Value>,
    pub findings: Vec<Value>,
    pub rejected: Vec<Value>,
    /// Times blockers went back to planning without me asking.
    pub auto_fixes: u32,
    /// ADR 0035's structure_reviewer ran for this head.
    pub structure_done: bool,
    pub done: bool,
}
