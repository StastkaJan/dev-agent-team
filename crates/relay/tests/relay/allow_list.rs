use super::*;

fn allowing(rooms: &[String]) -> Limits {
    Limits {
        admission: dat_relay::Admission::Rooms(dat_relay::AllowList::new(rooms.iter().cloned())),
        ..limits()
    }
}

#[tokio::test]
async fn an_allowed_room_registers_and_takes_phones() {
    let (addr, _h) = start(allowing(&[room(1)])).await;
    let (_ctl, mut phone, mut data) = pair(addr).await;
    phone.send(Message::Binary(vec![5].into())).await.unwrap();
    assert!(matches!(next_data(&mut data).await, Message::Binary(_)));
}

#[tokio::test]
async fn a_room_not_on_the_allow_list_is_4403() {
    let (addr, _h) = start(allowing(&[room(1)])).await;
    let mut ws = dial_host(addr, "/v1/host", 2).await;
    assert_eq!(closed(&mut ws).await, Some(4403));
}

#[tokio::test]
async fn a_phone_for_a_room_not_on_the_allow_list_is_4404() {
    let (addr, _h) = start(allowing(&[room(1)])).await;
    let mut phone = dial(addr, &format!("/v1/phone/{}", room(2))).await;
    assert_eq!(closed(&mut phone).await, Some(4404));
}

#[tokio::test]
async fn the_allow_list_can_change_while_running() {
    let allow = dat_relay::AllowList::new([room(1)]);
    let (addr, _h) = start(Limits {
        admission: dat_relay::Admission::Rooms(allow.clone()),
        ..limits()
    })
    .await;
    let mut ws = dial_host(addr, "/v1/host", 2).await;
    assert_eq!(closed(&mut ws).await, Some(4403));
    allow.set([room(1), room(2)]);
    host(addr, 2).await;
}

// ---- reloading the allow-list drops removed rooms at once ----

/// A relay with the allow-list `rooms`; the returned list can be `set` while it runs.
async fn start_allowing(rooms: &[String], max_rooms: usize) -> (SocketAddr, dat_relay::AllowList) {
    let allow = dat_relay::AllowList::new(rooms.iter().cloned());
    let (addr, _h) = start(Limits {
        admission: dat_relay::Admission::Rooms(allow.clone()),
        max_rooms,
        ..limits()
    })
    .await;
    (addr, allow)
}

/// Write a WebSocket upgrade request for `path` (secret `n`) on a raw TCP socket.
async fn send_upgrade(addr: SocketAddr, path: &str, n: u8) -> TcpStream {
    use tokio::io::AsyncWriteExt;
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         x-dat-relay-secret: {}\r\n\r\n",
        secret(n)
    );
    s.write_all(req.as_bytes()).await.unwrap();
    s
}

/// Read the upgrade response, byte by byte so nothing after it is consumed.
async fn finish_upgrade(s: &mut TcpStream) {
    use tokio::io::AsyncReadExt;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut b = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut b))
            .await
            .expect("no upgrade response")
            .unwrap();
        assert_eq!(n, 1, "socket ended during the upgrade");
        head.push(b[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&head)
    );
}

#[tokio::test]
async fn a_reload_closes_a_spliced_pair_and_the_control_of_a_dropped_room() {
    let (addr, allow) = start_allowing(&[room(1), room(2)], Limits::default().max_rooms).await;
    let mut ctl_a = owner(addr, 1).await;
    let mut ctl_b = owner(addr, 2).await;
    let mut dialer = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    let id = incoming(&mut ctl_a).await;
    let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
    dialer.send(Message::Binary(vec![1].into())).await.unwrap();
    assert_eq!(next_data(&mut data).await, Message::Binary(vec![1].into()));
    data.send(Message::Binary(vec![2].into())).await.unwrap();
    assert_eq!(
        next_data(&mut dialer).await,
        Message::Binary(vec![2].into())
    );

    allow.set([room(2)]);
    let (c, d, p) = tokio::join!(
        closed_in(&mut ctl_a, CLOSE_WAIT),
        closed_in(&mut data, CLOSE_WAIT),
        closed_in(&mut dialer, CLOSE_WAIT)
    );
    assert_eq!((c, d, p), (Some(4403), Some(4403), Some(4404)));

    // Room B is untouched.
    let _d2 = dial(addr, &format!("/v1/dial/{}", room(2))).await;
    incoming(&mut ctl_b).await;
}

#[tokio::test]
async fn a_reload_removes_the_room_and_closes_a_waiting_dialer() {
    let (addr, allow) = start_allowing(&[room(1), room(2)], 1).await;
    let mut ctl_a = owner(addr, 1).await;
    let mut dialer = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    incoming(&mut ctl_a).await;

    allow.set([room(2)]);
    let (p, c) = tokio::join!(
        closed_in(&mut dialer, CLOSE_WAIT),
        closed_in(&mut ctl_a, CLOSE_WAIT)
    );
    assert_eq!((p, c), (Some(4404), Some(4403)));
    // One room slot: B registers only if A's entry is gone (else 4429).
    owner(addr, 2).await;
}

#[tokio::test]
async fn a_late_data_socket_of_a_dropped_room_is_refused_4403() {
    let (addr, allow) = start_allowing(&[room(1)], Limits::default().max_rooms).await;
    let mut ctl = owner(addr, 1).await;
    let _dialer = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    let id = incoming(&mut ctl).await;
    allow.set([]);
    let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
    assert_eq!(closed_in(&mut data, CLOSE_WAIT).await, Some(4403));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_that_races_a_handoff_closes_both_legs_with_codes() {
    for n in 1..=20u8 {
        let allow = dat_relay::AllowList::new([room(n)]);
        let (addr, relay) = start(Limits {
            admission: dat_relay::Admission::Rooms(allow.clone()),
            ..limits()
        })
        .await;
        let mut ctl = owner(addr, n).await;
        let mut dialer = dial(addr, &format!("/v1/dial/{}", room(n))).await;
        let id = incoming(&mut ctl).await;
        // The upgrade is on the wire when the reload lands: nothing awaited in between.
        let mut raw = send_upgrade(addr, &format!("/v1/room/{id}"), n).await;
        allow.set([]);
        finish_upgrade(&mut raw).await;
        let mut data: Client = WebSocketStream::from_raw_socket(
            MaybeTlsStream::Plain(raw),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let (p, d) = tokio::join!(
            closed_in(&mut dialer, CLOSE_WAIT),
            closed_in(&mut data, CLOSE_WAIT)
        );
        assert_eq!((p, d), (Some(4404), Some(4403)), "run {n}");
        relay.abort();
        let _ = relay.await;
    }
}

#[tokio::test]
async fn a_dropped_handoff_does_not_hold_the_dialer() {
    use tokio::io::AsyncReadExt;
    let (addr, allow) = start_allowing(&[room(1)], Limits::default().max_rooms).await;
    let mut ctl = owner(addr, 1).await;
    let mut dialer = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    let id = incoming(&mut ctl).await;
    let mut raw = send_upgrade(addr, &format!("/v1/room/{id}"), 1).await;
    finish_upgrade(&mut raw).await;
    // The pair is spliced once the dialer's message reaches the owner: an unmasked binary
    // frame, 0x82 0x01 0x09.
    dialer.send(Message::Binary(vec![9].into())).await.unwrap();
    let mut got = [0u8; 3];
    tokio::time::timeout(Duration::from_secs(5), raw.read_exact(&mut got))
        .await
        .expect("nothing forwarded")
        .unwrap();
    assert_eq!(got, [0x82, 0x01, 0x09]);
    // From here on the owner reads nothing and never answers a close.
    allow.set([]);
    assert_eq!(
        closed_in(&mut dialer, Duration::from_secs(1)).await,
        Some(4404)
    );
    drop(raw);
}
