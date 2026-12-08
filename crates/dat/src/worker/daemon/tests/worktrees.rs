use super::*;

#[tokio::test]
async fn jobs_and_gates_on_one_worktree_take_turns() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let wt = tmp.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let t = std::time::Instant::now();
    for id in ["s1", "s2"] {
        let mut job = fake_job(&["x"; 5], 100);
        job.id = format!("job-{id}");
        job.worktree = Some(wt.clone());
        c.send(&start(id, "agent_job", serde_json::to_value(&job).unwrap())).await;
        c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
    }
    let mut done = vec![];
    while done.len() < 2 {
        if let Some(Msg::Result { id, err, .. }) = c.recv().await {
            assert_eq!(err, None, "{id}");
            done.push((id, t.elapsed()));
        }
    }
    // Each job sleeps 500 ms: both done in under 1 s means they overlapped.
    assert!(done[1].1 >= Duration::from_millis(1000), "the second job waited for the first: {done:?}");
}

#[tokio::test]
async fn every_key_a_laptop_touches_becomes_its_own() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
    let owner = |k: &str| std::fs::read_to_string(tmp.path().join("data/worker/owners").join(k)).ok();
    let wt = tmp.path().join("data/worktrees/K-U");
    std::fs::create_dir_all(&wt).unwrap();
    b.run("u1", "git", json!({"wt": wt, "op": "head"})).await.unwrap();
    assert_eq!(owner("K-U").as_deref(), Some("laptop-b"), "git claims an unowned worktree");
    assert!(a.run("u2", "git", json!({"wt": wt, "op": "head"})).await.unwrap_err().contains("belongs to another laptop"));
    a.run("u3", "sweep", json!({"key": "K-S"})).await.unwrap();
    assert_eq!(owner("K-S").as_deref(), Some("laptop-a"), "sweep claims an unowned key");
    // Reap frees a key only once its worktree is gone.
    a.run("u4", "gate", gate_args(tmp.path(), "K-R", "K-R", "vcs: local")).await.unwrap();
    a.run("u5", "prepare_worktree", json!({"key": "K-G", "repo_name": "calc", "branch": "dat-K-G", "start": "a".repeat(40)})).await.unwrap();
    let reaped = a.run("u6", "reap", json!({"keep": ["K-G", "K-R"]})).await.unwrap();
    assert_eq!(reaped["removed"], json!(["K-G", "K-R", "K-U"]), "the fake echoes keep");
    assert_eq!(owner("K-R").as_deref(), Some("laptop-a"), "K-R's worktree is still there");
    assert_eq!(owner("K-G"), None, "K-G has no worktree");
}

#[tokio::test]
async fn a_job_id_belongs_to_the_laptop_that_used_it_first() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
    let job = serde_json::to_value(fake_job(&["x"], 0)).unwrap();
    a.run("j1", "agent_job", job.clone()).await.unwrap();
    assert_eq!(std::fs::read_to_string(tmp.path().join("data/jobs/job-1/.owner")).unwrap(), "laptop-a");
    a.run("j2", "agent_job", job.clone()).await.unwrap();
    // B's op never names A's job: a restart would otherwise remove A's container.
    let mut slow = fake_job(&["x"; 20], 200);
    slow.id = "job-1".into();
    b.send(&start("j3", "agent_job", serde_json::to_value(&slow).unwrap())).await;
    assert!(matches!(b.recv().await, Some(Msg::Started { .. })));
    assert_eq!(d.daemon.ops.meta("j3").unwrap().job, None);
    b.send(&Msg::Follow { id: "j3".into(), from_seq: 0 }).await;
    assert!(b.follow_to_end("j3").await.1.unwrap_err().contains("job job-1 belongs to another laptop"));
}

#[tokio::test]
async fn git_and_restart_wait_for_the_worktrees_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let wt = tmp.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut job = fake_job(&["x"; 5], 100);
    job.worktree = Some(wt.clone());
    c.send(&start("s1", "agent_job", serde_json::to_value(&job).unwrap())).await;
    c.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.send(&start("g1", "git", json!({"wt": wt, "op": {"reset_to": {"sha": "a".repeat(40)}}}))).await;
    c.send(&Msg::Follow { id: "g1".into(), from_seq: 0 }).await;
    c.send(&start("g2", "restart", json!({"wt": wt, "branch": "dat-K-1", "base": "a".repeat(40)}))).await;
    c.send(&Msg::Follow { id: "g2".into(), from_seq: 0 }).await;
    let mut order = vec![];
    while order.len() < 3 {
        if let Some(Msg::Result { id, err, .. }) = c.recv().await {
            assert_eq!(err, None, "{id}");
            order.push(id);
        }
    }
    assert_eq!(order[0], "s1", "git and restart waited for the job: {order:?}");
}

#[test]
fn the_worker_owner_sets_its_box_limits() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(worker_boxes(tmp.path()).unwrap().max, crate::profile::Boxes::default().max);
    std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
    std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {memory_budget: 4g, max: 1}\n").unwrap();
    let b = worker_boxes(tmp.path()).unwrap();
    assert_eq!((b.memory_budget.as_deref(), b.max), (Some("4g"), 1));
    std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 0}\n").unwrap();
    assert!(worker_boxes(tmp.path()).is_err());
}
