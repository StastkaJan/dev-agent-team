//! An in-memory `Link` pair for unit tests.
use crate::noise::Link;
use tokio::sync::mpsc;

pub(crate) struct Mem {
    pub(crate) tx: mpsc::UnboundedSender<Vec<u8>>,
    pub(crate) rx: mpsc::UnboundedReceiver<Vec<u8>>,
}

impl Link for Mem {
    async fn send(&mut self, m: Vec<u8>) -> anyhow::Result<()> {
        self.tx.send(m).map_err(|_| anyhow::anyhow!("closed"))
    }
    async fn recv(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.rx.recv().await)
    }
}

/// Two connected ends.
pub(crate) fn pipe() -> (Mem, Mem) {
    let (a, b) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
    (Mem { tx: a.0, rx: b.1 }, Mem { tx: b.0, rx: a.1 })
}
