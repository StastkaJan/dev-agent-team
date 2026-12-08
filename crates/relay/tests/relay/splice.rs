use super::*;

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
