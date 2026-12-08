use super::*;

#[test]
fn reverts_edits_to_readonly_files() {
    let d = repo();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::write(d.path().join("tests/a.php"), "X").unwrap();
    assert_eq!(ok(s.restore(d.path())), ["tests/a.php"]);
    assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
}

#[test]
fn removes_new_and_restores_deleted() {
    let d = repo();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::write(d.path().join("tests/n.php"), "N").unwrap();
    fs::remove_file(d.path().join("tests/a.php")).unwrap();
    assert_eq!(ok(s.restore(d.path())), ["tests/a.php", "tests/n.php"]);
    assert!(!d.path().join("tests/n.php").exists());
    assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
}

#[test]
fn ignores_ignored_and_writable_paths() {
    let d = repo();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::create_dir_all(d.path().join("tests/_output")).unwrap();
    fs::write(d.path().join("tests/_output/x"), "x").unwrap();
    fs::write(d.path().join("src/b.php"), "changed").unwrap();
    assert!(ok(s.restore(d.path())).is_empty());
    assert!(d.path().join("tests/_output/x").exists());
    assert_eq!(fs::read_to_string(d.path().join("src/b.php")).unwrap(), "changed");
}

#[test]
fn whole_tree_for_ro_roles() {
    let d = repo();
    let s = take(d.path(), &[], true, &[]);
    fs::write(d.path().join("src/b.php"), "X").unwrap();
    assert_eq!(ok(s.restore(d.path())), ["src/b.php"]);
    assert_eq!(fs::read_to_string(d.path().join("src/b.php")).unwrap(), "B");
}

#[test]
fn whole_tree_except_writable() {
    let d = repo();
    let p = d.path();
    fs::create_dir_all(p.join("tests/qa")).unwrap();
    fs::write(p.join("tests/qa/old.php"), "O").unwrap();
    let s = take(p, &[], true, &ro(&["tests/qa"]));
    fs::write(p.join("tests/qa/new.php"), "N").unwrap();
    fs::write(p.join("tests/qa/old.php"), "changed").unwrap();
    fs::write(p.join("tests/qa/.gitignore"), "*\n").unwrap();
    fs::write(p.join("tests/a.php"), "X").unwrap();
    fs::write(p.join("src/new.php"), "N").unwrap();
    assert_eq!(ok(s.restore(p)), ["src/new.php", "tests/a.php"]);
    assert_eq!(fs::read_to_string(p.join("tests/qa/old.php")).unwrap(), "changed");
    assert!(p.join("tests/qa/new.php").exists() && p.join("tests/qa/.gitignore").exists());
    assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
}

#[test]
fn binary_files_round_trip() {
    let d = repo();
    let bin = vec![0u8, 1, 0, 255, 0, 7];
    fs::write(d.path().join("tests/bin.dat"), &bin).unwrap();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::write(d.path().join("tests/bin.dat"), [9u8, 0, 0]).unwrap();
    assert_eq!(ok(s.restore(d.path())), ["tests/bin.dat"]);
    assert_eq!(fs::read(d.path().join("tests/bin.dat")).unwrap(), bin);
}

#[test]
fn restores_mode_symlinks_and_pre_deleted() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let d = repo();
    let p = d.path();
    fs::remove_file(p.join("tests/a.php")).unwrap(); // tracked but already gone: stays gone
    fs::write(p.join("tests/run.sh"), "#!/bin/sh").unwrap();
    fs::set_permissions(p.join("tests/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("run.sh", p.join("tests/link")).unwrap();
    let s = take(p, &ro(&["tests"]), false, &[]);
    fs::write(p.join("tests/a.php"), "back").unwrap();
    fs::set_permissions(p.join("tests/run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(p.join("tests/link")).unwrap();
    fs::write(p.join("tests/real"), "secret").unwrap();
    symlink("real", p.join("tests/link")).unwrap();
    assert_eq!(ok(s.restore(p)), ["tests/a.php", "tests/link", "tests/real", "tests/run.sh"]);
    assert!(!p.join("tests/a.php").exists());
    assert_eq!(fs::metadata(p.join("tests/run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::read_link(p.join("tests/link")).unwrap(), Path::new("run.sh"));
}

#[test]
fn new_file_hidden_by_root_gitignore_is_removed() {
    let d = repo();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::write(d.path().join("tests/evil.php"), "e").unwrap();
    let mut g = fs::read_to_string(d.path().join(".gitignore")).unwrap();
    g.push_str("tests/evil.php\n");
    fs::write(d.path().join(".gitignore"), &g).unwrap();
    assert_eq!(ok(s.restore(d.path())), ["tests/evil.php"]);
    assert!(!d.path().join("tests/evil.php").exists());
    assert_eq!(fs::read_to_string(d.path().join(".gitignore")).unwrap(), g);
}

#[test]
fn new_file_hidden_by_info_exclude_is_removed() {
    let d = repo();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::write(d.path().join("tests/evil.php"), "e").unwrap();
    fs::create_dir_all(d.path().join(".git/info")).unwrap();
    fs::write(d.path().join(".git/info/exclude"), "evil.php\n").unwrap();
    assert_eq!(ok(s.restore(d.path())), ["tests/evil.php"]);
    assert!(!d.path().join("tests/evil.php").exists());
    assert_eq!(fs::read_to_string(d.path().join(".git/info/exclude")).unwrap(), "evil.php\n");
}

/// The common git dir's `info/exclude` is shared with the user's checkout and every other
/// run, and out of the box's reach: restore never renames or rewrites it.
#[test]
fn a_linked_worktree_never_touches_the_common_info_exclude() {
    use std::os::unix::fs::MetadataExt;
    let d = repo();
    let links = tempfile::tempdir().unwrap();
    let wt = links.path().join("wt");
    assert!(Command::new("git").arg("-C").arg(d.path()).args(["worktree", "add", "-q"]).arg(&wt).status().unwrap().success());
    let info = d.path().join(".git/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("exclude"), "local-notes\n").unwrap();
    let s = take(&wt, &ro(&["tests"]), false, &[]);
    fs::write(wt.join("tests/a.php"), "X").unwrap();
    let (dir_before, file_before) = (fs::metadata(&info).unwrap(), fs::metadata(info.join("exclude")).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(ok(s.restore(&wt)), ["tests/a.php"]);
    let (dir_after, file_after) = (fs::metadata(&info).unwrap(), fs::metadata(info.join("exclude")).unwrap());
    assert_eq!((dir_after.mtime(), dir_after.mtime_nsec()), (dir_before.mtime(), dir_before.mtime_nsec()), "info/ was written to");
    assert_eq!((file_after.ctime(), file_after.ctime_nsec(), file_after.ino()), (file_before.ctime(), file_before.ctime_nsec(), file_before.ino()),
        "info/exclude was renamed or rewritten");
    assert_eq!(fs::read_to_string(info.join("exclude")).unwrap(), "local-notes\n");
    assert_eq!(fs::read_dir(&info).unwrap().count(), 1);
}

#[test]
fn self_ignoring_gitignore_under_readonly_is_reverted() {
    let d = repo();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::write(d.path().join("tests/.gitignore"), "*\n").unwrap();
    fs::write(d.path().join("tests/x.php"), "x").unwrap();
    assert_eq!(ok(s.restore(d.path())), ["tests/.gitignore", "tests/x.php"]);
    assert!(!d.path().join("tests/.gitignore").exists() && !d.path().join("tests/x.php").exists());
}

#[test]
fn unreadable_file_does_not_stop_restore() {
    use std::os::unix::fs::PermissionsExt;
    let d = repo();
    fs::write(d.path().join("tests/b.php"), "B").unwrap();
    let s = take(d.path(), &ro(&["tests"]), false, &[]);
    fs::set_permissions(d.path().join("tests/a.php"), fs::Permissions::from_mode(0o0)).unwrap();
    fs::write(d.path().join("tests/b.php"), "X").unwrap();
    assert_eq!(ok(s.restore(d.path())), ["tests/a.php", "tests/b.php"]);
    assert_eq!(fs::read_to_string(d.path().join("tests/b.php")).unwrap(), "B");
    assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
}

/// Every regular file under `dir` (no symlinks followed) holding `needle`.
fn files_holding(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut hits = vec![];
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let t = fs::symlink_metadata(&p).unwrap().file_type();
        if t.is_dir() { hits.extend(files_holding(&p, needle)); }
        else if t.is_file() && fs::read(&p).unwrap().windows(needle.len()).any(|w| w == needle) { hits.push(p); }
    }
    hits
}

#[test]
fn a_symlinked_outside_rule_file_never_copies_its_target_in() {
    use std::os::unix::fs::symlink;
    let host = tempfile::tempdir().unwrap();
    fs::write(host.path().join("id_ed25519"), "HOST-PRIVATE-KEY-BYTES").unwrap();
    let d = repo();
    let p = d.path();
    fs::create_dir_all(p.join("backend/tests")).unwrap();
    fs::write(p.join("backend/tests/t.php"), "T").unwrap();
    let s = take(p, &ro(&["backend/tests"]), false, &[]);
    symlink(host.path().join("id_ed25519"), p.join("backend/.gitignore")).unwrap();
    // A symlinked rule file at take time is not read through either.
    let s2 = take(p, &ro(&["backend/tests"]), false, &[]);
    fs::remove_file(p.join("backend/.gitignore")).unwrap();
    fs::write(p.join("backend/.gitignore"), "x\n").unwrap();
    s2.restore(p);
    symlink(host.path().join("id_ed25519"), p.join("backend/.gitignore2")).unwrap();
    fs::remove_file(p.join("backend/.gitignore")).unwrap();
    fs::rename(p.join("backend/.gitignore2"), p.join("backend/.gitignore")).unwrap();
    s.restore(p);
    assert!(files_holding(p, b"HOST-PRIVATE-KEY-BYTES").is_empty());
    assert!(fs::symlink_metadata(p.join("backend/.gitignore")).unwrap().file_type().is_symlink());
}

#[test]
fn never_writes_through_a_symlinked_directory() {
    use std::os::unix::fs::symlink;
    let host = tempfile::tempdir().unwrap();
    let d = repo();
    let p = d.path();
    fs::create_dir_all(p.join("backend/tests")).unwrap();
    fs::write(p.join("backend/tests/t.php"), "T").unwrap();
    let s = take(p, &ro(&["backend/tests"]), false, &[]);
    // `backend` (writable) now points outside the worktree.
    fs::rename(p.join("backend"), p.join("old")).unwrap();
    symlink(host.path(), p.join("backend")).unwrap();
    let (_, err) = s.restore(p);
    assert!(err.is_some());
    assert!(fs::read_dir(host.path()).unwrap().next().is_none(), "wrote outside the worktree");
}

#[test]
fn a_symlinked_worktree_path_works() {
    let d = repo();
    let via = tempfile::tempdir().unwrap();
    let wt = via.path().join("wt");
    std::os::unix::fs::symlink(d.path(), &wt).unwrap();
    let s = take(&wt, &ro(&["tests"]), false, &[]);
    fs::write(wt.join("tests/a.php"), "X").unwrap();
    assert_eq!(ok(s.restore(&wt)), ["tests/a.php"]);
    assert_eq!(fs::read_to_string(wt.join("tests/a.php")).unwrap(), "A");
}

#[test]
fn a_new_nested_repo_under_readonly_is_removed() {
    let d = repo();
    let p = d.path();
    let s = take(p, &ro(&["tests"]), false, &[]);
    assert!(Command::new("git").args(["init", "-q"]).arg(p.join("tests/extra")).status().unwrap().success());
    fs::write(p.join("tests/extra/evil.php"), "e").unwrap();
    assert_eq!(ok(s.restore(p)), ["tests/extra"]);
    assert!(!p.join("tests/extra").exists());
    assert!(ok(s.restore(p)).is_empty());
}

#[test]
fn a_directory_in_place_of_a_file_is_replaced() {
    let d = repo();
    let p = d.path();
    let s = take(p, &ro(&["tests"]), false, &[]);
    fs::remove_file(p.join("tests/a.php")).unwrap();
    fs::create_dir_all(p.join("tests/a.php/x")).unwrap();
    assert!(Command::new("git").args(["init", "-q"]).arg(p.join("tests/a.php")).status().unwrap().success());
    assert_eq!(ok(s.restore(p)), ["tests/a.php"]);
    assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
}

#[test]
fn failed_restore_still_names_what_it_restored() {
    use std::os::unix::fs::symlink;
    let host = tempfile::tempdir().unwrap();
    let d = repo();
    let p = d.path();
    fs::create_dir_all(p.join("backend/tests")).unwrap();
    fs::write(p.join("backend/tests/t.php"), "T").unwrap();
    let s = take(p, &ro(&["tests", "backend/tests"]), false, &[]);
    fs::write(p.join("tests/a.php"), "X").unwrap();
    // `backend` (writable) now points outside the worktree: never written through.
    fs::rename(p.join("backend"), p.join("old")).unwrap();
    symlink(host.path(), p.join("backend")).unwrap();
    let (changed, err) = s.restore(p);
    assert_eq!(changed, ["tests/a.php"]);
    assert!(err.unwrap().to_string().contains("backend/tests/t.php"));
    assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
}

/// Re-review N1: git prints the name of a directory it can't open raw, newlines and all;
/// the files in one still go.
#[test]
fn an_unreadable_directory_with_a_newline_in_its_name_does_not_hide_files() {
    use std::os::unix::fs::PermissionsExt;
    let d = repo();
    let p = d.path();
    let s = take(p, &ro(&["tests"]), false, &[]);
    let odd = p.join("tests/a\nb");
    fs::create_dir_all(&odd).unwrap();
    fs::write(odd.join("EvilTest.php"), "e").unwrap();
    fs::set_permissions(&odd, fs::Permissions::from_mode(0o000)).unwrap();
    let (changed, err) = s.restore(p);
    if odd.exists() { fs::set_permissions(&odd, fs::Permissions::from_mode(0o755)).unwrap(); }
    assert!(err.is_none(), "{err:?}");
    assert_eq!(changed, ["tests/a\nb/EvilTest.php"]);
    assert!(!odd.join("EvilTest.php").exists());
}
