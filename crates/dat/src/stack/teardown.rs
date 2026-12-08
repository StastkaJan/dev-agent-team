use super::*;

/// Teardown under the key lock (waits for a run using the box to finish its command). Unlike
/// `down`, a key with no box is not an error.
pub async fn teardown(root: &Path, key: &str) -> Result<()> {
    let _lock = lock_key(root, key).await?;
    teardown_locked(root, key).await
}

/// `dat stack down <key>`: waits for a run using the box to finish its command. A key with neither a container nor a box dir
/// is an error instead of a silent success. Returns the line to print.
pub async fn down(root: &Path, key: &str) -> Result<String> {
    check_key(key)?;
    // Unknown keys must not leave a lock file behind: look before locking, then recheck under it.
    let exists = || -> Result<bool> { Ok(list()?.iter().any(|b| b.key == key) || box_dir(root, key).exists()) };
    down_report(key, exists()?)?;
    let _lock = lock_key(root, key).await?;
    let line = down_report(key, exists()?)?;
    teardown_locked(root, key).await?;
    Ok(line)
}

pub(super) fn down_report(key: &str, existed: bool) -> Result<String> {
    anyhow::ensure!(existed, "no box {key}");
    Ok(format!("removed {key}"))
}

pub(super) fn worktree_unknown(key: &str) -> String {
    format!("teardown {key}: worktree unknown (no state.json, no /work mount), so it can't be verified; \
        remove data/boxes/{key} after checking the worktree yourself")
}

/// Inner stack down, box removed, then the worktree verified from the host (as the host user)
/// and fixed by a one-shot container if needed. Dirty after that is an error for the user.
/// Works from state.json when the container is already gone (a retry after a dirty Err).
/// Caller holds the key lock.
pub(super) async fn teardown_locked(root: &Path, key: &str) -> Result<()> {
    let dir = box_dir(root, key);
    // First: an unreadable state.json stops teardown before anything is removed.
    let state = read_state(&dir).with_context(|| format!("teardown {key}"))?;
    let info = list()?.into_iter().find(|b| b.key == key);
    if info.is_none() && !dir.exists() {
        return box_net_down(key);
    }
    let (uid, gid) = ids()?;
    let mut wt = state.as_ref().map(|s| s.wt.clone()).unwrap_or_default();
    // `proxy` boxes (either version) have a key; `open` and egress-era boxes have none.
    let mut proxy_key = state.as_ref().and_then(|s| s.proxy_key.clone()).unwrap_or_default();
    if let Some(info) = &info {
        if wt.is_empty() {
            wt = String::from_utf8_lossy(&docker(&["inspect", "-f", &mount_source_format("/work"), &box_name(key)])?.stdout).trim().to_string();
        }
        if proxy_key.is_empty() {
            proxy_key = info.proxy_key.clone();
        }
        let mut usable = info.running;
        if !info.running {
            let _ = docker(&["start", &box_name(key)]);
            for _ in 0..40 {
                if docker(&["exec", &box_name(key), "docker", "info"])?.status.success() { usable = true; break; }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        if usable {
            match in_box(key, RESET_SCRIPT, Duration::from_secs(300)).await {
                Ok((true, _)) => {}
                Ok((false, out)) => eprintln!("teardown {key}: reset failed: {}", scrub(root, key, out.trim())),
                Err(e) => eprintln!("teardown {key}: reset failed: {}", scrub(root, key, &format!("{e:#}"))),
            }
            let roots = sweep_roots(root, key)?;
            let _ = in_box(key, &sweep_script(uid, gid, &roots.iter().map(String::as_str).collect::<Vec<_>>()), Duration::from_secs(300)).await;
        } else {
            eprintln!("teardown {key}: box could not be started, removing it without a sweep");
        }
        // Remove first: after this no box process can still write into the worktree.
        let out = docker(&["rm", "-f", &box_name(key)])?;
        anyhow::ensure!(out.status.success(), "docker rm {}: {}", box_name(key), String::from_utf8_lossy(&out.stderr).trim());
    }
    box_net_down(key)?;
    anyhow::ensure!(!wt.is_empty(), "{}", worktree_unknown(key));
    let peers = state.map(|s| s.peers).unwrap_or_default();
    verify_worktrees(root, key, &dir, &wt, &peers, uid, gid).await?;
    // The key is a file name; dat-proxy itself only accepts these characters.
    if !proxy_key.is_empty() && proxy_key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        let _ = std::fs::remove_file(allowlist_path(root, &proxy_key));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// The primary's worktree, then each peer's `state.json` recorded, each with its placeholders.
pub(super) async fn verify_worktrees(root: &Path, key: &str, dir: &Path, wt: &str, peers: &[StatePeer], uid: u32, gid: u32) -> Result<()> {
    verify_worktree(root, key, wt, &dir.join("placeholders.json"), uid, gid).await?;
    for p in peers {
        verify_worktree(root, key, &p.wt, &dir.join(format!("placeholders-{}.json", p.repo)), uid, gid).await
            .with_context(|| format!("peer {}", p.repo))?;
    }
    Ok(())
}

/// The host's check of a worktree once nothing can write to it: Docker's empty root-owned
/// `files:` mount points are dropped first (they would be flagged), then root-owned or setuid
/// files are fixed by a one-shot container. Dirty after that is an error for the user.
async fn verify_worktree(root: &Path, key: &str, wt: &str, placeholders: &Path, uid: u32, gid: u32) -> Result<()> {
    if let Ok(list) = std::fs::read_to_string(placeholders) {
        let rels: Vec<String> = serde_json::from_str(&list).unwrap_or_default();
        remove_placeholders(Path::new(wt), &rels);
    }
    // A vanished worktree is clean; mounting it would make dockerd create a root-owned dir.
    if Path::new(wt).exists() {
        let mut dirty = host_dirty(Path::new(wt), uid)?;
        if dirty.is_some() {
            let fixer = format!("dat-fix-{key}");
            let _ = docker(&["rm", "-f", &fixer]); // a fixer left by a killed teardown
            let fix = fixer_args(key, wt, uid, gid);
            let (ok, text) = docker_async(&fix, Duration::from_secs(600)).await?;
            if !ok {
                eprintln!("teardown {key}: fixer failed: {}", scrub(root, key, text.trim()));
                let _ = docker(&["rm", "-f", &fixer]);
            }
            dirty = host_dirty(Path::new(wt), uid)?;
        }
        if let Some(bad) = dirty {
            bail!("worktree {wt} still has root-owned or setuid files after teardown of {key}: {}", scrub(root, key, &bad));
        }
    }
    Ok(())
}

/// Reaper retry delay after `failures` consecutive failed teardowns: 1, 2, 4 … minutes, at most 30.
pub fn backoff_secs(failures: u32) -> u64 {
    (60u64 << failures.saturating_sub(1).min(5)).min(1800)
}

/// data/boxes/<key>/next_try: "<unix secs> <consecutive failures>".
fn read_next_try(root: &Path, key: &str) -> Option<(u64, u32)> {
    let s = std::fs::read_to_string(box_dir(root, key).join("next_try")).ok()?;
    let mut f = s.split_whitespace();
    Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
}

/// False while a failed teardown of `key` backs off. A successful teardown removes the box dir,
/// which resets it.
pub(super) fn reap_due(root: &Path, key: &str, now: u64) -> bool {
    read_next_try(root, key).is_none_or(|(at, _)| now >= at)
}

/// Keeps the last teardown error in data/boxes/<key>/last_error and schedules the next try;
/// true if the error differs from the previous one (one event per distinct failure).
pub(super) fn note_failure(root: &Path, key: &str, err: &str, now: u64) -> bool {
    let dir = box_dir(root, key);
    let _ = std::fs::create_dir_all(&dir);
    let failures = read_next_try(root, key).map_or(0, |(_, n)| n).saturating_add(1);
    let _ = std::fs::write(dir.join("next_try"), format!("{} {failures}", now + backoff_secs(failures)));
    let p = dir.join("last_error");
    if std::fs::read_to_string(&p).is_ok_and(|s| s == err) { return false; }
    let _ = std::fs::write(&p, err);
    true
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A reaper teardown that failed: (key, error, error text changed since the last attempt).
pub type ReapFailure = (String, String, bool);

/// The teardown loop of `reap`: tries every candidate and carries on past failures. `teardown`
/// runs with the key lock held.
pub(super) async fn reap_with<F, Fut>(root: &Path, boxes: &[BoxInfo], keep: impl Fn(&str) -> bool, now: u64, teardown: F) -> (Vec<String>, Vec<ReapFailure>)
where F: Fn(String) -> Fut, Fut: std::future::Future<Output = Result<()>> {
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    let mut candidates: Vec<String> = boxes.iter().filter(|b| b.managed && !keep(&b.key)).map(|b| b.key.clone()).collect();
    if let Ok(entries) = std::fs::read_dir(root.join("data/boxes")) {
        for e in entries.flatten() {
            let key = e.file_name().to_string_lossy().into_owned();
            if key.starts_with('.') || key.ends_with(".lock") || !e.path().is_dir() || boxes.iter().any(|b| b.key == key) { continue; }
            match read_state(&e.path()) {
                Ok(s) => if s.is_some_and(|s| s.managed) && !keep(&key) { candidates.push(key); },
                // Kept: teardown would refuse it too.
                Err(e) => eprintln!("reaper: leaving data/boxes/{key}: {e:#}"),
            }
        }
    }
    for key in candidates {
        if !reap_due(root, &key, now) { continue; } // backing off after failures
        let result = match try_lock_key(root, &key) {
            Ok(None) => continue, // in use by a run right now
            Ok(Some(_lock)) => teardown(key.clone()).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => removed.push(key),
            Err(e) => {
                let err = format!("{e:#}");
                let changed = note_failure(root, &key, &err, now);
                failed.push((key, err, changed));
            }
        }
    }
    (removed, failed)
}

/// Removes every managed box whose run no longer needs one (`keep` says which runs do).
/// Also finishes teardowns that removed the container but left the box dir (worktree was dirty),
/// and removes box networks, egress containers and box allowlists nothing owns any more.
/// Skips boxes a run holds the lock for. `owned_only` (a worker daemon): only boxes this root
/// made, and no orphan passes, since a laptop on the same Docker owns the rest.
pub async fn reap(root: &Path, keep: impl Fn(&str) -> bool, owned_only: bool) -> Result<(Vec<String>, Vec<ReapFailure>)> {
    let listed = list()?;
    // Never another root's (one Docker, several roots); unlabelled ones as before.
    let boxes: Vec<BoxInfo> = listed.iter()
        .filter(|b| crate::runner::root_match_columns(root, &b.root) != crate::runner::RootMatch::Theirs)
        .filter(|b| !owned_only || box_dir(root, &b.key).exists()).cloned().collect();
    let (removed, mut failed) = reap_with(root, &boxes, &keep, unix_now(), |key| async move { teardown_locked(root, &key).await }).await;
    if owned_only {
        return Ok((removed, failed));
    }
    let cols = crate::runner::PS_ROOT_COLUMNS;
    let nets = docker(&["network", "ls", "--filter", "label=dat.box", "--format", &format!("{{{{.Label \"dat.box\"}}}}\t{cols}")])?;
    let egress = docker(&["ps", "-a", "--filter", "label=dat.egress", "--format", &format!("{{{{.Label \"dat.egress\"}}}}\t{cols}")])?;
    let labelled: Vec<(String, RootMatch)> = [nets, egress].iter()
        .flat_map(|o| String::from_utf8_lossy(&o.stdout).lines().map(|l| {
            let (key, rest) = l.split_once('\t').unwrap_or((l, ""));
            (key.trim().to_string(), crate::runner::root_match_columns(root, rest))
        }).collect::<Vec<_>>())
        .collect();
    for key in orphan_keys(labelled, &listed, |k| box_dir(root, k).exists(), &keep) {
        if let Ok(Some(_lock)) = try_lock_key(root, &key) {
            if !box_dir(root, &key).exists() && !list()?.iter().any(|b| b.key == key) {
                if let Err(e) = box_net_down(&key) { failed.push((key.clone(), format!("{e:#}"), false)); }
            }
        }
    }
    reap_allowlists(root)?;
    Ok((removed, failed))
}

/// Keys with a box network or egress container but no box, no box dir, and not kept: a kept key
/// may be a box being created, whose network exists before its container. Never another root's
/// (one Docker, several roots: it may be creating that box right now); unlabelled ones as before.
pub(super) fn orphan_keys(labelled: Vec<(String, RootMatch)>, boxes: &[BoxInfo], has_dir: impl Fn(&str) -> bool, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let mut labelled: Vec<String> = labelled.into_iter().filter(|(_, m)| *m != RootMatch::Theirs).map(|(k, _)| k).collect();
    labelled.retain(|k| !k.is_empty());
    labelled.sort();
    labelled.dedup();
    labelled.retain(|k| !boxes.iter().any(|b| &b.key == k) && !has_dir(k) && !keep(k));
    labelled
}

/// Removes this root's `proxy` box allowlists no box claims (a teardown killed midway). File
/// names are read before the live keys: a box writes state.json before its allowlist, so a new
/// box's file is always claimed. Only this root's box dirs are read, so another root's files
/// (one proxy dir, several roots) are left alone by their name.
fn reap_allowlists(root: &Path) -> Result<()> {
    reap_allowlists_with(root, list)
}

/// `reap_allowlists` with the live boxes from `boxes`. A box dir whose state.json can't be
/// read may claim any file: then nothing is removed this round.
pub(super) fn reap_allowlists_with(root: &Path, boxes: impl FnOnce() -> Result<Vec<BoxInfo>>) -> Result<()> {
    let own = own_proxy_prefix(root)?;
    let Ok(entries) = std::fs::read_dir(root.join("data/proxy/allow")) else { return Ok(()) };
    let files: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let mut live: Vec<String> = boxes()?.into_iter().map(|b| b.proxy_key).collect();
    if let Ok(dirs) = std::fs::read_dir(root.join("data/boxes")) {
        for d in dirs.flatten() {
            // Flock files (`K.lock`, `.admit.lock`) sit beside the box dirs; only dirs are boxes.
            if !d.file_type().is_ok_and(|t| t.is_dir()) { continue; }
            match read_state(&d.path()) {
                Ok(s) => live.extend(s.and_then(|s| s.proxy_key)),
                Err(e) => {
                    eprintln!("reaper: keeping every box allowlist: {e:#}");
                    return Ok(());
                }
            }
        }
    }
    for f in orphan_allowlists(&files, &live, &own) {
        let _ = std::fs::remove_file(allowlist_path(root, &f));
    }
    Ok(())
}
