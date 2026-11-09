//! The dat org service: org tokens, handles, relay admission and usage.
pub mod clock;
pub mod day;
pub mod token;
pub mod wire;

#[cfg(feature = "server")]
pub mod admin;
#[cfg(feature = "server")]
pub mod api;
#[cfg(feature = "server")]
pub mod audit;
#[cfg(feature = "server")]
pub mod db;
#[cfg(feature = "server")]
mod gate;
#[cfg(feature = "server")]
pub mod marks;
#[cfg(feature = "server")]
pub mod relay;
#[cfg(feature = "server")]
pub mod retention;
#[cfg(feature = "server")]
pub mod rules;
#[cfg(feature = "server")]
pub use db::Db;

#[cfg(feature = "testing")]
pub mod testing;

#[cfg(all(test, feature = "server"))]
pub(crate) mod test_support;

/// What `serve` needs.
#[cfg(feature = "server")]
pub struct Config {
    pub db: Db,
    /// The relay service key (decision 12); `None` turns both relay endpoints off.
    pub relay_key: Option<String>,
    pub clock: clock::Clock,
}

/// The router (tests and `serve`).
#[cfg(feature = "server")]
pub fn app(cfg: Config) -> axum::Router {
    app_with_delay(cfg, Default::default())
}

/// `app`, with `POST /v1/relay/usage` answers held for the shared delay (`TestOrg::set_usage_delay`).
#[cfg(feature = "server")]
pub(crate) fn app_with_delay(
    cfg: Config,
    usage_delay: std::sync::Arc<std::sync::Mutex<std::time::Duration>>,
) -> axum::Router {
    api::router(api::AppState::new(
        cfg.db,
        cfg.clock,
        cfg.relay_key,
        usage_delay,
    ))
}

/// What `serve` allows a connection (slowloris, slow bodies and connection floods).
#[cfg(feature = "server")]
#[derive(Debug, Clone)]
pub struct Limits {
    /// A request's head must arrive within this (also an idle keep-alive connection's next one).
    pub header_read_timeout: std::time::Duration,
    /// A request's body must arrive within this after its head, or the answer is `408`.
    pub body_read_timeout: std::time::Duration,
    /// A request's transaction must get the database within this from its head, or the answer is `408` and
    /// nothing was done. A transaction that got it in time is always answered with its result, however long it
    /// takes: a minted token is never lost to a timeout.
    pub request_timeout: std::time::Duration,
    /// Requests served at once, the relay's excepted; one more gets `503 busy` and its connection closes.
    pub max_connections: usize,
    /// Connections kept for the relay's endpoints on top of `max_connections` (a relay-key request passes the
    /// caps), so a flood never holds off the relay's admission fetch. Past both, a connection waits in the
    /// listen backlog.
    pub relay_reserve: usize,
    /// Requests served at once from one client IP, the relay's excepted; one more gets `503 busy`.
    pub max_per_ip: usize,
    /// Reverse proxies (`serve --trusted-proxy`, none by default). From one of these, the client IP is the last
    /// `X-Forwarded-For` entry, the one that proxy appended; from any other peer the header is never read. Without
    /// it, behind a proxy on loopback, `max_per_ip` would cap all public traffic together.
    pub trusted_proxies: Vec<std::net::IpAddr>,
}

#[cfg(feature = "server")]
impl Default for Limits {
    fn default() -> Limits {
        Limits {
            header_read_timeout: std::time::Duration::from_secs(10),
            body_read_timeout: std::time::Duration::from_secs(10),
            request_timeout: std::time::Duration::from_secs(30),
            max_connections: 1024,
            relay_reserve: 16,
            max_per_ip: 32,
            trusted_proxies: Vec::new(),
        }
    }
}

/// How often `serve` runs retention (decision 17).
#[cfg(feature = "server")]
pub const RETENTION_EVERY: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// Logged once by `serve` when it runs without a relay key.
#[cfg(feature = "server")]
pub const NO_RELAY_KEY: &str = "no relay key: the relay endpoints answer 404";

/// Serves `app(cfg)` on `listener` with the default `Limits` until the future is dropped; runs retention at start
/// and every 6 h.
#[cfg(feature = "server")]
pub async fn serve(listener: tokio::net::TcpListener, cfg: Config) -> anyhow::Result<()> {
    serve_with(listener, cfg, Limits::default()).await
}

/// `serve`, with explicit limits. Logs no request lines.
#[cfg(feature = "server")]
pub async fn serve_with(
    listener: tokio::net::TcpListener,
    cfg: Config,
    limits: Limits,
) -> anyhow::Result<()> {
    serve_until(
        listener,
        cfg,
        limits,
        Default::default(),
        std::future::pending(),
    )
    .await
}

/// `serve_with` until `halt` completes, then drops the listener, aborts every connection and returns; with
/// `POST /v1/relay/usage` answers held for `usage_delay` (`TestOrg`).
#[cfg(feature = "server")]
pub(crate) async fn serve_until(
    listener: tokio::net::TcpListener,
    cfg: Config,
    limits: Limits,
    usage_delay: std::sync::Arc<std::sync::Mutex<std::time::Duration>>,
    halt: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    use hyper_util::rt::{TokioIo, TokioTimer};
    use hyper_util::service::TowerToHyperService;
    use std::sync::Arc;

    match &cfg.relay_key {
        None => eprintln!("dat-org: {NO_RELAY_KEY}"),
        Some(k) if !token::valid_relay_key(k) => anyhow::bail!(
            "the relay key isn't one from `dat-org admin relay-key` (43 base64url characters)"
        ),
        Some(_) => {}
    }
    // Aborted when this future is dropped.
    let _retention = AbortOnDrop(tokio::spawn(retention_loop(
        cfg.db.clone(),
        cfg.clock.clone(),
    )));
    let request_timeout = limits.request_timeout;
    let gate = gate::Gate::new(cfg.relay_key.clone(), &limits);
    let router = app_with_delay(cfg, usage_delay)
        .layer(axum::middleware::from_fn(move |req, next| {
            gate::admit(gate.clone(), req, next)
        }))
        .layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let deadline = std::time::Instant::now() + request_timeout;
                db::with_deadline(deadline, next.run(req))
            },
        ));
    let permits = Arc::new(tokio::sync::Semaphore::new(
        limits.max_connections.max(1) + limits.relay_reserve,
    ));
    // Dropped with this future, which aborts every connection.
    let mut conns = tokio::task::JoinSet::new();
    tokio::pin!(halt);
    loop {
        let permit = tokio::select! {
            p = permits.clone().acquire_owned() => p?,
            _ = &mut halt => break,
        };
        let (stream, peer) = loop {
            tokio::select! {
                _ = &mut halt => {
                    drop(listener);
                    conns.shutdown().await;
                    return Ok(());
                }
                accepted = listener.accept() => match accepted {
                    Ok(accepted) => break accepted,
                    Err(e) => {
                        // EMFILE and the like: back off instead of spinning.
                        eprintln!("dat-org: accept failed: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                },
                // Reap finished connections so the set doesn't grow.
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
            }
        };
        let svc = TowerToHyperService::new(router.clone());
        let svc =
            hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
                req.extensions_mut().insert(gate::Peer(peer.ip()));
                hyper::service::Service::call(&svc, req)
            });
        let header_read_timeout = limits.header_read_timeout;
        conns.spawn(async move {
            let _permit = permit;
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(header_read_timeout)
                .serve_connection(TokioIo::new(stream), svc)
                .await;
        });
    }
    drop(listener);
    conns.shutdown().await;
    Ok(())
}

#[cfg(feature = "server")]
struct AbortOnDrop(tokio::task::JoinHandle<()>);

#[cfg(feature = "server")]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(feature = "server")]
async fn retention_loop(db: Db, clock: clock::Clock) {
    let mut every = tokio::time::interval(RETENTION_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // The first tick is immediate: retention runs at start.
        every.tick().await;
        let clock = clock.clone();
        match db.tx(move |tx| Ok(retention::run(tx, clock())?)).await {
            Ok((0, 0)) => {}
            Ok((u, a)) => {
                eprintln!("dat-org: retention deleted {u} usage rows and {a} audit events")
            }
            // The detail is on stderr already.
            Err(_) => eprintln!("dat-org: retention failed"),
        }
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    const KEY: &str = "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk";

    async fn start(limits: Limits) -> (String, String, tokio::task::JoinHandle<()>) {
        let (addr, token, task, _) = start_db(limits).await;
        (addr, token, task)
    }

    async fn start_db(limits: Limits) -> (String, String, tokio::task::JoinHandle<()>, Db) {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let m = db
            .tx_now(|tx| rules::create_org(tx, "acme", "admin", 1_900_000_000))
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let cfg = Config {
            db: db.clone(),
            relay_key: Some(KEY.into()),
            clock: clock::TestClock::new(1_900_000_000).clock(),
        };
        let task = tokio::spawn(async move {
            let _ = serve_with(listener, cfg, limits).await;
        });
        (addr, m.token, task, db)
    }

    /// Reads until the server closes.
    async fn read_all(s: &mut TcpStream, within: Duration) -> String {
        let mut out = Vec::new();
        tokio::time::timeout(within, s.read_to_end(&mut out))
            .await
            .expect("the server closed in time")
            .ok();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn serve_refuses_a_relay_key_not_of_the_generated_shape() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = Config {
            db: Db::open(std::path::Path::new(":memory:")).unwrap(),
            relay_key: Some("hunter2".into()),
            clock: clock::TestClock::new(1_900_000_000).clock(),
        };
        let r = tokio::time::timeout(Duration::from_secs(5), serve(listener, cfg))
            .await
            .expect("refused at once");
        let e = r.unwrap_err().to_string();
        assert!(!e.contains("hunter2"), "{e}");
    }

    #[tokio::test]
    async fn a_slow_head_is_cut_off_and_a_slow_body_times_out() {
        let (addr, _, task) = start(Limits {
            header_read_timeout: Duration::from_millis(300),
            body_read_timeout: Duration::from_millis(300),
            max_connections: 8,
            ..Limits::default()
        })
        .await;
        let mut s = TcpStream::connect(&addr).await.unwrap();
        s.write_all(b"GET /v1/whoami HTTP/1.1\r\nhost: x\r\n")
            .await
            .unwrap();
        let out = read_all(&mut s, Duration::from_secs(5)).await;
        assert!(!out.contains("200"), "{out}");
        let mut s = TcpStream::connect(&addr).await.unwrap();
        let head = format!(
            "POST {} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {KEY}\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{{",
            wire::USAGE_PATH
        );
        s.write_all(head.as_bytes()).await.unwrap();
        let out = read_all(&mut s, Duration::from_secs(5)).await;
        assert!(out.starts_with("HTTP/1.1 408"), "{out}");
        assert!(out.contains("the request body took too long"), "{out}");
        task.abort();
    }

    /// A held slow body with `x-forwarded-for: <xff>`.
    async fn slow_body_via(addr: &str, xff: &str) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /v1/tokens HTTP/1.1\r\nhost: x\r\nx-forwarded-for: {xff}\r\ncontent-type: application/json\r\ncontent-length: 10000\r\n\r\n{{"
        );
        s.write_all(head.as_bytes()).await.unwrap();
        s
    }

    /// The status line of a whoami with `x-forwarded-for: <xff>`.
    async fn whoami_via(addr: &str, token: &str, xff: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /v1/whoami HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {token}\r\nx-forwarded-for: {xff}\r\nconnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut b = [0u8; 12];
        tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut b))
            .await
            .expect("answered")
            .unwrap();
        String::from_utf8_lossy(&b).into_owned()
    }

    #[tokio::test]
    async fn x_forwarded_for_is_ignored_from_an_untrusted_peer() {
        // 127.0.0.2 is trusted, the test's peer 127.0.0.1 isn't.
        let (addr, token, task) = start(Limits {
            max_per_ip: 1,
            trusted_proxies: vec!["127.0.0.2".parse().unwrap()],
            ..Limits::default()
        })
        .await;
        let held = slow_body_via(&addr, "10.0.0.1").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(whoami_via(&addr, &token, "10.0.0.2").await, "HTTP/1.1 503");
        drop(held);
        task.abort();
    }

    #[tokio::test]
    async fn behind_a_trusted_proxy_each_forwarded_ip_has_its_own_cap() {
        let (addr, token, task) = start(Limits {
            max_per_ip: 1,
            trusted_proxies: vec!["127.0.0.1".parse().unwrap()],
            ..Limits::default()
        })
        .await;
        let held = slow_body_via(&addr, "10.0.0.1").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(whoami_via(&addr, &token, "10.0.0.2").await, "HTTP/1.1 200");
        assert_eq!(whoami_via(&addr, &token, "10.0.0.1").await, "HTTP/1.1 503");
        // Only the last entry, the one the proxy appended, counts: a client's own entries are ignored.
        assert_eq!(
            whoami_via(&addr, &token, "10.0.0.2, 10.0.0.1").await,
            "HTTP/1.1 503"
        );
        assert_eq!(
            whoami_via(&addr, &token, "10.0.0.1, 10.0.0.3").await,
            "HTTP/1.1 200"
        );
        drop(held);
        task.abort();
    }

    #[tokio::test]
    async fn one_ip_gets_at_most_max_per_ip_requests_at_once() {
        let (addr, token, task) = start(Limits {
            max_per_ip: 2,
            ..Limits::default()
        })
        .await;
        let held = [
            slow_body(&addr, "/v1/tokens").await,
            slow_body(&addr, "/v1/tokens").await,
        ];
        tokio::time::sleep(Duration::from_millis(200)).await;
        let busy = get_status(&addr, "/v1/whoami", &token, Duration::from_secs(5)).await;
        assert_eq!(busy.as_deref(), Some("HTTP/1.1 503"));
        // The relay's requests aren't counted.
        let relay = get_status(&addr, wire::ADMISSION_PATH, KEY, Duration::from_secs(5)).await;
        assert_eq!(relay.as_deref(), Some("HTTP/1.1 200"));
        drop(held);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let ok = get_status(&addr, "/v1/whoami", &token, Duration::from_secs(5)).await;
        assert_eq!(ok.as_deref(), Some("HTTP/1.1 200"), "the slots came back");
        task.abort();
    }

    /// Opens a connection that sends a request head and one byte of a 10 000-byte body, then stalls.
    async fn slow_body(addr: &str, path: &str) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: 10000\r\n\r\n{{"
        );
        s.write_all(head.as_bytes()).await.unwrap();
        s
    }

    /// The status line of a one-off GET with `bearer`, or None when nothing came within `within`.
    async fn get_status(addr: &str, path: &str, bearer: &str, within: Duration) -> Option<String> {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {bearer}\r\nconnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut b = [0u8; 12];
        tokio::time::timeout(within, s.read_exact(&mut b))
            .await
            .ok()?
            .ok()?;
        Some(String::from_utf8_lossy(&b).into_owned())
    }

    #[tokio::test]
    async fn slow_bodies_from_one_ip_dont_hold_off_the_relay() {
        let (addr, _, task) = start(Limits {
            max_connections: 4,
            request_timeout: Duration::from_secs(20),
            ..Limits::default()
        })
        .await;
        // Unauthenticated slow bodies from 127.0.0.1, three times the connection cap.
        let mut flood = Vec::new();
        for _ in 0..12 {
            flood.push(slow_body(&addr, "/v1/tokens").await);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        for _ in 0..3 {
            assert_eq!(
                get_status(&addr, wire::ADMISSION_PATH, KEY, Duration::from_secs(2))
                    .await
                    .as_deref(),
                Some("HTTP/1.1 200"),
                "the relay's admission fetch is answered at once"
            );
        }
        drop(flood);
        task.abort();
    }

    #[tokio::test]
    async fn a_timed_out_request_never_commits_and_a_committed_one_is_answered() {
        let (addr, token, task, db) = start_db(Limits {
            request_timeout: Duration::from_millis(300),
            ..Limits::default()
        })
        .await;
        let minted = |db: &Db, h: &str| -> bool {
            db.tx_now(|tx| {
                Ok(tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM tokens WHERE handle = ?1)",
                    [h],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
        };
        let mint = |handle: &'static str| {
            let (addr, token) = (addr.clone(), token.clone());
            tokio::spawn(async move {
                let mut s = TcpStream::connect(&addr).await.unwrap();
                let body = format!(r#"{{"handle":"{handle}","kind":"member"}}"#);
                let req = format!(
                    "POST /v1/tokens HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(req.as_bytes()).await.unwrap();
                read_all(&mut s, Duration::from_secs(10)).await
            })
        };
        // The database is held past the request timeout: the mint is refused with 408 and never runs.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (held, is_held) = std::sync::mpsc::channel::<()>();
        let d = db.clone();
        let holder = std::thread::spawn(move || {
            d.tx_now(|_| {
                held.send(()).unwrap();
                let _ = released.recv();
                Ok(())
            })
            .unwrap();
        });
        is_held.recv().unwrap();
        let late = mint("late");
        tokio::time::sleep(Duration::from_millis(600)).await;
        drop(release);
        holder.join().unwrap();
        let out = late.await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(out.starts_with("HTTP/1.1 408"), "{out}");
        assert!(!minted(&db, "late"), "a 408 means nothing happened");
        // A transaction that started in time is answered with its result, however long it takes.
        let out = mint("prompt").await.unwrap();
        assert!(out.starts_with("HTTP/1.1 201"), "{out}");
        assert!(minted(&db, "prompt"));
        task.abort();
    }

    #[tokio::test]
    async fn connections_over_the_cap_wait() {
        let (addr, token, task) = start(Limits {
            header_read_timeout: Duration::from_secs(30),
            max_connections: 1,
            relay_reserve: 0,
            ..Limits::default()
        })
        .await;
        let idle = TcpStream::connect(&addr).await.unwrap();
        let mut s = TcpStream::connect(&addr).await.unwrap();
        let req = format!(
            "GET /v1/whoami HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {token}\r\nconnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut b = [0u8; 12];
        assert!(
            tokio::time::timeout(Duration::from_millis(500), s.read_exact(&mut b))
                .await
                .is_err(),
            "served past the cap"
        );
        drop(idle);
        tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut b))
            .await
            .expect("served once a slot is free")
            .unwrap();
        assert_eq!(&b, b"HTTP/1.1 200");
        task.abort();
    }
}
