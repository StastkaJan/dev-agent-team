use super::*;

/// Every chunk's repo is the primary or one of the run's peers, and not a merged repo;
/// `merge_order`, if present, lists only repos the plan targets, each once.
pub(crate) fn check_plan_repos(ctx: &Ctx, plan: &Value) -> Result<()> {
    let primary = ctx.repo.clone().unwrap_or_default();
    let known: Vec<&str> = std::iter::once(primary.as_str()).chain(ctx.peers.iter().map(|p| p.repo.as_str())).collect();
    for chunk in plan["chunks"].as_array().into_iter().flatten() {
        let (id, repo) = (chunk["id"].as_str().unwrap_or("?"), chunk_repo_of(ctx, chunk));
        if !known.contains(&repo.as_str()) {
            bail!("chunk {id} targets {repo}, which is not in this run (repos: {})", known.join(", "));
        }
        if ctx.peers.iter().any(|p| p.repo == repo && p.readonly) {
            bail!("chunk {id} targets {repo}, which the requester keeps read-only");
        }
        match ctx.repo_state(&repo) {
            Some(s) if s.merged => bail!("chunk {id} targets {repo}, whose MR is merged"),
            Some(s) if s.closed => bail!("chunk {id} targets {repo}, whose MR is closed"),
            _ => {}
        }
    }
    let targeted = plan_repos(ctx, plan);
    let mut seen: Vec<&str> = vec![];
    for r in plan["merge_order"].as_array().into_iter().flatten() {
        let r = r.as_str().unwrap_or_default();
        if !targeted.iter().any(|t| t == r) {
            bail!("merge_order: {r} is not a repo the plan changes (it changes: {})", targeted.join(", "));
        }
        if seen.contains(&r) {
            bail!("merge_order: {r} is listed twice");
        }
        seen.push(r);
    }
    Ok(())
}

/// Repos the plan changes, primary first then in `peers` order.
pub(crate) fn plan_repos(ctx: &Ctx, plan: &Value) -> Vec<String> {
    let hit: Vec<String> = plan["chunks"].as_array().into_iter().flatten().map(|c| chunk_repo_of(ctx, c)).collect();
    let primary = ctx.repo.clone().unwrap_or_default();
    std::iter::once(primary).chain(ctx.peers.iter().map(|p| p.repo.clone()))
        .filter(|r| hit.contains(r)).collect()
}

/// Peers the switch makes writable for `plan`: without `state`, not kept read-only by request,
/// and targeted by the plan or pre-marked `:rw`.
pub(super) fn switched(ctx: &Ctx, plan: &Value) -> Vec<String> {
    let targeted = plan_repos(ctx, plan);
    ctx.peers.iter().filter(|p| p.state.is_none() && !p.readonly && (p.rw || targeted.contains(&p.repo))).map(|p| p.repo.clone()).collect()
}

/// A structured answer from the plan screen.
#[derive(Debug, PartialEq)]
pub(super) struct PlanAnswer {
    pub(super) approve: bool,
    /// "Question — answer" lines.
    pub(super) answers: Vec<String>,
    /// The feedback text when it isn't a plain approval.
    pub(super) text: String,
}

/// `{"verdict", "answers": [{question, answer}], "comments": [{chunk, text}], "accepted": [{id, chunk,
/// claim, suggestion}], "summary"}` from the plan screen; `None` for a typed answer. Comments or
/// accepted suggestions make it a change request whatever the verdict says.
pub(super) fn plan_answer(a: &str) -> Option<PlanAnswer> {
    let v: Value = serde_json::from_str(a).ok().filter(|v: &Value| v["verdict"].is_string())?;
    let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    let answers: Vec<String> = list("answers").iter().filter(|x| x["answer"].as_str().is_some_and(|s| !s.trim().is_empty()))
        .map(|x| format!("{} — {}", x["question"].as_str().unwrap_or("?"), x["answer"].as_str().unwrap_or_default().trim())).collect();
    let comments: Vec<String> = list("comments").iter().filter(|c| c["text"].as_str().is_some_and(|s| !s.trim().is_empty()))
        .map(|c| match c["chunk"].as_str().filter(|s| !s.is_empty()) {
            Some(ch) => format!("- chunk {ch}: {}", c["text"].as_str().unwrap_or_default().trim()),
            None => format!("- {}", c["text"].as_str().unwrap_or_default().trim()),
        }).collect();
    let accepted: Vec<String> = list("accepted").iter()
        .map(|f| format!("- apply the reviewer's suggestion{}: {}", f["chunk"].as_str().filter(|s| !s.is_empty()).map(|c| format!(" on chunk {c}")).unwrap_or_default(),
            f["suggestion"].as_str().unwrap_or_default())).collect();
    let summary = v["summary"].as_str().map(str::trim).unwrap_or_default();
    let approve = v["verdict"] == "approve" && comments.is_empty() && accepted.is_empty() && summary.is_empty();
    let mut text = String::new();
    if !summary.is_empty() { text.push_str(summary); text.push('\n'); }
    if !answers.is_empty() { text.push_str("Answers to your questions:\n"); for x in &answers { text.push_str(&format!("- {x}\n")); } }
    if !comments.is_empty() { text.push_str("Comments on the plan:\n"); text.push_str(&comments.join("\n")); text.push('\n'); }
    if !accepted.is_empty() { text.push_str("Apply these review suggestions:\n"); text.push_str(&accepted.join("\n")); text.push('\n'); }
    Some(PlanAnswer { approve, answers, text: text.trim_end().to_string() })
}

impl App {
    pub(super) async fn planning(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        // The manager and the scout work in the primary (P2).
        set_chunk_repo(ctx, None);
        ctx.planning_rounds += 1;
        if ctx.planning_rounds > MAX_PLANNING_ROUNDS {
            bail!("planning re-entered {MAX_PLANNING_ROUNDS} times; something keeps failing");
        }
        self.ensure_worktree(key, ctx).await?;
        if ctx.brief.is_none() {
            let out = self.agent(key, ctx, "scout", Self::issue_json(ctx)).await?;
            ctx.brief = Some(out);
            self.save_ctx(key, ctx)?;
        }
        let mut input = Self::issue_json(ctx);
        input["brief"] = ctx.brief.clone().unwrap_or_default();
        input["previous_plan"] = ctx.plan.clone().unwrap_or_default();
        let done = done_chunks(ctx);
        input["done_chunks"] = json!(done);
        if !ctx.peers.is_empty() {
            input["repos"] = self.repos_json(ctx);
        }
        input["feedback"] = json!(ctx.feedback);
        self.checks(ctx)?;
        let mut plan = self.manager_plan(key, ctx, &mut input).await?;
        // Plan review (workflows.md): every plan, re-plans included, gets a fresh plan_reviewer;
        // blocking findings go back to the manager up to PLAN_REVIEW_ROUNDS times.
        let mut suggestions: Vec<Value> = vec![];
        if self.agents.contains_key("plan_reviewer") {
            let mut responses = Value::Null;
            let mut rejected: Vec<Value> = vec![];
            for round in 1..=PLAN_REVIEW_ROUNDS {
                let review = self.agent(key, ctx, "plan_reviewer", json!({"issue": ctx.issue, "acceptance_criteria": ctx.acceptance,
                    "brief": ctx.brief, "plan": plan, "responses": responses})).await?;
                let findings = review["payload"]["findings"].as_array().cloned().unwrap_or_default();
                let blocking: Vec<Value> = findings.iter().filter(|f| f["severity"] == "blocking").cloned().collect();
                if blocking.is_empty() || round == PLAN_REVIEW_ROUNDS {
                    suggestions = findings;
                    break;
                }
                input["previous_plan"] = plan.clone();
                input["review_findings"] = json!(blocking);
                plan = self.manager_plan(key, ctx, &mut input).await?;
                responses = plan["responses"].clone();
                for r in responses.as_array().into_iter().flatten().filter(|r| r["action"] == "rejected") {
                    if let Some(f) = blocking.iter().find(|f| f["id"] == r["id"]) {
                        let mut f = f.clone();
                        f["rejected_by_manager"] = r["reason"].clone();
                        rejected.push(f);
                    }
                }
                input.as_object_mut().map(|o| o.remove("review_findings"));
            }
            for r in rejected {
                if !suggestions.iter().any(|s| s["claim"] == r["claim"]) { suggestions.push(r); }
            }
            self.event(key, "plan_review", json!({"suggestions": suggestions.len(),
                "blocking": suggestions.iter().filter(|f| f["severity"] == "blocking").count()}))?;
        }
        let card = self.plan_review_card(ctx, &plan);
        let open: Vec<String> = suggestions.iter().filter(|f| f["severity"] == "blocking")
            .map(|f| format!("- [{}] chunk {}: {}", f["category"].as_str().unwrap_or("?"), f["chunk"].as_str().unwrap_or("?"),
                f["claim"].as_str().unwrap_or_default())).collect();
        if card.is_none() && !open.is_empty() {
            bail!("plan review: blocking findings remain and no plan approval runs for this plan:\n{}", open.join("\n"));
        }
        ctx.plan = Some(plan.clone());
        ctx.done_chunks = done;
        ctx.feedback.clear();
        ctx.chunk_idx = 0;
        ctx.chunk_step.clear();
        ctx.chunk_lead = ChunkLead::default();
        ctx.chunk_rounds.clear();
        if let Some(mut card) = card {
            if !suggestions.is_empty() { card["suggestions"] = json!(suggestions); }
            if let Some(q) = plan["questions"].as_array().filter(|q| !q.is_empty()) { card["questions"] = json!(q); }
            ctx.inbox = Some(self.inbox_add(key, "plan_review", &format!("{key}: plan ready for review"), card)?);
            return Ok(IssueState::PlanReview);
        }
        Ok(IssueState::Chunks)
    }

    /// One plan from the manager; a plan naming a repo the run doesn't have goes back once, with why.
    async fn manager_plan(&self, key: &str, ctx: &mut Ctx, input: &mut Value) -> Result<Value> {
        let mut asked_again = false;
        loop {
            let out = self.agent(key, ctx, "manager", input.clone()).await?;
            let plan = out["payload"].clone();
            if plan["chunks"].as_array().map_or(0, Vec::len) == 0 {
                bail!("manager produced no chunks: {}", out["summary"]);
            }
            let checked = check_plan_repos(ctx, &plan)
                .and_then(|()| switched(ctx, &plan).iter().try_for_each(|r| self.refuse_writable(ctx, r)));
            let Err(err) = checked else { return Ok(plan) };
            if asked_again {
                bail!("manager's plan was rejected twice: {err}");
            }
            asked_again = true;
            ctx.feedback.push(format!("Plan rejected: {err}"));
            input["feedback"] = json!(ctx.feedback);
            input["previous_plan"] = plan;
        }
    }

    /// The run's repos with their role and ref, as the manager and every job of a peered run see them.
    pub(super) fn repos_json(&self, ctx: &Ctx) -> Value {
        let base = self.repo(ctx).and_then(|r| r.base_branch()).unwrap_or_default();
        // A frozen repo (its MR merged or closed) says so in its role.
        let role = |repo: &str, role: &str| match ctx.repo_state(repo) {
            Some(s) if s.merged => format!("{role}, merged"),
            Some(s) if s.closed => format!("{role}, closed"),
            _ => role.to_string(),
        };
        let primary = ctx.repo.as_deref().unwrap_or_default();
        let mut repos = vec![json!({"repo": ctx.repo, "role": role(primary, "primary"), "ref": base})];
        repos.extend(ctx.peers.iter().map(|p| json!({"repo": p.repo, "ref": p.r#ref,
            "role": role(&p.repo, match (peers::is_writable(p), p.readonly) {
                (true, _) => "peer (writable)",
                (false, true) => "peer (read-only, by request)",
                (false, false) if p.rw => "peer (writable once the plan is approved)",
                (false, false) => "peer (read-only)",
            })})));
        json!(repos)
    }

    /// The plan review card when the plan waits for the requester: the run's `plan_approve` check
    /// (ADR 0004); on `big_only`, a big plan, many chunks, the review label, or a run with peers
    /// (spec §4: a big ticket, which shows its peers). `planning` surfaces a checks error first;
    /// here one asks (fails closed).
    pub(super) fn plan_review_card(&self, ctx: &Ctx, plan: &Value) -> Option<Value> {
        use crate::packages::PlanApprove;
        let chunks = plan["chunks"].as_array().map_or(0, Vec::len);
        let pr = &self.profile.plan_review;
        let labelled = ctx.issue.as_ref().is_some_and(|i| i.labels.contains(&pr.label));
        let big = plan["size"] == "big" || chunks > pr.max_chunks || labelled || !ctx.peers.is_empty();
        let asks = match self.checks(ctx).map_or(PlanApprove::Always, |c| c.plan_approve) {
            PlanApprove::Always => true,
            PlanApprove::BigOnly => big,
            PlanApprove::Never => false,
        };
        if !asks {
            return None;
        }
        // The peers clause only where another repo could be a peer.
        let mut how = if peers::candidates(&self.profile).iter().any(|c| Some(c) != ctx.repo.as_ref()) {
            "answer `approve`, give corrections, or `peers: <repo>[@<branch>], …` / `peers: none` to change the peers"
        } else {
            "answer `approve`, or give corrections"
        }.to_string();
        let primary = ctx.repo.clone().unwrap_or_default();
        let targeted = plan_repos(ctx, plan);
        if targeted.iter().any(|r| *r != primary) {
            how += "; `readonly: <repo>` keeps a peer read-only (no MR there)";
        }
        let mut card = json!({"plan": plan, "how": how});
        if !ctx.peers.is_empty() {
            card["peers"] = json!(peers::describe(&ctx.peers));
            // MRs: the repos the plan changes, and peers writable already or pre-marked `:rw`.
            let mrs: Vec<String> = std::iter::once(&primary).chain(ctx.peers.iter().map(|p| &p.repo))
                .filter(|r| targeted.contains(r) || ctx.peers.iter().any(|p| p.repo == **r && (p.state.is_some() || p.rw && !p.readonly)))
                .cloned().collect();
            card["repos"] = json!(peers::plan_line(&primary, &mrs, &ctx.peers));
        }
        Some(card)
    }

    // ---------- chunks ----------
}
