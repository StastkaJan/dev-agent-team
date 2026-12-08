use dat_api::testing::TestHost;
use dat_remote::msg::{Msg, PairRequest};
use dat_remote::noise::{self, Secure};
use dat_remote::wire::Frame;
use dat_remote::ws::{self, WsLink};
use dat_remote::{
    client::{pair, Client},
    noise::Keypair,
    server::{remote_dir, store, Server},
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio_tungstenite::MaybeTlsStream;

mod connection;
mod handshake;
mod link;
mod local_socket;
mod terminal;

async fn start(t: &TestHost) -> (String, Vec<u8>) {
    start_with(t, |s| s).await
}

async fn start_with(t: &TestHost, tune: impl FnOnce(Server) -> Server) -> (String, Vec<u8>) {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(
        t.host.root.clone(),
        t.host.bin.clone(),
    ));
    let s = Server::bind(host, &["127.0.0.1:0".to_string()])
        .await
        .unwrap()
        .poll_every(Duration::from_millis(100));
    let s = tune(s);
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());
    (addr, key)
}

/// A phone at the protocol level: we decide when it reads.
async fn raw(addr: &str, me: &Keypair, key: &[u8]) -> Secure<WsLink<MaybeTlsStream<TcpStream>>> {
    noise::connect_ik(ws::dial(addr).await.unwrap(), me, key, noise::Purpose::Phone)
        .await
        .unwrap()
}

/// Wait (bounded) until remote.log has a line containing `want`.
async fn logged(t: &TestHost, want: &str, within: Duration) {
    let path = remote_dir(&t.host.root).join("remote.log");
    let found = tokio::time::timeout(within, async {
        while !std::fs::read_to_string(&path)
            .unwrap_or_default()
            .contains(want)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        found.is_ok(),
        "no {want:?} in remote.log:\n{}",
        std::fs::read_to_string(&path).unwrap_or_default()
    );
}

fn code(t: &TestHost, addr: &str, key: &[u8]) -> dat_remote::pair::PairCode {
    store::open_pairing(
        &remote_dir(&t.host.root),
        addr,
        key,
        dat_api::now(),
        store::PAIRING_TTL,
    )
    .unwrap()
}

fn local_host(t: &TestHost) -> Arc<dat_api::Host> {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    Arc::new(dat_api::Host::with_bin(
        t.host.root.clone(),
        t.host.bin.clone(),
    ))
}
