use super::*;

/// Lead calls per chunk before a plain escalation with the history (ADR 0021 invariant 6).
const CHUNK_LEAD_CALLS: u32 = 3;

/// Where the chunk loop gave up after its rounds (ADR 0021): the error the loop returns, and
/// what the chunk lead gets. Without a lead it escalates with `failure`, as before.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stuck {
    /// `red`, `guard`, `dispute`, `blocked`, `gates` or `review`.
    pub point: String,
    pub failure: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gate_output: String,
}
impl Stuck {
    pub(super) fn err(point: &str, failure: String, gate_output: String) -> anyhow::Error {
        Stuck { point: point.into(), failure, gate_output }.into()
    }
}
impl std::fmt::Display for Stuck {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str(&self.failure) }
}
impl std::error::Error for Stuck {}

/// A step the chunk lead may rerun. Review steps aren't: a reviewer sees a head once (invariant 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadStep { WriteTests, Implement }
impl LeadStep {
    fn chunk_step(self) -> &'static str {
        match self { LeadStep::WriteTests => "write_tests", LeadStep::Implement => "tests_approved" }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorRole { TestAuthor, Implementer }
impl AuthorRole {
    fn role(self) -> &'static str {
        match self { AuthorRole::TestAuthor => "test_author", AuthorRole::Implementer => "implementer" }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplanKind { MergeNext, Split, Reorder, Revise }

/// The chunk lead's one action (ADR 0021 › The chunk lead). There is no `done`: a chunk ends only
/// through the loop's own checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LeadAction {
    Retry { step: LeadStep, note: String },
    Route { role: AuthorRole, findings: Vec<Value> },
    Reclassify { reason: String },
    RequestReplan { kind: ReplanKind, reason: String },
    Escalate { reason: String },
}

/// The chunk lead's state in the current chunk. The chosen action is saved in `runs.ctx` before
/// its effect runs, and a restart replays it instead of asking the lead again (invariant 7).
/// That save is the one write ADR 0013's outbox would make; the outbox itself isn't built.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChunkLead {
    pub calls: u32,
    /// `LeadStep`s retried in this chunk: once each.
    pub retried: Vec<LeadStep>,
    /// One line per step, stuck point and lead action: the lead's input and the escalation's body.
    pub history: Vec<String>,
    /// The point waiting for an action.
    pub stuck: Option<Stuck>,
    /// Chosen and allowed, its effect not yet applied.
    pub action: Option<LeadAction>,
    /// A retry's note, given to the jobs of the retried step.
    pub note: Option<String>,
    /// The lead escalated: the member's answer goes back to it with the chunk's state.
    pub escalated: bool,
    pub answer: Option<String>,
}
impl ChunkLead {
    pub(super) fn is_empty(&self) -> bool { *self == Self::default() }
}

/// Whether the lead's action may run at the chunk's current step; `Err` says why not.
pub(super) fn lead_allows(a: &LeadAction, chunk: &Value, step: &str, lead: &ChunkLead) -> std::result::Result<(), String> {
    // Invariant 2: nothing reaches the implementer before test_reviewer approved the tests.
    let tests_approved = chunk["tests"] == false || matches!(step, "tests_approved" | "review_code");
    let untested = "the implementer works only after test_reviewer approved the chunk's tests";
    match a {
        LeadAction::Retry { step: s, .. } if lead.retried.contains(s) => Err(format!("{} was retried in this chunk already", s.chunk_step())),
        LeadAction::Retry { step: LeadStep::Implement, .. } | LeadAction::Route { role: AuthorRole::Implementer, .. } if !tests_approved => Err(untested.into()),
        LeadAction::Route { findings, .. } if findings.is_empty() => Err("route needs the findings to send".into()),
        LeadAction::Reclassify { .. } if chunk["refactor"] != true => Err("only a refactor chunk can become a behaviour chunk".into()),
        LeadAction::Retry { .. } | LeadAction::Route { .. } | LeadAction::Reclassify { .. }
        | LeadAction::RequestReplan { .. } | LeadAction::Escalate { .. } => Ok(()),
    }
}

impl App {
    /// Whether the run's package has the chunk lead (ADR 0021); a run without a package is `team`'s.
    pub(super) fn chunk_lead_on(&self, ctx: &Ctx) -> bool {
        let p = match &ctx.package {
            Some(s) => s.package(&self.root),
            None => crate::packages::load(&self.root, "team"),
        };
        self.agents.contains_key("chunk_lead") && p.is_ok_and(|p| p.chunk_lead())
    }

    /// The chunk lead at the stuck point in `ctx.chunk_lead` (ADR 0021): a stored action is
    /// replayed, else the lead is asked, at most `CHUNK_LEAD_CALLS` times per chunk; a refused
    /// action counts as a call. `None`: no point, or the chunk goes on at `ctx.chunk_step`.
    pub(super) async fn chunk_lead(&self, key: &str, ctx: &mut Ctx, chunk: &Value) -> Result<Option<IssueState>> {
        loop {
            let Some(stuck) = ctx.chunk_lead.stuck.clone() else { return Ok(None) };
            if let Some(a) = ctx.chunk_lead.action.clone() {
                return self.apply_lead(key, ctx, chunk, &stuck, a).await;
            }
            if ctx.chunk_lead.calls >= CHUNK_LEAD_CALLS {
                ctx.chunk_lead.stuck = None;
                bail!("{}\n\nThe chunk lead was called {CHUNK_LEAD_CALLS} times for this chunk:\n{}", stuck.failure, ctx.chunk_lead.history.join("\n"));
            }
            ctx.chunk_lead.calls += 1;
            let out = self.agent(key, ctx, "chunk_lead", json!({"chunk": chunk, "plan": ctx.plan, "done_chunks": done_chunks(ctx),
                "step": ctx.chunk_step, "point": stuck.point, "failure": stuck.failure,
                "gate_failure": {"output": crate::gates::tail(&stuck.gate_output)},
                "history": ctx.chunk_lead.history, "answer": ctx.chunk_lead.answer,
                "calls_left": CHUNK_LEAD_CALLS - ctx.chunk_lead.calls})).await?;
            ctx.chunk_lead.answer = None;
            let chosen = serde_json::from_value::<LeadAction>(out["payload"].clone()).map_err(|e| format!("unreadable action: {e}"))
                .and_then(|a| lead_allows(&a, chunk, &ctx.chunk_step, &ctx.chunk_lead).map(|()| a));
            match chosen {
                Ok(a) => {
                    ctx.chunk_lead.history.push(format!("lead: {}", serde_json::to_string(&a)?));
                    self.event(key, "chunk_lead", json!({"chunk": chunk["id"], "point": stuck.point, "action": a}))?;
                    ctx.chunk_lead.action = Some(a);
                }
                Err(why) => {
                    ctx.chunk_lead.history.push(format!("lead: refused: {why}"));
                    self.event(key, "chunk_lead", json!({"chunk": chunk["id"], "point": stuck.point, "refused": why}))?;
                }
            }
            // Invariant 7: the action is stored before its effect runs.
            self.save_ctx(key, ctx)?;
        }
    }

    /// Carries out an allowed lead action. Every one sends the chunk back into its fixed
    /// sequence, which alone ends a chunk.
    async fn apply_lead(&self, key: &str, ctx: &mut Ctx, chunk: &Value, stuck: &Stuck, a: LeadAction) -> Result<Option<IssueState>> {
        ctx.chunk_rounds.clear();
        let next = match a {
            LeadAction::Retry { step, note } => {
                ctx.chunk_lead.retried.push(step);
                if step == LeadStep::WriteTests { ctx.tests_approved = None; }
                ctx.chunk_step = step.chunk_step().into();
                ctx.chunk_lead.note = Some(note);
                None
            }
            LeadAction::Route { role, findings } => {
                let (_, repo, _) = self.work(ctx)?;
                self.agent(key, ctx, role.role(), json!({"chunk": chunk, "brief": ctx.brief, "layout": layout_json(&repo),
                    "findings": findings})).await?;
                None
            }
            LeadAction::Reclassify { reason } => {
                // Shown with the plan in the review pack; no member approval (ADR 0021).
                if let Some(c) = ctx.plan.as_mut().and_then(|p| p["chunks"].get_mut(ctx.chunk_idx)) {
                    c["refactor"] = json!(false);
                    c["reclassified"] = json!(reason);
                }
                self.event(key, "chunk_reclassified", json!({"chunk": chunk["id"], "reason": reason}))?;
                ctx.tests_approved = None;
                ctx.chunk_step = "write_tests".into();
                Some(IssueState::Chunks)
            }
            LeadAction::RequestReplan { kind, reason } => {
                let (name, _, wt) = self.work(ctx)?;
                let since = ctx.repo_state(&name).and_then(|s| s.chunk_base.clone()).context("chunk_base")?;
                let diff = self.executor(ctx)?.diff(&wt, &since, false).await?;
                ctx.feedback.push(format!("The chunk lead asks for a replan ({}) at chunk {}: {reason}\nWhere the chunk stopped: {}\nThis chunk's partial diff since its base:\n{}",
                    serde_json::to_value(kind)?.as_str().unwrap_or_default(), chunk_id(chunk), stuck.failure, crate::gates::tail(&diff)));
                Some(IssueState::Planning)
            }
            LeadAction::Escalate { reason } => {
                ctx.chunk_lead.action = None;
                ctx.chunk_lead.escalated = true;
                bail!("chunk lead: {reason}\n\nWhere the chunk stopped: {}\n\nHistory:\n{}", stuck.failure, ctx.chunk_lead.history.join("\n"));
            }
        };
        ctx.chunk_lead.action = None;
        ctx.chunk_lead.stuck = None;
        self.save_ctx(key, ctx)?;
        Ok(next)
    }
}
