use super::*;

#[tokio::test]
async fn a_stalled_usage_route_does_not_delay_revocation() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    o.set_usage_delay(Duration::from_secs(30)); // every usage post hangs until the client's timeout
    let d = tempfile::tempdir().unwrap();
    let (addr, t, _j) = hosted_by(&o, d.path()).await;
    let day = dat_org::day::utc_day(o.clock.now());
    // Something to post: the report loop's first post now hangs.
    t.usage().add(&day, &m.id, "P00000", 1, 1, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut ctl = owner_with(addr, 1, &m.token).await;
    next_msg(&mut ctl).await;
    o.revoke(&m.id, false);
    assert_eq!(
        closed_in(&mut ctl, Duration::from_secs(3)).await,
        Some(4411)
    );
    assert!(
        usage_of(&o, &day).await.is_none(),
        "the post is still hanging"
    );
}

/// The admin's `GET /v1/usage` row for `day` (summed over relays and room prefixes), if any.
async fn usage_of(o: &TestOrg, day: &str) -> Option<dat_org::wire::UsageRow> {
    let r = reqwest::Client::new()
        .get(format!("{}/v1/usage?from={day}&to={day}", o.url))
        .bearer_auth(&o.admin.token)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    r.json::<dat_org::wire::UsageList>()
        .await
        .unwrap()
        .days
        .into_iter()
        .next()
}

/// `wait_until` for an async predicate.
async fn wait_until_async<F, Fut>(f: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..250 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not met within 5 s");
}

#[tokio::test]
async fn usage_reaches_the_service_once_and_two_rooms_of_a_token_are_summed() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (addr, t, _j) = hosted_by(&o, d.path()).await;
    let mut keep = Vec::new();
    for n in [1u8, 2] {
        let mut ctl = owner_with(addr, n, &m.token).await;
        next_msg(&mut ctl).await;
        let (mut phone, mut data) = splice_through(addr, &mut ctl, n, &m.token).await;
        phone
            .send(Message::Binary(vec![0; 1000].into()))
            .await
            .unwrap();
        next_data(&mut data).await;
        data.send(Message::Binary(vec![0; 10].into()))
            .await
            .unwrap();
        next_data(&mut phone).await;
        keep.push((ctl, phone, data));
    }
    let day = dat_org::day::utc_day(o.clock.now());
    // Several rounds post the same cumulative counters: stored once (max), the two rooms summed.
    wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 2000) })
        .await;
    tokio::time::sleep(Duration::from_millis(350)).await; // >= 3 more rounds
    let r = usage_of(&o, &day).await.unwrap();
    assert_eq!((r.bytes_in, r.bytes_out, r.splices), (2000, 20, 2));
    assert_eq!(t.usage().reports(&day).len(), 1, "nothing unsent");
    // Only the 6-character room prefix ever leaves the relay.
    let today = t.usage().reports(&day).remove(0);
    let mut prefixes: Vec<_> = today
        .counters
        .iter()
        .map(|c| c.room_prefix.clone())
        .collect();
    prefixes.sort();
    let mut want = vec![room(1)[..6].to_string(), room(2)[..6].to_string()];
    want.sort();
    want.dedup();
    assert_eq!(prefixes, want);
}

#[tokio::test]
async fn a_lost_post_is_covered_by_the_next_cumulative_one() {
    let mut o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (addr, _t, _j) = hosted_by(&o, d.path()).await;
    o.stop().await; // posts fail from here on
    let mut ctl = owner_with(addr, 1, &m.token).await;
    next_msg(&mut ctl).await;
    let (mut phone, mut data) = splice_through(addr, &mut ctl, 1, &m.token).await;
    phone
        .send(Message::Binary(vec![0; 500].into()))
        .await
        .unwrap();
    next_data(&mut data).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    o.restart().await;
    let day = dat_org::day::utc_day(o.clock.now());
    wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 500) })
        .await;
}

#[tokio::test]
async fn many_rooms_are_reported_in_batches() {
    // 1 500 (token, prefix) counters in one day; the prefixes stand in for rooms.
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (_addr, t, _j) = hosted_by(&o, d.path()).await;
    let day = dat_org::day::utc_day(o.clock.now());
    for i in 0..1500 {
        t.usage().add(&day, &m.id, &format!("P{i:05}"), 1, 1, 1);
    }
    wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.splices == 1500) })
        .await;
}

#[tokio::test]
async fn the_day_rollover_posts_yesterday_then_today() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (addr, t, _j) = hosted_by(&o, d.path()).await;
    let mut ctl = owner_with(addr, 1, &m.token).await;
    next_msg(&mut ctl).await;
    let (mut phone, mut data) = splice_through(addr, &mut ctl, 1, &m.token).await;
    phone
        .send(Message::Binary(vec![0; 100].into()))
        .await
        .unwrap();
    next_data(&mut data).await;
    let day1 = dat_org::day::utc_day(o.clock.now());
    o.clock.advance(86_400);
    phone
        .send(Message::Binary(vec![0; 7].into()))
        .await
        .unwrap();
    next_data(&mut data).await;
    let day2 = dat_org::day::utc_day(o.clock.now());
    wait_until_async(|| async { usage_of(&o, &day2).await.is_some_and(|r| r.bytes_in == 7) }).await;
    assert_eq!(usage_of(&o, &day1).await.unwrap().bytes_in, 100);
    // Yesterday was stored in full: it is no longer unsent.
    wait_until(|| t.usage().reports(&day2).len() == 1).await;
}

#[tokio::test]
async fn a_restart_continues_the_days_counters() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let day = dat_org::day::utc_day(o.clock.now());
    let (addr, _t, j) = hosted_by(&o, d.path()).await;
    let mut ctl = owner_with(addr, 1, &m.token).await;
    next_msg(&mut ctl).await;
    let (mut phone, mut data) = splice_through(addr, &mut ctl, 1, &m.token).await;
    phone
        .send(Message::Binary(vec![0; 500].into()))
        .await
        .unwrap();
    next_data(&mut data).await;
    wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 500) })
        .await;
    // The post can land before the save that follows it: wait for the file itself.
    let file = d.path().join("relay-state/admission.json");
    wait_until(|| {
        std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<dat_relay::hosted::StateFile>(&b).ok())
            .is_some_and(|f| {
                f.usage
                    .is_some_and(|u| u.counters.first().is_some_and(|c| c.bytes_in == 500))
            })
    })
    .await;
    j.abort(); // the old relay's reporting stops; its file has today's counters
    let (addr2, _t2, _j2) = hosted_by(&o, d.path()).await; // load_state restores relay_id and counters
                                                           // The same room (same prefix): without the restored counters the new relay would post 50, which the
                                                           // service's max would hide behind 500.
    let mut ctl2 = owner_with(addr2, 1, &m.token).await;
    next_msg(&mut ctl2).await;
    let (mut phone2, mut data2) = splice_through(addr2, &mut ctl2, 1, &m.token).await;
    phone2
        .send(Message::Binary(vec![0; 50].into()))
        .await
        .unwrap();
    next_data(&mut data2).await;
    // 550: the restored 500 plus 50 under the same relay id (the old relay's last post said 500).
    wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 550) })
        .await;
}

#[tokio::test]
async fn a_refused_day_is_dropped_after_one_post_and_today_still_posts() {
    // Two days back holds a counter the service refuses (400: not a 6-char prefix); yesterday's single
    // batch is over the service's 2 MiB (413: the batch halves), and each half is refused (400: token ids
    // over 64 chars). Each day is settled and dropped; today's counters still land. (The 413 halving is
    // covered against dat-org in `hosted`'s unit tests.)
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let d = tempfile::tempdir().unwrap();
    let (_addr, t, _j) = hosted_by(&o, d.path()).await;
    let day = dat_org::day::utc_day(o.clock.now());
    let yesterday = dat_org::day::utc_day(o.clock.now() - 86_400);
    let before = dat_org::day::utc_day(o.clock.now() - 2 * 86_400);
    t.usage().add(&before, &m.id, "bad", 1, 1, 1);
    let long = "a".repeat(3000);
    for i in 0..1000 {
        t.usage()
            .add(&yesterday, &long, &format!("P{i:05}"), 1, 1, 1);
    }
    t.usage().add(&day, &m.id, "AAAAAA", 9, 0, 1);
    wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 9) }).await;
    wait_until(|| t.usage().reports(&day).len() == 1).await;
}

#[test]
fn a_saved_state_over_the_usage_caps_is_not_restored_as_is() {
    use dat_org::wire::{UsageCounter, UsageReport};
    use dat_relay::usage::{MAX_DAY_TOTAL, MAX_UNSENT_DAYS};
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("admission.json");
    let day = dat_org::day::utc_day(T0);
    let relay_id = "R".repeat(22);
    let report = |day: String, n: usize| UsageReport {
        relay_id: relay_id.clone(),
        day,
        counters: (0..n)
            .map(|i| UsageCounter {
                token_id: format!("t{i}"),
                room_prefix: "AAAAAA".into(),
                bytes_in: 1,
                bytes_out: 0,
                splices: 0,
            })
            .collect(),
    };
    let back = |i: i64| dat_org::day::utc_day(T0 - i * 86_400);
    let f = dat_relay::hosted::StateFile {
        relay_id: relay_id.clone(),
        usage: Some(report(day.clone(), MAX_DAY_TOTAL + 1)),
        unsent: (1..=40)
            .map(|i| report(back(i), if i == 1 { MAX_DAY_TOTAL + 1 } else { 1 }))
            .collect(),
        ..Default::default()
    };
    std::fs::write(&p, serde_json::to_vec(&f).unwrap()).unwrap();
    let t = tokens(&TestClock::new(T0));
    dat_relay::hosted::load_state(&t, &p).unwrap();
    assert_eq!(t.relay_id(), relay_id);
    // The oversized unsent day is gone and 32 unsent days are kept; today is kept whole (its
    // counters are baselines the service holds), and takes no new key.
    let rs = t.usage().reports(&day);
    assert_eq!(rs.len(), MAX_UNSENT_DAYS + 1);
    let (today, unsent) = rs.split_last().unwrap();
    assert!(unsent.iter().all(|r| r.day != day && r.counters.len() == 1));
    assert_eq!(
        (today.day.as_str(), today.counters.len()),
        (day.as_str(), MAX_DAY_TOTAL + 1)
    );
    t.usage().add(&day, "t-new", "AAAAAA", 1, 0, 0);
    t.usage().add(&day, "t7", "AAAAAA", 4, 0, 0);
    let today = t.usage().reports(&day).pop().unwrap();
    assert_eq!(today.counters.len(), MAX_DAY_TOTAL + 1);
    let t7 = today.counters.iter().find(|c| c.token_id == "t7").unwrap();
    assert_eq!(t7.bytes_in, 5);
}

#[test]
fn after_a_restart_a_clock_back_in_an_acknowledged_day_continues_its_counters() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("admission.json");
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    let (d1, d2) = (
        dat_org::day::utc_day(T0 - 86_400),
        dat_org::day::utc_day(T0),
    );
    t.usage().add(&d1, "t1", "AAAAAA", 100, 0, 1);
    t.usage().add(&d2, "t1", "AAAAAA", 1, 0, 0);
    let stored = t.usage().to_post(&d2).pop().unwrap();
    assert_eq!(stored.day, d1);
    t.usage().sent(&stored);
    dat_relay::hosted::save_state(&t, &p).unwrap();
    let t2 = tokens(&clock);
    dat_relay::hosted::load_state(&t2, &p).unwrap();
    assert_eq!(t2.usage().to_post(&d2).len(), 1, "D1 stays acknowledged");
    // The clock steps back into D1: 100 stored, then 10 more.
    t2.usage().add(&d1, "t1", "AAAAAA", 10, 0, 0);
    let r = t2.usage().reports(&d1).pop().unwrap();
    assert_eq!((r.day.as_str(), r.counters[0].bytes_in), (d1.as_str(), 110));
}

#[test]
fn a_saved_state_keeps_the_usage_counters() {
    // Any save (after a fetch too) keeps the day's counters and the unsent days (Task 2 carry-over).
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("admission.json");
    let clock = TestClock::new(T0);
    let t = tokens(&clock);
    let day = dat_org::day::utc_day(T0);
    let yesterday = dat_org::day::utc_day(T0 - 86_400);
    t.usage().add(&yesterday, "t1", "AAAAAA", 1, 2, 3);
    t.usage().add(&day, "t1", "AAAAAA", 4, 5, 6);
    t.install(snap(vec![entry(1, "o1", None)]), T0);
    dat_relay::hosted::save_state(&t, &p).unwrap();
    let f = read_state(&p);
    assert_eq!(f.relay_id, t.relay_id());
    assert_eq!(f.usage.as_ref().unwrap().day, day);
    assert_eq!(f.usage.as_ref().unwrap().counters[0].bytes_in, 4);
    assert_eq!(f.unsent.len(), 1);
    assert_eq!(f.unsent[0].day, yesterday);
    // The file's Debug never prints a token hash.
    let dbg = format!("{f:?}");
    assert!(!dbg.contains(&token::hash(&tok(1))), "{dbg}");
    // And back: a new relay continues them.
    let t2 = tokens(&clock);
    dat_relay::hosted::load_state(&t2, &p).unwrap();
    assert_eq!(t2.relay_id(), t.relay_id());
    assert_eq!(t2.usage().reports(&day), t.usage().reports(&day));
}
