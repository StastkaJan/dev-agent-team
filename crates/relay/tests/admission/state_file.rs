use super::*;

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
