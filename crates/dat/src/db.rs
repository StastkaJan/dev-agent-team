//! SQLite state. `events` is append-only; other tables are projections updated
//! in the same transaction.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS issues (
  key TEXT PRIMARY KEY, repo TEXT, status TEXT, state TEXT NOT NULL, prev_state TEXT,
  size TEXT, content_hash TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  ctx TEXT NOT NULL DEFAULT '{}');
CREATE TABLE IF NOT EXISTS stop_requests (key TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS teams (
  id TEXT PRIMARY KEY, issue_key TEXT, worktree TEXT, branch TEXT, state TEXT,
  created_at INTEGER NOT NULL, ended_at INTEGER);
CREATE TABLE IF NOT EXISTS jobs (
  id TEXT PRIMARY KEY, team_id TEXT, role TEXT NOT NULL, state TEXT NOT NULL,
  priority INTEGER NOT NULL DEFAULT 0, credential_id TEXT, attempt INTEGER NOT NULL DEFAULT 0,
  checkpoint_sha TEXT, input_json TEXT, output_json TEXT, error TEXT,
  not_before INTEGER, started_at INTEGER, ended_at INTEGER, cost_usd REAL);
CREATE TABLE IF NOT EXISTS findings (
  id TEXT PRIMARY KEY, team_id TEXT, repo TEXT, source_role TEXT, json TEXT,
  verdict_real INTEGER, verdict_relevant INTEGER, verdict_severity TEXT, status TEXT);
CREATE TABLE IF NOT EXISTS inbox (
  id TEXT PRIMARY KEY, team_id TEXT, kind TEXT, title TEXT, body_json TEXT, state TEXT,
  created_at INTEGER NOT NULL, answered_at INTEGER, answer_json TEXT);
CREATE TABLE IF NOT EXISTS events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, team_id TEXT, job_id TEXT,
  kind TEXT NOT NULL, json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS credentials (
  id TEXT PRIMARY KEY, state TEXT NOT NULL DEFAULT 'available', exhausted_until INTEGER,
  window TEXT, five_hour REAL, seven_day REAL, last_used_at INTEGER,
  five_hour_reset INTEGER, seven_day_reset INTEGER, observed_at INTEGER);
CREATE TABLE IF NOT EXISTS quota_samples (
  ts INTEGER NOT NULL, credential_id TEXT NOT NULL, five_hour REAL, seven_day REAL,
  five_hour_reset INTEGER, seven_day_reset INTEGER, PRIMARY KEY (credential_id, ts));
CREATE TABLE IF NOT EXISTS seen (
  source TEXT, external_id TEXT, hash TEXT, PRIMARY KEY (source, external_id));
"#;

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
    conn.execute_batch(SCHEMA)?;
    // pre-ctx databases from phase 0/1 smoke runs
    let _ = conn.execute("ALTER TABLE issues ADD COLUMN ctx TEXT NOT NULL DEFAULT '{}'", []);
    for col in ["five_hour_reset", "seven_day_reset", "observed_at"] {
        let _ = conn.execute(&format!("ALTER TABLE credentials ADD COLUMN {col} INTEGER"), []);
    }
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
    let open: i64 = c.query_row("SELECT COUNT(*) FROM inbox WHERE team_id=?1 AND kind=?2 AND state='open'",
        params![key, kind], |r| r.get(0))?;
    if open == 0 {
        c.execute("INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6)",
            params![format!("{key}-{kind}-{}", now()), key, kind, title, body.to_string(), now()])?;
    }
    Ok(())
}

pub fn inbox_close(c: &Connection, key: &str, kind: &str) -> Result<()> {
    c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind=?2 AND state='open'", params![key, kind])?;
    Ok(())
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
