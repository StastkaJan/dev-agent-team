//! The host's relay path end to end: an in-process dat-relay, the server dialing it and phones
//! reaching the server through it.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64U, Engine};
use dat_api::testing::TestHost;
use dat_relay::{room_of_secret, Limits};
use dat_remote::client::{Client, ClientOptions};
use dat_remote::msg::{Msg, PairRequest};
use dat_remote::noise::{self, Keypair};
use dat_remote::server::term::{TermConfig, TermRoots, Tmux};
use dat_remote::server::{remote_dir, store, Server};
use dat_remote::wire::Frame;
use dat_remote::ws;
use futures_util::StreamExt;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

mod backoff;
mod endpoints;
mod hosting;
mod terminal;

fn secret() -> String {
    B64U.encode(noise::random32())
}

fn listen(addr: SocketAddr) -> tokio::net::TcpListener {
    let s = TcpSocket::new_v4().unwrap();
    s.set_reuseaddr(true).unwrap();
    s.bind(addr).unwrap();
    s.listen(128).unwrap()
}

/// A relay on `addr` (port 0: any); the handle stops it when aborted.
fn relay_on(addr: SocketAddr, limits: Limits) -> (SocketAddr, JoinHandle<()>) {
    let l = listen(addr);
    let addr = l.local_addr().unwrap();
    let h = tokio::spawn(async move {
        let _ = dat_relay::run(vec![l], limits).await;
    });
    (addr, h)
}

fn relay(limits: Limits) -> (SocketAddr, JoinHandle<()>) {
    relay_on("127.0.0.1:0".parse().unwrap(), limits)
}

struct Hosted {
    /// The server's direct TCP address.
    addr: String,
    key: Vec<u8>,
    secret: String,
    room: String,
}

async fn serve(t: &TestHost, relay: SocketAddr, tune: impl FnOnce(Server) -> Server) -> Hosted {
    serve_secret(t, relay, secret(), tune).await
}

async fn serve_secret(
    t: &TestHost,
    relay: SocketAddr,
    secret: String,
    tune: impl FnOnce(Server) -> Server,
) -> Hosted {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(
        t.host.root.clone(),
        t.host.bin.clone(),
    ));
    let room = room_of_secret(&secret).unwrap_or_default();
    let s = Server::bind(host, &["127.0.0.1:0".to_string()])
        .await
        .unwrap()
        .poll_every(Duration::from_millis(100))
        .relay(format!("ws://{relay}/"), secret.clone());
    let s = tune(s);
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());
    Hosted {
        addr,
        key,
        secret,
        room,
    }
}

fn phone_path(room: &str) -> String {
    format!("/v1/phone/{room}")
}

fn via_relay(room: &str) -> ClientOptions {
    ClientOptions {
        path: phone_path(room),
        ..ClientOptions::default()
    }
}

/// Retry `f` until it succeeds (10 s at most): the host's control socket comes up on its own time.
async fn eventually<T, F, Fut>(what: &str, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match f().await {
            Ok(v) => return v,
            Err(_) if tokio::time::Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("{what}: {e:#}"),
        }
    }
}

async fn connect(relay: SocketAddr, h: &Hosted, phone: &Keypair) -> Client {
    let addr = relay.to_string();
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match Client::connect_with(&addr, phone, &h.key, via_relay(&h.room)).await {
            Ok(c) => return c,
            Err(_) if tokio::time::Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(e) => panic!("connect through the relay: {e:#}"),
        }
    }
}

/// Pair through the relay with a fresh code (what `pair` does, on the relay path).
async fn pair_via(t: &TestHost, relay: SocketAddr, h: &Hosted, phone: &Keypair) -> Msg {
    let code = store::open_pairing(
        &remote_dir(&t.host.root),
        &h.addr,
        &h.key,
        dat_api::now(),
        store::PAIRING_TTL,
    )
    .unwrap();
    eventually("pair through the relay", || async {
        let link = ws::dial_path(&relay.to_string(), &phone_path(&h.room)).await?;
        let mut s = noise::connect_pair(link, phone, &code).await?;
        let req = Msg::Pair {
            pair: PairRequest {
                device_name: "pixel".into(),
            },
        };
        s.send(&Frame::Json(serde_json::to_value(req)?)).await?;
        match s.recv().await? {
            Some(Frame::Json(v)) => Ok(serde_json::from_value::<Msg>(v)?),
            other => anyhow::bail!("no pairing reply: {other:?}"),
        }
    })
    .await
}

/// Wait (bounded) until remote.log has a line containing `want`.
async fn logged(t: &TestHost, want: &str) -> String {
    let path = remote_dir(&t.host.root).join("remote.log");
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let s = std::fs::read_to_string(&path).unwrap_or_default();
            if s.contains(want) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    found.unwrap_or_else(|_| {
        panic!(
            "no {want:?} in remote.log:\n{}",
            std::fs::read_to_string(&path).unwrap_or_default()
        )
    })
}

type Raw = WebSocketStream<MaybeTlsStream<TcpStream>>;
