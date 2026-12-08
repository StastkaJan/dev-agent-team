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
