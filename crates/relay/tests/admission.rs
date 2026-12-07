//! A hosted relay (`Admission::Tokens`): owner sockets need an org token from the snapshot.
mod common;

use common::*;
use dat_org::testing::TestOrg;
use dat_org::{
    clock::TestClock,
    token,
    wire::{AdmissionToken, RelayQuotas, Snapshot},
};
use dat_relay::hosted::{run_tokens, TokensConfig};
use dat_relay::{Admission, Limits, Tokens};
use futures_util::SinkExt;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

const T0: i64 = 1_900_000_000;

fn tok(n: u8) -> String {
    format!(
        "dat_org_oaaaaaaaaaaaa_{}",
        std::iter::repeat_n(char::from(b'a' + n), 52).collect::<String>()
    )
}

/// An org id as dat-org makes them (`o` + 12 base32 characters) for a short name: `o1` is
/// `oaaaaaaaaaaab`.
fn org_id(short: &str) -> String {
    let tail: String = short
        .chars()
        .skip(1)
        .map(|c| char::from(b'a' + c.to_digit(10).unwrap_or(0) as u8))
        .collect();
    format!("o{tail:a>12}")
}

fn entry(n: u8, org: &str, expires_at: Option<i64>) -> AdmissionToken {
    AdmissionToken {
        hash: token::hash(&tok(n)),
        id: format!("taaaaaaaaaaa{}", char::from(b'a' + n)),
        org: org_id(org),
        quotas: RelayQuotas::default(),
        expires_at,
    }
}

fn snap(tokens: Vec<AdmissionToken>) -> Snapshot {
    Snapshot {
        issued_at: T0,
        tokens,
    }
}

async fn hosted(tokens: Tokens) -> std::net::SocketAddr {
    start(Limits {
        admission: Admission::Tokens(tokens),
        ..limits()
    })
    .await
    .0
}

fn bearer(t: &str) -> String {
    format!("Bearer {t}")
}

/// An owner control socket for secret `n` with bearer `t`.
async fn owner_with(addr: std::net::SocketAddr, n: u8, t: &str) -> Client {
    dial_with(
        addr,
        "/v1/room",
        &[
            ("x-dat-relay-secret", &secret(n)),
            ("authorization", &bearer(t)),
        ],
    )
    .await
}

fn tokens(clock: &TestClock) -> Tokens {
    Tokens::with_timing(
        clock.clock(),
        Duration::from_secs(600),
        Duration::from_millis(20),
    )
}

/// A dialer for room `n` and the owner's data socket for it (secret `n`, bearer `t`).
async fn splice_through(
    addr: std::net::SocketAddr,
    ctl: &mut Client,
    n: u8,
    t: &str,
) -> (Client, Client) {
    let phone = dial(addr, &format!("/v1/dial/{}", room(n))).await;
    let id = incoming(ctl).await;
    let data = dial_with(
        addr,
        &format!("/v1/room/{id}"),
        &[
            ("x-dat-relay-secret", &secret(n)),
            ("authorization", &bearer(t)),
        ],
    )
    .await;
    (phone, data)
}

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

/// Polls `f` every 20 ms for up to 5 s; panics after.
async fn wait_until(f: impl Fn() -> bool) {
    for _ in 0..250 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not met within 5 s");
}

/// A Tokens relay fed by `o` every 100 ms; the third value is the fetch-and-report task.
/// Returns once the first snapshot is installed and saved.
async fn hosted_by(
    o: &TestOrg,
    state: &std::path::Path,
) -> (std::net::SocketAddr, Tokens, tokio::task::JoinHandle<()>) {
    hosted_every(o, state, Duration::from_millis(100)).await
}

/// `hosted_by`, fetching every `every`.
async fn hosted_every(
    o: &TestOrg,
    state: &std::path::Path,
    every: Duration,
) -> (std::net::SocketAddr, Tokens, tokio::task::JoinHandle<()>) {
    let t = Tokens::with_timing(
        o.clock.clock(),
        Duration::from_secs(600),
        Duration::from_millis(20),
    );
    let cfg = TokensConfig {
        admission_url: format!("{}{}", o.url, dat_org::wire::ADMISSION_PATH),
        key: o.relay_key.clone(),
        state_file: state.join("relay-state/admission.json"),
        every,
    };
    let file = cfg.state_file.clone();
    dat_relay::hosted::load_state(&t, &cfg.state_file).unwrap(); // once, as main does
    let j = tokio::spawn(run_tokens(t.clone(), cfg));
    wait_until(|| t.loaded().is_some() && file.exists()).await;
    (hosted(t.clone()).await, t, j)
}

fn read_state(p: &std::path::Path) -> dat_relay::hosted::StateFile {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn write_state(p: &std::path::Path, f: &dat_relay::hosted::StateFile) {
    std::fs::write(p, serde_json::to_vec(f).unwrap()).unwrap();
}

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

/// Two loopback HTTP/1.1 servers: the first answers every request `307` to the second, which
/// answers `200 {}`. Returns the first's address and how many connections each accepted.
async fn redirecting_server() -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn answer(mut s: tokio::net::TcpStream, reply: String) {
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf).await;
        let _ = s.write_all(reply.as_bytes()).await;
        let _ = s.shutdown().await;
    }
    let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (a, b) = (first.local_addr().unwrap(), second.local_addr().unwrap());
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let f = first_hits.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = first.accept().await {
            f.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{b}/v1/relay/admission\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            tokio::spawn(answer(s, reply));
        }
    });
    let h = hits.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = second.accept().await {
            h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_string();
            tokio::spawn(answer(s, reply));
        }
    });
    (a, first_hits, hits)
}

#[tokio::test]
async fn a_redirect_is_never_followed_with_the_key() {
    let (first, first_hits, second_hits) = redirecting_server().await;
    let t = Tokens::new(dat_relay::system_clock());
    let d = tempfile::tempdir().unwrap();
    let cfg = TokensConfig {
        admission_url: format!("http://{first}/v1/relay/admission"),
        key: "k".into(),
        state_file: d.path().join("admission.json"),
        every: Duration::from_millis(50),
    };
    let j = tokio::spawn(run_tokens(t.clone(), cfg));
    tokio::time::sleep(Duration::from_millis(300)).await;
    j.abort();
    assert!(
        first_hits.load(std::sync::atomic::Ordering::SeqCst) >= 3,
        "three fetch rounds"
    );
    assert_eq!(second_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(t.loaded().is_none());
}

#[tokio::test]
async fn run_tokens_refuses_an_admission_url_that_would_leak_the_key() {
    let t = Tokens::new(dat_relay::system_clock());
    let d = tempfile::tempdir().unwrap();
    let cfg = TokensConfig {
        admission_url: "http://org.invalid/v1/relay/admission".into(),
        key: "k".into(),
        state_file: d.path().join("admission.json"),
        every: Duration::from_millis(50),
    };
    tokio::time::timeout(Duration::from_secs(2), run_tokens(t.clone(), cfg))
        .await
        .expect("returns at once");
    assert!(t.loaded().is_none());
}

#[test]
fn admission_urls_must_be_https_or_loopback() {
    let c = |u: &str| TokensConfig {
        admission_url: u.into(),
        key: "k".into(),
        state_file: "/x".into(),
        every: Duration::from_secs(60),
    };
    assert!(c("https://org.example/v1/relay/admission").check().is_ok());
    assert!(c("http://127.0.0.1:8788/v1/relay/admission")
        .check()
        .is_ok());
    assert!(c("http://[::1]:8788/v1/relay/admission").check().is_ok());
    assert!(c("http://localhost:8788/v1/relay/admission")
        .check()
        .is_ok());
    assert_eq!(
        c("http://127.0.0.1:8788/v1/relay/admission").usage_url(),
        "http://127.0.0.1:8788/v1/relay/usage"
    );
    for bad in [
        "http://org.example/v1/relay/admission",
        "http://127.0.0.1.evil/v1/relay/admission",
        "https://org.example/v1/admission",
        "https://user:pw@org.example/v1/relay/admission",
        "https://org.example/v1/relay/admission?x=1",
        "ftp://127.0.0.1/v1/relay/admission",
        "not a url",
    ] {
        assert!(c(bad).check().is_err(), "{bad}");
    }
    let mut empty = c("https://org.example/v1/relay/admission");
    empty.key = String::new();
    assert!(empty.check().is_err(), "an empty key");
}

#[tokio::test]
async fn a_fetched_snapshot_with_a_zero_quota_drops_only_that_token() {
    // The org service serves an entry with room_rate = 0 (written into org.db directly; the service's own
    // validation, R3a decision 23, would refuse it through `admin quotas`): after the fetch that token gets 4411,
    // another org's token still registers, and admission.json holds only the valid entry.
    let o = TestOrg::start().await;
    let good = o.mint_machine("desk", None);
    let other =
        o.db.tx_now(|tx| dat_org::rules::create_org(tx, "globex", "boss", o.clock.now()))
            .unwrap();
    let bad = {
        let boss =
            o.db.tx_now(|tx| dat_org::rules::authenticate(tx, &other.token, o.clock.now()))
                .unwrap();
        o.db.tx_now(|tx| {
            dat_org::rules::mint(
                tx,
                &boss,
                &dat_org::wire::MintRequest {
                    handle: "machine-x".into(),
                    kind: dat_org::wire::Kind::Machine,
                    admin: false,
                    expires_at: None,
                },
                o.clock.now(),
            )
        })
        .unwrap()
    };
    o.db.tx_now(|tx| {
        Ok(tx.execute(
            "UPDATE orgs SET quotas = json_set(quotas, '$.room_rate', 0) WHERE id = ?1",
            [&other.org_id],
        )?)
    })
    .unwrap();
    let d = tempfile::tempdir().unwrap();
    let (addr, _t, _j) = hosted_by(&o, d.path()).await;
    let mut refused = owner_with(addr, 1, &bad.token).await;
    assert_eq!(closed(&mut refused).await, Some(4411));
    let mut ok = owner_with(addr, 2, &good.token).await;
    assert!(matches!(next_msg(&mut ok).await, Message::Ping(_)));
    let text = std::fs::read_to_string(d.path().join("relay-state/admission.json")).unwrap();
    assert!(
        !text.contains(&dat_org::token::hash(&bad.token)),
        "the dropped entry isn't persisted"
    );
    assert!(text.contains(&dat_org::token::hash(&good.token)));
}

#[test]
fn a_persisted_snapshot_with_a_zero_quota_is_filtered_on_load() {
    // admission.json written by hand with two entries, one with room_burst = 0: after load_state, loaded() holds
    // only the valid one, and admit() of the other's token is 4411.
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("admission.json");
    let clock = TestClock::new(T0);
    let mut bad = entry(2, "o1", None);
    bad.quotas.room_burst = 0;
    let f = dat_relay::hosted::StateFile {
        relay_id: "r".into(),
        fetched_at: Some(T0),
        snapshot: Some(snap(vec![entry(1, "o1", None), bad])),
        usage: None,
        unsent: vec![],
        acked: vec![],
    };
    write_state(&p, &f);
    let t = tokens(&clock);
    dat_relay::hosted::load_state(&t, &p).unwrap();
    assert_eq!(t.loaded().unwrap().0.tokens.len(), 1);
    assert_eq!(t.admit(Some(&bearer(&tok(2)))).unwrap_err().code, 4411);
    assert!(t.admit(Some(&bearer(&tok(1)))).is_ok());
}

#[test]
fn a_persisted_future_fetch_time_does_not_extend_the_window() {
    // An edited file (or a clock rolled back) claiming a fetch in the future admits nobody.
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("admission.json");
    let clock = TestClock::new(T0);
    for at in [T0 + 3600, i64::MAX, i64::MIN] {
        write_state(
            &p,
            &dat_relay::hosted::StateFile {
                relay_id: "r".into(),
                fetched_at: Some(at),
                snapshot: Some(snap(vec![entry(1, "o1", None)])),
                usage: None,
                unsent: vec![],
                acked: vec![],
            },
        );
        let t = tokens(&clock);
        dat_relay::hosted::load_state(&t, &p).unwrap();
        assert_eq!(
            t.admit(Some(&bearer(&tok(1)))).unwrap_err().code,
            4412,
            "{at}"
        );
    }
}

#[test]
fn hostile_state_files_never_panic_and_admit_nobody() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("admission.json");
    let clock = TestClock::new(T0);
    for text in [
        "",
        "null",
        "[]",
        r#"{"relay_id":"r"}"#,
        r#"{"relay_id":"r","fetched_at":1900000000}"#,
        r#"{"relay_id":"r","fetched_at":null,"snapshot":{"issued_at":0,"tokens":[]}}"#,
        r#"{"relay_id":"r","fetched_at":1e400,"snapshot":null}"#,
        r#"{"relay_id":5,"fetched_at":1900000000,"snapshot":null}"#,
    ] {
        std::fs::write(&p, text).unwrap();
        let t = tokens(&clock);
        dat_relay::hosted::load_state(&t, &p).unwrap();
        assert_eq!(
            t.admit(Some(&bearer(&tok(1)))).unwrap_err().code,
            4412,
            "{text}"
        );
        for e in std::fs::read_dir(d.path()).unwrap() {
            std::fs::remove_file(e.unwrap().path()).unwrap();
        }
    }
}

#[test]
fn a_persisted_relay_id_that_is_not_one_is_replaced() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("admission.json");
    let clock = TestClock::new(T0);
    write_state(
        &p,
        &dat_relay::hosted::StateFile {
            relay_id: "../../etc/passwd".into(),
            ..Default::default()
        },
    );
    let t = tokens(&clock);
    dat_relay::hosted::load_state(&t, &p).unwrap();
    dat_relay::hosted::save_state(&t, &p).unwrap();
    let id = read_state(&p).relay_id;
    assert_eq!(id.len(), 22, "{id}");
    assert!(id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
}

#[test]
fn a_broken_state_file_is_set_aside() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("admission.json");
    std::fs::write(&p, "{not json").unwrap();
    let t = Tokens::new(dat_relay::system_clock());
    dat_relay::hosted::load_state(&t, &p).unwrap();
    assert!(t.loaded().is_none());
    assert!(std::fs::read_dir(d.path()).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("admission.json.broken-")));
}

/// Quotas from the owner token's snapshot entry (spec §7.3, plan decisions 3, 6-8).
mod quota {
    use super::*;
    use tokio_tungstenite::tungstenite::Message;

    /// `e` with its quotas changed by `f`.
    fn quotas(mut e: AdmissionToken, f: impl FnOnce(&mut RelayQuotas)) -> AdmissionToken {
        f(&mut e.quotas);
        e
    }

    async fn hosted_with(t: Tokens, f: impl FnOnce(&mut Limits)) -> std::net::SocketAddr {
        let mut l = Limits {
            admission: Admission::Tokens(t),
            ..limits()
        };
        f(&mut l);
        start(l).await.0
    }

    fn installed(es: Vec<AdmissionToken>) -> Tokens {
        let t = tokens(&TestClock::new(T0));
        t.install(snap(es), T0);
        t
    }

    /// The close code and reason the server ends the socket with.
    async fn closed_why(ws: &mut Client) -> Option<(u16, String)> {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(5), futures_util::StreamExt::next(ws))
                .await
                .expect("socket neither closed nor sent anything");
            match m {
                Some(Ok(Message::Close(f))) => {
                    return f.map(|f| (u16::from(f.code), f.reason.to_string()))
                }
                Some(Ok(_)) => continue,
                _ => return None,
            }
        }
    }

    /// An owner socket on `path` for secret `n`, bearer `t`, from forwarded IP `ip` if any.
    async fn owner_at(
        addr: std::net::SocketAddr,
        path: &str,
        n: u8,
        t: &str,
        ip: Option<&str>,
    ) -> Client {
        let (s, b) = (secret(n), bearer(t));
        let mut h = vec![
            ("x-dat-relay-secret", s.as_str()),
            ("authorization", b.as_str()),
        ];
        if let Some(ip) = ip {
            h.push(("x-forwarded-for", ip));
        }
        dial_with(addr, path, &h).await
    }

    /// A registered control socket.
    async fn registered(addr: std::net::SocketAddr, n: u8, t: &str, ip: Option<&str>) -> Client {
        let mut ws = owner_at(addr, "/v1/room", n, t, ip).await;
        assert!(
            matches!(next_msg(&mut ws).await, Message::Ping(_)),
            "room {n} registered"
        );
        ws
    }

    async fn dialer(addr: std::net::SocketAddr, n: u8, ip: Option<&str>) -> Client {
        let path = format!("/v1/dial/{}", room(n));
        match ip {
            Some(ip) => dial_with(addr, &path, &[("x-forwarded-for", ip)]).await,
            None => dial(addr, &path).await,
        }
    }

    /// A dialer for room `n` spliced to the owner's data socket; a message has passed.
    async fn spliced(
        addr: std::net::SocketAddr,
        ctl: &mut Client,
        n: u8,
        t: &str,
        ips: (Option<&str>, Option<&str>),
    ) -> (Client, Client) {
        let mut phone = dialer(addr, n, ips.0).await;
        let id = incoming(ctl).await;
        let mut data = owner_at(addr, &format!("/v1/room/{id}"), n, t, ips.1).await;
        phone.send(Message::Binary(vec![n].into())).await.unwrap();
        assert_eq!(next_data(&mut data).await, Message::Binary(vec![n].into()));
        (phone, data)
    }

    #[tokio::test]
    async fn a_third_room_of_one_token_is_4402_but_a_takeover_is_not() {
        let addr = hosted_with(installed(vec![entry(1, "o1", None)]), |_| {}).await;
        let mut first = registered(addr, 1, &tok(1), None).await;
        let _two = registered(addr, 2, &tok(1), None).await;
        let mut three = owner_at(addr, "/v1/room", 3, &tok(1), None).await;
        assert_eq!(
            closed_why(&mut three).await,
            Some((4402, "quota: rooms per token".into()))
        );
        let _again = registered(addr, 1, &tok(1), None).await;
        assert_eq!(closed_in(&mut first, CLOSE_WAIT).await, Some(4409));
    }

    /// A room whose control socket ended still counts while its pairs live: a token can't
    /// cycle rooms to get a fresh bucket for each (what it moves stays within
    /// `rooms_per_token` × the room rate).
    #[tokio::test]
    async fn a_room_with_live_pairs_counts_after_its_control_socket_ends() {
        let one = |e| {
            quotas(e, |q| {
                q.rooms_per_token = 1;
                q.rooms_per_org = 1;
            })
        };
        let addr = hosted_with(
            installed(vec![one(entry(1, "o1", None)), one(entry(2, "o1", None))]),
            |_| {},
        )
        .await;
        let mut ctl = registered(addr, 1, &tok(1), None).await;
        let (mut phone, mut data) = spliced(addr, &mut ctl, 1, &tok(1), (None, None)).await;
        ctl.close(None).await.unwrap();
        assert_eq!(closed(&mut ctl).await, None);
        // The orphaned pair still holds room 1: a second room is over both quotas.
        let mut two = owner_at(addr, "/v1/room", 2, &tok(1), None).await;
        assert_eq!(
            closed_why(&mut two).await,
            Some((4402, "quota: rooms per token".into()))
        );
        let mut other = owner_at(addr, "/v1/room", 3, &tok(2), None).await;
        assert_eq!(
            closed_why(&mut other).await,
            Some((4402, "quota: rooms per org".into()))
        );
        // The pair still carries; once it ends, the token may hold another room.
        phone.send(Message::Binary(vec![7].into())).await.unwrap();
        assert_eq!(next_data(&mut data).await, Message::Binary(vec![7].into()));
        phone.close(None).await.unwrap();
        assert_eq!(closed(&mut data).await, Some(1000));
        let mut again = None;
        for _ in 0..50 {
            let mut ws = owner_at(addr, "/v1/room", 2, &tok(1), None).await;
            match next_msg(&mut ws).await {
                Message::Ping(_) => {
                    again = Some(ws);
                    break;
                }
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        assert!(again.is_some(), "room 2 registers once room 1's pair ended");
        // The same room may still come back while its pairs live (a reconnect).
        let mut ctl = registered(addr, 2, &tok(1), None).await;
        let _pair = spliced(addr, &mut ctl, 2, &tok(1), (None, None)).await;
        drop(ctl);
        let _back = registered(addr, 2, &tok(1), None).await;
    }

    /// A re-registration applies the token's current rate to the room's bucket, even while a
    /// pair from before keeps the room's state alive.
    #[tokio::test]
    async fn a_re_registered_room_takes_its_tokens_new_rate() {
        let t = installed(vec![entry(1, "o1", None)]);
        let addr = hosted_with(t.clone(), |_| {}).await;
        let mut ctl = registered(addr, 1, &tok(1), None).await;
        let _old = spliced(addr, &mut ctl, 1, &tok(1), (None, None)).await;
        ctl.close(None).await.unwrap();
        assert_eq!(closed(&mut ctl).await, None);
        let slow = quotas(entry(1, "o1", None), |q| {
            q.room_rate = 512;
            q.room_burst = 512;
        });
        t.install(snap(vec![slow]), T0);
        let mut ctl = registered(addr, 1, &tok(1), None).await;
        let (phone, mut data) = spliced(addr, &mut ctl, 1, &tok(1), (None, None)).await;
        // The burst is 512 B now: of three more 512 B messages, the last two wait 1 s each.
        let (_phone, took) = carry(phone, &mut data, 3, 512).await;
        assert!(took >= Duration::from_millis(1800), "{took:?}");
    }

    #[tokio::test]
    async fn rooms_per_org_counts_every_token_of_the_org() {
        let org = |e| quotas(e, |q| q.rooms_per_org = 2);
        let addr = hosted_with(
            installed(vec![
                org(entry(1, "o1", None)),
                org(entry(2, "o1", None)),
                org(entry(3, "o2", None)),
            ]),
            |_| {},
        )
        .await;
        let _one = registered(addr, 1, &tok(1), None).await;
        let _two = registered(addr, 2, &tok(2), None).await;
        let mut three = owner_at(addr, "/v1/room", 3, &tok(1), None).await;
        assert_eq!(
            closed_why(&mut three).await,
            Some((4402, "quota: rooms per org".into()))
        );
        let _four = registered(addr, 4, &tok(3), None).await;
    }

    #[tokio::test]
    async fn splices_per_room_count_pending_and_spliced() {
        // A generous dial rate: every retry below must meet the splice cap, not the rate.
        let e = quotas(entry(1, "o1", None), |q| {
            q.splices_per_room = 2;
            q.dials_per_ip_per_min = 1000;
        });
        let addr = hosted_with(installed(vec![e]), |_| {}).await;
        let mut ctl = registered(addr, 1, &tok(1), None).await;
        let (mut p1, mut d1) = spliced(addr, &mut ctl, 1, &tok(1), (None, None)).await;
        let _pair2 = spliced(addr, &mut ctl, 1, &tok(1), (None, None)).await;
        let mut third = dialer(addr, 1, None).await;
        assert_eq!(closed(&mut third).await, Some(4429));
        // One pair closes; once its dialer task ends the room takes a dialer again.
        p1.close(None).await.unwrap();
        assert_eq!(closed(&mut d1).await, Some(1000));
        assert_eq!(closed(&mut p1).await, None);
        let mut offered = false;
        for _ in 0..25 {
            let mut d = dialer(addr, 1, None).await;
            match tokio::time::timeout(Duration::from_millis(200), incoming(&mut ctl)).await {
                Ok(_) => {
                    offered = true;
                    break;
                }
                Err(_) => assert_eq!(closed(&mut d).await, Some(4429)),
            }
        }
        assert!(offered, "a dialer is offered after a pair closed");
    }

    #[tokio::test]
    async fn a_dialer_between_handoff_and_splice_is_still_counted() {
        for _ in 0..20 {
            let e = quotas(entry(1, "o1", None), |q| q.splices_per_room = 1);
            let addr = hosted_with(installed(vec![e]), |_| {}).await;
            let mut ctl = registered(addr, 1, &tok(1), None).await;
            let mut a = dialer(addr, 1, None).await;
            let id = incoming(&mut ctl).await;
            // The pending entry goes with this socket; A's task takes the handoff after.
            let mut data = owner_at(addr, &format!("/v1/room/{id}"), 1, &tok(1), None).await;
            let mut b = dialer(addr, 1, None).await;
            assert_eq!(closed(&mut b).await, Some(4429));
            a.send(Message::Binary(vec![1].into())).await.unwrap();
            assert_eq!(next_data(&mut data).await, Message::Binary(vec![1].into()));
        }
    }

    #[tokio::test]
    async fn dials_per_ip_are_rate_limited_per_room() {
        let e = quotas(entry(1, "o1", None), |q| {
            q.dials_per_ip_per_min = 3;
            q.pending_per_ip = 2;
        });
        let addr = hosted_with(installed(vec![e.clone()]), |l| {
            l.trust_forwarded = true;
            l.splice_timeout = Duration::from_millis(300);
        })
        .await;
        let mut ctl = registered(addr, 1, &tok(1), None).await;
        for _ in 0..3 {
            let mut d = dialer(addr, 1, Some("198.51.100.7")).await;
            incoming(&mut ctl).await;
            assert_eq!(closed(&mut d).await, Some(4408), "timed out on its own");
        }
        let mut fourth = dialer(addr, 1, Some("198.51.100.7")).await;
        assert_eq!(closed(&mut fourth).await, Some(4429));
        let _other = dialer(addr, 1, Some("198.51.100.8")).await;
        incoming(&mut ctl).await;

        // Waiting dialers: two from one IP wait, a third is refused.
        let addr = hosted_with(installed(vec![e]), |l| l.trust_forwarded = true).await;
        let mut ctl = registered(addr, 1, &tok(1), None).await;
        let _w1 = dialer(addr, 1, Some("198.51.100.9")).await;
        incoming(&mut ctl).await;
        let _w2 = dialer(addr, 1, Some("198.51.100.9")).await;
        incoming(&mut ctl).await;
        let mut w3 = dialer(addr, 1, Some("198.51.100.9")).await;
        assert_eq!(closed(&mut w3).await, Some(4429));
    }

    #[tokio::test]
    async fn six_connectors_behind_one_ip_get_no_per_ip_refusals() {
        const NAT: &str = "203.0.113.5";
        let addr = hosted_with(
            installed((1..=6).map(|n| entry(n, "o1", None)).collect()),
            |l| {
                l.max_per_ip = 4;
                l.trust_forwarded = true;
            },
        )
        .await;
        let mut ctls = Vec::new();
        for n in 1..=6 {
            ctls.push(registered(addr, n, &tok(n), Some(NAT)).await);
        }
        let mut pairs = Vec::new();
        for (i, ctl) in ctls.iter_mut().enumerate() {
            let n = i as u8 + 1;
            for k in 0..2u8 {
                let ip = format!("198.51.100.{}", 2 * n + k);
                pairs.push(spliced(addr, ctl, n, &tok(n), (Some(&ip), Some(NAT))).await);
            }
        }
        // Dialers still count per IP: four from the NAT wait (one per room), a fifth is refused.
        let mut waiting = Vec::new();
        for n in 1..=4 {
            waiting.push(dialer(addr, n, Some(NAT)).await);
            incoming(&mut ctls[usize::from(n) - 1]).await;
        }
        let mut fifth = dialer(addr, 5, Some(NAT)).await;
        assert_eq!(closed(&mut fifth).await, Some(4429));
    }

    /// A smoke test of the wiring: the cap itself is covered deterministically by
    /// `token_cap_*` and `a_token_slot_is_capped_and_freed_on_drop` in `lib.rs`. A token's
    /// lasting sockets never reach its cap (its room's dialers are capped at
    /// `splices_per_room`, below the cap's `max_pending` share), so this holds the last slot
    /// with a socket the relay is closing: `fourth` must arrive within the 2 s the relay waits
    /// for `third`'s close reply.
    #[tokio::test]
    async fn a_token_over_its_socket_cap_is_4429() {
        let e = quotas(entry(1, "o1", None), |q| {
            q.rooms_per_token = 1;
            q.splices_per_room = 1;
        });
        // 1 × (1 control + 1 pending + 1 splice) = 3 owner sockets.
        let addr = hosted_with(installed(vec![e]), |l| l.max_pending = 1).await;
        let mut ctl = registered(addr, 1, &tok(1), None).await;
        let _pair = spliced(addr, &mut ctl, 1, &tok(1), (None, None)).await;
        // An owner data socket for no connection is admitted (4404) and, unread, holds its
        // slot while the relay waits for its close reply.
        let unknown = "/v1/room/AAAAAAAAAAAAAAAAAAAAAA";
        let mut third = owner_at(addr, unknown, 1, &tok(1), None).await;
        let mut fourth = owner_at(addr, unknown, 1, &tok(1), None).await;
        assert_eq!(closed(&mut fourth).await, Some(4429));
        assert_eq!(closed(&mut third).await, Some(4404));
    }

    #[tokio::test]
    async fn a_reconnected_owner_finds_its_rooms_pairs_still_counted() {
        let addr = hosted_with(installed(vec![entry(1, "o1", None)]), |_| {}).await;
        let mut ctl = registered(addr, 1, &tok(1), None).await;
        let mut pairs = Vec::new();
        for _ in 0..16 {
            pairs.push(spliced(addr, &mut ctl, 1, &tok(1), (None, None)).await);
        }
        // The control socket goes; the pairs live on, and the owner registers again.
        ctl.close(None).await.unwrap();
        assert_eq!(closed(&mut ctl).await, None);
        let _ctl = registered(addr, 1, &tok(1), None).await;
        let mut seventeenth = dialer(addr, 1, None).await;
        assert_eq!(closed(&mut seventeenth).await, Some(4429));
        // The pairs still pass traffic.
        let (p, d) = &mut pairs[0];
        p.send(Message::Binary(vec![9].into())).await.unwrap();
        assert_eq!(next_data(d).await, Message::Binary(vec![9].into()));
    }
}
