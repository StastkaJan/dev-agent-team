//! In-process tests of dat-relay with raw tokio-tungstenite clients.
//!
//! Nothing here sleeps to wait for the server: a control socket is registered once its first
//! Ping arrives, a pending phone once the host was offered its id.
mod common;

use common::*;
use dat_org::clock::TestClock;
use dat_relay::{Limits, Rate};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

#[tokio::test]
async fn splices_three_binary_messages_each_way_in_order() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    for i in 0..3u8 {
        phone
            .send(Message::Binary(vec![i, 1, 2].into()))
            .await
            .unwrap();
    }
    for i in 0..3u8 {
        match next_data(&mut host).await {
            Message::Binary(b) => assert_eq!(&b[..], &[i, 1, 2]),
            m => panic!("{m:?}"),
        }
    }
    for i in 0..3u8 {
        host.send(Message::Binary(vec![9, i].into())).await.unwrap();
    }
    for i in 0..3u8 {
        match next_data(&mut phone).await {
            Message::Binary(b) => assert_eq!(&b[..], &[9, i]),
            m => panic!("{m:?}"),
        }
    }
}

#[tokio::test]
async fn what_a_phone_sends_before_the_host_arrives_is_passed_on_first() {
    let (addr, _h) = start(limits()).await;
    let mut ctl = host(addr, 1).await;
    let mut phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    phone
        .send(Message::Binary(vec![1, 1].into()))
        .await
        .unwrap();
    let id = incoming(&mut ctl).await;
    let mut data = dial_host(addr, &format!("/v1/host/{id}"), 1).await;
    phone
        .send(Message::Binary(vec![2, 2].into()))
        .await
        .unwrap();
    for want in [[1u8, 1], [2, 2]] {
        match next_data(&mut data).await {
            Message::Binary(b) => assert_eq!(&b[..], &want),
            m => panic!("{m:?}"),
        }
    }
}

#[tokio::test]
async fn forwards_the_close_code_of_one_side() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    host.send(Message::Close(Some(CloseFrame {
        code: 4401.into(),
        reason: "unknown device".into(),
    })))
    .await
    .unwrap();
    assert_eq!(closed(&mut phone).await, Some(4401));
}

#[tokio::test]
async fn a_text_frame_on_a_data_socket_closes_the_pair_with_1003() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    phone.send(Message::Text("hi".into())).await.unwrap();
    assert_eq!(closed(&mut phone).await, Some(1003));
    assert_eq!(closed(&mut host).await, Some(1003));
}

#[tokio::test]
async fn no_host_is_4404() {
    let (addr, _h) = start(limits()).await;
    let mut phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    assert_eq!(closed(&mut phone).await, Some(4404));
}

#[tokio::test]
async fn the_control_secret_registers_its_derived_room() {
    let (addr, _h) = start(limits()).await;
    let mut ctl = host(addr, 1).await;
    let mut other = host(addr, 2).await;
    let _phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    incoming(&mut ctl).await;
    // The other host's room was not offered this phone.
    let _phone2 = dial(addr, &format!("/v1/phone/{}", room(2))).await;
    incoming(&mut other).await;
}

#[tokio::test]
async fn the_room_id_is_not_a_secret() {
    let (addr, _h) = start(limits()).await;
    let _ctl = host(addr, 1).await;
    // Knowing the room (22 chars) doesn't let anyone own its control socket or take its phones.
    let mut ws = dial_with(addr, "/v1/host", &[("x-dat-relay-secret", &room(1))]).await;
    assert_eq!(closed(&mut ws).await, Some(4400));
    let mut ws = dial_with(
        addr,
        &format!("/v1/host/{}", room(2)),
        &[("x-dat-relay-secret", &room(1))],
    )
    .await;
    assert_eq!(closed(&mut ws).await, Some(4400));
}

#[tokio::test]
async fn a_host_endpoint_without_the_secret_header_is_4400() {
    let (addr, _h) = start(limits()).await;
    let mut ws = dial(addr, "/v1/host").await;
    assert_eq!(closed(&mut ws).await, Some(4400));
    let mut ws = dial(addr, &format!("/v1/host/{}", room(2))).await;
    assert_eq!(closed(&mut ws).await, Some(4400));
}

#[tokio::test]
async fn the_secret_in_the_path_is_not_a_host_endpoint() {
    let (addr, _h) = start(limits()).await;
    // Old style: the secret where the id goes is just an unknown id.
    let mut ws = dial_host(addr, &format!("/v1/host/{}", secret(1)), 1).await;
    assert_eq!(closed(&mut ws).await, Some(4404));
    assert!(tokio_tungstenite::connect_async(format!(
        "ws://{addr}/v1/host/{}/{}",
        secret(1),
        room(2)
    ))
    .await
    .is_err());
}

#[tokio::test]
async fn a_newer_host_replaces_the_older_with_4409() {
    let (addr, _h) = start(limits()).await;
    let mut old = host(addr, 1).await;
    let mut new = host(addr, 1).await;
    assert_eq!(closed(&mut old).await, Some(4409));
    // The new one is live.
    let _phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    incoming(&mut new).await;
}

#[tokio::test]
async fn a_host_that_never_dials_in_times_the_phone_out() {
    let (addr, _h) = start(Limits {
        splice_timeout: Duration::from_millis(300),
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;
    let mut phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    incoming(&mut ctl).await;
    assert_eq!(closed(&mut phone).await, Some(4408));
}

#[tokio::test]
async fn a_waiting_phone_is_closed_when_the_host_leaves() {
    let (addr, _h) = start(limits()).await;
    let mut ctl = host(addr, 1).await;
    let mut phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    incoming(&mut ctl).await;
    drop(ctl);
    assert_eq!(closed(&mut phone).await, Some(4404));
}

#[tokio::test]
async fn too_many_pending_phones_get_4429() {
    let (addr, _h) = start(Limits {
        max_pending: 1,
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;
    let _first = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    incoming(&mut ctl).await;
    let mut second = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    assert_eq!(closed(&mut second).await, Some(4429));
}

#[tokio::test]
async fn a_phone_that_leaves_while_waiting_frees_its_pending_slot() {
    let (addr, _h) = start(Limits {
        max_pending: 1,
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;
    let first = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    incoming(&mut ctl).await;
    drop(first);
    // Poll until the relay noticed: an admitted phone just waits, a refused one is closed.
    for _ in 0..100 {
        let mut p = dial(addr, &format!("/v1/phone/{}", room(1))).await;
        match tokio::time::timeout(Duration::from_millis(200), p.next()).await {
            Err(_) => return,
            Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    panic!("the pending slot was never freed");
}

#[tokio::test]
async fn too_many_rooms_get_4429() {
    let (addr, _h) = start(Limits {
        max_rooms: 1,
        ..limits()
    })
    .await;
    let _a = host(addr, 1).await;
    let mut b = dial_host(addr, "/v1/host", 2).await;
    assert_eq!(closed(&mut b).await, Some(4429));
}

#[tokio::test]
async fn a_bad_room_is_4400() {
    let (addr, _h) = start(limits()).await;
    for p in [
        "/v1/phone/short".to_string(),
        "/v1/phone/AAAAAAAAAAAAAAAAAAAAA!".to_string(),
    ] {
        let mut ws = dial(addr, &p).await;
        assert_eq!(closed(&mut ws).await, Some(4400), "{p}");
    }
}

#[tokio::test]
async fn an_unknown_path_is_refused_at_the_upgrade() {
    let (addr, _h) = start(limits()).await;
    assert!(tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .is_err());
    assert!(
        tokio_tungstenite::connect_async(format!("ws://{addr}/v2/host"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_unknown_connection_id_is_4404() {
    let (addr, _h) = start(limits()).await;
    let mut ws = dial_host(addr, &format!("/v1/host/{}", room(2)), 1).await;
    assert_eq!(closed(&mut ws).await, Some(4404));
}

#[tokio::test]
async fn an_oversize_message_closes_the_connection_and_tells_the_peer_1009() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    phone
        .send(Message::Binary(vec![0u8; 70_000].into()))
        .await
        .unwrap();
    assert_eq!(closed(&mut host).await, Some(1009));
    let c = closed(&mut phone).await;
    assert!(c.is_none() || c == Some(1009), "{c:?}");
}

#[tokio::test]
async fn an_idle_pair_is_closed() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_millis(400),
        ..limits()
    })
    .await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    assert_eq!(closed(&mut phone).await, Some(4408));
    assert_eq!(closed(&mut host).await, Some(4408));
}

#[tokio::test]
async fn traffic_keeps_a_pair_from_going_idle() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_secs(1),
        ..limits()
    })
    .await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    for _ in 0..5 {
        // Under test: traffic resets the idle timer (half the idle window between messages).
        tokio::time::sleep(Duration::from_millis(500)).await;
        phone.send(Message::Binary(vec![1].into())).await.unwrap();
        assert!(matches!(next_data(&mut host).await, Message::Binary(_)));
    }
}

#[tokio::test]
async fn pings_are_per_hop_and_not_forwarded() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    phone
        .send(Message::Ping(b"phone".to_vec().into()))
        .await
        .unwrap();
    phone.send(Message::Binary(vec![1].into())).await.unwrap();
    // The relay answers the phone's ping itself; the host sees only its own (empty) pings.
    loop {
        match next_msg(&mut host).await {
            Message::Binary(b) => {
                assert_eq!(&b[..], &[1]);
                break;
            }
            Message::Ping(p) => assert!(p.is_empty(), "a forwarded ping: {p:?}"),
            m => panic!("{m:?}"),
        }
    }
    loop {
        match next_msg(&mut phone).await {
            Message::Pong(p) => {
                assert_eq!(&p[..], b"phone");
                break;
            }
            Message::Ping(_) => {}
            m => panic!("{m:?}"),
        }
    }
}

#[tokio::test]
async fn a_leg_that_answers_nothing_closes_the_pair_despite_traffic_on_the_other() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_secs(1),
        ..limits()
    })
    .await;
    // The host's data socket is never read again: it answers no ping.
    let (_ctl, mut phone, _host) = pair(addr).await;
    let started = std::time::Instant::now();
    let code = loop {
        phone.send(Message::Binary(vec![1].into())).await.unwrap();
        match tokio::time::timeout(Duration::from_millis(200), phone.next()).await {
            Err(_) | Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Close(f)))) => break f.map(|f| u16::from(f.code)),
            Ok(m) => panic!("{m:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(5), "never closed");
    };
    assert_eq!(code, Some(4408));
    assert!(started.elapsed() >= Duration::from_millis(900));
}

#[tokio::test]
async fn a_silent_control_socket_is_reaped_with_4408() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_millis(200),
        ..limits()
    })
    .await;
    // Never read, so no pong goes back; a read would answer the pings.
    let mut ctl = dial_host(addr, "/v1/host", 1).await;
    // Under test: the reaping takes `idle` of silence.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(closed(&mut ctl).await, Some(4408));
}

#[tokio::test]
async fn a_host_that_talks_on_the_control_socket_is_closed_with_1008() {
    let (addr, _h) = start(limits()).await;
    let mut ctl = host(addr, 1).await;
    ctl.send(Message::Text("hello".into())).await.unwrap();
    assert_eq!(closed(&mut ctl).await, Some(1008));
}

#[tokio::test]
async fn one_ip_cannot_hold_more_sockets_than_the_cap() {
    let (addr, _h) = start(Limits {
        max_per_ip: 2,
        ..limits()
    })
    .await;
    let _a = host(addr, 1).await;
    let _b = host(addr, 2).await;
    assert!(
        tokio_tungstenite::connect_async(format!("ws://{addr}/v1/phone/{}", room(1)))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_half_open_connection_holds_a_per_ip_slot() {
    let (addr, _h) = start(Limits {
        max_per_ip: 1,
        ..limits()
    })
    .await;
    let _raw = TcpStream::connect(addr).await.unwrap();
    // Poll until the server has accepted the raw socket; then the slot is taken.
    for _ in 0..100 {
        let c = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/phone/{}", room(1))).await;
        if c.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the half-open socket never held the slot");
}

#[tokio::test]
async fn one_ip_has_at_most_4_upgrades_in_progress() {
    let (addr, _h) = start(limits()).await;
    let mut raw = vec![];
    for _ in 0..4 {
        raw.push(TcpStream::connect(addr).await.unwrap());
    }
    // Poll until the server has accepted the raw sockets; then a fifth upgrade is dropped.
    for _ in 0..100 {
        let c = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/phone/{}", room(1))).await;
        if c.is_err() {
            drop(raw.pop());
            // A slot freed: the next upgrade goes through (eventually: the drop is async).
            for _ in 0..100 {
                if tokio_tungstenite::connect_async(format!("ws://{addr}/v1/phone/{}", room(1)))
                    .await
                    .is_ok()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the freed upgrade slot was never reused");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("four half-open sockets never held the upgrade slots");
}

#[tokio::test]
async fn behind_a_proxy_upgrades_are_not_capped_per_tcp_peer() {
    let (addr, _h) = start(Limits {
        trust_forwarded: true,
        ..limits()
    })
    .await;
    let mut raw = vec![];
    for _ in 0..6 {
        raw.push(TcpStream::connect(addr).await.unwrap());
    }
    // Under test: the raw sockets are accepted (and would hold upgrade slots) by now.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut ws = dial_as(addr, 1, "198.51.100.1").await;
    assert!(matches!(next_msg(&mut ws).await, Message::Ping(_)));
}

#[tokio::test]
async fn a_phone_that_closes_while_waiting_gets_a_close_reply() {
    let (addr, _h) = start(limits()).await;
    let mut ctl = host(addr, 1).await;
    let mut phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    incoming(&mut ctl).await;
    phone
        .send(Message::Close(Some(CloseFrame {
            code: 1000.into(),
            reason: "bye".into(),
        })))
        .await
        .unwrap();
    let m = tokio::time::timeout(Duration::from_secs(5), phone.next())
        .await
        .expect("no answer to the close");
    assert!(matches!(m, Some(Ok(Message::Close(_)))), "{m:?}");
}

async fn dial_as(addr: SocketAddr, n: u8, xff: &str) -> Client {
    dial_with(
        addr,
        "/v1/host",
        &[("x-dat-relay-secret", &secret(n)), ("x-forwarded-for", xff)],
    )
    .await
}

#[tokio::test]
async fn forwarded_ips_get_separate_slots_behind_a_proxy() {
    let (addr, _h) = start(Limits {
        max_per_ip: 1,
        trust_forwarded: true,
        ..limits()
    })
    .await;
    let mut a = dial_as(addr, 1, "198.51.100.1").await;
    assert!(matches!(next_msg(&mut a).await, Message::Ping(_)));
    // Same proxy peer, another client: its own slot.
    let mut b = dial_as(addr, 2, "198.51.100.2").await;
    assert!(matches!(next_msg(&mut b).await, Message::Ping(_)));
    // The first client again: over its cap. A spoofed earlier entry doesn't help.
    let mut c = dial_as(addr, 3, "198.51.100.9, 198.51.100.1").await;
    assert_eq!(closed(&mut c).await, Some(4429));
}

// ---- the allow-list ----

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

/// An owner control socket on the new path, once registered.
async fn owner(addr: SocketAddr, n: u8) -> Client {
    let mut ws = dial_host(addr, "/v1/room", n).await;
    match next_msg(&mut ws).await {
        Message::Ping(_) => ws,
        m => panic!("expected the registration ping, got {m:?}"),
    }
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

#[tokio::test]
async fn a_room_rate_slows_the_faster_leg() {
    let (addr, _h) = start(Limits {
        room_rate: Some(Rate {
            per_sec: 32 << 10,
            burst: 32 << 10,
        }),
        ..limits()
    })
    .await;
    let (_ctl, phone, mut data) = pair(addr).await;
    let (mut phone, took) = carry(phone, &mut data, 5, 32 << 10).await;
    // The burst passes the first at once; each of the other four waits a 1 s refill.
    assert!(took >= Duration::from_millis(3500), "{took:?}");
    // Nothing was refused: the pair still carries the other way.
    data.send(Message::Binary(vec![1].into())).await.unwrap();
    assert_eq!(next_data(&mut phone).await, Message::Binary(vec![1].into()));
}

#[tokio::test]
async fn oversized_messages_keep_the_sustained_rate() {
    let (addr, _h) = start(Limits {
        room_rate: Some(Rate {
            per_sec: 8 << 10,
            burst: 8 << 10,
        }),
        ..limits()
    })
    .await;
    let (_ctl, phone, mut data) = pair(addr).await;
    let (_phone, took) = carry(phone, &mut data, 4, 32 << 10).await;
    // (4 × 32 KiB − 8 KiB) / 8 KiB/s = 15 s of debt; the last leaves after 12 s.
    assert!(took >= Duration::from_secs(11), "{took:?}");
}

/// Noon UTC.
const NOON: i64 = 1_900_108_800 - 12 * 3600;

async fn dial_room(addr: SocketAddr) -> Client {
    dial(addr, &format!("/v1/dial/{}", room(1))).await
}

#[tokio::test]
async fn the_daily_cap_closes_pairs_and_refuses_dialers_until_midnight() {
    let clock = TestClock::new(NOON);
    let (addr, _h) = start(Limits {
        room_bytes_per_day: Some(100_000),
        clock: clock.clock(),
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;

    // From the dialer: the first message passes, the second goes over the cap.
    let mut phone = dial_room(addr).await;
    let id = incoming(&mut ctl).await;
    let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
    for _ in 0..2 {
        phone
            .send(Message::Binary(vec![0; 64 << 10].into()))
            .await
            .unwrap();
    }
    assert!(matches!(next_data(&mut data).await, Message::Binary(b) if b.len() == 64 << 10));
    assert_eq!(
        closed(&mut data).await,
        Some(4402),
        "the owner hears the quota"
    );
    assert_eq!(closed(&mut phone).await, Some(4429), "the dialer is busy");
    let mut late = dial_room(addr).await;
    assert_eq!(
        closed(&mut late).await,
        Some(4429),
        "refused until midnight"
    );

    // At UTC midnight the room carries again; the control socket was never closed.
    clock.advance(12 * 3600);
    let mut phone = dial_room(addr).await;
    let id = incoming(&mut ctl).await;
    let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
    // From the owner this time: still 4429 to the dialer and 4402 to the owner.
    for _ in 0..2 {
        data.send(Message::Binary(vec![0; 64 << 10].into()))
            .await
            .unwrap();
    }
    assert!(matches!(next_data(&mut phone).await, Message::Binary(b) if b.len() == 64 << 10));
    assert_eq!(closed(&mut phone).await, Some(4429));
    assert_eq!(closed(&mut data).await, Some(4402));
    let mut late = dial_room(addr).await;
    assert_eq!(closed(&mut late).await, Some(4429));
}

#[tokio::test]
async fn the_daily_cap_closes_the_rooms_other_pairs_too() {
    let (addr, _h) = start(Limits {
        room_bytes_per_day: Some(100_000),
        clock: TestClock::new(NOON).clock(),
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;
    let mut pairs = Vec::new();
    for _ in 0..2 {
        let mut phone = dial_room(addr).await;
        let id = incoming(&mut ctl).await;
        let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
        // Spliced once a message gets through.
        phone.send(Message::Binary(vec![7].into())).await.unwrap();
        assert_eq!(next_data(&mut data).await, Message::Binary(vec![7].into()));
        pairs.push((phone, data));
    }
    let (mut quiet_phone, mut quiet_data) = pairs.pop().unwrap();
    let (mut phone, mut data) = pairs.pop().unwrap();
    for _ in 0..2 {
        phone
            .send(Message::Binary(vec![0; 64 << 10].into()))
            .await
            .unwrap();
    }
    assert_eq!(closed(&mut data).await, Some(4402));
    assert_eq!(closed(&mut phone).await, Some(4429));
    // The other pair sent nothing more, and closes all the same.
    assert_eq!(closed(&mut quiet_data).await, Some(4402));
    assert_eq!(closed(&mut quiet_phone).await, Some(4429));
}

/// A `dat-relay serve` process on loopback, killed on drop; its stderr lines arrive on `log`.
struct Served {
    _child: tokio::process::Child,
    log: tokio::sync::mpsc::UnboundedReceiver<String>,
}

async fn serve_bin(args: &[&str]) -> (SocketAddr, Served) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_dat-relay"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let (tx, mut log) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(l)) = lines.next_line().await {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    let served = loop {
        let l = tokio::time::timeout(Duration::from_secs(10), log.recv())
            .await
            .expect("the relay never listened")
            .expect("the relay exited");
        if let Some(a) = l.strip_prefix("listening on ") {
            break a.parse().unwrap();
        }
    };
    (served, Served { _child: child, log })
}

impl Served {
    /// The first log line containing `want`, within 10 s.
    async fn line(&mut self, want: &str) -> String {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let l = self.log.recv().await.expect("the relay exited");
                if l.contains(want) {
                    return l;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no log line with {want:?}"))
    }
}

#[tokio::test]
async fn early_messages_are_charged() {
    // The real binary, for its log (its clock is the system's: a run across UTC midnight
    // would start a new day, which only lifts the cap).
    let (addr, mut relay) = serve_bin(&["--room-bytes-per-day", "10000"]).await;
    let mut ctl = host(addr, 1).await;
    let mut phone = dial_room(addr).await;
    // 16 KiB, all the early buffer takes, before the owner's data socket arrives.
    for i in 0..4u8 {
        phone
            .send(Message::Binary(vec![i; 4 << 10].into()))
            .await
            .unwrap();
    }
    let id = incoming(&mut ctl).await;
    // The only sleep here: it gives the relay time to read all four into its early buffer, so
    // none of them takes the ordinary path.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
    // Exactly two fit under the cap; the third goes over it.
    let mut got = Vec::new();
    let code = loop {
        match next_data(&mut data).await {
            Message::Binary(b) => got.push(b[0]),
            Message::Close(f) => break f.map(|f| u16::from(f.code)),
            m => panic!("{m:?}"),
        }
    };
    assert_eq!((got, code), (vec![0, 1], Some(4402)));
    assert_eq!(closed(&mut phone).await, Some(4429));
    // The early bytes that were carried are counted.
    let line = relay.line("pair closed").await;
    assert!(
        line.ends_with("pair closed: room bytes per day, 8192 B to owner, 0 B from owner"),
        "{line}"
    );
}

#[tokio::test]
async fn a_bucket_wait_is_not_idleness() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_millis(400),
        room_rate: Some(Rate {
            per_sec: 512,
            burst: 512,
        }),
        ..limits()
    })
    .await;
    let (_ctl, mut phone, mut data) = pair(addr).await;
    // The first empties the bucket; the second waits 1 s for it, more than `idle`.
    for i in 0..2u8 {
        phone
            .send(Message::Binary(vec![i; 512].into()))
            .await
            .unwrap();
    }
    for i in 0..2u8 {
        match next_data(&mut data).await {
            Message::Binary(b) => assert_eq!(b[0], i),
            m => panic!("{m:?}"),
        }
    }
    // Still open both ways.
    data.send(Message::Binary(vec![9].into())).await.unwrap();
    assert_eq!(next_data(&mut phone).await, Message::Binary(vec![9].into()));
}

#[tokio::test]
async fn a_bucket_wait_for_early_messages_is_not_idleness() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_millis(400),
        room_rate: Some(Rate {
            per_sec: 512,
            burst: 512,
        }),
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;
    let mut phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    let id = incoming(&mut ctl).await;
    // Both are early: the second waits 1 s for the bucket, more than `idle`, before the pair
    // is watched.
    for i in 0..2u8 {
        phone
            .send(Message::Binary(vec![i; 512].into()))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut data = dial_host(addr, &format!("/v1/host/{id}"), 1).await;
    for i in 0..2u8 {
        match next_data(&mut data).await {
            Message::Binary(b) => assert_eq!(b[0], i),
            m => panic!("{m:?}"),
        }
    }
    // Still open both ways.
    data.send(Message::Binary(vec![9].into())).await.unwrap();
    assert_eq!(next_data(&mut phone).await, Message::Binary(vec![9].into()));
    phone.send(Message::Binary(vec![8].into())).await.unwrap();
    assert_eq!(next_data(&mut data).await, Message::Binary(vec![8].into()));
}

#[test]
fn the_pair_closed_line_names_the_bytes() {
    assert_eq!(
        dat_relay::closed_line("closed", 3, 5),
        "pair closed: closed, 3 B to owner, 5 B from owner"
    );
}
