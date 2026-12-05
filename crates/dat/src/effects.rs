//! The effects outbox (ADR 0013): an outbound write is a row in `effects`, inserted in the same
//! transaction as the state change that decided it, and carried out afterwards by `run_effects`.
//! A crash after the commit leaves the row pending, so the write still happens; a crash after the
//! write but before the row is marked done is caught by the kind's check of the far side, so the
//! write doesn't happen twice. Pushes and PR creation are not effects yet: they keep their own
//! lease (`intend_push`) and lookup of the open PR by branch.

use crate::db;
use crate::flow::{write_tx, App};
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// One outbound write. The serde tag is the row's `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Effect {
    /// A comment on the run's tracker ticket (the PR-ready comment with the PR links).
    TrackerComment { text: String },
}

impl Effect {
    fn kind(&self) -> &'static str {
        match self {
            Effect::TrackerComment { .. } => "tracker_comment",
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Effect::TrackerComment { .. } => "tracker comment",
        }
    }
}

/// An effect a step decided, written by the step's `save`. `idem_key` names the write, not the
/// attempt: a retried step that decides the same write again adds no second row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub idem_key: String,
    pub effect: Effect,
}

/// A pending row, due now.
#[derive(Debug, Clone)]
pub struct Due {
    pub id: i64,
    pub run: String,
    pub idem_key: String,
    pub attempts: i64,
    pub effect: Effect,
}

/// Attempts before a row is `failed` and its run gets an `effect_failed` card.
pub const MAX_ATTEMPTS: i64 = 8;
/// One outbound call's bound; a hung tracker counts as a failed attempt.
const CALL_SECS: u64 = 60;

/// Inserts `q` for `run` (in the caller's transaction); a row with the same key is left as it is.
pub fn enqueue(c: &Connection, run: &str, q: &Queued) -> Result<()> {
    c.execute(
        "INSERT INTO effects (run, kind, idem_key, json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (idem_key) DO NOTHING",
        params![run, q.effect.kind(), q.idem_key, serde_json::to_string(&q.effect)?, db::now()],
    )?;
    Ok(())
}

/// Pending rows whose backoff is over, oldest first (ordering is per run, ADR 0013).
pub fn due(c: &Connection, now: i64) -> Result<Vec<Due>> {
    let mut s = c.prepare("SELECT id, run, idem_key, attempts, json FROM effects WHERE state = 'pending' AND next_at <= ?1 ORDER BY id")?;
    let rows = s.query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, String>(4)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String, String, i64, String)>>>()?;
    rows.into_iter().map(|(id, run, idem_key, attempts, j)| {
        let effect = serde_json::from_str(&j).with_context(|| format!("effect {id}: unreadable payload"))?;
        Ok(Due { id, run, idem_key, attempts, effect })
    }).collect()
}

/// Seconds before attempt `attempts + 1`: 30 s doubling to 30 min, plus up to half again,
/// spread by the key so rows that failed together don't retry together.
pub fn backoff(attempts: i64, idem_key: &str) -> i64 {
    let base = (30i64 << attempts.clamp(0, 6)).min(1800);
    let spread = crate::tracker::fnv1a(format!("{idem_key}#{attempts}").as_bytes()) % (base as u64 / 2 + 1);
    base + spread as i64
}

/// The line a tracker comment ends with, found by the check before a retry writes it again.
pub fn marker(idem_key: &str) -> String {
    format!("(dat ref {:016x})", crate::tracker::fnv1a(idem_key.as_bytes()))
}

/// Records an attempt: done, or another try after its backoff, or after `MAX_ATTEMPTS` failed
/// with an `effect_failed` card on its run (one transaction, so no failed row lacks its card).
fn record(c: &Connection, row: &Due, result: &Result<()>, now: i64) -> Result<()> {
    let tx = write_tx(c)?;
    match result {
        Ok(()) => {
            tx.execute("UPDATE effects SET state = 'done', attempts = attempts + 1, done_at = ?2, last_error = NULL WHERE id = ?1",
                params![row.id, now])?;
        }
        Err(e) if row.attempts + 1 >= MAX_ATTEMPTS => {
            let err = format!("{e:#}");
            tx.execute("UPDATE effects SET state = 'failed', attempts = attempts + 1, last_error = ?2 WHERE id = ?1",
                params![row.id, err])?;
            let title = format!("{}: {} not written after {MAX_ATTEMPTS} attempts", row.run, row.effect.label());
            let body = json!({"effect": row.id, "kind": row.effect.kind(), "idem_key": row.idem_key, "error": err,
                "how": "answer `retry` to try it again (fix the connection first), or `dismiss` to drop it"});
            let id = dat_core::schema::insert_inbox_id(&format!("{}-effect_failed-{now}", row.run), |id| tx.execute(
                "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES (?1, ?2, 'effect_failed', ?3, ?4, 'open', ?5)",
                params![id, row.run, title, body.to_string(), now],
            ))?.with_context(|| format!("no free inbox id for {} effect_failed", row.run))?;
            db::event(&tx, Some(&row.run), None, "effect_failed", &json!({"effect": row.id, "kind": row.effect.kind(), "error": err, "card": id}))?;
        }
        Err(e) => {
            tx.execute("UPDATE effects SET attempts = attempts + 1, last_error = ?2, next_at = ?3 WHERE id = ?1",
                params![row.id, format!("{e:#}"), now + backoff(row.attempts, &row.idem_key)])?;
        }
    }
    tx.commit()?;
    Ok(())
}

impl App {
    /// Carries out one effect, unless the far side shows it already happened.
    pub(crate) async fn execute_effect(&self, row: &Due) -> Result<()> {
        match &row.effect {
            Effect::TrackerComment { text } => {
                let marker = marker(&row.idem_key);
                if self.tracker.has_comment(&row.run, &marker).await? { return Ok(()) }
                self.tracker.comment(&row.run, &format!("{text}\n{marker}")).await
            }
        }
    }

    /// One attempt at `row`, bounded, and its outcome recorded.
    pub(crate) async fn attempt_effect(&self, row: &Due) -> Result<()> {
        let result = tokio::time::timeout(std::time::Duration::from_secs(CALL_SECS), self.execute_effect(row)).await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer within {CALL_SECS} s")));
        if let Err(e) = &result { eprintln!("effect {} ({}) of {}: {e:#}", row.id, row.effect.kind(), row.run); }
        self.db(|c| record(c, row, &result, db::now()))?;
        result
    }

    /// From `serve`: every due effect once. A run whose effect failed in this pass skips its later
    /// ones until the next, so its writes land in the order they were decided.
    pub(crate) async fn run_effects(&self) -> Result<()> {
        let mut blocked: Vec<String> = vec![];
        for row in self.db(|c| due(c, db::now()))? {
            if blocked.contains(&row.run) { continue }
            if self.attempt_effect(&row).await.is_err() { blocked.push(row.run.clone()); }
        }
        Ok(())
    }

    /// Answered `effect_failed` cards: `retry` makes the row pending again with fresh attempts;
    /// anything else leaves it failed. The card closes either way.
    pub(crate) fn effect_answers(&self) -> Result<()> {
        self.db(|c| {
            let answered: Vec<(String, String, i64, String)> = c.prepare(
                "SELECT id, team_id, json_extract(body_json, '$.effect'), COALESCE(answer_json, '') FROM inbox
                 WHERE kind = 'effect_failed' AND state = 'answered'")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
            for (card, run, effect, answer) in answered {
                let retry = answer.trim().trim_matches('"').to_lowercase().starts_with("retry");
                let tx = write_tx(c)?;
                if retry {
                    tx.execute("UPDATE effects SET state = 'pending', attempts = 0, next_at = 0 WHERE id = ?1 AND state = 'failed'", [effect])?;
                }
                tx.execute("UPDATE inbox SET state = 'closed' WHERE id = ?1", [&card])?;
                db::event(&tx, Some(&run), None, if retry { "effect_retried" } else { "effect_dismissed" }, &json!({"effect": effect, "card": card}))?;
                tx.commit()?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{profile, tracker::Tracker};
    use std::path::Path;

    fn app(root: &Path) -> App {
        profile::test_bundle(root, "{}\n", "calc: {vcs: local}\n");
        let conn = db::open(&root.join("data/state.db")).unwrap();
        crate::flow::tests::test_app(root, profile::load(root, "t").unwrap(), conn)
    }

    fn comment(text: &str) -> Queued {
        Queued { idem_key: format!("P-1:pr_ready_comment:{text}"), effect: Effect::TrackerComment { text: text.into() } }
    }

    fn enqueue_one(app: &App, q: &Queued) {
        app.db(|c| { let tx = write_tx(c)?; enqueue(&tx, "P-1", q)?; tx.commit()?; Ok(()) }).unwrap();
    }

    fn log(root: &Path) -> String { std::fs::read_to_string(root.join("P-1.comments.log")).unwrap_or_default() }

    fn row(app: &App) -> (String, i64, Option<String>) {
        app.db(|c| Ok(c.query_row("SELECT state, attempts, last_error FROM effects", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)).unwrap()
    }

    fn make_due(app: &App) { app.db(|c| { c.execute("UPDATE effects SET next_at = 0", [])?; Ok(()) }).unwrap(); }

    #[tokio::test]
    async fn a_tracker_failing_after_the_write_is_retried_and_posts_once() {
        let tmp = tempfile::tempdir().unwrap();
        let app = app(tmp.path());
        enqueue_one(&app, &comment("PR: local://calc/pr/1"));
        // The comment lands, then the call fails (a reset connection): the attempt counts as failed.
        let due_row = app.db(|c| due(c, db::now())).unwrap().remove(0);
        app.execute_effect(&due_row).await.unwrap();
        app.db(|c| record(c, &due_row, &Err(anyhow::anyhow!("connection reset")), db::now())).unwrap();
        assert_eq!(row(&app), ("pending".into(), 1, Some("connection reset".into())));
        assert!(app.db(|c| due(c, db::now())).unwrap().is_empty(), "waits its backoff");
        make_due(&app);
        app.run_effects().await.unwrap();
        assert_eq!(row(&app), ("done".into(), 2, None));
        assert_eq!(log(tmp.path()).matches("PR: local://calc/pr/1").count(), 1, "{}", log(tmp.path()));
    }

    #[tokio::test]
    async fn a_tracker_failing_before_the_write_is_retried_until_it_posts() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(tmp.path());
        enqueue_one(&app, &comment("PR: local://calc/pr/1"));
        // The tracker's directory is a file: the write fails.
        let blocked = tmp.path().join("blocked");
        std::fs::write(&blocked, "").unwrap();
        app.tracker = Tracker::Local { dir: blocked };
        app.run_effects().await.unwrap();
        assert_eq!(row(&app).0, "pending");
        app.tracker = Tracker::Local { dir: tmp.path().into() };
        make_due(&app);
        app.run_effects().await.unwrap();
        assert_eq!((row(&app).0.as_str(), log(tmp.path()).matches("PR: local").count()), ("done", 1));
    }

    #[tokio::test]
    async fn a_restart_between_save_and_execution_runs_the_effect_once() {
        let tmp = tempfile::tempdir().unwrap();
        let q = comment("MRs ready");
        {
            let app = app(tmp.path());
            enqueue_one(&app, &q);
            // A step retried after the save decides the same write: no second row.
            enqueue_one(&app, &q);
        } // serve stops before the runner's pass
        let app = app(tmp.path());
        app.run_effects().await.unwrap();
        app.run_effects().await.unwrap();
        assert_eq!(log(tmp.path()).matches("MRs ready").count(), 1);
        assert_eq!(app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM effects", [], |r| r.get::<_, i64>(0))?)).unwrap(), 1);
    }

    #[tokio::test]
    async fn the_check_skips_a_comment_already_on_the_ticket() {
        let tmp = tempfile::tempdir().unwrap();
        let app = app(tmp.path());
        let q = comment("PR: x");
        std::fs::write(tmp.path().join("P-1.comments.log"), format!("PR: x\n{}\n---\n", marker(&q.idem_key))).unwrap();
        enqueue_one(&app, &q);
        app.run_effects().await.unwrap();
        assert_eq!(row(&app).0, "done");
        assert_eq!(log(tmp.path()).matches("PR: x").count(), 1);
    }

    #[tokio::test]
    async fn an_effect_past_its_bound_fails_with_a_card_and_retry_rearms_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(tmp.path());
        enqueue_one(&app, &comment("PR: y"));
        let blocked = tmp.path().join("blocked");
        std::fs::write(&blocked, "").unwrap();
        app.tracker = Tracker::Local { dir: blocked };
        for _ in 0..MAX_ATTEMPTS {
            make_due(&app);
            app.run_effects().await.unwrap();
        }
        assert_eq!((row(&app).0.as_str(), row(&app).1), ("failed", MAX_ATTEMPTS));
        let (card, title): (String, String) = app.db(|c| Ok(c.query_row(
            "SELECT id, title FROM inbox WHERE kind = 'effect_failed' AND state = 'open'", [], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
        assert_eq!(title, format!("P-1: tracker comment not written after {MAX_ATTEMPTS} attempts"));
        app.run_effects().await.unwrap();
        assert_eq!(row(&app).1, MAX_ATTEMPTS, "a failed row is not tried again");
        app.tracker = Tracker::Local { dir: tmp.path().into() };
        app.db(|c| { c.execute("UPDATE inbox SET state = 'answered', answer_json = '\"retry\"' WHERE id = ?1", [&card])?; Ok(()) }).unwrap();
        app.effect_answers().unwrap();
        app.run_effects().await.unwrap();
        assert_eq!(row(&app).0, "done");
        assert_eq!(log(tmp.path()).matches("PR: y").count(), 1);
    }

    #[test]
    fn backoff_doubles_to_a_cap_with_a_bounded_spread() {
        for (attempts, base) in [(0, 30), (1, 60), (5, 960), (6, 1800), (20, 1800)] {
            let b = backoff(attempts, "k");
            assert!((base..=base + base / 2).contains(&b), "{attempts}: {b}");
        }
        assert_ne!((0..8).map(|a| backoff(a, "k")).collect::<Vec<_>>(), (0..8).map(|a| backoff(a, "other")).collect::<Vec<_>>());
    }
}
