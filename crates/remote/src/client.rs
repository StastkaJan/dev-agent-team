//! The phone side: calls and events over one Noise IK connection.
use crate::msg::{Msg, PairRequest};
use crate::noise::{self, Keypair};
use crate::pair::PairCode;
use crate::wire::Frame;
use crate::ws;
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

/// Dial plus handshake must finish within this.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

type Reply = oneshot::Sender<Result<Value, String>>;
/// None once the connection is gone.
type Pending = Arc<Mutex<Option<HashMap<u64, Reply>>>>;

/// A live connection to the host.
pub struct Client {
    tx: mpsc::UnboundedSender<Msg>,
    next: AtomicU64,
    pending: Pending,
    events: broadcast::Sender<(String, Value)>,
    closed: watch::Receiver<bool>,
}

impl Client {
    pub async fn connect(addr: &str, me: &Keypair, host: &[u8]) -> Result<Client> {
        let secure = tokio::time::timeout(CONNECT_TIMEOUT, async {
            noise::connect_ik(ws::dial(addr).await?, me, host).await
        })
        .await
        .map_err(|_| anyhow!("connect timed out"))??;
        let (tx, rx) = mpsc::unbounded_channel();
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (events, _) = broadcast::channel(64);
        let (closed_tx, closed) = watch::channel(false);
        tokio::spawn(run(secure, rx, pending.clone(), events.clone(), closed_tx));
        Ok(Client { tx, next: AtomicU64::new(1), pending, events, closed })
    }

    /// One call; "disconnected" if the link drops before the answer.
    pub async fn call(&self, call: &str, args: Value) -> Result<Value, String> {
        const GONE: &str = "disconnected";
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        match self.pending.lock().expect("pending lock").as_mut() {
            Some(map) => map.insert(id, reply),
            None => return Err(GONE.into()),
        };
        if self.tx.send(Msg::Call { id, call: call.into(), args }).is_err() {
            return Err(GONE.into());
        }
        answer.await.unwrap_or_else(|_| Err(GONE.into()))
    }

    /// Host events (name, payload), from now on.
    pub fn events(&self) -> broadcast::Receiver<(String, Value)> {
        self.events.subscribe()
    }

    /// Resolves when the link is gone.
    pub async fn closed(&self) {
        let _ = self.closed.clone().wait_for(|c| *c).await;
    }
}

async fn run<L: noise::Link>(
    mut secure: noise::Secure<L>,
    mut rx: mpsc::UnboundedReceiver<Msg>,
    pending: Pending,
    events: broadcast::Sender<(String, Value)>,
    closed: watch::Sender<bool>,
) {
    let answer = |id: u64, r: Result<Value, String>| {
        let reply = pending.lock().expect("pending lock").as_mut().and_then(|m| m.remove(&id));
        if let Some(reply) = reply {
            let _ = reply.send(r);
        }
    };
    loop {
        tokio::select! {
            f = secure.recv() => match f {
                Ok(Some(Frame::Json(v))) => match serde_json::from_value::<Msg>(v) {
                    Ok(Msg::Ok { id, ok }) => answer(id, Ok(ok)),
                    Ok(Msg::Err { id, err }) => answer(id, Err(err)),
                    Ok(Msg::Event { event, payload }) => { let _ = events.send((event, payload)); }
                    // Unknown messages from a newer host are skipped.
                    _ => {}
                },
                Ok(Some(Frame::Term { .. })) => {}
                Ok(None) | Err(_) => break,
            },
            m = rx.recv() => match m {
                Some(m) => {
                    // Serializing a Msg cannot fail.
                    let v = serde_json::to_value(&m).unwrap_or_default();
                    if secure.send(&Frame::Json(v)).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
        }
    }
    // Dropping the senders fails every waiting call with "disconnected".
    drop(pending.lock().expect("pending lock").take());
    let _ = closed.send(true);
}

/// Pair with the host in `code`; returns the host's name. The connection closes afterwards.
pub async fn pair(code: &PairCode, me: &Keypair, device_name: &str) -> Result<String> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut s = noise::connect_pair(ws::dial(&code.addr).await?, me, code).await?;
        let req = Msg::Pair { pair: PairRequest { device_name: device_name.into() } };
        s.send(&Frame::Json(serde_json::to_value(req)?)).await?;
        match s.recv().await? {
            Some(Frame::Json(v)) => match serde_json::from_value::<Msg>(v) {
                Ok(Msg::Paired { paired }) => Ok(paired.host_name),
                _ => bail!("unexpected reply to pairing"),
            },
            _ => bail!("the host refused the pairing (expired or used code?)"),
        }
    })
    .await
    .map_err(|_| anyhow!("pairing timed out"))?
}
