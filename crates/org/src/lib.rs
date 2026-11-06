//! The dat org service: org tokens, handles, relay admission and usage.
pub mod clock;
pub mod day;
pub mod token;
pub mod wire;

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

/// Serves `app(cfg)` on `listener` until the future is dropped.
#[cfg(feature = "server")]
pub async fn serve(listener: tokio::net::TcpListener, cfg: Config) -> anyhow::Result<()> {
    axum::serve(listener, app(cfg)).await?;
    Ok(())
}
