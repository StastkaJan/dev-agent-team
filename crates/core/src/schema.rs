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
CREATE TABLE IF NOT EXISTS seen (
  source TEXT, external_id TEXT, hash TEXT, PRIMARY KEY (source, external_id));
"#;
