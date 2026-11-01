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
    let err = core.pair(&code_with(&t, &addr, &key, -10), "pixel").await.unwrap_err();
    assert!(err.contains("expired"), "{err}");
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
    core.forget().unwrap();
    assert_eq!(core.status().borrow().state, "unpaired");
    assert!(!dir.path().join("host.json").exists());
    assert!(dir.path().join("phone.key").exists());
    assert_eq!(core.call("inbox", json!({})).await.unwrap_err(), "not paired");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(core.status().borrow().state, "unpaired", "a late status of the old link must not show");
    core.forget().unwrap();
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
