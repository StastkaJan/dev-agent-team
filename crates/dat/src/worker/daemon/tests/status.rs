use super::*;

#[tokio::test]
async fn status_names_only_the_asking_laptops_runs() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
    std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 3}\njobs_max: 4\n").unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let mut a = Client::hello_as(&sock, "laptop-a").await;
    let mut job = serde_json::to_value(fake_job(&["l1", "l2", "l3", "l4"], 300)).unwrap();
    job["id"] = json!("job-of-a");
    a.send(&start("op-of-a", "agent_job", job)).await;
    assert!(matches!(a.recv().await, Some(Msg::Started { .. })));
    let ask = json!({"agent_images": ["dat/agent-base"], "repos": [{"name": "calc", "image": "dat/agent-base"}]});
    let mut b = Client::hello_as(&sock, "laptop-b").await;
    b.send(&Msg::Status(ask.clone())).await;
    let Some(Msg::Capacity(v)) = b.recv().await else { panic!("no capacity") };
    let cap: crate::worker::status::Capacity = serde_json::from_value(v.clone()).unwrap();
    assert_eq!((cap.version.as_str(), cap.protocol), (crate::worker::version(), proto::VERSION));
    assert_eq!((cap.jobs.running, cap.jobs.mine, cap.jobs.max, cap.ops), (1, 0, Some(4), 1));
    assert_eq!(cap.boxes.max, 3);
    assert!(cap.docker.is_none(), "in-process daemons never ask the host's Docker");
    assert!(!cap.repos["calc"].ok && cap.repos["calc"].why.contains("Docker"), "{:?}", cap.repos);
    let text = v.to_string();
    for private in ["job-of-a", "op-of-a", "laptop-a", "sekrit-token"] {
        assert!(!text.contains(private), "{private} in {text}");
    }
    a.send(&Msg::Status(ask)).await;
    loop {
        match a.recv().await {
            Some(Msg::Capacity(v)) => break assert_eq!(v["jobs"]["mine"], 1),
            Some(_) => continue,
            None => panic!("closed"),
        }
    }
    b.send(&Msg::Status(json!({"id": 9, "repos": [{"name": "../x"}]}))).await;
    let Some(Msg::Capacity(v)) = b.recv().await else { panic!("no reply") };
    assert_eq!(v["id"], 9);
    assert!(v["error"].as_str().unwrap().starts_with("status:"), "{v}");
    b.send(&Msg::Status(json!({"id": 10, "bogus": true}))).await;
    let Some(Msg::Capacity(v)) = b.recv().await else { panic!("no reply") };
    assert_eq!((v["id"].as_u64(), v["error"].as_str()), (Some(10), Some("status: bad arguments")));
}

#[tokio::test]
async fn a_bad_worker_profile_fails_status_without_quoting_it() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
    std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "jobs_max: sekrit-value\n").unwrap();
    let mut c = Client::hello_as(&socket_path(tmp.path()), "laptop").await;
    c.send(&Msg::Status(json!({"id": 3}))).await;
    let Some(Msg::Capacity(v)) = c.recv().await else { panic!("no reply") };
    assert_eq!(v["id"], 3);
    let e = v["error"].as_str().unwrap().to_string();
    assert!(e.starts_with("status:") && e.contains("jobs_max"), "{e}");
    assert!(!e.contains("sekrit") && !e.contains(&tmp.path().display().to_string()), "{e}");
}

#[test]
fn the_worker_owner_caps_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(worker_jobs_max(tmp.path()).unwrap(), None);
    std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
    std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 1}\n").unwrap();
    assert_eq!(worker_jobs_max(tmp.path()).unwrap(), None);
    std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "jobs_max: 2\n").unwrap();
    assert_eq!(worker_jobs_max(tmp.path()).unwrap(), Some(2));
    std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "jobs_max: 0\n").unwrap();
    assert!(worker_jobs_max(tmp.path()).is_err());
}

/// A fake docker for status: `version` answers, `ps` lists boxes `MINE-1` and `CANARY-THEIRS`
/// of `root`. With a `hang` file beside it, `version` answers after 4.5 s and the rest
/// hangs: 4.5 s plus a whole `PROBE_LIMIT` is past `GATHER_LIMIT`, so only the deadline
/// keeps the answer at 8 s.
fn status_docker(dir: &Path, root: &Path) -> String {
    let docker = dir.join("docker");
    crate::worker::testing::write_script(&docker, &format!(r#"#!/bin/sh
d=$(dirname "$0")
[ "$1" = noop ] && exit 0
[ "$1" = version ] && echo x >> "$d/versions"
if [ -e "$d/hang" ]; then
  [ "$1" = version ] && {{ sleep 4.5; echo 29.1.2; exit 0; }}
  exec sleep 60
fi
case "$*" in
  *status=*) exit 0 ;;
  version*) echo 29.1.2 ;;
  *label=dat.box*) printf 'MINE-1\tcalc\t1024\tv1\t\ttrue\trunning\t\t{root}\nCANARY-THEIRS\tcalc\t2048\tv2\t\ttrue\trunning\t\t{root}\n' ;;
esac
exit 0
"#, root = root.display()));
    docker.display().to_string()
}

#[tokio::test]
async fn status_names_another_laptops_box_only_as_a_count() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, bin) = (tmp.path().join("w"), tmp.path().join("bin"));
    std::fs::create_dir_all(&bin).unwrap();
    let _d = spawn_with_docker(&root, Arc::new(FakeExecutor), &status_docker(&bin, &root)).await.unwrap();
    let owners = root.join("data/worker/owners");
    std::fs::create_dir_all(&owners).unwrap();
    std::fs::write(owners.join("MINE-1"), "laptop-a").unwrap();
    std::fs::write(owners.join("CANARY-THEIRS"), "laptop-canary").unwrap();
    let mut a = Client::hello_as(&socket_path(&root), "laptop-a").await;
    a.send(&Msg::Status(json!({"id": 1}))).await;
    let Some(Msg::Capacity(v)) = a.recv().await else { panic!("no capacity") };
    let cap: crate::worker::status::Capacity = serde_json::from_value(v.clone()).unwrap();
    assert_eq!((cap.id, cap.docker.as_deref(), cap.boxes.running, cap.boxes.used), (1, Some("29.1.2"), 2, 3072));
    assert_eq!(cap.boxes.mine.iter().map(|m| m.key.as_str()).collect::<Vec<_>>(), ["MINE-1"]);
    let text = v.to_string();
    assert!(!text.contains("CANARY") && !text.contains("laptop-canary"), "{text}");
}

#[tokio::test]
async fn a_docker_that_hangs_after_version_is_cut_at_the_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, bin) = (tmp.path().join("w"), tmp.path().join("bin"));
    std::fs::create_dir_all(&bin).unwrap();
    let _d = spawn_with_docker(&root, Arc::new(FakeExecutor), &status_docker(&bin, &root)).await.unwrap();
    std::fs::write(bin.join("hang"), "").unwrap();
    let mut c = Client::hello_as(&socket_path(&root), "laptop").await;
    let t = std::time::Instant::now();
    c.send(&Msg::Status(json!({"id": 5, "repos": [{"name": "calc", "image": "node:20"}]}))).await;
    let Some(Msg::Capacity(v)) = c.recv().await else { panic!("no capacity") };
    let took = t.elapsed();
    assert!(took < crate::worker::status::GATHER_LIMIT + Duration::from_millis(1_500), "{took:?}");
    let cap: crate::worker::status::Capacity = serde_json::from_value(v).unwrap();
    assert_eq!((cap.id, cap.error.as_str(), cap.docker.as_deref()), (5, "", Some("29.1.2")));
    let sysbox = cap.checks.iter().find(|c| c.name == "Sysbox").unwrap();
    assert!(!sysbox.ok && sysbox.detail.contains("timed out"), "{sysbox:?}");
    assert!(cap.checks.iter().any(|c| c.name == "Boxes" && !c.ok));
    assert!(!cap.repos["calc"].ok && cap.repos["calc"].why.contains("timed out"), "{:?}", cap.repos);
}

#[tokio::test]
async fn a_laptop_that_asks_and_never_reads_holds_one_status_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, bin) = (tmp.path().join("w"), tmp.path().join("bin"));
    std::fs::create_dir_all(&bin).unwrap();
    let d = spawn_with_docker(&root, Arc::new(FakeExecutor), &status_docker(&bin, &root)).await.unwrap();
    let mut c = Client::hello_as(&socket_path(&root), "laptop").await;
    // Never reads: the session's queue and socket fill, then its reader waits.
    let flood = tokio::spawn(async move {
        for id in 0..50_000u64 {
            c.send(&Msg::Status(json!({"id": id}))).await;
        }
        c
    });
    let versions = || std::fs::read_to_string(bin.join("versions")).unwrap_or_default().lines().count();
    let mut seen = vec![];
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(d.daemon.status_pending.load(Ordering::SeqCst) <= 1, "one answer in flight per session");
        seen.push(versions());
    }
    assert!(!flood.is_finished(), "the daemon stopped reading the flood");
    assert_eq!(seen[3], seen[5], "no more probes run once the session is full: {seen:?}");
    assert!(seen[5] <= OUT_CAP + 2, "{seen:?}");
    assert_eq!(d.daemon.status_slots.available_permits(), STATUS_AT_ONCE, "a waiting reply holds no worker-wide slot");
    flood.abort();
}
