use super::*;

#[tokio::test]
async fn a_broken_state_with_a_live_attempt_is_not_set_aside() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.1.0", "0.2.0"], "0.2.0", Some("0.1.0"));
    let o = LocalOpts { yes: true, ..opts() };
    // The apply unit runs.
    let broken = r#"{"current":"../x"}"#;
    std::fs::write(fx.layout.state_json(), broken).unwrap();
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    assert!(!fx.run(&o, None).await);
    assert!(fx.text().contains("stop `dat-worker-update` first"), "{}", fx.text());
    assert_eq!(std::fs::read_to_string(fx.layout.state_json()).unwrap(), broken);
    fx.systemd.active.lock().unwrap().remove(UPDATE_UNIT);
    // Valid JSON whose attempt fails validation.
    let live = r#"{"attempt":{"id":"../a","to":"0.3.0","from":"0.2.0","step":"applying","mode":"needed","by":"owner","started_at":1}}"#;
    std::fs::write(fx.layout.state_json(), live).unwrap();
    assert!(!fx.run(&o, None).await);
    assert_eq!(std::fs::read_to_string(fx.layout.state_json()).unwrap(), live);
    assert!(fx.builds().is_empty());
    // Neither: rebuilt from the link and the one other release.
    std::fs::write(fx.layout.state_json(), broken).unwrap();
    fx.source(Some("0.2.0"));
    assert!(fx.run(&o, None).await, "{}", fx.text());
    let s = fx.state();
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
    assert!(fx.layout.release(&v("0.1.0")).is_dir() && fx.docker.id("dat/box:dat-0.1.0").unwrap().is_some());
}

#[tokio::test]
async fn a_broken_state_is_set_aside_after_yes() {
    let fx = fixture(Some("0.2.0"));
    std::fs::create_dir_all(fx.layout.update_dir()).unwrap();
    std::fs::write(fx.layout.state_json(), r#"{"current":"../x"}"#).unwrap();
    assert!(!fx.run(&opts(), Some(false)).await);
    assert_eq!(std::fs::read_to_string(fx.layout.state_json()).unwrap(), r#"{"current":"../x"}"#);
    assert_eq!(fx.asked.lock().unwrap().len(), 1);
    assert!(!fx.run(&opts(), None).await, "no terminal, no --yes: refused");
    assert!(fx.run(&opts(), Some(true)).await, "{}", fx.text());
    let aside: Vec<_> = std::fs::read_dir(fx.layout.update_dir()).unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.starts_with("state.json.broken-")).collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(std::fs::read_to_string(fx.layout.update_dir().join(&aside[0])).unwrap(), r#"{"current":"../x"}"#);
    assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
}

#[tokio::test]
async fn setup_local_during_an_apply_changes_nothing() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0", "0.3.0"], "0.2.0", None);
    let mut s = fx.state();
    s.attempt = Some(Attempt { id: "1-0a0b0c0d".into(), to: "0.3.0".into(), from: "0.2.0".into(), step: Step::Applying,
        mode: Mode::Needed, by: By::Controller, started_at: 1, staged: vec![], back: false, waiting_for: None, last_error: None });
    state::write(&fx.layout, &s).unwrap();
    fx.layout.swap_current(&v("0.3.0")).unwrap();
    fx.source(Some("0.3.0"));
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("an update to 0.3.0 is in progress: `dat worker update status`"), "{}", fx.text());
    assert_eq!(fx.layout.current(), Some(v("0.3.0")), "the apply unit owns the link");
    assert!(fx.builds().is_empty());
}

#[tokio::test]
async fn a_daemon_that_never_answers_is_reported() {
    let fx = fixture(Some("0.2.0"));
    *fx.answer.lock().unwrap() = Some(DaemonSeen::Absent);
    let o = LocalOpts { restart_wait: Duration::from_millis(10), ..opts() };
    assert!(!fx.run(&o, None).await);
    assert!(fx.text().contains("the daemon didn't start: `journalctl --user -u dat-worker`"), "{}", fx.text());
    assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    assert!(fx.unit(DAEMON_UNIT).is_some() && fx.unit(CONNECTOR_UNIT).is_some());
    // Another release answering: an SSH-started daemon took the root.
    *fx.answer.lock().unwrap() = Some(DaemonSeen::Speaks(proto::VERSION, Some("0.1.0".into())));
    assert!(!fx.run(&o, None).await);
    assert!(fx.text().contains("a daemon started over SSH took this root"), "{}", fx.text());
}

#[tokio::test]
async fn a_package_binary_is_refused() {
    let fx = fixture(Some("0.2.0"));
    std::fs::remove_file(fx.src.join("release/policy.json")).unwrap();
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("a package install has no updater (spec §9.3): run setup --local from the release tarball"), "{}", fx.text());
    assert!(!fx.layout.update_dir().exists() && !fx.layout.releases().exists());
    assert!(fx.docker.calls.lock().unwrap().is_empty() && fx.systemctl().is_empty());
}

#[tokio::test]
async fn a_failed_docker_check_stops_before_anything() {
    let fx = fixture(Some("0.2.0"));
    let answer = answering(|_| Box::pin(async { Ok(DaemonSeen::Absent) }));
    let mut emit = |line: Value| fx.log.lock().unwrap().push(line);
    let env = LocalEnv {
        root: &fx.root, layout: &fx.layout, source: Source { asset_root: fx.src.clone(), exe: fx.exe.clone(), release: fx.release.clone() },
        preflight: &no_docker, daemon_answer: &answer, docker: &*fx.docker, systemd: &fx.systemd, daemon_check: &|_, _| Ok(()), signal: &|_, _| Ok(()), ask: None,
        emit: &mut emit,
    };
    assert!(!setup_local(env, &opts()).await.unwrap());
    assert!(fx.text().contains("Docker fail install Docker"), "{}", fx.text());
    assert!(!fx.layout.update_dir().exists() && fx.docker.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn check_mode_touches_nothing() {
    let fx = fixture(Some("0.2.0"));
    fx.docker.put("dat/box", "stale");
    let o = LocalOpts { images: ImageMode::Check, ..opts() };
    assert!(!fx.run(&o, None).await, "an image to build");
    assert!(fx.text().contains("image dat/box warn"), "{}", fx.text());
    assert!(!fx.layout.releases().exists() && !fx.layout.update_dir().exists());
    assert!(fx.builds().is_empty() && fx.systemctl().is_empty());
    assert!(lock_root(&fx.root).unwrap().is_some(), "daemon.lock is free");
}

#[tokio::test]
async fn the_images_missing_fix_stages_only_the_mismatched_image() {
    let fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.docker.put("dat/egress", "stale");
    let before = fx.live();
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    let builds = fx.builds();
    assert_eq!(builds.len(), 1, "{builds:?}");
    assert!(builds[0].starts_with("build dat/egress:staging-local-"), "{builds:?}");
    for (i, (image, id)) in SETUP_IMAGES.iter().zip(before).enumerate() {
        if *image != "dat/egress" {
            assert_eq!(fx.live()[i], id, "{image} untouched");
        }
    }
    let digest = fx.digests().into_iter().find(|(i, _)| i == "dat/egress").unwrap().1;
    assert_eq!(fx.docker.label("dat/egress").unwrap(), Some(digest));
    assert_eq!(fx.docker.id("dat/egress:dat-0.2.0").unwrap(), fx.docker.id("dat/egress").unwrap());
}

#[tokio::test]
async fn a_busy_worker_is_refused_after_its_build_with_nothing_live_changed() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.up().await;
    let mut c = Client::hello(&socket_path(&fx.root)).await;
    c.send(&Msg::Start { id: "run1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap() }).await;
    c.recv().await;
    let before = fx.live();
    fx.source(Some("0.3.0"));
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("has 1 running jobs; run this again when they end"), "{}", fx.text());
    assert_eq!(fx.builds().len(), SETUP_IMAGES.len(), "built first");
    assert!(fx.staging_tags().is_empty(), "{:?}", fx.staging_tags());
    assert_eq!(fx.live(), before);
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
    assert!(!fx.systemctl().iter().any(|c| c.starts_with("systemctl stop")), "{:?}", fx.systemctl());
    eventually_admits(&mut c).await;
}

#[tokio::test]
async fn a_failed_build_changes_nothing() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.up().await;
    fx.docker.fail_next("dat/agent-base", &["E: Unable to locate package"]);
    let before = fx.live();
    fx.source(Some("0.3.0"));
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("Unable to locate package"), "{}", fx.text());
    assert!(fx.staging_tags().is_empty(), "{:?}", fx.staging_tags());
    assert_eq!(fx.live(), before);
    assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
    assert!(fx.unit(DAEMON_UNIT).is_none() && fx.systemctl().is_empty());
    let mut c = Client::hello(&socket_path(&fx.root)).await;
    c.send(&start("n1")).await;
    assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "no drain");
}

#[tokio::test]
async fn an_idle_v3_daemon_is_drained_stopped_and_replaced() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.up().await;
    let (d, docker, at_stop) = (fx.daemon.clone(), fx.docker.clone(), Arc::new(Mutex::new(None)));
    let seen = at_stop.clone();
    *fx.systemd.on_stop.lock().unwrap() = Some(Box::new(move |u| if u == DAEMON_UNIT {
        *seen.lock().unwrap() = Some(docker.calls.lock().unwrap().clone());
        end(&d);
    }));
    fx.source(Some("0.3.0"));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert!(fx.systemctl().contains(&format!("systemctl stop {CONNECTOR_UNIT} {DAEMON_UNIT}")), "{:?}", fx.systemctl());
    let at_stop = at_stop.lock().unwrap().clone().expect("the daemon unit was stopped");
    assert_eq!(at_stop.iter().filter(|c| c.starts_with("build ")).count(), SETUP_IMAGES.len(), "built before the stop");
    assert!(!at_stop.iter().any(|c| c.starts_with("tag ")), "promoted only after the stop: {at_stop:?}");
    assert!(fx.daemon.lock().unwrap().is_none());
    assert_eq!(fx.layout.current(), Some(v("0.3.0")));
}

#[tokio::test]
async fn an_old_daemon_is_refused_with_the_conversion_procedure() {
    let fx = fixture(Some("0.2.0"));
    let _held = lock_root(&fx.root).unwrap().unwrap();
    let _old = crate::worker::testing::old_daemon(&fx.root, 2);
    assert!(!fx.run(&opts(), None).await);
    let w = crate::worker::connector::cli::code_name(&crate::worker::hostname());
    let text = format!("a dat worker daemon without self-update runs here. On each laptop that uses {w} run `dat worker drain {w}`; \
        when no run there uses {w} and `dat worker status {w}` shows no running job, stop it here \
        (`systemctl --user stop dat-worker`, or end the `dat worker daemon` process) and run this again.");
    assert!(fx.text().contains(&text), "{}", fx.text());
    assert!(fx.builds().is_empty() && !fx.layout.releases().exists());
}

#[tokio::test]
async fn an_open_attempt_refuses() {
    let fx = fixture(Some("0.3.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    let mut s = fx.state();
    s.attempt = Some(Attempt { id: "local".into(), to: "0.3.0".into(), from: "0.2.0".into(), step: Step::Building,
        mode: Mode::Optional, by: By::Owner, started_at: 1, staged: vec![], back: false, waiting_for: None, last_error: None });
    state::write(&fx.layout, &s).unwrap();
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("an update to 0.3.0 is in progress"), "{}", fx.text());
    assert!(fx.builds().is_empty() && !fx.layout.release(&v("0.3.0")).exists());
    assert_eq!(fx.state(), s);
}

#[tokio::test]
async fn repair_is_cleared_by_a_release_install() {
    let fx = fixture(Some("0.2.0"));
    let mut s = State { root: Some(fx.root.clone()), repair: Some(Repair { version: "0.2.0".into(), why: "images".into() }), ..Default::default() };
    s.failed.insert("0.2.0".into(), "health".into());
    s.failed.insert("0.1.5".into(), "health".into());
    state::write(&fx.layout, &s).unwrap();
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    let s = fx.state();
    assert_eq!(s.repair, None);
    assert_eq!(s.failed.keys().collect::<Vec<_>>(), ["0.1.5"]);
}

#[tokio::test]
async fn only_current_and_previous_are_retained() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.1.0", "0.2.0"], "0.2.0", Some("0.1.0"));
    fx.source(Some("0.3.0"));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert!(!fx.layout.release(&v("0.1.0")).exists());
    for image in SETUP_IMAGES {
        assert_eq!(fx.docker.id(&format!("{image}:dat-0.1.0")).unwrap(), None, "{image}");
        assert!(fx.docker.id(&format!("{image}:dat-0.2.0")).unwrap().is_some(), "{image}");
    }
    assert_eq!(fx.state().previous.as_deref(), Some("0.2.0"));
    assert!(fx.layout.release(&v("0.2.0")).is_dir());
}

#[tokio::test]
async fn a_second_root_is_refused_by_name() {
    let fx = fixture(Some("0.2.0"));
    state::write(&fx.layout, &State { root: Some("/first".into()), ..Default::default() }).unwrap();
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("this Unix user's worker root is /first; a second root needs another Unix user (spec §4.1)"), "{}", fx.text());
    assert!(fx.builds().is_empty());
    // The same for a unit naming another root.
    let fx = fixture(Some("0.2.0"));
    let theirs = units(Path::new("/second"), Path::new("/opt/dat"), None).unwrap();
    std::fs::create_dir_all(&fx.systemd.unit_dir).unwrap();
    std::fs::write(fx.systemd.unit_dir.join(DAEMON_UNIT), &theirs[0].1).unwrap();
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("this Unix user's worker root is /second"), "{}", fx.text());
    assert!(fx.builds().is_empty() && !fx.layout.update_dir().exists());
}

#[tokio::test]
async fn a_re_run_without_the_first_runs_home_is_refused() {
    let fx = fixture(Some("0.2.0"));
    let elsewhere = tempfile::tempdir().unwrap();
    let first = Layout { home: std::fs::canonicalize(elsewhere.path()).unwrap().join("dw") };
    state::write(&first, &State { root: Some(fx.root.clone()), current: Some("0.2.0".into()), ..Default::default() }).unwrap();
    let theirs = units(&fx.root, &first.current_dat(), Some(&first.home)).unwrap();
    std::fs::create_dir_all(&fx.systemd.unit_dir).unwrap();
    std::fs::write(fx.systemd.unit_dir.join(DAEMON_UNIT), &theirs[0].1).unwrap();
    let o = LocalOpts { yes: true, ..opts() };
    assert!(!fx.run(&o, None).await);
    assert!(fx.text().contains(&format!("DAT_WORKER_HOME={}", first.home.display())), "{}", fx.text());
    assert!(fx.builds().is_empty() && !fx.layout.update_dir().exists() && !fx.layout.releases().exists());
    // A home the unit names that serves another root isn't this root's install.
    state::write(&first, &State { root: Some("/elsewhere".into()), ..Default::default() }).unwrap();
    assert!(fx.run(&o, None).await, "{}", fx.text());
}

#[tokio::test]
async fn a_downgrade_needs_the_flag_and_a_yes_when_rollback_is_off() {
    let mut fx = fixture(Some("0.3.0"));
    fx.installed(&["0.3.0"], "0.3.0", None);
    let json = fx.layout.release(&v("0.3.0")).join("release.json");
    let mut info: ReleaseInfo = serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
    info.rollback_to_previous = false;
    std::fs::write(&json, serde_json::to_vec(&info).unwrap()).unwrap();
    fx.source(Some("0.2.0"));
    assert!(!fx.run(&opts(), Some(true)).await);
    assert!(fx.text().contains("0.2.0 is older than the installed 0.3.0: add --allow-downgrade"), "{}", fx.text());
    assert!(fx.asked.lock().unwrap().is_empty());
    let o = LocalOpts { allow_downgrade: true, ..opts() };
    assert!(!fx.run(&o, Some(false)).await);
    assert!(fx.asked.lock().unwrap()[0].contains("can't read what 0.3.0 wrote"), "{:?}", fx.asked.lock().unwrap());
    assert!(fx.builds().is_empty() && fx.state().current.as_deref() == Some("0.3.0"));
    assert!(fx.run(&o, Some(true)).await, "{}", fx.text());
    let s = fx.state();
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.3.0")));
}

#[tokio::test]
async fn a_checkout_install_replaces_its_differing_unit_only_after_yes() {
    let mut fx = fixture(None);
    // A checkout install for this root, from its debug build: the units run that binary.
    fx.exe = fx.src.join("target/debug/dat");
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    let checkout_unit = fx.unit(DAEMON_UNIT).unwrap();
    assert!(checkout_unit.contains(&format!("ExecStart={}/target/debug/dat --root", fx.src.display())), "{checkout_unit}");
    assert!(!checkout_unit.contains("Environment="), "{checkout_unit}");
    assert_eq!(fx.state(), State { root: Some(fx.root.clone()), ..Default::default() });
    assert!(fx.docker.tags("dat/box", "dat-").unwrap().is_empty(), "no retained tags");
    assert!(fx.docker.id("dat/box").unwrap().is_some());
    // A release over it asks before replacing the units.
    fx.source(Some("0.2.0"));
    assert!(!fx.run(&opts(), Some(false)).await);
    assert_eq!(fx.asked.lock().unwrap().len(), 1);
    assert_eq!(fx.unit(DAEMON_UNIT).unwrap(), checkout_unit);
    assert!(fx.staging_tags().is_empty() && fx.state().current.is_none());
    assert!(fx.run(&opts(), Some(true)).await, "{}", fx.text());
    assert!(fx.unit(DAEMON_UNIT).unwrap().contains("current/dev-agent-team/target/release/dat"));
    // A checkout on a layout worker is refused (decision 8).
    fx.source(None);
    assert!(!fx.run(&opts(), Some(true)).await);
    assert!(fx.text().contains("this worker runs release 0.2.0 with self-update; run `setup --local` from a release tarball, or remove"),
        "{}", fx.text());
}

#[test]
fn a_daemon_cmdline_names_the_root_through_a_symlink_or_relative_to_its_cwd() {
    let tmp = tempfile::tempdir().unwrap();
    let real = std::fs::canonicalize(tmp.path()).unwrap().join("worker");
    std::fs::create_dir(&real).unwrap();
    let link = tmp.path().join("via");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let line = |args: &[&str]| args.iter().flat_map(|a| a.bytes().chain([0])).collect::<Vec<u8>>();
    let (l, r) = (link.to_str().unwrap(), real.to_str().unwrap());
    let cwd = Path::new("/");
    assert!(names_root(&line(&["/h/dat", "--root", r, "worker", "daemon"]), &real, cwd));
    assert!(names_root(&line(&["/h/dat", "--root", l, "worker", "daemon"]), &real, cwd), "a non-canonical --root");
    assert!(names_root(&line(&["/h/dat", &format!("--root={l}"), "worker", "daemon"]), &real, cwd));
    assert!(names_root(&line(&["dat", "--root", "via", "worker", "daemon"]), &real, tmp.path()), "relative to its cwd");
    assert!(!names_root(&line(&["/h/dat", "--root", tmp.path().to_str().unwrap(), "worker", "daemon"]), &real, cwd));
    assert!(!names_root(&line(&["/h/dat", "--root", r, "worker", "connector", "serve"]), &real, cwd));
    assert!(!names_root(&line(&["/h/dat", r, "worker", "daemon"]), &real, cwd), "no --root");
    // `worker daemon` is the subcommand, not two words anywhere.
    assert!(!names_root(&line(&["/h/dat", "--root", r, "worker", "connector", "daemon"]), &real, cwd));
    assert!(!names_root(&line(&["/h/dat", "--root", r, "daemon", "worker"]), &real, cwd));
}
