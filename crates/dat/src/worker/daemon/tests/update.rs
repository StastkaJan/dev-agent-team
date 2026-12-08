use super::*;

fn applying_state(dir: &Path, to: &str) -> PathBuf {
    let p = dir.join("state.json");
    std::fs::write(&p, format!(r#"{{"current":"0.1.0","attempt":{{"id":"1-0a0b0c0d","to":"{to}","from":"0.1.0","step":"applying","mode":"needed","by":"owner","started_at":1}}}}"#)).unwrap();
    p
}

#[tokio::test]
async fn while_an_update_applies_every_new_start_is_refused_and_creates_nothing() {
    let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = applying_state(home.path(), "0.2.0");
    let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    let mut k = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
    for c in [&mut ssh, &mut k] {
        c.send(&start("n1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "error: updating: 0.2.0, waiting for 0 jobs"));
    }
    assert!(!tmp.path().join("data/worker/ops/n1").exists(), "refused before the op exists");
    // The rollback or commit clears the attempt; the same start is then admitted, once.
    std::fs::write(&state, r#"{"current":"0.1.0"}"#).unwrap();
    ssh.send(&start("n1", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")));
}

#[tokio::test]
async fn other_attempt_steps_do_not_gate_and_a_broken_file_closes_the_gate() {
    let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = home.path().join("state.json");
    std::fs::write(&state, r#"{"attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"draining","mode":"optional","by":"owner","started_at":1}}"#).unwrap();
    let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    ssh.send(&start("d1", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "draining is the in-memory drain's job");
    std::fs::write(&state, "{broken").unwrap();
    ssh.send(&start("d2", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: repair:") && status.contains("state.json")));
}

#[tokio::test]
async fn a_step_this_build_does_not_know_closes_the_gate() {
    // Fail closed (D23): a newer release's step may be an apply this daemon can't tell apart.
    let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = home.path().join("state.json");
    std::fs::write(&state, r#"{"current":"0.1.0","attempt":{"id":"1-0a0b0c0d","to":"0.3.0","from":"0.1.0","step":"verifying","mode":"needed","by":"owner","started_at":1}}"#).unwrap();
    let _d = spawn_gated_with_release(tmp.path(), state, "0.1.0").await.unwrap();
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    ssh.send(&start("u1", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status == "error: updating: 0.3.0, waiting for 0 jobs"));
    assert!(!tmp.path().join("data/worker/ops/u1").exists());
}

#[tokio::test]
async fn a_rollback_keeps_the_failed_release_out_and_lets_the_old_one_in() {
    // Decision 1 (b): rolling_back gates only the daemon of `to`.
    let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = home.path().join("state.json");
    std::fs::write(&state, r#"{"current":"0.1.0","attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"rolling_back","mode":"needed","by":"owner","started_at":1}}"#).unwrap();
    let d = spawn_gated_with_release(tmp.path(), state.clone(), "0.2.0").await.unwrap();
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    ssh.send(&start("r1", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating:")));
    d.kill();
    let _old = spawn_gated_with_release(tmp.path(), state, "0.1.0").await.unwrap();
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    ssh.send(&start("r2", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")));
}

#[tokio::test]
async fn a_repaired_release_runs_no_job_and_says_so() {
    let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = home.path().join("state.json");
    std::fs::write(&state, r#"{"current":"0.2.0","repair":{"version":"0.2.0","why":"no health marker"}}"#).unwrap();
    let _d = spawn_gated_with_release(tmp.path(), state, "0.2.0").await.unwrap();
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    ssh.send(&start("p1", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: repair:")));
}

#[tokio::test]
async fn another_roots_state_gates_nothing_and_running_is_counted() {
    let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = home.path().join("state.json");
    std::fs::write(&state, r#"{"root":"/some/other/root","attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"applying","mode":"needed","by":"owner","started_at":1}}"#).unwrap();
    let _d = spawn_gated(tmp.path(), state).await.unwrap();
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    ssh.send(&start("o1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
    let mut admin = Client::admin(&connector_socket_path(tmp.path()), json!({"running": {}})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"running": 1}))));
}

#[tokio::test]
async fn an_existing_op_is_still_followed_while_applying() {
    // Dedupe comes before the gate, as before the drain check (R1a decision 3).
    let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = home.path().join("state.json");
    let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
    let mut a = Client::hello(&socket_path(tmp.path())).await;
    a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 10], 50)).unwrap())).await;
    a.recv().await;
    applying_state(home.path(), "0.2.0");
    a.send(&start("run1", "agent_job", Value::Null)).await;
    assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
}
