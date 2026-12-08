use super::*;

#[test]
fn revs_and_branch_names_are_checked() {
    assert!(valid_sha(&"a".repeat(40)) && valid_sha(&"0".repeat(64)));
    assert!(!valid_sha("main") && !valid_sha(&"A".repeat(40)) && !valid_sha("--output=/tmp/x"));
    assert!(check_branch("dat-K-1").is_ok() && check_branch("feature/x").is_ok());
    for bad in ["-x", "a..b", "a b", "", "x.lock", "--output=/tmp/x", "@{-1}", "x@{-1}"] {
        assert!(check_branch(bad).is_err(), "{bad:?}");
    }
    // Again from inside a repository with a previous branch, where `--branch @{-1}` expands.
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    init_repo(repo, "main");
    std::fs::write(repo.join("f"), "1").unwrap();
    commit_all(repo, "init").unwrap();
    git(repo, &["checkout", "-q", "-b", "other"]).unwrap();
    git(repo, &["checkout", "-q", "main"]).unwrap();
    let expands = Command::new("git").current_dir(repo).args(["check-ref-format", "--branch", "@{-1}"]).output().unwrap();
    assert!(expands.status.success(), "the hazard: --branch expands @{{-1}} inside a repo");
    assert!(branch_ok("dat-K-1"));
    for bad in ["@{-1}", "-x", "a..b", "a b", ""] {
        assert!(!branch_ok(bad), "{bad:?}");
    }
}

/// The Rust check accepts exactly what git does: `check-ref-format refs/heads/<name>` (what
/// `check_branch` asked git before), and `--branch` outside a repository, except `HEAD`,
/// which `--branch` refuses and `refs/heads/HEAD` doesn't.
#[test]
fn branch_names_are_checked_as_git_checks_them() {
    let tmp = tempfile::tempdir().unwrap();
    let names = ["main", "feature/x", "a/b/c", "dat-K-1", "@", "a/@", "a@b", "é", "x.y", "v1.2", "a.lock/b", "a.lockx",
        "-x", "a..b", "a b", "", "x.lock", "a/x.lock", ".a", "a/.b", "a.", "a/", "/a", "a//b", "a@{1}", "@{-1}", "a~1", "a^",
        "a:b", "a?", "a*", "a[b", "a\\b", "a\tb", "a\u{7f}", "a\u{1}", "HEAD", "refs/heads/x", ".", "..", "a/./b", "a/../b", "-"];
    for n in names {
        let git_says = |args: &[&str]| Command::new("git").current_dir(tmp.path()).args(args).output().unwrap().status.success();
        let before = !n.starts_with('-') && !n.contains("@{") && !n.is_empty() && git_says(&["check-ref-format", &format!("refs/heads/{n}")]);
        assert_eq!(branch_ok(n), before, "{n:?} as refs/heads/<name>");
        if n != "HEAD" {
            assert_eq!(branch_ok(n), git_says(&["check-ref-format", "--branch", n]), "{n:?} as --branch");
        }
    }
}

#[test]
fn branch_tips_skip_bad_names_and_refuse_too_many() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    init_repo(repo, "main");
    std::fs::write(repo.join("f"), "1").unwrap();
    commit_all(repo, "init").unwrap();
    let sha = git(repo, &["rev-parse", "HEAD"]).unwrap();
    // A loose ref whose name isn't UTF-8: that one is left out, the rest stay.
    let heads = repo.join(".git/refs/heads");
    std::fs::write(heads.join(std::ffi::OsStr::from_bytes(b"bad\xff")), format!("{sha}\n")).unwrap();
    let tips = branch_tips(&repo.join(".git")).unwrap();
    assert_eq!(tips.into_iter().collect::<Vec<_>>(), [("main".to_string(), sha.clone())]);
    let script: String = (0..crate::executor::MAX_REF_BRANCHES).map(|i| format!("update refs/remotes/origin/b{i} {sha}\n")).collect();
    crate::worker::tunnel::update_refs(&repo.join(".git"), &script).unwrap();
    git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/b0"]).unwrap();
    assert_eq!(branch_tips(&repo.join(".git")).unwrap().len(), crate::executor::MAX_REF_BRANCHES, "origin/HEAD isn't a branch");
    git(repo, &["update-ref", "refs/remotes/origin/one-more", &sha]).unwrap();
    let e = branch_tips(&repo.join(".git")).unwrap_err().to_string();
    assert!(e.contains("more than 1000 branches"), "{e}");
}
