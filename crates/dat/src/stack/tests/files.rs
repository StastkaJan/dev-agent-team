use super::*;

#[test]
fn check_ignore_exit_128_is_an_error_not_unignored() {
    assert!(ignore_verdict(Some(0), "", "a").is_ok());
    assert!(ignore_verdict(Some(1), "", "a").unwrap_err().to_string().contains("is not ignored"));
    let e = ignore_verdict(Some(128), "fatal: not a git repository\n", ".env").unwrap_err().to_string();
    assert_eq!(e, "git check-ignore failed for \".env\": fatal: not a git repository");
}

#[test]
fn mount_flags() {
    assert!(mount_flags_ok("rw,nosuid,nodev,relatime"));
    assert!(!mount_flags_ok("rw,relatime,seclabel,compress=zstd:1"));
    assert!(!mount_flags_ok("rw,nosuid"));
}

#[test]
fn mapped_file_mounts_from_its_own_source() {
    let (_t, src, wt, from) = mapped_fixture(true, true, 0o600);
    let got = resolve_files(&src, &wt, &mapped_stack(&[(".env.local", &from)])).unwrap();
    assert_eq!(got, [(from, ".env.local".to_string())]);
}

#[test]
fn mapped_file_must_be_ignored() {
    let (_t, src, wt, from) = mapped_fixture(false, false, 0o600);
    let err = resolve_files(&src, &wt, &mapped_stack(&[(".env.local", &from)])).unwrap_err().to_string();
    assert!(err.contains(".env.local") && err.contains("not ignored"), "{err}");
}

#[test]
fn mapped_file_mode_checked() {
    let (_t, src, wt, from) = mapped_fixture(true, true, 0o644);
    assert!(resolve_files(&src, &wt, &mapped_stack(&[(".env.local", &from)])).unwrap_err().to_string().contains("0600"));
}

#[test]
fn mapped_file_without_checkout_copy() {
    let (_t, src, wt, from) = mapped_fixture(true, false, 0o400);
    let got = resolve_files(&src, &wt, &mapped_stack(&[(".env.local", &from)])).unwrap();
    assert_eq!(got, [(from, ".env.local".to_string())]);
}

#[test]
fn mapped_file_from_must_be_absolute() {
    let (_t, src, wt, _) = mapped_fixture(true, true, 0o600);
    let err = resolve_files(&src, &wt, &mapped_stack(&[(".env.local", Path::new("rel/box.env"))])).unwrap_err().to_string();
    assert!(err.contains(".env.local") && err.contains("absolute"), "{err}");
}

#[test]
fn files_must_be_ignored_regular_files() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, wt) = (tmp.path().join("src"), tmp.path().join("wt"));
    for d in [&src, &wt] {
        std::fs::create_dir_all(d.join("backend/src/a/config")).unwrap();
        git_in(d, &["init", "-q"]);
        std::fs::write(d.join(".gitignore"), ".env\n*.local.neon\n").unwrap();
    }
    std::fs::write(src.join(".env"), "SECRET=1").unwrap();
    std::fs::write(src.join("backend/src/a/config/config.local.neon"), "x").unwrap();
    std::fs::write(src.join("tracked.txt"), "t").unwrap();
    let got = resolve_files(&src, &wt, &stk(&[".env", "backend/src/*/config/config.local.neon"])).unwrap();
    let rels: Vec<&str> = got.iter().map(|(_, r)| r.as_str()).collect();
    assert_eq!(rels, [".env", "backend/src/a/config/config.local.neon"]);
    assert_eq!(got[0].0, src.join(".env"));
    assert!(resolve_files(&src, &wt, &stk(&["tracked.txt"])).unwrap_err().to_string().contains("matched nothing"));
    git_in(&src, &["add", "tracked.txt"]);
    let err = resolve_files(&src, &wt, &stk(&["tracked.txt"])).unwrap_err().to_string();
    assert!(err.contains("tracked by git") && err.contains("remove it from `files:`"), "{err}");
    std::fs::write(wt.join(".gitignore"), "").unwrap(); // the branch no longer ignores it
    assert!(resolve_files(&src, &wt, &stk(&[".env"])).unwrap_err().to_string().contains("not ignored"));
    std::fs::write(wt.join(".gitignore"), ".env\n").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", src.join("link.env")).unwrap();
    std::fs::write(src.join(".gitignore"), ".env\n*.env\n").unwrap();
    std::fs::write(wt.join(".gitignore"), ".env\n*.env\n").unwrap();
    assert!(resolve_files(&src, &wt, &stk(&["link.env"])).unwrap_err().to_string().contains("regular file"));
    // A directory pattern is a pathspec that matches everything ignored below it.
    std::fs::create_dir_all(src.join("vendor")).unwrap();
    std::fs::write(src.join(".gitignore"), ".env\n*.env\nvendor/\n").unwrap();
    std::fs::write(wt.join(".gitignore"), ".env\n*.env\nvendor/\n").unwrap();
    for i in 0..51 { std::fs::write(src.join(format!("vendor/f{i}")), "x").unwrap(); }
    let err = resolve_files(&src, &wt, &stk(&["vendor"])).unwrap_err().to_string();
    assert!(err.contains("files: vendor matched 51 files; list files, not directories"), "{err}");
    assert!(resolve_files(&src, &wt, &stk(&[":(exclude)x"])).unwrap_err().to_string().contains("pathspec"));
}

#[test]
fn source_files_stay_inside_the_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    git_in(&src, &["init", "-q"]);
    std::fs::write(src.join(".gitignore"), ".env\nout\n").unwrap();
    std::fs::write(src.join(".env"), "A=1").unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret"), "s").unwrap();
    std::os::unix::fs::symlink(&outside, src.join("out")).unwrap();
    assert_eq!(resolve_patterns(&src, &[".env".into()]).unwrap(), [(src.join(".env"), ".env".to_string())]);
    assert!(resolve_patterns(&src, &["out/secret".into()]).is_err(), "never through a symlinked directory");
    assert!(resolve_patterns(&src, &["out".into()]).unwrap_err().to_string().contains("regular file"));
    assert!(resolve_patterns(&src, &[]).unwrap().is_empty());
    // Git refuses `out/secret` itself; the canonical check stands behind it.
    let inside = src.canonicalize().unwrap();
    assert!(inside_checkout(&inside, &src.join(".env"), ".env").is_ok());
    let e = inside_checkout(&inside, &src.join("out/secret"), "out/secret").unwrap_err().to_string();
    assert!(e.contains("\"out/secret\" resolves outside"), "{e}");
}

#[test]
fn sweep_script_fixes_owner_and_setuid_without_crossing_mounts() {
    let s = sweep_script(1000, 1000, &["/work"]);
    assert!(s.contains("find /work -xdev ! -user 1000 -exec chown -h 1000:1000 {} +"));
    assert!(s.contains("find /work -xdev -perm /6000 -exec chmod u-s,g-s {} +"));
    assert!(RESET_SCRIPT.contains("&& docker volume prune -af"));
    assert!(!RESET_SCRIPT.contains("; docker"));
    assert_eq!(owner_check_script(1000, &["/work"]), "find /work -xdev ! -user 1000 -print -quit");
    assert_eq!(setuid_check(&["/work"]), "find /work -xdev -perm /6000 -print -quit");
}

#[test]
fn host_dirty_flags_setuid_and_passes_plain_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("plain"), "x").unwrap();
    assert_eq!(host_dirty(dir.path(), unsafe_uid()).unwrap(), None);
    let bad = dir.path().join("suid");
    std::fs::write(&bad, "x").unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o4755)).unwrap();
    assert_eq!(host_dirty(dir.path(), unsafe_uid()).unwrap(), Some(bad.display().to_string()));
    assert!(host_dirty(dir.path(), unsafe_uid() + 1).unwrap().is_some(), "wrong owner is dirty");
}

#[test]
fn placeholder_cleanup_stays_inside_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, outside) = (tmp.path().join("wt"), tmp.path().join("outside"));
    std::fs::create_dir_all(wt.join("config")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(wt.join(".env"), "").unwrap();
    std::fs::write(wt.join("config/local.neon"), "").unwrap();
    std::fs::write(wt.join("kept"), "not empty").unwrap();
    // An agent swapped a parent directory for a symlink to somewhere outside.
    std::fs::write(outside.join("victim"), "").unwrap();
    std::os::unix::fs::symlink(&outside, wt.join("linked")).unwrap();
    // ... or the placeholder itself for a symlink to an empty file outside.
    std::fs::write(outside.join("victim2"), "").unwrap();
    std::os::unix::fs::symlink(outside.join("victim2"), wt.join("leaf.env")).unwrap();
    let rels = [".env", "config/local.neon", "kept", "linked/victim", "leaf.env", "../outside/victim", "missing"].map(String::from);
    remove_placeholders(&wt, &rels);
    assert!(!wt.join(".env").exists() && !wt.join("config/local.neon").exists());
    assert!(wt.join("kept").exists(), "non-empty file removed");
    assert!(outside.join("victim").exists(), "followed a symlinked parent out of the worktree");
    assert!(outside.join("victim2").exists() && wt.join("leaf.env").symlink_metadata().is_ok(), "followed a symlinked placeholder");
}

#[test]
fn worker_boxes_mount_copies_of_the_shipped_files() {
    use crate::executor::ShippedFile;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Outside data/worktrees, so host git needs no pin here.
    let wt = root.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    git_in(&wt, &["init", "-q"]);
    std::fs::write(wt.join(".gitignore"), ".env.local\n").unwrap();
    let files = vec![ShippedFile { rel: ".env.local".into(), size: 6, mode: 0o640, src: PathBuf::new() }];
    crate::worker::files::stage(root, "K-1", &files, b"A=1\nB=").unwrap();
    let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile, files: [.env.local]}").unwrap();
    let shipped = Shipped { staged: crate::worker::files::staged_dir(root, "K-1").unwrap(), files: files.clone(),
        bare: root.join("data/repos/remote/atlas.git"), peer_bares: Default::default() };
    let t = Target { target: None, root: root.into(), key: "K-1".into(), repo_name: "atlas".into(), repo, wt: wt.clone(), base_sha: None,
        boxes: Default::default(), managed: true, sink: noop_sink(), shipped: Some(shipped), peers: vec![] };
    let found = box_files(&t, &checkouts(&t).unwrap()).unwrap().remove(0);
    assert_eq!(found, [(root.join("data/worker/files/K-1/0"), ".env.local".to_string())]);
    let dir = root.join("data/boxes/K-1");
    std::fs::create_dir_all(&dir).unwrap();
    let mounted = mount_files(&t, &dir, &found).unwrap();
    assert_eq!(mounted, [(dir.join("files/0"), ".env.local".to_string())]);
    assert_eq!(std::fs::read(dir.join("files/0")).unwrap(), b"A=1\nB=");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&dir.join("files")), mode(&dir.join("files/0"))), (0o700, 0o640), "the dir is private, the file keeps its mode");
    // A branch that stops ignoring the file gets no box.
    std::fs::write(wt.join(".gitignore"), "").unwrap();
    assert!(box_files(&t, &checkouts(&t).unwrap()).unwrap_err().to_string().contains("not ignored"));
    // Neither does a gate whose manifest isn't what was staged.
    std::fs::write(wt.join(".gitignore"), ".env.local\n").unwrap();
    let mut other = t.clone();
    other.shipped.as_mut().unwrap().files[0].size = 7;
    assert!(box_files(&other, &checkouts(&other).unwrap()).unwrap_err().to_string().contains("not the ones this gate names"));
    // On this machine nothing is copied: the source checkout's files are mounted.
    let here = Target { shipped: None, ..t.clone() };
    assert_eq!(mount_files(&here, &dir, &found).unwrap(), found);
}

/// Codex review: a reused worker box keeps the files it mounted at its start; the laptop
/// has shipped new ones since. Both are scrubbed.
#[test]
fn redaction_covers_what_a_reused_box_mounted() {
    use crate::executor::ShippedFile;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let wt = root.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    git_in(&wt, &["init", "-q"]);
    std::fs::write(wt.join(".gitignore"), ".env.local\n").unwrap();
    let files = vec![ShippedFile { rel: ".env.local".into(), size: 23, mode: 0o640, src: PathBuf::new() }];
    crate::worker::files::stage(root, "K-1", &files, b"TOKEN=old-secret-123456").unwrap();
    let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile, files: [.env.local]}").unwrap();
    let shipped = Shipped { staged: crate::worker::files::staged_dir(root, "K-1").unwrap(), files,
        bare: root.join("data/repos/remote/atlas.git"), peer_bares: Default::default() };
    let t = Target { target: None, root: root.into(), key: "K-1".into(), repo_name: "atlas".into(), repo, wt, base_sha: None,
        boxes: Default::default(), managed: true, sink: noop_sink(), shipped: Some(shipped.clone()), peers: vec![] };
    let dir = box_dir(root, "K-1");
    std::fs::create_dir_all(&dir).unwrap();
    mount_files(&t, &dir, &box_files(&t, &checkouts(&t).unwrap()).unwrap().remove(0)).unwrap();
    crate::worker::files::stage(root, "K-1", &shipped.files, b"TOKEN=new-secret-654321").unwrap();
    let got = box_secrets(&t).unwrap();
    assert!(got.contains(&"old-secret-123456".to_string()) && got.contains(&"new-secret-654321".to_string()), "{got:?}");
}

/// Grill C-M1/X-7: when today's `files:` stop resolving, a running box's output is scrubbed
/// with what it mounted; without a box that is still an error, and so is an unreadable file.
#[test]
fn redaction_falls_back_to_what_the_box_mounted() {
    let (tmp, src, wt, _) = mapped_fixture(true, true, 0o600);
    std::fs::write(src.join(".env.local"), "TOKEN=glpat-abcdefgh12345\n").unwrap();
    let repo: Repo = serde_yaml::from_str(&format!("vcs: local\nsource: {}\nstack: {{compose: c.yml, files: [.env.local]}}", src.display())).unwrap();
    let root = tmp.path().join("root");
    let t = Target { target: None, root: root.clone(), key: "K-2".into(), repo_name: "r".into(), repo, wt: wt.clone(), base_sha: None,
        boxes: Default::default(), managed: true, sink: noop_sink(), shipped: None, peers: vec![] };
    assert_eq!(box_secrets(&t).unwrap(), ["glpat-abcdefgh12345"]);
    std::fs::write(wt.join(".gitignore"), "").unwrap(); // the branch un-ignores it
    assert!(box_secrets(&t).is_err(), "no box: nothing mounted to fall back to");
    std::fs::create_dir_all(box_dir(&root, "K-2")).unwrap();
    std::fs::write(mounted_list(&root, "K-2"), serde_json::to_vec(&[src.join(".env.local")]).unwrap()).unwrap();
    assert_eq!(box_secrets(&t).unwrap(), ["glpat-abcdefgh12345"]);
    assert_eq!(scrub(&root, "K-2", "x glpat-abcdefgh12345 y"), "x [redacted] y");
    std::fs::remove_file(src.join(".env.local")).unwrap();
    assert!(box_secrets(&t).is_err(), "a mounted file that can't be read fails closed");
    assert!(scrub(&root, "K-2", "glpat-abcdefgh12345").contains("withheld"));
}

/// Grill round 2 (Codex X-7): a box made before `mounted.json` existed has no list of what
/// it mounted: that is not "no secrets", so its diagnostics are withheld.
#[test]
fn a_box_without_its_mounted_list_withholds_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert_eq!(scrub(root, "K-3", "no box: glpat-abcdefgh12345"), "no box: glpat-abcdefgh12345");
    std::fs::create_dir_all(box_dir(root, "K-3")).unwrap();
    std::fs::write(box_dir(root, "K-3").join("state.json"), "{}").unwrap();
    let out = scrub(root, "K-3", "compose: glpat-abcdefgh12345");
    assert!(!out.contains("glpat") && out.contains("withheld") && out.contains("dat stack down K-3"), "{out}");
}

/// Grill round 3 (Codex R2-N2): a box made before `mounted.json` is rebuilt, whatever today's
/// `files:` say: an empty list now doesn't mean it mounted nothing then.
#[test]
fn a_box_without_its_mounted_list_is_never_reused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(box_dir(root, "K-4")).unwrap();
    std::fs::write(box_dir(root, "K-4").join("ready"), "").unwrap();
    assert!(!reusable_manifest(root, "K-4"));
    assert!(!mounted_list(root, "K-4").exists() && !box_dir(root, "K-4").join("ready").exists());
    std::fs::write(mounted_list(root, "K-4"), "[]").unwrap();
    assert!(reusable_manifest(root, "K-4"));
}
