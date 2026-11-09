//! `serve`'s admission of requests (slow bodies and floods): a body must arrive within `body_read_timeout`; the
//! requests served at once are capped in all and per source IP, and the relay's two endpoints, with the relay
//! key, pass outside both caps so a flood can never hold off the relay's admission fetch.
use crate::api::{self, Fail};
use crate::rules::Refusal;
use crate::{relay, wire, Limits};
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::header;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hyper::body::{Frame, SizeHint};
use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The source IP of a connection, set on each of its requests.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Peer(pub IpAddr);

/// Set when a request's body didn't arrive within `body_read_timeout` (the body extractor answers 408).
#[derive(Clone, Default)]
pub(crate) struct BodyTimedOut(Arc<AtomicBool>);

impl BodyTimedOut {
    pub(crate) fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// No `Debug`: it holds the relay key.
pub(crate) struct Gate {
    relay_key: Option<Arc<str>>,
    /// `max_connections` requests at once, the relay's excepted.
    general: Arc<Semaphore>,
    per_ip: Mutex<HashMap<IpAddr, usize>>,
    max_per_ip: usize,
    trusted_proxies: Vec<IpAddr>,
    body_read_timeout: Duration,
}

impl Gate {
    pub(crate) fn new(relay_key: Option<String>, limits: &Limits) -> Arc<Gate> {
        Arc::new(Gate {
            relay_key: relay_key.map(Arc::from),
            general: Arc::new(Semaphore::new(limits.max_connections.max(1))),
            per_ip: Mutex::new(HashMap::new()),
            max_per_ip: limits.max_per_ip.max(1),
            trusted_proxies: limits.trusted_proxies.clone(),
            body_read_timeout: limits.body_read_timeout,
        })
    }

    /// One of the relay's endpoints, with the relay key.
    fn is_relay(&self, req: &Request) -> bool {
        let path = req.uri().path();
        let Some(key) = &self.relay_key else {
            return false;
        };
        (path == wire::ADMISSION_PATH || path == wire::USAGE_PATH)
            && relay::key_ok(key, &api::bearer_token(req.headers()))
    }

    /// The client IP: the TCP peer, or, when that is a trusted proxy, the last `X-Forwarded-For` entry (the one
    /// the proxy appended; earlier entries come from the client). A trusted proxy's request without a parseable
    /// last entry counts as the proxy's own.
    fn client_ip(&self, req: &Request) -> Option<IpAddr> {
        let peer = req.extensions().get::<Peer>()?.0;
        if !self.trusted_proxies.contains(&peer) {
            return Some(peer);
        }
        let last = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .and_then(|v| v.trim().parse().ok());
        Some(last.unwrap_or(peer))
    }

    /// A slot for a request from `ip`, or None when the service or that IP is at its cap.
    fn admit(self: &Arc<Gate>, ip: Option<IpAddr>) -> Option<Admitted> {
        let permit = self.general.clone().try_acquire_owned().ok()?;
        if let Some(ip) = ip {
            let mut m = self.per_ip.lock().unwrap_or_else(|e| e.into_inner());
            let n = m.entry(ip).or_insert(0);
            if *n >= self.max_per_ip {
                return None;
            }
            *n += 1;
        }
        Some(Admitted {
            gate: self.clone(),
            ip,
            _permit: permit,
        })
    }
}

/// A request's slot; given back on drop.
struct Admitted {
    gate: Arc<Gate>,
    ip: Option<IpAddr>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        let Some(ip) = self.ip else { return };
        let mut m = self.gate.per_ip.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                m.remove(&ip);
            }
        }
    }
}

/// The middleware: the relay's requests pass; any other takes a slot or gets 503 and the connection closes.
/// Every body is read against `body_read_timeout`.
pub(crate) async fn admit(gate: Arc<Gate>, mut req: Request, next: Next) -> Response {
    let _slot = if gate.is_relay(&req) {
        None
    } else {
        match gate.admit(gate.client_ip(&req)) {
            Some(slot) => Some(slot),
            None => {
                let mut r = Fail(Refusal {
                    status: 503,
                    code: "busy",
                    message: "too many requests at once; try again shortly".into(),
                    live: Vec::new(),
                })
                .into_response();
                r.headers_mut().insert(
                    header::CONNECTION,
                    header::HeaderValue::from_static("close"),
                );
                return r;
            }
        }
    };
    let flag = BodyTimedOut::default();
    req.extensions_mut().insert(flag.clone());
    let req = req.map(|inner| {
        Body::new(TimedBody {
            inner,
            deadline: Box::pin(tokio::time::sleep(gate.body_read_timeout)),
            timed_out: flag,
        })
    });
    next.run(req).await
}

/// A request body that fails once its deadline passes.
struct TimedBody {
    inner: Body,
    deadline: Pin<Box<tokio::time::Sleep>>,
    timed_out: BodyTimedOut,
}

impl hyper::body::Body for TimedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        if let Poll::Ready(frame) = Pin::new(&mut this.inner).poll_frame(cx) {
            return Poll::Ready(frame);
        }
        if this.deadline.as_mut().poll(cx).is_ready() {
            this.timed_out.0.store(true, Ordering::SeqCst);
            return Poll::Ready(Some(Err(axum::Error::new(
                "the request body took too long",
            ))));
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
