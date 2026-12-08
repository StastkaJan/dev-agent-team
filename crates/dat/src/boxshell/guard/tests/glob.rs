use super::*;

/// Glob layouts spec §5.3, the implementer (`readonly: [Glob]`): every change to a test
/// file goes back, at any depth; its source work stays. Rule files are the whole tree's: a
/// new `.gitignore` anywhere can't hide a new test file.
#[test]
fn a_glob_readonly_path_guards_the_test_files() {
    let d = go_repo();
    let p = d.path();
    let s = take(p, &[glob()], false, &[]);
    fs::write(p.join("a_test.go"), "X").unwrap();
    fs::remove_file(p.join("pkg/b_test.go")).unwrap();
    fs::create_dir_all(p.join("pkg/n/m")).unwrap();
    fs::write(p.join("pkg/n/m/new_test.go"), "N").unwrap();
    fs::rename(p.join("a_test.go"), p.join("moved.go")).unwrap();
    fs::write(p.join("pkg/.gitignore"), "hidden_test.go\n").unwrap();
    fs::write(p.join("pkg/hidden_test.go"), "H").unwrap();
    fs::write(p.join("a.go"), "src work").unwrap();
    fs::write(p.join("pkg/new.go"), "new src").unwrap();
    fs::rename(p.join("pkg/b.go"), p.join("pkg/c.go")).unwrap();
    assert_eq!(ok(s.restore(p)), ["a_test.go", "pkg/.gitignore", "pkg/b_test.go", "pkg/hidden_test.go", "pkg/n/m/new_test.go"]);
    assert_eq!(fs::read_to_string(p.join("a_test.go")).unwrap(), "AT");
    assert_eq!(fs::read_to_string(p.join("pkg/b_test.go")).unwrap(), "BT");
    assert!(!p.join("pkg/n/m/new_test.go").exists() && !p.join("pkg/hidden_test.go").exists() && !p.join("pkg/.gitignore").exists());
    for (f, c) in [("a.go", "src work"), ("pkg/new.go", "new src"), ("pkg/c.go", "B"), ("moved.go", "X")] {
        assert_eq!(fs::read_to_string(p.join(f)).unwrap(), c, "{f} is the implementer's");
    }
    assert!(!p.join("pkg/b.go").exists());
    // The root `.gitignore` is guarded too: one that ignores the tests can't hide an edit.
    let s = take(p, &[glob()], false, &[]);
    fs::write(p.join(".gitignore"), "vendor/\n*_test.go\n").unwrap();
    fs::write(p.join("a_test.go"), "Y").unwrap();
    assert_eq!(ok(s.restore(p)), [".gitignore", "a_test.go"]);
    assert_eq!(fs::read_to_string(p.join("a_test.go")).unwrap(), "AT");
}

/// Glob layouts spec §5.3, the test author (`whole: true, except: [Glob]`, which
/// `AllBut(g)` read-only is too): every change to a non-test file goes back; its test work
/// stays.
#[test]
fn every_file_but_the_glob_is_guarded() {
    for form in [(vec![], true, vec![glob()]), (vec![WsPath::AllBut("**/*_test.go".into())], false, vec![])] {
        let d = go_repo();
        let p = d.path();
        let s = take(p, &form.0, form.1, &form.2);
        fs::write(p.join("a.go"), "X").unwrap();
        fs::remove_file(p.join("pkg/b.go")).unwrap();
        fs::create_dir_all(p.join("pkg/n/m")).unwrap();
        fs::write(p.join("pkg/n/m/new.go"), "N").unwrap();
        fs::rename(p.join("a.go"), p.join("a2_test.go")).unwrap();
        fs::write(p.join("pkg/.gitignore"), "hidden.go\n").unwrap();
        fs::write(p.join("pkg/hidden.go"), "H").unwrap();
        fs::write(p.join("a_test.go"), "test work").unwrap();
        fs::write(p.join("pkg/n/m/new_test.go"), "new test").unwrap();
        fs::rename(p.join("pkg/b_test.go"), p.join("pkg/c_test.go")).unwrap();
        assert_eq!(ok(s.restore(p)), ["a.go", "pkg/.gitignore", "pkg/b.go", "pkg/hidden.go", "pkg/n/m/new.go"], "{form:?}");
        assert_eq!(fs::read_to_string(p.join("a.go")).unwrap(), "A");
        assert_eq!(fs::read_to_string(p.join("pkg/b.go")).unwrap(), "B");
        assert!(!p.join("pkg/n/m/new.go").exists() && !p.join("pkg/hidden.go").exists() && !p.join("pkg/.gitignore").exists());
        for (f, c) in [("a_test.go", "test work"), ("pkg/n/m/new_test.go", "new test"), ("pkg/c_test.go", "BT"), ("a2_test.go", "X")] {
            assert_eq!(fs::read_to_string(p.join(f)).unwrap(), c, "{f} is the test author's");
        }
        assert!(!p.join("pkg/b_test.go").exists());
    }
}
