//! Which machine a Flow run is on: this one or a LAN worker
//! (docs/superpowers/specs/2026-11-02-run-host-selection-design.md §3).

use crate::flow::Ctx;
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// The name that always means this machine; no worker may take it.
pub const LOCAL: &str = "local";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Host {
    Local,
    Worker(String),
}

impl Host {
    /// `local`, or a worker's name, as `--on` and `run_on` take it.
    pub fn parse(s: &str) -> Host {
        if s == LOCAL { Host::Local } else { Host::Worker(s.into()) }
    }

    pub fn name(&self) -> &str {
        match self {
            Host::Local => LOCAL,
            Host::Worker(w) => w,
        }
    }

    pub fn worker(&self) -> Option<&str> {
        match self {
            Host::Local => None,
            Host::Worker(w) => Some(w),
        }
    }
}

/// What whoever started the run asked for. `Default` is resolved once the repo is known.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostChoice {
    Explicit(Host),
    #[default]
    Default,
}

impl HostChoice {
    pub fn from_on(on: Option<&str>) -> HostChoice {
        on.map_or(HostChoice::Default, |s| HostChoice::Explicit(Host::parse(s)))
    }
}

/// Sets the run's machine. The only writer of `ctx.worker`, which executor selection,
/// recovery and the settings checks still read.
pub fn set_host(ctx: &mut Ctx, host: Host) {
    ctx.worker = host.worker().map(String::from);
    ctx.host = Some(host);
}

/// The run's machine is not decided (a `Default` choice whose repo changed before any work).
pub fn unset_host(ctx: &mut Ctx) {
    ctx.worker = None;
    ctx.host = None;
}

/// Where a `Default` run goes (spec §3.3 step 2): the repo's `run_on`, else the profile's, else
/// this machine, and the reason. A PR review goes there too.
pub(crate) fn default_for(profile: &crate::profile::Profile, repo: Option<&str>) -> (Host, &'static str) {
    profile.default_host(repo)
}

/// Records what the starter asked for; an explicit host is also the run's machine from now on.
pub fn choose(ctx: &mut Ctx, choice: &HostChoice) {
    ctx.host_choice = choice.clone();
    if let HostChoice::Explicit(h) = choice {
        set_host(ctx, h.clone());
    }
}

/// A run waiting for its machine (spec §3.5), kept apart from `prev_state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostWait {
    /// The state the run left; a resumed wait goes back to exactly this one.
    pub resume_state: dat_core::model::IssueState,
    pub wait_started_at: i64,
    pub next_probe: i64,
    pub why: String,
}

/// The run's machine takes no new runs, or didn't answer the probe: the run waits.
#[derive(Debug)]
pub struct HostUnavailable {
    pub host: String,
    /// What's wrong, read after "worker <host> is": `draining: …` or `unreachable: …`.
    pub why: String,
}
impl std::fmt::Display for HostUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "worker {} is {}", self.host, self.why)
    }
}
impl std::error::Error for HostUnavailable {}

/// `(host, why)` when `e` means "wait for the machine" rather than "escalate".
pub fn wait_cause(e: &anyhow::Error) -> Option<(String, String)> {
    if let Some(u) = e.downcast_ref::<HostUnavailable>() {
        return Some((u.host.clone(), u.why.clone()));
    }
    if let Some(w) = worker_wait(e) {
        return Some(w);
    }
    e.downcast_ref::<crate::worker::WorkerLost>().map(|l| (l.worker.clone(), format!("unreachable for {} s: {}", l.secs, l.last)))
}

/// `(worker, why)` for a paired worker's waits, `why` read after "worker <host> is", so a note
/// ("waiting for <host>: <why>") names the worker once: a worker draining for an update (spec
/// §6.5), or one nothing reaches now.
pub(crate) fn worker_wait(e: &anyhow::Error) -> Option<(String, String)> {
    if let Some(u) = e.downcast_ref::<crate::worker::WorkerUpdating>() {
        return Some((u.worker.clone(), u.why.clone()));
    }
    e.downcast_ref::<crate::worker::WorkerOffline>().map(|o| (o.worker.clone(), format!("offline ({})", o.why)))
}

pub fn placed_event(c: &Connection, key: &str, host: &Host, reason: &str) -> Result<()> {
    crate::db::event(c, Some(key), None, "placed", &json!({"machine": host.name(), "reason": reason}))
}

/// Runs without a `host_choice`. `json_type` raises on malformed JSON, so those rows are
/// selected too (and skipped when they fail to parse).
const NEEDS_UPGRADE: &str = "SELECT key, ctx FROM issues \
     WHERE CASE WHEN json_valid(ctx) THEN json_type(ctx, '$.host_choice') END IS NULL";

/// The runs that can be upgraded. A ctx that does not parse is left out (it keeps working
/// through `ctx.worker`): it would stay a candidate forever, so every open would lock for it.
fn needing_upgrade(c: &Connection) -> Result<Vec<(String, Ctx)>> {
    let rows: Vec<(String, String)> = c.prepare(NEEDS_UPGRADE)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows.into_iter().filter_map(|(key, raw)| Some((key, serde_json::from_str(&raw).ok()?))).collect())
}

/// Runs saved before hosts existed (no `host_choice` in ctx) get the machine they were on,
/// as an explicit choice, so new defaults never move them. Idempotent. Takes the write lock
/// only when a run needs it; a ctx that does not parse is left alone (it keeps working through
/// `ctx.worker`), so it can never make `db::open` fail.
pub fn upgrade_runs(c: &Connection) -> Result<usize> {
    if needing_upgrade(c)?.is_empty() {
        return Ok(0);
    }
    let tx = crate::flow::write_tx(c)?;
    let mut upgraded = 0;
    // read again under the lock: another process may have upgraded these meanwhile
    for (key, mut ctx) in needing_upgrade(&tx)? {
        let host = ctx.worker.clone().map_or(Host::Local, Host::Worker);
        set_host(&mut ctx, host.clone());
        ctx.host_choice = HostChoice::Explicit(host.clone());
        tx.execute("UPDATE issues SET ctx = ?2 WHERE key = ?1", params![key, serde_json::to_string(&ctx)?])?;
        placed_event(&tx, &key, &host, "upgrade")?;
        upgraded += 1;
    }
    tx.commit()?;
    Ok(upgraded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::Ctx;
    use serde_json::json;

    #[test]
    fn updating_waits_and_the_escalations_do_not() {
        let up: anyhow::Error = crate::worker::WorkerUpdating { worker: "w".into(), why: "updating dat to X, waiting for 1 job".into(), op: Some("o".into()) }.into();
        assert_eq!(wait_cause(&up), Some(("w".into(), "updating dat to X, waiting for 1 job".into())), "the name once, in the note's prefix");
        for e in [anyhow::Error::from(crate::worker::Unpaired { worker: "w".into() }), crate::worker::KeyMismatch { worker: "w".into(), direct: None }.into(),
                  crate::worker::Forbidden { worker: "w".into(), detail: "x".into() }.into()] {
            assert!(wait_cause(&e).is_none(), "{e}");
            assert!(crate::flow::probe_failed("w", e).downcast_ref::<HostUnavailable>().is_none(), "a probe passes escalations through");
        }
        let off = crate::flow::probe_failed("w", crate::worker::WorkerOffline { worker: "w".into(), why: "relay unreachable".into() }.into());
        assert!(off.downcast_ref::<HostUnavailable>().is_some_and(|u| u.why.contains("offline")));
        let upd = crate::flow::probe_failed("w", crate::worker::WorkerUpdating { worker: "w".into(), why: "updating dat to X".into(), op: None }.into());
        assert_eq!(upd.downcast_ref::<HostUnavailable>().map(|u| u.why.as_str()), Some("updating dat to X"), "`why` reads after \"worker w is\"");
        assert_eq!(upd.to_string(), "worker w is updating dat to X");
    }

    #[test]
    fn set_host_is_the_only_way_to_the_worker_field() {
        let mut ctx = Ctx::default();
        assert_eq!(serde_json::to_value(&ctx).unwrap()["host_choice"], "default");
        set_host(&mut ctx, Host::Worker("desk".into()));
        assert_eq!(ctx.worker.as_deref(), Some("desk"));
        assert_eq!(serde_json::to_value(&ctx).unwrap()["host"], json!({"worker": "desk"}));
        set_host(&mut ctx, Host::Local);
        assert_eq!(ctx.worker, None);
        assert_eq!(serde_json::to_value(&ctx).unwrap()["host"], "local");
        unset_host(&mut ctx);
        assert_eq!((ctx.host.clone(), ctx.worker.clone()), (None, None));
        assert_eq!(Host::parse("local"), Host::Local);
        assert_eq!(Host::parse("desk").name(), "desk");
        assert_eq!(HostChoice::from_on(None), HostChoice::Default);
        assert_eq!(HostChoice::from_on(Some("local")), HostChoice::Explicit(Host::Local));
        let explicit: HostChoice = serde_json::from_value(json!({"explicit": {"worker": "desk"}})).unwrap();
        assert_eq!(explicit, HostChoice::Explicit(Host::Worker("desk".into())));
    }

    #[test]
    fn old_runs_are_upgraded_once_to_an_explicit_host() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch(r#"
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('A-1', 'PLANNING', '{"worker":"desk","repo":"calc"}', 0, 0);
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('A-2', 'DONE', '{}', 0, 0);"#).unwrap();
        drop(conn);
        for _ in 0..2 {
            let conn = crate::db::open(&path).unwrap(); // the upgrade runs on open
            let ctx = |k: &str| -> Ctx {
                serde_json::from_str(&conn.query_row("SELECT ctx FROM issues WHERE key = ?1", [k], |r| r.get::<_, String>(0)).unwrap()).unwrap()
            };
            let desk = Host::Worker("desk".into());
            assert_eq!((ctx("A-1").host, ctx("A-1").host_choice), (Some(desk.clone()), HostChoice::Explicit(desk)));
            assert_eq!(ctx("A-1").repo.as_deref(), Some("calc"), "the rest of ctx is kept");
            assert_eq!((ctx("A-2").host, ctx("A-2").host_choice), (Some(Host::Local), HostChoice::Explicit(Host::Local)));
            let placed: u32 = conn.query_row(
                "SELECT COUNT(*) FROM events WHERE kind = 'placed' AND json_extract(json, '$.reason') = 'upgrade'", [], |r| r.get(0)).unwrap();
            assert_eq!(placed, 2, "once per run, not once per open");
        }
    }

    #[test]
    fn an_unparsable_ctx_does_not_break_open() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch(r#"
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('BAD-1', 'PLANNING', 'not json', 0, 0);
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('BAD-2', 'PLANNING', '{"worker":7}', 0, 0);
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('A-1', 'PLANNING', '{}', 0, 0);"#).unwrap();
        drop(conn);
        let conn = crate::db::open(&path).unwrap();
        let ctx: String = conn.query_row("SELECT ctx FROM issues WHERE key = 'A-1'", [], |r| r.get(0)).unwrap();
        assert!(ctx.contains("host_choice"), "the good run is still upgraded");
        let bad: String = conn.query_row("SELECT ctx FROM issues WHERE key = 'BAD-1'", [], |r| r.get(0)).unwrap();
        assert_eq!(bad, "not json");
        let placed: u32 = conn.query_row("SELECT COUNT(*) FROM events WHERE team_id IN ('BAD-1', 'BAD-2')", [], |r| r.get(0)).unwrap();
        assert_eq!(placed, 0, "a skipped run gets no placed event");
        let bad2: String = conn.query_row("SELECT ctx FROM issues WHERE key = 'BAD-2'", [], |r| r.get(0)).unwrap();
        assert_eq!(bad2, r#"{"worker":7}"#);
    }

    #[test]
    fn only_unparsable_runs_left_means_no_write_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch(r#"
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('BAD-1', 'PLANNING', 'not json', 0, 0);
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('BAD-2', 'PLANNING', '{"worker":7}', 0, 0);"#).unwrap();
        let other = crate::db::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn.busy_timeout(std::time::Duration::from_millis(0)).unwrap();
        assert_eq!(upgrade_runs(&conn).unwrap(), 0, "bad rows must not make later opens lock");
        other.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn nothing_to_upgrade_takes_no_write_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.db");
        let conn = crate::db::open(&path).unwrap();
        let other = crate::db::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap(); // holds the write lock
        conn.busy_timeout(std::time::Duration::from_millis(0)).unwrap();
        assert_eq!(upgrade_runs(&conn).unwrap(), 0);
        other.execute_batch("ROLLBACK").unwrap();
    }
}
