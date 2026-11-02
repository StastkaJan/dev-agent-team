//! SQLite state. `events` is append-only; other tables are projections updated
//! in the same transaction.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
    conn.execute_batch(dat_core::schema::SCHEMA)?;
    // pre-ctx databases from phase 0/1 smoke runs
    let _ = conn.execute("ALTER TABLE issues ADD COLUMN ctx TEXT NOT NULL DEFAULT '{}'", []);
    for col in ["five_hour_reset", "seven_day_reset", "observed_at"] {
        let _ = conn.execute(&format!("ALTER TABLE credentials ADD COLUMN {col} INTEGER"), []);
    }
    crate::host::upgrade_runs(&conn)?;
    Ok(conn)
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn event(
    conn: &Connection,
    team: Option<&str>,
    job: Option<&str>,
    kind: &str,
    data: &serde_json::Value,
) -> Result<()> {
    conn.execute(
        "INSERT INTO events (ts, team_id, job_id, kind, json) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![now(), team, job, kind, data.to_string()],
    )?;
    Ok(())
}

/// Jobs started by a previous `dat serve` that never finished (killed or crashed):
/// record them as interrupted so they stop showing as running.
pub fn close_orphan_jobs(conn: &Connection) -> Result<usize> {
    Ok(conn.execute(
        "INSERT INTO events (ts, team_id, job_id, kind, json)
         SELECT ?1, s.team_id, s.job_id, 'job_finished', json_object('role', json_extract(s.json, '$.role'), 'error', 'interrupted: dat serve stopped')
         FROM events s WHERE s.kind = 'job_started' AND s.job_id IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM events f WHERE f.kind = 'job_finished' AND f.job_id = s.job_id)",
        [now()],
    )?)
}

/// Queue cancellation for the runner, including steps waiting for quota or input.
pub fn request_stop(conn: &Connection, key: &str) -> Result<()> {
    let state: String = conn.query_row("SELECT state FROM issues WHERE key=?1", [key], |r| r.get(0))?;
    if state != "DONE" {
        conn.execute("INSERT OR IGNORE INTO stop_requests (key) VALUES (?1)", [key])?;
    }
    Ok(())
}

/// Queue a move of run `key` to `host` (spec §3.6); the runner applies it between steps. A done
/// run, or one with work on its machine, is refused.
pub fn request_move(conn: &Connection, key: &str, host: &str) -> Result<()> {
    let (state, ctx): (String, String) = conn.query_row("SELECT state, ctx FROM issues WHERE key=?1", [key], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?.with_context(|| format!("no run {key}"))?;
    anyhow::ensure!(state != "DONE", "{key} is done");
    if let Some(h) = crate::flow::has_work(&serde_json::from_str(&ctx)?) {
        anyhow::bail!("{key} already has work on {h}");
    }
    conn.execute("INSERT OR REPLACE INTO move_requests (key, host, requested_at) VALUES (?1, ?2, ?3)", params![key, host, now()])?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct CredState {
    pub id: String,
    /// available | saturating | exhausted | invalid
    pub state: String,
    pub until: Option<i64>,
    pub window: Option<String>,
    pub five_hour: Option<f64>,
    pub seven_day: Option<f64>,
    pub last_used_at: Option<i64>,
    pub five_hour_reset: Option<i64>,
    pub seven_day_reset: Option<i64>,
    /// When the windows were last read from a rate_limit_event.
    pub observed_at: Option<i64>,
}

pub fn cred_state(conn: &Connection, id: &str) -> Result<CredState> {
    let row = conn
        .query_row(
            "SELECT state, exhausted_until, window, five_hour, seven_day, last_used_at,
                    five_hour_reset, seven_day_reset, observed_at
             FROM credentials WHERE id = ?1",
            [id],
            |r| {
                Ok(CredState {
                    id: id.to_string(),
                    state: r.get(0)?,
                    until: r.get(1)?,
                    window: r.get(2)?,
                    five_hour: r.get(3)?,
                    seven_day: r.get(4)?,
                    last_used_at: r.get(5)?,
                    five_hour_reset: r.get(6)?,
                    seven_day_reset: r.get(7)?,
                    observed_at: r.get(8)?,
                })
            },
        )
        .optional()?;
    Ok(row.unwrap_or(CredState { id: id.to_string(), state: "available".into(), ..Default::default() }))
}

pub fn save_cred_state(conn: &Connection, s: &CredState) -> Result<()> {
    conn.execute(
        "INSERT INTO credentials (id, state, exhausted_until, window, five_hour, seven_day, last_used_at,
                                  five_hour_reset, seven_day_reset, observed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET state=?2, exhausted_until=?3, window=?4, five_hour=?5,
           seven_day=?6, last_used_at=?7, five_hour_reset=?8, seven_day_reset=?9, observed_at=?10",
        params![s.id, s.state, s.until, s.window, s.five_hour, s.seven_day, s.last_used_at,
                s.five_hour_reset, s.seven_day_reset, s.observed_at],
    )?;
    // Quota history for the Usage chart: one sample per fresh reading.
    if let Some(ts) = s.observed_at {
        conn.execute(
            "INSERT OR IGNORE INTO quota_samples (ts, credential_id, five_hour, seven_day, five_hour_reset, seven_day_reset)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![ts, s.id, s.five_hour, s.seven_day, s.five_hour_reset, s.seven_day_reset],
        )?;
    }
    Ok(())
}

/// Insert an open inbox item unless one with the same `(team_id=key, kind)` is already open.
pub fn inbox_once(c: &Connection, key: &str, kind: &str, title: &str, body: &serde_json::Value) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let open: i64 = tx.query_row("SELECT COUNT(*) FROM inbox WHERE team_id=?1 AND kind=?2 AND state='open'",
        params![key, kind], |r| r.get(0))?;
    if open == 0 {
        let now = now();
        dat_core::schema::insert_inbox_id(&format!("{key}-{kind}-{now}"), |id| tx.execute(
            "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6)",
            params![id, key, kind, title, body.to_string(), now]))?
            .with_context(|| format!("no free inbox id for {key} {kind}"))?;
    }
    tx.commit()?;
    Ok(())
}

pub fn inbox_close(c: &Connection, key: &str, kind: &str) -> Result<()> {
    c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind=?2 AND state='open'", params![key, kind])?;
    Ok(())
}

/// What removes a finished PR review's checkout and pinned refs (spec §5.6).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cleanup {
    pub key: String,
    /// The last pass generation of the run: its pinned refs and every older one are dropped.
    pub gen: u32,
    /// The machine of the checkout (`local` or a worker).
    pub host: String,
    /// The worker's root when the run ended (empty here).
    pub root: String,
    /// This machine's source repo, where the pinned refs live.
    pub source: Option<std::path::PathBuf>,
    /// An op the run left behind, cancelled first, on `op_worker` (its recorded worker) or
    /// else on `host`.
    pub op: Option<String>,
    pub op_worker: Option<String>,
}

fn cleanup_row(r: &rusqlite::Row) -> rusqlite::Result<Cleanup> {
    Ok(Cleanup {
        key: r.get(0)?, gen: r.get(1)?, host: r.get(2)?, root: r.get(3)?,
        source: r.get::<_, Option<String>>(4)?.map(Into::into), op: r.get(5)?, op_worker: r.get(6)?,
    })
}

const CLEANUP_COLS: &str = "key, gen, host, root, source, op, op_worker";

pub fn add_cleanup(c: &Connection, x: &Cleanup) -> Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO cleanup (key, gen, host, root, source, op, op_worker, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![x.key, x.gen, x.host, x.root, x.source.as_ref().map(|p| p.to_string_lossy().into_owned()), x.op, x.op_worker, now()],
    )?;
    Ok(())
}

/// Cleanups whose backoff is over at `now`, oldest key first.
pub fn due_cleanups(c: &Connection, now: i64) -> Result<Vec<Cleanup>> {
    let mut s = c.prepare(&format!("SELECT {CLEANUP_COLS} FROM cleanup WHERE next_at <= ?1 ORDER BY created_at, key, gen"))?;
    let rows = s.query_map([now], cleanup_row)?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The cleanups of `key`: on `host`, due or not (a new run of the key waits for nothing), or,
/// without a host, the due ones on every machine.
pub fn cleanups_on(c: &Connection, key: &str, host: Option<&str>) -> Result<Vec<Cleanup>> {
    let mut s = c.prepare(&format!(
        "SELECT {CLEANUP_COLS} FROM cleanup WHERE key = ?1 AND (host = ?2 OR (?2 IS NULL AND next_at <= ?3)) ORDER BY gen"))?;
    let rows = s.query_map(params![key, host, now()], cleanup_row)?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The highest generation key `key` used: its run's (a DONE run being replaced) or a pending cleanup's.
pub fn last_review_gen(c: &Connection, key: &str) -> Result<u32> {
    let run: Option<u32> = c.query_row("SELECT json_extract(ctx, '$.review.gen') FROM issues WHERE key = ?1", [key], |r| r.get(0)).optional()?.flatten();
    let pending: Option<u32> = c.query_row("SELECT MAX(gen) FROM cleanup WHERE key = ?1", [key], |r| r.get(0))?;
    Ok(run.unwrap_or(0).max(pending.unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn inbox_once_dedupes_and_closes() {
        let d = tempfile::tempdir().unwrap();
        let c = super::open(&d.path().join("s.db")).unwrap();
        let body = serde_json::json!({});
        super::inbox_once(&c, "mcp:loki", "mcp_down", "loki down", &body).unwrap();
        super::inbox_once(&c, "mcp:loki", "mcp_down", "loki down", &body).unwrap();
        let open = || c.query_row("SELECT COUNT(*) FROM inbox WHERE team_id='mcp:loki' AND state='open'", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(open(), 1);
        super::inbox_close(&c, "mcp:loki", "mcp_down").unwrap();
        assert_eq!(open(), 0);
    }

    #[test]
    fn inbox_once_reopens_within_the_same_second() {
        let d = tempfile::tempdir().unwrap();
        let c = super::open(&d.path().join("s.db")).unwrap();
        let body = serde_json::json!({});
        let now = super::now();
        // Closed items under this second's id and the next (the test may cross a second).
        for t in [now, now + 1] {
            c.execute("INSERT INTO inbox (id, team_id, kind, state, created_at) VALUES (?1, 'mcp:loki', 'mcp_down', 'closed', ?2)",
                rusqlite::params![format!("mcp:loki-mcp_down-{t}"), t]).unwrap();
        }
        super::inbox_once(&c, "mcp:loki", "mcp_down", "loki down", &body).unwrap();
        let open: i64 = c.query_row("SELECT COUNT(*) FROM inbox WHERE team_id='mcp:loki' AND state='open'", [], |r| r.get(0)).unwrap();
        assert_eq!(open, 1);
    }
    #[test]
    fn orphan_jobs_get_closed_once() {
        let tmp = tempfile::tempdir().unwrap();
        let c = super::open(&tmp.path().join("state.db")).unwrap();
        let role = serde_json::json!({"role": "verifier"});
        super::event(&c, Some("T"), Some("a"), "job_started", &role).unwrap();
        super::event(&c, Some("T"), Some("a"), "job_finished", &role).unwrap();
        super::event(&c, Some("T"), Some("b"), "job_started", &role).unwrap();
        assert_eq!(super::close_orphan_jobs(&c).unwrap(), 1);
        assert_eq!(super::close_orphan_jobs(&c).unwrap(), 0);
    }
}
