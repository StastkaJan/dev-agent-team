use dat_api::testing::TestHost;
use dat_remote::{client::{pair, Client}, noise::Keypair, server::{remote_dir, store, Server}};
use serde_json::json;
use std::{sync::Arc, time::Duration};

async fn start(t: &TestHost) -> (String, Vec<u8>) {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
    let s = Server::bind(host, &["127.0.0.1:0".to_string()]).await.unwrap().poll_every(Duration::from_millis(100));
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());
    (addr, key)
}

fn code(t: &TestHost, addr: &str, key: &[u8]) -> dat_remote::pair::PairCode {
    store::open_pairing(&remote_dir(&t.host.root), addr, key, dat_api::now(), store::PAIRING_TTL).unwrap()
}

#[tokio::test]
async fn a_paired_phone_calls_the_host_and_hears_the_inbox() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    assert!(Client::connect(&addr, &phone, &key).await.is_err(), "unpaired phones are refused");
    let c = code(&t, &addr, &key);
    assert_eq!(pair(&c, &phone, "pixel").await.unwrap(), dat_remote::server::host_name());
    assert!(pair(&c, &Keypair::generate(), "again").await.is_err(), "a code works once");
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let mut events = cl.events();
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
    assert_eq!(cl.call("settings", json!({})).await.unwrap_err(), "not allowed remotely");
    t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'NEEDS_INFO', 1, 1, '{}');
             INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
    let (name, payload) = loop {
        let e = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
        if e.1 == json!(1) { break e; }
    };
    assert_eq!((name.as_str(), payload), ("inbox-changed", json!(1)));
    assert_eq!(cl.call("answer", json!({"id": "q1", "text": "go"})).await.unwrap(), json!(null));
    let dev = &store::devices(&remote_dir(&t.host.root)).unwrap()[0];
    assert_eq!(dev.name, "pixel");
    assert!(dev.last_seen.is_some());
}

#[tokio::test]
async fn revoking_a_phone_cuts_it_off() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    assert!(store::remove_device(&remote_dir(&t.host.root), "pixel").unwrap());
    tokio::time::timeout(Duration::from_secs(5), cl.closed()).await.expect("closed after revoke");
    assert_eq!(cl.call("inbox", json!({})).await.unwrap_err(), "disconnected");
    assert!(Client::connect(&addr, &phone, &key).await.is_err());
}

#[tokio::test]
async fn an_expired_code_and_a_wrong_path_are_refused() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let c = store::open_pairing(&remote_dir(&t.host.root), &addr, &key, dat_api::now() - 1000, store::PAIRING_TTL).unwrap();
    assert!(pair(&c, &Keypair::generate(), "late").await.is_err());
    let r = tokio_tungstenite::connect_async(format!("ws://{addr}/v2")).await;
    assert!(r.is_err());
    let Err(tokio_tungstenite::tungstenite::Error::Http(resp)) = r else { panic!("not an HTTP refusal") };
    assert_eq!(resp.status(), 426);
    assert_eq!(resp.body().as_deref(), Some(b"update the app".as_slice()));
}

#[tokio::test]
async fn stopping_the_server_drops_its_connections() {
    let t = TestHost::new();
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
    let s = Server::bind(host, &["127.0.0.1:0".to_string()]).await.unwrap();
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    let run = tokio::spawn(s.run());
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    run.abort();
    tokio::time::timeout(Duration::from_secs(5), cl.closed()).await.expect("closed when the server stops");
    assert_eq!(cl.call("inbox", json!({})).await.unwrap_err(), "disconnected");
}
