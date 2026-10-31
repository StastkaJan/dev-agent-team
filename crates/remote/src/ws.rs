//! The WebSocket message link under the Noise channel.
use crate::noise::Link;
use crate::wire::MAX_NOISE;
use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Error as WsError, Message};

/// A WebSocket carrying one Noise message per binary message.
pub struct WsLink<S> {
    inner: tokio_tungstenite::WebSocketStream<S>,
}

/// Caps for both sides: one Noise message plus the handshake mode byte.
pub fn config() -> WebSocketConfig {
    WebSocketConfig::default().max_message_size(Some(MAX_NOISE + 1)).max_frame_size(Some(MAX_NOISE + 1))
}

impl<S> WsLink<S> {
    pub fn new(inner: tokio_tungstenite::WebSocketStream<S>) -> WsLink<S> {
        WsLink { inner }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Link for WsLink<S> {
    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        self.inner.send(Message::Binary(msg.into())).await?;
        Ok(())
    }

    /// Binary only; Ping/Pong are ignored; Close or end of stream → None.
    async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            match self.inner.next().await {
                None | Some(Ok(Message::Close(_))) => return Ok(None),
                Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) => return Ok(None),
                Some(Err(e)) => return Err(e.into()),
                Some(Ok(Message::Binary(b))) => return Ok(Some(b.into())),
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Text(_))) => bail!("unexpected text message"),
            }
        }
    }
}

/// ws://<addr>/v1 as a client.
pub async fn dial(addr: &str) -> Result<WsLink<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    let url = format!("ws://{addr}{}", crate::PROTOCOL_PATH);
    let (ws, _) = tokio_tungstenite::connect_async_with_config(url, Some(config()), true).await?;
    Ok(WsLink::new(ws))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_over_one_noise_message_are_refused() {
        let (a, b) = tokio::io::duplex(1 << 20);
        let srv = tokio::spawn(async move {
            let ws = tokio_tungstenite::accept_async_with_config(b, Some(config())).await.unwrap();
            let mut l = WsLink::new(ws);
            (l.recv().await.unwrap(), l.recv().await.is_err())
        });
        let (ws, _) = tokio_tungstenite::client_async("ws://x/v1", a).await.unwrap();
        let mut c = WsLink::new(ws);
        c.send(vec![7; MAX_NOISE + 1]).await.unwrap();
        let _ = c.send(vec![7; MAX_NOISE + 2]).await;
        assert_eq!(srv.await.unwrap(), (Some(vec![7; MAX_NOISE + 1]), true));
    }
}
