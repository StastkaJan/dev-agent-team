use super::*;

/// A committed repository at `<tmp>/src` and the path of run K-1's worktree.
fn source_and_wt(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let src = tmp.join("src");
    init_repo(&src, "master");
    std::fs::write(src.join("a.txt"), "1").unwrap();
    commit_all(&src, "init").unwrap();
    (src, tmp.join("data/worktrees/K-1"))
}

/// Plants a git dir inside `wt` whose config runs a script touching `marker` on any
/// status/diff, and points `wt/.git` at it: what an agent with a rw worktree can do.
fn plant_hostile_git_dir(wt: &Path, marker: &Path) {
    let evil = wt.join("evil");
    init_repo(&evil, "master");
    std::fs::write(evil.join("x"), "x").unwrap();
    commit_all(&evil, "evil").unwrap();
    let script = wt.join("fsmonitor.sh");
    std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    git(&evil, &["config", "core.fsmonitor", &script.display().to_string()]).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", evil.join(".git").display())).unwrap();
}

#[test]
fn the_pin_wins_over_a_hostile_dot_git() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = source_and_wt(tmp.path());
    prepare(&src, &wt, "dat-K-1", "master").unwrap();
    let real = std::fs::canonicalize(src.join(".git/worktrees/K-1")).unwrap();
    assert_eq!(std::fs::canonicalize(std::fs::read_to_string(pin_path(&wt)).unwrap()).unwrap(), real);
    let real_head = head(&src).unwrap();

    let marker = tmp.path().join("pwned");
    plant_hostile_git_dir(&wt, &marker);
    // The hazard is real: plain host git in the worktree runs the agent's script.
    Command::new("git").arg("-C").arg(&wt).args(["status", "--porcelain"]).output().unwrap();
    assert!(marker.exists(), "unpinned git ran the planted fsmonitor");
    std::fs::remove_file(&marker).unwrap();

    assert_eq!(head(&wt).unwrap(), real_head);
    std::fs::write(wt.join("b.txt"), "2").unwrap();
    let c = commit_all(&wt, "add b").unwrap().unwrap();
    assert_eq!(rev_parse(&src, "dat-K-1").unwrap(), c, "the commit landed in the real repository");
    assert!(diff(&wt, &real_head, true, None).unwrap().contains("b.txt"));
    assert!(!path_dirty(&wt, "b.txt").unwrap());
    assert!(!marker.exists(), "pinned git never read the planted config");
}

#[test]
fn unpinned_worktrees_get_a_pin_only_with_a_trusted_dot_git() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = source_and_wt(tmp.path());
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(&src, &["worktree", "add", "-q", "-B", "dat-K-1", &wt.display().to_string(), "master"]).unwrap();
    assert!(!pin_path(&wt).exists(), "created by older dat");
    assert_eq!(head(&wt).unwrap(), head(&src).unwrap());
    let real = std::fs::canonicalize(src.join(".git/worktrees/K-1")).unwrap();
    assert_eq!(std::fs::canonicalize(std::fs::read_to_string(pin_path(&wt)).unwrap()).unwrap(), real);

    let bad = tmp.path().join("data/worktrees/K-2");
    git(&src, &["worktree", "add", "-q", "-B", "dat-K-2", &bad.display().to_string(), "master"]).unwrap();
    let marker = tmp.path().join("pwned");
    plant_hostile_git_dir(&bad, &marker);
    let e = head(&bad).unwrap_err().to_string();
    assert!(e.contains("worktree K-2 has an untrusted .git; recreate it"), "{e}");
    assert!(!pin_path(&bad).exists() && !marker.exists());

    // Pointing at another worktree's real admin dir fails git's own backlink.
    std::fs::write(bad.join(".git"), format!("gitdir: {}\n", real.display())).unwrap();
    assert!(head(&bad).unwrap_err().to_string().contains("untrusted .git"));
    assert!(!pin_path(&bad).exists());
}

#[test]
fn migration_refuses_an_admin_dir_planted_in_another_runs_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, a) = source_and_wt(tmp.path());
    let b = tmp.path().join("data/worktrees/K-2");
    std::fs::create_dir_all(a.parent().unwrap()).unwrap();
    for (wt, branch) in [(&a, "dat-K-1"), (&b, "dat-K-2")] {
        git(&src, &["worktree", "add", "-q", "-B", branch, &wt.display().to_string(), "master"]).unwrap();
    }
    // Agent A plants a full admin dir for K-2 in its own worktree, backlink included;
    // agent B points K-2's .git at it.
    let fake = a.join("evil/worktrees/K-2");
    std::fs::create_dir_all(fake.parent().unwrap()).unwrap();
    let real = src.join(".git/worktrees/K-2");
    assert!(Command::new("cp").arg("-r").arg(&real).arg(&fake).status().unwrap().success());
    std::fs::write(fake.join("commondir"), src.join(".git").display().to_string()).unwrap();
    std::fs::write(fake.join("gitdir"), b.join(".git").display().to_string()).unwrap();
    std::fs::write(b.join(".git"), format!("gitdir: {}\n", fake.display())).unwrap();
    let e = head(&b).unwrap_err().to_string();
    assert!(e.contains("worktree K-2 has an untrusted .git"), "{e}");
    assert!(!pin_path(&b).exists());
}

#[test]
fn a_deleted_dot_git_keeps_the_pin_and_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = source_and_wt(tmp.path());
    prepare(&src, &wt, "dat-K-1", "master").unwrap();
    let pin = std::fs::read(pin_path(&wt)).unwrap();
    std::fs::remove_file(wt.join(".git")).unwrap();
    let master = git(&src, &["rev-parse", "master"]).unwrap();
    for e in [prepare(&src, &wt, "dat-K-1", "master").unwrap_err(), prepare_detached(&src, &wt, &master).unwrap_err()] {
        assert!(e.to_string().contains("worktree K-1 has an untrusted .git; recreate it"), "{e}");
    }
    assert_eq!(std::fs::read(pin_path(&wt)).unwrap(), pin, "the live pin stays");
    // Unpinned, with no .git: refused too.
    let bare = tmp.path().join("data/worktrees/K-2");
    std::fs::create_dir_all(&bare).unwrap();
    assert!(prepare(&src, &bare, "dat-K-2", "master").unwrap_err().to_string().contains("worktree K-2 has an untrusted .git"));
}

#[test]
fn migration_refuses_an_admin_dir_naming_a_planted_common_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = source_and_wt(tmp.path());
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(&src, &["worktree", "add", "-q", "-B", "dat-K-1", &wt.display().to_string(), "master"]).unwrap();
    // An admin dir in a git-shaped place outside data, whose commondir names a common dir
    // planted in the worktree.
    let fake = tmp.path().join("elsewhere/worktrees/K-1");
    std::fs::create_dir_all(fake.parent().unwrap()).unwrap();
    assert!(Command::new("cp").arg("-r").arg(src.join(".git/worktrees/K-1")).arg(&fake).status().unwrap().success());
    let planted = wt.join("evil-common");
    assert!(Command::new("cp").arg("-r").arg(src.join(".git")).arg(&planted).status().unwrap().success());
    std::fs::write(fake.join("commondir"), planted.display().to_string()).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", fake.display())).unwrap();
    let e = head(&wt).unwrap_err().to_string();
    assert!(e.contains("worktree K-1 has an untrusted .git"), "{e}");
    assert!(!pin_path(&wt).exists());
    // Git's own layout (`../..` or the absolute common dir) passes.
    for common in ["../..".to_string(), fake.parent().unwrap().parent().unwrap().display().to_string()] {
        std::fs::write(fake.join("commondir"), &common).unwrap();
        assert_eq!(trusted_git_dir(&wt).unwrap(), std::fs::canonicalize(&fake).unwrap(), "{common}");
    }
}

#[test]
fn worktrees_deleted_without_git_can_be_recreated() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = source_and_wt(tmp.path());
    prepare(&src, &wt, "dat-K-1", "master").unwrap();
    // Deleted without git: the registration stays, and so does the pin.
    std::fs::remove_dir_all(&wt).unwrap();
    prepare(&src, &wt, "dat-K-1", "master").unwrap();
    assert_eq!(head(&wt).unwrap(), head(&src).unwrap());

    // The pinned admin dir is gone: remove_worktree deletes the worktree without git.
    std::fs::remove_dir_all(std::fs::read_to_string(pin_path(&wt)).unwrap()).unwrap();
    remove_worktree(&wt).unwrap();
    assert!(!wt.exists() && !pin_path(&wt).exists());
    prepare(&src, &wt, "dat-K-1", "master").unwrap();
    assert!(pin_path(&wt).exists());
}

#[test]
fn the_chat_key_is_reserved() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = source_and_wt(tmp.path());
    let chat = wt.parent().unwrap().join("chat");
    assert!(prepare(&src, &chat, "dat-chat", "master").unwrap_err().to_string().contains("reserved"));
    let master = git(&src, &["rev-parse", "master"]).unwrap();
    assert!(prepare_detached(&src, &chat, &master).unwrap_err().to_string().contains("reserved"));
    prepare(&src, &chat.join("repo"), "dat-chat", "master").unwrap();
}

/// `data/worktrees/peers` holds the peer worktrees (`peers/<repo>/<key>`): no run may use it.
#[test]
fn the_peers_key_is_reserved() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = source_and_wt(tmp.path());
    let peers = wt.parent().unwrap().join("peers");
    let e = prepare(&src, &peers, "dat-peers", "master").unwrap_err().to_string();
    assert!(e.contains("`peers` is reserved"), "{e}");
    let master = git(&src, &["rev-parse", "master"]).unwrap();
    assert!(prepare_detached(&src, &peers, &master).unwrap_err().to_string().contains("reserved"));
    // A peer worktree itself is made there, and pinned like any dat worktree.
    let pr = peers.join("pr/K-1");
    prepare_detached(&src, &pr, &master).unwrap();
    assert!(pin_path(&pr).exists());
}

#[test]
fn peer_worktrees_are_dat_worktrees() {
    assert!(dat_worktree(Path::new("/r/data/worktrees/peers/pr/K-1")));
    assert!(!dat_worktree(Path::new("/r/data/elsewhere/pr/K-1")));
}

#[test]
fn removing_a_worktree_removes_its_pin() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = source_and_wt(tmp.path());
    prepare(&src, &wt, "dat-K-1", "master").unwrap();
    assert!(pin_path(&wt).exists());
    remove_worktree(&wt).unwrap();
    assert!(!wt.exists() && !pin_path(&wt).exists());
    assert!(!git(&src, &["worktree", "list"]).unwrap().contains("K-1"));
}
