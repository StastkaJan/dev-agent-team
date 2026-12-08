use super::*;

#[tokio::test]
async fn a_live_token_owns_a_room_and_a_dialer_needs_none() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    // Token 2 is valid too (same org): a data socket still needs the room's own token.
    t.install(snap(vec![entry(1, "o1", None), entry(2, "o1", None)]), T0);
    let addr = hosted(t).await;
    let mut ctl = owner_with(addr, 1, &tok(1)).await;
    assert!(
        matches!(next_msg(&mut ctl).await, Message::Ping(_)),
        "registered"
    );
    let mut phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    let id = incoming(&mut ctl).await;
    let mut wrong = dial_with(
        addr,
        &format!("/v1/room/{id}"),
        &[
            ("x-dat-relay-secret", &secret(1)),
            ("authorization", &bearer(&tok(2))),
        ],
    )
    .await;
    assert_eq!(
        closed(&mut wrong).await,
        Some(4411),
        "a data socket needs the room's own token"
    );
    // The refused socket left the dialer waiting: the right one still splices.
    let mut data = dial_with(
        addr,
        &format!("/v1/room/{id}"),
        &[
            ("x-dat-relay-secret", &secret(1)),
            ("authorization", &bearer(&tok(1))),
        ],
    )
    .await;
    phone.send(Message::Binary(vec![7].into())).await.unwrap();
    assert_eq!(next_data(&mut data).await, Message::Binary(vec![7].into()));
}

#[tokio::test]
async fn no_token_an_unknown_token_or_an_expired_one_is_4411() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(snap(vec![entry(1, "o1", Some(T0 - 1))]), T0);
    let addr = hosted(t).await;
    let mut none = dial_with(addr, "/v1/room", &[("x-dat-relay-secret", &secret(1))]).await;
    assert_eq!(closed(&mut none).await, Some(4411));
    for b in [tok(1), tok(2), "garbage".into()] {
        let mut ws = owner_with(addr, 1, &b).await;
        assert_eq!(closed(&mut ws).await, Some(4411), "{b}");
    }
}

#[tokio::test]
async fn no_snapshot_yet_is_4412() {
    let clock = TestClock::new(T0);
    let addr = hosted(tokens(&clock)).await;
    let mut ws = owner_with(addr, 1, &tok(1)).await;
    assert_eq!(closed(&mut ws).await, Some(4412));
}

#[tokio::test]
async fn a_snapshot_without_the_token_closes_its_room_and_pairs_with_4411() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(snap(vec![entry(1, "o1", None)]), T0);
    let addr = hosted(t.clone()).await;
    let mut ctl = owner_with(addr, 1, &tok(1)).await;
    next_msg(&mut ctl).await;
    let (mut phone, mut data) = splice_through(addr, &mut ctl, 1, &tok(1)).await;
    // Spliced once a message passes.
    phone.send(Message::Binary(vec![1].into())).await.unwrap();
    assert_eq!(next_data(&mut data).await, Message::Binary(vec![1].into()));
    t.install(snap(vec![]), T0 + 60);
    assert_eq!(closed_in(&mut ctl, CLOSE_WAIT).await, Some(4411));
    assert_eq!(closed_in(&mut data, CLOSE_WAIT).await, Some(4411));
    assert_eq!(
        closed_in(&mut phone, CLOSE_WAIT).await,
        Some(4404),
        "the dialer learns nothing"
    );
}

#[tokio::test]
async fn a_revocation_closes_a_waiting_dialer_and_its_late_data_socket() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(snap(vec![entry(1, "o1", None)]), T0);
    let addr = hosted(t.clone()).await;
    let mut ctl = owner_with(addr, 1, &tok(1)).await;
    next_msg(&mut ctl).await;
    let mut phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    let id = incoming(&mut ctl).await;
    t.install(snap(vec![]), T0 + 60);
    assert_eq!(closed_in(&mut phone, CLOSE_WAIT).await, Some(4404));
    assert_eq!(closed_in(&mut ctl, CLOSE_WAIT).await, Some(4411));
    let mut data = dial_with(
        addr,
        &format!("/v1/room/{id}"),
        &[
            ("x-dat-relay-secret", &secret(1)),
            ("authorization", &bearer(&tok(1))),
        ],
    )
    .await;
    assert_eq!(closed_in(&mut data, CLOSE_WAIT).await, Some(4404));
}

#[tokio::test]
async fn an_expired_token_is_refused_and_closed_even_with_a_stale_snapshot() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(snap(vec![entry(1, "o1", Some(T0 + 100))]), T0);
    let addr = hosted(t).await;
    let mut ctl = owner_with(addr, 1, &tok(1)).await;
    next_msg(&mut ctl).await;
    clock.set(T0 + 100); // no new snapshot: the org service is unreachable
    assert_eq!(closed_in(&mut ctl, CLOSE_WAIT).await, Some(4411));
    let mut again = owner_with(addr, 1, &tok(1)).await;
    assert_eq!(closed(&mut again).await, Some(4411));
}

#[tokio::test]
async fn ten_minutes_after_the_last_fetch_new_rooms_get_4412_and_open_rooms_stay() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(snap(vec![entry(1, "o1", None), entry(2, "o1", None)]), T0);
    let addr = hosted(t).await;
    let mut open = owner_with(addr, 1, &tok(1)).await;
    next_msg(&mut open).await;
    clock.set(T0 + 600);
    let mut ok = owner_with(addr, 2, &tok(2)).await;
    assert!(
        matches!(next_msg(&mut ok).await, Message::Ping(_)),
        "600 s is still inside the window"
    );
    drop(ok);
    clock.set(T0 + 601);
    let mut late = owner_with(addr, 2, &tok(2)).await;
    assert_eq!(closed(&mut late).await, Some(4412));
    // The open room still takes new dialers end to end: its data socket is not judged by the
    // snapshot's age.
    let (mut phone, mut data) = splice_through(addr, &mut open, 1, &tok(1)).await;
    phone
        .send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();
    assert_eq!(
        next_data(&mut data).await,
        Message::Binary(vec![1, 2, 3].into())
    );
    data.send(Message::Binary(vec![4].into())).await.unwrap();
    assert_eq!(next_data(&mut phone).await, Message::Binary(vec![4].into()));
}

#[tokio::test]
async fn the_token_quota_sets_the_room_rate() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    let mut e = entry(1, "o1", None);
    e.quotas.room_rate = 32 << 10;
    e.quotas.room_burst = 32 << 10;
    t.install(snap(vec![e]), T0);
    let addr = hosted(t).await;
    let mut ctl = owner_with(addr, 1, &tok(1)).await;
    let (phone, mut data) = splice_through(addr, &mut ctl, 1, &tok(1)).await;
    let (_phone, took) = carry(phone, &mut data, 5, 32 << 10).await;
    // The burst passes the first at once; each of the other four waits a 1 s refill.
    assert!(took >= Duration::from_millis(3500), "{took:?}");
}

#[tokio::test]
async fn a_snapshot_entry_with_a_zero_quota_is_dropped_and_its_token_gets_4411() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    let mut bad = entry(2, "o1", None);
    bad.quotas.room_rate = 0;
    let mut no_burst = entry(3, "o1", None);
    no_burst.quotas.room_burst = 0;
    assert_eq!(
        t.install(snap(vec![entry(1, "o1", None), bad, no_burst]), T0),
        2
    );
    let addr = hosted(t).await;
    for n in [2u8, 3] {
        let mut ws = owner_with(addr, n, &tok(n)).await;
        assert_eq!(
            closed(&mut ws).await,
            Some(4411),
            "a token with an invalid quota never owns an uncapped room"
        );
    }
    let mut ok = owner_with(addr, 1, &tok(1)).await;
    assert!(
        matches!(next_msg(&mut ok).await, Message::Ping(_)),
        "the rest of the snapshot is kept"
    );
}

#[tokio::test]
async fn a_future_fetch_time_counts_as_no_fetch() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(snap(vec![entry(1, "o1", None)]), T0 + 3600);
    let addr = hosted(t).await;
    let mut ws = owner_with(addr, 1, &tok(1)).await;
    assert_eq!(closed(&mut ws).await, Some(4412));
}

#[tokio::test]
async fn another_orgs_token_cannot_take_a_room_over_but_the_same_orgs_can() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(
        snap(vec![
            entry(1, "o1", None),
            entry(2, "o2", None),
            entry(3, "o1", None),
        ]),
        T0,
    );
    let addr = hosted(t.clone()).await;
    let mut first = owner_with(addr, 1, &tok(1)).await;
    next_msg(&mut first).await;
    let mut foreign = owner_with(addr, 1, &tok(2)).await;
    assert_eq!(closed(&mut foreign).await, Some(4409));
    // The original owner still holds the room: a dialer reaches it.
    let phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    incoming(&mut first).await;
    drop(phone);
    let mut rotated = owner_with(addr, 1, &tok(3)).await;
    assert!(matches!(next_msg(&mut rotated).await, Message::Ping(_)));
    assert_eq!(closed_in(&mut first, CLOSE_WAIT).await, Some(4409));
    // The room now belongs to token 3: revoking token 1 leaves it open.
    t.install(
        snap(vec![entry(2, "o2", None), entry(3, "o1", None)]),
        T0 + 1,
    );
    tokio::time::sleep(CLOSE_WAIT).await;
    let _phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    incoming(&mut rotated).await;
}

#[tokio::test]
async fn a_pair_whose_data_socket_came_after_a_takeover_belongs_to_the_new_token() {
    // A rotation (spec §7.5): the dialer was announced to token 1's control socket, the
    // connector reconnected with token 2 and opened the data socket with it.
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(snap(vec![entry(1, "o1", None), entry(2, "o1", None)]), T0);
    let addr = hosted(t.clone()).await;
    let mut old = owner_with(addr, 1, &tok(1)).await;
    next_msg(&mut old).await;
    let mut phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    let id = incoming(&mut old).await;
    let mut new = owner_with(addr, 1, &tok(2)).await;
    assert!(matches!(next_msg(&mut new).await, Message::Ping(_)));
    assert_eq!(closed_in(&mut old, CLOSE_WAIT).await, Some(4409));
    let mut data = dial_with(
        addr,
        &format!("/v1/room/{id}"),
        &[
            ("x-dat-relay-secret", &secret(1)),
            ("authorization", &bearer(&tok(2))),
        ],
    )
    .await;
    phone.send(Message::Binary(vec![1].into())).await.unwrap();
    assert_eq!(next_data(&mut data).await, Message::Binary(vec![1].into()));
    // Revoking token 1 leaves the pair open.
    t.install(snap(vec![entry(2, "o1", None)]), T0 + 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    phone.send(Message::Binary(vec![2].into())).await.unwrap();
    assert_eq!(next_data(&mut data).await, Message::Binary(vec![2].into()));
    data.send(Message::Binary(vec![3].into())).await.unwrap();
    assert_eq!(next_data(&mut phone).await, Message::Binary(vec![3].into()));
    // Its splice and bytes count to token 2.
    let today = t.usage().reports(&dat_org::day::utc_day(T0)).remove(0);
    let ids: Vec<&str> = today.counters.iter().map(|c| c.token_id.as_str()).collect();
    assert_eq!(ids, vec![entry(2, "o1", None).id.as_str()]);
}

#[tokio::test]
async fn the_allow_list_mode_and_the_open_mode_are_unchanged() {
    // Rooms mode: an owner with a token header is judged by the list only; Open: anyone.
    let (addr, _h) = start(Limits {
        admission: Admission::Rooms(dat_relay::AllowList::new([room(1)])),
        ..limits()
    })
    .await;
    let mut ws = owner_with(addr, 1, "anything").await;
    assert!(matches!(next_msg(&mut ws).await, Message::Ping(_)));
    let mut other = owner_with(addr, 2, &tok(1)).await;
    assert_eq!(closed(&mut other).await, Some(4403));
    let (addr, _h) = start(limits()).await;
    let mut ws = owner_with(addr, 1, "anything").await;
    assert!(matches!(next_msg(&mut ws).await, Message::Ping(_)));
}
