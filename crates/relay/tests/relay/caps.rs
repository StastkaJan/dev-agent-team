use super::*;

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
