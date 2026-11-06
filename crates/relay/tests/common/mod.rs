//! Helpers shared by the relay's integration tests (each test crate uses a subset).
#![allow(dead_code)]
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use dat_relay::{room_of_secret, run, Limits};
use futures_util::StreamExt;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The host secret number `n` (32 bytes of `n`, base64url).
pub fn secret(n: u8) -> String {
    B64.encode([n; 32])
}

pub fn room(n: u8) -> String {
    room_of_secret(&secret(n)).unwrap()
}

pub fn limits() -> Limits {
    Limits {
        splice_timeout: Duration::from_secs(5),
        idle: Duration::from_secs(30),
        ..Limits::default()
    }
}

pub async fn start(limits: Limits) -> (SocketAddr, JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let h = tokio::spawn(async move {
        let _ = run(vec![l], limits).await;
    });
    (addr, h)
}

pub async fn dial(addr: SocketAddr, path: &str) -> Client {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}{path}"))
        .await
        .expect("connect");
    ws
}

/// Dial a host endpoint (`/v1/host` or `/v1/host/<id>`) with secret `n` in the header.
pub async fn dial_host(addr: SocketAddr, path: &str, n: u8) -> Client {
    dial_with(addr, path, &[("x-dat-relay-secret", &secret(n))]).await
}

pub async fn dial_with(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Client {
    let mut req = format!("ws://{addr}{path}").into_client_request().unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(
            tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    tokio_tungstenite::connect_async(req)
        .await
        .expect("connect")
        .0
}

pub async fn next_msg(ws: &mut Client) -> Message {
    tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("nothing arrived")
        .expect("socket ended")
        .expect("socket error")
}

/// The next message that isn't the relay's keepalive ping.
pub async fn next_data(ws: &mut Client) -> Message {
    loop {
        match next_msg(ws).await {
            Message::Ping(_) => continue,
            m => return m,
        }
    }
}

/// A host control socket for secret `n`, once the relay has registered its room: the relay
/// sends one Ping right after.
pub async fn host(addr: SocketAddr, n: u8) -> Client {
    let mut ws = dial_host(addr, "/v1/host", n).await;
    match next_msg(&mut ws).await {
        Message::Ping(_) => ws,
        m => panic!("expected the registration ping, got {m:?}"),
    }
}

/// The close code the server ends the socket with; None for an abrupt end.
pub async fn closed(ws: &mut Client) -> Option<u16> {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("socket neither closed nor sent anything");
        match m {
            Some(Ok(Message::Close(f))) => return f.map(|f| u16::from(f.code)),
            Some(Ok(_)) => continue,
            _ => return None,
        }
    }
}

pub async fn incoming(ctl: &mut Client) -> String {
    loop {
        let t = match next_msg(ctl).await {
            Message::Ping(_) => continue,
            Message::Text(t) => t,
            m => panic!("expected text, got {m:?}"),
        };
        let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
        return v["incoming"].as_str().expect("incoming id").to_string();
    }
}

/// A host control socket (secret 1), a phone and the host's data socket for it.
pub async fn pair(addr: SocketAddr) -> (Client, Client, Client) {
    let mut ctl = host(addr, 1).await;
    let phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    let id = incoming(&mut ctl).await;
    let data = dial_host(addr, &format!("/v1/host/{id}"), 1).await;
    (ctl, phone, data)
}

/// The close code within `t`; None for an abrupt end.
pub async fn closed_in(ws: &mut Client, t: Duration) -> Option<u16> {
    tokio::time::timeout(t, closed(ws))
        .await
        .expect("socket not closed in time")
}

pub const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Sends `n` binary messages of `size` bytes (message `i` filled with `i`) from `from` and
/// receives them in order on `to`; returns `from` and the time from the first send to the last
/// arrival.
pub async fn carry(mut from: Client, to: &mut Client, n: u8, size: usize) -> (Client, Duration) {
    use futures_util::SinkExt;
    let t0 = std::time::Instant::now();
    // The relay reads the sender slowly: its sends run apart from the receiving.
    let sender = tokio::spawn(async move {
        for i in 0..n {
            from.send(Message::Binary(vec![i; size].into()))
                .await
                .unwrap();
        }
        from
    });
    for i in 0..n {
        match next_data(to).await {
            Message::Binary(b) => assert!(b.len() == size && b[0] == i, "message {i}"),
            m => panic!("{m:?}"),
        }
    }
    let elapsed = t0.elapsed();
    (sender.await.unwrap(), elapsed)
}
