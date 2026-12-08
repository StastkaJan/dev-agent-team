use super::*;

#[tokio::test]
async fn a_revoked_token_loses_its_room_at_the_next_fetch() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (addr, _t, _j) = hosted_by(&o, d.path()).await;
    let mut ctl = owner_with(addr, 1, &m.token).await;
    next_msg(&mut ctl).await;
    o.revoke(&m.id, false);
    assert_eq!(
        closed_in(&mut ctl, Duration::from_secs(3)).await,
        Some(4411)
    );
}

#[tokio::test]
async fn a_token_minted_after_the_last_fetch_is_admitted_without_waiting_for_the_interval() {
    let o = TestOrg::start().await;
    let short = o.mint_machine("short", Some(o.clock.now() + 5));
    let d = tempfile::tempdir().unwrap();
    let (addr, t, _j) = hosted_every(&o, d.path(), Duration::from_secs(60)).await;
    let m = o.mint_machine("desk", None);
    let before = t.fetches();
    let t0 = std::time::Instant::now();
    let mut ctl = owner_with(addr, 1, &m.token).await;
    assert!(
        matches!(next_msg(&mut ctl).await, Message::Ping(_)),
        "admitted after an on-demand fetch"
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(t.fetches(), before + 1);
    // A token the snapshot knows as expired is refused without a fetch.
    o.clock.advance(20);
    let mut late = owner_with(addr, 2, &short.token).await;
    assert_eq!(closed(&mut late).await, Some(4411));
    assert_eq!(t.fetches(), before + 1, "a known token never fetches");
}

#[tokio::test]
async fn a_flood_of_unknown_tokens_fetches_at_most_once_per_ten_seconds() {
    let o = TestOrg::start().await;
    let known = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (addr, t, _j) = hosted_every(&o, d.path(), Duration::from_secs(60)).await;
    let before = t.fetches();
    // Concurrent ones share the one fetch; later ones in the same 10 s get 4411 at once.
    let flood = (0..4u8).map(|i| async move {
        let mut ws = owner_with(addr, 10 + i, &tok(i)).await;
        closed(&mut ws).await
    });
    for c in futures_util::future::join_all(flood).await {
        assert_eq!(c, Some(4411));
    }
    for i in 4..8u8 {
        let t0 = std::time::Instant::now();
        let mut ws = owner_with(addr, 10 + i, &tok(i)).await;
        assert_eq!(closed(&mut ws).await, Some(4411));
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
    }
    assert_eq!(t.fetches(), before + 1);
    // A known token is admitted without any fetch.
    let mut ok = owner_with(addr, 1, &known.token).await;
    assert!(matches!(next_msg(&mut ok).await, Message::Ping(_)));
    assert_eq!(t.fetches(), before + 1);
    o.clock.advance(9);
    let mut ws = owner_with(addr, 20, &tok(9)).await;
    assert_eq!(closed(&mut ws).await, Some(4411));
    assert_eq!(t.fetches(), before + 1, "still within 10 s");
    o.clock.advance(1);
    let mut ws = owner_with(addr, 21, &tok(9)).await;
    assert_eq!(closed(&mut ws).await, Some(4411));
    assert_eq!(t.fetches(), before + 2, "10 s later: one more");
}

#[tokio::test]
async fn an_unknown_token_without_a_fetcher_is_refused_at_once() {
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    t.install(snap(vec![entry(1, "o1", None)]), T0);
    let addr = hosted(t).await;
    let t0 = std::time::Instant::now();
    let mut ws = owner_with(addr, 2, &tok(2)).await;
    assert_eq!(closed(&mut ws).await, Some(4411));
    assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
}

#[tokio::test]
async fn the_snapshot_is_persisted_0600_with_hashes_only() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    hosted_by(&o, d.path()).await;
    let p = d.path().join("relay-state/admission.json"); // the directory is created 0700 by save_state
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(p.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(text.contains(&dat_org::token::hash(&m.token)) && !text.contains(&m.token));
    assert!(!text.contains(&o.relay_key), "the key is never persisted");
    let f: dat_relay::hosted::StateFile = serde_json::from_str(&text).unwrap();
    assert_eq!(f.fetched_at, Some(o.clock.now()));
    assert_eq!(f.relay_id.len(), 22, "16 bytes base64url");
}

#[tokio::test]
async fn a_restart_during_a_short_outage_admits_from_the_persisted_snapshot() {
    let mut o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (_, _, j) = hosted_by(&o, d.path()).await;
    j.abort();
    o.stop().await;
    o.clock.advance(120);
    let p = d.path().join("relay-state/admission.json");
    let id = read_state(&p).relay_id;
    // A new relay process: only the file.
    let t = Tokens::with_timing(
        o.clock.clock(),
        Duration::from_secs(600),
        Duration::from_millis(20),
    );
    dat_relay::hosted::load_state(&t, &p).unwrap();
    dat_relay::hosted::save_state(&t, &p).unwrap();
    assert_eq!(
        read_state(&p).relay_id,
        id,
        "the relay id survives a restart"
    );
    let addr = hosted(t).await;
    let mut ctl = owner_with(addr, 1, &m.token).await;
    let first = next_msg(&mut ctl).await;
    assert!(matches!(first, Message::Ping(_)), "admitted: the keepalive comes first, not {first:?}");
}

#[tokio::test]
async fn an_unreachable_org_service_keeps_admitting_for_ten_minutes_then_4412() {
    let mut o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (addr, t, _j) = hosted_by(&o, d.path()).await;
    let mut open = owner_with(addr, 1, &m.token).await;
    next_msg(&mut open).await;
    o.stop().await;
    o.clock.advance(601);
    let mut late = owner_with(addr, 2, &m.token).await;
    assert_eq!(closed(&mut late).await, Some(4412));
    // During the outage the open room still splices (decision 1).
    let (mut phone, mut data) = splice_through(addr, &mut open, 1, &m.token).await;
    phone.send(Message::Binary(vec![9].into())).await.unwrap();
    assert_eq!(next_data(&mut data).await, Message::Binary(vec![9].into()));
    o.restart().await;
    wait_until(|| t.loaded().is_some_and(|(_, at)| at == o.clock.now())).await;
    let mut back = owner_with(addr, 2, &m.token).await;
    assert!(
        matches!(next_msg(&mut back).await, Message::Ping(_)),
        "fresh again"
    );
    let _phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
    incoming(&mut open).await; // the room opened before the outage never closed
}
