use super::*;

#[test]
fn a_secret_cut_by_the_tail_leaves_no_fragment() {
    let secret = "SECRETVALUE-abcdefgh";
    let text = format!("{secret}{}", "y".repeat(5990)); // tail cuts 10 bytes into the secret
    let out = finish_output(&text, &[secret.to_string()]);
    assert!(!out.contains(&secret[10..]) && !out.contains(&secret[10..14]), "{}", &out[..30]);
}

#[test]
fn gate_output_is_redacted() {
    let out = finish_output("npm ERR glpat-abcdefgh12345 denied", &["glpat-abcdefgh12345".to_string()]);
    assert!(out.contains("[redacted]") && !out.contains("glpat-"), "{out}");
}

#[test]
fn leftover_gates_go_in_every_inner_container() {
    // The box side, against a fake inner docker: two gate containers, two services.
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path();
    crate::worker::testing::write_script(&bin.join("docker"), "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\n\
        d=$(dirname \"$0\"); printf '%s\\n' \"$*\" >> \"$d/inner.log\"\n\
        case \"$*\" in 'ps -aq --filter name=^dat-gate-') echo g1; echo g2 ;; 'ps -q') echo s1; echo s2 ;; \
        exec*) [ \"$4\" = \"$(cat \"$d/fail_in\" 2>/dev/null)\" ] && exit 1 ;; esac; exit 0\n");
    let args = leftover_gates_args("K");
    assert_eq!(&args[..5], ["exec", "dat-box-K", "sh", "-c", LEFTOVER_GATES]);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let run = || std::process::Command::new("sh").args(&args[3..]).env("PATH", &path).status().unwrap().success();
    assert!(run());
    let log = std::fs::read_to_string(bin.join("inner.log")).unwrap();
    assert!(log.contains("rm -f g1 g2\n"), "{log}");
    for s in ["s1", "s2"] {
        assert!(log.contains(&format!("exec -u 0 {s} sh -c {}", kill_marked("DAT_GATE=.*"))), "{s}: {log}");
    }
    std::fs::write(bin.join("fail_in"), "s1").unwrap();
    assert!(!run(), "a container it could not clean fails the whole stop");
    assert!(kill_marked("DAT_GATE=.*").contains("grep -qx 'DAT_GATE=.*'"));
}

#[test]
fn box_run_args_are_locked_down() {
    let repo = compose_repo();
    let files = vec![(PathBuf::from("/src/.env"), ".env".to_string())];
    let cs = [primary(&repo)];
    let open = BoxSpec { key: "ATLAS-1", repo_name: "atlas", memory: 10 << 30, cpus: 8.0,
        checkouts: &cs, volume: "dat-boxcache-atlas-0", proxy_key: None, box_dir: Path::new("/root/data/boxes/ATLAS-1"), files: &[files], managed: true,
        storage_driver: Some("overlay2") };
    let proxied = BoxSpec { proxy_key: Some("box-k123"), ..open };
    for spec in [&open, &proxied] {
        locked_down(spec);
    }
    // Open mode: no proxy at all.
    let a = box_run_args(&open).join(" ");
    assert!(a.contains("--label dat.root=/root "), "the agent start freezes only its own root's boxes: {a}");
    assert!(!a.contains("PROXY") && !a.contains("proxykey") && !a.contains("dat-proxy"), "{a}");
    // Proxy mode: the proxy env with the box's key, and the key label for teardown.
    let a = box_run_args(&proxied).join(" ");
    for want in ["--label dat.proxykey=box-k123", "-e HTTPS_PROXY=http://box-k123:x@dat-proxy:3128", "-e https_proxy=http://box-k123:x@dat-proxy:3128",
        "-e HTTP_PROXY=http://box-k123:x@dat-proxy:3128", "-e http_proxy=http://box-k123:x@dat-proxy:3128", "-e NO_PROXY=localhost,127.0.0.1"] {
        assert!(a.contains(want), "missing {want:?} in {a}");
    }
}

#[test]
fn one_checkout_gives_todays_compose_commands() {
    let repo = compose_repo();
    let c = primary(&repo);
    assert_eq!((c.mount.as_str(), c.project.as_deref(), c.override_path().as_str(), c.cache_root().as_str()),
        ("/work", None, "/dat/override.yml", "/var/lib/docker/dat-cache"));
    assert!(c.is_primary());
    assert_eq!(compose_sh(&c, "c.yml", "", false, "config --format json"), "docker compose -f 'c.yml' config --format json");
    assert_eq!(compose_sh(&c, "c.yml", "--progress plain", true, "build"), "docker compose --progress plain -f 'c.yml' -f /dat/override.yml build");
    assert_eq!(compose_sh(&c, "c.yml", "", true, "up -d"), "docker compose -f 'c.yml' -f /dat/override.yml up -d");
    assert_eq!(in_box_args("K", "/work", &[], "true"), ["exec", "-w", "/work", "dat-box-K", "sh", "-c", "true"]);
}

#[test]
fn one_checkout_gives_todays_sweep_and_teardown_commands() {
    assert_eq!(sweep_script(1000, 1001, &["/work"]),
        "find /work -xdev ! -user 1000 -exec chown -h 1000:1001 {} + ; find /work -xdev -perm /6000 -exec chmod u-s,g-s {} + ; true");
    assert_eq!(owner_check_script(1000, &["/work"]), "find /work -xdev ! -user 1000 -print -quit");
    assert_eq!(setuid_check(&["/work"]), "find /work -xdev -perm /6000 -print -quit");
    assert_eq!(mount_source_format("/work"), "{{range .Mounts}}{{if eq .Destination \"/work\"}}{{.Source}}{{end}}{{end}}");
    assert_eq!(fixer_args("K-1", "/wt/K-1", 1000, 1001),
        ["run", "--rm", "--name", "dat-fix-K-1", "--runtime=sysbox-runc", "--network", "none", "-v", "/wt/K-1:/work",
         "--entrypoint", "sh", "dat/box", "-c", &sweep_script(1000, 1001, &["/work"])]);
}

#[test]
fn box_run_args_for_one_checkout_are_todays() {
    let repo = compose_repo();
    let cs = [primary(&repo)];
    let files = vec![vec![(PathBuf::from("/src/.env"), ".env".to_string())]];
    let spec = BoxSpec { key: "ATLAS-1", repo_name: "atlas", memory: 10 << 30, cpus: 8.0,
        checkouts: &cs, volume: "dat-boxcache-atlas-0", proxy_key: None, box_dir: Path::new("/root/data/boxes/ATLAS-1"),
        files: &files, managed: true, storage_driver: Some("overlay2") };
    let mut want: Vec<String> = ["run", "-d", "--name", "dat-box-ATLAS-1", "--runtime=sysbox-runc", "--network", "dat-box-ATLAS-1",
        "--label", "dat.box=ATLAS-1", "--label", "dat.repo=atlas", "--label", "dat.memory=10737418240",
        "--label", "dat.boxcache=dat-boxcache-atlas-0", "--label", "dat.managed=true",
        "--memory", "10737418240", "--cpus", "8", "--pids-limit", "8192"].map(String::from).to_vec();
    want.extend(crate::runner::root_labels(Path::new("/root")));
    want.extend(["-v", "/wt/ATLAS-1:/work", "-v", "dat-boxcache-atlas-0:/var/lib/docker", "-v", "/src/.env:/work/.env:ro",
        "-v", "/root/data/boxes/ATLAS-1:/dat:ro", "--entrypoint", "dockerd", "dat/box", "--host=unix:///var/run/docker.sock",
        "--storage-driver=overlay2"].map(String::from));
    assert_eq!(box_run_args(&spec), want);
}

#[test]
fn exec_args_for_compose_and_dockerfile() {
    let repo = compose_repo();
    assert_eq!(exec_args("ATLAS-1", &primary(&repo), "vendor/bin/codecept run", "g1", None, None),
        ["exec", "-w", "/work", "dat-box-ATLAS-1", "docker", "compose", "-f", "docker-compose.yml", "-f", "/dat/override.yml",
         "exec", "-T", "-e", "DAT_GATE=g1", "-u", "1000", "-w", "/var/docker/backend", "app", "sh", "-c", "vendor/bin/codecept run"]);
    let df: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile}").unwrap();
    assert_eq!(exec_args("K", &Checkout::primary("k", Path::new("/wt/K"), df.stack.as_ref().unwrap()), "make test", "g2", None, None),
        ["exec", "-w", "/work", "dat-box-K", "docker", "run", "--rm", "--name", "dat-gate-g2", "--network", "host", "-v", "/work:/work",
         "-w", "/work", DOCKERFILE_TAG, "sh", "-c", "make test"]);
}

#[test]
fn exec_args_for_another_service() {
    let repo = compose_repo();
    let c = primary(&repo);
    let a = exec_args("K", &c, "ls", "g1", Some("db"), None);
    assert!(a.windows(2).any(|w| w == ["exec", "-T"]) && a.iter().any(|x| x == "db"), "{a:?}");
    assert!(!a.iter().skip(8).any(|x| x == "-w" || x == "-u"), "{a:?}");
    assert_eq!(a.last().unwrap(), "ls");
    assert!(exec_args("K", &c, "ls", "g1", None, None).contains(&"-u".to_string()));
}

#[test]
fn timed_out_gates_are_killed_by_marker() {
    let repo = compose_repo();
    let s = &primary(&repo);
    let kill = kill_args("ATLAS-1", s, "g1");
    assert_eq!(kill[..16], ["exec", "-w", "/work", "dat-box-ATLAS-1", "docker", "compose", "-f", "docker-compose.yml", "-f", "/dat/override.yml",
         "exec", "-T", "-u", "0", "app", "sh"]);
    assert_eq!(kill[16], "-c");
    assert!(kill[17].contains("grep -qx 'DAT_GATE=g1'") && kill[17].contains("kill -9"), "{}", kill[17]);
    assert_eq!(restart_args("ATLAS-1", s).unwrap(), ["exec", "-w", "/work", "dat-box-ATLAS-1", "docker", "compose", "-f", "docker-compose.yml",
        "-f", "/dat/override.yml", "restart", "app"]);
    let df: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile}").unwrap();
    let s = &Checkout::primary("k", Path::new("/wt/K"), df.stack.as_ref().unwrap());
    assert_eq!(kill_args("K", s, "g2"), ["exec", "dat-box-K", "docker", "rm", "-f", "dat-gate-g2"]);
    assert!(restart_args("K", s).is_none());
}

#[test]
fn compose_services_and_which_build() {
    let json = r#"{"name":"x","services":{"app":{"build":{"context":"."}},"redis":{"image":"redis:7"}}}"#;
    let i = compose_services(json).unwrap();
    assert_eq!((i.services, i.built), (vec!["app".to_string(), "redis".into()], vec!["app".to_string()]));
    assert!(compose_services("not json").is_err());
}

/// The box's exec output carries compose's stderr too: a warning line (an obsolete
/// `version:`, as browser-runner's file has) comes before the JSON.
#[test]
fn compose_warnings_before_the_json_are_skipped() {
    let out = "time=\"2026-11-11T21:39:28+01:00\" level=warning msg=\"docker-compose.yml: the attribute `version` is obsolete\"\n\
        {\"name\":\"x\",\"services\":{\"node\":{\"image\":\"n\"}}}\n";
    assert_eq!(compose_services(out).unwrap().services, ["node"]);
    assert!(compose_services("level=warning msg=x\nstill not json").is_err());
}

#[test]
fn override_masks_sysfs_for_every_service() {
    use NetworkMode::*;
    let none = BTreeMap::new();
    assert_eq!(override_yaml(&["app".into(), "ch-1".into()], &[], Open, &none, CACHE_DIR, &["app".into(), "ch-1".into()], None),
        "services:\n  app:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n  ch-1:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n");
    let env = "    environment: {NO_PROXY: \"localhost,127.0.0.1,app,ch-1\", no_proxy: \"localhost,127.0.0.1,app,ch-1\"}\n";
    assert_eq!(override_yaml(&["app".into(), "ch-1".into()], &[], Proxy, &none, CACHE_DIR, &["app".into(), "ch-1".into()], None),
        format!("services:\n  app:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n{env}  ch-1:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n{env}"));
    for mode in [Proxy, Open] {
        assert_eq!(override_yaml(&[], &[], mode, &none, CACHE_DIR, &[], None), "services: {}\n");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["app".into(), "db".into()], &["app".into()], mode, &none, CACHE_DIR,
            &["app".into(), "db".into()], Some("10.9.0.2"))).unwrap();
        assert!(parsed["services"]["db"].get("build").is_none());
        // Never `network: host`: compose's bake refuses it without an entitlement a compose
        // file can't grant. RUN steps stay on the inner default bridge.
        assert!(parsed["services"]["app"]["build"].get("network").is_none(), "{parsed:?}");
        let np = &parsed["services"]["app"]["environment"]["no_proxy"];
        match mode {
            // That bridge has no DNS for dat-proxy: the build gets its address as a host entry.
            Proxy => {
                assert_eq!(parsed["services"]["app"]["build"]["extra_hosts"], serde_yaml::from_str::<serde_yaml::Value>("[dat-proxy:10.9.0.2]").unwrap());
                assert_eq!(np, "localhost,127.0.0.1,app,db");
            }
            // The default bridge reaches the internet directly.
            Open => {
                assert!(parsed["services"]["app"].get("build").is_none(), "{parsed:?}");
                assert!(parsed["services"]["app"].get("environment").is_none(), "{parsed:?}");
            }
        }
    }
}

#[test]
fn override_mounts_cache_dirs_from_the_cache_volume() {
    let cache = BTreeMap::from([("app".to_string(), vec!["/root/.cache/composer".to_string(), "/tmp/x".into()])]);
    let parsed: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["app".into(), "db".into()], &[], NetworkMode::Open, &cache, CACHE_DIR, &["app".into(), "db".into()], None)).unwrap();
    assert_eq!(parsed["services"]["app"]["volumes"][0], "/var/lib/docker/dat-cache/app/0:/root/.cache/composer");
    assert_eq!(parsed["services"]["app"]["volumes"][1], "/var/lib/docker/dat-cache/app/1:/tmp/x");
    assert!(parsed["services"]["db"].get("volumes").is_none());
    assert!(!RESET_SCRIPT.contains("dat-cache"), "the reset keeps cache dirs");
}

#[test]
fn no_proxy_names_are_quoted_in_the_override() {
    let names = vec!["a\"b".to_string(), "c}d".into()];
    let y: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["w".into()], &[], NetworkMode::Proxy, &BTreeMap::new(), CACHE_DIR, &names, None)).unwrap();
    assert_eq!(y["services"]["w"]["environment"]["NO_PROXY"], "localhost,127.0.0.1,a\"b,c}d");
    assert_eq!(y["services"]["w"]["tmpfs"][0], "/sys/class/thermal", "nothing injected");
}

#[test]
fn timeout_note_follows_the_partial_output() {
    assert_eq!(with_timeout_note("", "timed out"), "timed out");
    assert_eq!(with_timeout_note("ran 3 tests\n", "timed out"), "ran 3 tests\ntimed out");
    assert_eq!(with_timeout_note("ran 3 te", "timed out"), "ran 3 te\ntimed out");
}
