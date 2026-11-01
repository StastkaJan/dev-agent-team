//! The host's local unix socket: plaintext frames for the desktop app on the same machine.
//! Each message is a 4-byte big-endian length, then the bytes (at most `MAX_NOISE`).
use crate::client::{Client, ClientOptions};
use crate::frames::Plain;
use crate::noise::Link;
use crate::wire::MAX_NOISE;
use anyhow::{anyhow, bail, Result};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOO_BIG: &str = "local message too big";

/// A length-prefixed message pipe over a unix stream.
pub struct UnixLink {
    s: UnixStream,
    /// Bytes read but not yet returned; keeps `recv` cancel-safe.
    buf: Vec<u8>,
}

impl UnixLink {
    pub fn new(s: UnixStream) -> UnixLink {
        UnixLink { s, buf: Vec::new() }
    }

    /// One whole message from `buf`, if it holds one.
    fn take(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(head) = self.buf.get(..4) else {
            return Ok(None);
        };
        let n = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if n > MAX_NOISE {
            bail!(TOO_BIG);
        }
        if self.buf.len() < 4 + n {
            self.buf.reserve(4 + n - self.buf.len());
            return Ok(None);
        }
        let msg = self.buf[4..4 + n].to_vec();
        self.buf.drain(..4 + n);
        Ok(Some(msg))
    }
}

impl Link for UnixLink {
    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        if msg.len() > MAX_NOISE {
            bail!(TOO_BIG);
        }
        let mut out = Vec::with_capacity(4 + msg.len());
        out.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        out.extend_from_slice(&msg);
        self.s.write_all(&out).await?;
        Ok(())
    }

    /// Cancel-safe: partial reads stay in `buf`. End of stream between messages → None.
    async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some(m) = self.take()? {
                return Ok(Some(m));
            }
            if self.s.read_buf(&mut self.buf).await? == 0 {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                bail!("local connection closed mid-message");
            }
        }
    }
}

impl Client {
    /// Connect to the host's local socket. No key: the socket's file mode is the access check.
    pub async fn connect_local(path: &Path) -> Result<Client> {
        let s = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(path))
            .await
            .map_err(|_| anyhow!("connect timed out"))??;
        Ok(Client::start(
            Plain::new(UnixLink::new(s)),
            ClientOptions::default(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_round_trip_and_an_oversized_length_is_refused() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut a, mut b) = (UnixLink::new(a), UnixLink::new(b));
        a.send(vec![1, 2, 3]).await.unwrap();
        a.send(vec![]).await.unwrap();
        a.send(vec![7; MAX_NOISE]).await.unwrap();
        assert_eq!(b.recv().await.unwrap(), Some(vec![1, 2, 3]));
        assert_eq!(b.recv().await.unwrap(), Some(vec![]));
        assert_eq!(b.recv().await.unwrap(), Some(vec![7; MAX_NOISE]));
        assert_eq!(
            a.send(vec![0; MAX_NOISE + 1])
                .await
                .unwrap_err()
                .to_string(),
            TOO_BIG
        );
        let mut raw = a.s;
        raw.write_all(&((MAX_NOISE + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        assert_eq!(b.recv().await.unwrap_err().to_string(), TOO_BIG);
    }

    #[tokio::test]
    async fn a_cancelled_recv_loses_nothing() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut b = UnixLink::new(b);
        let mut raw = a;
        let mut msg = (5u32).to_be_bytes().to_vec();
        msg.extend_from_slice(b"hello");
        raw.write_all(&msg[..6]).await.unwrap();
        let cut = tokio::time::timeout(Duration::from_millis(50), b.recv()).await;
        assert!(cut.is_err(), "half a message is not a message");
        raw.write_all(&msg[6..]).await.unwrap();
        assert_eq!(b.recv().await.unwrap(), Some(b"hello".to_vec()));
        drop(raw);
        assert_eq!(b.recv().await.unwrap(), None);
    }
}
