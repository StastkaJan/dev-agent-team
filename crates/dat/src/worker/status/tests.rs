use super::*;

const GB: u64 = 1 << 30;

fn seen(cap: Option<Capacity>, error: Option<&str>) -> WorkerStatus {
    WorkerStatus { name: "desk".into(), jobs: 3, reachable: cap.is_some(), rtt_ms: Some(4), error: error.map(String::from), capacity: cap, drain: false, stale_images: vec![], ..Default::default() }
}

#[test]
fn a_paired_row_warns_about_the_relay_token() {
    let now = crate::db::now();
    let day = |at: i64| dat_org::day::utc_day(at - 1);
    let cap = Capacity { version: "checkout-1".into(), ..Default::default() };
    let row = |cap: Option<Capacity>, at: i64| WorkerStatus { paired: true, reachable: true, relay_token: Some(json!({"expires_at": at})), ..seen(cap, Some("x")) };
    let soon = now + 3 * 86_400;
    let s = summary(&row(Some(cap.clone()), soon));
    assert!(s.ends_with(&format!("; relay token valid through {}", day(soon))), "{s}");
    let s = summary(&row(Some(cap.clone()), now - 86_400));
    assert!(s.ends_with(&format!("; relay token expired after {}", day(now - 86_400))), "{s}");
    let s = summary(&row(None, soon));
    assert!(s.starts_with("reachable, no status") && s.contains(&format!("relay token valid through {}", day(soon))), "{s}");
    assert_eq!(relay_token_text(&json!({"id": "t"}), now), None, "no expiry, no text");
    assert!(!summary(&seen(Some(cap), None)).contains("relay token"));
}

/// A welcome's `relay_token` comes from the worker: only `{id: string|null, expires_at: i64}` within
/// a JS Date's range reaches the status (Settings formats it as a date).
#[test]
fn a_malformed_relay_token_note_is_dropped() {
    let ok = json!({"id": "tabcdefghijkl", "expires_at": 1_900_000_000});
    assert_eq!(relay_token_of(Some(&ok)), Some(ok.clone()));
    assert_eq!(relay_token_of(Some(&json!({"expires_at": 5}))), Some(json!({"id": null, "expires_at": 5})));
    for bad in [json!({"expires_at": "nope"}), json!({"expires_at": -10_000_000_000_000_i64}), json!({"expires_at": 8_640_000_000_001_i64}), json!({"expires_at": i64::MIN}), json!({"expires_at": i64::MAX}),
                json!({"expires_at": 1.5}), json!({"id": 7, "expires_at": 5}), json!("x"), json!(null), json!({})] {
        assert_eq!(relay_token_of(Some(&bad)), None, "{bad}");
    }
    assert_eq!(relay_token_of(None), None);
}

/// `--expires 2026-11-20` stores the next midnight; the text names the 20th, the day the admin chose.
#[test]
fn the_relay_token_text_names_the_last_valid_day() {
    let at = dat_org::day::day_start("2026-11-21").unwrap();
    let v = json!({"expires_at": at});
    assert_eq!(relay_token_text(&v, at - 86_400).as_deref(), Some("relay token valid through 2026-11-20"));
    assert_eq!(relay_token_text(&v, at - 1).as_deref(), Some("relay token valid through 2026-11-20"));
    assert_eq!(relay_token_text(&v, at).as_deref(), Some("relay token expired after 2026-11-20"));
}

#[test]
fn a_paired_row_names_the_workers_release_and_update() {
    let cap = Capacity { version: "checkout-1".into(), ..Default::default() };
    let row = |release: Option<&str>, update: Option<Value>| WorkerStatus { paired: true, release: release.map(String::from), update, ..seen(Some(cap.clone()), None) };
    let s = summary(&row(Some("0.2.0"), Some(json!({"state":"draining","to":"0.3.0","mode":"needed","waiting_for":1}))));
    assert!(s.contains("dat 0.2.0, ") && !s.contains("checkout-1"), "{s}");
    assert!(s.contains("updating to 0.3.0 (waiting for 1 job)"), "{s}");
    let n = |u: Value| summary(&row(Some("0.2.0"), Some(u)));
    assert!(n(json!({"state":"draining","to":"0.3.0","mode":"needed","waiting_for":2})).contains("updating to 0.3.0 (waiting for 2 jobs)"));
    assert!(n(json!({"state":"draining","to":"0.3.0","mode":"optional"})).contains("updating to 0.3.0 (waiting for an idle moment)"));
    assert!(n(json!({"state":"draining","to":"0.3.0","mode":"optional","waiting_for":2})).contains("updating to 0.3.0 (waiting for an idle moment, 2 jobs running)"));
    assert!(n(json!({"state":"fetching","to":"0.3.0","mode":"needed"})).contains("updating to 0.3.0 (downloading)"));
    assert!(n(json!({"state":"fetching","to":"0.3.0","mode":"needed","retrying":true})).contains("updating to 0.3.0 (retrying download)"));
    assert!(n(json!({"state":"building","to":"0.3.0","mode":"needed"})).contains("updating to 0.3.0 (building images)"));
    assert!(n(json!({"state":"building","to":"0.3.0","mode":"needed","retrying":true})).contains("updating to 0.3.0 (retrying image build)"));
    assert!(n(json!({"state":"applying","to":"0.3.0","mode":"needed"})).contains("updating to 0.3.0 (applying)"));
    let unknown = n(json!({"state":"quantum","to":"0.3.0","mode":"needed"}));
    assert!(unknown.contains("updating to 0.3.0") && !unknown.contains("0.3.0 ("), "{unknown}");
    // A later release's step, as this build serializes it in `welcome.update`.
    let later = n(json!({"state": crate::update::state::Step::Unknown, "to": "0.3.0", "mode": "needed"}));
    assert!(later.contains("updating to 0.3.0") && !later.contains("0.3.0 ("), "{later}");
    // No release (a checkout) keeps the capacity's version.
    assert!(summary(&row(None, None)).contains("dat checkout-1"));
}

#[test]
fn doctor_warns_about_an_unreachable_worker_and_fails_a_broken_one() {
    let r = doctor_rows(&seen(None, Some("no answer within 15 s")));
    assert_eq!((r.len(), r[0]["ok"].clone(), r[0]["warn"].clone()), (1, json!(true), json!(true)), "{r:?}");
    assert!(r[0]["detail"].as_str().unwrap().contains("dat worker check desk"));
    let mut cap = Capacity { version: "0.1.0".into(), docker: Some("29.1.2".into()), ..Default::default() };
    cap.checks = vec![Check::ok("Docker", "29.1.2"), Check::fail("Sysbox", crate::stack::SYSBOX_FIX)];
    cap.repos.insert("calc".into(), Runnable { ok: true, why: String::new() });
    cap.repos.insert("atlas".into(), Runnable { ok: false, why: "needs image atlas-app:latest".into() });
    let r = doctor_rows(&seen(Some(cap), None));
    assert_eq!((r[0]["name"].clone(), r[0]["ok"].clone()), (json!("Worker desk"), json!(false)));
    assert!(r[0]["detail"].as_str().unwrap().starts_with("Sysbox: install Sysbox"), "{r:?}");
    assert_eq!((r[1]["name"].clone(), r[1]["warn"].clone()), (json!("Worker desk repos"), json!(true)));
    assert_eq!(r[1]["detail"], "atlas: needs image atlas-app:latest; runnable: calc");
}

#[test]
fn a_paired_workers_fixes_name_setup_local_and_its_path() {
    let mut cap = Capacity { version: "0.1.0".into(), ..Default::default() };
    cap.checks = vec![Check::fail("Image dat/agent-base", "stale")];
    let st = WorkerStatus { paired: true, via: Some("relay".into()), stale_images: vec!["dat/agent-base".into()], ..seen(Some(cap), None) };
    let line = summary(&st);
    assert!(line.starts_with("reachable in 4 ms via relay,"), "{line}");
    assert!(line.contains("`dat worker setup --local` on desk") && !line.contains("setup desk"), "{line}");
    let r = doctor_rows(&st);
    let d = r[0]["detail"].as_str().unwrap();
    assert!(d.contains("`dat worker setup --local` there") && !d.contains("setup desk"), "{d}");
    let json = serde_json::to_value(&st).unwrap();
    assert_eq!((json["via"].clone(), json["paired"].clone()), (json!("relay"), json!(true)));
    let ssh = serde_json::to_value(seen(None, Some("x"))).unwrap();
    assert!(ssh.get("via").is_none(), "{ssh}");
}

#[test]
fn worker_text_cannot_forge_rows_or_columns() {
    let mut cap = Capacity::default();
    cap.checks = vec![Check::fail("Dock\ner", "bad\tcol\nFIX  fake")];
    cap.repos.insert("a\nb".into(), Runnable { ok: false, why: "x\ty\nz".into() });
    cap.boxes.mine = vec![MyBox { key: "K\n1".into(), repo: "r\tr".into(), memory: GB, running: true }];
    let st = seen(Some(cap), None);
    for r in doctor_rows(&st) {
        for k in ["name", "detail"] {
            assert!(!r[k].as_str().unwrap().contains(['\n', '\t']), "{r:?}");
        }
    }
    let l = ls_lines(&st);
    assert_eq!(l[0], "desk\tK 1\tr r\t1.0 GiB\t-\trunning");
    assert!(!seen(None, Some("a\nb\tc")).error.is_none());
    assert_eq!(ls_lines(&seen(None, Some("a\nb\tc"))), ["desk: unreachable: a b c"]);
}

#[test]
fn stack_ls_lists_only_this_laptops_boxes_on_a_worker() {
    let mut cap = Capacity::default();
    cap.boxes = BoxLoad { budget: 16 * GB, used: 6 * GB, max: 2, running: 2,
        mine: vec![MyBox { key: "K-1".into(), repo: "atlas".into(), memory: 6 * GB, running: true }] };
    assert_eq!(ls_lines(&seen(Some(cap), None)), [
        "desk\tK-1\tatlas\t6.0 GiB\t-\trunning".to_string(),
        "desk: budget 16.0 GiB, used 6.0 GiB, boxes 2/2 (1 this laptop's)".to_string(),
    ]);
    assert_eq!(ls_lines(&seen(None, Some("down"))), ["desk: unreachable: down"]);
}

fn facts() -> Facts {
    Facts {
        docker: Some("29.1.2".into()), sysbox: true, mount_ok: Some(true), git: true, setsid: true, tmux: Some("tmux 3.4".into()),
        tags: ["dat/agent-base:latest", "dat/agent-playwright:latest", "dat/proxy:latest", "dat/mcp:latest", "dat/box:latest", "dat/egress:latest", "atlas-app:latest", "node:20"]
            .map(String::from).into(),
        ..Default::default()
    }
}

fn needs(stack: Option<StackNeeds>) -> RepoNeeds {
    RepoNeeds { name: "r".into(), image: Some("node:20".into()), stack }
}

fn st(memory: u64, open: bool, plain: &[&str]) -> Option<StackNeeds> {
    Some(StackNeeds { memory, open, plain: plain.iter().map(|s| s.to_string()).collect() })
}

#[test]
fn images_get_latest_unless_tagged() {
    assert_eq!(tagged("dat/box"), "dat/box:latest");
    assert_eq!(tagged("node:20"), "node:20");
    assert_eq!(tagged("localhost:5000/x"), "localhost:5000/x:latest");
    assert_eq!(tagged("x@sha256:ab"), "x@sha256:ab");
}

#[test]
fn a_repo_runs_where_its_images_and_box_needs_are() {
    let agents = vec!["dat/agent-base".to_string()];
    let why = |n: RepoNeeds, f: Facts| runnable(&n, &agents, &f, 8 * GB).why;
    assert!(runnable(&needs(None), &agents, &facts(), 8 * GB).ok);
    assert!(runnable(&needs(st(4 * GB, true, &["atlas-app"])), &agents, &facts(), 8 * GB).ok);
    assert!(why(needs(None), Facts { docker: None, ..facts() }).contains("Docker"));
    assert!(why(needs(None), Facts { tags: Default::default(), ..facts() }).contains("dat/agent-base:latest"));
    assert!(why(needs(st(4 * GB, false, &[])), Facts { sysbox: false, ..facts() }).contains("Sysbox"));
    assert!(why(needs(st(GB, false, &[])), Facts { mount_ok: Some(false), ..facts() }).contains("nosuid"));
    assert!(why(needs(st(16 * GB, false, &[])), facts()).contains("budget"));
    assert!(why(needs(st(GB, false, &["atlas-rabbit"])), facts()).contains("atlas-rabbit:latest"));
    let mut no_egress = facts();
    no_egress.tags.remove("dat/egress:latest");
    assert!(runnable(&needs(st(GB, false, &[])), &agents, &no_egress, 8 * GB).ok, "proxy boxes need no egress image");
    assert!(why(needs(st(GB, true, &[])), no_egress).contains("dat/egress"));
}

#[test]
fn other_laptops_boxes_are_only_counted() {
    let b = |key: &str, memory: u64, running: bool| BoxInfo {
        key: key.into(), root: String::new(), repo: "r".into(), memory, volume: "v".into(), proxy_key: String::new(), managed: true, running,
    };
    let f = Facts { boxes: vec![b("MINE-1", 2 * GB, true), b("THEIRS-1", 4 * GB, true), b("MINE-2", GB, false)], ..facts() };
    let owners = vec![("MINE-1".to_string(), "me".to_string()), ("MINE-2".into(), "me".into()), ("THEIRS-1".into(), "them".into())];
    let c = capacity(&f, &StatusArgs::default(), &Limits { budget: 16 * GB, max: 3 }, Jobs::default(), 0, &owners, "me", Path::new("/w/data/worktrees"));
    assert_eq!((c.boxes.running, c.boxes.used, c.boxes.max, c.boxes.budget), (2, 6 * GB, 3, 16 * GB));
    assert_eq!(c.boxes.mine.iter().map(|m| m.key.as_str()).collect::<Vec<_>>(), ["MINE-1", "MINE-2"]);
    let text = serde_json::to_string(&c).unwrap();
    assert!(!text.contains("THEIRS") && !text.contains("them"), "{text}");
    assert_eq!((c.version.as_str(), c.protocol), (crate::worker::version(), crate::worker::proto::VERSION));
}

#[test]
fn checks_print_the_exact_fix() {
    let wt = Path::new("/home/u/w/data/worktrees");
    let find = |f: Facts, name: &str| checks(&f, wt).into_iter().find(|c| c.name == name).unwrap();
    assert!(checks(&facts(), wt).iter().all(|c| c.ok), "{:?}", checks(&facts(), wt));
    let d = find(Facts { docker: None, docker_denied: true, ..facts() }, "Docker");
    assert!(!d.ok && d.detail.contains("sudo usermod -aG docker $USER"), "{}", d.detail);
    assert!(find(Facts { docker: Some("27.5.1".into()), ..facts() }, "Docker").detail.contains("28 or newer"));
    let m = find(Facts { mount_ok: Some(false), ..facts() }, "Worktrees mount");
    assert!(m.detail.contains("sudo mount --bind -o nosuid,nodev /home/u/w/data/worktrees") && m.detail.contains("/etc/fstab"), "{}", m.detail);
    assert!(find(Facts { sysbox: false, ..facts() }, "Sysbox").detail.contains("sysbox-runc"));
    assert!(!find(Facts { git: false, ..facts() }, "Git").ok);
    let t = find(Facts { tmux: None, ..facts() }, "tmux");
    assert!(t.ok && t.warn && t.detail.starts_with("missing → jobs not attachable"), "{t:?}");
    assert!(find(Facts { mount_ok: None, ..facts() }, "Worktrees mount").detail.contains("findmnt failed or timed out"));
    let late = Facts { sysbox: false, tags: Default::default(), timed_out: ["docker info", "docker images", "docker ps"].into(), ..facts() };
    assert!(find(late.clone(), "Sysbox").detail.contains("timed out"));
    assert!(find(late.clone(), "Image dat/box").detail.contains("timed out"));
    assert!(!find(late.clone(), "Boxes").ok);
    assert!(runnable(&needs(None), &[], &late, GB).why.contains("timed out"));
    assert!(!find(Facts { tags: Default::default(), ..facts() }, "Image dat/box").ok);
}

fn fake_docker(dir: &Path, script: &str) -> String {
    let p = dir.join("docker");
    crate::worker::testing::write_script(&p, &format!("#!/bin/sh\n[ \"$1\" = noop ] && exit 0\n{script}"));
    p.display().to_string()
}

#[tokio::test]
async fn facts_come_from_docker_and_keep_only_this_roots_boxes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("w");
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let docker = fake_docker(&bin, &format!(r#"case "$1" in
  version) echo 29.1.2 ;;
  info) echo '{{"runc":{{}},"sysbox-runc":{{}}}}' ;;
  images) printf 'dat/box:latest\ndat/proxy:latest\n<none>:<none>\nnode:20\n' ;;
  image) printf 'abc123\nnot a digest\n' ;;
  ps) printf 'K1\tr\t1024\tv\t\ttrue\trunning\t\t{root}\nK2\tr\t2048\tv\t\ttrue\trunning\t\t/elsewhere\n' ;;
esac
"#, root = root.display()));
    let f = gather(Some(&docker), &root).await;
    assert_eq!(f.docker.as_deref(), Some("29.1.2"));
    assert!(f.sysbox);
    assert_eq!(f.tags, ["dat/box:latest", "dat/proxy:latest", "node:20"].map(String::from).into());
    assert_eq!(f.setup_labels, [("dat/box".to_string(), "abc123".to_string()), ("dat/proxy".into(), String::new())].into());
    assert_eq!(f.boxes.iter().map(|b| b.key.as_str()).collect::<Vec<_>>(), ["K1"]);
}

#[tokio::test]
async fn a_hung_or_denied_docker_is_bounded_and_unquoted() {
    let tmp = tempfile::tempdir().unwrap();
    let docker = fake_docker(tmp.path(), "exec sleep 30\n");
    let t = std::time::Instant::now();
    let f = gather(Some(&docker), &tmp.path().join("w")).await;
    assert!(f.docker.is_none() && !f.docker_denied);
    assert!(t.elapsed() < PROBE_LIMIT + Duration::from_secs(1), "{:?}", t.elapsed());
    assert!(f.timed_out.contains("docker version"), "{:?}", f.timed_out);
    let d = checks(&f, Path::new("/w")).into_iter().find(|c| c.name == "Docker").unwrap();
    assert!(d.detail.contains("timed out"), "{}", d.detail);
    assert!(runnable(&needs(None), &[], &f, GB).why.contains("in time"));
    let docker = fake_docker(tmp.path(), "echo 'Got permission denied while trying to connect to unix:///secret/path' >&2; exit 1\n");
    let f = gather(Some(&docker), &tmp.path().join("w")).await;
    assert!(f.docker.is_none() && f.docker_denied);
    let c = capacity(&f, &StatusArgs::default(), &Limits { budget: GB, max: 1 }, Jobs::default(), 0, &[], "me", Path::new("/w"));
    assert!(!serde_json::to_string(&c).unwrap().contains("secret"));
}

#[test]
fn status_questions_are_bounded() {
    let check = |v: serde_json::Value| check_args(&serde_json::from_value(v).unwrap());
    let a: StatusArgs = serde_json::from_value(json!({"id": 7})).unwrap();
    assert_eq!((a.id, serde_json::from_value::<StatusArgs>(json!({})).unwrap().id), (7, 0), "a missing id is 0");
    let c = capacity(&facts(), &a, &Limits { budget: GB, max: 1 }, Jobs::default(), 0, &[], "me", Path::new("/w"));
    assert_eq!((c.id, c.error.as_str()), (7, ""));
    assert!(!serde_json::to_string(&c).unwrap().contains("\"error\""), "no error field on an answer");
    assert!(check(json!({"agent_images": ["dat/agent-base"], "repos": [
        {"name": "calc", "image": "node:20", "stack": {"memory": 1, "open": false, "plain": ["atlas-app"]}}]})).is_ok());
    assert!(check(json!({"repos": [{"name": "a/b"}]})).is_err());
    assert!(check(json!({"repos": [{"name": "x", "image": "-oops"}]})).is_err());
    assert!(check(json!({"agent_images": ["a b"]})).is_err());
    assert!(check(json!({"repos": [{"name": "x", "stack": {"memory": 1, "open": false, "plain": ["atlas-app:dev"]}}]})).is_err());
    assert!(check(json!({"repos": [{"name": "x"}, {"name": "x"}]})).is_err());
    let many: Vec<serde_json::Value> = (0..65).map(|i| json!({"name": format!("r{i}")})).collect();
    assert!(check(json!({"repos": many})).is_err());
    assert!(serde_json::from_value::<StatusArgs>(json!({"repos": [], "paths": ["/etc"]})).is_err(), "unknown fields are refused");
}

#[tokio::test]
async fn an_outdated_worker_is_reachable_and_says_update() {
    let tmp = tempfile::tempdir().unwrap();
    crate::profile::test_bundle(tmp.path(),
        "workers:\n  old: {root: /tmp/o, command: [sh, -c, 'read l; echo \"{\\\"ok\\\":{\\\"version\\\":99,\\\"worker\\\":\\\"old\\\"}}\"; sleep 5']}\n", "{}\n");
    let p = crate::profile::load(tmp.path(), "t").unwrap();
    let all = status_all(tmp.path(), &p, &[], Duration::from_secs(3)).await;
    assert!(all[0].reachable, "{:?}", all[0]);
    assert!(all[0].error.as_deref().unwrap().starts_with("update dat on old"), "{:?}", all[0]);
    assert!(summary(&all[0]).starts_with("reachable, no status: update dat on old"), "{}", summary(&all[0]));
}

#[test]
fn status_json_hides_the_ask_id() {
    let s = WorkerStatus { name: "w".into(), capacity: Some(Capacity { id: 7, version: "1".into(), ..Default::default() }), ..Default::default() };
    let v = serde_json::to_value(&s).unwrap();
    assert!(v["capacity"].get("id").is_none() && v["capacity"]["version"] == "1", "{v}");
}

#[tokio::test]
async fn one_dead_worker_does_not_stall_the_others() {
    let tmp = tempfile::tempdir().unwrap();
    crate::profile::test_bundle(tmp.path(),
        "workers:\n  hangs: {root: /tmp/h, command: [sleep, '30']}\n  dies: {root: /tmp/d, command: ['false']}\n", "{}\n");
    let p = crate::profile::load(tmp.path(), "t").unwrap();
    let started = std::time::Instant::now();
    let all = status_all(tmp.path(), &p, &[], Duration::from_secs(1)).await;
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    assert_eq!(all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["dies", "hangs"]);
    assert!(all.iter().all(|s| !s.reachable && s.capacity.is_none()));
    assert!(all[1].error.as_deref().unwrap().contains("no answer within 1 s"), "{:?}", all[1]);
    assert!(summary(&all[0]).starts_with("unreachable: "), "{}", summary(&all[0]));
}

#[test]
fn setup_host_repos_stay_on_the_laptop() {
    let tmp = tempfile::tempdir().unwrap();
    crate::profile::test_bundle(tmp.path(), "{}\n",
        "calc: {vcs: local, source: /x}\nweb: {vcs: local, source: /y, commands: {setup_host: npm ci --ignore-scripts}}\n");
    let p = crate::profile::load(tmp.path(), "t").unwrap();
    let (args, own) = laptop_needs(tmp.path(), &p);
    assert_eq!(args.repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["calc"]);
    assert_eq!(args.agent_images, ["dat/agent-base"], "no config/agents.yaml: the default image");
    assert!(!own["web"].ok && own["web"].why.contains("setup_host"));
}

#[test]
fn repos_a_worker_cannot_take_are_judged_on_the_laptop() {
    let tmp = tempfile::tempdir().unwrap();
    let many: Vec<String> = (0..=MAX_PLAIN).map(|i| format!("p{i}")).collect();
    crate::profile::test_bundle(tmp.path(), "{}\n", &format!(
        "calc: {{vcs: local, source: /x}}\n\
             reg: {{vcs: local, source: /y, stack: {{dockerfile: Dockerfile, preload_images: [redis, 'registry.local:5000/team/redis']}}}}\n\
             many: {{vcs: local, source: /z, stack: {{dockerfile: Dockerfile, preload_images: [{}]}}}}\n\
             odd: {{vcs: local, source: /o, image: 'node 20'}}\n", many.join(", ")));
    let p = crate::profile::load(tmp.path(), "t").unwrap();
    let (args, own) = laptop_needs(tmp.path(), &p);
    assert_eq!(args.repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["calc"]);
    check_args(&args).expect("the worker takes the rest of the question");
    assert!(!own["reg"].ok && own["reg"].why.contains("registry.local:5000/team/redis"), "{:?}", own["reg"]);
    assert!(!own["many"].ok && own["many"].why.contains("33 plain preload images"), "{:?}", own["many"]);
    assert!(!own["odd"].ok && own["odd"].why.contains("node 20"), "{:?}", own["odd"]);
}
