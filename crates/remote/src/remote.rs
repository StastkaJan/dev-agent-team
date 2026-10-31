//! A connection to the host that comes back by itself.
use crate::client::Client;
use crate::noise::Keypair;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, watch, Notify};

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Connecting,
    Connected,
    Reconnecting { attempt: u32 },
    /// The host turned us away (not paired); retrying at the slowest pace.
    Refused(String),
}

struct Inner {
    client: Mutex<Option<Arc<Client>>>,
    status: watch::Sender<Status>,
    events: broadcast::Sender<(String, Value)>,
    kick: Notify,
    stop: watch::Sender<bool>,
}

pub struct Remote {
    inner: Arc<Inner>,
}

impl Remote {
    /// Keeps a connection to the host: backoff 1 s, doubling, max 30 s. A handshake refusal
    /// (unknown device) is `Refused` and keeps retrying at the max interval.
    pub fn start(addr: String, me: Keypair, host: Vec<u8>) -> Remote {
        let inner = Arc::new(Inner {
            client: Mutex::new(None),
            status: watch::channel(Status::Connecting).0,
            events: broadcast::channel(64).0,
            kick: Notify::new(),
            stop: watch::channel(false).0,
        });
        tokio::spawn(supervise(inner.clone(), addr, me, host));
        Remote { inner }
    }

    /// Forwards to the current connection; "disconnected" when there is none. Never queued or replayed.
    pub async fn call(&self, call: &str, args: Value) -> Result<Value, String> {
        let client = self.inner.client.lock().expect("client lock").clone();
        match client {
            Some(c) => c.call(call, args).await,
            None => Err("disconnected".into()),
        }
    }

    /// Events from whichever connection is current.
    pub fn events(&self) -> broadcast::Receiver<(String, Value)> {
        self.inner.events.subscribe()
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.inner.status.subscribe()
    }

    /// Reconnect now instead of waiting out the backoff (app resumed, network changed).
    pub fn kick(&self) {
        self.inner.kick.notify_waiters();
    }

    /// Ends the supervisor and drops the current connection.
    pub fn stop(&self) {
        let _ = self.inner.stop.send(true);
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A refusal shows as "unknown device", or as the host dropping the link during the handshake
/// (a reset without close, or a clean close).
fn refused(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}");
    m.contains("unknown device") || m.contains("closed during handshake") || m.contains("reset without closing handshake")
}

async fn supervise(inner: Arc<Inner>, addr: String, me: Keypair, host: Vec<u8>) {
    let mut stop = inner.stop.subscribe();
    // Failed attempts in a row since the last live connection.
    let mut attempt: u32 = 0;
    loop {
        let result = tokio::select! {
            _ = stop.wait_for(|s| *s) => break,
            r = Client::connect(&addr, &me, &host) => r,
        };
        let delay = match result {
            Ok(client) => {
                let client = Arc::new(client);
                let mut rx = client.events();
                let events = inner.events.clone();
                let fwd = tokio::spawn(async move {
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
                let _ = inner.status.send(Status::Connected);
                let stopped = tokio::select! {
                    _ = client.closed() => false,
                    _ = stop.wait_for(|s| *s) => true,
                };
                *inner.client.lock().expect("client lock") = None;
                fwd.abort();
                if stopped {
                    break;
                }
                attempt = 1;
                let _ = inner.status.send(Status::Reconnecting { attempt });
                MIN_BACKOFF
            }
            Err(e) if refused(&e) => {
                attempt += 1;
                let _ = inner.status.send(Status::Refused(format!("{e:#}")));
                MAX_BACKOFF
            }
            Err(_) => {
                attempt += 1;
                let _ = inner.status.send(Status::Reconnecting { attempt });
                MIN_BACKOFF.saturating_mul(1 << (attempt - 1).min(5)).min(MAX_BACKOFF)
            }
        };
        // Armed before sleeping so a kick between the status change and the wait is not lost.
        let kicked = inner.kick.notified();
        tokio::pin!(kicked);
        kicked.as_mut().enable();
        tokio::select! {
            _ = stop.wait_for(|s| *s) => break,
            _ = &mut kicked => {}
            _ = tokio::time::sleep(delay) => {}
        }
    }
    *inner.client.lock().expect("client lock") = None;
}
