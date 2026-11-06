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

fn entry(n: u8, org: &str, expires_at: Option<i64>) -> AdmissionToken {
    AdmissionToken {
        hash: token::hash(&tok(n)),
        id: format!("t{n:012}"),
        org: org.into(),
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
    let t = Tokens::with_timing(
        o.clock.clock(),
        Duration::from_secs(600),
        Duration::from_millis(20),
    );
    let cfg = TokensConfig {
        admission_url: format!("{}{}", o.url, dat_org::wire::ADMISSION_PATH),
        key: o.relay_key.clone(),
        state_file: state.join("relay-state/admission.json"),
        every: Duration::from_millis(100),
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
    assert!(matches!(next_msg(&mut ctl).await, Message::Ping(_)));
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
    let (addr, _t, _j) = hosted_by(&o, d.path()).await;
    let mut ctl = owner_with(addr, 1, &m.token).await;
    next_msg(&mut ctl).await;
    o.revoke(&m.id, false);
    assert_eq!(
        closed_in(&mut ctl, Duration::from_secs(3)).await,
        Some(4411)
    );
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
