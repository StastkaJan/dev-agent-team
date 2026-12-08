use super::*;

pub fn state_str(s: IssueState) -> String {
    serde_json::to_value(s).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
}

/// A transaction holding the write lock from its start. Other connections (event sinks, the
/// API) write too: a deferred one that reads first fails with a stale snapshot instead of
/// waiting for them.
pub(crate) fn write_tx(c: &Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)
}

/// Writes a run's state, prev_state and ctx (in a `write_tx`). A transition is logged, and the cards it moved
/// past closed, once: a step saving a state that `finish_review` already wrote adds nothing.
pub(super) fn write_state(c: &rusqlite::Connection, key: &str, from: IssueState, to: IssueState, prev: Option<IssueState>, ctx: &Ctx,
               cleanup: Option<&db::Cleanup>) -> Result<()> {
    let stored: Option<String> = c.query_row("SELECT state FROM issues WHERE key=?1", [key], |r| r.get(0)).optional()?;
    // ADR 0004: the suspension follows the state written; a host wait ends with WAITING_HOST.
    let mut ctx = ctx.clone();
    ctx.suspension = workflow::settle(to, prev, ctx.track(), ctx.suspension.take(), ctx.note.as_deref(), ctx.inbox.as_deref(), db::now());
    if to != IssueState::WaitingHost { ctx.host_wait = None; }
    let ctx = &ctx;
    c.execute(
        "UPDATE issues SET state=?2, prev_state=?3, ctx=?4, repo=?5, updated_at=?6 WHERE key=?1",
        params![key, state_str(to), prev.map(state_str), serde_json::to_string(ctx)?, ctx.repo, db::now()],
    )?;
    if from != to && stored.as_deref() != Some(state_str(to).as_str()) {
        db::event(c, Some(key), None, "state", &json!({"from": from, "to": to, "note": ctx.note}))?;
        // P7: which MRs were merged and which closed unmerged (spec §8).
        if to == IssueState::Done && ctx.has_writable_peers() {
            let of = |f: fn(&RepoState) -> bool| ctx.repos().into_iter().filter(|(_, s)| f(s)).map(|(n, _)| n).collect::<Vec<_>>();
            db::event(c, Some(key), None, "done", &json!({"merged": of(|s| s.merged), "closed": of(|s| s.closed)}))?;
        }
        // Keep the current card and pr_ready while active; DONE closes every card.
        c.execute(
            "UPDATE inbox SET state='closed' WHERE team_id=?1 AND state='open'
               AND (?3 OR (id IS NOT ?2 AND kind != 'pr_ready'))",
            params![key, ctx.inbox, to == IssueState::Done],
        )?;
    }
    // What a review's end state leaves behind (spec §5.6), once: not again on a run already DONE.
    if let Some(i) = cleanup.filter(|_| stored.as_deref() != Some(state_str(IssueState::Done).as_str())) {
        db::add_cleanup(c, i)?;
    }
    Ok(())
}

pub fn parse_state(s: &str) -> Result<IssueState> {
    Ok(serde_json::from_value(Value::String(s.into()))?)
}

impl App {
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
        let (state, prev, raw) = (parse_state(&s)?, p.as_deref().map(parse_state).transpose()?, ctx);
        let mut ctx: Ctx = serde_json::from_str(&raw)?;
        // A row from before the suspension record (or set up without one): derived from the
        // old fields. A wait's `prev` is its suspension's resume.
        if ctx.suspension.as_ref().map(|s| s.kind) != state.suspension_kind() {
            ctx.suspension = Suspension::of(state, prev, &serde_json::from_str(&raw)?);
        }
        let prev = match &ctx.suspension {
            Some(s) if s.kind != dat_core::model::SuspensionKind::Check => Some(s.resume),
            _ => prev,
        };
        Ok((state, prev, ctx))
    }

    pub(super) fn save(&self, key: &str, from: IssueState, to: IssueState, prev: Option<IssueState>, ctx: &Ctx) -> Result<()> {
        // E4b: every state change is in the table. Tests fail on an illegal one; a release run
        // records it and escalates (with a card, through the step's error path).
        if !crate::workflow::allowed_on(ctx.track(), ctx.route(), from, to) {
            if cfg!(test) { panic!("illegal transition {from:?} -> {to:?} ({:?} track, {} route)", ctx.track(), ctx.route()); }
            return self.escalate_illegal(key, from, to, prev, ctx);
        }
        self.save_unchecked(key, from, to, prev, ctx)
    }

    /// A release run's illegal state change: an `illegal_transition` event and an escalation whose
    /// `retry` resumes `from`.
    pub(super) fn escalate_illegal(&self, key: &str, from: IssueState, to: IssueState, prev: Option<IssueState>, ctx: &Ctx) -> Result<()> {
        self.event(key, "illegal_transition", json!({"from": from, "to": to}))?;
        let reason = format!("illegal transition {from:?} -> {to:?}; this is a dat bug: report it, then `retry` resumes {from:?}");
        let mut ctx = ctx.clone();
        ctx.note = Some(reason.clone());
        let prev = crate::workflow::resume_state(from, prev, ctx.track());
        self.save_escalation(key, from, Some(prev), &mut ctx, &reason)
    }

    /// `save` without the table: test set-up writes states no handler produces.
    pub(super) fn save_unchecked(&self, key: &str, from: IssueState, to: IssueState, prev: Option<IssueState>, ctx: &Ctx) -> Result<()> {
        // Computed outside `App::db`: what the end state leaves behind, written with it.
        let intent = if to == IssueState::Done && from != IssueState::Done { self.cleanup_intent(key, ctx) } else { None };
        self.db(|c| {
            let tx = write_tx(c)?;
            // Spec §5.6: the end state and the cleanup intent are one write; the state change
            // never waits for the worker.
            write_state(&tx, key, from, to, prev, ctx, intent.as_ref())?;
            for (kind, data) in &ctx.save_events {
                db::event(&tx, Some(key), None, kind, data)?;
            }
            for id in &ctx.close_on_save {
                tx.execute("UPDATE inbox SET state = 'closed' WHERE id = ?1", [id])?;
            }
            for e in &ctx.effects {
                crate::effects::enqueue(&tx, key, e)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// An escalation: its card and the state in one transaction, so a crash leaves neither a
    /// card for a run that isn't escalated nor an escalated run without its card (E4c).
    pub(super) fn save_escalation(&self, key: &str, from: IssueState, prev: Option<IssueState>, ctx: &mut Ctx, reason: &str) -> Result<()> {
        let now = db::now();
        let title = format!("{key}: needs you ({from:?})");
        let body = json!({"state": from, "reason": reason, "how": "answer `retry`, `stop`, or give direction (goes to the manager)"});
        self.db(|c| {
            let tx = write_tx(c)?;
            let id = dat_core::schema::insert_inbox_id(&format!("{key}-escalation-{now}"), |id| tx.execute(
                "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at)
                 VALUES (?1, ?2, 'escalation', ?3, ?4, 'open', ?5)",
                params![id, key, title, body.to_string(), now],
            ))?.with_context(|| format!("no free inbox id for {key} escalation"))?;
            db::event(&tx, Some(key), None, "inbox", &json!({"id": id, "kind": "escalation", "title": title}))?;
            ctx.suspension = Some(Suspension { kind: dat_core::model::SuspensionKind::Escalation, reason: reason.into(),
                resume: Suspension::resume_of(IssueState::Escalated, prev, ctx.review.is_some()), since: now, card: Some(id.clone()) });
            ctx.inbox = Some(id);
            write_state(&tx, key, from, IssueState::Escalated, prev, ctx, None)?;
            for (kind, data) in &ctx.save_events {
                db::event(&tx, Some(key), None, kind, data)?;
            }
            for id in &ctx.close_on_save {
                tx.execute("UPDATE inbox SET state = 'closed' WHERE id = ?1", [id])?;
            }
            for e in &ctx.effects {
                crate::effects::enqueue(&tx, key, e)?;
            }
            tx.commit()?;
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
        let now = db::now();
        // Ids are per second: a second item of the same kind within it gets a suffix.
        let id = self.db(|c| {
            dat_core::schema::insert_inbox_id(&format!("{key}-{kind}-{now}"), |id| c.execute(
                "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6)",
                params![id, key, kind, title, body.to_string(), now],
            ))?.with_context(|| format!("no free inbox id for {key} {kind}"))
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
                 WHERE e.team_id = ?1 AND e.kind = 'job_finished' AND json_type(e.json, '$.models') = 'object' GROUP BY m.key",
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

    /// The work repo's (`work_repo`) name, configuration and worktree. Errs for a repo without
    /// `RepoState` (read-only in this run).
    pub(super) fn work(&self, ctx: &Ctx) -> Result<(String, profile::Repo, PathBuf)> {
        let name = work_repo(ctx);
        let state = ctx.repo_state(&name).with_context(|| format!("{name} is read-only in this run"))?;
        let repo = self.profile.repos.get(&name).with_context(|| format!("repo {name} not in profile"))?.clone();
        let wt = state.worktree.clone().with_context(|| format!("{name}: no worktree"))?;
        Ok((name, repo, wt))
    }

    /// The work repo's configuration and its worktree, if any: `work` in a peer chunk, else the
    /// primary's as far as it is known (a job before triage has neither).
    pub(super) fn work_opt(&self, ctx: &Ctx) -> Result<(Option<profile::Repo>, Option<PathBuf>)> {
        if ctx.chunk_repo.is_some() {
            let (_, repo, wt) = self.work(ctx)?;
            return Ok((Some(repo), Some(wt)));
        }
        Ok((self.repo(ctx).ok().cloned(), ctx.main.worktree.clone()))
    }

    // ---------- agent jobs ----------
}
