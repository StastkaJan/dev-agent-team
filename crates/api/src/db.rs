//! The app's reads and writes on the orchestrator's state.db (WAL makes that safe on one machine).

use crate::{now, Host};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use dat_core::model::{IssueState, Suspension};
use serde_json::Value;

#[derive(Serialize, Clone)]
pub struct InboxItem {
    pub id: String,
    pub issue: String,
    pub kind: String,
    pub title: String,
    pub body: Value,
    pub created_at: i64,
}

#[derive(Serialize)]
pub struct Issue {
    pub key: String,
    pub state: String,
    pub repo: Option<String>,
    pub updated_at: i64,
    pub summary: Option<String>,
    pub cost_usd: f64,
    pub tokens: i64,
    /// `issue` (my ticket) or `review` (someone else's PR, §3.5).
    pub kind: String,
    pub package: String,
    /// The worker the run is on; `None`: this machine.
    pub machine: Option<String>,
    /// Why it waits or stopped (`ctx.note`), for the Runs list.
    pub note: Option<String>,
    pub package_version: Option<i64>,
    /// Why a suspended run waits and where it resumes (ADR 0004); derived for older rows.
    pub suspension: Option<Suspension>,
    /// The run's route (ADR 0022); `None`: its package's path (the app shows which).
    pub route: Option<String>,
}

#[derive(Serialize)]
pub struct Cred {
    pub id: String,
    pub state: String,
    pub five_hour: Option<f64>,
    pub seven_day: Option<f64>,
    pub five_hour_reset: Option<i64>,
    pub seven_day_reset: Option<i64>,
    pub observed_at: Option<i64>,
    pub until: Option<i64>,
}

#[derive(Serialize, Debug)]
pub struct Event {
    pub ts: i64,
    pub kind: String,
    pub job_id: Option<String>,
    pub data: Value,
}

#[derive(Serialize, Debug)]
pub struct IssueDetail {
    pub key: String,
    pub state: String,
    pub prev_state: Option<String>,
    /// Why the run is suspended and where it resumes (ADR 0004); derived for older rows.
    pub suspension: Option<Suspension>,
    pub created_at: i64,
    pub updated_at: i64,
    pub ctx: Value,
    pub events: Vec<Event>,
    pub cost_usd: f64,
    pub tokens: Value,
    /// Per model: {model: {input, output, cache_read, cache_write, cost_usd, jobs}}.
    pub models: Value,
    /// Estimated [5 h, weekly] quota percentage points (dat_core::quota).
    pub quota: [f64; 2],
    /// The worker the run is on: its own, else the one its op (running or stopped) names;
    /// none for this laptop.
    pub worker: Option<String>,
    /// The run's worker's last connection: `{"via": "direct"|"relay", "at": <unix s>}`.
    pub worker_link: Option<Value>,
    /// The worker whose pending cancel of this run's stopped op hasn't been delivered yet.
    pub cancel_pending: Option<String>,
    /// Why that cancel is still pending when the worker refused it (its pending file's text,
    /// at most `WHY_CHARS` characters); none while it just waits for the worker to answer.
    pub cancel_pending_why: Option<String>,
}

const WHY_CHARS: usize = 500;

/// A pending cancel's diagnostic: the file's text, trimmed and bounded; none when empty.
/// The run's suspension from its stored state, `prev_state` and ctx (`Suspension::of`); `None`
/// for a working run or a state this build doesn't know.
fn suspension(state: &str, prev: Option<&str>, ctx: &Value) -> Option<Suspension> {
    let parse = |s: &str| serde_json::from_value::<IssueState>(Value::from(s)).ok();
    Suspension::of(parse(state)?, prev.and_then(parse), ctx)
}

fn pending_why(file: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let mut bytes = vec![];
    std::fs::File::open(file).ok()?.take(8 << 10).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut why: String = text.chars().take(WHY_CHARS).collect();
    if text.chars().nth(WHY_CHARS).is_some() {
        why.push('…');
    }
    Some(why)
}

#[derive(Serialize)]
pub struct Finding {
    pub id: String,
    pub issue: String,
    pub repo: Option<String>,
    pub role: Option<String>,
    pub status: Option<String>,
    pub severity: Option<String>,
    pub finding: Value,
}

#[derive(Serialize)]
pub struct ModelUsage {
    pub model: String,
    pub jobs: i64,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: f64,
}

#[derive(Serialize)]
pub struct ActionUsage {
    pub run: Option<String>,
    pub summary: Option<String>,
    pub role: Option<String>,
    pub jobs: i64,
    pub tokens: i64,
    pub cost_usd: f64,
    pub last: i64,
}

#[derive(Serialize)]
pub struct UsagePoint {
    /// Bucket start, unix seconds (aligned to local time via `offset`).
    pub t: i64,
    pub model: String,
    pub tokens: i64,
    pub cost_usd: f64,
}

#[derive(Serialize)]
pub struct QuotaSample {
    pub ts: i64,
    pub credential: String,
    pub five_hour: Option<f64>,
    pub seven_day: Option<f64>,
    pub five_hour_reset: Option<i64>,
    pub seven_day_reset: Option<i64>,
}

pub fn open_inbox(c: &Connection) -> rusqlite::Result<Vec<InboxItem>> {
    let mut s = c.prepare(
        "SELECT id, team_id, kind, title, body_json, created_at FROM inbox WHERE state = 'open' ORDER BY created_at",
    )?;
    let rows = s.query_map([], |r| {
        Ok(InboxItem {
            id: r.get(0)?,
            issue: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            kind: r.get(2)?,
            title: r.get(3)?,
            body: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
            created_at: r.get(5)?,
        })
    })?;
    rows.collect()
}

fn issue_models(c: &Connection, key: &str) -> rusqlite::Result<Value> {
    let mut s = c.prepare(
        "SELECT m.key, COUNT(*), SUM(json_extract(m.value, '$.input')), SUM(json_extract(m.value, '$.output')),
                SUM(json_extract(m.value, '$.cache_read')), SUM(json_extract(m.value, '$.cache_write')),
                SUM(json_extract(m.value, '$.cost_usd'))
         FROM events e, json_each(e.json, '$.models') m
         WHERE e.team_id = ?1 AND e.kind = 'job_finished' AND json_type(e.json, '$.models') = 'object' GROUP BY m.key ORDER BY 7 DESC",
    )?;
    let rows = s.query_map([key], |r| {
        Ok((r.get::<_, String>(0)?, serde_json::json!({"jobs": r.get::<_, i64>(1)?, "input": r.get::<_, i64>(2)?,
            "output": r.get::<_, i64>(3)?, "cache_read": r.get::<_, i64>(4)?, "cache_write": r.get::<_, i64>(5)?,
            "cost_usd": r.get::<_, f64>(6)?})))
    })?;
    Ok(Value::Object(rows.collect::<rusqlite::Result<_>>()?))
}

impl Host {
    pub fn inbox(&self) -> Result<Vec<InboxItem>, String> {
        open_inbox(&self.open()?).map_err(|e| e.to_string())
    }

    /// Same effect as `dat answer`: the orchestrator picks it up on its next tick.
    pub fn answer(&self, id: String, text: String) -> Result<(), String> {
        let c = self.open()?;
        let n = c
            .execute(
                "UPDATE inbox SET state='answered', answered_at=?2, answer_json=?3 WHERE id=?1 AND state='open'",
                params![id, now(), text.trim()],
            )
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(format!("{id} is no longer open"));
        }
        c.execute(
            "INSERT INTO events (ts, kind, json) VALUES (?1, 'inbox_answered', ?2)",
            params![now(), serde_json::json!({"id": id, "via": "app"}).to_string()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn issues(&self) -> Result<Vec<Issue>, String> {
        let c = self.open()?;
        let mut s = c
            .prepare(
                "SELECT i.key, i.state, i.repo, i.updated_at, COALESCE(json_extract(i.ctx, '$.issue.summary'), json_extract(i.ctx, '$.review.info.title')),
                        COALESCE(SUM(json_extract(e.json, '$.cost_usd')), 0),
                        COALESCE(SUM(COALESCE(json_extract(e.json, '$.tokens.input'), 0)
                                   + COALESCE(json_extract(e.json, '$.tokens.output'), 0)
                                   + COALESCE(json_extract(e.json, '$.tokens.cache_read'), 0)
                                   + COALESCE(json_extract(e.json, '$.tokens.cache_write'), 0)), 0),
                        CASE WHEN json_type(i.ctx, '$.review') = 'object' THEN 'review' ELSE 'issue' END,
                        COALESCE(json_extract(i.ctx, '$.package.id'), 'team'),
                        json_extract(i.ctx, '$.worker'), json_extract(i.ctx, '$.note'), json_extract(i.ctx, '$.package.version'),
                        json_extract(i.ctx, '$.route'),
                        i.prev_state, json_object('suspension', json_extract(i.ctx, '$.suspension'), 'note', json_extract(i.ctx, '$.note'),
                            'inbox', json_extract(i.ctx, '$.inbox'), 'host_wait', json_extract(i.ctx, '$.host_wait'),
                            'review', CASE WHEN json_type(i.ctx, '$.review') = 'object' THEN json('{}') END)
                 FROM issues i LEFT JOIN events e ON e.team_id = i.key AND e.kind = 'job_finished'
                 GROUP BY i.key ORDER BY i.updated_at DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = s
            .query_map([], |r| {
                Ok(Issue {
                    key: r.get(0)?,
                    state: r.get(1)?,
                    repo: r.get(2)?,
                    updated_at: r.get(3)?,
                    summary: r.get(4)?,
                    cost_usd: r.get(5)?,
                    tokens: r.get(6)?,
                    kind: r.get(7)?,
                    package: r.get(8)?,
                    machine: r.get(9)?,
                    note: r.get(10)?,
                    package_version: r.get(11)?,
                    route: r.get(12)?,
                    suspension: suspension(&r.get::<_, String>(1)?, r.get::<_, Option<String>>(13)?.as_deref(),
                        &serde_json::from_str(&r.get::<_, String>(14)?).unwrap_or(Value::Null)),
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    }

    pub fn creds(&self) -> Result<Vec<Cred>, String> {
        let c = self.open()?;
        let mut s = c
            .prepare(
                "SELECT id, state, five_hour, seven_day, five_hour_reset, seven_day_reset, observed_at, exhausted_until
                 FROM credentials ORDER BY id",
            )
            .map_err(|e| e.to_string())?;
        let rows = s
            .query_map([], |r| {
                Ok(Cred {
                    id: r.get(0)?,
                    state: r.get(1)?,
                    five_hour: r.get(2)?,
                    seven_day: r.get(3)?,
                    five_hour_reset: r.get(4)?,
                    seven_day_reset: r.get(5)?,
                    observed_at: r.get(6)?,
                    until: r.get(7)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    }

    pub fn issue_detail(&self, key: String) -> Result<IssueDetail, String> {
        let c = self.open()?;
        let (state, prev_state, created_at, updated_at, ctx): (String, Option<String>, i64, i64, String) = c
            .query_row(
                "SELECT state, prev_state, created_at, updated_at, ctx FROM issues WHERE key = ?1",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(|e| format!("{key}: {e}"))?;
        let mut s = c
            .prepare("SELECT ts, kind, job_id, json FROM events WHERE team_id = ?1 ORDER BY seq DESC LIMIT 500")
            .map_err(|e| e.to_string())?;
        let quota = dat_core::quota::load(&c).map_err(|e| e.to_string())?;
        let mut events: Vec<Event> = s
            .query_map([&key], |r| {
                Ok(Event {
                    ts: r.get(0)?,
                    kind: r.get(1)?,
                    job_id: r.get(2)?,
                    data: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(Value::Null),
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<rusqlite::Result<_>>()
            .map_err(|e| e.to_string())?;
        // estimated 5 h / weekly quota per job (dat_core::quota), and the issue's total
        let mut quota_total = [0.0; 2];
        for e in events.iter_mut().filter(|e| e.kind == "job_finished") {
            if let Some(q) = e.job_id.as_ref().and_then(|j| quota.get(j)) {
                e.data["quota"] = serde_json::json!(q);
            }
        }
        let ids: Vec<String> = c
            .prepare("SELECT job_id FROM events WHERE team_id = ?1 AND kind = 'job_finished' AND job_id IS NOT NULL")
            .and_then(|mut s| s.query_map([&key], |r| r.get(0))?.collect())
            .map_err(|e| e.to_string())?;
        for q in ids.iter().filter_map(|j| quota.get(j)) {
            quota_total[0] += q[0];
            quota_total[1] += q[1];
        }
        let (cost_usd, input, output, cache_read, cache_write): (f64, i64, i64, i64, i64) = c
            .query_row(
                "SELECT COALESCE(SUM(json_extract(json, '$.cost_usd')), 0),
                        COALESCE(SUM(json_extract(json, '$.tokens.input')), 0),
                        COALESCE(SUM(json_extract(json, '$.tokens.output')), 0),
                        COALESCE(SUM(json_extract(json, '$.tokens.cache_read')), 0),
                        COALESCE(SUM(json_extract(json, '$.tokens.cache_write')), 0)
                 FROM events WHERE team_id = ?1 AND kind = 'job_finished'",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(|e| e.to_string())?;
        let tokens = serde_json::json!({"input": input, "output": output, "cache_read": cache_read,
            "cache_write": cache_write, "total": input + output + cache_read + cache_write});
        let models = issue_models(&c, &key).map_err(|e| e.to_string())?;
        let ctx: Value = serde_json::from_str(&ctx).unwrap_or(Value::Null);
        let workers = self.root.join("data/workers");
        let worker = ctx["worker"].as_str().or_else(|| ctx["remote_op"]["worker"].as_str()).or_else(|| ctx["stopped_op"]["worker"].as_str()).filter(|w| crate::cli::worker_name(w).is_ok())
            .map(String::from);
        let worker_link = worker.as_deref().and_then(|w| serde_json::from_slice::<Value>(&std::fs::read(workers.join(w).join("link.json")).ok()?).ok());
        let pending = ctx["stopped_op"]["worker"].as_str().zip(ctx["stopped_op"]["op"].as_str())
            .filter(|(w, op)| crate::cli::worker_name(w).is_ok() && crate::cli::worker_name(op).is_ok())
            .map(|(w, op)| (w, workers.join(w).join("pending-cancels").join(op)))
            .filter(|(_, file)| file.exists());
        let cancel_pending_why = pending.as_ref().and_then(|(_, file)| pending_why(file));
        let cancel_pending = pending.map(|(w, _)| w.to_string());
        Ok(IssueDetail {
            suspension: suspension(&state, prev_state.as_deref(), &ctx),
            key,
            state,
            prev_state,
            created_at,
            updated_at,
            ctx,
            events,
            cost_usd,
            tokens,
            models,
            quota: quota_total,
            worker,
            worker_link,
            cancel_pending,
            cancel_pending_why,
        })
    }

    /// Picked up by `dat serve` before the issue's next step (§ in-app review).
    /// `head`: the PR head the app showed. A PR review needs it: a PR that moved since refuses
    /// the post instead of misplacing it. Issue-track reviews have no head.
    /// `previous_actions`: the member's `{id, action: leave | reply | resolve, text?}` per earlier
    /// comment still open (ADR 0031).
    pub fn submit_review(&self, key: String, verdict: String, summary: String, comments: Value, head: Option<String>,
        previous_actions: Option<Value>, opened: Option<Value>) -> Result<(), String> {
        if !["approve", "request_changes", "comment", "skip"].contains(&verdict.as_str()) {
            return Err(format!("unknown verdict {verdict}"));
        }
        let c = self.open()?;
        if verdict == "approve" {
            // ADR 0018: approving the branch before the PR needs every must-read hunk opened.
            let row: Option<(String, String)> = c.query_row("SELECT state, ctx FROM issues WHERE key=?1", [&key], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional().map_err(|e| e.to_string())?;
            if let Some((_, ctx)) = row.filter(|(s, _)| s == "LOCAL_REVIEW") {
                let ctx: Value = serde_json::from_str(&ctx).unwrap_or_default();
                let seen: Vec<&str> = opened.as_ref().and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                let missing: Vec<&str> = ctx["tiers"].as_array().into_iter().flatten()
                    .filter(|h| h["tier"] == "must-read").filter_map(|h| h["id"].as_str()).filter(|id| !seen.contains(id)).collect();
                if !missing.is_empty() {
                    return Err(format!("open every must-read hunk before approving; not opened: {}", missing.join(", ")));
                }
            }
        }
        if head.is_none() {
            // An older app sends none, and the stored head may be a pass it never showed.
            let pr_review: bool = c
                .query_row("SELECT COALESCE(json_type(ctx, '$.review') = 'object', 0) FROM issues WHERE key=?1", [&key], |r| r.get(0))
                .optional()
                .map_err(|e| e.to_string())?
                .unwrap_or(false);
            if pr_review {
                return Err("this app version doesn't say which PR head the review was made on, so it can't be \
                    posted safely: reload the review (update the app if this persists) and submit again"
                    .into());
            }
        }
        let mut answer = serde_json::json!({"verdict": verdict, "summary": summary, "head": head, "comments": comments});
        if let Some(a) = previous_actions.filter(|a| a.as_array().is_some_and(|a| !a.is_empty())) {
            answer["previous_actions"] = a;
        }
        if let Some(o) = opened.filter(|o| o.as_array().is_some_and(|o| !o.is_empty())) {
            answer["opened"] = o;
        }
        let now = now();
        // Ids are per second: a second review within it gets a suffix.
        dat_core::schema::insert_inbox_id(&format!("{key}-review-{now}"), |id| c.execute(
            "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at, answered_at, answer_json)
             VALUES (?1, ?2, 'review', ?3, '{}', 'answered', ?4, ?4, ?5)",
            params![id, key, format!("{key}: your review"), now, answer.to_string()],
        ))
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no free inbox id for {key}'s review"))?;
        Ok(())
    }

    /// Review findings; one issue's, or all of them (deferred nits per repo).
    pub fn findings(&self, key: Option<String>) -> Result<Vec<Finding>, String> {
        let c = self.open()?;
        let mut s = c
            .prepare(
                "SELECT id, team_id, repo, source_role, status, verdict_severity, json FROM findings
                 WHERE ?1 IS NULL OR team_id = ?1 ORDER BY repo, team_id, id",
            )
            .map_err(|e| e.to_string())?;
        let rows = s
            .query_map([&key], |r| {
                Ok(Finding {
                    id: r.get(0)?,
                    issue: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    repo: r.get(2)?,
                    role: r.get(3)?,
                    status: r.get(4)?,
                    severity: r.get(5)?,
                    finding: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    }

    /// Tokens and cost per model since `since` (unix seconds), from finished jobs.
    pub fn usage(&self, since: i64) -> Result<Vec<ModelUsage>, String> {
        let c = self.open()?;
        let mut s = c
            .prepare(
                "SELECT m.key, COUNT(*),
                        SUM(json_extract(m.value, '$.input')), SUM(json_extract(m.value, '$.output')),
                        SUM(json_extract(m.value, '$.cache_read')), SUM(json_extract(m.value, '$.cache_write')),
                        SUM(json_extract(m.value, '$.cost_usd'))
                 FROM events e, json_each(e.json, '$.models') m
                 WHERE e.kind = 'job_finished' AND e.ts >= ?1 AND json_type(e.json, '$.models') = 'object'
                 GROUP BY m.key ORDER BY 7 DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = s
            .query_map([since], |r| {
                Ok(ModelUsage {
                    model: r.get(0)?,
                    jobs: r.get(1)?,
                    input: r.get(2)?,
                    output: r.get(3)?,
                    cache_read: r.get(4)?,
                    cache_write: r.get(5)?,
                    cost_usd: r.get(6)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    }

    /// Tokens and cost per run and agent role since `since`: what the spend was for.
    pub fn usage_actions(&self, since: i64) -> Result<Vec<ActionUsage>, String> {
        let c = self.open()?;
        let mut s = c
            .prepare(
                "SELECT e.team_id, COALESCE(json_extract(i.ctx, '$.issue.summary'), json_extract(i.ctx, '$.review.info.title')),
                        json_extract(e.json, '$.role'), COUNT(*),
                        COALESCE(SUM(COALESCE(json_extract(e.json, '$.tokens.input'), 0) + COALESCE(json_extract(e.json, '$.tokens.output'), 0)
                          + COALESCE(json_extract(e.json, '$.tokens.cache_read'), 0) + COALESCE(json_extract(e.json, '$.tokens.cache_write'), 0)), 0),
                        COALESCE(SUM(json_extract(e.json, '$.cost_usd')), 0), MAX(e.ts)
                 FROM events e LEFT JOIN issues i ON i.key = e.team_id
                 WHERE e.kind = 'job_finished' AND e.ts >= ?1
                 GROUP BY e.team_id, json_extract(e.json, '$.role') ORDER BY 6 DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = s
            .query_map([since], |r| {
                Ok(ActionUsage {
                    run: r.get(0)?,
                    summary: r.get(1)?,
                    role: r.get(2)?,
                    jobs: r.get(3)?,
                    tokens: r.get(4)?,
                    cost_usd: r.get(5)?,
                    last: r.get(6)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    }

    /// Per-model tokens and cost in `bucket`-second buckets since `since`.
    /// `offset` = local UTC offset in seconds, so day buckets start at local midnight.
    pub fn usage_series(&self, since: i64, bucket: i64, offset: i64) -> Result<Vec<UsagePoint>, String> {
        let bucket = bucket.max(60);
        let c = self.open()?;
        let mut s = c
            .prepare(
                "SELECT ((e.ts + ?3) / ?2) * ?2 - ?3 AS t, m.key,
                        SUM(COALESCE(json_extract(m.value, '$.input'), 0) + COALESCE(json_extract(m.value, '$.output'), 0)
                          + COALESCE(json_extract(m.value, '$.cache_read'), 0) + COALESCE(json_extract(m.value, '$.cache_write'), 0)),
                        SUM(json_extract(m.value, '$.cost_usd'))
                 FROM events e, json_each(e.json, '$.models') m
                 WHERE e.kind = 'job_finished' AND e.ts >= ?1 AND json_type(e.json, '$.models') = 'object'
                 GROUP BY t, m.key ORDER BY t",
            )
            .map_err(|e| e.to_string())?;
        let rows = s
            .query_map(rusqlite::params![since, bucket, offset], |r| {
                Ok(UsagePoint { t: r.get(0)?, model: r.get(1)?, tokens: r.get(2)?, cost_usd: r.get(3)? })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    }

    /// Subscription quota readings (5 h / weekly utilization) since `since`, plus the
    /// last reading before it so lines start at the left edge.
    pub fn quota_series(&self, since: i64) -> Result<Vec<QuotaSample>, String> {
        let c = self.open()?;
        let mut s = c
            .prepare(
                "SELECT ts, credential_id, five_hour, seven_day, five_hour_reset, seven_day_reset FROM quota_samples q
                 WHERE ts >= ?1 OR ts = (SELECT MAX(ts) FROM quota_samples p WHERE p.credential_id = q.credential_id AND ts < ?1)
                 ORDER BY ts",
            )
            .map_err(|e| e.to_string())?;
        let rows = s
            .query_map([since], |r| {
                Ok(QuotaSample {
                    ts: r.get(0)?,
                    credential: r.get(1)?,
                    five_hour: r.get(2)?,
                    seven_day: r.get(3)?,
                    five_hour_reset: r.get(4)?,
                    seven_day_reset: r.get(5)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::TestHost;
    use serde_json::json;

    #[test]
    fn answering_closes_the_item_once() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at)
                 VALUES ('q1', 'T-1', 'needs_info', 'T-1: questions', '{"q":1}', 'open', 5)"#);
        let items = t.host.inbox().unwrap();
        assert_eq!((items.len(), items[0].issue.as_str(), items[0].body["q"].as_i64()), (1, "T-1", Some(1)));
        t.host.answer("q1".into(), "  yes \n".into()).unwrap();
        assert!(t.host.inbox().unwrap().is_empty());
        assert_eq!(t.host.answer("q1".into(), "again".into()).unwrap_err(), "q1 is no longer open");
        let c = t.host.open().unwrap();
        let a: String = c.query_row("SELECT answer_json FROM inbox WHERE id = 'q1'", [], |r| r.get(0)).unwrap();
        let via: String = c.query_row("SELECT json_extract(json, '$.via') FROM events WHERE kind = 'inbox_answered'", [], |r| r.get(0)).unwrap();
        assert_eq!((a.as_str(), via.as_str()), ("yes", "app"));
    }

    #[test]
    fn issues_sum_their_finished_jobs() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO issues (key, repo, state, created_at, updated_at, ctx) VALUES
                   ('T-1', 'app', 'CHUNKS', 1, 2, '{"issue":{"summary":"Fix it"}}'),
                   ('R-1', 'app', 'REVIEWING', 1, 3, '{"review":{"info":{"title":"PR 7"}}}');
                 INSERT INTO events (ts, team_id, job_id, kind, json) VALUES
                   (2, 'T-1', 'j1', 'job_finished', '{"cost_usd":0.5,"tokens":{"input":10,"output":5}}'),
                   (2, 'T-1', 'j2', 'job_finished', '{"cost_usd":0.25,"tokens":{"cache_read":1}}');"#);
        let i = t.host.issues().unwrap();
        assert_eq!((i[0].key.as_str(), i[0].kind.as_str(), i[0].summary.as_deref()), ("R-1", "review", Some("PR 7")));
        assert_eq!((i[1].summary.as_deref(), i[1].cost_usd, i[1].tokens, i[1].package.as_str()), (Some("Fix it"), 0.75, 16, "team"));
        let d = t.host.issue_detail("T-1".into()).unwrap();
        assert_eq!((d.cost_usd, d.tokens["total"].as_i64(), d.events.len()), (0.75, Some(16), 2));
        assert!(t.host.issue_detail("NOPE".into()).unwrap_err().starts_with("NOPE: "));
    }

    /// ADR 0004: the Runs list and the run detail show why a run is suspended, for a stored
    /// record and for a row written before it (from prev_state, note and host_wait).
    #[test]
    fn suspended_runs_say_why_and_where_they_resume() {
        use dat_core::model::{IssueState, SuspensionKind};
        let t = TestHost::new();
        t.sql(r#"INSERT INTO issues (key, state, prev_state, created_at, updated_at, ctx) VALUES
                   ('Q-1', 'WAITING_QUOTA', 'CHUNKS', 1, 4, '{"note":"waiting for quota"}'),
                   ('H-1', 'WAITING_HOST', 'PLANNING', 1, 3, '{"suspension":{"kind":"host","reason":"draining","resume":"PLANNING","since":2}}'),
                   ('E-1', 'ESCALATED', NULL, 1, 2, '{"note":"tests red","inbox":"c1","review":{"info":{"title":"PR"}}}'),
                   ('W-1', 'CHUNKS', 'PLANNING', 1, 1, '{}');"#);
        let i = t.host.issues().unwrap();
        let s: Vec<_> = i.iter().map(|i| i.suspension.as_ref().map(|s| (s.kind, s.reason.as_str(), s.resume))).collect();
        assert_eq!(s, [Some((SuspensionKind::Quota, "waiting for quota", IssueState::Chunks)),
            Some((SuspensionKind::Host, "draining", IssueState::Planning)),
            Some((SuspensionKind::Escalation, "tests red", IssueState::ReviewContext)), None]);
        let d = t.host.issue_detail("E-1".into()).unwrap();
        assert_eq!(d.suspension.and_then(|s| s.card).as_deref(), Some("c1"));
    }

    #[test]
    fn the_run_detail_knows_its_workers_path_and_a_pending_cancel() {
        let t = crate::testing::TestHost::new();
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('W-1', 'DONE', 1, 1, '{"worker":"desk","stopped_op":{"op":"op-1","worker":"desk"}}')"#);
        let dir = t.dir.path().join("data/workers/desk");
        std::fs::create_dir_all(dir.join("pending-cancels")).unwrap();
        std::fs::write(dir.join("link.json"), r#"{"via":"relay","at":5}"#).unwrap();
        std::fs::write(dir.join("pending-cancels/op-1"), "").unwrap();
        let d = t.host.issue_detail("W-1".into()).unwrap();
        assert_eq!(d.worker_link, Some(serde_json::json!({"via": "relay", "at": 5})));
        assert_eq!(d.cancel_pending.as_deref(), Some("desk"));
        assert_eq!(d.cancel_pending_why, None, "an empty marker: it goes out when desk answers");
        // A refused cancel (R1c G1): the file says why, and what the worker's owner can do.
        let why = "desk refused: forbidden: op-1 belongs to another controller; the cancel of op-1 stays pending \
            (sent again on each connect): the op runs on there until it ends, or until the worker's owner removes the controller \
            it belongs to (`dat worker controllers rm`)";
        std::fs::write(dir.join("pending-cancels/op-1"), format!("{why}\n")).unwrap();
        let d = t.host.issue_detail("W-1".into()).unwrap();
        assert_eq!((d.cancel_pending.as_deref(), d.cancel_pending_why.as_deref()), (Some("desk"), Some(why)));
        // Bounded, on a character boundary.
        std::fs::write(dir.join("pending-cancels/op-1"), "é".repeat(600)).unwrap();
        let long = t.host.issue_detail("W-1".into()).unwrap().cancel_pending_why.unwrap();
        assert!(long.ends_with('…') && long.chars().count() == 501, "{}", long.chars().count());
        std::fs::remove_file(dir.join("pending-cancels/op-1")).unwrap();
        assert_eq!(t.host.issue_detail("W-1".into()).unwrap().cancel_pending, None, "delivered");
        assert_eq!(t.host.issue_detail("W-1".into()).unwrap().worker.as_deref(), Some("desk"));
        // A run stopped before placement: only its op names the worker, and its machine is that one.
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('W-2', 'DONE', 1, 1, '{"stopped_op":{"op":"op-2","worker":"desk"}}'),
                   ('L-1', 'DONE', 1, 1, '{}')"#);
        let d = t.host.issue_detail("W-2".into()).unwrap();
        assert_eq!((d.worker.as_deref(), d.worker_link.is_some()), (Some("desk"), true));
        assert_eq!(t.host.issue_detail("L-1".into()).unwrap().worker, None, "this laptop");
    }

    /// ADR 0018: approving a branch in LOCAL_REVIEW needs every must-read hunk opened.
    #[test]
    fn a_local_approval_must_open_every_must_read_hunk() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('LR-1', 'LOCAL_REVIEW', 1, 1,
            '{"tiers":[{"id":"yarn.lock:1","tier":"must-read"},{"id":"src/a.ts:4","tier":"skim"}]}')"#);
        let err = t.host.submit_review("LR-1".into(), "approve".into(), "".into(), json!([]), None, None, None).unwrap_err();
        assert!(err.contains("not opened: yarn.lock:1"), "{err}");
        t.host.submit_review("LR-1".into(), "request_changes".into(), "no".into(), json!([]), None, None, None).unwrap();
        t.host.submit_review("LR-1".into(), "approve".into(), "".into(), json!([]), None, None, Some(json!(["yarn.lock:1"]))).unwrap();
        let answer: String = t.host.open().unwrap()
            .query_row("SELECT answer_json FROM inbox WHERE team_id='LR-1' ORDER BY rowid DESC LIMIT 1", [], |r| r.get(0)).unwrap();
        assert!(answer.contains("\"opened\":[\"yarn.lock:1\"]"), "{answer}");
    }

    #[test]
    fn a_review_needs_a_known_verdict() {
        let t = TestHost::new();
        assert_eq!(t.host.submit_review("T-1".into(), "lgtm".into(), "".into(), json!([]), None, None, None).unwrap_err(), "unknown verdict lgtm");
        t.host.submit_review("T-1".into(), "approve".into(), "ok".into(), json!([{"line": 3}]), None, None, None).unwrap();
        let (kind, state, answer): (String, String, String) = t.host.open().unwrap()
            .query_row("SELECT kind, state, answer_json FROM inbox", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!((kind.as_str(), state.as_str()), ("review", "answered"));
        assert_eq!(answer, json!({"verdict": "approve", "summary": "ok", "head": null, "comments": [{"line": 3}]}));

        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('calc-pr7', 'MY_REVIEW', 1, 1, '{"review":{"head":"h1"}}')"#);
        // An old app sends no head: it may show an earlier pass than the stored one.
        let err = t.host.submit_review("calc-pr7".into(), "comment".into(), "".into(), json!([]), None, None, None).unwrap_err();
        assert!(err.contains("reload"), "{err}");
        let n: i64 = t.host.open().unwrap()
            .query_row("SELECT count(*) FROM inbox WHERE team_id='calc-pr7'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "nothing is stamped with a head the app never showed");
        // The issue track has no head to bind to.
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-2', 'LOCAL_REVIEW', 1, 1, '{"review":null}')"#);
        t.host.submit_review("T-2".into(), "approve".into(), "".into(), json!([]), None, None, None).unwrap();

        // The head the app showed wins over the one a newer pass saved since.
        t.host.submit_review("calc-pr7".into(), "approve".into(), "".into(), json!([]), Some("h0".into()),
            Some(json!([{"id": "p1", "action": "reply", "text": "still open"}])), None).unwrap();
        let answer: String = t.host.open().unwrap()
            .query_row("SELECT answer_json FROM inbox WHERE team_id='calc-pr7'", [], |r| r.get(0)).unwrap();
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["head"], "h0");
        assert_eq!(answer["previous_actions"], json!([{"id": "p1", "action": "reply", "text": "still open"}]));
    }

    #[test]
    fn two_reviews_within_one_second_both_land() {
        let t = TestHost::new();
        t.host.submit_review("T-1".into(), "comment".into(), "a".into(), json!([]), None, None, None).unwrap();
        t.host.submit_review("T-1".into(), "approve".into(), "b".into(), json!([]), None, None, None).unwrap();
        // And under an id of this second (or the next) already taken.
        let now = crate::now();
        t.sql(&format!("INSERT OR IGNORE INTO inbox (id, team_id, kind, state, created_at) VALUES ('T-1-review-{now}', 'T-1', 'review', 'closed', {now}),
                        ('T-1-review-{}', 'T-1', 'review', 'closed', {now})", now + 1));
        t.host.submit_review("T-1".into(), "skip".into(), "c".into(), json!([]), None, None, None).unwrap();
        let n: i64 = t.host.open().unwrap().query_row("SELECT COUNT(*) FROM inbox WHERE state='answered'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn usage_groups_by_model() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO events (ts, team_id, job_id, kind, json) VALUES
                   (100, 'T-1', 'j1', 'job_finished', '{"models":{"opus":{"input":1,"output":2,"cache_read":0,"cache_write":0,"cost_usd":0.5}}}'),
                   (50, 'T-1', 'j0', 'job_finished', '{"models":{"opus":{"input":9,"output":9,"cache_read":0,"cache_write":0,"cost_usd":9}}}');"#);
        let u = t.host.usage(60).unwrap();
        assert_eq!((u.len(), u[0].model.as_str(), u[0].jobs, u[0].cost_usd), (1, "opus", 1, 0.5));
        assert_eq!(t.host.usage_series(60, 3600, 0).unwrap()[0].tokens, 3);
        assert!(t.host.findings(None).unwrap().is_empty() && t.host.creds().unwrap().is_empty() && t.host.quota_series(0).unwrap().is_empty());
    }
}
