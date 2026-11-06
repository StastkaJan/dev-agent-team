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

/// What `serve` allows a connection (slowloris and connection floods).
#[cfg(feature = "server")]
#[derive(Debug, Clone)]
pub struct Limits {
    /// A request's head must arrive within this (also an idle keep-alive connection's next one).
    pub header_read_timeout: std::time::Duration,
    /// A request, its body included, is answered within this, or with `408`.
    pub request_timeout: std::time::Duration,
    /// Connections served at once; the next waits in the listen backlog.
    pub max_connections: usize,
}

#[cfg(feature = "server")]
impl Default for Limits {
    fn default() -> Limits {
        Limits {
            header_read_timeout: std::time::Duration::from_secs(10),
            request_timeout: std::time::Duration::from_secs(30),
            max_connections: 1024,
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
    let router = app(cfg).layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| async move {
            match tokio::time::timeout(request_timeout, next.run(req)).await {
                Ok(r) => r,
                Err(_) => axum::response::IntoResponse::into_response(api::Fail(rules::Refusal {
                    status: 408,
                    ..rules::Refusal::invalid("the request took too long")
                })),
            }
        },
    ));
    let permits = Arc::new(tokio::sync::Semaphore::new(limits.max_connections.max(1)));
    // Dropped with this future, which aborts every connection.
    let mut conns = tokio::task::JoinSet::new();
    loop {
        let permit = permits.clone().acquire_owned().await?;
        let stream = loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => break stream,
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
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let m = db
            .tx_now(|tx| rules::create_org(tx, "acme", "admin", 1_900_000_000))
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let cfg = Config {
            db,
            relay_key: Some(KEY.into()),
            clock: clock::TestClock::new(1_900_000_000).clock(),
        };
        let task = tokio::spawn(async move {
            let _ = serve_with(listener, cfg, limits).await;
        });
        (addr, m.token, task)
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
            request_timeout: Duration::from_millis(300),
            max_connections: 8,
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
        task.abort();
    }

    #[tokio::test]
    async fn connections_over_the_cap_wait() {
        let (addr, token, task) = start(Limits {
            header_read_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
            max_connections: 1,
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
