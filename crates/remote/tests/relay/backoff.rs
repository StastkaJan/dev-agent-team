use super::*;

type Arrivals = Arc<std::sync::Mutex<Vec<std::time::Instant>>>;

/// A TCP forwarder to `to` that notes when each connection arrives.
fn counting_proxy(to: SocketAddr) -> (SocketAddr, Arrivals) {
    let l = listen("127.0.0.1:0".parse().unwrap());
    let addr = l.local_addr().unwrap();
    let seen = Arrivals::default();
    let s = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut a, _)) = l.accept().await {
            s.lock().unwrap().push(std::time::Instant::now());
            tokio::spawn(async move {
                if let Ok(mut b) = TcpStream::connect(to).await {
                    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                }
            });
        }
    });
    (addr, seen)
}

/// A relay that takes the control socket, pings once (as on registration) and drops it 200 ms
/// later; notes when each connection arrives.
fn flaky_relay() -> (SocketAddr, Arrivals) {
    let l = listen("127.0.0.1:0".parse().unwrap());
    let addr = l.local_addr().unwrap();
    let seen = Arrivals::default();
    let s = seen.clone();
    tokio::spawn(async move {
        while let Ok((a, _)) = l.accept().await {
            s.lock().unwrap().push(std::time::Instant::now());
            tokio::spawn(async move {
                use futures_util::SinkExt;
                let Ok(mut ws) = tokio_tungstenite::accept_async(a).await else {
                    return;
                };
                let _ = ws.send(Message::Ping(Default::default())).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            });
        }
    });
    (addr, seen)
}

/// The first `n` connection times (15 s at most).
async fn arrivals(seen: &Arrivals, n: usize) -> Vec<std::time::Instant> {
    let end = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let v = seen.lock().unwrap().clone();
        if v.len() >= n {
            return v[..n].to_vec();
        }
        assert!(
            tokio::time::Instant::now() < end,
            "only {} attempts",
            v.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The pauses between attempts grow: the second is clearly longer than the first.
fn grows(at: &[std::time::Instant]) {
    let (a, b) = (at[1] - at[0], at[2] - at[1]);
    assert!(
        a >= Duration::from_millis(800) && b >= a + Duration::from_millis(600),
        "pauses {a:?} then {b:?}"
    );
}

fn log_of(t: &TestHost) -> String {
    std::fs::read_to_string(remote_dir(&t.host.root).join("remote.log")).unwrap_or_default()
}

#[tokio::test]
async fn a_relay_that_refuses_the_room_is_retried_ever_more_slowly() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits {
        max_rooms: 0,
        ..Limits::default()
    });
    let (p, seen) = counting_proxy(r);
    let _h = serve(&t, p, |s| s).await;
    let at = arrivals(&seen, 3).await;
    grows(&at);
    let log = log_of(&t);
    assert_eq!(log.matches("relay refused: 4429 busy").count(), 1, "{log}");
    assert!(!log.contains("relay connected"), "{log}");
}

#[tokio::test]
async fn a_refused_secret_is_retried_at_the_slowest_pace_with_a_hint() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let (p, seen) = counting_proxy(r);
    let _h = serve_secret(&t, p, "not-a-secret".into(), |s| s).await;
    arrivals(&seen, 1).await;
    logged(
        &t,
        "relay refused the host secret: run dat remote relay init again?",
    )
    .await;
    // The normal first pause is 1 s; a refused secret waits 30 s.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    let log = log_of(&t);
    assert!(!log.contains("relay connected"), "{log}");
    assert!(!log.contains("not-a-secret"), "{log}");
}

#[tokio::test]
async fn a_room_the_relay_does_not_allow_is_retried_at_the_slowest_pace_with_a_hint() {
    let t = TestHost::new();
    let room = room_of_secret(&secret()).unwrap();
    let (r, _relay) = relay(Limits {
        admission: dat_relay::Admission::Rooms(dat_relay::AllowList::new([room])),
        ..Limits::default()
    });
    let (p, seen) = counting_proxy(r);
    let _h = serve(&t, p, |s| s).await;
    arrivals(&seen, 1).await;
    logged(
        &t,
        "the relay doesn't allow this room: add --allow-room <room> on the relay",
    )
    .await;
    // The normal first pause is 1 s; a room the relay doesn't allow waits 30 s.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    let log = log_of(&t);
    assert_eq!(log.matches("allow-room").count(), 1, "{log}");
    assert!(!log.contains("relay connected"), "{log}");
}

#[tokio::test]
async fn a_relay_that_drops_the_room_at_once_does_not_reset_the_backoff() {
    let t = TestHost::new();
    let (r, seen) = flaky_relay();
    let _h = serve(&t, r, |s| s).await;
    let at = arrivals(&seen, 3).await;
    grows(&at);
    logged(&t, "relay connected").await;
}
