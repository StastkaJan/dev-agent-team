//! The phone side: calls and events over one Noise IK connection.
use crate::endpoint::{self, Endpoints, Via};
use crate::frames::FrameIo;
use crate::msg::{Msg, PairRequest};
use crate::noise::{self, Keypair, Purpose};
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
/// How often the connection checks for silence.
const IDLE_TICK: Duration = Duration::from_secs(5);

/// Connection tuning; the defaults suit a phone.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// Close the link when no message from the host decrypted for this long (WS pings and pongs
    /// don't count: a relay answers those itself). The host sends an encrypted ping every 30 s.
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
    /// Terminal input for a session.
    Term(u32, Vec<u8>),
    /// An encrypted `Ping`; answered when its `Pong` comes back.
    Probe(oneshot::Sender<()>),
    Close,
}

/// Who waits for an answer.
enum Reply {
    Call(oneshot::Sender<Result<Value, String>>),
    /// A `term_attach`: the connection task opens the output stream as the answer arrives, so
    /// no output that follows it is lost.
    Attach(oneshot::Sender<Result<TermStream, String>>),
    /// A `term_attach` whose caller timed out: if it succeeds after all, detach it again.
    Abandoned,
}
/// None once the connection is gone.
type Pending = Arc<Mutex<Option<HashMap<u64, Reply>>>>;
/// Output streams by session; dropping a sender ends its stream. Shared with `Client`, so it
/// only ever names sessions of its own connection; emptied when the connection goes.
type Streams = Arc<Mutex<HashMap<u32, mpsc::UnboundedSender<Vec<u8>>>>>;

/// What the connection task shares with its `Client`.
struct Shared {
    /// The next call id.
    next: Arc<AtomicU64>,
    pending: Pending,
    streams: Streams,
}

/// One attachment's output; it ends on `term-detached` or when the connection goes.
pub struct TermStream {
    pub session: u32,
    pub output: mpsc::UnboundedReceiver<Vec<u8>>,
}

const GONE: &str = "disconnected";

/// A live connection to the host.
pub struct Client {
    tx: mpsc::UnboundedSender<Out>,
    call_timeout: Duration,
    next: Arc<AtomicU64>,
    pending: Pending,
    streams: Streams,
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
            noise::connect_ik(ws::dial_path(addr, &opts.path).await?, me, host, Purpose::Phone).await
        })
        .await
        .map_err(|_| anyhow!("connect timed out"))??;
        Ok(Client::start(secure, opts))
    }

    /// Connect over the first endpoint that completes the handshake: direct, then the
    /// relay. Says which.
    pub async fn connect_endpoints(
        eps: &Endpoints,
        me: &Keypair,
        host: &[u8],
        opts: ClientOptions,
    ) -> Result<(Client, Via)> {
        let (secure, via) = tokio::time::timeout(CONNECT_TIMEOUT, async {
            endpoint::connect(eps, &opts.path, |link| noise::connect_ik(link, me, host, Purpose::Phone)).await
        })
        .await
        .map_err(|_| anyhow!("connect timed out"))??;
        Ok((Client::start(secure, opts), via))
    }

    /// Run the connection task over an established transport.
    pub(crate) fn start<F: FrameIo + 'static>(io: F, opts: ClientOptions) -> Client {
        let (tx, rx) = mpsc::unbounded_channel();
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (events, _) = broadcast::channel(64);
        let (closed_tx, closed) = watch::channel(false);
        let next = Arc::new(AtomicU64::new(1));
        let streams = Streams::default();
        let shared = Shared {
            next: next.clone(),
            pending: pending.clone(),
            streams: streams.clone(),
        };
        tokio::spawn(run(
            io,
            rx,
            shared,
            events.clone(),
            closed_tx,
            opts.idle,
        ));
        Client {
            tx,
            call_timeout: opts.call_timeout,
            next,
            pending,
            streams,
            events,
            closed,
        }
    }

    /// One call; "disconnected" if the link drops before the answer, "call timed out" past the call timeout.
    pub async fn call(&self, call: &str, args: Value) -> Result<Value, String> {
        let (reply, answer) = oneshot::channel();
        self.request(call, args, Reply::Call(reply), answer).await
    }

    /// Attach to terminal `id`. The stream carries its output from the first redraw on.
    pub async fn term_attach(&self, id: &str, cols: u16, rows: u16) -> Result<TermStream, String> {
        let (reply, answer) = oneshot::channel();
        let args = serde_json::json!({ "id": id, "cols": cols, "rows": rows });
        self.request("term_attach", args, Reply::Attach(reply), answer)
            .await
    }

    /// Detach a session: its output stream ends now (the connection task drops it as the call
    /// goes out; the host sends no `term-detached` for this), then the host drops the attachment.
    pub async fn term_detach(&self, session: u32) -> Result<(), String> {
        self.holds(session)?;
        self.call("term_detach", serde_json::json!({ "session": session }))
            .await
            .map(|_| ())
    }

    /// Resize an attached session.
    pub async fn term_resize(&self, session: u32, cols: u16, rows: u16) -> Result<(), String> {
        self.holds(session)?;
        let args = serde_json::json!({ "session": session, "cols": cols, "rows": rows });
        self.call("term_resize", args).await.map(|_| ())
    }

    /// Keystrokes for an attached session.
    pub fn term_input(&self, session: u32, data: Vec<u8>) -> Result<(), String> {
        self.holds(session)?;
        self.tx
            .send(Out::Term(session, data))
            .map_err(|_| GONE.to_string())
    }

    /// The session calls name only this connection's live streams: a number from an earlier
    /// connection is "disconnected", never sent where it might mean another attachment.
    fn holds(&self, session: u32) -> Result<(), String> {
        if self.streams.lock().expect("streams lock").contains_key(&session) {
            Ok(())
        } else {
            Err(GONE.into())
        }
    }

    async fn request<T>(
        &self,
        call: &str,
        args: Value,
        reply: Reply,
        answer: oneshot::Receiver<Result<T, String>>,
    ) -> Result<T, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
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
                    if let Some(Reply::Attach(_)) = m.remove(&id) {
                        m.insert(id, Reply::Abandoned);
                    }
                }
                Err("call timed out".into())
            }
        }
    }

    /// Ping the host inside the encrypted channel; true if its `Pong` comes back within
    /// `within` (only the host itself can answer, never a relay).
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

    /// Whether the link is gone already.
    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Resolves when the link is gone.
    pub async fn closed(&self) {
        let _ = self.closed.clone().wait_for(|c| *c).await;
    }
}

async fn run<F: FrameIo>(
    mut secure: F,
    mut rx: mpsc::UnboundedReceiver<Out>,
    shared: Shared,
    events: broadcast::Sender<(String, Value)>,
    closed: watch::Sender<bool>,
    idle: Duration,
) {
    let Shared {
        next,
        pending,
        streams,
    } = shared;
    let terms = || streams.lock().expect("streams lock");
    // Some(session): an attachment nobody waits for any more, to be detached again.
    let answer = |id: u64, r: Result<Value, String>| -> Option<u32> {
        let reply = pending
            .lock()
            .expect("pending lock")
            .as_mut()
            .and_then(|m| m.remove(&id));
        match reply {
            Some(Reply::Call(reply)) => {
                let _ = reply.send(r);
                None
            }
            Some(Reply::Attach(reply)) => {
                let r = r.and_then(|v| session_of(&v));
                let r = r.map(|session| {
                    let (tx, output) = mpsc::unbounded_channel();
                    terms().insert(session, tx);
                    TermStream { session, output }
                });
                // The caller dropped its future before the answer came.
                match reply.send(r) {
                    Err(Ok(gone)) => {
                        terms().remove(&gone.session);
                        Some(gone.session)
                    }
                    _ => None,
                }
            }
            Some(Reply::Abandoned) => r.ok().and_then(|v| session_of(&v).ok()),
            None => None,
        }
    };
    // A detach of our own: a fresh id with no pending entry, so its answer is ignored.
    let detach = |session: u32| {
        let m = Msg::Call {
            id: next.fetch_add(1, Ordering::Relaxed),
            call: "term_detach".into(),
            args: serde_json::json!({ "session": session }),
        };
        // Serializing a Msg cannot fail.
        Frame::Json(serde_json::to_value(&m).unwrap_or_default())
    };
    let mut tick = tokio::time::interval(IDLE_TICK.min(idle / 3).max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Probes waiting for the host's `Pong` to their `Ping` number (answers come in order).
    let mut probes: Vec<(u64, oneshot::Sender<()>)> = vec![];
    let mut probe_seq: u64 = 0;
    loop {
        tokio::select! {
            // Over Noise this is the last message that decrypted: WS pongs (which a relay
            // answers itself) don't count.
            _ = tick.tick() => {
                if secure.last_heard().is_some_and(|h| h.elapsed() >= idle) {
                    break;
                }
            }
            f = secure.recv() => match f {
                Ok(Some(Frame::Json(v))) => match serde_json::from_value::<Msg>(v) {
                    Ok(Msg::Ok { id, ok }) => {
                        if let Some(session) = answer(id, Ok(ok)) {
                            if secure.send(&detach(session)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(Msg::Err { id, err }) => {
                        answer(id, Err(err));
                    }
                    Ok(Msg::Ping { ping }) => {
                        let pong = json_frame(&Msg::Pong { pong: ping });
                        if !matches!(tokio::time::timeout(IDLE_TICK, secure.send(&pong)).await, Ok(Ok(()))) {
                            break;
                        }
                    }
                    Ok(Msg::Pong { pong }) => {
                        let (done, waiting): (Vec<_>, Vec<_>) = probes.drain(..).partition(|(n, _)| *n <= pong);
                        probes = waiting;
                        for (_, p) in done {
                            let _ = p.send(());
                        }
                    }
                    Ok(Msg::Event { event, payload }) => {
                        let detached = (event == "term-detached")
                            .then(|| payload.get("session").and_then(Value::as_u64))
                            .flatten();
                        // The event is out before the stream ends: whoever sees the end finds it.
                        let _ = events.send((event, payload));
                        if let Some(n) = detached {
                            terms().remove(&(n as u32));
                        }
                    }
                    // Unknown messages from a newer host are skipped.
                    _ => {}
                },
                Ok(Some(Frame::Term { session, data })) => {
                    // A stream nobody reads any more is detached here, then forgotten: its
                    // owner's own term_detach would find the session gone and never go out.
                    let unread = terms().get(&session).is_some_and(|t| t.send(data).is_err());
                    if unread {
                        let sent = secure.send(&detach(session)).await;
                        terms().remove(&session);
                        if sent.is_err() {
                            break;
                        }
                    }
                }
                Ok(Some(Frame::Stream(_))) => {
                    eprintln!("dat-remote: unexpected stream frame from the host; closing");
                    break;
                }
                Ok(None) | Err(_) => break,
            },
            m = rx.recv() => match m {
                Some(Out::Msg(m)) => {
                    // A detach answers no event: end the stream here.
                    if let Msg::Call { call, args, .. } = &m {
                        if call == "term_detach" {
                            if let Some(n) = args.get("session").and_then(Value::as_u64) {
                                terms().remove(&(n as u32));
                            }
                        }
                    }
                    // Serializing a Msg cannot fail.
                    let v = serde_json::to_value(&m).unwrap_or_default();
                    if secure.send(&Frame::Json(v)).await.is_err() {
                        break;
                    }
                }
                Some(Out::Term(session, data)) => {
                    if secure.send(&Frame::Term { session, data }).await.is_err() {
                        break;
                    }
                }
                Some(Out::Probe(p)) => {
                    probe_seq += 1;
                    let ping = json_frame(&Msg::Ping { ping: probe_seq });
                    if !matches!(tokio::time::timeout(IDLE_TICK, secure.send(&ping)).await, Ok(Ok(()))) {
                        break;
                    }
                    probes.push((probe_seq, p));
                }
                Some(Out::Close) | None => break,
            },
        }
    }
    // Dropping the senders fails every waiting call with "disconnected" and ends every stream.
    drop(pending.lock().expect("pending lock").take());
    let all = std::mem::take(&mut *terms());
    drop(all);
    let _ = closed.send(true);
}

fn json_frame(m: &Msg) -> Frame {
    // Serializing a Msg cannot fail.
    Frame::Json(serde_json::to_value(m).unwrap_or_default())
}

fn session_of(v: &Value) -> Result<u32, String> {
    v.get("session")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "bad term_attach answer".to_string())
}

/// What a pairing settled on.
#[derive(Debug, Clone, PartialEq)]
pub struct PairResult {
    pub host_name: String,
    /// The name the host stored this phone under; the host sanitizes what we sent.
    pub device_name: String,
}

/// Pair with the host in `code` (direct, else through its relay). The connection closes afterwards.
pub async fn pair(code: &PairCode, me: &Keypair, device_name: &str) -> Result<PairResult> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let (mut s, _) = endpoint::connect(&code.endpoints(), crate::PROTOCOL_PATH, |link| {
            noise::connect_pair(link, me, code)
        })
        .await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::Plain;
    use crate::testlink::pipe;

    /// The next call the host side receives: (id, name, args).
    async fn next_call<F: FrameIo>(host: &mut F) -> (u64, String, Value) {
        match host.recv().await.unwrap() {
            Some(Frame::Json(v)) => match serde_json::from_value::<Msg>(v).unwrap() {
                Msg::Call { id, call, args } => (id, call, args),
                _ => panic!("not a call"),
            },
            _ => panic!("not a call"),
        }
    }

    async fn answer<F: FrameIo>(host: &mut F, id: u64, ok: Value) {
        let v = serde_json::to_value(Msg::Ok { id, ok }).unwrap();
        host.send(&Frame::Json(v)).await.unwrap();
    }

    #[tokio::test]
    async fn term_detach_ends_the_stream_without_an_event() {
        let (a, b) = pipe();
        let cl = Arc::new(Client::start(Plain::new(a), ClientOptions::default()));
        let mut host = Plain::new(b);
        let attaching = tokio::spawn({
            let cl = cl.clone();
            async move { cl.term_attach("dat-1", 80, 24).await }
        });
        let (id, call, _) = next_call(&mut host).await;
        assert_eq!(call, "term_attach");
        answer(&mut host, id, serde_json::json!({ "session": 4 })).await;
        let mut st = attaching.await.unwrap().unwrap();
        host.send(&Frame::Term {
            session: 4,
            data: b"hi".to_vec(),
        })
        .await
        .unwrap();
        assert_eq!(st.output.recv().await.unwrap(), b"hi");
        let detaching = tokio::spawn({
            let cl = cl.clone();
            async move { cl.term_detach(4).await }
        });
        let (id, call, args) = next_call(&mut host).await;
        assert_eq!(call, "term_detach");
        assert_eq!(args, serde_json::json!({ "session": 4 }));
        let ended = tokio::time::timeout(Duration::from_secs(2), st.output.recv()).await;
        assert_eq!(ended.expect("the stream ends on detach"), None);
        answer(&mut host, id, Value::Null).await;
        detaching.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_stream_frame_from_the_host_ends_the_connection() {
        let (a, b) = pipe();
        let cl = Client::start(Plain::new(a), ClientOptions::default());
        let mut host = Plain::new(b);
        host.send(&Frame::Stream(vec![1])).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), cl.closed())
            .await
            .expect("the client ends the connection");
        assert!(cl.is_closed());
    }

    #[tokio::test]
    async fn sessions_the_client_does_not_hold_are_refused() {
        let (a, b) = pipe();
        let cl = Client::start(Plain::new(a), ClientOptions::default());
        let gone = |e: Result<(), String>| assert_eq!(e.unwrap_err(), GONE);
        gone(cl.term_input(7, b"x".to_vec()));
        gone(cl.term_resize(7, 80, 24).await);
        gone(cl.term_detach(7).await);
        // Nothing went out for them.
        let mut host = Plain::new(b);
        cl.close();
        assert!(matches!(host.recv().await, Ok(None) | Err(_)));
    }
}
