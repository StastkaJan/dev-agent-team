use super::*;

fn pr_origin(tmp: &Path) -> (PathBuf, String) {
    let origin = tmp.join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]).unwrap();
    git(&origin, &["config", "user.email", "test@example.invalid"]).unwrap();
    git(&origin, &["config", "user.name", "Test"]).unwrap();
    std::fs::write(origin.join("file"), "base").unwrap();
    let base = commit_all(&origin, "base").unwrap().unwrap();
    (origin, base)
}

fn push_pr(origin: &Path, content: &str) -> String {
    git(origin, &["checkout", "-qB", "fork-branch"]).unwrap();
    std::fs::write(origin.join("file"), content).unwrap();
    let head = commit_all(origin, content).unwrap().unwrap();
    git(origin, &["update-ref", "refs/pull/7/head", &head]).unwrap();
    git(origin, &["checkout", "-q", "main"]).unwrap();
    head
}

#[test]
fn fetch_pr_pins_each_generation_apart() {
    let tmp = tempfile::tempdir().unwrap();
    let (origin, base) = pr_origin(tmp.path());
    let h1 = push_pr(&origin, "one");
    let source = tmp.path().join("clone");
    git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), source.to_str().unwrap()]).unwrap();
    let p1 = fetch_pr(&source, "repo-pr7", 1, "refs/pull/7/head", "main", None).unwrap();
    assert_eq!((p1.head.as_str(), p1.merge_base.as_str(), p1.since.as_deref()), (h1.as_str(), base.as_str(), None));
    // Force-pushed: generation 2 has the new head, generation 1 keeps the old one.
    git(&origin, &["branch", "-qD", "fork-branch"]).unwrap();
    let h2 = push_pr(&origin, "rewritten");
    let p2 = fetch_pr(&source, "repo-pr7", 2, "refs/pull/7/head", "main", Some(&h1)).unwrap();
    assert_eq!(p2.head, h2);
    assert_eq!(p2.since, None, "the old head is no ancestor after a force-push");
    assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/1/head").unwrap(), h1);
    assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/2/head").unwrap(), h2);
    // A plain push on top: `since` is pinned too.
    git(&origin, &["checkout", "-q", "fork-branch"]).unwrap();
    std::fs::write(origin.join("file2"), "more").unwrap();
    let h3 = commit_all(&origin, "more").unwrap().unwrap();
    git(&origin, &["update-ref", "refs/pull/7/head", &h3]).unwrap();
    git(&origin, &["checkout", "-q", "main"]).unwrap();
    let p3 = fetch_pr(&source, "repo-pr7", 3, "refs/pull/7/head", "main", Some(&h2)).unwrap();
    assert_eq!(p3.since.as_deref(), Some(h2.as_str()));
    assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/3/since").unwrap(), h2);
    drop_review_refs(&source, "repo-pr7", 3).unwrap();
    assert!(rev_parse(&source, "refs/dat/repo-pr7/1/head").is_err() && rev_parse(&source, "refs/dat/repo-pr7/2/base").is_err());
    assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/3/head").unwrap(), h3);
}

#[test]
fn fetch_pr_works_without_an_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, base) = pr_origin(tmp.path());
    let head = push_pr(&repo, "one");
    let p = fetch_pr(&repo, "calc-pr1", 1, "fork-branch", "main", None).unwrap();
    assert_eq!((p.head, p.merge_base), (head.clone(), base));
    assert_eq!(rev_parse(&repo, "refs/dat/calc-pr1/1/head").unwrap(), head);
}

#[test]
fn a_detached_prepare_moves_an_existing_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, base) = pr_origin(tmp.path());
    let head = push_pr(&repo, "one");
    let wt = tmp.path().join("data/worktrees/calc-pr1");
    prepare_detached(&repo, &wt, &base).unwrap();
    assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "base");
    std::fs::write(wt.join("stray"), "x").unwrap();
    std::fs::write(wt.join("file"), "dirty").unwrap();
    prepare_detached(&repo, &wt, &head).unwrap();
    assert_eq!(head_of(&wt), head);
    assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "one");
    assert!(!wt.join("stray").exists());
    assert!(prepare_detached(&repo, &wt, "main").is_err(), "a commit id, never a branch to fetch");
}

#[test]
fn review_refs_refuse_keys_that_are_no_single_name() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, _) = pr_origin(tmp.path());
    push_pr(&repo, "one");
    for key in ["a/7", "..", "-x", ""] {
        assert!(fetch_pr(&repo, key, 1, "fork-branch", "main", None).is_err(), "{key:?}");
        assert!(drop_review_refs(&repo, key, 9).is_err(), "{key:?}");
    }
}

#[test]
fn dropping_review_refs_keeps_other_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, base) = pr_origin(tmp.path());
    for name in ["refs/dat/a/1/head", "refs/dat/a/head", "refs/dat/a-b/1/head", "refs/dat/ab/1/head", "refs/dat/ab/head"] {
        update_ref(&repo, name, &base).unwrap();
    }
    drop_review_refs(&repo, "a", 5).unwrap();
    assert!(rev_parse(&repo, "refs/dat/a/1/head").is_err() && rev_parse(&repo, "refs/dat/a/head").is_err());
    for kept in ["refs/dat/a-b/1/head", "refs/dat/ab/1/head", "refs/dat/ab/head"] {
        assert_eq!(rev_parse(&repo, kept).unwrap(), base, "{kept}");
    }
}

#[test]
fn fetch_pr_takes_only_ref_names() {
    let tmp = tempfile::tempdir().unwrap();
    let (origin, _) = pr_origin(tmp.path());
    push_pr(&origin, "one");
    let source = tmp.path().join("clone");
    git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), source.to_str().unwrap()]).unwrap();
    for bad in ["refs/pull/7/head:refs/heads/main", "fork-branch:x", "-x"] {
        assert!(fetch_pr(&source, "repo-pr7", 1, bad, "main", None).is_err(), "{bad:?}");
    }
    for bad in ["fork-branch~1", "fork-branch^", "main@{1}", "refs/heads/main:x", "-x", "HEAD:file"] {
        assert!(fetch_pr(&origin, "calc-pr1", 1, bad, "main", None).is_err(), "{bad:?}");
    }
    assert!(fetch_pr(&origin, "calc-pr1", 1, "refs/pull/7/head", "main", None).is_ok());
}
