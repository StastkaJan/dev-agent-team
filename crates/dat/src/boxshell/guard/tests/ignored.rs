use super::*;

#[test]
fn unopened_dirs_reads_raw_names_and_flags_what_it_cannot_parse() {
    let err = b"warning: could not open directory 'tests/a\nb/': Permission denied\nwarning: could not open directory 'x/': Permission denied\n";
    assert_eq!(unopened_dirs(err), [Some(b"tests/a\nb/".as_slice()), Some(b"x/".as_slice())]);
    assert_eq!(unopened_dirs(b"warning: could not open directory 'cut"), [None]);
    assert!(unopened_dirs(b"").is_empty());
}

/// Re-review N1: a directory git names that can't be found again fails the listing.
#[test]
fn a_named_directory_that_cannot_be_found_fails_closed() {
    use std::os::unix::fs::PermissionsExt;
    let d = repo();
    let p = d.path();
    // Unreadable, and its name has `': ` in it: git's warning can't be cut at the right place.
    let odd = p.join("tests/x': y");
    fs::create_dir_all(&odd).unwrap();
    fs::write(odd.join("EvilTest.php"), "e").unwrap();
    fs::set_permissions(&odd, fs::Permissions::from_mode(0o000)).unwrap();
    let r = ls(p, &["--exclude-standard"], &["tests".into()]);
    fs::set_permissions(&odd, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(r.is_err(), "{r:?}");
}

/// Final review I2: a directory the command made read-only (or unreadable) doesn't keep
/// the files planted in it.
#[test]
fn a_readonly_directory_does_not_keep_planted_files() {
    use std::os::unix::fs::PermissionsExt;
    let d = repo();
    let p = d.path();
    let s = take(p, &ro(&["tests"]), false, &[]);
    fs::create_dir_all(p.join("tests/sub")).unwrap();
    fs::write(p.join("tests/sub/EvilTest.php"), "e").unwrap();
    fs::set_permissions(p.join("tests/sub"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::create_dir_all(p.join("tests/hid")).unwrap();
    fs::write(p.join("tests/hid/Evil2Test.php"), "e").unwrap();
    fs::set_permissions(p.join("tests/hid"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::remove_file(p.join("tests/a.php")).unwrap();
    fs::set_permissions(p.join("tests"), fs::Permissions::from_mode(0o555)).unwrap();
    let (changed, err) = s.restore(p);
    for dir in ["tests", "tests/sub", "tests/hid"] {
        if p.join(dir).exists() { fs::set_permissions(p.join(dir), fs::Permissions::from_mode(0o755)).unwrap(); }
    }
    assert!(err.is_none(), "{err:?}");
    assert_eq!(changed, ["tests/a.php", "tests/hid/Evil2Test.php", "tests/sub/EvilTest.php"]);
    assert!(!p.join("tests/sub/EvilTest.php").exists() && !p.join("tests/hid/Evil2Test.php").exists());
    assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
}

/// Final review I2: a file name that isn't UTF-8 doesn't stop the restore.
#[test]
fn a_non_utf8_name_is_restored_too() {
    use std::os::unix::ffi::OsStrExt;
    let d = repo();
    let p = d.path();
    let odd = p.join("tests").join(std::ffi::OsStr::from_bytes(b"Evil\xffTest.php"));
    fs::write(&odd, "kept").unwrap();
    let s = take(p, &ro(&["tests"]), false, &[]);
    fs::write(&odd, "changed").unwrap();
    fs::write(p.join("tests").join(std::ffi::OsStr::from_bytes(b"New\xfeTest.php")), "e").unwrap();
    fs::write(p.join("tests/a.php"), "X").unwrap();
    let changed = ok(s.restore(p));
    assert_eq!(changed.len(), 3, "{changed:?}");
    assert!(changed.contains(&"tests/a.php".to_string()));
    assert_eq!(fs::read_to_string(&odd).unwrap(), "kept");
    assert!(!p.join("tests").join(std::ffi::OsStr::from_bytes(b"New\xfeTest.php")).exists());
    assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
}

/// Final review I2: when git can't list, what `take` saw is still put back.
#[test]
fn a_listing_error_still_restores_what_take_saw() {
    let d = repo();
    let p = d.path();
    let s = take(p, &ro(&["tests"]), false, &[]);
    fs::write(p.join("tests/a.php"), "X").unwrap();
    let index = fs::read(p.join(".git/index")).unwrap();
    fs::write(p.join(".git/index"), "garbage").unwrap();
    let (changed, err) = s.restore(p);
    fs::write(p.join(".git/index"), index).unwrap();
    assert_eq!(changed, ["tests/a.php"]);
    assert!(format!("{:#}", err.unwrap()).contains("listing"));
    assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
}

/// Final review I3: a write right after `take` that keeps the size (and maybe every
/// timestamp, within one tick) is still caught: such a file is compared by its bytes.
#[test]
fn a_same_size_write_right_after_take_is_caught() {
    let d = repo();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::write(d.path().join("tests/a.php"), "Z").unwrap();
    assert_eq!(ok(s.restore(d.path())), ["tests/a.php"]);
    assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    // Rewritten with the same bytes: a new inode, nothing to report.
    fs::remove_file(d.path().join("tests/a.php")).unwrap();
    fs::write(d.path().join("tests/a.php"), "A").unwrap();
    assert!(ok(s.restore(d.path())).is_empty());
}

/// Final review I3: the bytes live in a private store outside the worktree, not in memory;
/// a file whose `lstat` is unchanged (and not racy) is never read; the store goes with the snapshot.
#[test]
fn unchanged_files_are_not_read_and_the_store_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let d = repo();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let at = store();
    let s = super::super::take(d.path(), &ro(&["tests"]), false, &[], &at).unwrap();
    assert_eq!(fs::metadata(&at).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(!at.starts_with(d.path()));
    // Spoil every copy: an unchanged file is judged by its lstat alone.
    for e in fs::read_dir(&at).unwrap() { fs::write(e.unwrap().path(), "spoiled").unwrap(); }
    assert!(ok(s.restore(d.path())).is_empty());
    drop(s);
    assert!(!at.exists());
    assert!(super::super::take(d.path(), &[], false, &[], &d.path().join("store")).is_err(), "a store in the worktree");
}

/// Final review I3: ignored trees (vendor/) aren't walked for ignore files.
#[test]
fn ignored_trees_are_not_walked() {
    let d = repo();
    let p = d.path();
    fs::write(p.join(".gitignore"), "tests/_output/\nvendor/\n").unwrap();
    fs::create_dir_all(p.join("vendor/pkg")).unwrap();
    fs::write(p.join("vendor/pkg/.gitignore"), "*\n").unwrap();
    let s = take(p, &[], true, &[]);
    assert!(!s.files.keys().any(|k| k.starts_with("vendor")), "{:?}", s.files.keys().collect::<Vec<_>>());
    assert!(ro_ignore_files(p, &[], true, &[]).unwrap().iter().all(|k| !k.starts_with("vendor")));
}

/// Grill C-I1: a file the take-time rules hide (planted since, or there all along) that a
/// change to a writable rule file un-ignores is removed: git would commit it. Ignored files
/// nobody un-ignored stay.
#[test]
fn a_file_unignored_after_take_is_removed() {
    let d = repo();
    let p = d.path();
    fs::write(p.join(".gitignore"), "tests/_output/\ntests/Gen*\n").unwrap();
    fs::create_dir_all(p.join("tests/_output")).unwrap();
    fs::write(p.join("tests/_output/old.log"), "o").unwrap();
    let s = take(p, &ro(&["tests"]), false, &[]);
    fs::write(p.join("tests/GenEvilTest.php"), "e").unwrap();
    fs::write(p.join(".gitignore"), "").unwrap();
    assert_eq!(ok(s.restore(p)), ["tests/GenEvilTest.php", "tests/_output/old.log"]);
    assert!(!p.join("tests/GenEvilTest.php").exists() && !p.join("tests/_output/old.log").exists());
    assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), "", "a writable rule file is the agent's");
    fs::write(p.join(".gitignore"), "tests/_output/\n").unwrap();
    fs::write(p.join("tests/_output/new.log"), "n").unwrap();
    assert!(ok(s.restore(p)).is_empty());
    assert!(p.join("tests/_output/new.log").exists());
}

/// Grill round 1, C (implementer): git-ignored test files are guarded too: a pre-existing
/// one overwritten goes back, a new one under an existing rule (in an ignored directory or
/// not) goes, also one an ignore rule the implementer added hides.
#[test]
fn ignored_test_files_are_guarded() {
    let d = go_repo();
    let p = d.path();
    fs::write(p.join(".gitignore"), "vendor/\ngen_test.go\n").unwrap();
    fs::write(p.join("gen_test.go"), "GEN").unwrap();
    fs::create_dir_all(p.join("vendor/x")).unwrap();
    fs::write(p.join("vendor/x/v.go"), "V").unwrap();
    git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
    let s = take(p, &[glob()], false, &[]);
    fs::write(p.join("gen_test.go"), "forbidden").unwrap();
    fs::write(p.join("vendor/x/zz_test.go"), "planted").unwrap();
    fs::write(p.join("vendor/x/v.go"), "theirs to change").unwrap();
    fs::write(p.join(".gitignore"), "vendor/\ngen_test.go\nzz_test.go\n").unwrap();
    fs::write(p.join("zz_test.go"), "planted").unwrap();
    assert_eq!(ok(s.restore(p)), [".gitignore", "gen_test.go", "vendor/x/zz_test.go", "zz_test.go"]);
    assert_eq!(fs::read_to_string(p.join("gen_test.go")).unwrap(), "GEN");
    assert!(!p.join("vendor/x/zz_test.go").exists() && !p.join("zz_test.go").exists());
    assert_eq!(fs::read_to_string(p.join("vendor/x/v.go")).unwrap(), "theirs to change", "not a test file");
}

/// Grill round 1, C (test author): ignored files outside the ignored directories there at
/// take are guarded, also in a new ignored directory; its own ignored test files stay.
#[test]
fn ignored_source_files_are_guarded() {
    let d = go_repo();
    let p = d.path();
    fs::write(p.join(".gitignore"), "vendor/\n*.gen.go\nout/\nlocal.go\nlocal_test.go\n").unwrap();
    fs::write(p.join("local.go"), "L").unwrap();
    git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
    let s = take(p, &[], true, &[glob()]);
    fs::write(p.join("local.go"), "forbidden").unwrap();
    fs::write(p.join("pkg/x.gen.go"), "planted").unwrap();
    fs::create_dir_all(p.join("out/deep")).unwrap();
    fs::write(p.join("out/deep/y.go"), "planted").unwrap();
    fs::write(p.join("local_test.go"), "its own").unwrap();
    assert_eq!(ok(s.restore(p)), ["local.go", "out/deep/y.go", "pkg/x.gen.go"]);
    assert_eq!(fs::read_to_string(p.join("local.go")).unwrap(), "L");
    assert!(!p.join("pkg/x.gen.go").exists() && !p.join("out/deep/y.go").exists());
    assert_eq!(fs::read_to_string(p.join("local_test.go")).unwrap(), "its own");
}

/// Grill round 2, item 1: in a new ignored directory only the protected additions go; the
/// test author's own test files there stay.
#[test]
fn a_new_ignored_directory_keeps_the_test_authors_tests() {
    let d = go_repo();
    let p = d.path();
    fs::write(p.join(".gitignore"), "vendor/\nout/\n").unwrap();
    git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
    let s = take(p, &[], true, &[glob()]);
    fs::create_dir_all(p.join("out/deep")).unwrap();
    fs::write(p.join("out/new_test.go"), "allowed").unwrap();
    fs::write(p.join("out/deep/x.go"), "forbidden").unwrap();
    assert_eq!(ok(s.restore(p)), ["out/deep/x.go"]);
    assert_eq!(fs::read_to_string(p.join("out/new_test.go")).unwrap(), "allowed");
    assert!(!p.join("out/deep/x.go").exists());
}

/// Grill round 2, item 2: a directory git can't open doesn't hide what's in it from the
/// glob guard's listing of ignored files: unlocked and listed again, as for `list`.
#[test]
fn an_unreadable_ignored_directory_hides_nothing() {
    use std::os::unix::fs::PermissionsExt;
    for implementer in [true, false] {
        let d = go_repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "vendor/\nout/\n").unwrap();
        fs::create_dir_all(p.join("vendor")).unwrap();
        fs::write(p.join("vendor/v.go"), "V").unwrap();
        git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
        let s = if implementer { take(p, &[glob()], false, &[]) } else { take(p, &[], true, &[glob()]) };
        let (dir, file) = if implementer { ("vendor/locked", "vendor/locked/evil_test.go") } else { ("out/locked", "out/locked/evil.go") };
        fs::create_dir_all(p.join(dir)).unwrap();
        fs::write(p.join(file), "planted").unwrap();
        fs::set_permissions(p.join(dir), fs::Permissions::from_mode(0o000)).unwrap();
        let changed = ok(s.restore(p));
        assert!(changed.contains(&file.to_string()), "{implementer}: {changed:?}");
        assert!(!p.join(file).exists(), "{implementer}");
    }
}

/// Grill round 1, D: a new nested repository can't hide test files from a glob guard; one
/// there at take is left as it is (as for directory paths).
#[test]
fn a_nested_repository_cannot_hide_test_files() {
    let d = go_repo();
    let p = d.path();
    fs::create_dir_all(p.join("old")).unwrap();
    git_in(&p.join("old"), &["init", "-q"]);
    let s = take(p, &[glob()], false, &[]);
    fs::create_dir_all(p.join("evil")).unwrap();
    git_in(&p.join("evil"), &["init", "-q"]);
    fs::write(p.join("evil/a_test.go"), "planted").unwrap();
    git_in(&p.join("evil"), &["add", "."]);
    git_in(&p.join("evil"), &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x"]);
    assert_eq!(ok(s.restore(p)), ["evil"]);
    assert!(!p.join("evil").exists() && p.join("old/.git").exists());
}

/// Grill round 1, H: a mode-only change to a test file goes back.
#[test]
fn a_permission_change_goes_back() {
    use std::os::unix::fs::PermissionsExt;
    let d = go_repo();
    let p = d.path();
    let before = fs::metadata(p.join("a_test.go")).unwrap().permissions().mode();
    let s = take(p, &[glob()], false, &[]);
    fs::set_permissions(p.join("a_test.go"), fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(ok(s.restore(p)), ["a_test.go"]);
    assert_eq!(fs::metadata(p.join("a_test.go")).unwrap().permissions().mode(), before);
}

/// Fail closed: what no pathspec can express is refused, never guarded less.
#[test]
fn glob_scopes_that_cant_be_guarded_are_refused() {
    let d = go_repo();
    let all_but = || WsPath::AllBut("**/*_test.go".into());
    assert!(super::super::take(d.path(), &[all_but(), "docs".into()], false, &[], &store()).is_err());
    assert!(super::super::take(d.path(), &[], true, &[all_but()], &store()).is_err());
}

/// Grill round 2: the walk for special rule files never enters a tree that was ignored at
/// take time: it neither chmods a locked directory there nor removes anything in it.
#[test]
fn ignored_trees_are_left_alone() {
    use std::os::unix::fs::PermissionsExt;
    let d = repo();
    let p = d.path();
    fs::create_dir_all(p.join("tests/_output/locked")).unwrap();
    fs::set_permissions(p.join("tests/_output/locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let s = take(p, &ro(&["tests"]), false, &[]);
    mkfifo(&p.join("tests/_output/.gitignore"));
    let (tx, rx) = std::sync::mpsc::channel();
    let w = p.to_path_buf();
    std::thread::spawn(move || { let r = s.restore(&w); let _ = tx.send(r); });
    let r = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("restore hung");
    let mode = fs::metadata(p.join("tests/_output/locked")).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(p.join("tests/_output/locked"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(ok(r).is_empty());
    assert_eq!(mode, 0o000, "an ignored directory was chmod'ed");
    assert!(fs::symlink_metadata(p.join("tests/_output/.gitignore")).is_ok(), "a file in an ignored tree was removed");
}

/// Grill round 3, item 1: a glob guard leaves the ignored trees there at take alone too: a
/// directory in one that can't be opened is never chmod'ed (one the user can't chmod, a
/// root-owned 0700 cache, would fail every job), for both roles, at take and restore.
#[test]
fn ignored_trees_are_left_alone_by_glob_guards() {
    use std::os::unix::fs::PermissionsExt;
    for implementer in [true, false] {
        let d = go_repo(); // `.gitignore`: vendor/
        let p = d.path();
        fs::create_dir_all(p.join("vendor/locked")).unwrap();
        fs::write(p.join("vendor/locked/l_test.go"), "L").unwrap();
        fs::set_permissions(p.join("vendor/locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let s = if implementer { take(p, &[glob()], false, &[]) } else { take(p, &[], true, &[glob()]) };
        fs::write(p.join("a.go"), "x").unwrap();
        fs::write(p.join("a_test.go"), "x").unwrap();
        let r = s.restore(p);
        let mode = fs::metadata(p.join("vendor/locked")).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(p.join("vendor/locked"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(ok(r), [if implementer { "a_test.go" } else { "a.go" }]);
        assert_eq!(mode, 0o000, "{implementer}: an ignored directory there at take was chmod'ed");
    }
}

/// Grill round 3, item 2: an ignored directory there at take is left out by its name's
/// bytes, not a lossy rendering of them: one whose name isn't UTF-8, holding a file nobody
/// can read, doesn't stop the test author's guard (with the UTF-8 control).
#[test]
fn an_ignored_directory_with_a_non_utf8_name_stays_opaque() {
    use std::os::unix::fs::PermissionsExt;
    for name in [&b"cache\xff"[..], &b"cachex"[..]] {
        let d = go_repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "cache*/\n").unwrap();
        git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
        let dir = p.join(OsStr::from_bytes(name));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("blocked.go"), "B").unwrap();
        fs::set_permissions(dir.join("blocked.go"), fs::Permissions::from_mode(0o000)).unwrap();
        let s = super::super::take(p, &[], true, &[glob()], &store()).unwrap_or_else(|e| panic!("{name:?}: {e:#}"));
        fs::write(p.join("a.go"), "x").unwrap();
        assert_eq!(ok(s.restore(p)), ["a.go"], "{name:?}");
    }
}

/// Grill round 4, R4-M1 (b): an ignored file the test author's guard can't read (a root
/// 0600 `logs/app.log` behind a Laravel-style `logs/.gitignore`) fails the take with its path.
#[test]
fn an_unreadable_file_at_take_is_named() {
    use std::os::unix::fs::PermissionsExt;
    let d = go_repo();
    let p = d.path();
    fs::create_dir_all(p.join("logs")).unwrap();
    fs::write(p.join("logs/.gitignore"), "*\n!.gitignore\n").unwrap();
    git_in(p, &["add", "-A"]);
    git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "logs"]);
    fs::write(p.join("logs/app.log"), "L").unwrap();
    fs::set_permissions(p.join("logs/app.log"), fs::Permissions::from_mode(0o000)).unwrap();
    let e = super::super::take(p, &[], true, &[glob()], &store()).err().expect("unreadable");
    fs::set_permissions(p.join("logs/app.log"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(format!("{e:#}").contains("logs/app.log"), "{e:#}");
}

/// A new `.gitignore` that hides itself hides another one under it, which hides itself and a file.
#[test]
fn a_chain_of_hiding_ignore_files_is_removed() {
    let d = repo();
    let p = d.path();
    let s = take(p, &ro(&["tests"]), false, &[]);
    fs::create_dir_all(p.join("tests/sub")).unwrap();
    fs::write(p.join("tests/.gitignore"), "*\n").unwrap();
    fs::write(p.join("tests/sub/.gitignore"), "*\n").unwrap();
    fs::write(p.join("tests/sub/evil.php"), "e").unwrap();
    assert_eq!(ok(s.restore(p)), ["tests/.gitignore", "tests/sub/.gitignore", "tests/sub/evil.php"]);
    assert!(!p.join("tests/sub/evil.php").exists());
    // The same behind an ignore rule outside the read-only paths (the root `.gitignore`).
    let root = fs::read_to_string(p.join(".gitignore")).unwrap();
    fs::write(p.join(".gitignore"), format!("{root}tests/sub/\n")).unwrap();
    fs::write(p.join("tests/sub/.gitignore"), "*\n").unwrap();
    fs::write(p.join("tests/sub/evil.php"), "e").unwrap();
    assert_eq!(ok(s.restore(p)), ["tests/sub/.gitignore", "tests/sub/evil.php"]);
    assert!(!p.join("tests/sub/evil.php").exists());
}
