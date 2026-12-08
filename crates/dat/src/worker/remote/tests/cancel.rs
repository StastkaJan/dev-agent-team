use super::*;

#[tokio::test]
async fn a_cancel_queued_on_a_dying_connection_is_sent_again() {
    let (laptop, _worker, d, r) = pair().await;
    running(&r, &d, "op-k").await;
    r.save_state("op-k", &OpState { next: 3, ..Default::default() }).unwrap();
    r.cancel_or_defer("op-k").unwrap();
    r.drop_connection(); // before the cancel task ran: nothing was written
    tokio::time::sleep(Duration::from_millis(300)).await;
    let pending = laptop.path().join("data/workers/w/pending-cancels/op-k");
    assert!(pending.exists(), "kept until the worker confirms");
    assert_eq!(status_becomes(&d, "op-k", "running").await, "running");
    assert_eq!(r.load_state("op-k").unwrap().next, 3, "the seq stays too");
    r.conn().await.unwrap();
    assert_eq!(status_becomes(&d, "op-k", "cancelled").await, "cancelled");
    assert!(gone(&pending).await, "gone once the result came");
    assert!(!r.seq_file("op-k").exists());
}

#[tokio::test]
async fn a_cancel_recorded_while_connecting_goes_out_on_that_connection() {
    let (laptop, _worker, d, r) = pair().await;
    running(&r, &d, "op-p").await;
    r.drop_connection();
    // Lands after the new connection opened, before anyone can see it.
    *r.before_publish.lock().unwrap() = Some(Box::new(|r: &RemoteExecutor| r.cancel_or_defer("op-p").unwrap()));
    r.conn().await.unwrap();
    assert_eq!(status_becomes(&d, "op-p", "cancelled").await, "cancelled", "not left for the next reconnect");
    assert!(gone(&laptop.path().join("data/workers/w/pending-cancels/op-p")).await);
}

/// A worker that answers every follow with a result whose `err` is `err`, and nothing else
/// but pongs; a cancel of `op-r` (seq 3) is pending. Returns once both went out.
async fn refusing_follow(err: &'static str) -> (tempfile::TempDir, RemoteExecutor) {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("busy.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let (seen_tx, mut seen) = mpsc::unbounded_channel::<Msg>();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut r = BufReader::new(r).lines();
        r.next_line().await.unwrap();
        proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "busy"}))).await.unwrap();
        while let Ok(Some(l)) = r.next_line().await {
            let m = proto::decode(&l).unwrap();
            match &m {
                Msg::Follow { id, .. } => {
                    proto::write_msg(&mut w, &Msg::Result { id: id.clone(), ok: None, err: Some(err.into()) }).await.unwrap();
                }
                Msg::Ping(n) => proto::write_msg(&mut w, &Msg::Pong(*n)).await.unwrap(),
                _ => {}
            }
            let _ = seen_tx.send(m);
        }
    });
    let r = RemoteExecutor::new("busy", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
    r.conn().await.unwrap();
    r.save_state("op-r", &OpState { next: 3, ..Default::default() }).unwrap();
    r.cancel_or_defer("op-r").unwrap();
    let mut got = vec![];
    while got.len() < 2 {
        match tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap() {
            m @ (Msg::Cancel { .. } | Msg::Follow { .. }) => got.push(m),
            _ => {}
        }
    }
    assert_eq!(got, [Msg::Cancel { id: "op-r".into() }, Msg::Follow { id: "op-r".into(), from_seq: u64::MAX }]);
    tokio::time::sleep(Duration::from_millis(300)).await; // the refusal has arrived
    (tmp, r)
}

#[tokio::test]
async fn a_refused_follow_does_not_confirm_a_cancel() {
    let (_tmp, r) = refusing_follow("follow refused: this connection already runs 64 follows").await;
    assert!(r.pending_dir().join("op-r").exists(), "a refusal is no confirmation");
}

/// A follow's `forbidden:` result alone (no `cancel <id>: forbidden:` before it) keeps both too.
#[tokio::test]
async fn a_forbidden_follow_does_not_confirm_a_cancel() {
    let (_tmp, r) = refusing_follow("forbidden: op op-r belongs to another laptop").await;
    let why = std::fs::read_to_string(r.pending_dir().join("op-r")).expect("still pending");
    assert!(why.starts_with("worker busy refused: forbidden: op op-r belongs to another laptop") && why.contains("stays pending"), "{why}");
    assert_eq!(r.load_state("op-r").unwrap().next, 3, "the seq stays");
}

#[tokio::test]
async fn a_cancel_waits_for_no_follow_permit() {
    let (laptop, _worker, d, r) = pair().await;
    running(&r, &d, "op-f").await;
    let c = r.conn().await.unwrap();
    let held = c.follows.acquire_many(FOLLOWS as u32).await.unwrap();
    r.cancel_or_defer("op-f").unwrap();
    assert_eq!(status_becomes(&d, "op-f", "cancelled").await, "cancelled", "sent with every permit taken");
    let pending = laptop.path().join("data/workers/w/pending-cancels/op-f");
    assert!(pending.exists(), "confirming it needs a follow");
    drop(held);
    assert!(gone(&pending).await);
}

#[tokio::test]
async fn a_cancel_behind_a_full_queue_still_goes_out() {
    let (laptop, _worker, d, r) = pair().await;
    running(&r, &d, "op-q").await;
    let c = r.conn().await.unwrap();
    let tx = c.sender();
    let mut n = 0;
    while tx.try_send(Msg::Ping(n)).is_ok() {
        n += 1;
    }
    r.cancel_or_defer("op-q").unwrap();
    assert_eq!(status_becomes(&d, "op-q", "cancelled").await, "cancelled");
    assert!(gone(&laptop.path().join("data/workers/w/pending-cancels/op-q")).await);
}
