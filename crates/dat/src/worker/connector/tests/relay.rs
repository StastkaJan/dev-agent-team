use super::*;

#[test]
fn relay_close_codes_are_named_with_their_fix() {
    let d = tempfile::tempdir().unwrap();
    let closed = |code: u16, reason: &str| Event::Closed { code, reason: reason.into(), registered: false };
    let e = closed(dat_relay::CLOSE_TOKEN, "token invalid, expired or revoked");
    RelayState::default().on(d.path(), &e);
    let r = &state_of(d.path())["relay"];
    assert_eq!((r["event"].as_str(), r["code"].as_u64()), (Some("closed 4411 token invalid, expired or revoked"), Some(4411)));
    assert!(r["at"].is_i64(), "{r}");
    let line = relay_line(&e);
    assert!(line.contains("relay token --token-file") && line.contains("5 min") && line.contains("15 s"), "{line}");
    let line = relay_line(&closed(dat_relay::CLOSE_ADMISSION, "admission unavailable"));
    assert!(line.contains("org service is unreachable") && line.contains("60 s"), "{line}");
    let line = relay_line(&closed(dat_relay::CLOSE_QUOTA, "quota: rooms per token"));
    assert!(line.contains("quota") && line.contains("rooms per token") && line.contains("30 s"), "{line}");
    // Events without a close carry no code.
    RelayState::default().on(d.path(), &Event::Connected);
    assert!(state_of(d.path())["relay"].get("code").is_none());
}

#[test]
fn a_hostile_close_reason_is_cleaned() {
    let d = tempfile::tempdir().unwrap();
    let reason = format!("quota: \x1b[31mred\n{}", "x".repeat(200));
    let e = Event::Closed { code: dat_relay::CLOSE_QUOTA, reason, registered: true };
    let line = relay_line(&e);
    assert!(!line.chars().any(char::is_control), "{line:?}");
    RelayState::default().on(d.path(), &e);
    let event = state_of(d.path())["relay"]["event"].as_str().unwrap().to_string();
    assert!(!event.chars().any(char::is_control), "{event:?}");
    let cleaned = event.strip_prefix("closed 4402 ").unwrap();
    assert!(cleaned.chars().count() <= 81 && cleaned.starts_with("quota: "), "{cleaned:?}");
    // Any other code's reason too.
    let line = relay_line(&Event::Closed { code: 4000, reason: "\x1b]0;title\x07".into(), registered: false });
    assert!(!line.chars().any(char::is_control), "{line:?}");
}

/// A hosted relay with a fresh, empty snapshot: every token is unknown, so 4411 (never 4412).
#[tokio::test]
async fn a_connector_with_a_refused_token_records_4411() {
    const T0: i64 = 1_900_000_000;
    let clock = dat_org::clock::TestClock::new(T0);
    let t = dat_relay::Tokens::with_timing(clock.clock(), Duration::from_secs(600), Duration::from_millis(20));
    t.install(dat_org::wire::Snapshot { issued_at: T0, tokens: vec![] }, T0);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let relay = tokio::spawn(dat_relay::run(vec![l], dat_relay::Limits { admission: dat_relay::Admission::Tokens(t), ..Default::default() }));
    let root = tempfile::tempdir().unwrap();
    let tf = dat_org::wire::TokenFile { token: dat_org::token::new_token("oaaaaaaaaaaaa"), id: Some("tabcdefghijkl".into()),
                                        org_id: None, handle: Some("machine-desk".into()), expires_at: None };
    cli::relay_init(root.path(), &format!("ws://{addr}"), false, Some(&tf)).unwrap();
    let daemon = crate::worker::daemon::spawn(root.path(), "w", Arc::new(crate::worker::testing::FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
    let r = root.path().to_path_buf();
    let connector = tokio::spawn(async move { serve_with(&r, Listen::Bound(vec![]), crate::worker::testing::FAST, None, None, None).await });
    let code = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let code = std::fs::read(files::dir(root.path()).join(STATE)).ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["relay"]["code"].as_u64());
            if let Some(c) = code {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("a relay close within 5 s");
    assert_eq!(code, u64::from(dat_relay::CLOSE_TOKEN));
    connector.abort();
    relay.abort();
    daemon.kill();
}

/// A token just stored (`relay token`, `relay init --token-file`) that the relay doesn't know yet: its 4411 is
/// retried at `token_fresh_retry`, so the room is up soon after the relay learns the token; a token stored
/// long ago keeps `token_retry`'s pace.
#[tokio::test]
async fn a_4411_soon_after_the_token_was_set_is_retried_soon() {
    for (age, fresh) in [(0, true), (TOKEN_FRESH_FOR.as_secs() as i64 + 5, false)] {
        const T0: i64 = 1_900_000_000;
        let clock = dat_org::clock::TestClock::new(T0);
        let t = dat_relay::Tokens::with_timing(clock.clock(), Duration::from_secs(600), Duration::from_millis(20));
        t.install(dat_org::wire::Snapshot { issued_at: T0, tokens: vec![] }, T0);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let relay = tokio::spawn(dat_relay::run(vec![l], dat_relay::Limits { admission: dat_relay::Admission::Tokens(t.clone()), ..Default::default() }));
        let root = tempfile::tempdir().unwrap();
        let tf = dat_org::wire::TokenFile { token: dat_org::token::new_token("oaaaaaaaaaaaa"), id: Some("tabcdefghijkl".into()),
                                            org_id: None, handle: Some("machine-desk".into()), expires_at: None };
        cli::relay_init(root.path(), &format!("ws://{addr}"), false, Some(&tf)).unwrap();
        let mut cfg = files::relay(root.path()).unwrap().unwrap();
        cfg.token_set_at = cfg.token_set_at.map(|at| at - age);
        files::write_relay(root.path(), &cfg).unwrap();
        let daemon = crate::worker::daemon::spawn(root.path(), "w", Arc::new(crate::worker::testing::FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let r = root.path().to_path_buf();
        let tuning = Tuning { token_retry: Duration::from_secs(30), ..crate::worker::testing::FAST };
        let connector = tokio::spawn(async move { serve_with(&r, Listen::Bound(vec![]), tuning, None, None, None).await });
        let event = |root: &Path| std::fs::read(files::dir(root).join(STATE)).ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["relay"]["event"].as_str().map(String::from));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !event(root.path()).is_some_and(|e| e.starts_with("closed 4411")) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("a 4411 within 5 s");
        // The relay learns the token.
        let entry = dat_org::wire::AdmissionToken { hash: dat_org::token::hash(&tf.token), id: "tabcdefghijkl".into(), org: "oaaaaaaaaaaaa".into(),
                                                    quotas: dat_org::wire::RelayQuotas::default(), expires_at: None };
        t.install(dat_org::wire::Snapshot { issued_at: T0, tokens: vec![entry] }, T0);
        let connected = tokio::time::timeout(Duration::from_secs(2), async {
            while event(root.path()).as_deref() != Some("connected") {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.is_ok();
        assert_eq!(connected, fresh, "token set {age} s ago");
        connector.abort();
        relay.abort();
        daemon.kill();
    }
}

#[test]
fn the_token_fresh_window_ends_two_minutes_after_it_was_set() {
    let now = std::time::Instant::now();
    assert_eq!(token_fresh_until(None, 1000, now), None);
    assert_eq!(token_fresh_until(Some(1000), 1000, now), Some(now + TOKEN_FRESH_FOR));
    assert_eq!(token_fresh_until(Some(1000), 1030, now), Some(now + TOKEN_FRESH_FOR - Duration::from_secs(30)));
    assert_eq!(token_fresh_until(Some(1000), 1120, now), None);
    // A time in the future (a clock set back since) counts as just set, never longer.
    assert_eq!(token_fresh_until(Some(5000), 1000, now), Some(now + TOKEN_FRESH_FOR));
}

#[test]
fn the_start_log_names_the_tokens_last_valid_day() {
    let at = dat_org::day::day_start("2026-11-21").unwrap();
    assert!(relay_token_log(Some("t1"), at, at - 5).contains("relay token t1 valid through 2026-11-20:"));
    assert!(relay_token_log(Some("t1"), at, at).contains("relay token t1 expired after 2026-11-20:"));
}

#[test]
fn relay_token_note_warns_within_14_days() {
    let now = 1_900_000_000;
    assert_eq!(relay_token_note(Some("t1"), None, now), None);
    assert_eq!(relay_token_note(Some("t1"), Some(now + 15 * 86_400), now), None);
    assert_eq!(relay_token_note(Some("t1"), Some(now + 3 * 86_400), now), Some(json!({"id": "t1", "expires_at": now + 3 * 86_400})));
    assert_eq!(relay_token_note(None, Some(now - 1), now), Some(json!({"id": null, "expires_at": now - 1})));
    assert!(relay_token_note(Some("t1"), Some(now + RELAY_TOKEN_WARN), now).is_some(), "14 days exactly");
}
