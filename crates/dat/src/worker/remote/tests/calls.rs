use super::*;

#[tokio::test]
async fn a_job_input_over_the_line_cap_goes_up_as_a_blob() {
    let (laptop, worker, _d, r) = pair().await;
    let mut spec = job(&lines(1), 0);
    spec.input["pad"] = json!("x".repeat(5 << 20));
    let exec: &dyn Executor = &r;
    let out = exec.agent_job(spec, "op-big", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert_eq!(out.output.unwrap()["pad_len"], json!(5 << 20), "the worker's job saw the whole input");
    assert_eq!(std::fs::read_dir(worker.path().join("data/worker/blobs")).unwrap().count(), 0, "consumed");
    drop(laptop);
}

#[tokio::test]
async fn a_queued_jobs_input_goes_up_only_once_it_holds_a_job_slot() {
    let (_laptop, worker, _d, r) = pair().await;
    let blobs = worker.path().join("data/worker/blobs");
    let mut spec = job(&lines(1), 0);
    spec.input["pad"] = json!("x".repeat(2 << 20));
    // Every job slot is taken by long jobs: this one waits, its input still on the laptop.
    let busy = r.jobs.acquire_many(2).await.unwrap();
    let exec: &dyn Executor = &r;
    let mut on_line = |_: &str, _: &Signal| {};
    let run = exec.agent_job(spec, "op-queued", &mut on_line, crate::stack::noop_sink());
    let wait = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read_dir(&blobs).map_or(0, |d| d.count()), 0, "nothing uploaded while queued");
        // Over an hour in the queue: the hourly sweep finds nothing of this job to drop.
        crate::worker::blobs::sweep(worker.path(), crate::db::now() + 7200);
        drop(busy);
    };
    let (out, ()) = tokio::join!(run, wait);
    assert_eq!(out.unwrap().output.unwrap()["pad_len"], json!(2 << 20), "the job started with its whole input");
    assert_eq!(std::fs::read_dir(&blobs).unwrap().count(), 0, "consumed");
}

#[tokio::test]
async fn a_git_result_over_the_line_cap_comes_back_as_a_blob() {
    let (_laptop, worker, _d, r) = pair().await;
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    let exec: &dyn Executor = &r;
    let diff = exec.diff(&wt, crate::worker::testing::BIG_DIFF_BASE, false).await.unwrap();
    assert_eq!(diff.len(), 5 << 20);
    assert!(diff.bytes().all(|b| b == b'x'));
}

#[tokio::test]
async fn a_lost_worker_keeps_the_ops_seq_for_a_later_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let r = unreachable(tmp.path(), 200);
    r.save_state("op-keep", &OpState { next: 7, ..Default::default() }).unwrap();
    let e = r.call("op-keep", "agent_job", &Value::Null, |_, _| Ok(())).await.unwrap_err();
    assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
    assert_eq!(r.load_state("op-keep").unwrap().next, 7, "the op may still run: its seq stays");
    assert!(!r.pending_dir().join("op-keep").exists(), "and it isn't cancelled");
}

#[tokio::test]
async fn a_new_laptop_process_resumes_without_duplicates() {
    let (laptop, worker, _d, r1) = pair().await;
    let lines = lines(10);
    let (tx, rx) = oneshot::channel::<()>();
    let (mut tx, mut n) = (Some(tx), 0);
    let mut on_line = |_: &str, _: &Signal| {
        n += 1;
        if n == 3 {
            let _ = tx.take().unwrap().send(());
        }
    };
    let mut fut = Executor::agent_job(&r1, job(&lines, 100), "op-crash", &mut on_line, crate::stack::noop_sink());
    tokio::select! {
        _ = &mut fut => panic!("the job finished before the crash"),
        _ = rx => {}
    }
    std::mem::forget(fut); // a crash runs no destructors: no cancel goes out
    r1.drop_connection();
    // The crash came between writing the next line and recording it.
    let st = r1.load_state("op-crash").unwrap();
    let path = laptop.path().join("data/jobs/job-1/stream.jsonl");
    let before = std::fs::read_to_string(&path).unwrap();
    assert_eq!(before.len() as u64, st.offset.unwrap());
    std::fs::write(&path, format!("{before}l{}\n", st.next)).unwrap();

    let r2 = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
    let mut seen = vec![];
    let mut on_line2 = |l: &str, _: &Signal| seen.push(l.to_string());
    let out = Executor::resume_job(&r2, "op-crash", "job-1", &mut on_line2, crate::stack::noop_sink()).await.unwrap();
    assert_eq!(out.output, Some(json!({"status": "done"})));
    assert_eq!(seen, lines[st.next as usize..], "the rest, once");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), lines.iter().map(|l| format!("{l}\n")).collect::<String>());
}

#[tokio::test]
async fn a_stored_result_needs_no_worker_until_acked() {
    let (laptop, _worker, d, r) = pair().await;
    let exec: &dyn Executor = &r;
    exec.agent_job(fake_job(&["a", "b"], 0), "op-done", &mut |_, _| {}, crate::stack::noop_sink()).await.unwrap();
    d.kill();
    drop(r);
    let r2 = RemoteExecutor::new("w", laptop.path(), Transport::Unix(laptop.path().join("none.sock")), 1).unwrap().with_timing(fast());
    let exec: &dyn Executor = &r2;
    let mut lines = 0;
    let out = tokio::time::timeout(Duration::from_secs(2), exec.resume_job("op-done", "job-1", &mut |_, _| lines += 1, crate::stack::noop_sink())).await
        .expect("no worker needed").unwrap();
    assert_eq!(out.output, Some(json!({"status": "done"})));
    assert_eq!(lines, 0);
    exec.ack("op-done").unwrap();
    assert!(!laptop.path().join("data/workers/ops/op-done.seq").exists());
}

#[tokio::test]
async fn a_stalled_write_ends_the_connection() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("stuck.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut r = BufReader::new(r);
        let mut hello = String::new();
        r.read_line(&mut hello).await.unwrap();
        proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "stuck"}))).await.unwrap();
        // Chatty, so never silent, but it reads nothing more: the laptop's writes block.
        loop {
            if proto::write_msg(&mut w, &Msg::Pong(0)).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        drop(r);
    });
    let r = RemoteExecutor::new("stuck", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
    let started = Instant::now();
    let big = json!({"pad": "x".repeat(8 << 20)});
    let e = tokio::time::timeout(Duration::from_secs(8), r.call_once("op-big", "git", &big, |_, _| Ok(()))).await
        .expect("a hung connection is detected").unwrap_err();
    assert!(e.to_string().contains("connection dropped"), "{e:#}");
    assert!(started.elapsed() >= WRITE_STALL);
}

#[tokio::test]
async fn more_calls_than_the_daemons_follow_cap_all_finish() {
    let (_laptop, _worker, _d, r) = pair().await;
    let r = Arc::new(r);
    let args = serde_json::to_value(fake_job(&["a"; 5], 100)).unwrap();
    let mut set = tokio::task::JoinSet::new();
    for i in 0..daemon::MAX_FOLLOWS + 10 {
        let (r, args) = (r.clone(), args.clone());
        set.spawn(async move { r.call(&format!("op-{i}"), "agent_job", &args, |_, _| Ok(())).await });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap().unwrap();
    }
}

#[tokio::test]
async fn a_call_dropped_while_disconnected_cancels_on_the_next_connection() {
    let (laptop, _worker, d, r) = pair().await;
    let (tx, rx) = oneshot::channel::<()>();
    let mut tx = Some(tx);
    let mut on_line = |_: &str, _: &Signal| {
        r.drop_connection();
        if let Some(tx) = tx.take() {
            let _ = tx.send(());
        }
    };
    let fut = Executor::agent_job(&r, fake_job(&["a"; 30], 100), "op-c", &mut on_line, crate::stack::noop_sink());
    tokio::select! {
        _ = fut => panic!("finished"),
        _ = rx => {}
    }
    let pending = laptop.path().join("data/workers/w/pending-cancels/op-c");
    assert!(pending.exists(), "no connection took the cancel: it waits");
    assert!(laptop.path().join("data/workers/ops/op-c.seq").exists());
    assert_eq!(status_becomes(&d, "op-c", "running").await, "running");
    r.conn().await.unwrap();
    assert_eq!(status_becomes(&d, "op-c", "cancelled").await, "cancelled");
    assert!(gone(&pending).await);
    assert!(gone(&laptop.path().join("data/workers/ops/op-c.seq")).await);
}

#[tokio::test]
async fn cancel_without_a_connection_returns_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let r = unreachable(tmp.path(), 10_000);
    let exec: &dyn Executor = &r;
    tokio::time::timeout(Duration::from_secs(1), exec.cancel("op-z")).await.expect("doesn't wait for the worker").unwrap();
    assert!(r.pending_dir().join("op-z").exists());
}

#[tokio::test]
async fn a_local_error_cancels_the_worker_op() {
    let (_laptop, _worker, d, r) = pair().await;
    let args = serde_json::to_value(fake_job(&["a"; 30], 100)).unwrap();
    let mut n = 0;
    let e = r.call("op-e", "agent_job", &args, |_, _| {
        n += 1;
        if n == 2 {
            bail!("disk full");
        }
        Ok(())
    }).await.unwrap_err();
    assert!(e.to_string().contains("disk full"), "{e:#}");
    assert_eq!(status_becomes(&d, "op-e", "cancelled").await, "cancelled");
}

#[tokio::test]
async fn call_once_never_resumes() {
    let (_laptop, _worker, d, r) = pair().await;
    let args = serde_json::to_value(fake_job(&["a"; 30], 100)).unwrap();
    let mut n = 0;
    let e = r.call_once("op-once", "agent_job", &args, |_, _| {
        n += 1;
        if n == 2 {
            r.drop_connection();
        }
        Ok(())
    }).await.unwrap_err();
    assert!(e.to_string().contains("connection dropped"), "{e:#}");
    assert_eq!(n, 2, "no events after the drop");
    r.conn().await.unwrap();
    assert_eq!(status_becomes(&d, "op-once", "cancelled").await, "cancelled", "the next connection cancels it");
}

#[test]
fn a_line_with_newlines_stays_one_transcript_line() {
    assert_eq!(one_line("{\"a\":1}"), "{\"a\":1}");
    assert_eq!(one_line("a\nb\r\nc"), "a\\nb\\r\\nc");
}
