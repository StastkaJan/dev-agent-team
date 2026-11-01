//! The phone core against an in-process host (desktop only: the host side isn't built for Android).
#![cfg(not(target_os = "android"))]

use dat_api::testing::TestHost;
use dat_app_lib::phone_core::{PhoneCore, PhoneStatus};
use dat_remote::server::{remote_dir, store, Server};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

async fn start(t: &TestHost) -> (String, Vec<u8>) {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
    let s = Server::bind(host, &["127.0.0.1:0".to_string()]).await.unwrap().poll_every(Duration::from_millis(100));
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());
    (addr, key)
}

fn code_with(t: &TestHost, addr: &str, key: &[u8], ttl: i64) -> String {
    store::open_pairing(&remote_dir(&t.host.root), addr, key, dat_api::now(), ttl).unwrap().encode()
}

async fn state(core: &PhoneCore, want: &str) -> PhoneStatus {
    let mut st = core.status();
    let got = tokio::time::timeout(Duration::from_secs(10), st.wait_for(|s| s.state == want)).await;
    match got {
        Ok(r) => r.unwrap().clone(),
        Err(_) => panic!("never {want}: {:?}", core.status().borrow()),
    }
}

#[tokio::test]
async fn pairs_saves_the_host_and_calls_it() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    assert_eq!(core.status().borrow().state, "unpaired");
    assert_eq!(core.call("inbox", json!({})).await.unwrap_err(), "not paired");
    let mut ev = core.events();
    let st = core.pair(&code_with(&t, &addr, &key, 600), "pixel").await.unwrap();
    assert_eq!(st.host_name.as_deref(), Some(dat_remote::server::host_name().as_str()));
    let st = state(&core, "connected").await;
    assert_eq!(st.detail, None);
    assert_eq!(core.call("inbox", json!({})).await.unwrap(), json!([]));
    let e = tokio::time::timeout(Duration::from_secs(5), ev.recv()).await.unwrap().unwrap();
    assert_eq!(e, ("inbox-changed".to_string(), Value::Null));

    let p = dir.path().join("host.json");
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
    let saved: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    assert_eq!(saved["addr"], json!(addr));
    assert_eq!(saved["device_name"], json!("pixel"));
    assert_eq!(saved["host_name"], json!(dat_remote::server::host_name()));
    use base64::Engine;
    assert_eq!(saved["host_pubkey"], json!(base64::engine::general_purpose::STANDARD.encode(&key)));
    assert_eq!(std::fs::metadata(dir.path().join("phone.key")).unwrap().permissions().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn reopening_reconnects_without_pairing() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    {
        let core = PhoneCore::open(dir.path()).unwrap();
        core.pair(&code_with(&t, &addr, &key, 600), "pixel").await.unwrap();
        state(&core, "connected").await;
    }
    let core = PhoneCore::open(dir.path()).unwrap();
    state(&core, "connected").await;
    assert_eq!(core.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn bad_and_expired_codes_leave_it_unpaired() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    assert_eq!(core.pair("hello", "pixel").await.unwrap_err(), "not a dat pairing code");
    let err = core.pair(&code_with(&t, &addr, &key, -3600), "pixel").await.unwrap_err();
    assert_eq!(err, "this pairing code has expired or was already used");
    assert_eq!(core.status().borrow().state, "unpaired");
    assert!(!dir.path().join("host.json").exists());
}

#[tokio::test]
async fn forgetting_unpairs_but_keeps_the_key() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    core.pair(&code_with(&t, &addr, &key, 600), "pixel").await.unwrap();
    state(&core, "connected").await;
    core.forget().await.unwrap();
    assert_eq!(core.status().borrow().state, "unpaired");
    assert!(!dir.path().join("host.json").exists());
    assert!(dir.path().join("phone.key").exists());
    assert_eq!(core.call("inbox", json!({})).await.unwrap_err(), "not paired");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(core.status().borrow().state, "unpaired", "a late status of the old link must not show");
    core.forget().await.unwrap();
}

#[tokio::test]
async fn a_revoked_phone_is_refused() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    core.pair(&code_with(&t, &addr, &key, 600), "pixel").await.unwrap();
    state(&core, "connected").await;
    assert!(store::remove_device(&remote_dir(&t.host.root), "pixel").unwrap());
    // The live link may outlive the revocation; a kick drops it and the reconnect is turned away.
    let seen = tokio::time::timeout(Duration::from_secs(15), async {
        let mut st = core.status();
        loop {
            core.kick();
            let s = st.borrow_and_update().clone();
            if s.state == "refused" {
                return s;
            }
            let _ = tokio::time::timeout(Duration::from_millis(200), st.changed()).await;
        }
    })
    .await;
    match seen {
        Ok(s) => assert_eq!(s.detail.as_deref(), Some("unknown device")),
        Err(_) => panic!("never refused: {:?}", core.status().borrow()),
    }
}

#[tokio::test]
async fn unreadable_saved_state_starts_unpaired() {
    for body in [
        "not json",
        r#"{"addr":"127.0.0.1:1","host_pubkey":"!!","host_name":"h","device_name":"d"}"#,
        // Good base64, but 16 bytes: not a host key.
        r#"{"addr":"127.0.0.1:1","host_pubkey":"AAAAAAAAAAAAAAAAAAAAAA==","host_name":"h","device_name":"d"}"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("host.json"), body).unwrap();
        let core = PhoneCore::open(dir.path()).unwrap();
        let st = core.status().borrow().clone();
        assert_eq!(st.state, "unpaired");
        assert_eq!(st.detail.as_deref(), Some("the saved host was unreadable; pair again"));
        assert!(!dir.path().join("host.json").exists());
        assert_eq!(std::fs::read_to_string(dir.path().join("host.json.bad")).unwrap(), body);
        assert_eq!(core.call("inbox", json!({})).await.unwrap_err(), "not paired");
    }
}

#[tokio::test]
async fn inbox_changed_comes_once_per_connected_and_to_late_subscribers() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    let mut ev = core.subscribe_events();
    assert!(tokio::time::timeout(Duration::from_millis(200), ev.recv()).await.is_err(), "nothing while unpaired");
    core.pair(&code_with(&t, &addr, &key, 600), "pixel").await.unwrap();
    let e = tokio::time::timeout(Duration::from_secs(5), ev.recv()).await.unwrap().unwrap();
    assert_eq!(e.0, "inbox-changed");
    assert_eq!(core.status().borrow().state, "connected", "not sent before Connected");
    assert!(tokio::time::timeout(Duration::from_millis(500), ev.recv()).await.is_err(), "exactly once");
    let mut late = core.subscribe_events();
    let e = tokio::time::timeout(Duration::from_secs(1), late.recv()).await.unwrap().unwrap();
    assert_eq!(e, ("inbox-changed".to_string(), Value::Null));
    assert!(tokio::time::timeout(Duration::from_millis(300), late.recv()).await.is_err());
}

#[tokio::test]
async fn pairing_again_does_not_duplicate_host_events() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    core.pair(&code_with(&t, &addr, &key, 600), "pixel").await.unwrap();
    state(&core, "connected").await;
    core.forget().await.unwrap();
    core.pair(&code_with(&t, &addr, &key, 600), "pixel2").await.unwrap();
    state(&core, "connected").await;
    let mut ev = core.subscribe_events();
    tokio::time::sleep(Duration::from_millis(300)).await;
    t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'NEEDS_INFO', 1, 1, '{}');
             INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
    let mut hits = 0;
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(e) = ev.recv().await {
                if e.1 == json!(1) {
                    hits += 1;
                }
            }
        }
    })
    .await;
    assert_eq!(hits, 1);
}

#[tokio::test]
async fn an_unreadable_phone_key_is_replaced_and_the_phone_starts_unpaired() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    {
        let core = PhoneCore::open(dir.path()).unwrap();
        core.pair(&code_with(&t, &addr, &key, 600), "pixel").await.unwrap();
        state(&core, "connected").await;
    }
    let host = std::fs::read(dir.path().join("host.json")).unwrap();
    std::fs::write(dir.path().join("phone.key"), "garbage").unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    let st = core.status().borrow().clone();
    assert_eq!(st.state, "unpaired");
    assert_eq!(st.detail.as_deref(), Some("this phone's key was unreadable; pair again"));
    assert_eq!(std::fs::read_to_string(dir.path().join("phone.key.bad")).unwrap(), "garbage");
    // The saved host belongs to the old key: moved aside, not used.
    assert!(!dir.path().join("host.json").exists());
    assert_eq!(std::fs::read(dir.path().join("host.json.bad")).unwrap(), host);
    assert_eq!(core.call("inbox", json!({})).await.unwrap_err(), "not paired");
    let fresh = dat_remote::noise::Keypair::load_or_create(&dir.path().join("phone.key")).unwrap();
    assert_eq!(fresh.public.len(), 32);
    // The new key pairs again, and is kept across launches.
    core.pair(&code_with(&t, &addr, &key, 600), "pixel2").await.unwrap();
    state(&core, "connected").await;
    drop(core);
    let core = PhoneCore::open(dir.path()).unwrap();
    state(&core, "connected").await;
}

#[tokio::test]
async fn a_forget_during_a_pair_wins() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    let code = code_with(&t, &addr, &key, 600);
    let pairing = tokio::spawn({
        let core = core.clone();
        async move { core.pair(&code, "pixel").await }
    });
    // Current-thread runtime: one yield runs the pair up to its handshake, holding the lock.
    tokio::task::yield_now().await;
    core.forget().await.unwrap();
    assert!(pairing.await.unwrap().is_ok(), "the pair itself went through");
    assert_eq!(core.status().borrow().state, "unpaired");
    assert!(!dir.path().join("host.json").exists());
    assert_eq!(core.call("inbox", json!({})).await.unwrap_err(), "not paired");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(core.status().borrow().state, "unpaired");
}

// --- The relay ----------------------------------------------------------------------------

/// A relay on a free local port; aborted when the handle drops with the test.
fn relay() -> (String, tokio::task::JoinHandle<()>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap();
    let l = tokio::net::TcpListener::from_std(l).unwrap();
    let h = tokio::spawn(async move {
        let _ = dat_relay::run(vec![l], dat_relay::Limits::default()).await;
    });
    (format!("ws://{addr}"), h)
}

fn relay_secret() -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(dat_remote::noise::random32())
}

/// A host that also takes phones through `relay`; returns (direct addr, key, room).
async fn start_relayed(t: &TestHost, relay: &str) -> (String, Vec<u8>, String) {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
    let secret = relay_secret();
    let room = dat_relay::room_of_secret(&secret).unwrap();
    let s = Server::bind(host, &["127.0.0.1:0".to_string()])
        .await
        .unwrap()
        .poll_every(Duration::from_millis(100))
        .relay(relay.to_string(), secret);
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());
    // The control socket is up once the relay has pinged it.
    let log = remote_dir(&t.host.root).join("remote.log");
    let up = tokio::time::timeout(Duration::from_secs(10), async {
        while !std::fs::read_to_string(&log).unwrap_or_default().contains("relay connected") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(up.is_ok(), "the host never reached the relay");
    (addr, key, room)
}

/// A code for the relay only (no direct address).
fn relay_code(t: &TestHost, relay: &str, room: &str, key: &[u8]) -> String {
    let mut c = store::open_pairing(&remote_dir(&t.host.root), "", key, dat_api::now(), 600).unwrap();
    c.relay = Some(relay.into());
    c.room = Some(room.into());
    c.encode()
}

/// A local address nothing listens on.
fn dead_addr() -> String {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string()
}

#[tokio::test]
async fn a_relay_only_code_pairs_and_connects_through_the_relay() {
    let t = TestHost::new();
    let (url, _relay) = relay();
    let (_addr, key, room) = start_relayed(&t, &url).await;
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    core.pair(&relay_code(&t, &url, &room, &key), "pixel").await.unwrap();
    let st = state(&core, "connected").await;
    assert_eq!(st.via, Some("relay"));
    assert_eq!(core.call("inbox", json!({})).await.unwrap(), json!([]));
    let saved: Value = serde_json::from_slice(&std::fs::read(dir.path().join("host.json")).unwrap()).unwrap();
    assert_eq!((&saved["addr"], &saved["relay"], &saved["room"]), (&json!(""), &json!(url), &json!(room)));
    assert!(saved.get("secret").is_none(), "{saved}");
    drop(core);
    let core = PhoneCore::open(dir.path()).unwrap();
    assert_eq!(state(&core, "connected").await.via, Some("relay"));
}

#[tokio::test]
async fn an_unreachable_direct_address_falls_back_to_the_relay() {
    let t = TestHost::new();
    let (url, _relay) = relay();
    let (addr, key, room) = start_relayed(&t, &url).await;
    let dir = tempfile::tempdir().unwrap();
    {
        let core = PhoneCore::open(dir.path()).unwrap();
        // A code with both: the phone goes direct.
        let mut c = store::open_pairing(&remote_dir(&t.host.root), &addr, &key, dat_api::now(), 600).unwrap();
        c.relay = Some(url.clone());
        c.room = Some(room.clone());
        core.pair(&c.encode(), "pixel").await.unwrap();
        assert_eq!(state(&core, "connected").await.via, Some("direct"));
    }
    // The direct address goes away (another network): the relay takes over.
    let p = dir.path().join("host.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    saved["addr"] = json!(dead_addr());
    std::fs::write(&p, serde_json::to_vec(&saved).unwrap()).unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    assert_eq!(state(&core, "connected").await.via, Some("relay"));
    assert_eq!(core.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn a_host_json_from_before_the_relay_still_loads() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let dir = tempfile::tempdir().unwrap();
    {
        let core = PhoneCore::open(dir.path()).unwrap();
        core.pair(&code_with(&t, &addr, &key, 600), "pixel").await.unwrap();
        state(&core, "connected").await;
    }
    let p = dir.path().join("host.json");
    let saved: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    assert!(saved.get("relay").is_none() && saved.get("room").is_none(), "{saved}");
    // Exactly the keys an older app wrote.
    let old = json!({
        "addr": saved["addr"],
        "host_pubkey": saved["host_pubkey"],
        "host_name": saved["host_name"],
        "device_name": saved["device_name"],
    });
    std::fs::write(&p, serde_json::to_vec_pretty(&old).unwrap()).unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    let st = state(&core, "connected").await;
    assert_eq!(st.via, Some("direct"));
    assert_eq!(core.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn host_offline_on_the_relay_is_reconnecting_with_a_reason() {
    let (url, _relay) = relay();
    let dir = tempfile::tempdir().unwrap();
    use base64::Engine;
    let host = json!({
        "addr": "",
        "host_pubkey": base64::engine::general_purpose::STANDARD.encode([7u8; 32]),
        "host_name": "h",
        "device_name": "d",
        "relay": url,
        "room": dat_relay::room_of_secret(&relay_secret()).unwrap(),
    });
    std::fs::write(dir.path().join("host.json"), serde_json::to_vec(&host).unwrap()).unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    let st = state(&core, "reconnecting").await;
    assert_eq!(st.detail.as_deref(), Some("attempt 1: host offline"));
    assert_eq!(st.via, None);
}
