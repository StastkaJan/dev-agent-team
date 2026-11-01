//! Frame transports: the Noise channel for phones, plaintext for the local socket.
use crate::noise::{Link, Secure};
use crate::wire::{self, Frame, Reassembler};
use anyhow::{anyhow, bail, Result};
use std::future::Future;
use std::time::Instant;

/// A framed, ordered channel to one peer.
pub trait FrameIo: Send {
    /// Not cancel-safe (see Secure::send).
    fn send(&mut self, f: &Frame) -> impl Future<Output = Result<()>> + Send;
    /// Cancel-safe between parts. None: the peer closed.
    fn recv(&mut self) -> impl Future<Output = Result<Option<Frame>>> + Send;
    /// When the peer was last heard; None: the transport can't tell (so it's never idle). Over
    /// Noise only what decrypts counts: a relay or proxy answering WS pings proves nothing.
    fn last_heard(&self) -> Option<Instant> {
        None
    }
    /// A transport keepalive the peer answers; a no-op where there is none.
    fn ping(&mut self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
}

impl<L: Link> FrameIo for Secure<L> {
    async fn send(&mut self, f: &Frame) -> Result<()> {
        Secure::send(self, f).await
    }
    async fn recv(&mut self) -> Result<Option<Frame>> {
        Secure::recv(self).await
    }
    fn last_heard(&self) -> Option<Instant> {
        self.link().last_heard().map(|_| self.last_decrypted())
    }
    /// A WS ping for the hop (keeps NATs and proxies open); end-to-end liveness is `Msg::Ping`.
    async fn ping(&mut self) -> Result<()> {
        self.link_mut().ping().await
    }
}

/// Unencrypted frames over a `Link`, for a peer the OS already vouches for (the local socket).
pub struct Plain<L: Link> {
    link: L,
    re: Reassembler,
    dead: bool,
}

impl<L: Link> Plain<L> {
    pub fn new(link: L) -> Plain<L> {
        Plain {
            link,
            re: Reassembler::default(),
            dead: false,
        }
    }

    async fn recv_inner(&mut self) -> Result<Option<Frame>> {
        loop {
            let Some(part) = self.link.recv().await? else {
                return Ok(None);
            };
            if let Some(f) = self.re.push(&part).map_err(|e| anyhow!("{e}"))? {
                return Ok(Some(f));
            }
        }
    }
}

const DEAD: &str = "channel is closed after an error";

impl<L: Link> FrameIo for Plain<L> {
    /// A failed send may have left half a frame on the link, so it kills the channel too.
    async fn send(&mut self, f: &Frame) -> Result<()> {
        if self.dead {
            bail!(DEAD);
        }
        for part in wire::encode(f) {
            if let Err(e) = self.link.send(part).await {
                self.dead = true;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Any error is fatal: later calls fail too.
    async fn recv(&mut self) -> Result<Option<Frame>> {
        if self.dead {
            bail!(DEAD);
        }
        let r = self.recv_inner().await;
        if r.is_err() {
            self.dead = true;
            self.re = Reassembler::default();
        }
        r
    }

    fn last_heard(&self) -> Option<Instant> {
        self.link.last_heard()
    }

    async fn ping(&mut self) -> Result<()> {
        self.link.ping().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testlink::pipe;
    use serde_json::json;

    #[tokio::test]
    async fn plain_round_trips_big_json_and_terminal_bytes() {
        let (a, b) = pipe();
        let (mut a, mut b) = (Plain::new(a), Plain::new(b));
        let big = Frame::Json(json!({"diff": "x".repeat(200_000)}));
        a.send(&big).await.unwrap();
        assert_eq!(b.recv().await.unwrap(), Some(big));
        let term = Frame::Term {
            session: 9,
            data: b"\x1b[1mhi".to_vec(),
        };
        b.send(&term).await.unwrap();
        assert_eq!(a.recv().await.unwrap(), Some(term));
        drop(b);
        assert_eq!(a.recv().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_bad_part_kills_the_plain_channel() {
        let (mut a, b) = pipe();
        let mut b = Plain::new(b);
        a.send(vec![9, 1]).await.unwrap();
        a.send(wire::encode(&Frame::Json(json!(1))).remove(0))
            .await
            .unwrap();
        assert!(b.recv().await.is_err());
        assert_eq!(b.recv().await.unwrap_err().to_string(), DEAD);
        assert!(b.send(&Frame::Json(json!(2))).await.is_err());
    }
}
