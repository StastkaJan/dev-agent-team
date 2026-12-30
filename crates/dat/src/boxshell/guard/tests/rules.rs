use super::*;

fn commit_all(p: &Path) {
    git_in(p, &["add", "-A"]);
    git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "c"]);
}

/// APP-102 (glob layouts spec §5.3): the implementer's own `.gitignore` edits stay when no
/// test file's ignore status changes: a rule that un-ignores a fixture, a new nested rule
/// file (one that ignores itself too), a deleted one. Its test file edits still go back,
/// and a later restore (the box shell's next call) leaves the kept rules alone.
#[test]
fn an_implementers_own_gitignore_edits_stay() {
    let d = go_repo();
    let p = d.path();
    fs::write(p.join(".gitignore"), "vendor/\n*.yml\n").unwrap();
    fs::write(p.join("pkg/.gitignore"), "*.log\n").unwrap();
    commit_all(p);
    let s = take(p, &[glob()], false, &[]);
    let root = "vendor/\n*.yml\n!some/fixture.yml\n";
    fs::write(p.join(".gitignore"), root).unwrap();
    fs::create_dir_all(p.join("some")).unwrap();
    fs::write(p.join("some/fixture.yml"), "f").unwrap();
    fs::write(p.join("some/.gitignore"), "# fixtures\n!*.yml\n").unwrap();
    fs::remove_file(p.join("pkg/.gitignore")).unwrap();
    fs::write(p.join("a_test.go"), "X").unwrap();
    assert_eq!(ok(s.restore(p)), ["a_test.go"]);
    assert_eq!(fs::read_to_string(p.join("a_test.go")).unwrap(), "AT");
    assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), root);
    assert_eq!(fs::read_to_string(p.join("some/.gitignore")).unwrap(), "# fixtures\n!*.yml\n");
    assert!(!p.join("pkg/.gitignore").exists());
    assert_eq!(fs::read_to_string(p.join("some/fixture.yml")).unwrap(), "f");
    assert!(ok(s.restore(p)).is_empty());
    assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), root);
}

/// APP-102 (glob layouts spec §5.3): an implementer's `.gitignore` edit that changes whether
/// git ignores a test file still goes back, whole: one that hides a tracked test file it
/// edits, a new test file, an untracked one it deleted, or un-hides an ignored one; and one
/// that isn't a regular file.
#[test]
fn an_implementers_gitignore_that_hides_a_test_file_goes_back() {
    type Case = (&'static str, fn(&Path), &'static [&'static str]);
    let cases: [Case; 6] = [
        ("hides a tracked test file it edits", |p| {
            fs::write(p.join(".gitignore"), "vendor/\npkg/\n").unwrap();
            fs::write(p.join("pkg/b_test.go"), "X").unwrap();
        }, &[".gitignore", "pkg/b_test.go"]),
        ("a negation can't keep the test file", |p| {
            fs::write(p.join(".gitignore"), "vendor/\npkg/*\n!pkg/b.go\n").unwrap();
        }, &[".gitignore"]),
        ("hides a new test file", |p| {
            fs::write(p.join("pkg/.gitignore"), "new_test.go\n").unwrap();
            fs::write(p.join("pkg/new_test.go"), "N").unwrap();
        }, &["pkg/.gitignore", "pkg/new_test.go"]),
        ("hides an untracked test file it deleted", |p| {
            fs::remove_file(p.join("u_test.go")).unwrap();
            fs::write(p.join(".gitignore"), "vendor/\ngen_test.go\nu_test.go\n").unwrap();
        }, &[".gitignore", "u_test.go"]),
        ("un-hides an ignored test file", |p| {
            fs::write(p.join(".gitignore"), "vendor/\n").unwrap();
        }, &[".gitignore"]),
        ("a symlink in a rule file's place", |p| {
            fs::write(p.join("rules"), "vendor/\ngen_test.go\n# x\n").unwrap();
            fs::remove_file(p.join(".gitignore")).unwrap();
            std::os::unix::fs::symlink("rules", p.join(".gitignore")).unwrap();
        }, &[".gitignore"]),
    ];
    for (what, change, reverted) in cases {
        let d = go_repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "vendor/\ngen_test.go\n").unwrap();
        commit_all(p);
        fs::write(p.join("gen_test.go"), "GEN").unwrap();
        fs::write(p.join("u_test.go"), "U").unwrap();
        let s = take(p, &[glob()], false, &[]);
        change(p);
        assert_eq!(ok(s.restore(p)), reverted, "{what}");
        assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), "vendor/\ngen_test.go\n", "{what}");
        assert!(!p.join("pkg/.gitignore").exists() && !p.join("pkg/new_test.go").exists(), "{what}");
        for (f, c) in [("pkg/b_test.go", "BT"), ("u_test.go", "U"), ("gen_test.go", "GEN")] {
            assert_eq!(fs::read_to_string(p.join(f)).unwrap(), c, "{what}: {f}");
        }
    }
}

/// Round 6, I1: only an edit that can never newly ignore a path stays (glob layouts spec
/// §5.3): added lines that are negations, comments or blank, removed lines that aren't
/// negations, the rest in the same order. A rule that matches no test file yet would hide the
/// test author's later one from every commit, so it goes back.
#[test]
fn only_an_implementers_un_ignoring_rule_edits_stay() {
    let cases: [(&str, &str, &str, &str, bool); 13] = [
        ("a rule no test file matches yet", "pkg/feat/.gitignore", "", "*_test.go\n", false),
        ("APP-102: a negation after the rule", ".gitignore", "vendor/\nconf.*\n", "vendor/\nconf.*\n!modules/acme/analytics/conf.local.yml\n", true),
        ("a comment, a blank and a spaces-only line", ".gitignore", "vendor/\n", "vendor/\n# fixtures\n\n   \n!x.yml\r\n", true),
        ("a positive line removed", ".gitignore", "vendor/\n*.log\n", "vendor/\n", true),
        ("a file of positive lines deleted", "pkg/.gitignore", "*.log\n", "", true),
        ("a negation removed", ".gitignore", "vendor/\n*.yml\n!keep.yml\n", "vendor/\n*.yml\n", false),
        ("a file with a negation deleted", "pkg/.gitignore", "*.log\n!keep.log\n", "", false),
        ("an escaped `\\!` is a pattern", ".gitignore", "vendor/\n", "vendor/\n\\!x.yml\n", false),
        ("an escaped `\\#` is a pattern", ".gitignore", "vendor/\n", "vendor/\n\\#x\n", false),
        ("a leading space is a pattern", ".gitignore", "vendor/\n", "vendor/\n !x.yml\n", false),
        ("a tab-only line is a pattern", ".gitignore", "vendor/\n", "vendor/\n\t\n", false),
        ("a positive line moved below a negation", ".gitignore", "vendor/\n*.yml\n!keep.yml\n", "vendor/\n!keep.yml\n*.yml\n", false),
        ("a negation moved above its rule", ".gitignore", "*.yml\n!keep.yml\nvendor/\n", "!keep.yml\n*.yml\nvendor/\n", false),
    ];
    for (what, rel, old, new, kept) in cases {
        let d = go_repo();
        let p = d.path();
        fs::create_dir_all(p.join("pkg/feat")).unwrap();
        fs::write(p.join("pkg/feat/feat.go"), "F").unwrap();
        match old.is_empty() {
            true => { let _ = fs::remove_file(p.join(rel)); }
            false => fs::write(p.join(rel), old).unwrap(),
        }
        commit_all(p);
        let s = take(p, &[glob()], false, &[]);
        match new.is_empty() {
            true => fs::remove_file(p.join(rel)).unwrap(),
            false => fs::write(p.join(rel), new).unwrap(),
        }
        let reverted = ok(s.restore(p));
        let now = fs::read_to_string(p.join(rel)).unwrap_or_default();
        match kept {
            true => assert!(reverted.is_empty() && now == new, "{what}: kept, got {reverted:?} {now:?}"),
            false => assert!(reverted == [rel] && now == old, "{what}: put back, got {reverted:?} {now:?}"),
        }
    }
}

/// Round 7: git drops a rule file over 100 MiB whole (its negations too), and reads a UTF-8
/// byte-order mark only at a file's start: an edit to a file over 1 MiB, or to one with a
/// BOM anywhere, before or after, goes back even when its lines only un-ignore.
#[test]
fn a_big_or_bom_rule_edit_goes_back() {
    let big = format!("vendor/\n#{}\n!x.yml\n", "x".repeat(1 << 20));
    let cases: [(&str, String, String); 4] = [
        ("over 1 MiB", "vendor/\n".into(), big),
        ("a BOM line removed", "\u{feff}!x.yml\nvendor/\n".into(), "vendor/\n".into()),
        ("a comment above a BOM line", "\u{feff}!x.yml\nvendor/\n".into(), "# c\n\u{feff}!x.yml\nvendor/\n".into()),
        ("a BOM in the new file", "vendor/\n".into(), "vendor/\n!x.yml\n\u{feff}# c\n".into()),
    ];
    for (what, old, new) in cases {
        let d = go_repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), &old).unwrap();
        commit_all(p);
        let s = take(p, &[glob()], false, &[]);
        fs::write(p.join(".gitignore"), &new).unwrap();
        assert_eq!(ok(s.restore(p)), [".gitignore"], "{what}");
        assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), old, "{what}");
    }
}

/// APP-102: `.gitignore`s aren't test files, so the test author's edits to them still go back.
#[test]
fn the_test_authors_gitignore_edits_still_go_back() {
    for form in [(vec![], true, vec![glob()]), (vec![WsPath::AllBut("**/*_test.go".into())], false, vec![])] {
        let d = go_repo();
        let p = d.path();
        let s = take(p, &form.0, form.1, &form.2);
        fs::write(p.join(".gitignore"), "vendor/\n!some/fixture.yml\n").unwrap();
        assert_eq!(ok(s.restore(p)), [".gitignore"], "{form:?}");
        assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), "vendor/\n", "{form:?}");
    }
}

/// Grill X-4: a fifo in a `.gitignore`'s place, under a read-only path or outside it, can't
/// hang the restore (git would block opening it): it goes before git runs.
#[test]
fn a_fifo_rule_file_does_not_hang_the_restore() {
    let d = repo();
    let p = d.path().to_path_buf();
    let s = take(&p, &ro(&["tests"]), false, &[]);
    fs::create_dir_all(p.join("tests/sub")).unwrap();
    mkfifo(&p.join("tests/.gitignore"));
    mkfifo(&p.join("tests/sub/.gitignore"));
    fs::remove_file(p.join(".gitignore")).unwrap();
    mkfifo(&p.join(".gitignore"));
    let (tx, rx) = std::sync::mpsc::channel();
    let w = p.clone();
    std::thread::spawn(move || { let r = s.restore(&w); let _ = tx.send(r); });
    let changed = ok(rx.recv_timeout(std::time::Duration::from_secs(20)).expect("restore hung"));
    assert_eq!(changed, [".gitignore", "tests/.gitignore", "tests/sub/.gitignore"]);
    for f in [".gitignore", "tests/.gitignore", "tests/sub/.gitignore"] { assert!(fs::symlink_metadata(p.join(f)).is_err(), "{f}"); }
}

/// Grill X-4: a git that blocks anyway (a fifo planted after the check) is killed.
#[test]
fn a_hanging_helper_is_killed() {
    let t0 = std::time::Instant::now();
    let mut cmd = Command::new("sleep");
    cmd.arg("30");
    assert!(output_within(cmd, std::time::Duration::from_millis(300)).is_err());
    assert!(t0.elapsed() < std::time::Duration::from_secs(5));
}

/// Grill round 3: an unreadable directory under a read-only path that holds a fifo
/// `.gitignore` doesn't make git block: once the listing unlocks it, the fifo goes first.
#[test]
fn a_fifo_in_an_unreadable_directory_does_not_hang_the_restore() {
    use std::os::unix::fs::PermissionsExt;
    let d = repo();
    let p = d.path().to_path_buf();
    let s = take(&p, &ro(&["tests"]), false, &[]);
    fs::create_dir_all(p.join("tests/x")).unwrap();
    mkfifo(&p.join("tests/x/.gitignore"));
    fs::set_permissions(p.join("tests/x"), fs::Permissions::from_mode(0o000)).unwrap();
    let t0 = std::time::Instant::now();
    let (changed, err) = s.restore(&p);
    if p.join("tests/x").exists() { fs::set_permissions(p.join("tests/x"), fs::Permissions::from_mode(0o755)).unwrap(); }
    assert!(t0.elapsed() < std::time::Duration::from_secs(4), "git blocked on the fifo: {:?}", t0.elapsed());
    assert!(err.is_none(), "{err:?}");
    assert!(fs::symlink_metadata(p.join("tests/x/.gitignore")).is_err(), "{changed:?}");
}
