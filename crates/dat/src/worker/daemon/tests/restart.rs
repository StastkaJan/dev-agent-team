use super::*;

#[test]
fn crashed_shells_are_stopped_in_every_writable_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let wts = tmp.path().join("data/worktrees");
    for d in ["K-1", "peers/pr/K-2", "peers/pr/K-3"] { std::fs::create_dir_all(wts.join(d)).unwrap(); }
    for m in ["K-1.box-shell", "peers/pr/K-2.box-shell", "K-9.setup-done"] { std::fs::write(wts.join(m), "").unwrap(); }
    let mut found = crashed_shells(tmp.path());
    found.sort();
    assert_eq!(found, [("K-1".to_string(), wts.join("K-1")), ("K-2".to_string(), wts.join("peers/pr/K-2"))]);
}

/// What a daemon killed mid-job leaves (ADR 0007): op `id` running, its first line sent,
/// and job `job`'s session running `agent` (no Drop ran, so the session lives on).
fn leave_session_job(root: &Path, tmux_bin: &Path, id: &str, job: &str, agent: &Path) {
    use crate::worker::tmux::{Job, Spool};
    let ops = OpStore::new(root).unwrap();
    let session = dat_remote::server::term::job_session(job);
    let meta = Meta { op: "agent_job".into(), created: crate::db::now(), job: Some(job.into()), proxy_key: Some("p".repeat(32)), owner: None, session: session.clone() };
    ops.create(id, &meta).unwrap();
    ops.append(id, &json!({"line": "first"})).unwrap();
    let job_dir = root.join("data/jobs").join(job);
    std::fs::create_dir_all(&job_dir).unwrap();
    let tmux = crate::worker::tmux::probe(root, tmux_bin).unwrap();
    let spool = Spool::of(&job_dir);
    let text = crate::worker::tmux::script(&spool, &job_dir.join("stream.jsonl"), &agent.display().to_string(), &[]);
    std::mem::forget(Job::start(tmux, &session.unwrap(), &job_dir, spool, &text, &[]).unwrap());
    std::fs::write(Spool::of(&job_dir).adopt(), r#"{"token_var":"CLAUDE_CODE_OAUTH_TOKEN","deadline":9999999999}"#).unwrap();
}

#[tokio::test]
async fn a_restarted_daemon_follows_on_the_jobs_left_in_tmux_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, bin) = (tmp.path().join("w"), tmp.path().join("bin"));
    std::fs::create_dir_all(&bin).unwrap();
    let tmux_bin = crate::worker::tmux::fake_tmux(&bin);
    let docker = bin.join("docker");
    // Its container's env holds the login, which the new daemon reads back to redact.
    crate::worker::testing::write_script(&docker, "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/docker.log\"\n\
        [ \"$1\" = inspect ] && printf 'HOME=/tmp\\nCLAUDE_CODE_OAUTH_TOKEN=sekrit\\n'\nexit 0\n");
    let go = bin.join("go");
    let done = bin.join("done-agent");
    crate::worker::testing::write_script(&done, &format!("#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf 'first\\n'\n\
        while [ ! -e '{}' ]; do sleep 0.05; done\n\
        printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done with sekrit\",\"structured_output\":{{\"status\":\"done\"}}}}'\n", go.display()));
    let hang = bin.join("hang-agent");
    crate::worker::testing::write_script(&hang, "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf 'first\\n'\nexec sleep 60\n");
    leave_session_job(&root, &tmux_bin, "a1", "job-1", &done);
    leave_session_job(&root, &tmux_bin, "a2", "job-2", &hang);
    // A third one without its session (the machine rebooted) fails as before.
    leave_session_job(&root, &tmux_bin, "a3", "job-3", &hang);
    crate::worker::tmux::probe(&root, &tmux_bin).unwrap().kill_job("dat-job-job-3");

    let d = spawn_with_tmux(&root, Arc::new(FakeExecutor), &docker.display().to_string(), &tmux_bin).await.unwrap();
    assert_eq!(d.adopted, ["a1", "a2"]);
    assert_eq!(d.restarted.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["a3"]);
    assert!(!root.join("data/jobs/job-3/session").exists(), "a lost job's raw output goes");

    std::fs::write(&go, "").unwrap();
    let mut c = Client::hello(&socket_path(&root)).await;
    c.send(&Msg::Follow { id: "a1".into(), from_seq: 0 }).await;
    let (events, result) = c.follow_to_end("a1").await;
    assert_eq!(events.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [0, 1], "the seq goes on: {events:?}");
    assert_eq!(events[0].1["line"], "first", "the line the old daemon sent is not sent again");
    assert!(events[1].1["line"].as_str().unwrap().contains("done with <redacted>"), "{events:?}");
    let out = result.unwrap();
    assert_eq!(out["output"]["status"], "done");
    assert!(!out.to_string().contains("sekrit"), "{out}");
    assert!(!root.join("data/jobs/job-1/session").exists(), "the spool goes with the job");

    // Cancel ends the session and removes the container.
    c.send(&Msg::Cancel { id: "a2".into() }).await;
    c.send(&Msg::Follow { id: "a2".into(), from_seq: 0 }).await;
    assert_eq!(c.follow_to_end("a2").await.1, Err("cancelled".into()));
    assert!(std::fs::read_to_string(bin.join("tmux.log")).unwrap().contains("kill-session -t =dat-job-job-2"));
    assert!(std::fs::read_to_string(bin.join("docker.log")).unwrap().lines().any(|l| l == "rm -f dat-job-2"));
    assert!(!crate::worker::tmux::probe(&root, &tmux_bin).unwrap().has_session("dat-job-job-2"));
}

#[tokio::test]
async fn a_restarted_daemon_fails_the_ops_it_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&start("a3", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 200)).unwrap())).await;
    c.recv().await;
    d.kill();
    let d2 = up(tmp.path()).await;
    assert_eq!(d2.restarted.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["a3"]);
    let meta = &d2.restarted[0].1;
    assert_eq!(meta.job.as_deref(), Some("job-1"), "what the restart must clean up");
    let pk = meta.proxy_key.as_deref().unwrap();
    assert!(pk.len() == 32 && pk != "k", "the daemon's own proxy key, not the laptop's: {pk}");
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&Msg::Follow { id: "a3".into(), from_seq: 0 }).await;
    let (_, result) = c.follow_to_end("a3").await;
    assert!(result.unwrap_err().starts_with("WorkerRestarted"));
}

/// A docker that logs its calls; `ps … status=paused` prints `paused_out`, `ps … status=running`
/// prints `running_out`, and `exec <box> …` fails for the boxes listed in `exec_fails`.
fn host_docker(dir: &Path) -> String {
    let docker = dir.join("docker");
    crate::worker::testing::write_script(&docker, r#"#!/bin/sh
d=$(dirname "$0")
[ "$1" = noop ] && exit 0
printf '%s\n' "$*" >> "$d/docker.log"
case "$*" in
  *status=paused*) [ -e "$d/paused_out" ] && cat "$d/paused_out" ;;
  *status=running*) [ -e "$d/running_out" ] && cat "$d/running_out" ;;
  exec\ *) grep -qx "$2" "$d/exec_fails" 2>/dev/null && exit 1 ;;
esac
exit 0
"#);
    docker.display().to_string()
}

#[tokio::test]
async fn every_reap_thaws_this_roots_stranded_boxes() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, bin) = (tmp.path().join("root"), tmp.path().join("bin"));
    std::fs::create_dir_all(&bin).unwrap();
    let docker = host_docker(&bin);
    let _d = spawn_with_docker(&root, Arc::new(FakeExecutor), &docker).await.unwrap();
    let log = || std::fs::read_to_string(bin.join("docker.log")).unwrap_or_default();
    assert!(!log().contains("unpause"), "nothing was paused at start: {}", log());
    // A late pause, after the daemon started: only a reap can thaw it now.
    let id = crate::runner::root_id(&root).unwrap();
    let paused = [format!("dat-box-I2-OURS\t{id}\t"), "dat-box-I2-THEIRS\tanother-root\t".into(), "dat-box-I2-OLD\t\t".into()];
    std::fs::write(bin.join("paused_out"), paused.join("\n") + "\n").unwrap();
    let mut c = Client::hello(&socket_path(&root)).await;
    c.run("r1", "reap", json!({"keep": []})).await.unwrap();
    let unpaused: Vec<String> = log().lines().filter_map(|l| l.strip_prefix("unpause ").map(String::from)).collect();
    assert_eq!(unpaused, ["dat-box-I2-OURS"], "never another root's, nor an unlabelled one: {}", log());
}

#[tokio::test]
async fn a_restarted_daemon_stops_gates_left_in_its_own_boxes() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, bin) = (tmp.path().join("root"), tmp.path().join("bin"));
    std::fs::create_dir_all(&bin).unwrap();
    let docker = host_docker(&bin);
    let id = crate::runner::root_id(&root).unwrap();
    let running = [
        format!("dat-box-I1-OK\t{id}\t"),
        format!("dat-box-I1-FAIL\t{id}\t"),
        "dat-box-I1-THEIRS\tanother-root\t".to_string(),
        "dat-box-I1-OLD\t\t".to_string(),
    ];
    std::fs::write(bin.join("running_out"), running.join("\n") + "\n").unwrap();
    std::fs::write(bin.join("exec_fails"), "dat-box-I1-FAIL\n").unwrap();
    let ready = |k: &str| root.join("data/boxes").join(k).join("ready");
    for k in ["I1-OK", "I1-FAIL", "I1-THEIRS", "I1-OLD"] {
        std::fs::create_dir_all(ready(k).parent().unwrap()).unwrap();
        std::fs::write(ready(k), "").unwrap();
    }
    let _d = spawn_with_docker(&root, Arc::new(FakeExecutor), &docker).await.unwrap();
    let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
    let execs: Vec<&str> = log.lines().filter(|l| l.starts_with("exec ")).collect();
    assert_eq!(execs.iter().map(|l| l.split(' ').nth(1).unwrap()).collect::<Vec<_>>(), ["dat-box-I1-OK", "dat-box-I1-FAIL"],
        "only this root's boxes; never another root's or an unlabelled one: {log}");
    assert!(execs[0].contains("name=^dat-gate-") && execs[0].contains("DAT_GATE=.*"), "{}", execs[0]);
    assert!(ready("I1-OK").exists(), "its gates were stopped: the box is reused");
    assert!(!ready("I1-FAIL").exists(), "not confirmed stopped: the next gate rebuilds the box");
    assert!(ready("I1-THEIRS").exists() && ready("I1-OLD").exists());
}

#[tokio::test]
async fn a_second_daemon_leaves_the_op_store_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let ops = OpStore::new(tmp.path()).unwrap();
    ops.create("r1", &Meta { op: "gate".into(), created: crate::db::now(), job: None, proxy_key: None, owner: None, session: None }).unwrap();
    let held = lock_root(tmp.path()).unwrap().expect("the first lock");
    assert!(lock_root(tmp.path()).unwrap().is_none(), "one daemon per root");
    // The lock is checked before any store opens: the running op stays the first daemon's.
    run(tmp.path()).await.unwrap();
    assert_eq!(ops.status("r1").unwrap(), Some(Status::Running));
    assert!(!socket_path(tmp.path()).exists());
    drop(held);
    // A child that a parallel test is spawning holds a copy of the lock's fd until it execs.
    let t0 = std::time::Instant::now();
    while lock_root(tmp.path()).unwrap().is_none() {
        assert!(t0.elapsed() < Duration::from_secs(5), "free once its holder is gone");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn stale_cleanup_matches_this_roots_label_in_canonical_form() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("worker root");
    std::fs::create_dir_all(root.join("data/proxy/allow")).unwrap();
    std::os::unix::fs::symlink(&root, tmp.path().join("link")).unwrap();
    let (bin, other) = (tmp.path().join("bin"), tmp.path().join("other"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    crate::worker::testing::fake_docker_path(&bin);
    let id = crate::runner::root_id(&root).unwrap();
    let ps = [
        format!("c1\t\t{}", root.display()),
        format!("c2\t\t{}/", root.display()),
        format!("c3\t\t{}", tmp.path().join("link").display()),
        "c4\t\t".to_string(),
        "c5\t\t<no value>".to_string(),
        format!("c6\t\t{}", other.display()),
        format!("c7\t\t{}/../worker root", other.display()),
        // The id decides when there is one: another root's id at this very path stays.
        format!("c8\t{id}\t/somewhere/else"),
        format!("c9\tanother-roots-id\t{}", root.display()),
        // A relative path never matches, wherever the daemon runs.
        "c10\t\tworker root".to_string(),
    ];
    std::fs::write(bin.join("ps_out"), ps.join("\n") + "\n").unwrap();
    std::fs::write(root.join("data/proxy/allow/pk1"), "x").unwrap();
    std::fs::write(root.join("data/proxy/allow/pk2"), "x").unwrap();
    let lost = Meta { op: "agent_job".into(), created: 0, job: Some("job-1".into()), proxy_key: Some("pk1".into()), owner: None, session: None };
    remove_stale_with(&bin.join("docker").display().to_string(), &root, &[("a1".into(), lost)], &["c2".into()]);
    let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
    let removed: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("rm -f ")).collect();
    assert_eq!(removed, ["c1", "c3", "c7", "c8"], "{log}");
    assert!(!root.join("data/proxy/allow/pk1").exists(), "the lost job's allowlist");
    assert!(root.join("data/proxy/allow/pk2").exists());
}

#[test]
fn a_failing_docker_ps_is_logged_and_removes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let fail = tmp.path().join("docker");
    crate::worker::testing::write_script(&fail, "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/docker.log\"\nexit 1\n");
    remove_stale_with(&fail.display().to_string(), tmp.path(), &[], &[]);
    let log = std::fs::read_to_string(tmp.path().join("docker.log")).unwrap();
    assert!(log.lines().count() == 2 && log.lines().all(|l| l.starts_with("ps ")), "only the two ps: {log}");
}

#[tokio::test]
async fn a_bad_worker_profile_leaves_no_pid_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
    std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 0}\n").unwrap();
    assert!(run(tmp.path()).await.is_err());
    assert!(!tmp.path().join("data/worker/daemon.pid").exists());
}

#[tokio::test]
async fn a_starting_daemon_drops_half_staged_files() {
    let tmp = tempfile::tempdir().unwrap();
    let half = tmp.path().join("data/worker/files-incoming/ship-x");
    std::fs::create_dir_all(&half).unwrap();
    std::fs::write(half.join("0"), "A=1").unwrap();
    let _d = up(tmp.path()).await;
    assert!(!tmp.path().join("data/worker/files-incoming").exists());
}
