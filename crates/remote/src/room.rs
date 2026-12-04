//! The owner side of a dat-relay room: keep the control socket up, report its state, and
//! dial a data socket for each connection the relay announces. The phone host uses it with
//! the old paths; worker connectors use it with the new ones.

use anyhow::{anyhow, Result};
use serde_json::Value;
use std::time::{Duration, Instant};

/// Dialing the relay (control or data socket) must finish within this.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Which relay paths a room owner uses. The phone host keeps the old family, so it works
/// against relays older than the aliases; worker connectors use the new one (spec §6.4).
#[derive(Clone, Copy, Debug)]
pub struct Paths {
    pub control: &'static str,
    pub data_prefix: &'static str,
}

pub const HOST_PATHS: Paths = Paths {
    control: "/v1/host",
    data_prefix: "/v1/host/",
};
pub const ROOM_PATHS: Paths = Paths {
    control: "/v1/room",
    data_prefix: "/v1/room/",
};

/// What the owner loop reports; the caller formats and de-duplicates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The relay registered the room (it pinged right after the upgrade).
    Connected,
    /// The control socket ended without a close frame (error, EOF, silence); `registered`
    /// says whether the relay had registered the room first.
    Ended { registered: bool, why: String },
    /// The relay closed the control socket with a close frame; `registered` says whether
    /// it had registered the room first.
    Closed {
        code: u16,
        reason: String,
        registered: bool,
    },
    /// The dial or upgrade failed.
    Unreachable(String),
}

/// A room owner: where the relay is, how to authenticate to it, and the loop's tuning.
pub struct Owner {
    /// `ws://host:port[/prefix]`, without a trailing slash.
    pub url: String,
    /// Request headers on every socket (the room secret travels here, never in the path:
    /// proxies log request lines).
    pub headers: Vec<(String, String)>,
    pub paths: Paths,
    /// Ping the relay this often; a registered session that lasted this long is stable.
    pub ping_every: Duration,
    /// Leave a relay silent for this long.
    pub idle_after: Duration,
    /// A ping not sent within this ends the session.
    pub write_timeout: Duration,
    pub backoff_first: Duration,
    pub backoff_max: Duration,
    /// Close codes that mean "configuration error": retried at backoff_max at once
    /// (phone host: 4400, 4403, 4409).
    pub slow_codes: Vec<u16>,
    /// Close codes with a fixed retry pause (worker connectors: 4411 5 min, 4412 60 s); checked before
    /// `slow_codes`, and the doubling backoff is left as it was.
    pub code_pauses: Vec<(u16, Duration)>,
    /// `(code, pause, until)`: before `until`, a close with `code` waits `pause` in place of its
    /// `code_pauses` one (worker connectors: 4411 every 15 s for 2 min after the token was set,
    /// while the relay may not know the new token yet).
    pub early_pauses: Vec<(u16, Duration, Instant)>,
}

pub type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How a control session ended. `registered`: the relay pinged, so it took the room.
/// `stable`: and the session lasted at least one keepalive period.
enum ControlEnd {
    /// The relay sent a close frame.
    Closed {
        code: u16,
        reason: String,
        registered: bool,
        stable: bool,
    },
    Ended {
        registered: bool,
        stable: bool,
        why: String,
    },
}

impl Owner {
    async fn dial(&self, path: &str) -> Result<Ws> {
        let url = format!("{}{path}", self.url);
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        tokio::time::timeout(DIAL_TIMEOUT, crate::ws::dial_url(&url, &headers))
            .await
            .map_err(|_| anyhow!("timed out"))?
    }

    /// Dial the data socket for an announced connection (10 s limit), same headers.
    pub async fn dial_data(&self, id: &str) -> Result<Ws> {
        self.dial(&format!("{}{id}", self.paths.data_prefix)).await
    }

    /// Keep the control socket up until the future is dropped, reconnecting with backoff
    /// (backoff_first, doubling to backoff_max), and hand every connection the relay announces
    /// to `incoming`. The backoff resets only after a stable session (the relay registered the
    /// room and it lasted a keepalive period); a relay that refuses the socket, or drops it at
    /// once, is retried ever more slowly, and a close with one of `slow_codes` (a refused
    /// secret, a room the relay doesn't allow, a takeover by another owner) at the slowest
    /// pace; a close with one of `code_pauses` waits exactly its pause (an `early_pauses` one
    /// before its instant). Never reports the
    /// headers: the secret travels only in them.
    pub async fn run(&self, mut incoming: impl FnMut(String), mut event: impl FnMut(Event)) {
        let mut pause = self.backoff_first;
        loop {
            let mut fixed = None;
            match self.dial(self.paths.control).await {
                Ok(ws) => match self.control(ws, &mut incoming, &mut event).await {
                    ControlEnd::Closed {
                        code,
                        reason,
                        registered,
                        stable,
                    } => {
                        let now = Instant::now();
                        fixed = self
                            .early_pauses
                            .iter()
                            .find(|(c, _, until)| *c == code && now < *until)
                            .map(|(_, p, _)| *p)
                            .or_else(|| {
                                self.code_pauses
                                    .iter()
                                    .find(|(c, _)| *c == code)
                                    .map(|(_, p)| *p)
                            });
                        if fixed.is_some() {
                            // The doubling backoff stays as it was.
                        } else if self.slow_codes.contains(&code) {
                            pause = self.backoff_max;
                        } else if stable {
                            pause = self.backoff_first;
                        }
                        event(Event::Closed {
                            code,
                            reason,
                            registered,
                        });
                    }
                    ControlEnd::Ended {
                        registered,
                        stable,
                        why,
                    } => {
                        if stable {
                            pause = self.backoff_first;
                        }
                        event(Event::Ended { registered, why });
                    }
                },
                Err(e) => event(Event::Unreachable(format!("{e:#}"))),
            }
            tokio::time::sleep(fixed.unwrap_or(pause)).await;
            if fixed.is_none() {
                pause = (pause * 2).min(self.backoff_max);
            }
        }
    }

    /// One control session. It reads all the time, so the relay's pings are answered at once;
    /// it pings the relay too and leaves a relay silent for the idle time.
    async fn control<S>(
        &self,
        mut ws: tokio_tungstenite::WebSocketStream<S>,
        incoming: &mut impl FnMut(String),
        event: &mut impl FnMut(Event),
    ) -> ControlEnd
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let started = Instant::now();
        let mut registered = false;
        let mut heard = Instant::now();
        let mut tick = ticker(self.ping_every);
        tick.tick().await;
        let stable = |registered: bool| registered && started.elapsed() >= self.ping_every;
        let ended = |registered: bool, why: String| ControlEnd::Ended {
            registered,
            stable: stable(registered),
            why,
        };
        loop {
            tokio::select! {
                m = ws.next() => {
                    let m = match m {
                        Some(Ok(m)) => m,
                        Some(Err(e)) => {
                            return ended(registered, format!("{:#}", anyhow::Error::from(e)))
                        }
                        None => return ended(registered, "connection closed".into()),
                    };
                    heard = Instant::now();
                    match m {
                        Message::Ping(_) => {
                            if !registered {
                                // The relay pings right after registering the room.
                                registered = true;
                                event(Event::Connected);
                            }
                        }
                        Message::Pong(_) => {}
                        Message::Text(t) => match connection_id(t.as_str()) {
                            Some(id) => incoming(id),
                            None => return ended(registered, "unexpected control message".into()),
                        },
                        Message::Close(f) => {
                            return match f {
                                Some(f) => ControlEnd::Closed {
                                    code: u16::from(f.code),
                                    reason: f.reason.to_string(),
                                    registered,
                                    stable: stable(registered),
                                },
                                None => ended(registered, "closed".into()),
                            }
                        }
                        Message::Binary(_) | Message::Frame(_) => {
                            return ended(registered, "unexpected control message".into())
                        }
                    }
                }
                _ = tick.tick() => {
                    if heard.elapsed() >= self.idle_after {
                        return ended(registered, "relay silent".into());
                    }
                    let ping = tokio::time::timeout(
                        self.write_timeout,
                        ws.send(Message::Ping(Default::default())),
                    );
                    if !matches!(ping.await, Ok(Ok(()))) {
                        return ended(registered, "relay stopped reading".into());
                    }
                }
            }
        }
    }
}

/// `{"incoming":"<22-char base64url id>"}` → the id: the relay's connection id, 16 bytes
/// base64url (it goes into the data socket's path).
pub fn connection_id(text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    let id = v.get("incoming")?.as_str()?;
    (id.len() == 22
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then(|| id.to_string())
}

fn ticker(every: Duration) -> tokio::time::Interval {
    let mut t = tokio::time::interval(every);
    t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    use dat_relay::Limits;
    use futures_util::{SinkExt, StreamExt};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
    use tokio::task::JoinHandle;
    use tokio_tungstenite::tungstenite::Message;

    /// A fresh room secret: 32 random bytes, base64url without padding (43 chars).
    fn secret() -> String {
        let mut b = [0u8; 32];
        getrandom::fill(&mut b).expect("os randomness");
        B64.encode(b)
    }

    fn owner(addr: SocketAddr, secret: &str, paths: Paths) -> Owner {
        Owner {
            url: format!("ws://{addr}"),
            headers: vec![(crate::RELAY_SECRET_HEADER.into(), secret.into())],
            paths,
            ping_every: Duration::from_millis(100),
            idle_after: Duration::from_secs(1),
            write_timeout: Duration::from_secs(1),
            backoff_first: Duration::from_millis(50),
            backoff_max: Duration::from_millis(200),
            slow_codes: vec![4400, 4403, 4409],
            code_pauses: vec![],
            early_pauses: vec![],
        }
    }

    /// A server that closes every socket with `code` right after the upgrade, sending each
    /// accept's time.
    async fn closing_server(code: u16) -> (SocketAddr, UnboundedReceiver<Instant>, JoinHandle<()>) {
        use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = unbounded_channel();
        let h = tokio::spawn(async move {
            loop {
                let (tcp, _) = l.accept().await.unwrap();
                let _ = tx.send(Instant::now());
                tokio::spawn(async move {
                    if let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await {
                        let frame = CloseFrame {
                            code: CloseCode::from(code),
                            reason: "closing".into(),
                        };
                        let _ = ws.close(Some(frame)).await;
                        while let Some(Ok(_)) = ws.next().await {}
                    }
                });
            }
        });
        (addr, rx, h)
    }

    /// The gaps between the first `n` accepts.
    async fn gaps(rx: &mut UnboundedReceiver<Instant>, n: usize) -> Vec<Duration> {
        let mut at = vec![];
        while at.len() < n {
            let t = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("an accept within 5 s")
                .unwrap();
            at.push(t);
        }
        at.windows(2).map(|w| w[1] - w[0]).collect()
    }

    #[tokio::test]
    async fn a_code_with_its_own_pause_is_retried_at_that_pause() {
        // Only bounds a loaded host can't break: the pause is a lower bound, and the other code's backoff
        // (capped at 50 ms) only has to beat the pause once in three retries.
        const PAUSE: Duration = Duration::from_secs(1);
        let paced = |addr| Owner {
            backoff_first: Duration::from_millis(10),
            backoff_max: Duration::from_millis(50),
            code_pauses: vec![(4411, PAUSE)],
            ..owner(addr, &secret(), ROOM_PATHS)
        };
        let (addr, mut rx, server) = closing_server(4411).await;
        let (o, _ids, _ev) = spawn_owner(Arc::new(paced(addr)));
        let g = gaps(&mut rx, 3).await;
        assert!(g.iter().all(|d| *d >= PAUSE), "{g:?}");
        o.abort();
        server.abort();
        // Another code under the same owner: the doubling backoff, not the code's pause.
        let (addr, mut rx, server) = closing_server(4000).await;
        let (o, _ids, _ev) = spawn_owner(Arc::new(paced(addr)));
        let g = gaps(&mut rx, 4).await;
        assert!(g.iter().any(|d| *d < PAUSE), "{g:?}");
        o.abort();
        server.abort();
    }

    #[tokio::test]
    async fn an_early_pause_replaces_the_code_pause_until_its_instant() {
        const PAUSE: Duration = Duration::from_secs(30);
        const EARLY: Duration = Duration::from_millis(50);
        let until = std::time::Instant::now() + Duration::from_millis(800);
        let paced = |addr| Owner {
            code_pauses: vec![(4411, PAUSE)],
            early_pauses: vec![(4411, EARLY, until), (4412, Duration::from_secs(60), until)],
            ..owner(addr, &secret(), ROOM_PATHS)
        };
        let (addr, mut rx, server) = closing_server(4411).await;
        let (o, _ids, _ev) = spawn_owner(Arc::new(paced(addr)));
        let g = gaps(&mut rx, 3).await;
        assert!(g.iter().all(|d| *d < PAUSE), "{g:?}");
        // Past `until` the code's own pause is back: at most the retry under way still comes.
        tokio::time::sleep_until(until.into()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        while rx.try_recv().is_ok() {}
        assert!(
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .is_err(),
            "retried before the code's pause"
        );
        o.abort();
        server.abort();
    }

    type Events = UnboundedReceiver<(Instant, Event)>;

    fn spawn_owner(owner: Arc<Owner>) -> (JoinHandle<()>, UnboundedReceiver<String>, Events) {
        let (id_tx, ids) = unbounded_channel();
        let (ev_tx, ev) = unbounded_channel();
        let h = tokio::spawn(async move {
            owner
                .run(
                    |id| {
                        let _ = id_tx.send(id);
                    },
                    |e| {
                        let _ = ev_tx.send((Instant::now(), e));
                    },
                )
                .await
        });
        (h, ids, ev)
    }

    async fn start_relay() -> (SocketAddr, JoinHandle<()>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let h = tokio::spawn(async move {
            let _ = dat_relay::run(vec![l], Limits::default()).await;
        });
        (addr, h)
    }

    /// The next binary message within 5 s, skipping pings and pongs.
    async fn next_binary<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> Vec<u8>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("message in time")
                .expect("socket open")
                .expect("socket ok");
            match m {
                Message::Binary(b) => return b.to_vec(),
                Message::Ping(_) | Message::Pong(_) => continue,
                m => panic!("expected binary, got {m:?}"),
            }
        }
    }

    async fn wait_for(ev: &mut Events, want: impl Fn(&Event) -> bool) -> Event {
        loop {
            let (_, e) = tokio::time::timeout(Duration::from_secs(5), ev.recv())
                .await
                .expect("event in time")
                .expect("owner alive");
            if want(&e) {
                return e;
            }
        }
    }

    /// Registration first, then dial: a dial before registration is upgraded and then closed
    /// 4404 by the relay, so "the dial succeeded" proves nothing.
    async fn an_owner_takes_a_dialer_on(paths: Paths, dial_path: &str) {
        let (addr, relay) = start_relay().await;
        let s = secret();
        let room = dat_relay::room_of_secret(&s).unwrap();
        let owner = Arc::new(owner(addr, &s, paths));
        let (run, mut ids, mut ev) = spawn_owner(owner.clone());
        wait_for(&mut ev, |e| *e == Event::Connected).await;
        let (mut dialer, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}{dial_path}{room}"))
                .await
                .unwrap();
        let id = tokio::time::timeout(Duration::from_secs(5), ids.recv())
            .await
            .unwrap()
            .unwrap();
        let mut data = owner.dial_data(&id).await.unwrap();
        dialer
            .send(Message::Binary(vec![1, 2, 3].into()))
            .await
            .unwrap();
        assert_eq!(next_binary(&mut data).await, vec![1, 2, 3]);
        data.send(Message::Binary(vec![4].into())).await.unwrap();
        assert_eq!(next_binary(&mut dialer).await, vec![4]);
        for h in [run, relay] {
            h.abort();
            let _ = h.await;
        }
    }

    #[tokio::test]
    async fn an_owner_on_the_new_paths_takes_a_dialer() {
        an_owner_takes_a_dialer_on(ROOM_PATHS, "/v1/dial/").await
    }

    #[tokio::test]
    async fn an_owner_on_the_old_paths_still_works() {
        an_owner_takes_a_dialer_on(HOST_PATHS, "/v1/phone/").await
    }

    #[tokio::test]
    async fn a_taken_over_room_is_retried_at_the_slowest_pace() {
        // Owner A registers; owner B (same secret) registers and replaces A (4409). Keep B
        // alive. A keeps retrying and keeps being replaced or replacing B; count only A's
        // events.
        let (addr, relay) = start_relay().await;
        let s = secret();
        let (a, _a_ids, mut a_ev) = spawn_owner(Arc::new(owner(addr, &s, ROOM_PATHS)));
        wait_for(&mut a_ev, |e| *e == Event::Connected).await;
        let (b, _b_ids, _b_ev) = spawn_owner(Arc::new(owner(addr, &s, ROOM_PATHS)));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut taken = vec![];
        while taken.len() < 2 {
            let (at, e) = tokio::time::timeout_at(deadline, a_ev.recv())
                .await
                .expect("two takeovers within 3 s")
                .expect("owner alive");
            if matches!(e, Event::Closed { code: 4409, .. }) {
                taken.push(at);
            }
        }
        let gap = taken[1] - taken[0];
        assert!(
            gap >= Duration::from_millis(150),
            "retried after {gap:?}, faster than backoff_max"
        );
        for h in [a, b, relay] {
            h.abort();
            let _ = h.await;
        }
    }

    #[test]
    fn a_connection_id_is_22_base64url_chars() {
        let id = "AAAAAAAAAAAAAAAAAAAA-_";
        assert_eq!(
            connection_id(&format!(r#"{{"incoming":"{id}"}}"#)),
            Some(id.to_string())
        );
        assert_eq!(connection_id(r#"{"incoming":"short"}"#), None);
        assert_eq!(connection_id(r#"{"incoming":"AAAAAAAAAAAAAAAAAAAA/+"}"#), None);
        assert_eq!(connection_id("not json"), None);
    }
}
