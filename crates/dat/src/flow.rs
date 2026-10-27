//! Issue state machine and `dat serve` loop (ARCHITECTURE.md §3, §5, §8).
//! Phase 1 path: TRIAGE → PLANNING → [PLAN_REVIEW] → CHUNKS → PR_DRAFT →
//! CI_WAIT → PR_READY → PR_MONITOR → DONE. Code review, QA, UAT: later phases.

use crate::config::{Agent, Credential};
use crate::tracker::{Issue, Tracker};
use crate::vcs::{Ci, Pr, Vcs};
use crate::executor::{Executor, GateKind, GateSpec, JobSpec, LocalExecutor, WorktreeSpec};
use crate::gates::GateResult;
use crate::{db, git, pool, profile, runner};
use anyhow::{bail, Context, Result};
use dat_core::model::IssueState;
use dat_core::stream::{ErrorKind, Signal};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const MAX_DEBATE_ROUNDS: usize = 2;
const MAX_GATE_FIXES: usize = 3;
const MAX_PLANNING_ROUNDS: u32 = 4;
const POLL_SECS: i64 = 300;
const CI_CHECK_SECS: i64 = 60;
/// Key prefix of runs started from a chat thread; they have no tracker ticket.
pub const CHAT_PREFIX: &str = "CHAT-";
pub(crate) const PR_CHECK_SECS: i64 = 600;
/// No CI status at all after this long → repo has no CI for the branch.
const NO_CI_AFTER_SECS: i64 = 1800;

/// Job could not get a credential: the issue waits for quota (§8.4).
#[derive(Debug)]
pub struct NoQuota;
impl std::fmt::Display for NoQuota {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "no credential available")
    }
}
impl std::error::Error for NoQuota {}

/// Job hit its turn limit; whatever it wrote is committed as a wip commit.
#[derive(Debug)]
pub struct OutOfTurns(String);
impl std::fmt::Display for OutOfTurns {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} ran out of turns; its work so far is committed", self.0)
    }
}
impl std::error::Error for OutOfTurns {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Ctx {
    pub package: Option<crate::packages::Selection>,
    /// Free-text guidance from whoever started the run; passed to every agent.
    pub instructions: Option<String>,
    pub lead_output: Option<Value>,
    pub issue: Option<Issue>,
    pub repo: Option<String>,
    pub acceptance: Vec<String>,
    pub fields: BTreeMap<String, String>,
    pub answers: Vec<String>,
    pub brief: Option<Value>,
    pub plan: Option<Value>,
    pub feedback: Vec<String>,
    pub chunk_idx: usize,
    pub chunk_step: String,
    pub chunk_base: Option<String>,
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    pub base_sha: Option<String>,
    pub baseline_ok: Option<bool>,
    pub pr: Option<Pr>,
    pub pr_body: Option<String>,
    /// Open PR the issue continues (from triage): id, url, branch, title, description, comments.
    /// Work starts from and pushes to its branch; its description is kept.
    pub existing_pr: Option<Value>,
    /// Tracker already has the "PR ready" comment (a retry must not post it twice).
    pub pr_commented: bool,
    pub planning_rounds: u32,
    pub next_check: i64,
    pub ci_since: i64,
    pub inbox: Option<String>,
    pub sticky: Option<String>,
    pub note: Option<String>,
    /// Set for the review track (someone else's PR), §3.5.
    pub review: Option<crate::review::Review>,
    /// The worker that owns this run; `None` is this machine (spec §3.2). Set by `--on`.
    pub worker: Option<String>,
    /// The agent job running on the worker, so a restarted `dat serve` follows it again.
    pub remote_op: Option<RemoteOp>,
    /// The last checkpoint fetched back from the worker into `refs/dat/run/<key>`.
    pub synced_sha: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteOp {
    pub op: String,
    pub job: String,
    pub role: String,
    pub credential: String,
    /// Set once a restarted `dat serve` followed the op to its end; the next call of `role`
    /// uses it instead of running the job again.
    pub outcome: Option<crate::runner::Outcome>,
}

pub struct App {
    pub root: PathBuf,
    pub profile: profile::Profile,
    pub agents: BTreeMap<String, Agent>,
    pub model_override: Option<String>,
    pub creds: Vec<Credential>,
    pub conn: Mutex<Connection>,
    pub running: Mutex<HashMap<String, u32>>,
    pub sem: tokio::sync::Semaphore,
    pub tracker: Tracker,
    pub active: Mutex<HashSet<String>>,
    /// Set while a reaper pass runs, so passes don't overlap.
    pub reaping: Arc<std::sync::atomic::AtomicBool>,
    /// One connection manager per worker, made on first use.
    pub remotes: Mutex<HashMap<String, Arc<crate::worker::remote::RemoteExecutor>>>,
    /// Worker runs settled since this `dat serve` started (`settle_remote`, Task 10).
    pub settled: Mutex<HashSet<String>>,
}

struct RunningCredential<'a> {
    running: &'a Mutex<HashMap<String, u32>>,
    id: String,
}

impl Drop for RunningCredential<'_> {
    fn drop(&mut self) {
        let mut running = self.running.lock().unwrap();
        let count = running.entry(self.id.clone()).or_default();
        *count = count.saturating_sub(1);
    }
}

pub fn state_str(s: IssueState) -> String {
    serde_json::to_value(s).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
}

/// Clears the flag when dropped, also during a panic.
struct ClearOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) { self.0.store(false, std::sync::atomic::Ordering::SeqCst); }
}

/// States that run gates; a run's box is reaped in every other state (stack.rs).
pub(crate) fn needs_box(state: IssueState) -> bool {
    use IssueState::*;
    matches!(state, Planning | Chunks | CodeReview | Verify)
}

pub fn parse_state(s: &str) -> Result<IssueState> {
    Ok(serde_json::from_value(Value::String(s.into()))?)
}

/// The requester's code review as manager feedback.
pub fn review_feedback(review: &Value) -> String {
    let mut text = format!(
        "Requester's code review — changes requested: {}",
        review["summary"].as_str().unwrap_or("").trim()
    );
    for c in review["comments"].as_array().into_iter().flatten() {
        text.push_str(&format!(
            "\n- {}:{}: {}",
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

/// Put an issue in front of the team: new → DETECTED; finished → fresh run.
/// Active issues are left alone.
pub fn enqueue(c: &Connection, issue: &Issue, via: &str) -> Result<()> {
    enqueue_with_package(c, issue, via, None, None)
}

pub fn enqueue_with_package(c: &Connection, issue: &Issue, via: &str, package: Option<crate::packages::Selection>, instructions: Option<String>) -> Result<()> {
    let state: Option<String> =
        c.query_row("SELECT state FROM issues WHERE key = ?1", [&issue.key], |r| r.get(0)).optional()?;
    match state.as_deref() {
        Some("DONE") | None => {
            c.execute("DELETE FROM stop_requests WHERE key=?1", [&issue.key])?;
            let ctx = Ctx { issue: Some(issue.clone()), package, instructions, ..Default::default() };
            c.execute(
                "INSERT INTO issues (key, state, content_hash, ctx, created_at, updated_at)
                 VALUES (?1, 'DETECTED', ?2, ?3, ?4, ?4)
                 ON CONFLICT(key) DO UPDATE SET state='DETECTED', prev_state=NULL, content_hash=?2,
                   ctx=?3, updated_at=?4",
                params![issue.key, issue.content_hash(), serde_json::to_string(&ctx)?, db::now()],
            )?;
            db::event(c, Some(&issue.key), None, "detected", &json!({"summary": issue.summary, "via": via}))
        }
        Some(s) => bail!("{} is already with the team ({s})", issue.key),
    }
}

/// `dat start [--on <worker>]`: enqueue and pin in one IMMEDIATE transaction, so a running
/// `dat serve` never sees the run before its machine is set, and a concurrent writer makes us
/// wait (busy_timeout) instead of failing a read-to-write upgrade with SQLITE_BUSY.
pub fn start_manual(c: &Connection, issue: &Issue, package: crate::packages::Selection, instructions: Option<String>, on: Option<&str>) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    enqueue_with_package(&tx, issue, "manual", Some(package), instructions)?;
    if let Some(w) = on {
        pin_worker(&tx, &issue.key, w)?;
    }
    tx.commit()?;
    Ok(())
}

/// Rejects an unknown `--on` target before the run is enqueued.
pub fn check_worker(profile: &profile::Profile, worker: &str) -> Result<()> {
    anyhow::ensure!(profile.workers.contains_key(worker),
        "unknown worker {worker}: add it under `workers:` in config/local/{}/profile.yaml", profile.name);
    Ok(())
}

/// `dat start --on <worker>`: the run's machine, fixed before it first needs one (spec §3.2).
pub fn pin_worker(c: &Connection, key: &str, worker: &str) -> Result<()> {
    let ctx: String = c.query_row("SELECT ctx FROM issues WHERE key = ?1", [key], |r| r.get(0))?;
    let mut ctx: Ctx = serde_json::from_str(&ctx)?;
    ctx.worker = Some(worker.into());
    c.execute("UPDATE issues SET ctx = ?2 WHERE key = ?1", params![key, serde_json::to_string(&ctx)?])?;
    db::event(c, Some(key), None, "placed", &json!({"machine": worker, "reason": "dat start --on"}))
}

impl App {
    // ---------- persistence ----------

    pub(crate) fn db<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        f(&self.conn.lock().unwrap())
    }

    pub(crate) fn event(&self, key: &str, kind: &str, data: Value) -> Result<()> {
        self.db(|c| db::event(c, Some(key), None, kind, &data))
    }

    pub fn load(&self, key: &str) -> Result<(IssueState, Option<IssueState>, Ctx)> {
        let (s, p, ctx): (String, Option<String>, String) = self.db(|c| {
            Ok(c.query_row("SELECT state, prev_state, ctx FROM issues WHERE key = ?1", [key], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?)
        })?;
        Ok((parse_state(&s)?, p.as_deref().map(parse_state).transpose()?, serde_json::from_str(&ctx)?))
    }

    fn save(&self, key: &str, from: IssueState, to: IssueState, prev: Option<IssueState>, ctx: &Ctx) -> Result<()> {
        self.db(|c| {
            c.execute(
                "UPDATE issues SET state=?2, prev_state=?3, ctx=?4, repo=?5, updated_at=?6 WHERE key=?1",
                params![key, state_str(to), prev.map(state_str), serde_json::to_string(ctx)?, ctx.repo, db::now()],
            )?;
            if from != to {
                db::event(c, Some(key), None, "state", &json!({"from": from, "to": to, "note": ctx.note}))?;
                // Questions/approvals the issue moved past are stale; pr_ready lives until DONE.
                c.execute(
                    "UPDATE inbox SET state='closed' WHERE team_id=?1 AND state='open'
                       AND id IS NOT ?2 AND (kind != 'pr_ready' OR ?3)",
                    params![key, ctx.inbox, to == IssueState::Done],
                )?;
            }
            Ok(())
        })
    }

    pub(crate) fn save_ctx(&self, key: &str, ctx: &Ctx) -> Result<()> {
        self.db(|c| {
            c.execute("UPDATE issues SET ctx=?2 WHERE key=?1", params![key, serde_json::to_string(ctx)?])?;
            Ok(())
        })
    }

    pub(crate) fn inbox_add(&self, key: &str, kind: &str, title: &str, body: Value) -> Result<String> {
        let id = format!("{key}-{kind}-{}", db::now());
        self.db(|c| {
            c.execute(
                "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6)",
                params![id, key, kind, title, body.to_string(), db::now()],
            )?;
            Ok(())
        })?;
        self.event(key, "inbox", json!({"id": id, "kind": kind, "title": title}))?;
        Ok(id)
    }

    /// Answer text once the inbox item was answered.
    pub(crate) fn inbox_answer(&self, id: &str) -> Result<Option<String>> {
        self.db(|c| {
            Ok(c.query_row(
                "SELECT answer_json FROM inbox WHERE id = ?1 AND state = 'answered'",
                [id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
        })
    }

    /// Tokens and cost per model spent on this issue so far (for inbox summaries).
    pub(crate) fn models_used(&self, key: &str) -> Result<Value> {
        self.db(|c| {
            let mut s = c.prepare(
                "SELECT m.key, COUNT(*), SUM(json_extract(m.value, '$.input')), SUM(json_extract(m.value, '$.output')),
                        SUM(json_extract(m.value, '$.cache_read')), SUM(json_extract(m.value, '$.cache_write')),
                        SUM(json_extract(m.value, '$.cost_usd'))
                 FROM events e, json_each(e.json, '$.models') m
                 WHERE e.team_id = ?1 AND e.kind = 'job_finished' GROUP BY m.key",
            )?;
            let rows = s.query_map([key], |r| {
                Ok((r.get::<_, String>(0)?, json!({"jobs": r.get::<_, i64>(1)?, "input": r.get::<_, i64>(2)?,
                    "output": r.get::<_, i64>(3)?, "cache_read": r.get::<_, i64>(4)?,
                    "cache_write": r.get::<_, i64>(5)?, "cost_usd": r.get::<_, f64>(6)?})))
            })?;
            Ok(Value::Object(rows.collect::<rusqlite::Result<_>>()?))
        })
    }

    /// Estimated [5 h, weekly] quota percentage points spent on this issue.
    pub(crate) fn quota_used(&self, key: &str) -> Result<[f64; 2]> {
        self.db(|c| {
            let per_job = dat_core::quota::load(c)?;
            let ids: Vec<String> = c
                .prepare("SELECT job_id FROM events WHERE team_id = ?1 AND kind = 'job_finished' AND job_id IS NOT NULL")?
                .query_map([key], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(ids.iter().filter_map(|j| per_job.get(j)).fold([0.0; 2], |a, q| [a[0] + q[0], a[1] + q[1]]))
        })
    }

    pub(crate) fn repo(&self, ctx: &Ctx) -> Result<&profile::Repo> {
        let name = ctx.repo.as_deref().context("no repo chosen")?;
        self.profile.repos.get(name).with_context(|| format!("repo {name} not in profile"))
    }

    // ---------- agent jobs ----------

    /// Run one agent job with credential selection, quota bookkeeping,
    /// auto-switch and the commit-per-rw-job rule. Returns the structured output.
    pub async fn agent(&self, key: &str, ctx: &mut Ctx, role: &str, input: Value) -> Result<Value> {
        self.agent_job(key, ctx, role, input, false).await
    }

    /// `finalize`: tool-less follow-up that only turns a finished run's final
    /// report into the structured output.
    async fn agent_job(&self, key: &str, ctx: &mut Ctx, role: &str, mut input: Value, finalize: bool) -> Result<Value> {
        if let (Some(text), Some(obj)) = (&ctx.instructions, input.as_object_mut()) {
            obj.insert("requester_instructions".into(), json!(text));
        }
        let mut agent = match ctx.package.as_ref().map(|s| s.package(&self.root)).transpose()? {
            Some(p) if p.engine == crate::packages::Engine::SingleAgent =>
                p.agent(&self.root, role, ctx.package.as_ref().is_some_and(|s| s.subagents))?,
            _ => self.agents.get(role).with_context(|| format!("role {role} not configured"))?.clone(),
        };
        if let Some(model) = &self.model_override { agent.model = model.clone(); }
        if finalize {
            agent.tools = vec!["Read".into()]; // only for /job/input.json
            agent.subagents = false;
            agent.workspace = crate::config::Workspace { mode: "none".into(), ..Default::default() };
            agent.max_turns = 2;
        }
        if let (Ok(repo), Some(obj)) = (self.repo(ctx), input.as_object_mut()) {
            let c = &repo.commands;
            if (c.setup_host.is_some() || c.setup.is_some()) && agent.workspace.mode == "rw" && !finalize {
                obj.insert("dependencies".into(), json!("Your sandbox has no network, so you cannot install packages. \
                    To add, remove or upgrade a dependency, edit the manifest (package.json / composer.json) and keep going; \
                    do not stop as blocked for that. After your job the orchestrator installs dependencies on the host, \
                    which updates the lockfile and node_modules/vendor, then runs the gates. If a gate fails, you get another \
                    round with the new packages installed. Code against the new API as far as you can read it (e.g. from /refs)."));
            }
        }
        if let Ok(repo) = self.repo(ctx) {
            agent.workspace.readonly = agent.workspace.readonly.iter().map(|p| repo.expand(p)).collect();
            agent.workspace.writable = agent.workspace.writable.iter().map(|p| repo.expand(p)).collect();
        }
        let exec = self.executor(ctx)?;
        let wt = ctx.worktree.clone();
        let refs = if agent.workspace.mode == "none" { vec![] } else { runner::refs(&self.root, &self.profile).await };
        let writes = agent.workspace.mode == "rw" || !agent.workspace.writable.is_empty();
        let _permit = self.sem.acquire().await?;
        let job_id = format!("{key}-{role}-{}", &runner::random_key()?[..8]);
        // This machine's copy of input.json and the transcript (the app reads them here).
        runner::job_dir(&self.root, &job_id, &input)?;
        let (prompt, schema) = runner::load_prompt(&agent)?;

        let mut transient_left: u64 = 3;
        for _ in 0..=self.creds.len() + transient_left as usize {
            let checkpoint = match (&wt, writes) {
                (Some(w), true) => Some(exec.head(w).await?),
                _ => None,
            };
            let cred_id = {
                let states: HashMap<_, _> = self.db(|c| {
                    self.creds.iter().map(|cr| Ok((cr.id.clone(), db::cred_state(c, &cr.id)?))).collect()
                })?;
                let mut running = self.running.lock().unwrap();
                let Some(id) = pool::select(&self.creds, &states, &running, ctx.sticky.as_deref(), db::now())
                else {
                    return Err(NoQuota.into());
                };
                *running.entry(id.clone()).or_default() += 1;
                id
            };
            let reservation = RunningCredential { running: &self.running, id: cred_id.clone() };
            let cred = self.creds.iter().find(|c| c.id == cred_id).unwrap();
            let mut state = self.db(|c| db::cred_state(c, &cred_id))?;
            state.last_used_at = Some(db::now());
            self.db(|c| db::event(c, Some(key), Some(&job_id), "job_started", &json!({"role": role, "credential": cred_id})))?;

            let spec = JobSpec {
                id: job_id.clone(), agent: agent.clone(), prompt: prompt.clone(), schema: schema.clone(),
                input: input.clone(), worktree: wt.clone(), token: cred.token(&self.root)?,
                proxy_key: runner::random_key()?, refs: refs.clone(),
            };
            let op = runner::random_key()?;
            let out = exec.agent_job(spec, &op, &mut |_: &str, sig: &Signal| pool::apply(&mut state, sig, db::now())).await;
            drop(reservation);
            let out = match out {
                Ok(out) => out,
                Err(e) => {
                    // Close the job_started above, or the app shows a job that never ends.
                    self.db(|c| db::event(c, Some(key), Some(&job_id), "job_finished", &json!({
                        "role": role, "credential": cred_id, "error": format!("{e:#}"), "cost_usd": 0.0})))?;
                    return Err(e);
                }
            };
            self.db(|c| {
                db::save_cred_state(c, &state)?;
                db::event(c, Some(key), Some(&job_id), "job_finished", &json!({
                    "role": role, "credential": cred_id, "error": out.error.as_ref().map(|e| format!("{e:?}")),
                    "timed_out": out.timed_out, "cost_usd": out.cost_usd, "tokens": out.tokens, "models": out.models, "output": out.output}))
            })?;
            // Every arm below runs host git on the worktree (commit_all or reset_to).
            if wt.is_some() && writes {
                self.sweep_box(key, ctx).await?;
            }
            match (&out.error, out.output) {
                (Some(ErrorKind::Quota | ErrorKind::Auth), _) => {
                    if let (Some(w), Some(sha)) = (&wt, &checkpoint) {
                        exec.reset_to(w, sha).await?;
                    }
                    ctx.sticky = None;
                }
                (Some(ErrorKind::Transient), _) if transient_left > 0 => {
                    if let (Some(w), Some(sha)) = (&wt, &checkpoint) {
                        exec.reset_to(w, sha).await?;
                    }
                    transient_left -= 1;
                    // ponytail: fixed linear backoff (30/60/90 s); exponential if outages run longer.
                    tokio::time::sleep(std::time::Duration::from_secs(30 * (3 - transient_left))).await;
                }
                (_, Some(output)) if !out.is_error && output["status"] == "blocked" => {
                    bail!("{role} blocked: {}", output["summary"].as_str().unwrap_or_default());
                }
                (_, Some(mut output)) if !out.is_error => {
                    if let (Some(w), true) = (&wt, writes) {
                        exec.commit_all(w, &format!("wip({role}): {}", output["summary"].as_str().unwrap_or(""))).await?;
                    }
                    ctx.sticky = Some(cred_id);
                    output["_job"] = job_id.into(); // transcript: data/jobs/<id>/stream.jsonl
                    return Ok(output);
                }
                // Finished its work but ended with prose instead of the structured output:
                // keep the work, then ask (cheaply, no tools) for the output from its report.
                (None, None) if !out.is_error && !finalize && out.text.as_deref().is_some_and(|t| !t.trim().is_empty()) => {
                    if let (Some(w), true) = (&wt, writes) {
                        exec.commit_all(w, &format!("wip({role}): work before structured output")).await?;
                    }
                    self.event(key, "finalize", json!({"role": role, "job": job_id}))?;
                    return Box::pin(self.agent_job(key, ctx, role, json!({
                        "note": "Your previous run did the job but ended without returning the structured output. \
                            Its final report is in `final_report`. Do not redo the work: return the structured output \
                            now, filled from that report.",
                        "final_report": out.text,
                    }), true)).await;
                }
                _ if out.max_turns && !finalize => {
                    if let (Some(w), true) = (&wt, writes) {
                        exec.commit_all(w, &format!("wip({role}): ran out of turns")).await?;
                    }
                    return Err(OutOfTurns(role.into()).into());
                }
                _ => bail!("{role} failed (timed_out={}): {}", out.timed_out, out.text.unwrap_or_default()),
            }
        }
        Err(NoQuota.into())
    }

    fn issue_json(ctx: &Ctx) -> Value {
        json!({"issue": ctx.issue, "acceptance_criteria": ctx.acceptance, "answers": ctx.answers,
            "existing_pr": ctx.existing_pr})
    }

    // ---------- step ----------

    /// Reviews submitted in the app (inbox rows of kind `review`, already answered).
    pub(crate) fn take_reviews(&self, key: &str) -> Result<Vec<Value>> {
        self.db(|c| {
            let mut s = c.prepare(
                "SELECT id, answer_json FROM inbox WHERE team_id = ?1 AND kind = 'review' AND state = 'answered' ORDER BY created_at, id",
            )?;
            let rows: Vec<(String, String)> =
                s.query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            for (id, _) in &rows {
                c.execute("UPDATE inbox SET state = 'closed' WHERE id = ?1", [id])?;
            }
            Ok(rows.into_iter().filter_map(|(_, a)| serde_json::from_str(&a).ok()).collect())
        })
    }

    /// Cancellation wraps the whole step, including gates and semaphore waits.
    async fn step_cancellable(&self, key: &str) -> Result<()> {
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
        self.save(key, state, IssueState::Done, Some(state), &ctx)?;
        self.db(|c| { c.execute("DELETE FROM stop_requests WHERE key=?1", [key])?; Ok(()) })
    }

    pub async fn step(&self, key: &str) -> Result<()> {
        let (state, prev, mut ctx) = self.load(key)?;
        let features = self.profile.features();
        if (ctx.review.is_some() && !features.reviews) || (ctx.review.is_none() && !features.coding) {
            return Ok(());
        }
        ctx.note = None;
        let mut changes_requested = false;
        // Review track consumes my reviews itself (MY_REVIEW posts them).
        let reviews = if ctx.review.is_some() { vec![] } else { self.take_reviews(key)? };
        for review in reviews {
            self.event(key, "review", review.clone())?;
            if review["verdict"] == "request_changes" {
                ctx.feedback.push(review_feedback(&review));
                changes_requested = true;
            } else {
                self.db(|c| {
                    c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='pr_ready' AND state='open'", [key])?;
                    Ok(())
                })?;
            }
        }
        use IssueState::*;
        if changes_requested && matches!(state, CiWait | Uat | PrReady | PrMonitor | Escalated | Done) {
            ctx.planning_rounds = if ctx.package.as_ref().is_some_and(|p| p.id != "team") {
                0
            } else { ctx.planning_rounds.saturating_sub(1) };
            return self.save(key, state, Planning, Some(state), &ctx);
        }
        let result = self.handle(key, state, &mut ctx).await;
        match result {
            Ok(next) => self.save(key, state, next, if next == state { prev } else { Some(state) }, &ctx),
            Err(e) if e.downcast_ref::<NoQuota>().is_some() => {
                ctx.note = Some("waiting for quota".into());
                self.save(key, state, IssueState::WaitingQuota, Some(state), &ctx)
            }
            Err(e) => {
                let reason = format!("{e:#}");
                ctx.note = Some(reason.clone());
                ctx.inbox = Some(self.inbox_add(key, "escalation", &format!("{key}: needs you ({state:?})"),
                    json!({"state": state, "reason": reason,
                           "how": "answer `retry`, `stop`, or give direction (goes to the manager)"}))?);
                self.save(key, state, IssueState::Escalated, Some(state), &ctx)
            }
        }
    }

    async fn handle(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<IssueState> {
        use IssueState::*;
        if ctx.review.is_some() && matches!(state, ReviewLoop | MyReview | WaitingQuota | Escalated)
            && self.review_closed(ctx).await? {
            return Ok(Done);
        }
        // Waiting states remain usable even if a package needs repairing.
        if !matches!(state, NeedsInfo | PlanReview | Escalated | WaitingQuota | Done) {
            if let Some(p) = &ctx.package { p.package(&self.root)?; }
        }
        Ok(match state {
            Detected if ctx.review.is_some() => ReviewContext,
            Detected => Triage,
            Triage => self.triage(key, ctx).await?,
            NeedsInfo | PlanReview | Escalated => self.waiting_for_me(key, state, ctx)?,
            Planning if self.is_light(ctx)? => self.light_work(key, ctx).await?,
            Planning => self.planning(key, ctx).await?,
            Chunks => self.chunks(key, ctx).await?,
            CodeReview | Verify => PrDraft,
            PrDraft => self.pr_draft(key, ctx).await?,
            CiWait => self.ci_wait(key, ctx).await?,
            Uat => PrReady,
            PrReady => self.pr_ready(key, ctx).await?,
            PrMonitor => self.pr_monitor(ctx).await?,
            WaitingQuota => {
                let (_, prev, _) = self.load(key)?;
                if self.quota_available()? { prev.unwrap_or(Triage) } else { WaitingQuota }
            }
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
        let repo = self.repo(ctx)?.clone();
        // Save the attempt before the call so restarts cannot reset the retry cap.
        ctx.planning_rounds += 1;
        self.save_ctx(key, ctx)?;
        let out = self.agent(key, ctx, "lead", json!({
            "issue": ctx.issue, "acceptance_criteria": ctx.acceptance, "answers": ctx.answers,
            "feedback": ctx.feedback, "previous_result": ctx.lead_output, "base_sha": ctx.base_sha,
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
            self.event(key, "gate", json!({"name": r.name, "ok": r.ok}))?;
            if !r.ok { ctx.feedback.push(format!("{} failed:\n{}", r.name, r.output)); }
        }
        if !ctx.feedback.is_empty() {
            return Ok(IssueState::Planning);
        }
        Ok(IssueState::PrDraft)
    }

    fn quota_available(&self) -> Result<bool> {
        let states: HashMap<_, _> = self.db(|c| {
            self.creds.iter().map(|cr| Ok((cr.id.clone(), db::cred_state(c, &cr.id)?))).collect()
        })?;
        let running = self.running.lock().unwrap();
        Ok(pool::select(&self.creds, &states, &running, None, db::now()).is_some())
    }

    fn waiting_for_me(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<IssueState> {
        use IssueState::*;
        let Some(answer) = ctx.inbox.as_deref().map(|id| self.inbox_answer(id)).transpose()?.flatten() else {
            return Ok(state);
        };
        ctx.inbox = None;
        let a = answer.trim();
        if state == Escalated && ctx.package.as_ref().is_some_and(|p| p.id != "team") {
            ctx.planning_rounds = 0; // An explicit retry/direction grants another bounded attempt.
        }
        Ok(match state {
            NeedsInfo => {
                ctx.answers.push(a.to_string());
                Triage
            }
            PlanReview if a.eq_ignore_ascii_case("approve") => Chunks,
            PlanReview => {
                ctx.feedback.push(format!("Requester's plan review: {a}"));
                Planning
            }
            // Triage never finished, or nothing was built yet: re-triage (the refiner may
            // now pick the repo or an existing PR to continue); a direction is an answer.
            _ if ctx.review.is_none() && (ctx.repo.is_none() || state == Escalated && Self::untouched(ctx))
                && !a.eq_ignore_ascii_case("stop") => {
                if !a.eq_ignore_ascii_case("retry") {
                    ctx.answers.push(a.to_string());
                }
                Triage
            }
            _ if a.eq_ignore_ascii_case("retry") => self.load(key)?.1.unwrap_or(Triage),
            _ if a.eq_ignore_ascii_case("stop") => Done,
            // Reviews have no manager to direct: any other answer retries.
            _ if ctx.review.is_some() => self.load(key)?.1.unwrap_or(ReviewContext),
            _ => {
                ctx.feedback.push(format!("Requester's direction: {a}"));
                Planning
            }
        })
    }

    async fn triage(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let repos: Vec<&String> = self.profile.repos.keys().collect();
        let mut input = Self::issue_json(ctx);
        input["repos"] = json!(repos);
        input["required_fields"] = json!(self.profile.pr.required_fields);
        let out = self.agent(key, ctx, "refiner", input).await?;
        let p = &out["payload"];
        ctx.repo = p["repo"].as_str().filter(|r| self.profile.repos.contains_key(*r)).map(String::from);
        ctx.acceptance = serde_json::from_value(p["acceptance_criteria"].clone()).unwrap_or_default();
        ctx.fields.extend(serde_json::from_value::<BTreeMap<String, String>>(p["fields"].clone()).unwrap_or_default());
        if let (Some(id), Some(name), None, true) = (p["existing_pr"].as_u64(), ctx.repo.clone(), &ctx.existing_pr, Self::untouched(ctx)) {
            self.adopt_pr(key, ctx, &name, id).await?;
        }
        let missing: Vec<&String> =
            self.profile.pr.required_fields.iter().filter(|f| !ctx.fields.contains_key(*f)).collect();
        if p["ready"] == true && ctx.repo.is_some() && missing.is_empty() {
            return Ok(IssueState::Planning);
        }
        let mut questions: Vec<String> = serde_json::from_value(p["questions"].clone()).unwrap_or_default();
        questions.extend(missing.iter().map(|f| format!("Please provide `{f}`.")));
        if ctx.repo.is_none() {
            questions.push(format!("Which repo? One of: {}", self.profile.repos.keys().cloned().collect::<Vec<_>>().join(", ")));
        }
        ctx.inbox = Some(self.inbox_add(key, "needs_info", &format!("{key}: questions before starting"),
            json!({"questions": questions, "summary": out["summary"]}))?);
        Ok(IssueState::NeedsInfo)
    }

    /// Continue an open PR instead of opening a new one; closed or missing PRs are ignored.
    async fn adopt_pr(&self, key: &str, ctx: &mut Ctx, name: &str, id: u64) -> Result<()> {
        let repo = self.repo(ctx)?.clone();
        let vcs = Vcs::for_repo(&self.root, &repo)?;
        let info = match vcs.pr_info(&repo, name, id).await {
            Ok(i) if i.state.eq_ignore_ascii_case("OPEN") && !i.branch.is_empty() => i,
            other => {
                self.event(key, "existing_pr", json!({"id": id, "ignored": format!("{:?}", other.map(|i| i.state))}))?;
                return Ok(());
            }
        };
        let comments = vcs.pr_comments(&repo, name, id).await.unwrap_or_default();
        self.event(key, "existing_pr", json!({"id": id, "url": info.url, "branch": info.branch}))?;
        ctx.pr = Some(Pr { id, url: info.url.clone() });
        ctx.pr_body = Some(info.description.clone());
        ctx.existing_pr = Some(json!({"id": id, "url": info.url, "branch": info.branch, "title": info.title,
            "description": info.description, "comments": comments}));
        // A worktree made from base before the PR was known: move it onto the PR branch.
        if let (Some(wt), Some(branch)) = (ctx.worktree.clone(), ctx.branch.clone()) {
            self.sweep_box(key, ctx).await?; // baseline gates may have started a box
            let exec = self.executor(ctx)?;
            exec.restart(&wt, &branch, &info.branch).await?;
            ctx.base_sha = Some(exec.head(&wt).await?);
            ctx.baseline_ok = None;
        }
        Ok(())
    }

    /// Nothing built or published yet: re-triaging loses no work.
    fn untouched(ctx: &Ctx) -> bool {
        ctx.pr.is_none() && match (&ctx.worktree, &ctx.base_sha) {
            (None, _) => true,
            (Some(w), Some(base)) => git::head(w).is_ok_and(|h| &h == base),
            _ => false,
        }
    }

    async fn ensure_worktree(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        let repo = self.repo(ctx)?.clone();
        if ctx.worktree.is_none() {
            let name = ctx.repo.clone().context("repository name")?;
            let source = repo.ensure_source(&self.root, &name).await?;
            let branch = self.profile.branch(key);
            let start = match ctx.existing_pr.as_ref().and_then(|p| p["branch"].as_str()) {
                Some(pr_branch) => pr_branch.to_string(),
                None => repo.base_branch()?,
            };
            let exec = self.executor(ctx)?;
            let wt = exec.prepare_worktree(&WorktreeSpec {
                key: key.into(), repo_name: name, branch: branch.clone(), start, source: Some(source),
            }).await?;
            ctx.base_sha = Some(exec.head(&wt).await?);
            ctx.branch = Some(branch);
            ctx.worktree = Some(wt);
            self.save_ctx(key, ctx)?;
        }
        if let Some(r) = self.run_gate(key, ctx, GateKind::Setup).await?.into_iter().next() {
            self.event(key, "gate", json!({"name": r.name, "ok": r.ok}))?;
            if !r.ok {
                bail!("setup failed:\n{}", r.output);
            }
        }
        if ctx.baseline_ok.is_none() {
            let ok = self.run_gate(key, ctx, GateKind::Tests).await?.into_iter().next().is_none_or(|r| r.ok);
            ctx.baseline_ok = Some(ok);
            self.event(key, "gate", json!({"name": "baseline", "ok": ok}))?;
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }

    async fn planning(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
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
        input["feedback"] = json!(ctx.feedback);
        input["previous_plan"] = ctx.plan.clone().unwrap_or_default();
        let out = self.agent(key, ctx, "manager", input).await?;
        let plan = out["payload"].clone();
        let chunks = plan["chunks"].as_array().map_or(0, Vec::len);
        if chunks == 0 {
            bail!("manager produced no chunks: {}", out["summary"]);
        }
        ctx.plan = Some(plan.clone());
        ctx.feedback.clear();
        ctx.chunk_idx = 0;
        ctx.chunk_step.clear();
        let pr = &self.profile.plan_review;
        let labelled = ctx.issue.as_ref().is_some_and(|i| i.labels.contains(&pr.label));
        if plan["size"] == "big" || chunks > pr.max_chunks || labelled {
            ctx.inbox = Some(self.inbox_add(key, "plan_review", &format!("{key}: plan ready for review"),
                json!({"plan": plan, "how": "answer `approve`, or give corrections"}))?);
            return Ok(IssueState::PlanReview);
        }
        Ok(IssueState::Chunks)
    }

    // ---------- chunks ----------

    async fn chunks(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let chunks: Vec<Value> = ctx.plan.as_ref().and_then(|p| p["chunks"].as_array().cloned()).unwrap_or_default();
        while ctx.chunk_idx < chunks.len() {
            let chunk = chunks[ctx.chunk_idx].clone();
            self.chunk(key, ctx, &chunk).await?;
            ctx.chunk_idx += 1;
            ctx.chunk_step.clear();
            self.save_ctx(key, ctx)?;
        }
        Ok(IssueState::CodeReview)
    }

    /// The machine that owns this run (spec §3.1).
    pub(crate) fn executor(&self, ctx: &Ctx) -> Result<Arc<dyn Executor>> {
        match &ctx.worker {
            None => Ok(Arc::new(LocalExecutor::new(&self.root, self.profile.boxes.clone()))),
            Some(name) => Ok(self.remote(name)?),
        }
    }

    pub(crate) fn remote(&self, name: &str) -> Result<Arc<crate::worker::remote::RemoteExecutor>> {
        use crate::worker::remote::{RemoteExecutor, Transport};
        let w = self.profile.workers.get(name)
            .with_context(|| format!("worker {name} is not configured in config/local/{}/profile.yaml", self.profile.name))?;
        let mut remotes = self.remotes.lock().unwrap();
        if let Some(r) = remotes.get(name) {
            return Ok(r.clone());
        }
        let r = Arc::new(RemoteExecutor::new(name, &self.root, Transport::Command(w.transport_argv()), w.jobs)?);
        remotes.insert(name.into(), r.clone());
        Ok(r)
    }

    /// Gate inputs for this run; the executor adds its root, box limits and sink.
    pub(crate) fn gate_spec(&self, key: &str, ctx: &Ctx) -> Result<GateSpec> {
        Ok(GateSpec {
            key: key.into(), repo_name: ctx.repo.clone().context("repository name")?, repo: self.repo(ctx)?.clone(),
            wt: Self::wt(ctx)?, base_sha: ctx.base_sha.clone(), managed: true,
        })
    }

    /// Runs a gate on the run's machine; box events go to the run's event log.
    pub(crate) async fn run_gate(&self, key: &str, ctx: &Ctx, kind: GateKind) -> Result<Vec<GateResult>> {
        let spec = self.gate_spec(key, ctx)?;
        self.executor(ctx)?.gate(&spec, kind, self.box_sink(key)).await
    }

    fn box_sink(&self, key: &str) -> crate::stack::Sink {
        let (root, k) = (self.root.clone(), key.to_string());
        Arc::new(move |kind, data| {
            if let Ok(c) = db::open(&root.join("data/state.db")) { let _ = db::event(&c, Some(&k), None, kind, &data); }
        })
    }

    /// Box repos: a running stack may have created root-owned files since the last gate, which
    /// would break host git (`add -A`, `clean`). Sweep before git touches the worktree.
    async fn sweep_box(&self, key: &str, ctx: &Ctx) -> Result<()> {
        if self.repo(ctx).is_ok_and(|r| r.stack.is_some()) {
            self.executor(ctx)?.sweep(key, self.box_sink(key)).await?;
        }
        Ok(())
    }

    pub(crate) fn wt(ctx: &Ctx) -> Result<PathBuf> {
        ctx.worktree.clone().context("no worktree")
    }

    async fn chunk(&self, key: &str, ctx: &mut Ctx, chunk: &Value) -> Result<()> {
        let repo = self.repo(ctx)?.clone();
        let wt = Self::wt(ctx)?;
        let layout = json!({"src": repo.layout.src, "tests": repo.layout.tests});
        let base = |ctx: &Ctx| json!({"chunk": chunk, "layout": layout, "brief": ctx.brief});
        loop {
            match ctx.chunk_step.as_str() {
                "" => {
                    ctx.chunk_base = Some(self.executor(ctx)?.head(&wt).await?);
                    ctx.chunk_step = if chunk["tests"] == false { "tests_approved" } else { "write_tests" }.into();
                }
                "write_tests" => {
                    let mut findings = Value::Null;
                    for round in 0..=MAX_DEBATE_ROUNDS {
                        let mut input = base(ctx);
                        input["findings"] = findings;
                        self.agent(key, ctx, "test_author", input).await?;
                        let run = self.run_gate(key, ctx, GateKind::Tests).await?.into_iter().next();
                        let passes = run.as_ref().is_none_or(|r| r.ok);
                        // Refactors: guard tests pin current behaviour, so they pass now.
                        // Behaviour changes: new tests must fail first (only meaningful
                        // when the suite was green before).
                        let refactor = chunk["refactor"] == true;
                        let ok = if refactor { passes } else { !(ctx.baseline_ok == Some(true) && passes) };
                        if ok {
                            break;
                        }
                        if round == MAX_DEBATE_ROUNDS {
                            bail!(if refactor { "guard tests fail on the current code" } else { "new tests still pass before any implementation" });
                        }
                        findings = if refactor {
                            json!([{"id": "guard", "severity": "blocker", "file": repo.layout.tests,
                                "claim": "This is a refactor, but the tests fail on the current code.",
                                "suggestion": format!("Tests must pin today's behaviour. Output:\n{}",
                                    run.map(|r| r.output).unwrap_or_default())}])
                        } else {
                            json!([{"id": "red", "severity": "blocker", "file": repo.layout.tests,
                                "claim": "The test suite passes, so the new tests don't exercise the new behaviour.",
                                "suggestion": "Assert the behaviour described in the chunk acceptance criteria."}])
                        };
                    }
                    ctx.chunk_step = "review_tests".into();
                }
                "review_tests" => {
                    self.review_loop(key, ctx, chunk, "test_reviewer", "test_author", false).await?;
                    ctx.chunk_step = "tests_approved".into();
                }
                "tests_approved" => {
                    self.implement(key, ctx, chunk, &repo).await?;
                    ctx.chunk_step = "review_code".into();
                }
                "review_code" => {
                    self.review_loop(key, ctx, chunk, "chunk_reviewer", "implementer", true).await?;
                    return Ok(());
                }
                other => bail!("unknown chunk step {other}"),
            }
            self.save_ctx(key, ctx)?;
        }
    }

    async fn implement(&self, key: &str, ctx: &mut Ctx, chunk: &Value, repo: &profile::Repo) -> Result<()> {
        let failing = self.run_gate(key, ctx, GateKind::Tests).await?.into_iter().next().map(|r| r.output).unwrap_or_default();
        let mut input = json!({"chunk": chunk, "brief": ctx.brief, "failing": failing});
        for _ in 0..MAX_DEBATE_ROUNDS {
            let out = self.agent(key, ctx, "implementer", input.clone()).await?;
            if out["status"] != "dispute" {
                return self.green_fix(key, ctx, chunk, repo).await;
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
        }
        bail!("implementer kept disputing the tests")
    }

    async fn green_fix(&self, key: &str, ctx: &mut Ctx, chunk: &Value, _repo: &profile::Repo) -> Result<()> {
        for attempt in 0..=MAX_GATE_FIXES {
            let results = self.run_gate(key, ctx, GateKind::Green).await?;
            for r in &results {
                self.event(key, "gate", json!({"name": r.name, "ok": r.ok}))?;
            }
            let Some(failed) = results.iter().find(|r| !r.ok) else { return Ok(()) };
            if attempt == MAX_GATE_FIXES {
                bail!("{} still failing after {MAX_GATE_FIXES} fixes:\n{}", failed.name, failed.output);
            }
            self.agent(key, ctx, "implementer", json!({"chunk": chunk, "brief": ctx.brief,
                "gate_failure": {"gate": failed.name, "output": failed.output}})).await?;
        }
        Ok(())
    }

    fn defer_nits(&self, key: &str, ctx: &Ctx, role: &str, findings: &[Value]) -> Result<()> {
        self.db(|c| {
            for f in findings.iter().filter(|f| !finding_blocks(f)) {
                c.execute(
                    "INSERT OR IGNORE INTO findings (id, team_id, repo, source_role, json, verdict_severity, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'nit', 'deferred')",
                    params![format!("{key}-{role}-{}-{}", ctx.chunk_idx, f["id"].as_str().unwrap_or("?")),
                            key, ctx.repo, role, f.to_string()],
                )?;
            }
            Ok(())
        })
    }

    /// Reviewer ↔ author rounds, capped; unresolved → manager tiebreak (§3.3).
    async fn review_loop(&self, key: &str, ctx: &mut Ctx, chunk: &Value, reviewer: &str, author: &str, green: bool) -> Result<()> {
        let wt = Self::wt(ctx)?;
        let exec = self.executor(ctx)?;
        let repo = self.repo(ctx)?.clone();
        let since = ctx.chunk_base.clone().context("chunk_base")?;
        let mut responses = Value::Null;
        let mut open: Vec<Value> = vec![];
        for _ in 0..=MAX_DEBATE_ROUNDS {
            let diff = exec.diff(&wt, &since, false).await?;
            let r = self.agent(key, ctx, reviewer, json!({"chunk": chunk, "diff": diff, "responses": responses})).await?;
            let findings: Vec<Value> = r["payload"]["findings"].as_array().cloned().unwrap_or_default();
            self.defer_nits(key, ctx, reviewer, &findings)?;
            open = findings.into_iter().filter(finding_blocks).collect();
            if r["payload"]["verdict"] == "approve" || open.is_empty() {
                return Ok(());
            }
            let a = self.agent(key, ctx, author, json!({"chunk": chunk, "brief": ctx.brief, "findings": open})).await?;
            responses = a["payload"]["responses"].clone();
            if green {
                self.green_fix(key, ctx, chunk, &repo).await?;
            }
        }
        let t = self.agent(key, ctx, "manager_tiebreak", json!({"chunk": chunk,
            "dispute": {"findings": open, "responses": responses, "diff": exec.diff(&wt, &since, false).await?},
            "kind": format!("{reviewer} vs {author}")})).await?;
        if t["payload"]["decision"] == "reviewer" {
            self.agent(key, ctx, author, json!({"chunk": chunk, "brief": ctx.brief, "instruction": t["payload"]["instruction"]})).await?;
            if green {
                self.green_fix(key, ctx, chunk, &repo).await?;
            }
        }
        Ok(())
    }

    // ---------- PR ----------

    async fn pr_draft(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let repo_name = ctx.repo.clone().context("repo")?;
        let repo = self.repo(ctx)?.clone();
        let wt = Self::wt(ctx)?;
        let base = ctx.base_sha.clone().context("base_sha")?;
        let exec = self.executor(ctx)?;
        let out = if self.is_light(ctx)? {
            ctx.lead_output.clone().context("lead has not prepared a PR")?
        } else { self.agent(key, ctx, "pr_writer", json!({"issue": ctx.issue, "plan": ctx.plan,
            "diff_stat": exec.diff(&wt, &base, true).await?, "diff": exec.diff(&wt, &base, false).await?,
            "required_sections": repo.pr.required_sections, "fields": ctx.fields})).await? };
        let p = &out["payload"];
        let text = |k: &str| p[k].as_str().unwrap_or_default().to_string();
        let issue_url = ctx.issue.as_ref().map(|i| i.url.clone()).unwrap_or_default();
        let mut body = profile::render(&self.profile.template(&self.root, "pr_body.md")?, &[
            ("jira_link", &issue_url), ("summary", &text("summary")),
            ("changes", &text("changes")), ("testing", &text("testing")),
        ]);
        for section in &repo.pr.required_sections {
            let content = p["sections"][section].as_str().unwrap_or("").trim().to_string();
            body.push_str(&format!("\n\n{section}\n{content}\n"));
        }
        exec.squash(&wt, &base, &text("title")).await?;
        let branch = ctx.branch.clone().context("branch")?;
        let remote = ctx.existing_pr.as_ref().and_then(|p| p["branch"].as_str()).unwrap_or(&branch).to_string();
        if repo.vcs != "local" {
            git::push(&wt, &branch, &remote)?;
        }
        let vcs = Vcs::for_repo(&self.root, &repo)?;
        let draft = repo.has_uat() && self.profile.vcs_defaults.draft_until_uat;
        let pr = match &ctx.pr {
            // Continued PR: keep its description (ctx.pr_body), just add commits.
            Some(pr) if ctx.existing_pr.is_some() => pr.clone(),
            Some(pr) => {
                vcs.update_pr(&repo, &repo_name, pr.id, &body, draft).await?;
                pr.clone()
            }
            None => vcs.create_pr(&repo, &repo_name, &branch, &text("title"), &body, draft).await?,
        };
        self.event(key, "pr", json!({"url": pr.url, "draft": draft}))?;
        if ctx.existing_pr.is_none() {
            ctx.pr_body = Some(body);
        }
        ctx.pr = Some(pr);
        ctx.ci_since = db::now();
        ctx.next_check = db::now() + CI_CHECK_SECS;
        Ok(IssueState::CiWait)
    }

    async fn ci_wait(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        if db::now() < ctx.next_check {
            return Ok(IssueState::CiWait);
        }
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let head = self.executor(ctx)?.head(&Self::wt(ctx)?).await?;
        let ci = Vcs::for_repo(&self.root, &repo)?.ci(&repo, &name, &head).await?;
        ctx.next_check = db::now() + CI_CHECK_SECS;
        Ok(match ci {
            Ci::Success => IssueState::Uat,
            Ci::None if db::now() - ctx.ci_since > NO_CI_AFTER_SECS => {
                self.event(key, "ci", json!({"status": "none reported, continuing"}))?;
                IssueState::Uat
            }
            Ci::None | Ci::Pending => IssueState::CiWait,
            Ci::Failed { url } => {
                ctx.feedback.push(format!("CI failed on the PR: {url}. Find the cause and fix it."));
                IssueState::Planning
            }
        })
    }

    async fn pr_ready(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let pr = ctx.pr.clone().context("pr")?;
        let vcs = Vcs::for_repo(&self.root, &repo)?;
        vcs.update_pr(&repo, &name, pr.id, ctx.pr_body.as_deref().unwrap_or_default(), false).await?;
        if self.profile.tracker.comment_on_pr && !ctx.pr_commented && !key.starts_with(CHAT_PREFIX) {
            let text = profile::render(&self.profile.template(&self.root, "jira_comment.md")?, &[
                ("pr_url", &pr.url), ("summary", ctx.plan.as_ref().and_then(|p| p["approach"].as_str()).unwrap_or("")),
            ]);
            self.tracker.comment(key, &text).await?;
            ctx.pr_commented = true;
            self.save_ctx(key, ctx)?;
        }
        self.inbox_add(key, "pr_ready", &format!("{key}: PR ready for your review"),
            json!({"url": pr.url, "models": self.models_used(key)?, "quota": self.quota_used(key)?}))?;
        ctx.next_check = db::now() + PR_CHECK_SECS;
        Ok(IssueState::PrMonitor)
    }

    async fn pr_monitor(&self, ctx: &mut Ctx) -> Result<IssueState> {
        if db::now() < ctx.next_check {
            return Ok(IssueState::PrMonitor);
        }
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let pr = ctx.pr.clone().context("pr")?;
        let state = Vcs::for_repo(&self.root, &repo)?.pr_state(&repo, &name, pr.id).await?;
        ctx.next_check = db::now() + PR_CHECK_SECS;
        Ok(if state == "OPEN" { IssueState::PrMonitor } else { IssueState::Done })
    }

    // ---------- polling + loop ----------

    pub async fn poll(&self) -> Result<()> {
        let keyword = &self.profile.tracker.trigger_keyword;
        for issue in self.tracker.search(&self.profile.tracker.jql).await? {
            if !issue.triggered(keyword) {
                continue;
            }
            let hash = issue.content_hash();
            let known: Option<String> = self.db(|c| {
                Ok(c.query_row("SELECT content_hash FROM issues WHERE key = ?1", [&issue.key], |r| r.get(0)).optional()?)
            })?;
            match known {
                None => self.db(|c| enqueue(c, &issue, "trigger comment"))?,
                Some(h) if h != hash => {
                    if self.active.lock().unwrap().contains(&issue.key) {
                        continue; // picked up next poll, after the running step saved
                    }
                    let (state, prev, mut ctx) = self.load(&issue.key)?;
                    ctx.issue = Some(issue.clone());
                    let next = if state == IssueState::NeedsInfo { IssueState::Triage } else { state };
                    self.save(&issue.key, state, next, prev, &ctx)?;
                    self.db(|c| {
                        c.execute("UPDATE issues SET content_hash=?2 WHERE key=?1", params![issue.key, hash])?;
                        db::event(c, Some(&issue.key), None, "issue_updated", &json!({}))
                    })?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Boxes that outlived a serve restart may have left root-owned files that would make
    /// `recover`'s reset/clean fail. Best effort: a failure is logged, startup goes on.
    async fn sweep_surviving_boxes(&self) {
        let boxes = match crate::stack::list() {
            Ok(b) => b,
            Err(e) => return eprintln!("startup sweep: {e:#}"),
        };
        for b in boxes.into_iter().filter(|b| b.managed && b.running) {
            if let Err(e) = crate::stack::sweep_now(&self.root, &b.key, &self.box_sink(&b.key)).await {
                eprintln!("startup sweep of {}: {e:#}", b.key);
            }
        }
    }

    /// Unpauses this root's boxes a crashed dat or a late `docker pause` left frozen
    /// (`runner::thaw_stranded`); a frozen box would otherwise be reused as if it ran.
    async fn thaw_stranded_boxes(&self) {
        let root = self.root.clone();
        match tokio::task::spawn_blocking(move || crate::runner::thaw_stranded(&root, true)).await {
            Ok(thawed) => for b in thawed { eprintln!("thawed {b}: it was left frozen"); },
            Err(e) => eprintln!("thaw of frozen boxes: {e}"),
        }
    }

    /// After a crash/kill: jobs that were running are gone, their partial work
    /// too (HEAD is always the last finished job, §8.3). States re-run.
    fn recover(&self) -> Result<()> {
        // Only this root's: a loopback worker on the same Docker runs its own. Unlabelled ones
        // predate the labels, when there was one root.
        let format = format!("{{{{.ID}}}}\t{}", crate::runner::PS_ROOT_COLUMNS);
        let out = std::process::Command::new("docker").args(["ps", "-a", "--filter", "label=dat.job", "--format", &format]).output()?;
        for id in jobs_to_recover(&self.root, &String::from_utf8_lossy(&out.stdout)) {
            let _ = std::process::Command::new("docker").args(["rm", "-f", &id]).output();
        }
        let ctxs: Vec<String> = self.db(|c| {
            let mut s = c.prepare("SELECT ctx FROM issues WHERE state != 'DONE'")?;
            let rows = s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        for ctx in ctxs {
            let ctx: Ctx = serde_json::from_str(&ctx)?;
            let features = self.profile.features();
            if (ctx.review.is_some() && !features.reviews) || (ctx.review.is_none() && !features.coding) {
                continue;
            }
            if let Some(wt) = ctx.worktree.filter(|w| w.exists()) {
                git::reset_to(&wt, &git::head(&wt)?)?;
            }
        }
        Ok(())
    }

    /// Removes boxes whose run is DONE, gone, or in a state without gates.
    async fn reap_boxes(self: Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.reaping.swap(true, Ordering::SeqCst) { return; }
        // Cleared on drop, so a panic in a pass can't switch the reaper off for good.
        let _pass = ClearOnDrop(&self.reaping);
        self.thaw_stranded_boxes().await;
        let keep: Result<HashSet<String>> = self.db(|c| {
            let mut s = c.prepare("SELECT key, state FROM issues WHERE state != 'DONE'")?;
            let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows.into_iter().filter(|(_, st)| parse_state(st).is_ok_and(needs_box)).map(|(k, _)| k).collect())
        });
        match keep {
            Ok(keep) => match crate::stack::reap(&self.root, |k| keep.contains(k), false).await {
                Ok((removed, failed)) => {
                    for key in removed { let _ = self.event(&key, "box_down", json!({})); }
                    // Retried with backoff (1, 2, 4 … 30 min); the event only when the error changes.
                    for (key, err, changed) in failed {
                        eprintln!("box reaper: {key}: {err}");
                        if changed { let _ = self.event(&key, "box_teardown_failed", json!({"error": err})); }
                    }
                }
                Err(e) => eprintln!("box reaper: {e:#}"),
            },
            Err(e) => eprintln!("box reaper: {e:#}"),
        }
    }

    pub async fn serve(self: Arc<Self>) -> Result<()> {
        // Before the sweep, which only sees running (not paused) boxes.
        self.thaw_stranded_boxes().await;
        if self.profile.features().coding || self.profile.features().reviews {
            self.sweep_surviving_boxes().await;
            self.recover()?;
        }
        tokio::spawn(self.clone().reap_boxes());
        let revision = crate::settings::revision(&self.root)?;
        let mut next_poll = 0;
        let mut next_reap = db::now() + 60;
        loop {
            if crate::settings::revision(&self.root)? != revision {
                if self.active.lock().unwrap().is_empty() {
                    eprintln!("settings changed; reloading profile and credentials");
                    return Ok(());
                }
                // Stop scheduling; let current steps persist their results first.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            if db::now() >= next_poll {
                if let Err(e) = if self.profile.features().coding { self.poll().await } else { Ok(()) } {
                    eprintln!("poll failed: {e:#}");
                }
                if let Err(e) = if self.profile.features().reviews { self.poll_reviews().await } else { Ok(()) } {
                    eprintln!("review poll failed: {e:#}");
                }
                next_poll = db::now() + POLL_SECS;
            }
            if db::now() >= next_reap {
                next_reap = db::now() + 60;
                tokio::spawn(self.clone().reap_boxes());
            }
            let keys: Vec<String> = self.db(|c| {
                let mut s = c.prepare("SELECT key FROM issues WHERE state != 'DONE' ORDER BY created_at")?;
                let rows = s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })?;
            for key in keys {
                if !self.active.lock().unwrap().insert(key.clone()) {
                    continue;
                }
                let app = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = app.step_cancellable(&key).await {
                        eprintln!("{key}: {e:#}");
                    }
                    app.active.lock().unwrap().remove(&key);
                });
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    }
}

/// `docker ps` lines `<id>\t<root id>\t<root path>` of `dat.job` containers: those a restarted
/// `root` removes. Another root's stay; unlabelled ones go (they predate the labels).
fn jobs_to_recover(root: &std::path::Path, ps: &str) -> Vec<String> {
    ps.lines()
        .filter_map(|l| {
            let (id, cols) = l.split_once('\t').unwrap_or((l, ""));
            let ours = crate::runner::root_match_columns(root, cols) != crate::runner::RootMatch::Theirs;
            (ours && !id.trim().is_empty()).then(|| id.trim().to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn recover_removes_only_this_roots_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let id = crate::runner::root_id(root).unwrap();
        let path = root.display();
        let ps = format!("a\t{id}\t{path}\nb\t\t{path}/\nc\t\t\nd\tsomeone-else\t{path}\ne\t\t/another/root\nf\t\trelative/path\n");
        assert_eq!(super::jobs_to_recover(root, &ps), ["a", "b", "c"]);
    }

    #[test]
    fn boxes_only_live_in_gate_states() {
        use IssueState::*;
        for s in [Planning, Chunks, CodeReview, Verify] { assert!(needs_box(s), "{s:?}"); }
        for s in [Detected, Triage, NeedsInfo, PlanReview, PrDraft, CiWait, Uat, PrReady, PrMonitor, Done, Escalated, WaitingQuota,
                  ReviewContext, ReviewLoop, MyReview, ReviewWatch] { assert!(!needs_box(s), "{s:?}"); }
    }

    #[test]
    fn reaper_flag_clears_after_a_panic() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let flag = AtomicBool::new(true);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _pass = ClearOnDrop(&flag);
            panic!("reaper pass blew up");
        }));
        assert!(r.is_err());
        assert!(!flag.load(Ordering::SeqCst));
    }

    use super::*;

    fn test_app(root: &std::path::Path, profile: profile::Profile, conn: Connection) -> App {
        App {
            profile, tracker: Tracker::Local { dir: root.into() }, creds: vec![], agents: Default::default(),
            model_override: None, conn: Mutex::new(conn), running: Default::default(), sem: tokio::sync::Semaphore::new(1),
            active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(), root: root.into(),
        }
    }

    #[tokio::test]
    async fn runs_pinned_to_a_worker_use_its_executor() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker, jobs: 2}\n", "{}\n");
        let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
        let issue: Issue = serde_json::from_str(r#"{"key":"W-1","summary":"test"}"#).unwrap();
        enqueue(&conn, &issue, "test").unwrap();
        pin_worker(&conn, "W-1", "desk").unwrap();
        let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
        let (_, _, ctx) = app.load("W-1").unwrap();
        assert_eq!(ctx.worker.as_deref(), Some("desk"));
        assert_eq!(app.executor(&ctx).unwrap().worker(), Some("desk"));
        assert!(Arc::ptr_eq(&app.remote("desk").unwrap(), &app.remote("desk").unwrap()), "one connection manager per worker");
        assert_eq!(app.executor(&Ctx::default()).unwrap().worker(), None);
        let lost = Ctx { worker: Some("gone".into()), ..Default::default() };
        assert!(app.executor(&lost).err().unwrap().to_string().contains("config/local/t/profile.yaml"));
        assert!(check_worker(&app.profile, "gone").is_err() && check_worker(&app.profile, "desk").is_ok());
        app.db(|c| {
            let machine: String = c.query_row("SELECT json_extract(json, '$.machine') FROM events WHERE kind = 'placed'", [], |r| r.get(0))?;
            assert_eq!(machine, "desk");
            Ok(())
        }).unwrap();
    }

    #[test]
    fn start_on_enqueues_pins_and_places_together() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.db");
        let conn = db::open(&path).unwrap();
        let issue: Issue = serde_json::from_str(r#"{"key":"W-2","summary":"test"}"#).unwrap();
        let pkg = || crate::packages::Selection { id: "team".into(), version: 1, subagents: false };
        // A serve writing at the same moment: we wait for its lock instead of failing with SQLITE_BUSY.
        let other = db::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        other.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('X-1', 'DONE', '{}', 0, 0)", []).unwrap();
        let started = std::thread::spawn(move || {
            start_manual(&conn, &issue, pkg(), None, Some("desk")).map(|_| conn)
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        other.execute_batch("COMMIT").unwrap();
        let conn = started.join().unwrap().unwrap();
        let (state, worker, package): (String, Option<String>, Option<String>) = conn.query_row(
            "SELECT state, json_extract(ctx, '$.worker'), json_extract(ctx, '$.package.id') FROM issues WHERE key = 'W-2'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((state.as_str(), worker.as_deref(), package.as_deref()), ("DETECTED", Some("desk"), Some("team")));
        let placed = |c: &Connection| c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'placed' AND team_id = 'W-2'", [], |r| r.get::<_, u32>(0)).unwrap();
        assert_eq!(placed(&conn), 1);
        // A failed start writes nothing: no second placement for a run already with the team.
        let issue: Issue = serde_json::from_str(r#"{"key":"W-2","summary":"test"}"#).unwrap();
        assert!(start_manual(&conn, &issue, pkg(), None, Some("desk")).is_err());
        assert_eq!(placed(&conn), 1);
    }

    #[tokio::test]
    async fn disabled_packages_leave_existing_runs_untouched() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = tempfile::tempdir().unwrap();
        let conn = db::open(&tmp.path().join("state.db")).unwrap();
        let issue = serde_json::from_str(r#"{"key":"PKG-1","summary":"test"}"#).unwrap();
        enqueue(&conn, &issue, "test").unwrap();
        let info = crate::vcs::PrInfo { id: 7, title: "test".into(), ..Default::default() };
        let review = crate::review::enqueue_review(&conn, "repo", &info, "test").unwrap();
        let app = App {
            profile: profile::load(&root, "account-manager").unwrap(),
            tracker: crate::tracker::Tracker::Local { dir: tmp.path().into() },
            creds: vec![], agents: Default::default(), model_override: None,
            conn: std::sync::Mutex::new(conn), running: Default::default(),
            sem: tokio::sync::Semaphore::new(1), active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(), root,
        };
        for key in ["PKG-1", review.as_str()] {
            let before = serde_json::to_value(app.load(key).unwrap().2).unwrap();
            app.step(key).await.unwrap();
            assert_eq!(serde_json::to_value(app.load(key).unwrap().2).unwrap(), before);
            assert_eq!(app.load(key).unwrap().0, IssueState::Detected);
        }
    }

    #[tokio::test]
    async fn closed_prs_finish_resumed_reviews_without_jobs_or_posts() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = tempfile::tempdir().unwrap();
        let conn = db::open(&tmp.path().join("state.db")).unwrap();
        let app = App {
            profile: profile::load(&root, "e2e").unwrap(),
            tracker: Tracker::Local { dir: tmp.path().into() },
            creds: vec![], agents: Default::default(), model_override: None,
            conn: Mutex::new(conn), running: Default::default(),
            sem: tokio::sync::Semaphore::new(1), active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(),
            root: tmp.path().into(),
        };
        let dir = tmp.path().join("data/local/prs/calc");
        std::fs::create_dir_all(&dir).unwrap();
        let mut id = 0;
        for status in ["MERGED", "DECLINED", "SUPERSEDED"] {
            for state in [IssueState::ReviewContext, IssueState::ReviewLoop,
                IssueState::WaitingQuota, IssueState::MyReview, IssueState::ReviewWatch] {
                id += 1;
                let info = crate::vcs::PrInfo { id, state: "OPEN".into(), ..Default::default() };
                let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
                let (_, _, mut ctx) = app.load(&key).unwrap();
                ctx.inbox = Some(app.inbox_add(&key, "pr_review", "draft", json!({})).unwrap());
                ctx.next_check = db::now() + PR_CHECK_SECS;
                app.save_ctx(&key, &ctx).unwrap();
                app.db(|c| {
                    c.execute("UPDATE issues SET state=?2 WHERE key=?1", params![key, state_str(state)])?;
                    if matches!(state, IssueState::MyReview | IssueState::ReviewWatch) {
                        c.execute("INSERT OR REPLACE INTO inbox (id, team_id, kind, state, answer_json, created_at)
                            VALUES ('submitted', ?1, 'review', 'answered', ?2, 0)",
                            params![key, json!({"verdict":"approve"}).to_string()])?;
                    }
                    Ok(())
                }).unwrap();
                std::fs::write(dir.join(format!("{id}.json")), json!({
                    "pr": {"id":id,"url":"local://calc/pr/7"}, "state":status,
                }).to_string()).unwrap();
                app.step(&key).await.unwrap();
                let (next, _, ctx) = app.load(&key).unwrap();
                assert_eq!(next, IssueState::Done, "{status}: {state:?}");
                assert!(ctx.inbox.is_none());
                app.db(|c| {
                    assert_eq!(c.query_row("SELECT COUNT(*) FROM inbox WHERE state='open'", [], |r| r.get::<_, u32>(0))?, 0);
                    assert_eq!(c.query_row("SELECT COUNT(*) FROM events WHERE kind IN ('job_started', 'review_posted')", [], |r| r.get::<_, u32>(0))?, 0);
                    Ok(())
                }).unwrap();
            }
        }
        let info = crate::vcs::PrInfo { id: 99, state: "OPEN".into(), ..Default::default() };
        let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
        app.db(|c| { c.execute("UPDATE issues SET state='MY_REVIEW' WHERE key=?1", [&key])?; Ok(()) }).unwrap();
        let path = dir.join("99.json");
        std::fs::write(&path, json!({"pr":{"id":99,"url":"local://calc/pr/99"},"state":"OPEN"}).to_string()).unwrap();
        app.step(&key).await.unwrap();
        assert_eq!(app.load(&key).unwrap().0, IssueState::MyReview);
        std::fs::remove_file(path).unwrap();
        app.step(&key).await.unwrap();
        assert_eq!(app.load(&key).unwrap().0, IssueState::Escalated);
    }

    #[tokio::test]
    async fn stop_cancels_a_step_waiting_for_a_job_slot() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = tempfile::tempdir().unwrap();
        let conn = db::open(&tmp.path().join("state.db")).unwrap();
        let issue = serde_json::from_str(r#"{"key":"STOP-1","summary":"test"}"#).unwrap();
        enqueue(&conn, &issue, "test").unwrap();
        conn.execute("UPDATE issues SET state='TRIAGE'", []).unwrap();
        let app = App {
            profile: profile::load(&root, "default").unwrap(),
            agents: crate::config::load_agents(&root).unwrap(),
            tracker: Tracker::Local { dir: tmp.path().into() },
            creds: vec![], model_override: None, conn: Mutex::new(conn),
            running: Default::default(), sem: tokio::sync::Semaphore::new(0),
            active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(), root,
        };
        let stop = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            app.db(|c| {
                db::event(c, Some("STOP-1"), Some("job-1"), "job_started", &json!({"role":"refiner"}))?;
                c.execute("INSERT INTO inbox (id, team_id, state, created_at) VALUES ('question', 'STOP-1', 'open', 0)", [])?;
                db::request_stop(c, "STOP-1")
            }).unwrap();
        };
        let run = async { app.step_cancellable("STOP-1").await.unwrap(); };
        tokio::time::timeout(std::time::Duration::from_secs(2), async { tokio::join!(run, stop); }).await.unwrap();
        let (state, _, ctx) = app.load("STOP-1").unwrap();
        assert_eq!(state, IssueState::Done);
        assert_eq!(ctx.note.as_deref(), Some("Stopped by user"));
        app.db(|c| {
            assert_eq!(c.query_row("SELECT COUNT(*) FROM events WHERE kind='job_finished'", [], |r| r.get::<_, u32>(0))?, 1);
            assert_eq!(c.query_row("SELECT state FROM inbox WHERE id='question'", [], |r| r.get::<_, String>(0))?, "closed");
            assert_eq!(c.query_row("SELECT COUNT(*) FROM stop_requests", [], |r| r.get::<_, u32>(0))?, 0);
            // A deliberate restart works after stopping.
            enqueue(c, &issue, "manual")
        }).unwrap();
        assert_eq!(app.load("STOP-1").unwrap().0, IssueState::Detected);
    }

    #[test]
    fn cancelled_jobs_release_their_credential_slot() {
        let running = Mutex::new(HashMap::from([("credential".to_string(), 1)]));
        let reservation = RunningCredential { running: &running, id: "credential".into() };
        drop(reservation);
        assert_eq!(running.lock().unwrap()["credential"], 0);
    }

    #[test]
    fn review_to_feedback() {
        let r = json!({"verdict": "request_changes", "summary": " Use one guard ",
            "comments": [{"file": "src/calc.js", "line": 12, "text": "duplicate check"}, {"file": "tests/a.js", "text": "x"}]});
        assert_eq!(review_feedback(&r),
            "Requester's code review — changes requested: Use one guard\n- src/calc.js:12: duplicate check\n- tests/a.js:?: x");
    }
}
