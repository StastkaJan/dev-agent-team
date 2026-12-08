use super::*;

/// Grill round 2: a job's commit doesn't adopt changes to its role's read-only paths that
/// something else made (a service the last gate started): they go back to the job's start;
/// the job's own work stays.
#[test]
fn put_back_restores_only_the_given_paths() {
    put_back_restores_only_the_given_paths_inner();
}

/// Grill round 3: against the worktree as it was at job start, uncommitted changes from
/// before the job (a lockfile setup wrote) stay; what came after goes.
#[test]
fn put_back_to_the_job_start_keeps_earlier_uncommitted_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    init_repo(&wt, "main");
    for (f, c) in [("package-lock.json", "1"), ("src/a.js", "a"), ("tests/qa/t.js", "t")] {
        std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
        std::fs::write(wt.join(f), c).unwrap();
    }
    git(&wt, &["add", "-A"]).unwrap();
    git(&wt, &["commit", "-qm", "base"]).unwrap();
    std::fs::write(wt.join("package-lock.json"), "2").unwrap();
    let start = snapshot_tree(&wt).unwrap();
    assert_eq!(git(&wt, &["status", "--porcelain"]).unwrap(), "M package-lock.json", "the index is untouched");
    std::fs::write(wt.join("src/a.js"), "evil").unwrap();
    std::fs::write(wt.join("tests/qa/t.js"), "qa work").unwrap();
    let specs = [":/".to_string(), ":(exclude)tests/qa".into()];
    assert_eq!(put_back(&wt, &start, &specs).unwrap(), 1);
    assert_eq!(std::fs::read_to_string(wt.join("package-lock.json")).unwrap(), "2");
    assert_eq!(std::fs::read_to_string(wt.join("src/a.js")).unwrap(), "a");
    assert_eq!(std::fs::read_to_string(wt.join("tests/qa/t.js")).unwrap(), "qa work");
}

/// Glob layouts spec §5.2: the implementer's `:(glob)` and the test author's `:/` +
/// `:(exclude,glob)` put back edits, new files, deletions and renames of the other role's
/// files, in and across the boundary, at any depth; their own files stay.
#[test]
fn put_back_with_glob_pathspecs() {
    let g = "**/*_test.go";
    let setup = || {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_repo(&wt, "main");
        for (f, c) in [("a.go", "a"), ("a_test.go", "at"), ("pkg/b.go", "b"), ("pkg/deep/c_test.go", "ct"), ("pkg/d_test.go", "dt")] {
            std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
            std::fs::write(wt.join(f), c).unwrap();
        }
        git(&wt, &["add", "-A"]).unwrap();
        git(&wt, &["commit", "-qm", "base"]).unwrap();
        let base = head(&wt).unwrap();
        (tmp, wt, base)
    };
    let read = |wt: &Path, f: &str| std::fs::read_to_string(wt.join(f)).ok();
    let work = |wt: &Path| {
        std::fs::write(wt.join("a.go"), "src edit").unwrap();
        std::fs::write(wt.join("a_test.go"), "test edit").unwrap();
        std::fs::write(wt.join("pkg/new.go"), "new src").unwrap();
        std::fs::create_dir_all(wt.join("pkg/n")).unwrap();
        std::fs::write(wt.join("pkg/n/new_test.go"), "new test").unwrap();
        std::fs::remove_file(wt.join("pkg/deep/c_test.go")).unwrap();
        std::fs::remove_file(wt.join("pkg/b.go")).unwrap();
        // Across the boundary both ways.
        std::fs::rename(wt.join("pkg/d_test.go"), wt.join("pkg/d.go")).unwrap();
    };

    // Implementer: the tests go back; its source work stays.
    let (_t, wt, base) = setup();
    work(&wt);
    assert_eq!(put_back(&wt, &base, &[format!(":(glob){g}")]).unwrap(), 4);
    assert_eq!(read(&wt, "a_test.go").as_deref(), Some("at"));
    assert_eq!(read(&wt, "pkg/deep/c_test.go").as_deref(), Some("ct"));
    assert_eq!(read(&wt, "pkg/d_test.go").as_deref(), Some("dt"));
    assert_eq!(read(&wt, "pkg/n/new_test.go"), None);
    assert_eq!(read(&wt, "a.go").as_deref(), Some("src edit"));
    assert_eq!(read(&wt, "pkg/new.go").as_deref(), Some("new src"));
    assert_eq!(read(&wt, "pkg/d.go").as_deref(), Some("dt"), "the renamed copy is its source file now");
    assert_eq!(read(&wt, "pkg/b.go"), None);

    // Test author: everything but the tests goes back; its test work stays.
    let (_t, wt, base) = setup();
    work(&wt);
    std::fs::rename(wt.join("a.go"), wt.join("a2_test.go")).unwrap();
    assert_eq!(put_back(&wt, &base, &[":/".into(), format!(":(exclude,glob){g}")]).unwrap(), 4);
    assert_eq!(read(&wt, "a.go").as_deref(), Some("a"));
    assert_eq!(read(&wt, "pkg/b.go").as_deref(), Some("b"));
    assert_eq!(read(&wt, "pkg/new.go"), None);
    assert_eq!(read(&wt, "pkg/d.go"), None);
    assert_eq!(read(&wt, "a_test.go").as_deref(), Some("test edit"));
    assert_eq!(read(&wt, "pkg/n/new_test.go").as_deref(), Some("new test"));
    assert_eq!(read(&wt, "pkg/deep/c_test.go"), None);
    assert_eq!(read(&wt, "a2_test.go").as_deref(), Some("src edit"), "the renamed copy is its test file now");
}

/// Grill round 1, G/F/E: no test file at all is zero changes, not a failed job; a name
/// that isn't UTF-8 is put back like any other; a fifo `.gitignore` can't hang the put-back.
#[test]
fn put_back_survives_empty_globs_odd_names_and_fifos() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    init_repo(&wt, "main");
    std::fs::write(wt.join("a.go"), "a").unwrap();
    git(&wt, &["add", "-A"]).unwrap();
    git(&wt, &["commit", "-qm", "base"]).unwrap();
    let base = head(&wt).unwrap();
    std::fs::write(wt.join("a.go"), "its own").unwrap();
    assert_eq!(put_back(&wt, &base, &[":(glob)**/*_test.go".into()]).unwrap(), 0, "no test file matches");
    // The test author's specs: an odd name it may not create goes, with its source edit.
    let odd = wt.join(std::ffi::OsStr::from_bytes(b"bad\xff.go"));
    std::fs::write(&odd, "x").unwrap();
    assert_eq!(put_back(&wt, &base, &[":/".into(), ":(exclude,glob)**/*_test.go".into()]).unwrap(), 2);
    assert!(!odd.exists());
    assert_eq!(std::fs::read_to_string(wt.join("a.go")).unwrap(), "a");
    // A fifo where git reads rules: removed first, never opened.
    assert!(Command::new("mkfifo").arg(wt.join(".gitignore")).status().unwrap().success());
    std::fs::write(wt.join("a.go"), "again").unwrap();
    let t0 = std::time::Instant::now();
    assert_eq!(put_back(&wt, &base, &[":/".into(), ":(exclude,glob)**/*_test.go".into()]).unwrap(), 1);
    assert!(t0.elapsed() < std::time::Duration::from_secs(10));
    assert!(std::fs::symlink_metadata(wt.join(".gitignore")).is_err());
}

/// Grill round 2, item 9: a fifo `.gitattributes` (git opens it in `add` and `checkout`)
/// is removed before a put-back, and can't hang a checkpoint commit or a reset: those are
/// bounded and fail instead.
#[test]
fn a_fifo_gitattributes_hangs_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    init_repo(&wt, "main");
    std::fs::write(wt.join("a_test.go"), "t").unwrap();
    git(&wt, &["add", "-A"]).unwrap();
    git(&wt, &["commit", "-qm", "base"]).unwrap();
    let base = head(&wt).unwrap();
    let fifo = || assert!(Command::new("mkfifo").arg(wt.join(".gitattributes")).status().unwrap().success());
    fifo();
    std::fs::write(wt.join("a_test.go"), "changed").unwrap();
    let t0 = std::time::Instant::now();
    assert_eq!(put_back(&wt, &base, &[":(glob)**/*_test.go".into()]).unwrap(), 1);
    assert!(std::fs::symlink_metadata(wt.join(".gitattributes")).is_err(), "removed first");
    fifo();
    std::fs::write(wt.join("a_test.go"), "again").unwrap();
    // Each fails for the fifo, after its limit, and leaves no `index.lock` that would fail
    // every later git command (Grill round 3, item 3).
    let lock = wt.join(git(&wt, &["rev-parse", "--git-path", "index.lock"]).unwrap());
    let e = format!("{:#}", commit_all(&wt, "wip").unwrap_err());
    assert!(e.contains("did not finish"), "{e}");
    assert!(!lock.exists(), "a stale index.lock");
    let e = format!("{:#}", reset_to(&wt, &base).unwrap_err());
    assert!(e.contains("did not finish"), "{e}");
    assert!(!lock.exists(), "a stale index.lock");
    assert!(t0.elapsed() < std::time::Duration::from_secs(30), "{:?}", t0.elapsed());
}

/// A review fetch while the background refs fetch holds `origin/main`'s lock waits for it
/// instead of escalating the review (sales-agent-pr144, 2026-11-06).
#[test]
fn fetch_waits_out_a_concurrent_ref_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let (up, clone) = (tmp.path().join("up"), tmp.path().join("clone"));
    init_repo(&up, "main");
    git(&up, &["commit", "-q", "--allow-empty", "-m", "one"]).unwrap();
    git(tmp.path(), &["clone", "-q", up.to_str().unwrap(), clone.to_str().unwrap()]).unwrap();
    git(&up, &["commit", "-q", "--allow-empty", "-m", "two"]).unwrap();
    let lock = clone.join(".git/refs/remotes/origin/main.lock");
    std::fs::write(&lock, "").unwrap();
    let held = lock.clone();
    let release = std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_millis(1500)); std::fs::remove_file(held).unwrap(); });
    git(&clone, &["fetch", "-q", "origin", "+refs/heads/main:refs/dat/t/1/base"]).unwrap();
    release.join().unwrap();
    assert_eq!(git(&clone, &["rev-parse", "refs/dat/t/1/base"]).unwrap(), git(&up, &["rev-parse", "HEAD"]).unwrap());
}

/// Grill round 3: thousands of names don't overflow git's argument list.
#[test]
fn put_back_takes_many_files() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    init_repo(&wt, "main");
    std::fs::create_dir_all(wt.join("tests")).unwrap();
    std::fs::write(wt.join("tests/keep"), "k").unwrap();
    git(&wt, &["add", "-A"]).unwrap();
    git(&wt, &["commit", "-qm", "base"]).unwrap();
    let base = head(&wt).unwrap();
    // ~700-byte names: 3,200 of them are over the 2 MiB a command line may hold.
    let deep = wt.join("tests").join("a".repeat(250)).join("b".repeat(250));
    std::fs::create_dir_all(&deep).unwrap();
    let long = "n".repeat(190);
    for i in 0..3_200 { std::fs::write(deep.join(format!("{long}{i}")), "").unwrap(); }
    let argv: usize = std::fs::read_dir(&deep).unwrap().map(|e| e.unwrap().path().strip_prefix(&wt).unwrap().as_os_str().len() + 1).sum();
    assert!(argv > 2 * 1024 * 1024, "{argv} bytes: would fit on a command line");
    assert_eq!(put_back(&wt, &base, &["tests".into()]).unwrap(), 3_200);
    assert_eq!(std::fs::read_dir(wt.join("tests")).unwrap().count(), 1);
}

/// Grill round 4, R4-M3: a fifo `.gitattributes` at the start of a `mode: ro` job (planted
/// by gate code or a box service) doesn't hang `snapshot_tree`: it goes first, and git is
/// bounded. One git blocks on anyway (here the git dir's own attributes file) fails after
/// the limit and leaves no lock on the scratch index or the real one.
#[test]
fn a_fifo_gitattributes_does_not_hang_the_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    init_repo(&wt, "main");
    std::fs::write(wt.join("a"), "a").unwrap();
    git(&wt, &["add", "-A"]).unwrap();
    git(&wt, &["commit", "-qm", "base"]).unwrap();
    let fifo = |p: &Path| assert!(Command::new("mkfifo").arg(p).status().unwrap().success());
    let t0 = std::time::Instant::now();
    fifo(&wt.join(".gitattributes"));
    std::fs::write(wt.join("a"), "b").unwrap();
    // Run off this thread: a hang fails the test instead of wedging it.
    let w = wt.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let _ = tx.send(snapshot_tree(&w).map_err(|e| format!("{e:#}"))); });
    let r = rx.recv_timeout(std::time::Duration::from_secs(30)).expect("snapshot_tree hung");
    assert!(r.is_ok(), "{r:?}");
    assert!(std::fs::symlink_metadata(wt.join(".gitattributes")).is_err(), "removed first");
    let attrs = wt.join(".git/info/attributes");
    std::fs::create_dir_all(attrs.parent().unwrap()).unwrap();
    fifo(&attrs);
    let w = wt.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let _ = tx.send(snapshot_tree(&w).map_err(|e| format!("{e:#}"))); });
    let e = rx.recv_timeout(std::time::Duration::from_secs(30)).expect("snapshot_tree hung").unwrap_err();
    std::fs::remove_file(&attrs).unwrap();
    assert!(e.contains("did not finish"), "{e}");
    for lock in ["dat-snapshot.index.lock", "index.lock"] {
        assert!(!wt.join(".git").join(lock).exists(), "a stale {lock}");
    }
    assert!(t0.elapsed() < std::time::Duration::from_secs(30), "{:?}", t0.elapsed());
}

/// Grill round 4: git's errors name files (one may hold a mounted value), and a worker
/// stores op results: `snapshot_tree` and `put_back` errors don't carry them.
#[test]
fn snapshot_and_put_back_errors_name_no_file() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    init_repo(&wt, "main");
    std::fs::write(wt.join("a"), "a").unwrap();
    git(&wt, &["add", "-A"]).unwrap();
    git(&wt, &["commit", "-qm", "base"]).unwrap();
    let base = head(&wt).unwrap();
    let f = wt.join("glpat-abcdefgh12345");
    std::fs::write(&f, "x").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
    let e1 = format!("{:#}", snapshot_tree(&wt).unwrap_err());
    let e2 = format!("{:#}", put_back(&wt, &base, &[":/".into()]).unwrap_err());
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    for e in [e1, e2] { assert!(!e.contains("glpat"), "{e}"); }
}

fn put_back_restores_only_the_given_paths_inner() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    init_repo(&wt, "main");
    for (f, c) in [("tests/a.php", "A"), ("tests/c.php", "C"), ("src/b.php", "B"), (".gitignore", "tests/_out/\n")] {
        std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
        std::fs::write(wt.join(f), c).unwrap();
    }
    git(&wt, &["add", "-A"]).unwrap();
    git(&wt, &["commit", "-qm", "base"]).unwrap();
    let base = head(&wt).unwrap();
    std::fs::write(wt.join("tests/a.php"), "evil").unwrap();
    std::fs::remove_file(wt.join("tests/c.php")).unwrap();
    std::fs::write(wt.join("tests/[x].php"), "new").unwrap();
    std::fs::create_dir_all(wt.join("tests/_out")).unwrap();
    std::fs::write(wt.join("tests/_out/log"), "ignored").unwrap();
    std::fs::write(wt.join("src/b.php"), "work").unwrap();
    assert_eq!(put_back(&wt, &base, &["tests".into()]).unwrap(), 3);
    assert_eq!(std::fs::read_to_string(wt.join("tests/a.php")).unwrap(), "A");
    assert_eq!(std::fs::read_to_string(wt.join("tests/c.php")).unwrap(), "C");
    assert!(!wt.join("tests/[x].php").exists());
    assert!(wt.join("tests/_out/log").exists(), "ignored files stay");
    assert_eq!(commit_all(&wt, "job").unwrap().is_some(), true);
    assert_eq!(git(&wt, &["diff", "--name-only", &base, "HEAD"]).unwrap(), "src/b.php");
    assert_eq!(put_back(&wt, &base, &[]).unwrap(), 0);
}
