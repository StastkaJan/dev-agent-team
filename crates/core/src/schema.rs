//! The orchestrator's SQLite schema (`dat` creates it; the app and tests read it).

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS issues (
  key TEXT PRIMARY KEY, repo TEXT, status TEXT, state TEXT NOT NULL, prev_state TEXT,
  size TEXT, content_hash TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  ctx TEXT NOT NULL DEFAULT '{}');
CREATE TABLE IF NOT EXISTS stop_requests (key TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS move_requests (key TEXT PRIMARY KEY, host TEXT NOT NULL, requested_at INTEGER NOT NULL);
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
CREATE TABLE IF NOT EXISTS cleanup (
  key TEXT NOT NULL, gen INTEGER NOT NULL, host TEXT NOT NULL, root TEXT NOT NULL DEFAULT '',
  source TEXT, op TEXT, op_worker TEXT, created_at INTEGER NOT NULL, tries INTEGER NOT NULL DEFAULT 0,
  error TEXT, next_at INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (key, gen));
CREATE TABLE IF NOT EXISTS effects (
  id INTEGER PRIMARY KEY, run TEXT NOT NULL, kind TEXT NOT NULL, idem_key TEXT NOT NULL UNIQUE, json TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'done', 'failed')),
  attempts INTEGER NOT NULL DEFAULT 0, next_at INTEGER NOT NULL DEFAULT 0, last_error TEXT,
  created_at INTEGER NOT NULL, done_at INTEGER);
CREATE INDEX IF NOT EXISTS effects_due ON effects (state, next_at);
CREATE TABLE IF NOT EXISTS seen (
  source TEXT, external_id TEXT, hash TEXT, PRIMARY KEY (source, external_id));
"#;

/// Inserts an inbox row under the first free id of `base`, `base-1`, … (ids are per second, so
/// two items of one kind within it would collide). `insert` runs the INSERT with the given id;
/// only a primary-key conflict moves on to the next id, any other failure is returned.
/// `Ok(None)` when every id is taken.
pub fn insert_inbox_id(base: &str, mut insert: impl FnMut(&str) -> rusqlite::Result<usize>) -> rusqlite::Result<Option<String>> {
    for n in 0..100 {
        let id = if n == 0 { base.to_string() } else { format!("{base}-{n}") };
        match insert(&id) {
            Ok(_) => return Ok(Some(id)),
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use rusqlite::{params, Connection};

    fn insert(c: &Connection, id: &str, title: &str) -> rusqlite::Result<usize> {
        c.execute("INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES (?1, 'k', 'q', ?2, '{}', 'open', 1)",
            params![id, title])
    }

    #[test]
    fn inbox_ids_skip_taken_ones_and_other_failures_surface() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(super::SCHEMA).unwrap();
        let add = |title: &str| super::insert_inbox_id("k-q-1", |id| insert(&c, id, title));
        assert_eq!(add("a").unwrap().as_deref(), Some("k-q-1"));
        assert_eq!(add("b").unwrap().as_deref(), Some("k-q-1-1"));
        assert_eq!(add("c").unwrap().as_deref(), Some("k-q-1-2"));
        // A conflict on anything but the id is an error, not a reason to try the next id.
        c.execute_batch("CREATE UNIQUE INDEX one_title ON inbox (title)").unwrap();
        let e = add("a").unwrap_err();
        assert!(e.to_string().contains("UNIQUE constraint failed: inbox.title"), "{e}");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM inbox", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
        for n in 3..100 {
            insert(&c, &format!("k-q-1-{n}"), &format!("t{n}")).unwrap();
        }
        assert_eq!(add("z").unwrap(), None);
    }
}
