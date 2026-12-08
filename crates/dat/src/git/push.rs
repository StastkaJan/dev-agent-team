use super::*;

/// `remote` differs from `branch` when continuing someone's existing PR branch. `expected`:
/// see `leased_push`. Returns the commit pushed.
pub fn push(wt: &Path, branch: &str, remote: &str, expected: Option<&str>) -> Result<String> {
    leased_push(wt, branch, remote, expected, &["-u"])
}

/// Pushes `local` to origin's `remote` branch, expecting it to hold `expected`: what the run
/// itself knows (the PR tip it built on, then its own last push), never a tracking ref a
/// background fetch may have moved past someone else's commit. `None`: the branch must not
/// exist. A branch the run expects but that is gone on the remote (deleted on merge) is pushed
/// as new: nothing is there to overwrite. Returns the commit pushed.
fn leased_push(repo: &Path, local: &str, remote: &str, expected: Option<&str>, extra: &[&str]) -> Result<String> {
    if let Some(e) = expected { ensure!(valid_sha(e), "push lease {e:?} is not a commit id"); }
    let sha = git(repo, &["rev-parse", "--verify", "-q", &format!("{local}^{{commit}}")])?;
    let attempt = |lease: &str| -> Result<String> {
        let lease = format!("--force-with-lease=refs/heads/{remote}:{lease}");
        let mut args = vec!["push", "-q", lease.as_str()];
        args.extend_from_slice(extra);
        let spec = format!("{local}:refs/heads/{remote}");
        args.extend(["origin", spec.as_str()]);
        git(repo, &args)
    };
    let e = match attempt(expected.unwrap_or_default()) {
        Ok(_) => return Ok(sha),
        Err(e) => e,
    };
    let Some(expected) = expected else { return Err(e) };
    // Git's own reason stays unless the branch really holds something else (Grill round 2, item 6).
    match remote_branch_tip(repo, remote) {
        Ok(None) => attempt("").map(|_| sha),
        Ok(Some(tip)) if tip != expected => Err(e.context(format!("push to {remote}: the branch moved on the remote since this run built on it (stale info)"))),
        _ => Err(e),
    }
}

/// What origin's branch `remote` holds now; `None` when there is no such branch.
pub fn remote_branch_tip(repo: &Path, remote: &str) -> Result<Option<String>> {
    let out = git(repo, &["ls-remote", "origin", &format!("refs/heads/{remote}")])?;
    let tip = out.lines().find_map(|l| l.split_once('\t').filter(|(_, r)| *r == format!("refs/heads/{remote}")).map(|(s, _)| s.to_string()));
    if let Some(t) = &tip { ensure!(valid_sha(t), "ls-remote: {t:?} is not a commit id"); }
    Ok(tip)
}

/// Pushes a laptop ref (a worker run's `refs/dat/run/<key>`) to origin's `remote` branch.
pub fn push_ref(source: &Path, local_ref: &str, remote: &str, expected: Option<&str>) -> Result<String> {
    check_own_ref(local_ref)?;
    check_branch(remote)?;
    leased_push(source, local_ref, remote, expected, &[])
}
