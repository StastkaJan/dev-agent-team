//! The host side: listeners, the per-connection loop and the inbox/devices poll.
pub mod dispatch;
pub mod store;

use crate::msg::{Msg, PairedReply};
use crate::noise::{self, fingerprint, Accepted, Keypair, Link, Secure};
use crate::wire::Frame;
use crate::ws::{self, WsLink};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_api::Host;
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

/// WebSocket upgrade plus Noise handshake (and the pairing request) must finish within this.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// root/data/remote
pub fn remote_dir(root: &Path) -> PathBuf {
    root.join("data/remote")
}

/// /proc/sys/kernel/hostname, trimmed, else "dat host".
pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "dat host".into())
}

pub struct Server {
    host: Arc<Host>,
    dir: PathBuf,
    key: Keypair,
    listeners: Vec<TcpListener>,
    poll_every: Duration,
}

impl Server {
    /// Binds every address in `listen` (an empty list binds nothing). Loads or creates data/remote/host.key.
    pub async fn bind(host: Arc<Host>, listen: &[String]) -> Result<Server> {
        let dir = remote_dir(&host.root);
        store::ensure_dir(&dir)?;
        let key = Keypair::load_or_create(&dir.join("host.key"))?;
        let mut listeners = vec![];
        for a in listen {
            let addr: SocketAddr = a.parse().with_context(|| format!("bad listen address {a}"))?;
            let sock = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
            sock.set_reuseaddr(true)?;
            sock.bind(addr).with_context(|| format!("bind {addr}"))?;
            listeners.push(sock.listen(128)?);
        }
        Ok(Server { host, dir, key, listeners, poll_every: Duration::from_secs(3) })
    }

    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.listeners.iter().filter_map(|l| l.local_addr().ok()).collect()
    }

    pub fn public_key(&self) -> Vec<u8> {
        self.key.public.clone()
    }

    /// Inbox poll + device-list refresh period (default 3 s; tests use less).
    pub fn poll_every(mut self, d: Duration) -> Server {
        self.poll_every = d;
        self
    }

    /// Serve until dropped; dropping (or aborting) it drops every connection.
    pub async fn run(self) -> Result<()> {
        let (allowed_tx, allowed) = watch::channel(load_allowed(&self.dir).unwrap_or_else(|e| {
            log(&self.dir, &format!("devices.json: {e:#}"));
            HashSet::new()
        }));
        let ctx = Arc::new(Ctx {
            host: self.host,
            dir: self.dir,
            key: self.key,
            allowed_tx,
            allowed,
            events: broadcast::channel(64).0,
        });
        let mut tasks = JoinSet::new();
        // conn_tx stays alive here, so an empty listen list still runs the poll loops.
        let (conn_tx, mut conn_rx) = mpsc::channel::<(TcpStream, SocketAddr)>(64);
        for l in self.listeners {
            tasks.spawn(accept_loop(ctx.clone(), l, conn_tx.clone()));
        }
        tasks.spawn(inbox_loop(ctx.clone(), self.poll_every));
        tasks.spawn(devices_loop(ctx.clone(), self.poll_every));
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                Some((stream, peer)) = conn_rx.recv() => { conns.spawn(connection(ctx.clone(), stream, peer)); }
                Some(_) = conns.join_next() => {}
                Some(r) = tasks.join_next() => { r.map_err(|e| anyhow!("server task failed: {e}"))?; }
            }
        }
    }
}

struct Ctx {
    host: Arc<Host>,
    dir: PathBuf,
    key: Keypair,
    allowed_tx: watch::Sender<HashSet<Vec<u8>>>,
    allowed: watch::Receiver<HashSet<Vec<u8>>>,
    events: broadcast::Sender<(String, Value)>,
}

impl Ctx {
    /// Reload devices.json into the allowed set.
    fn refresh(&self) {
        match load_allowed(&self.dir) {
            Ok(set) => {
                self.allowed_tx.send_if_modified(|cur| {
                    let changed = *cur != set;
                    if changed {
                        *cur = set;
                    }
                    changed
                });
            }
            Err(e) => log(&self.dir, &format!("devices.json: {e:#}")),
        }
    }
}

fn load_allowed(dir: &Path) -> Result<HashSet<Vec<u8>>> {
    Ok(store::devices(dir)?.into_iter().filter_map(|d| B64.decode(d.pubkey).ok()).collect())
}

/// One timestamped line in remote.log; logging never fails the caller.
fn log(dir: &Path, line: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(dir.join("remote.log"));
    if let Ok(mut f) = f {
        let _ = writeln!(f, "{} {line}", dat_api::now());
    }
}

async fn accept_loop(ctx: Arc<Ctx>, l: TcpListener, tx: mpsc::Sender<(TcpStream, SocketAddr)>) {
    loop {
        match l.accept().await {
            Ok(c) => {
                if tx.send(c).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                log(&ctx.dir, &format!("accept: {e}"));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn inbox_loop(ctx: Arc<Ctx>, every: Duration) {
    let mut watch = dat_api::InboxWatch::default();
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        match watch.poll(&ctx.host).await {
            Ok(p) if p.changed => {
                let _ = ctx.events.send(("inbox-changed".into(), json!(p.open.len())));
            }
            Ok(_) => {}
            Err(e) => log(&ctx.dir, &format!("inbox poll: {e}")),
        }
    }
}

/// Separate from the inbox poll so a slow `dat` can't delay a revocation.
async fn devices_loop(ctx: Arc<Ctx>, every: Duration) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let c = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || c.refresh()).await;
    }
}

/// Refuse every path but the protocol's with 426 "update the app".
/// The large Err type is the signature tungstenite requires.
#[allow(clippy::result_large_err)]
fn check_path(req: &Request, resp: Response) -> Result<Response, ErrorResponse> {
    if req.uri().path() == crate::PROTOCOL_PATH {
        return Ok(resp);
    }
    let mut r = ErrorResponse::new(Some("update the app".into()));
    *r.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::UPGRADE_REQUIRED;
    Err(r)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

async fn connection(ctx: Arc<Ctx>, stream: TcpStream, peer: SocketAddr) {
    let used_secret = std::sync::Mutex::new(None);
    let accepted = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let ws = tokio_tungstenite::accept_hdr_async_with_config(stream, check_path, Some(ws::config())).await?;
        let dir = ctx.dir.clone();
        noise::accept(
            WsLink::new(ws),
            &ctx.key,
            |k| ctx.allowed.borrow().contains(k),
            // Only reads the pending secret: the pairing is consumed after it succeeds.
            || {
                let s = store::pending_secret(&dir, dat_api::now());
                *used_secret.lock().expect("secret lock") = s;
                s
            },
        )
        .await
    })
    .await
    .unwrap_or_else(|_| Err(anyhow!("handshake timed out")));
    let res = match accepted {
        Ok(Accepted::Pairing(s)) => {
            let secret = used_secret.lock().expect("secret lock").take();
            pairing(&ctx, s, secret).await
        }
        Ok(Accepted::Device(s)) => device(&ctx, s).await,
        Err(e) => Err(e),
    };
    if let Err(e) = res {
        log(&ctx.dir, &format!("refused {peer}: {e:#}"));
    }
}

/// Serializes pairing completion, so one secret pairs one device.
static PAIRING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn pairing<L: Link>(ctx: &Ctx, mut s: Secure<L>, secret: Option<[u8; 32]>) -> Result<()> {
    let first = tokio::time::timeout(HANDSHAKE_TIMEOUT, s.recv()).await.map_err(|_| anyhow!("no pairing request"))??;
    let Some(Frame::Json(v)) = first else { bail!("no pairing request") };
    let Ok(Msg::Pair { pair }) = serde_json::from_value::<Msg>(v) else { bail!("first message is not a pairing request") };
    let key = s.remote_key().to_vec();
    let _one = PAIRING.lock().await;
    let (dir, name) = (ctx.dir.clone(), pair.device_name.clone());
    blocking(move || {
        if secret.is_none() || store::pending_secret(&dir, dat_api::now()) != secret {
            bail!("pairing code already used or expired");
        }
        store::add_device(&dir, &name, &key, dat_api::now())?;
        store::close_pairing(&dir);
        Ok(())
    })
    .await?;
    log(&ctx.dir, &format!("paired {} {}", pair.device_name, fingerprint(s.remote_key())));
    // Before the reply, so the phone can connect as soon as it hears back.
    ctx.refresh();
    let reply = Msg::Paired { paired: PairedReply { host_name: host_name() } };
    s.send(&Frame::Json(serde_json::to_value(reply)?)).await?;
    Ok(())
}

async fn device<L: Link>(ctx: &Ctx, mut s: Secure<L>) -> Result<()> {
    let key = s.remote_key().to_vec();
    let fp = fingerprint(&key);
    {
        let (dir, key) = (ctx.dir.clone(), key.clone());
        blocking(move || store::touch_device(&dir, &key, dat_api::now())).await?;
    }
    let mut allowed = ctx.allowed.clone();
    let mut events = ctx.events.subscribe();
    let mut calls: JoinSet<Msg> = JoinSet::new();
    let revoked = |a: &mut watch::Receiver<HashSet<Vec<u8>>>| !a.borrow_and_update().contains(&key);
    if revoked(&mut allowed) {
        log(&ctx.dir, &format!("revoked {fp}: closed"));
        return Ok(());
    }
    loop {
        // Calls run concurrently and may answer out of order.
        let out = tokio::select! {
            f = s.recv() => match f? {
                Some(Frame::Json(v)) => match serde_json::from_value::<Msg>(v) {
                    Ok(Msg::Call { id, call, args }) => {
                        let host = ctx.host.clone();
                        calls.spawn(async move {
                            let r = std::panic::AssertUnwindSafe(dispatch::dispatch(host, &call, args)).catch_unwind().await;
                            match r {
                                Ok(Ok(ok)) => Msg::Ok { id, ok },
                                Ok(Err(err)) => Msg::Err { id, err },
                                Err(_) => Msg::Err { id, err: "internal error".into() },
                            }
                        });
                        continue;
                    }
                    Ok(_) => continue,
                    Err(e) => bail!("bad message: {e}"),
                },
                Some(Frame::Term { .. }) => continue,
                None => return Ok(()),
            },
            Some(done) = calls.join_next() => match done {
                Ok(m) => m,
                Err(_) => continue,
            },
            e = events.recv() => match e {
                Ok((event, payload)) => Msg::Event { event, payload },
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            r = allowed.changed() => {
                if r.is_err() || revoked(&mut allowed) {
                    log(&ctx.dir, &format!("revoked {fp}: closed"));
                    return Ok(());
                }
                continue;
            }
        };
        // Serializing a Msg cannot fail.
        s.send(&Frame::Json(serde_json::to_value(&out).unwrap_or_default())).await?;
    }
}
