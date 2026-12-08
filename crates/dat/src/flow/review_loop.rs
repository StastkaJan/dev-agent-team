use super::*;

/// The requester's code review as manager feedback.
pub fn review_feedback(review: &Value) -> String {
    let mut text = format!(
        "Requester's code review — changes requested: {}",
        review["summary"].as_str().unwrap_or("").trim()
    );
    for c in review["comments"].as_array().into_iter().flatten() {
        let repo = c["repo"].as_str().map_or(String::new(), |r| format!("[{r}] "));
        text.push_str(&format!(
            "\n- {repo}{}:{}: {}",
            c["file"].as_str().unwrap_or("?"),
            c["line"].as_u64().map_or("?".into(), |l| l.to_string()),
            c["text"].as_str().unwrap_or("").trim()
        ));
    }
    text
}

fn finding_blocks(f: &Value) -> bool {
    f["severity"] != "nit"
}

/// Who answers which review findings: the ones marked `fix_by: test_author` (a missing or wrong
/// test; tests are read-only for the implementer) go to the test author first, the rest to `author`.
pub(super) fn route_findings<'a>(findings: &[Value], author: &'a str) -> Vec<(&'a str, Vec<Value>)> {
    let (tests, rest): (Vec<Value>, Vec<Value>) = findings.iter().cloned()
        .partition(|f| author != "test_author" && f["fix_by"] == "test_author");
    [("test_author", tests), (author, rest)].into_iter().filter(|(_, f)| !f.is_empty()).collect()
}

impl App {
    /// Records that loop `name` finished `round` (ADR 0021 invariant 7).
    pub(super) fn round_done(&self, key: &str, ctx: &mut Ctx, name: &str, round: usize) -> Result<()> {
        ctx.chunk_rounds.insert(name.into(), round + 1);
        self.save_ctx(key, ctx)
    }

    /// A digest of the chunk's diff in test files (`tiers::is_test`) since its base.
    pub(super) async fn tests_digest(&self, ctx: &Ctx) -> Result<String> {
        use sha2::{Digest, Sha256};
        let (name, _, wt) = self.work(ctx)?;
        let since = ctx.repo_state(&name).and_then(|s| s.chunk_base.clone()).context("chunk_base")?;
        let diff = self.executor(ctx)?.diff(&wt, &since, false).await?;
        let mut h = Sha256::new();
        let mut on = false;
        for line in diff.lines() {
            if let Some(rest) = line.strip_prefix("diff --git ") {
                on = rest.rsplit_once(" b/").is_some_and(|(_, f)| crate::tiers::is_test(f));
            }
            if on { h.update(line.as_bytes()); h.update(b"\n"); }
        }
        Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
    }

    pub(super) async fn implement(&self, key: &str, ctx: &mut Ctx, chunk: &Value, repo: &profile::Repo) -> Result<()> {
        let failing = self.run_gate_in(key, ctx, &work_repo(ctx), GateKind::Tests).await?.into_iter().next().map(|r| r.output).unwrap_or_default();
        let mut input = json!({"chunk": chunk, "brief": ctx.brief, "failing": failing});
        // Each dispute ends with a ruling (and maybe fixed tests); the implementer always gets
        // another attempt after it, so only a dispute on the last attempt escalates.
        for round in round_of(ctx, "implement", MAX_DEBATE_ROUNDS)..=MAX_DEBATE_ROUNDS {
            let out = self.agent(key, ctx, "implementer", input.clone()).await?;
            if out["status"] != "dispute" {
                return self.green_fix(key, ctx, chunk, repo).await;
            }
            if round == MAX_DEBATE_ROUNDS {
                break;
            }
            let t = self.agent(key, ctx, "manager_tiebreak",
                json!({"chunk": chunk, "dispute": out["payload"]["dispute"], "kind": "test disputed by implementer"})).await?;
            let instruction = t["payload"]["instruction"].clone();
            if t["payload"]["decision"] == "reviewer" {
                // implementer was right: the test gets fixed first
                self.agent(key, ctx, "test_author", json!({"chunk": chunk, "brief": ctx.brief,
                    "findings": [{"id": "dispute", "severity": "blocker", "file": out["payload"]["dispute"]["test"],
                                  "claim": out["payload"]["dispute"]["reason"], "suggestion": instruction}]})).await?;
            }
            input["instruction"] = instruction;
            self.round_done(key, ctx, "implement", round)?;
        }
        Err(Stuck::err("dispute", "implementer kept disputing the tests".into(), input["failing"].as_str().unwrap_or_default().into()))
    }

    pub(super) async fn green_fix(&self, key: &str, ctx: &mut Ctx, chunk: &Value, repo: &profile::Repo) -> Result<()> {
        let (name, _, wt) = self.work(ctx)?;
        for attempt in round_of(ctx, "gates", MAX_GATE_FIXES)..=MAX_GATE_FIXES {
            let results = self.run_gate_in(key, ctx, &name, GateKind::Green).await?;
            for r in &results {
                self.gate_event_in(key, ctx, &name, r)?;
            }
            let Some(failed) = results.iter().find(|r| !r.ok) else {
                ctx.chunk_rounds.remove("gates");
                ctx.green_head = Some(self.executor(ctx)?.head(&wt).await?);
                return Ok(());
            };
            if attempt == MAX_GATE_FIXES {
                return Err(Stuck::err("gates", format!("{} still failing after {MAX_GATE_FIXES} fixes:\n{}", failed.name, failed.output), failed.output.clone()));
            }
            let out = self.agent(key, ctx, "implementer", json!({"chunk": chunk, "brief": ctx.brief,
                "gate_failure": {"gate": failed.name, "output": failed.output}})).await?;
            // The failure is in a test file the implementer can't edit (e.g. a lint error that
            // only shows once the code the test imports exists): the test author fixes it.
            if out["status"] == "dispute" {
                let d = &out["payload"]["dispute"];
                self.agent(key, ctx, "test_author", json!({"chunk": chunk, "brief": ctx.brief, "layout": layout_json(repo),
                    "findings": [{"id": "gate", "severity": "blocker", "file": d["test"], "claim": d["reason"],
                                  "suggestion": format!("Fix this {} failure in the tests; keep what they assert:\n{}", failed.name, failed.output)}]})).await?;
            }
            self.round_done(key, ctx, "gates", attempt)?;
        }
        Ok(())
    }

    pub(super) fn defer_nits(&self, key: &str, ctx: &Ctx, role: &str, findings: &[Value]) -> Result<()> {
        self.db(|c| {
            for f in findings.iter().filter(|f| !finding_blocks(f)) {
                c.execute(
                    "INSERT OR IGNORE INTO findings (id, team_id, repo, source_role, json, verdict_severity, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'nit', 'deferred')",
                    params![format!("{key}-{role}-{}-{}", ctx.chunk_idx, f["id"].as_str().unwrap_or("?")),
                            key, ctx.chunk_repo.as_ref().or(ctx.repo.as_ref()), role, f.to_string()],
                )?;
            }
            Ok(())
        })
    }

    /// Reviewer ↔ author rounds, capped; unresolved → manager tiebreak (§3.3).
    pub(super) async fn review_loop(&self, key: &str, ctx: &mut Ctx, chunk: &Value, reviewer: &str, author: &str, green: bool) -> Result<()> {
        let (name, repo, wt) = self.work(ctx)?;
        let exec = self.executor(ctx)?;
        let since = ctx.repo_state(&name).and_then(|s| s.chunk_base.clone()).context("chunk_base")?;
        let mut responses = Value::Null;
        let mut open: Vec<Value> = vec![];
        let rounds = format!("review:{reviewer}");
        for round in round_of(ctx, &rounds, MAX_DEBATE_ROUNDS)..=MAX_DEBATE_ROUNDS {
            let diff = exec.diff(&wt, &since, false).await?;
            let r = self.agent(key, ctx, reviewer, json!({"chunk": chunk, "diff": diff, "responses": responses})).await?;
            let findings: Vec<Value> = r["payload"]["findings"].as_array().cloned().unwrap_or_default();
            self.defer_nits(key, ctx, reviewer, &findings)?;
            open = findings.into_iter().filter(finding_blocks).collect();
            if r["payload"]["verdict"] == "approve" || open.is_empty() {
                ctx.chunk_rounds.remove(&rounds);
                return Ok(());
            }
            let mut replies = vec![];
            for (role, findings) in route_findings(&open, author) {
                let a = self.agent(key, ctx, role, json!({"chunk": chunk, "brief": ctx.brief, "layout": layout_json(&repo),
                    "findings": findings})).await?;
                replies.extend(a["payload"]["responses"].as_array().cloned().unwrap_or_default());
            }
            responses = json!(replies);
            if green {
                self.green_fix(key, ctx, chunk, &repo).await?;
            }
            self.round_done(key, ctx, &rounds, round)?;
        }
        let t = self.agent(key, ctx, "manager_tiebreak", json!({"chunk": chunk,
            "dispute": {"findings": open, "responses": responses, "diff": exec.diff(&wt, &since, false).await?},
            "kind": format!("{reviewer} vs {author}")})).await?;
        if t["payload"]["decision"] == "reviewer" {
            for (role, _) in route_findings(&open, author) {
                self.agent(key, ctx, role, json!({"chunk": chunk, "brief": ctx.brief, "layout": layout_json(&repo),
                    "instruction": t["payload"]["instruction"]})).await?;
            }
            if green {
                self.green_fix(key, ctx, chunk, &repo).await?;
            }
            // The tiebreak judged the findings, not the change made for them: the reviewer
            // checks that change once; still blocking → a person decides.
            let diff = exec.diff(&wt, &since, false).await?;
            let r = self.agent(key, ctx, reviewer, json!({"chunk": chunk, "diff": diff,
                "responses": [{"tiebreak": t["payload"]["instruction"]}]})).await?;
            let findings: Vec<Value> = r["payload"]["findings"].as_array().cloned().unwrap_or_default();
            self.defer_nits(key, ctx, reviewer, &findings)?;
            let left: Vec<String> = findings.iter().filter(|f| finding_blocks(f))
                .map(|f| format!("- {}: {}", f["file"].as_str().unwrap_or("?"), f["claim"].as_str().unwrap_or(""))).collect();
            if r["payload"]["verdict"] != "approve" && !left.is_empty() {
                return Err(Stuck::err("review", format!("{reviewer} still finds blocking issues after the tiebreak's instruction was applied:\n{}", left.join("\n")), String::new()));
            }
        }
        ctx.chunk_rounds.remove(&rounds);
        Ok(())
    }

    // ---------- PR ----------

    /// Green gate in every writable, not-merged repo. A red one adds feedback naming it (one entry
    /// per red repo) and the run plans again. `why` leads every feedback line.
    pub(super) async fn green_everywhere(&self, key: &str, ctx: &mut Ctx, why: &str) -> Result<Option<IssueState>> {
        let names: Vec<String> = ctx.active_repos().into_iter().map(|(n, _)| n.to_string()).collect();
        let multi = ctx.has_writable_peers();
        let mut failed = false;
        for name in &names {
            for r in self.run_gate_in(key, ctx, name, GateKind::Green).await? {
                self.gate_event_in(key, ctx, name, &r)?;
                if !r.ok {
                    failed = true;
                    ctx.feedback.push(match multi {
                        true => format!("[{name}] {why}, {} failed:\n{}", r.name, r.output),
                        false => format!("{why}, {} failed:\n{}", r.name, r.output),
                    });
                }
            }
        }
        Ok(failed.then_some(IssueState::Planning))
    }
}
