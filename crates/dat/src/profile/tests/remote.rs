use super::*;

#[test]
fn home_is_first_and_the_passwd_home_follows_when_it_differs() {
    let (u, x) = (PathBuf::from("/home/u"), PathBuf::from("/tmp/x"));
    assert_eq!(homes_of(Some("/tmp/x".into()), Some(u.clone())), [x.clone(), u.clone()]);
    assert_eq!(homes_of(Some("/home/u".into()), Some(u.clone())), [u.clone()]);
    assert_eq!(homes_of(Some("".into()), Some(u.clone())), [u.clone()]);
    assert_eq!(homes_of(None, Some(u.clone())), [u]);
    assert_eq!(homes_of(Some("/tmp/x".into()), None), [x]);
    assert!(homes_of(None, None).is_empty());
}

#[test]
fn the_passwd_home_is_the_users_entry() {
    let pw = "root:x:0:0:root:/root:/bin/bash\nu:x:1000:1000:U:/home/u:/bin/bash\nodd:x:1001:1001::rel:/bin/sh\n";
    assert_eq!(passwd_home(pw, 1000), Some(PathBuf::from("/home/u")));
    assert_eq!(passwd_home(pw, 0), Some(PathBuf::from("/root")));
    assert_eq!(passwd_home(pw, 1001), None);
    assert_eq!(passwd_home(pw, 7), None);
}

#[test]
fn agent_terminal_dirs_are_absolute_or_under_home_and_a_bad_one_is_skipped() {
    let r: Remote = serde_yaml::from_str("agent_terminal_dirs: [~/p/atlas, p/typo, /srv/x]").unwrap();
    let home = Path::new("/home/u");
    let (dirs, bad) = r.agent_dirs(Some(home));
    assert_eq!(dirs, [PathBuf::from("/home/u/p/atlas"), PathBuf::from("/srv/x")]);
    assert_eq!(bad.len(), 1);
    assert!(bad[0].contains("\"p/typo\"") && bad[0].contains("not absolute"), "{bad:?}");
    let (dirs, bad) = r.agent_dirs(None);
    assert_eq!(dirs, [PathBuf::from("/srv/x")]);
    assert!(bad[0].contains("~/p/atlas") && bad[0].contains("home folder is unknown"), "{bad:?}");
    assert_eq!(Remote::default().agent_dirs(None), (vec![], vec![]));
    let dots: Remote = serde_yaml::from_str("agent_terminal_dirs: [/srv/p/src/.., /srv/p, ~/./x]").unwrap();
    let (dirs, bad) = dots.agent_dirs(Some(home));
    assert_eq!(dirs, [PathBuf::from("/srv/p")]);
    assert_eq!(bad.len(), 2, "{bad:?}");
    assert!(bad[0].contains("/srv/p/src/..") && bad[0].contains("`.` or `..`"), "{bad:?}");
}

#[test]
fn remote_settings_are_personal() {
    let tmp = tempfile::tempdir().unwrap();
    test_bundle(tmp.path(), "{}\n", "{}\n");
    let entry = "remote: {listen: [x]}\n";
    std::fs::write(tmp.path().join("profiles/t/profile.yaml"), entry).unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("remote belongs in config/local/t/profile.yaml"), "{e}");
    std::fs::remove_file(tmp.path().join("profiles/t/profile.yaml")).unwrap();
    let default = tmp.path().join("profiles/default/profile.yaml");
    let base = std::fs::read_to_string(&default).unwrap();
    std::fs::write(&default, format!("{base}{entry}")).unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("profiles/default/profile.yaml: remote belongs in config/local/t/profile.yaml"), "{e}");
    std::fs::write(&default, base).unwrap();
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), entry).unwrap();
    let p = load(tmp.path(), "t").unwrap();
    assert_eq!(p.remote.listen, vec!["x".to_string()]);
    assert_eq!(p.remote.max_terminals, 8);
}
