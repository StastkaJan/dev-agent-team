//! The WebSocket message link under the Noise channel.
use crate::noise::Link;
use crate::wire::MAX_NOISE;
use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Error as WsError, Message};

/// A WebSocket carrying one Noise message per binary message.
pub struct WsLink<S> {
    inner: tokio_tungstenite::WebSocketStream<S>,
    heard: Instant,
    /// A phone's link: the relay's own closes (host offline, busy) are `RelayClosed`.
    client: bool,
}

/// Close code of a refused device; the reason says why ("unknown device", "replayed handshake").
pub const CLOSE_UNKNOWN_DEVICE: u16 = 4401;

/// The host turned this device away with a 4401 close; holds the reason.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// The relay turned the phone away for now (no host on the room, busy, timed out); retrying
/// may well work. Holds a fixed text, never the peer's.
#[derive(Debug)]
pub struct RelayClosed(pub &'static str);

impl std::fmt::Display for RelayClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for RelayClosed {}

/// What a relay close code means to a phone, if it is one of the relay's.
fn relay_close(code: u16) -> Option<&'static str> {
    match code {
        4404 => Some("host offline"),
        4408 => Some("relay timed out"),
        4429 => Some("relay busy"),
        _ => None,
    }
}

/// Caps for both sides: one Noise message plus the handshake mode byte.
pub fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_NOISE + 1))
        .max_frame_size(Some(MAX_NOISE + 1))
}

impl<S> WsLink<S> {
    pub fn new(inner: tokio_tungstenite::WebSocketStream<S>) -> WsLink<S> {
        WsLink {
            inner,
            heard: Instant::now(),
            client: false,
        }
    }

    /// A phone's link to the host or the relay.
    pub fn client(inner: tokio_tungstenite::WebSocketStream<S>) -> WsLink<S> {
        WsLink {
            client: true,
            ..WsLink::new(inner)
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Link for WsLink<S> {
    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        self.inner.send(Message::Binary(msg.into())).await?;
        Ok(())
    }

    /// When the peer last sent anything (data, ping or pong).
    fn last_heard(&self) -> Option<Instant> {
        Some(self.heard)
    }

    /// A keepalive ping; the peer's pong counts as activity.
    async fn ping(&mut self) -> Result<()> {
        self.inner.send(Message::Ping(Default::default())).await?;
        Ok(())
    }

    /// A Close frame with the refusal code, bounded in time.
    async fn refuse(&mut self, reason: &str) {
        refuse_on(&mut self.inner, reason).await;
    }

    /// Binary only; Ping/Pong are activity, not data; Close or end of stream → None.
    async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        recv_binary(&mut self.inner, &mut self.heard, self.client).await
    }
}

async fn refuse_on<K>(sink: &mut K, reason: &str)
where
    K: futures_util::Sink<Message> + Unpin,
{
    let frame = CloseFrame {
        code: CloseCode::Library(CLOSE_UNKNOWN_DEVICE),
        reason: reason.to_string().into(),
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), sink.send(Message::Close(Some(frame))))
        .await;
}

async fn recv_binary<St>(
    stream: &mut St,
    heard: &mut Instant,
    client: bool,
) -> Result<Option<Vec<u8>>>
where
    St: futures_util::Stream<Item = Result<Message, WsError>> + Unpin,
{
    loop {
        let next = stream.next().await;
        if let Some(Ok(_)) = next {
            *heard = Instant::now();
        }
        match next {
            Some(Ok(Message::Close(Some(f))))
                if f.code == CloseCode::Library(CLOSE_UNKNOWN_DEVICE) =>
            {
                let reason = if f.reason.is_empty() {
                    "unknown device".to_string()
                } else {
                    f.reason.to_string()
                };
                return Err(Refused(reason).into());
            }
            Some(Ok(Message::Close(Some(f)))) if client => {
                if let Some(why) = relay_close(f.code.into()) {
                    return Err(RelayClosed(why).into());
                }
                return Ok(None);
            }
            None | Some(Ok(Message::Close(_))) => return Ok(None),
            Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) => return Ok(None),
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(Message::Binary(b))) => return Ok(Some(b.into())),
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Ok(Message::Text(_))) => bail!("unexpected text message"),
        }
    }
}

type Ws<S> = tokio_tungstenite::WebSocketStream<S>;

/// The sending half of a split `WsLink`.
pub struct WsSink<S> {
    inner: futures_util::stream::SplitSink<Ws<S>, Message>,
}

/// The receiving half of a split `WsLink`; reading it also answers the peer's pings.
pub struct WsStream<S> {
    inner: futures_util::stream::SplitStream<Ws<S>>,
    heard: Instant,
    client: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsLink<S> {
    /// The sink and the stream, which never wait on each other.
    pub fn split(self) -> (WsSink<S>, WsStream<S>) {
        let (sink, stream) = self.inner.split();
        (
            WsSink { inner: sink },
            WsStream {
                inner: stream,
                heard: self.heard,
                client: self.client,
            },
        )
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsSink<S> {
    pub async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        self.inner.send(Message::Binary(msg.into())).await?;
        Ok(())
    }

    /// A Close frame with the refusal code, bounded in time.
    pub async fn refuse(&mut self, reason: &str) {
        refuse_on(&mut self.inner, reason).await;
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsStream<S> {
    /// As `WsLink::recv`.
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        recv_binary(&mut self.inner, &mut self.heard, self.client).await
    }
}

/// ws://<addr>/v1 as a client.
pub async fn dial(
    addr: &str,
) -> Result<WsLink<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    dial_path(addr, crate::PROTOCOL_PATH).await
}

/// Server side of one WebSocket on `stream`: `path` only, anything else gets 426.
#[allow(clippy::result_large_err)] // tungstenite's callback type
pub async fn accept_path<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    path: &'static str,
) -> Result<WsLink<S>> {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http::{header, HeaderValue, StatusCode};
    let check = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        if req.uri().path() == path {
            return Ok(resp);
        }
        let mut r = ErrorResponse::new(Some("update dat".into()));
        *r.status_mut() = StatusCode::UPGRADE_REQUIRED;
        r.headers_mut()
            .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        Err(r)
    };
    let ws = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config())).await?;
    Ok(WsLink::new(ws))
}

/// ws://<addr><path> as a client.
pub async fn dial_path(
    addr: &str,
    path: &str,
) -> Result<WsLink<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    dial_link(&format!("ws://{addr}{path}")).await
}

/// A phone's link to `url` (`ws://` or `wss://`).
pub async fn dial_link(
    url: &str,
) -> Result<WsLink<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    Ok(WsLink::client(dial_url(url, &[]).await?))
}

/// A client WebSocket to `url` (`ws://host:port/path`, or `wss://` with TLS checked against
/// the webpki roots) with extra request headers, under the same message caps. The raw stream:
/// the relay's control socket carries text, not Noise.
pub async fn dial_url(
    url: &str,
    headers: &[(&str, &str)],
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
    let mut req = url.into_client_request()?;
    for (k, v) in headers {
        req.headers_mut().insert(
            HeaderName::from_bytes(k.as_bytes())?,
            HeaderValue::from_str(v)?,
        );
    }
    let (ws, _) =
        tokio_tungstenite::connect_async_tls_with_config(req, Some(config()), true, Some(tls()?))
            .await?;
    Ok(ws)
}

/// TLS for wss: ring and the webpki roots, chosen here rather than by rustls's process
/// default, which panics when a build enables both ring and aws-lc-rs.
fn tls() -> Result<tokio_tungstenite::Connector> {
    static CONFIG: std::sync::OnceLock<std::sync::Arc<rustls::ClientConfig>> =
        std::sync::OnceLock::new();
    if let Some(c) = CONFIG.get() {
        return Ok(tokio_tungstenite::Connector::Rustls(c.clone()));
    }
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let c = CONFIG.get_or_init(|| std::sync::Arc::new(config));
    Ok(tokio_tungstenite::Connector::Rustls(c.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pipe() -> (
        WsLink<tokio::io::DuplexStream>,
        WsLink<tokio::io::DuplexStream>,
    ) {
        let (a, b) = tokio::io::duplex(1 << 20);
        let srv = tokio::spawn(async move {
            tokio_tungstenite::accept_async_with_config(b, Some(config()))
                .await
                .unwrap()
        });
        let (ws, _) = tokio_tungstenite::client_async_with_config("ws://x/v1", a, Some(config()))
            .await
            .unwrap();
        (WsLink::new(ws), WsLink::new(srv.await.unwrap()))
    }

    #[tokio::test]
    async fn messages_over_one_noise_message_are_refused() {
        let (mut c, mut s) = pipe().await;
        let srv = tokio::spawn(async move { (s.recv().await.unwrap(), s.recv().await.is_err()) });
        c.send(vec![7; MAX_NOISE + 1]).await.unwrap();
        let _ = c.send(vec![7; MAX_NOISE + 2]).await;
        assert_eq!(srv.await.unwrap(), (Some(vec![7; MAX_NOISE + 1]), true));
    }

    #[tokio::test]
    async fn a_pong_is_activity_not_data() {
        let (mut c, mut s) = pipe().await;
        let before = s.last_heard();
        // The reading client answers the ping, then sends data.
        let cl = tokio::spawn(async move {
            let got = c.recv().await;
            (c, got)
        });
        s.ping().await.unwrap();
        let heard = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    _ = s.recv() => unreachable!("no data was sent"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
                }
                if s.last_heard() > before {
                    break;
                }
            }
        })
        .await;
        assert!(heard.is_ok(), "the pong was heard");
        cl.abort();
    }

    #[tokio::test]
    async fn a_server_link_takes_only_its_path() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let srv = tokio::spawn(async move {
            let mut ok = 0;
            for _ in 0..2 {
                let (s, _) = l.accept().await.unwrap();
                ok += usize::from(accept_path(s, "/v1/worker").await.is_ok());
            }
            ok
        });
        let e = dial_path(&addr, "/v1").await.err().expect("another path");
        assert!(crate::endpoint::upgrade_required(&e), "{e:#}");
        dial_path(&addr, "/v1/worker").await.unwrap();
        assert_eq!(srv.await.unwrap(), 1);
    }
}
