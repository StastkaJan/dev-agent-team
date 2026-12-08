use super::*;

#[test]
fn a_fetched_run_ref_is_pushed_to_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin.git");
    git(tmp.path(), &["init", "-q", "--bare", origin.to_str().unwrap()]).unwrap();
    let work = tmp.path().join("work");
    init_repo(&work, "main");
    std::fs::write(work.join("f"), "1").unwrap();
    let c = commit_all(&work, "one").unwrap().unwrap();
    git(&work, &["remote", "add", "origin", origin.to_str().unwrap()]).unwrap();
    git(&work, &["push", "-q", "origin", "main"]).unwrap();
    assert_eq!(fresh_start(&work, "main").unwrap(), c, "the commit origin's main points at");
    update_ref(&work, "refs/dat/run/K-1", &c).unwrap();
    push_ref(&work, "refs/dat/run/K-1", "dat-K-1", None).unwrap();
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/dat-K-1"]).unwrap(), c);
    assert_eq!(config_get(&work, "user.name").as_deref(), Some("Test"));
    assert_eq!(config_get(&work, "no.such-key"), None);
    // Names that could pass for options never reach git.
    assert!(push_ref(&work, "refs/dat/run/K-1", "-x", None).is_err());
    assert!(push_ref(&work, "--force", "dat-K-1", None).is_err());
    assert!(push_ref(&work, "refs/dat/run/K-1", "dat-K-1", Some("--force")).is_err(), "a lease is a commit id");
    assert!(fresh_start(&work, "-x").is_err());
}

/// A bare origin, a contributor's clone pushing `main` and `feature/x`, and dat's bare clone
/// (no `remote.origin.fetch`; branches fetched by explicit refspec, as `fetch_all` does) with
/// a worktree on branch `dat-K-1` at `feature/x`.
fn push_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin.git");
    git(tmp.path(), &["init", "-q", "--bare", origin.to_str().unwrap()]).unwrap();
    let other = tmp.path().join("other");
    init_repo(&other, "main");
    std::fs::write(other.join("f"), "1").unwrap();
    commit_all(&other, "one").unwrap();
    git(&other, &["remote", "add", "origin", origin.to_str().unwrap()]).unwrap();
    git(&other, &["push", "-q", "origin", "main:main", "main:feature/x"]).unwrap();
    let clone = tmp.path().join("clone.git");
    git(tmp.path(), &["clone", "-q", "--bare", origin.to_str().unwrap(), clone.to_str().unwrap()]).unwrap();
    assert!(config_get(&clone, "remote.origin.fetch").is_none());
    git(&clone, &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"]).unwrap();
    let wt = tmp.path().join("wt");
    git(&clone, &["worktree", "add", "-q", "-b", "dat-K-1", wt.to_str().unwrap(), "refs/remotes/origin/feature/x"]).unwrap();
    git(&wt, &["config", "user.name", "Test"]).unwrap();
    git(&wt, &["config", "user.email", "t@example.com"]).unwrap();
    (tmp, origin, other, clone, wt)
}

/// Someone else's commit on `feature/x`, on top of what the branch holds now.
fn push_theirs(other: &Path) -> String {
    git(other, &["fetch", "-q", "origin", "feature/x"]).unwrap();
    git(other, &["checkout", "-q", "-B", "x", "FETCH_HEAD"]).unwrap();
    std::fs::write(other.join("g"), "theirs").unwrap();
    let c = commit_all(other, "theirs").unwrap().unwrap();
    git(other, &["push", "-q", "origin", "x:feature/x"]).unwrap();
    c
}

/// The lease is the tip the run built on, then its own last push: never the shared
/// tracking ref (Grill round 1, A).
#[test]
fn a_run_pushes_onto_an_existing_pr_branch_from_a_bare_clone() {
    let (_t, origin, other, _clone, wt) = push_fixture();
    let mut tip = git(&wt, &["rev-parse", "HEAD"]).unwrap();
    for n in ["2", "3"] {
        std::fs::write(wt.join("f"), n).unwrap();
        let c = commit_all(&wt, n).unwrap().unwrap();
        tip = push(&wt, "dat-K-1", "feature/x", Some(&tip)).unwrap();
        assert_eq!(tip, c);
        assert_eq!(git(&origin, &["rev-parse", "refs/heads/feature/x"]).unwrap(), c, "push {n}");
    }
    // Someone pushes to the branch and dat hasn't fetched since: the lease refuses to clobber it.
    let theirs = push_theirs(&other);
    std::fs::write(wt.join("f"), "4").unwrap();
    commit_all(&wt, "4").unwrap();
    assert!(push(&wt, "dat-K-1", "feature/x", Some(&tip)).unwrap_err().to_string().contains("stale info"));
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/feature/x"]).unwrap(), theirs);
}

/// Grill round 1, A: a background `fetch_all` between the run's rebase and its push moves
/// `refs/remotes/origin/feature/x` to someone else's commit. The push still expects the tip
/// the run built on, so it fails instead of force-pushing over their commit.
#[test]
fn a_fetch_before_the_push_does_not_renew_the_lease() {
    let (_t, origin, other, clone, wt) = push_fixture();
    let start = git(&wt, &["rev-parse", "HEAD"]).unwrap();
    std::fs::write(wt.join("f"), "ours").unwrap();
    commit_all(&wt, "ours").unwrap();
    let theirs = push_theirs(&other);
    git(&clone, &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"]).unwrap();
    assert_eq!(git(&clone, &["rev-parse", "refs/remotes/origin/feature/x"]).unwrap(), theirs, "the discovery fetch moved it");
    assert!(push(&wt, "dat-K-1", "feature/x", Some(&start)).unwrap_err().to_string().contains("stale info"));
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/feature/x"]).unwrap(), theirs, "their commit stays");
    assert!(push_ref(&clone, "refs/heads/dat-K-1", "feature/x", Some(&start)).is_err(), "the worker path too");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/feature/x"]).unwrap(), theirs);
}

/// A new branch must not exist yet; one deleted on the remote (merged with "delete source
/// branch") doesn't wedge a run, even with a stale tracking ref (Grill round 1, B).
#[test]
fn new_and_deleted_branches() {
    let (_t, origin, other, clone, wt) = push_fixture();
    git(&other, &["push", "-q", "origin", "main:dat-K-2"]).unwrap();
    std::fs::write(wt.join("f"), "run").unwrap();
    commit_all(&wt, "run").unwrap();
    assert!(push(&wt, "dat-K-1", "dat-K-2", None).is_err(), "a branch dat never saw must not exist yet");
    let first = push(&wt, "dat-K-1", "dat-K-3", None).unwrap();
    git(&clone, &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"]).unwrap();
    git(&other, &["push", "-q", "origin", ":dat-K-3"]).unwrap();
    assert!(git(&clone, &["rev-parse", "-q", "--verify", "refs/remotes/origin/dat-K-3"]).is_ok(), "the tracking ref is stale");
    std::fs::write(wt.join("f"), "again").unwrap();
    let c = commit_all(&wt, "again").unwrap().unwrap();
    assert_eq!(push(&wt, "dat-K-1", "dat-K-3", Some(&first)).unwrap(), c, "the run's lease names a branch that is gone");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/dat-K-3"]).unwrap(), c);
    // A fresh run of the same key (no lease) after the branch went: must not exist, and it doesn't.
    git(&other, &["push", "-q", "origin", ":dat-K-3"]).unwrap();
    assert_eq!(push(&wt, "dat-K-1", "dat-K-3", None).unwrap(), c);
}

/// Grill round 2, item 5: after a crash that lost the run's record of a push, the retry
/// re-squashes into another commit; the remote tip (the commit it pushed) is found and leased
/// against, so the run's own push doesn't wedge it.
#[test]
fn a_run_recovers_its_own_unrecorded_push() {
    let (_t, origin, _other, _clone, wt) = push_fixture();
    std::fs::write(wt.join("f"), "ours").unwrap();
    let c = commit_all(&wt, "ours").unwrap().unwrap();
    assert_eq!(push(&wt, "dat-K-1", "dat-K-1", None).unwrap(), c);
    // The crash: the run still thinks the branch must not exist. The retry squashes again.
    git(&wt, &["-c", "user.name=T", "-c", "user.email=t@t", "commit", "-q", "--amend", "--no-edit", "--date=2001-01-01T00:00:00"]).unwrap();
    let d = head(&wt).unwrap();
    assert_ne!(c, d);
    assert!(push(&wt, "dat-K-1", "dat-K-1", None).is_err(), "the stale lease refuses");
    assert_eq!(remote_branch_tip(&wt, "dat-K-1").unwrap().as_deref(), Some(c.as_str()));
    assert_eq!(remote_branch_tip(&wt, "dat-K-9").unwrap(), None);
    assert_eq!(push(&wt, "dat-K-1", "dat-K-1", Some(&c)).unwrap(), d);
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/dat-K-1"]).unwrap(), d);
}

/// Grill round 2, item 6: a leased push refused for another reason (a hook, a permission)
/// keeps git's own error; "moved" only when the remote tip differs from the lease.
#[test]
fn a_refused_push_keeps_gits_reason() {
    let (_t, origin, _other, _clone, wt) = push_fixture();
    let tip = git(&wt, &["rev-parse", "HEAD"]).unwrap();
    let hook = origin.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho protected branch, ask an admin >&2\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(wt.join("f"), "ours").unwrap();
    commit_all(&wt, "ours").unwrap();
    let e = format!("{:#}", push(&wt, "dat-K-1", "feature/x", Some(&tip)).unwrap_err());
    assert!(e.contains("protected branch") && !e.contains("moved"), "{e}");
    let e = format!("{:#}", push(&wt, "dat-K-1", "feature/x", Some(&"e".repeat(40))).unwrap_err());
    assert!(e.contains("moved"), "{e}");
}
