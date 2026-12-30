use super::*;

#[test]
fn commit_identity_needs_a_name_and_an_email() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("r");
    init_repo(&dir, "main");
    commit_identity(&dir).unwrap();
    // Empty overrides whatever this machine's global config holds.
    git(&dir, &["config", "user.email", ""]).unwrap();
    let err = format!("{:#}", commit_identity(&dir).unwrap_err());
    assert!(err.contains("user.email") && err.contains(&dir.display().to_string()), "{err}");
    git(&dir, &["config", "user.email", "test@example.invalid"]).unwrap();
    git(&dir, &["config", "user.name", ""]).unwrap();
    assert!(format!("{:#}", commit_identity(&dir).unwrap_err()).contains("user.name"));
}

#[test]
fn merge_base_uses_the_local_branch_then_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    init_repo(&origin, "main");
    std::fs::write(origin.join("f"), "1").unwrap();
    let base = commit_all(&origin, "base").unwrap().unwrap();
    // Local branch: the fork point, not main's tip.
    git(&origin, &["checkout", "-qb", "feature"]).unwrap();
    std::fs::write(origin.join("f"), "2").unwrap();
    commit_all(&origin, "feature").unwrap();
    git(&origin, &["checkout", "-q", "main"]).unwrap();
    std::fs::write(origin.join("g"), "3").unwrap();
    commit_all(&origin, "main moves on").unwrap();
    git(&origin, &["checkout", "-q", "feature"]).unwrap();
    assert_eq!(merge_base(&origin, "main").unwrap(), base);

    // A clone has only origin/main, no local main: fall back to it.
    let work = tmp.path().join("work");
    git(tmp.path(), &["clone", "-q", "-b", "feature", origin.to_str().unwrap(), work.to_str().unwrap()]).unwrap();
    assert!(git(&work, &["rev-parse", "--verify", "-q", "main"]).is_err());
    assert_eq!(merge_base(&work, "main").unwrap(), base);
}

#[test]
fn merge_base_errors_without_a_common_ancestor() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    init_repo(repo, "main");
    std::fs::write(repo.join("f"), "1").unwrap();
    commit_all(repo, "main").unwrap();
    git(repo, &["checkout", "-q", "--orphan", "unrelated"]).unwrap();
    std::fs::write(repo.join("f"), "2").unwrap();
    commit_all(repo, "unrelated").unwrap();
    assert!(merge_base(repo, "main").is_err());
    assert!(merge_base(repo, "no-such-branch").is_err());
}

#[test]
fn working_checkout_on_feature_branch_reports_remote_default() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "trunk"]).unwrap();
    git(&origin, &["config", "user.email", "test@example.invalid"]).unwrap();
    git(&origin, &["config", "user.name", "Test"]).unwrap();
    std::fs::write(origin.join("file"), "base").unwrap();
    commit_all(&origin, "base").unwrap();
    let work = tmp.path().join("work");
    git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), work.to_str().unwrap()]).unwrap();
    git(&work, &["remote", "set-head", "origin", "-d"]).unwrap();
    git(&work, &["checkout", "-qb", "my-feature"]).unwrap();
    assert_eq!(default_branch(&work).unwrap(), "trunk");
}

#[test]
fn diff_errors_carry_the_exit_code_and_stderr() {
    assert_eq!(diff_verdict(Some(0), "", "HEAD", "p").unwrap(), false);
    assert_eq!(diff_verdict(Some(1), "", "HEAD", "p").unwrap(), true);
    let e = diff_verdict(Some(128), "fatal: bad revision\n", "nope", "p").unwrap_err().to_string();
    assert_eq!(e, "git diff nope -- p failed (exit 128): fatal: bad revision");
}

#[test]
fn diffs_never_run_diff_drivers_an_agent_selects() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("r");
    init_repo(&repo, "main");
    let marker = tmp.path().join("ran");
    // Defined in the host user's config (here the repo's); the agent's `.gitattributes` picks it.
    let driver = format!("sh -c 'touch {}; cat \"$1\"' -", marker.display());
    git(&repo, &["config", "diff.evil.textconv", &driver]).unwrap();
    git(&repo, &["config", "diff.evil.command", &driver]).unwrap();
    std::fs::write(repo.join("f"), "1").unwrap();
    let base = commit_all(&repo, "base").unwrap().unwrap();
    std::fs::write(repo.join(".gitattributes"), "* diff=evil\n").unwrap();
    std::fs::write(repo.join("f"), "2").unwrap();
    commit_all(&repo, "agent").unwrap();
    assert!(diff(&repo, &base, false, None).unwrap().contains("+2"));
    diff(&repo, &base, true, None).unwrap();
    assert!(diff(&repo, &base, false, Some("r")).unwrap().contains("+++ b/r/"));
    diff_refs(&repo, &base, "HEAD").unwrap();
    changed_files(&repo, &base).unwrap();
    assert!(path_changed(&repo, &base, "f").unwrap());
    assert!(!marker.exists(), "a diff driver ran");
}

#[test]
fn managed_bare_checkout_discovers_default_branch_and_prepares_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "trunk"]).unwrap();
    git(&origin, &["config", "user.email", "test@example.invalid"]).unwrap();
    git(&origin, &["config", "user.name", "Test"]).unwrap();
    std::fs::write(origin.join("file"), "base").unwrap();
    commit_all(&origin, "base").unwrap();
    let source = tmp.path().join("managed.git");
    git(tmp.path(), &["clone", "--bare", origin.to_str().unwrap(), source.to_str().unwrap()]).unwrap();
    assert_eq!(default_branch(&source).unwrap(), "trunk");
    let wt = tmp.path().join("worktree");
    prepare(&source, &wt, "ticket-1", &default_branch(&source).unwrap()).unwrap();
    assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "base");

    // An open PR found later: the untouched worktree moves onto its branch.
    git(&origin, &["checkout", "-qb", "pr-branch"]).unwrap();
    std::fs::write(origin.join("file"), "pr").unwrap();
    commit_all(&origin, "pr").unwrap();
    std::fs::write(wt.join("stray"), "x").unwrap();
    restart(&wt, "ticket-1", "pr-branch").unwrap();
    assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "pr");
    assert!(!wt.join("stray").exists());
    assert_eq!(git(&wt, &["branch", "--show-current"]).unwrap(), "ticket-1");
}

#[test]
fn worktree_commit_and_reset() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    for args in [
        &["init", "-q", "-b", "master"][..],
        &["config", "user.email", "t@t"],
        &["config", "user.name", "t"],
    ] {
        git(&src, args).unwrap();
    }
    std::fs::write(src.join("a.txt"), "1").unwrap();
    git(&src, &["add", "."]).unwrap();
    git(&src, &["commit", "-qm", "init"]).unwrap();

    let wt = tmp.path().join("wt/PL-1");
    prepare(&src, &wt, "feature-PL-1", "master").unwrap();
    prepare(&src, &wt, "feature-PL-1", "master").unwrap(); // idempotent
    let base = head(&wt).unwrap();
    assert_eq!(commit_all(&wt, "nothing").unwrap(), None);

    std::fs::write(wt.join("b.txt"), "2").unwrap();
    let c = commit_all(&wt, "add b").unwrap().unwrap();
    assert_ne!(c, base);

    std::fs::write(wt.join("junk.txt"), "x").unwrap();
    std::fs::write(wt.join("b.txt"), "changed").unwrap();
    reset_to(&wt, &c).unwrap();
    assert!(!wt.join("junk.txt").exists());
    assert_eq!(std::fs::read_to_string(wt.join("b.txt")).unwrap(), "2");
}

#[test]
fn rebase_moves_the_run_onto_a_newer_base_and_aborts_on_conflict() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    init_repo(&src, "main");
    std::fs::write(src.join("a.txt"), "1").unwrap();
    commit_all(&src, "init").unwrap();
    let wt = tmp.path().join("wt/RB-1");
    prepare(&src, &wt, "dat-RB-1", "main").unwrap();
    let base = head(&wt).unwrap();
    std::fs::write(wt.join("b.txt"), "run").unwrap();
    commit_all(&wt, "run").unwrap();
    std::fs::write(wt.join("gate-output"), "untracked").unwrap();

    std::fs::write(src.join("c.txt"), "moved").unwrap();
    let onto = commit_all(&src, "main moved").unwrap().unwrap();
    assert!(rebase(&wt, &base, &onto).unwrap().is_empty());
    assert!(is_ancestor(&wt, &onto, &head(&wt).unwrap()));
    assert!(wt.join("b.txt").exists() && wt.join("c.txt").exists());

    std::fs::write(wt.join("a.txt"), "run").unwrap();
    let mine = commit_all(&wt, "run edits a").unwrap().unwrap();
    std::fs::write(src.join("a.txt"), "main").unwrap();
    let theirs = commit_all(&src, "main edits a").unwrap().unwrap();
    assert_eq!(rebase(&wt, &onto, &theirs).unwrap(), ["a.txt"]);
    assert_eq!(head(&wt).unwrap(), mine, "a conflict leaves the run as it was");
}

#[test]
fn context_tree_hash_and_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path();
    git(wt, &["init", "-q", "-b", "main"]).unwrap();
    git(wt, &["config", "user.email", "test@example.invalid"]).unwrap();
    git(wt, &["config", "user.name", "Test"]).unwrap();
    std::fs::create_dir_all(wt.join("_docker/app")).unwrap();
    std::fs::write(wt.join("_docker/app/Dockerfile"), "FROM alpine\n").unwrap();
    std::fs::write(wt.join("README"), "x").unwrap();
    commit_all(wt, "base").unwrap();
    let base = head(wt).unwrap();
    let tree = tree_hash(wt, "_docker/app").unwrap();
    assert_eq!(tree.len(), 40);
    std::fs::write(wt.join("README"), "y").unwrap();
    commit_all(wt, "docs").unwrap();
    assert!(!path_changed(wt, &base, "_docker/app").unwrap());
    assert_eq!(tree_hash(wt, "_docker/app").unwrap(), tree);
    std::fs::write(wt.join("_docker/app/Dockerfile"), "FROM alpine\nLABEL x=1\n").unwrap();
    assert!(path_dirty(wt, "_docker/app").unwrap());
    assert!(path_changed(wt, &base, "_docker/app").unwrap());
    commit_all(wt, "dockerfile").unwrap();
    assert!(!path_dirty(wt, "_docker/app").unwrap());
    assert_ne!(tree_hash(wt, "_docker/app").unwrap(), tree);
}

#[test]
fn start_run_branch_reuses_only_an_ancestor() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    crate::worker::testing::repo_with_commits(&src, 3);
    let at = |r: &str| git(&src, &["rev-parse", r]).unwrap();
    let (old, mid, top) = (at("master~2"), at("master~1"), at("master"));
    let wt = tmp.path().join("data/worktrees/peers/pr/K-1");
    let on = |wt: &Path| (git(wt, &["symbolic-ref", "--short", "HEAD"]).unwrap(), head(wt).unwrap());
    // New: made at the sha, the worktree on it.
    prepare_detached(&src, &wt, &mid).unwrap();
    start_run_branch(&wt, "feat/K-1", &mid).unwrap();
    assert_eq!(on(&wt), ("feat/K-1".into(), mid.clone()));
    // Existing and equal (a resumed switch, detached again by a refresh): reused.
    prepare_detached(&src, &wt, &mid).unwrap();
    start_run_branch(&wt, "feat/K-1", &mid).unwrap();
    assert_eq!(on(&wt), ("feat/K-1".into(), mid.clone()));
    // Existing and an ancestor (an earlier run of the key): moved up to the sha.
    prepare_detached(&src, &wt, &top).unwrap();
    start_run_branch(&wt, "feat/K-1", &top).unwrap();
    assert_eq!(on(&wt), ("feat/K-1".into(), top.clone()));
    // Existing and not an ancestor: refused, the branch left alone.
    prepare_detached(&src, &wt, &old).unwrap();
    let e = start_run_branch(&wt, "feat/K-1", &old).unwrap_err().to_string();
    assert_eq!(e, format!("branch feat/K-1 already exists in pr at {top}, not on this run's base {old}"));
    assert_eq!(at("feat/K-1"), top);
}

/// Ruling F20: only a name that resolves to nothing is "not found"; a failed fetch is an error.
#[test]
fn a_peer_branch_is_found_missing_or_unfetchable() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let head = crate::worker::testing::repo_with_commits(&src, 1);
    assert_eq!(branch_start(&src, "master").unwrap(), Some(head));
    assert_eq!(branch_start(&src, "nope").unwrap(), None);
    crate::worker::testing::git(&src, &["remote", "add", "origin", &tmp.path().join("gone").display().to_string()]);
    let e = branch_start(&src, "master").unwrap_err().to_string();
    assert!(e.starts_with("git fetch origin"), "{e}");
}
