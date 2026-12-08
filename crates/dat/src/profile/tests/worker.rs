use super::*;

#[test]
fn setup_runs_shell_commands_where_the_transport_goes() {
    let w: Worker = serde_yaml::from_str("{ssh: 'mrc@desk:2222', root: ~/w}").unwrap();
    // ssh hands the login shell (maybe fish) one string: it runs `sh -c <script>`.
    assert_eq!(w.shell_argv("uname -m").unwrap(), ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-p", "2222", "--", "mrc@desk", "sh -c 'uname -m'"]);
    assert_eq!(w.worker_dat().as_deref(), Some("dat"));
    let poc: Worker = serde_yaml::from_str("{root: /tmp/w, command: [ssh, -i, /k, -p, '2222', --, u@h, dat, --root, /tmp/w, worker, rpc]}").unwrap();
    assert_eq!(poc.shell_argv("true").unwrap(), ["ssh", "-i", "/k", "-p", "2222", "--", "u@h", "sh -c 'true'"]);
    assert_eq!(poc.worker_dat().as_deref(), Some("dat"));
    let lo: Worker = serde_yaml::from_str("{root: /tmp/w, command: [/x/target/debug/dat, worker, rpc, --root, /tmp/w]}").unwrap();
    assert_eq!(lo.shell_argv("true").unwrap(), ["sh", "-c", "true"]);
    assert_eq!(lo.worker_dat().as_deref(), Some("/x/target/debug/dat"));
    let dx: Worker = serde_yaml::from_str("{root: /w, command: [docker, exec, -i, box, dat, worker, rpc, --root, /w]}").unwrap();
    assert_eq!(dx.shell_argv("true").unwrap(), ["docker", "exec", "-i", "box", "sh", "-c", "true"]);
    let key: Worker = serde_yaml::from_str("{root: /w, command: [ssh, -i, /keys/dat, u@h, dat, worker, rpc, --root, /w]}").unwrap();
    assert_eq!(key.shell_argv("true").unwrap(), ["ssh", "-i", "/keys/dat", "u@h", "sh -c 'true'"]);
    assert_eq!(key.worker_dat().as_deref(), Some("dat"));
    let odd: Worker = serde_yaml::from_str("{root: /w, command: [nc, host, '9000']}").unwrap();
    assert!(odd.shell_argv("true").is_none() && odd.worker_dat().is_none());
}

#[test]
fn a_login_shell_hands_the_script_to_sh_unchanged() {
    let script = r#"printf '%s|' ~/w "a'b" 'c\d' "$HOME" \e; echo"#;
    let w: Worker = serde_yaml::from_str("{ssh: u@h, root: ~/w}").unwrap();
    let remote = w.shell_argv(script).unwrap().pop().unwrap();
    assert!(remote.starts_with("sh -c '"), "{remote}");
    // The login shell reads the string, then the inner sh expands `~` and `$HOME`.
    let run = |login: &str| std::process::Command::new(login).arg("-c").arg(&remote).env("HOME", "/h").output();
    let out = run("sh").unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "/h/w|a'b|c\\d|/h|e|\n", "{}", String::from_utf8_lossy(&out.stderr));
    if let Ok(fish) = run("fish") {
        assert_eq!(String::from_utf8_lossy(&fish.stdout), "/h/w|a'b|c\\d|/h|e|\n", "fish: {}", String::from_utf8_lossy(&fish.stderr));
    }
}

#[test]
fn workers_belong_in_the_local_layer() {
    let tmp = tempfile::tempdir().unwrap();
    test_bundle(tmp.path(), "{}\n", "{}\n");
    let entry = "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n";
    std::fs::write(tmp.path().join("profiles/t/profile.yaml"), entry).unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("workers belong in config/local/t/profile.yaml"), "{e}");
    std::fs::remove_file(tmp.path().join("profiles/t/profile.yaml")).unwrap();
    let default = tmp.path().join("profiles/default/profile.yaml");
    let base = std::fs::read_to_string(&default).unwrap();
    std::fs::write(&default, format!("{base}{entry}")).unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("profiles/default/profile.yaml: workers belong in config/local/t/profile.yaml"), "{e}");
    std::fs::write(&default, base).unwrap();
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), entry).unwrap();
    let p = load(tmp.path(), "t").unwrap();
    assert_eq!(p.workers["desk"].jobs, 3);
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), "workers:\n  desk: {ssh: nohost, root: ~/w}\n").unwrap();
    let e = format!("{:#}", load(tmp.path(), "t").unwrap_err());
    assert!(e.contains("workers.desk") && e.contains("user@host"), "{e}");
}

#[test]
fn worker_validation_cases_shared_with_the_app() {
    let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("../../../tests/fixtures/workers/cases.json")).unwrap();
    assert!(cases.len() > 30);
    for c in cases {
        let w: Worker = serde_json::from_value(c["worker"].clone()).unwrap();
        let got = w.check(c["name"].as_str().unwrap());
        match c["error"].as_str() {
            None => assert!(got.is_ok(), "{c}: {got:?}"),
            Some(want) => assert!(got.as_ref().is_err_and(|e| e.to_string().contains(want)), "{c}: {got:?}"),
        }
    }
}

#[test]
fn a_paired_worker_has_no_shell_and_serializes_its_pin() {
    let w: Worker = serde_yaml::from_str(
        "{root: /home/o/dat-worker, paired: {key: AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=, relay: 'wss://relay.example', room: AAAAAAAAAAAAAAAAAAAAAA}}").unwrap();
    w.check("desk").unwrap();
    assert_eq!((w.shell_argv("true"), w.worker_dat(), w.ssh_args()), (None, None, None));
    assert_eq!(w.paired.as_ref().unwrap().key_bytes(), Some([1u8; 32]));
    let eps = w.paired.as_ref().unwrap().endpoints();
    assert_eq!((eps.direct, eps.relay), (None, Some(("wss://relay.example".into(), "AAAAAAAAAAAAAAAAAAAAAA".into()))));
    let back: Worker = serde_yaml::from_value(w.to_yaml()).unwrap();
    assert_eq!(back, w);
    assert!(serde_yaml::from_str::<Worker>("{root: /w, paired: {key: x, extra: 1}}").is_err(), "deny_unknown_fields");
}

#[test]
fn workers_serialize_only_what_is_set() {
    let w: Worker = serde_yaml::from_str("{ssh: mrc@desk.lan, root: ~/w}").unwrap();
    let back: Worker = serde_yaml::from_value(w.to_yaml()).unwrap();
    assert_eq!(back, w);
    let text = serde_yaml::to_string(&w.to_yaml()).unwrap();
    assert!(text.contains("jobs: 3") && !text.contains("drain") && !text.contains("command"), "{text}");
    let c: Worker = serde_yaml::from_str("{root: /w, drain: true, command: [dat, worker, rpc]}").unwrap();
    assert_eq!(serde_yaml::from_value::<Worker>(c.to_yaml()).unwrap(), c);
}

#[test]
fn worker_entries_validate() {
    let w = |yaml: &str| serde_yaml::from_str::<Worker>(yaml).unwrap();
    assert!(w("{ssh: mrc@desk-pc.lan, root: ~/dat-worker}").check("desk-pc").is_ok());
    assert!(w("{ssh: mrc@10.0.0.5:2222, root: /srv/dat, jobs: 1}").check("lab").is_ok());
    assert!(w("{root: /tmp/w, command: [dat, worker, rpc, --root, /tmp/w]}").check("loop").is_ok());
    let bad = |yaml: &str, name: &str| w(yaml).check(name).unwrap_err().to_string();
    assert!(bad("{ssh: mrc@desk, root: ~/w}", "a b").contains("worker name"));
    // Names become data/workers/<name>: no dots, no separators.
    assert!(bad("{ssh: mrc@desk, root: ~/w}", "..").contains("worker name"));
    assert!(bad("{ssh: mrc@desk, root: ~/w}", "a/b").contains("worker name"));
    assert!(bad("{root: ~/w}", "x").contains("ssh"));
    assert!(bad("{ssh: desk, root: ~/w}", "x").contains("user@host"));
    assert!(bad("{ssh: 'mrc@desk:99999', root: ~/w}", "x").contains("port"));
    assert!(bad("{ssh: mrc@-oProxyCommand=x, root: ~/w}", "x").contains("user@host"));
    assert!(bad("{ssh: '-oProxyCommand=x@desk', root: ~/w}", "x").contains("user@host"));
    assert!(bad("{ssh: '', root: ~/w}", "x").contains("user@host"));
    assert!(bad("{ssh: 'mrc@desk pc', root: ~/w}", "x").contains("user@host"));
    assert!(bad("{ssh: \"mrc@desk\\npc\", root: ~/w}", "x").contains("user@host"));
    assert!(bad("{ssh: mrc@desk, root: dat}", "x").contains("root"));
    assert!(bad("{ssh: mrc@desk, root: '~/my dat'}", "x").contains("root"));
    assert!(bad("{ssh: mrc@desk, root: \"/w\\nx\"}", "x").contains("root"));
    // The worker's home or filesystem root is never the dat root.
    for root in ["/", "~/", "//", "~//", "/./", "~/."] {
        assert!(bad(&format!("{{ssh: mrc@desk, root: '{root}'}}"), "x").contains("root"), "{root}");
    }
    assert!(w("{ssh: mrc@desk, root: /w/}").check("x").is_ok());
    assert!(bad("{ssh: mrc@desk, root: ~/w, jobs: 0}", "x").contains("jobs"));
    assert!(bad("{root: /w, command: []}", "x").contains("command"));
    assert!(serde_yaml::from_str::<Worker>("{ssh: a@b, root: /w, typo: 1}").is_err());
}

#[test]
fn ssh_is_the_default_transport() {
    let w: Worker = serde_yaml::from_str("{ssh: 'mrc@desk-pc.lan:2222', root: ~/dat-worker}").unwrap();
    assert_eq!(w.transport_argv().join(" "),
        "ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=10 -o ServerAliveCountMax=2 -p 2222 -- mrc@desk-pc.lan dat worker rpc --root ~/dat-worker");
    let w: Worker = serde_yaml::from_str("{root: /tmp/w, command: [/bin/dat, worker, rpc, --root, /tmp/w]}").unwrap();
    assert_eq!(w.transport_argv(), ["/bin/dat", "worker", "rpc", "--root", "/tmp/w"]);
}
