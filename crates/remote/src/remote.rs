//! A connection to the host that comes back by itself.
use crate::client::{Client, ClientOptions, TermStream};
use crate::endpoint::{Endpoints, Via};
use crate::noise::Keypair;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, watch};

/// How long to wait between connection attempts: `first`, doubling, up to `max`.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub first: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Backoff {
        Backoff {
            first: Duration::from_secs(1),
            max: Duration::from_secs(30),
        }
    }
}

/// How long the last events of a closed link may still be forwarded.
const DRAIN: Duration = Duration::from_millis(200);
/// A kick while connected checks the link: no answer within this drops it.
const PROBE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Connecting,
    /// Live, directly or through the relay (fixed for the life of this connection).
    Connected(Via),
    Reconnecting {
        attempt: u32,
        /// Why the last attempt failed, when the relay said (host offline, busy).
        why: Option<String>,
    },
    /// The host turned us away (not paired, replayed handshake); retrying at the slowest pace.
    Refused(String),
    /// The host speaks another protocol version ("update the app"); retrying at the slowest pace.
    Incompatible(String),
}

impl Status {
    pub fn is_connected(&self) -> bool {
        matches!(self, Status::Connected(_))
    }
}

struct Inner {
    client: Mutex<Option<Arc<Client>>>,
    status: watch::Sender<Status>,
    events: broadcast::Sender<(String, Value)>,
    /// Bumped by `kick`.
    kick: watch::Sender<u64>,
    stop: watch::Sender<bool>,
}

pub struct Remote {
    inner: Arc<Inner>,
}

impl Remote {
    /// Keeps a connection to the host: backoff 1 s, doubling, max 30 s. A handshake refusal
    /// (unknown device) is `Refused` and keeps retrying at the max interval. Each attempt
    /// tries the direct address first, then the relay.
    pub fn start(eps: impl Into<Endpoints>, me: Keypair, host: Vec<u8>) -> Remote {
        Remote::start_with(eps, me, host, Backoff::default(), ClientOptions::default())
    }

    /// `start` with a custom backoff and connection tuning.
    pub fn start_with(
        eps: impl Into<Endpoints>,
        me: Keypair,
        host: Vec<u8>,
        backoff: Backoff,
        opts: ClientOptions,
    ) -> Remote {
        let inner = Arc::new(Inner {
            client: Mutex::new(None),
            status: watch::channel(Status::Connecting).0,
            events: broadcast::channel(64).0,
            kick: watch::channel(0).0,
            stop: watch::channel(false).0,
        });
        tokio::spawn(supervise(
            inner.clone(),
            eps.into(),
            me,
            host,
            backoff,
            opts,
        ));
        Remote { inner }
    }

    /// Forwards to the current connection; "disconnected" when there is none. Never queued or replayed.
    pub async fn call(&self, call: &str, args: Value) -> Result<Value, String> {
        match self.client() {
            Some(c) => c.call(call, args).await,
            None => Err("disconnected".into()),
        }
    }

    /// Attach on the current connection. Its stream ends with that connection; reattach once the
    /// status is `Connected` again.
    pub async fn term_attach(&self, id: &str, cols: u16, rows: u16) -> Result<TermStream, String> {
        match self.client() {
            Some(c) => c.term_attach(id, cols, rows).await,
            None => Err("disconnected".into()),
        }
    }

    /// Input for a session of the current connection; a session of an earlier connection is
    /// "disconnected" (the current client holds only its own).
    pub fn term_input(&self, session: u32, data: Vec<u8>) -> Result<(), String> {
        match self.client() {
            Some(c) => c.term_input(session, data),
            None => Err("disconnected".into()),
        }
    }

    /// Resize a session of the current connection.
    pub async fn term_resize(&self, session: u32, cols: u16, rows: u16) -> Result<(), String> {
        match self.client() {
            Some(c) => c.term_resize(session, cols, rows).await,
            None => Err("disconnected".into()),
        }
    }

    /// Detach a session of the current connection; its stream ends.
    pub async fn term_detach(&self, session: u32) -> Result<(), String> {
        match self.client() {
            Some(c) => c.term_detach(session).await,
            None => Err("disconnected".into()),
        }
    }

    fn client(&self) -> Option<Arc<Client>> {
        self.inner.client.lock().expect("client lock").clone()
    }

    /// Events from whichever connection is current.
    pub fn events(&self) -> broadcast::Receiver<(String, Value)> {
        self.inner.events.subscribe()
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.inner.status.subscribe()
    }

    /// How the current connection reaches the host; None while not connected.
    pub fn via(&self) -> Option<Via> {
        match *self.inner.status.borrow() {
            Status::Connected(via) => Some(via),
            _ => None,
        }
    }

    /// Reconnect now instead of waiting out the backoff (app resumed, network changed).
    /// While connected it probes the link and drops it if the host doesn't answer within 3 s.
    pub fn kick(&self) {
        self.inner.kick.send_modify(|n| *n += 1);
    }

    /// Ends the supervisor and drops the current connection.
    pub fn stop(&self) {
        self.inner.stop.send_replace(true);
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A failure that retrying soon won't fix, as the status to show: the host turned the device
/// away (unpaired, replayed handshake) or answers 426 to our protocol path. Anything else is
/// just a lost link.
fn lasting(e: &anyhow::Error) -> Option<Status> {
    for c in e.chain() {
        if let Some(r) = c.downcast_ref::<crate::ws::Refused>() {
            return Some(Status::Refused(refusal(&r.0).into()));
        }
    }
    crate::endpoint::upgrade_required(e).then(|| Status::Incompatible("update the app".into()))
}

/// What the relay said when it turned the attempt away, if it did.
fn relay_said(e: &anyhow::Error) -> Option<String> {
    e.chain()
        .find_map(|c| c.downcast_ref::<crate::ws::RelayClosed>())
        .map(|r| r.0.to_string())
}

/// The host's close reason as one of a fixed set: the peer's text is never shown verbatim.
fn refusal(reason: &str) -> &'static str {
    match reason {
        "unknown device" => "unknown device",
        "replayed handshake" => "replayed handshake",
        _ => "refused",
    }
}

async fn supervise(
    inner: Arc<Inner>,
    eps: Endpoints,
    me: Keypair,
    host: Vec<u8>,
    backoff: Backoff,
    opts: ClientOptions,
) {
    let mut stop = inner.stop.subscribe();
    let mut kick = inner.kick.subscribe();
    // Failed attempts in a row since the last live connection.
    let mut attempt: u32 = 0;
    loop {
        // A kick from before this attempt is already served by it.
        kick.borrow_and_update();
        let result = tokio::select! {
            _ = stop.wait_for(|s| *s) => break,
            // Kicked while connecting: start over at once.
            _ = kick.changed() => continue,
            r = Client::connect_endpoints(&eps, &me, &host, opts.clone()) => r,
        };
        let delay = match result {
            Ok((client, via)) => {
                let client = Arc::new(client);
                let mut rx = client.events();
                let events = inner.events.clone();
                let mut fwd = tokio::spawn(async move {
                    loop {
                        match rx.recv().await {
                            Ok(ev) => {
                                let _ = events.send(ev);
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(_) => break,
                        }
                    }
                });
                *inner.client.lock().expect("client lock") = Some(client.clone());
                inner.status.send_replace(Status::Connected(via));
                // (stopped, the probe found the link dead)
                let (stopped, dead) = loop {
                    tokio::select! {
                        _ = client.closed() => break (false, false),
                        _ = stop.wait_for(|s| *s) => break (true, false),
                        _ = kick.changed() => {}
                    }
                    let alive = tokio::select! {
                        a = client.probe(PROBE) => a,
                        _ = stop.wait_for(|s| *s) => break (true, false),
                    };
                    if !alive {
                        client.close();
                        break (false, true);
                    }
                };
                *inner.client.lock().expect("client lock") = None;
                // Let the forwarder deliver what is already queued, then end on Closed.
                drop(client);
                if tokio::time::timeout(DRAIN, &mut fwd).await.is_err() {
                    fwd.abort();
                }
                if stopped {
                    break;
                }
                // A kick has been served by the probe: forget it before announcing the retry.
                kick.borrow_and_update();
                attempt = 1;
                inner
                    .status
                    .send_replace(Status::Reconnecting { attempt, why: None });
                if dead {
                    Duration::ZERO
                } else {
                    backoff.first
                }
            }
            Err(e) => match lasting(&e) {
                Some(status) => {
                    attempt += 1;
                    inner.status.send_replace(status);
                    backoff.max
                }
                None => {
                    attempt += 1;
                    let why = relay_said(&e);
                    inner
                        .status
                        .send_replace(Status::Reconnecting { attempt, why });
                    backoff
                        .first
                        .saturating_mul(1 << (attempt - 1).min(16))
                        .min(backoff.max)
                }
            },
        };
        tokio::select! {
            _ = stop.wait_for(|s| *s) => break,
            _ = kick.changed() => {}
            _ = tokio::time::sleep(delay) => {}
        }
    }
    *inner.client.lock().expect("client lock") = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_reasons_are_a_fixed_set() {
        assert_eq!(refusal("unknown device"), "unknown device");
        assert_eq!(refusal("replayed handshake"), "replayed handshake");
        assert_eq!(refusal("click http://evil.example"), "refused");
        assert_eq!(refusal(""), "refused");
    }

    #[tokio::test]
    async fn stop_before_the_supervisor_runs_still_ends_it() {
        // Nothing listens on port 1, so the supervisor only ever fails to connect.
        let r = Remote::start("127.0.0.1:1".to_string(), Keypair::generate(), vec![0; 32]);
        let inner = Arc::downgrade(&r.inner);
        drop(r);
        let gone = tokio::time::timeout(Duration::from_secs(2), async {
            while inner.upgrade().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(gone.is_ok(), "the supervisor outlived its Remote");
    }

    #[tokio::test]
    async fn a_426_is_incompatible_and_retried_at_the_slowest_pace() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // A host that answers every upgrade with 426, counting the attempts.
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        tokio::spawn({
            let tries = tries.clone();
            async move {
                while let Ok((mut c, _)) = l.accept().await {
                    tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = c.read(&mut buf).await;
                    let body = "update the app";
                    let resp = format!("HTTP/1.1 426 Upgrade Required\r\nUpgrade: websocket\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                    let _ = c.write_all(resp.as_bytes()).await;
                }
            }
        });
        let backoff = Backoff {
            first: Duration::from_millis(20),
            max: Duration::from_secs(30),
        };
        let r = Remote::start_with(
            addr,
            Keypair::generate(),
            vec![0; 32],
            backoff,
            ClientOptions::default(),
        );
        let mut st = r.status();
        tokio::time::timeout(
            Duration::from_secs(5),
            st.wait_for(|s| *s == Status::Incompatible("update the app".into())),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            tries.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "no fast retries"
        );
        r.stop();
    }
}
