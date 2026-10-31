//! The phone side: calls and events over one Noise IK connection.
use crate::frames::FrameIo;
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
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

/// Dial plus handshake must finish within this.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How often the connection checks for silence.
const IDLE_TICK: Duration = Duration::from_secs(5);

/// Connection tuning; the defaults suit a phone.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// Close the link when nothing (frame, ping or pong) was heard for this long. The host pings every 30 s.
    pub idle: Duration,
    /// A call without an answer by then fails with "call timed out" (it is not replayed).
    pub call_timeout: Duration,
    /// WebSocket path; tests point it at another version.
    pub path: String,
}

impl Default for ClientOptions {
    fn default() -> ClientOptions {
        ClientOptions {
            idle: Duration::from_secs(75),
            call_timeout: Duration::from_secs(60),
            path: crate::PROTOCOL_PATH.into(),
        }
    }
}

/// What the caller side asks of the connection task.
enum Out {
    Msg(Msg),
    /// Ping, and answer once anything is heard after now.
    Probe(oneshot::Sender<()>),
    Close,
}

type Reply = oneshot::Sender<Result<Value, String>>;
/// None once the connection is gone.
type Pending = Arc<Mutex<Option<HashMap<u64, Reply>>>>;

/// A live connection to the host.
pub struct Client {
    tx: mpsc::UnboundedSender<Out>,
    call_timeout: Duration,
    next: AtomicU64,
    pending: Pending,
    events: broadcast::Sender<(String, Value)>,
    closed: watch::Receiver<bool>,
}

impl Client {
    pub async fn connect(addr: &str, me: &Keypair, host: &[u8]) -> Result<Client> {
        Client::connect_with(addr, me, host, ClientOptions::default()).await
    }

    /// `connect` with custom tuning.
    pub async fn connect_with(
        addr: &str,
        me: &Keypair,
        host: &[u8],
        opts: ClientOptions,
    ) -> Result<Client> {
        let secure = tokio::time::timeout(CONNECT_TIMEOUT, async {
            noise::connect_ik(ws::dial_path(addr, &opts.path).await?, me, host).await
        })
        .await
        .map_err(|_| anyhow!("connect timed out"))??;
        Ok(Client::start(secure, opts))
    }

    /// Run the connection task over an established transport.
    pub(crate) fn start<F: FrameIo + 'static>(io: F, opts: ClientOptions) -> Client {
        let (tx, rx) = mpsc::unbounded_channel();
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (events, _) = broadcast::channel(64);
        let (closed_tx, closed) = watch::channel(false);
        tokio::spawn(run(
            io,
            rx,
            pending.clone(),
            events.clone(),
            closed_tx,
            opts.idle,
        ));
        Client {
            tx,
            call_timeout: opts.call_timeout,
            next: AtomicU64::new(1),
            pending,
            events,
            closed,
        }
    }

    /// One call; "disconnected" if the link drops before the answer, "call timed out" past the call timeout.
    pub async fn call(&self, call: &str, args: Value) -> Result<Value, String> {
        const GONE: &str = "disconnected";
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        match self.pending.lock().expect("pending lock").as_mut() {
            Some(map) => map.insert(id, reply),
            None => return Err(GONE.into()),
        };
        if self
            .tx
            .send(Out::Msg(Msg::Call {
                id,
                call: call.into(),
                args,
            }))
            .is_err()
        {
            return Err(GONE.into());
        }
        match tokio::time::timeout(self.call_timeout, answer).await {
            Ok(r) => r.unwrap_or_else(|_| Err(GONE.into())),
            Err(_) => {
                if let Some(m) = self.pending.lock().expect("pending lock").as_mut() {
                    m.remove(&id);
                }
                Err("call timed out".into())
            }
        }
    }

    /// Ping the host; true if anything is heard back within `within`.
    pub async fn probe(&self, within: Duration) -> bool {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Out::Probe(tx)).is_err() {
            return false;
        }
        matches!(tokio::time::timeout(within, rx).await, Ok(Ok(())))
    }

    /// Drop the link now; waiting calls fail with "disconnected".
    pub fn close(&self) {
        let _ = self.tx.send(Out::Close);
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

async fn run<F: FrameIo>(
    mut secure: F,
    mut rx: mpsc::UnboundedReceiver<Out>,
    pending: Pending,
    events: broadcast::Sender<(String, Value)>,
    closed: watch::Sender<bool>,
    idle: Duration,
) {
    let answer = |id: u64, r: Result<Value, String>| {
        let reply = pending
            .lock()
            .expect("pending lock")
            .as_mut()
            .and_then(|m| m.remove(&id));
        if let Some(reply) = reply {
            let _ = reply.send(r);
        }
    };
    let mut tick = tokio::time::interval(IDLE_TICK.min(idle / 3).max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Probes waiting for activity heard after the instant they asked.
    let mut probes: Vec<(Instant, oneshot::Sender<()>)> = vec![];
    let mut probe_tick = tokio::time::interval(Duration::from_millis(25));
    let heard_since = |s: &F, t: Instant| s.last_heard().is_some_and(|h| h > t);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if secure.last_heard().is_some_and(|h| h.elapsed() >= idle) {
                    break;
                }
            }
            _ = probe_tick.tick(), if !probes.is_empty() => {
                let (done, waiting): (Vec<_>, Vec<_>) = probes.drain(..).partition(|(t, _)| heard_since(&secure, *t));
                probes = waiting;
                for (_, p) in done {
                    let _ = p.send(());
                }
            }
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
                Some(Out::Msg(m)) => {
                    // Serializing a Msg cannot fail.
                    let v = serde_json::to_value(&m).unwrap_or_default();
                    if secure.send(&Frame::Json(v)).await.is_err() {
                        break;
                    }
                }
                Some(Out::Probe(p)) => {
                    let at = Instant::now();
                    if !matches!(tokio::time::timeout(IDLE_TICK, secure.ping()).await, Ok(Ok(()))) {
                        break;
                    }
                    probes.push((at, p));
                }
                Some(Out::Close) | None => break,
            },
        }
    }
    // Dropping the senders fails every waiting call with "disconnected".
    drop(pending.lock().expect("pending lock").take());
    let _ = closed.send(true);
}

/// What a pairing settled on.
#[derive(Debug, Clone, PartialEq)]
pub struct PairResult {
    pub host_name: String,
    /// The name the host stored this phone under; the host sanitizes what we sent.
    pub device_name: String,
}

/// Pair with the host in `code`. The connection closes afterwards.
pub async fn pair(code: &PairCode, me: &Keypair, device_name: &str) -> Result<PairResult> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut s = noise::connect_pair(ws::dial(&code.addr).await?, me, code).await?;
        let req = Msg::Pair {
            pair: PairRequest {
                device_name: device_name.into(),
            },
        };
        s.send(&Frame::Json(serde_json::to_value(req)?)).await?;
        match s.recv().await? {
            Some(Frame::Json(v)) => match serde_json::from_value::<Msg>(v) {
                Ok(Msg::Paired { paired }) => Ok(PairResult {
                    host_name: paired.host_name,
                    device_name: paired.device_name,
                }),
                _ => bail!("unexpected reply to pairing"),
            },
            _ => bail!("the host refused the pairing (expired or used code?)"),
        }
    })
    .await
    .map_err(|_| anyhow!("pairing timed out"))?
}
