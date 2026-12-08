use super::*;

/// Put an issue in front of the team: new → DETECTED; finished → fresh run.
/// Active issues are left alone.
pub fn enqueue(c: &Connection, issue: &Issue, via: &str) -> Result<()> {
    enqueue_with_package(c, issue, via, None, None, &HostChoice::Default, None)
}

pub fn enqueue_with_package(c: &Connection, issue: &Issue, via: &str, package: Option<crate::packages::Selection>,
    instructions: Option<String>, choice: &HostChoice, peers: Option<Vec<crate::peers::PeerArg>>) -> Result<()> {
    let row: Option<(String, Option<String>)> =
        c.query_row("SELECT state, ctx FROM issues WHERE key = ?1", [&issue.key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    match row.as_ref().map(|(s, _)| s.as_str()) {
        Some("DONE") | None => {
            // The new ctx forgets the old run's peer branches; one left behind would stop this
            // run's switch (its base moved past it). Failing to drop one doesn't stop the run:
            // the switch then says which branch is in the way.
            let old: Option<Ctx> = row.and_then(|(_, j)| j).and_then(|j| serde_json::from_str(&j).ok());
            match old.map_or(Ok(vec![]), |o| drop_safe_peer_branches(&o.peers)) {
                Ok(kept) => for (repo, branch) in kept {
                    db::event(c, Some(&issue.key), None, "peer_branch_kept", &json!({"repo": repo, "branch": branch}))?;
                },
                Err(e) => eprintln!("{}: dropping the last run's peer branches: {e:#}", issue.key),
            }
            c.execute("DELETE FROM stop_requests WHERE key=?1", [&issue.key])?;
            c.execute("DELETE FROM move_requests WHERE key=?1", [&issue.key])?;
            let mut ctx = Ctx { issue: Some(issue.clone()), package, instructions, ..Default::default() };
            // None: the refiner chooses. Some(v): fixed by the starter (empty = --no-peers).
            ctx.peers = peers.as_deref().map(crate::peers::from_args).unwrap_or_default();
            ctx.peers_fixed = peers.is_some();
            crate::host::choose(&mut ctx, choice);
            c.execute(
                "INSERT INTO issues (key, state, content_hash, ctx, created_at, updated_at)
                 VALUES (?1, 'DETECTED', ?2, ?3, ?4, ?4)
                 ON CONFLICT(key) DO UPDATE SET state='DETECTED', prev_state=NULL, content_hash=?2,
                   ctx=?3, updated_at=?4",
                params![issue.key, issue.content_hash(), serde_json::to_string(&ctx)?, db::now()],
            )?;
            db::event(c, Some(&issue.key), None, "detected", &json!({"summary": issue.summary, "via": via}))?;
            if let HostChoice::Explicit(h) = choice {
                crate::host::placed_event(c, &issue.key, h, "--on")?;
            }
            Ok(())
        }
        Some(s) => bail!("{} is already with the team ({s})", issue.key),
    }
}

/// `dat start --route`: the new run `key` takes `route` instead of its package's path (ADR 0022).
/// Called in `start_run`'s transaction, right after the enqueue; the caller checked it is allowed.
pub fn force_route(c: &Connection, key: &str, route: Route) -> Result<()> {
    let raw: String = c.query_row("SELECT ctx FROM issues WHERE key = ?1", [key], |r| r.get(0))?;
    let mut ctx: Ctx = serde_json::from_str(&raw)?;
    ctx.route = Some(route);
    c.execute("UPDATE issues SET ctx = ?2 WHERE key = ?1", params![key, serde_json::to_string(&ctx)?])?;
    db::event(c, Some(key), None, "route", &json!({"route": route, "by": "member"}))
}

/// Every new run goes into the queue through here (spec §3.3 step 1), under the settings lock
/// (the one `dat worker rm` saves under) and in one IMMEDIATE transaction, so `dat serve` never
/// sees a run without its host choice, and a concurrent writer makes us wait (busy_timeout)
/// instead of failing a read-to-write upgrade with SQLITE_BUSY. An explicit worker is checked
/// against a fresh profile read; `enqueue` returns the run key.
pub fn start_run(root: &Path, profile_name: &str, c: &Connection, choice: &HostChoice,
    enqueue: impl FnOnce(&Connection) -> Result<String>) -> Result<String> {
    let lock = crate::settings::settings_lock(root)?;
    start_run_locked(&lock, root, profile_name, c, choice, enqueue)
}

/// `start_run` for a caller that took the settings lock (`lock`) already: one that reaches
/// `c` through `App::db` takes the lock first. The order is always the settings lock, then
/// `App::db`, or a step placing a worker and a polled start deadlock.
pub fn start_run_locked(lock: &std::fs::File, root: &Path, profile_name: &str, c: &Connection, choice: &HostChoice,
    enqueue: impl FnOnce(&Connection) -> Result<String>) -> Result<String> {
    let _ = lock;
    let worker = match choice {
        HostChoice::Explicit(Host::Worker(w)) => Some(w.as_str()),
        _ => None,
    };
    if let Some(w) = worker {
        check_worker(&profile::load(root, profile_name)?, w)?;
    }
    let tx = write_tx(c)?;
    let key = enqueue(&tx)?;
    if let Some(w) = worker {
        check_run_key(&key, w)?;
    }
    tx.commit()?;
    Ok(key)
}
