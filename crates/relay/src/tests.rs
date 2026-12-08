use super::*;

#[test]
fn a_rooms_file_has_one_room_per_line_and_comments() {
    let (a, b) = ("A".repeat(22), "b-_".repeat(7) + "c");
    let text = format!("# my hosts\n{a}\n\n  {b}  # laptop\n#{a}x\n");
    assert_eq!(parse_rooms(&text).unwrap(), vec![a.clone(), b]);
    assert_eq!(parse_rooms("").unwrap(), Vec::<String>::new());
    let e = parse_rooms(&format!("{a}\nshort\n"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("line 2"), "{e}");
    // A secret (43 chars) is not a room: refuse it rather than take it.
    assert!(parse_rooms(&B64.encode([1u8; 32])).is_err());
}

#[test]
fn forwarded_ip_takes_the_last_entry() {
    assert_eq!(
        forwarded_ip("203.0.113.9"),
        Some("203.0.113.9".parse().unwrap())
    );
    assert_eq!(
        forwarded_ip("1.2.3.4, 5.6.7.8 ,  203.0.113.9 "),
        Some("203.0.113.9".parse().unwrap())
    );
    assert_eq!(
        forwarded_ip("2001:db8::1"),
        Some("2001:db8::1".parse().unwrap())
    );
    assert_eq!(forwarded_ip(""), None);
    assert_eq!(forwarded_ip("1.2.3.4, junk"), None);
    assert_eq!(forwarded_ip("junk"), None);
    assert_eq!(forwarded_ip("1.2.3.4,"), None);
}

#[test]
fn ip_key_groups_ipv6_by_64_and_unmaps_ipv4() {
    let k = |s: &str| ip_key(s.parse().unwrap());
    assert_eq!(k("192.0.2.1"), k("::ffff:192.0.2.1"));
    assert_ne!(k("192.0.2.1"), k("192.0.2.2"));
    assert_eq!(k("2001:db8:1:2::1"), k("2001:db8:1:2:ffff:ffff:ffff:ffff"));
    assert_ne!(k("2001:db8:1:2::1"), k("2001:db8:1:3::1"));
    assert_eq!(
        k("2001:db8:1:2::1"),
        "2001:db8:1:2::".parse::<IpAddr>().unwrap()
    );
}

#[test]
fn routes_derive_the_room_from_the_secret_header() {
    let secret = B64.encode([7u8; 32]);
    let room = room_of_secret(&secret).unwrap();
    assert_eq!(room.len(), 22);
    let s = Some(secret.as_str());
    assert!(matches!(route("/v1/host", s), Some(Route::Control(r)) if r == room));
    assert!(matches!(
        route("/v1/phone/".to_owned().as_str(), None),
        Some(Route::BadId)
    ));
    assert!(
        matches!(route(&format!("/v1/phone/{room}"), None), Some(Route::Phone(r)) if r == room)
    );
    assert!(
        matches!(route(&format!("/v1/host/{room}"), s), Some(Route::Data(r, _)) if r == room_of_secret(&secret).unwrap())
    );
    // No header, a room instead of a secret, or junk: bad.
    assert!(matches!(route("/v1/host", None), Some(Route::BadId)));
    assert!(matches!(
        route("/v1/host", Some(room.as_str())),
        Some(Route::BadId)
    ));
    assert!(matches!(route("/v1/host/abc", None), Some(Route::BadId)));
    assert!(route("/v2/host", s).is_none());
    assert!(room_of_secret(&"A".repeat(44)).is_none());

    // The role-neutral aliases reach the same routes.
    let id = "AAAAAAAAAAAAAAAAAAAAAA";
    assert!(matches!(route("/v1/room", s), Some(Route::Control(r)) if r == room));
    assert!(
        matches!(route(&format!("/v1/room/{id}"), s), Some(Route::Data(r, i)) if r == room && i == id)
    );
    assert!(
        matches!(route(&format!("/v1/dial/{room}"), None), Some(Route::Phone(r)) if r == room)
    );
    assert!(matches!(route("/v1/room", None), Some(Route::BadId)));
    assert!(matches!(route("/v1/dial/x", None), Some(Route::BadId)));
}

#[test]
fn a_token_slot_is_capped_and_freed_on_drop() {
    let state = Arc::new(State::new(Limits::default()));
    let a = state.token_slot("t1", 2).unwrap();
    let _b = state.token_slot("t1", 2).unwrap();
    assert!(state.token_slot("t1", 2).is_none(), "at the cap");
    let _other = state.token_slot("t2", 2).unwrap();
    drop(a);
    let _c = state.token_slot("t1", 2).unwrap();
    assert!(state.token_slot("t1", 2).is_none());
    assert!(state.token_slot("t3", 0).is_none());
    assert!(!locked(&state.tokens_open).contains_key("t3"));
}

#[test]
fn token_cap_counts_every_socket_a_tokens_rooms_may_need() {
    let pass = |rooms: u32, splices: u32| Pass {
        hash: String::new(),
        id: "taaaaaaaaaaab".into(),
        org: "oaaaaaaaaaaab".into(),
        quotas: dat_org::wire::RelayQuotas {
            rooms_per_token: rooms,
            splices_per_room: splices,
            ..Default::default()
        },
        expires_at: None,
    };
    // Per room: its control socket, `max_pending` waiting, its spliced pairs.
    assert_eq!(token_cap(&pass(1, 1), 1), 3);
    assert_eq!(token_cap(&pass(2, 16), 8), 50);
    assert_eq!(token_cap(&pass(u32::MAX, u32::MAX), usize::MAX), usize::MAX);
    // At the cap, the next socket of that token finds no slot; another token still does.
    let state = Arc::new(State::new(Limits::default()));
    let p = pass(1, 1);
    let cap = token_cap(&p, 1);
    let held: Vec<_> = (0..cap)
        .map(|_| state.token_slot(&p.id, cap).unwrap())
        .collect();
    assert!(state.token_slot(&p.id, cap).is_none());
    assert!(state.token_slot("taaaaaaaaaaac", cap).is_some());
    drop(held);
    assert!(state.token_slot(&p.id, cap).is_some());
}

#[test]
fn per_room_lives_while_held_and_is_shared() {
    let state = State::new(Limits::default());
    let a = state.per_room("r", None);
    let slot = SpliceSlot::new(&a);
    drop(a);
    // A dialer still holds it: the room's next registration finds its reservation.
    let b = state.per_room("r", None);
    assert_eq!(b.reserved.load(Ordering::Relaxed), 1);
    drop(slot);
    assert_eq!(b.reserved.load(Ordering::Relaxed), 0);
    drop(b);
    assert!(
        locked(&state.per_room).is_empty(),
        "dropped with its last holder"
    );
    assert_eq!(
        state.per_room("r", None).reserved.load(Ordering::Relaxed),
        0
    );
}

#[test]
fn buffered_handoff_is_taken_after_close() {
    let (tx, mut rx) = oneshot::channel::<u8>();
    tx.send(7).unwrap();
    rx.close();
    assert_eq!(take_buffered(&mut rx), Some(7));
    let (_tx, mut rx) = oneshot::channel::<u8>();
    rx.close();
    assert_eq!(take_buffered(&mut rx), None);
}
