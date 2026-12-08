use super::*;

/// What a pre-auth slot is counted against.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Origin {
    Ip(IpAddr),
    /// The connector's relay room.
    Room,
}

/// A bounded pool of slots: the pre-auth gate (the phone server's: 64 handshakes in all, 8
/// per IP and for the room), and the pairings' (16 and 4).
pub(super) struct Gates {
    all: Arc<Semaphore>,
    per: Arc<Mutex<HashMap<Origin, usize>>>,
    per_max: usize,
}

/// A slot of a `Gates`; freed when dropped.
pub(super) struct Gate {
    _permit: OwnedSemaphorePermit,
    origin: Origin,
    per: Arc<Mutex<HashMap<Origin, usize>>>,
}

impl Drop for Gate {
    fn drop(&mut self) {
        let mut m = self.per.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.origin) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.origin);
            }
        }
    }
}

impl Gates {
    pub(super) fn new(all: usize, per_max: usize) -> Gates {
        Gates { all: Arc::new(Semaphore::new(all)), per: Arc::new(Mutex::new(HashMap::new())), per_max }
    }

    /// A slot, or None when the global cap or the origin's is reached.
    pub(super) fn admit(&self, origin: Origin) -> Option<Gate> {
        let mut m = self.per.lock().unwrap_or_else(|e| e.into_inner());
        if m.get(&origin).is_some_and(|n| *n >= self.per_max) {
            return None;
        }
        let permit = self.all.clone().try_acquire_owned().ok()?;
        *m.entry(origin).or_insert(0) += 1;
        Some(Gate { _permit: permit, origin, per: self.per.clone() })
    }
}

/// At most REFUSALS_PER_WINDOW lines per window, then one count when it rolls over.
pub(super) struct Refusals {
    start: std::time::Instant,
    logged: u32,
    dropped: u32,
}

impl Refusals {
    pub(super) fn new(now: std::time::Instant) -> Refusals {
        Refusals { start: now, logged: 0, dropped: 0 }
    }

    /// The lines to write now.
    pub(super) fn note(&mut self, now: std::time::Instant, line: String) -> Vec<String> {
        let mut out = vec![];
        if now.duration_since(self.start) >= REFUSAL_WINDOW {
            if self.dropped > 0 {
                out.push(format!("… {} refusals not logged", self.dropped));
            }
            *self = Refusals::new(now);
        }
        if self.logged < REFUSALS_PER_WINDOW {
            self.logged += 1;
            out.push(line);
        } else {
            self.dropped += 1;
        }
        out
    }
}

/// The controllers' keys and names, from controllers.json.
pub(super) type Allowed = HashMap<Vec<u8>, String>;

pub(super) fn load_allowed(root: &Path) -> Result<Allowed> {
    Ok(files::controllers(&files::dir(root))
        .list()
        .context(files::CONTROLLERS)?
        .into_iter()
        .filter_map(|c| B64.decode(&c.pubkey).ok().map(|k| (k, c.name)))
        .collect())
}

/// R1's connector hello: the protocol only (decision 6). Only a connector without a judge answers it: R1's test
/// fixtures (R2d decision 13).
pub(super) fn judge_r1(hello: &Hello) -> Result<Welcome, Refuse> {
    if let Some(agreed) = proto::SUPPORTED.agree(hello.range()) {
        return Ok(Welcome { worker: cli::code_name(&hostname()), release: link::release(), proto: agreed, update: None, relay_token: None });
    }
    Err(Refuse {
        kind: "no_updater".into(),
        detail: format!(
            "{} speaks worker protocol {}, this laptop {}; it runs dat without self-update, so its owner must update it there",
            hostname(),
            proto::SUPPORTED,
            hello.range()
        ),
        extra: Default::default(),
    })
}

/// An admitted connection, its daemon socket open and the `via` preamble written.
struct Admitted<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    s: Secure<WsLink<S>>,
    key: Vec<u8>,
    name: String,
    stamp: Stamp,
    sock: UnixStream,
    conn: LiveConn,
}

/// What a handshake let in.
enum Admission<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    Device(Admitted<S>),
    /// A pairing handshake, and the secret it was under.
    Pairing(Secure<WsLink<S>>, [u8; 32]),
}

/// The Noise accept, the connector hello, the connector.sock connect and the preamble.
/// `Ok(None)`: refused at the hello (the laptop was told why).
async fn admission<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: &Arc<Ctx>, link: WsLink<S>) -> Result<Option<Admission<S>>> {
    let mut under = None;
    let psk = || {
        under = ctx.psk();
        under
    };
    let accepted = noise::accept(link, &ctx.key, Purpose::Worker, |k, stamp| ctx.check(k, stamp), psk).await?;
    let (mut s, stamp) = match accepted {
        Accepted::Device(s, stamp) => (s, stamp),
        Accepted::Pairing(s) => return Ok(Some(Admission::Pairing(s, under.context("a pairing handshake without a secret")?))),
    };
    s.cap_json(JSON_CAP);
    let key = s.remote_key().to_vec();
    let Some(Ctl::Hello(hello)) = link::recv_ctl(&mut s).await? else { bail!("{}: no connector hello", noise::fingerprint(&key)) };
    // Revoked while it shook hands: told as any unknown controller is, before its hello is judged (which may record
    // what it asked for and start an update).
    if !ctx.allowed.borrow().contains_key(&key) {
        dat_remote::noise::Link::refuse(s.link_mut(), "unknown controller").await;
        bail!("unknown controller");
    }
    let answer = ctx.answer(&hello, &key).await;
    // Revoked while its hello was judged: told as any unknown controller is, whatever the answer was.
    let known = ctx.allowed.borrow().get(&key).cloned();
    let Some(name) = known else {
        dat_remote::noise::Link::refuse(s.link_mut(), "unknown controller").await;
        bail!("unknown controller");
    };
    let welcome = match answer {
        Some(Ok(w)) => w,
        Some(Err(r)) => {
            ctx.refused(format!("refused {}: {}", noise::fingerprint(&key), r.detail));
            link::send_ctl(&mut s, &Ctl::Refuse(r)).await?;
            return Ok(None);
        }
        // The barrier is closed with nothing to tell: as R1's connector with its daemon down.
        None => bail!("{}: no welcome yet (the daemon doesn't answer, or the update is recovering)", noise::fingerprint(&key)),
    };
    // No daemon: close without a welcome, and the laptop retries (its daemon is restarting).
    let mut sock = UnixStream::connect(connector_socket_path(&ctx.root)).await.context("the daemon's connector.sock")?;
    let conn = ctx.register(&key, &sock)?;
    proto::write_msg(&mut sock, &Msg::Via { principal: proto::key_principal(&key), controller: name.clone() }).await?;
    link::send_ctl(&mut s, &Ctl::Welcome(welcome)).await?;
    Ok(Some(Admission::Device(Admitted { s, key, name, stamp, sock, conn })))
}

/// Admits one connection within `deadline` (the dial or accept counted), then splices it to
/// the daemon with no deadline.
pub(super) async fn admit_link<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: Arc<Ctx>, link: WsLink<S>, gate: Gate, deadline: Instant, label: &str) {
    let admitted = tokio::time::timeout_at(deadline, admission(&ctx, link)).await;
    let origin = gate.origin;
    drop(gate);
    let a = match admitted {
        Ok(Ok(Some(Admission::Device(a)))) => a,
        // The owner's confirmation takes its time: the pairing has bounds of its own, and a
        // slot of the pairings' pool from here to its end.
        Ok(Ok(Some(Admission::Pairing(mut s, secret)))) => {
            let Some(_slot) = ctx.pairings.admit(origin) else {
                ctx.refused(format!("refused pairing {label}: too many pairing attempts at once"));
                let why = "too many pairing attempts at once; try again in a minute".to_string();
                let _ = tokio::time::timeout(Duration::from_secs(2), link::send_ctl(&mut s, &Ctl::Refused { why })).await;
                return;
            };
            if let Err(e) = pairing(ctx.clone(), s, secret).await {
                ctx.refused(format!("refused pairing {label}: {e:#}"));
            }
            return;
        }
        Ok(Ok(None)) => return,
        Ok(Err(e)) => return ctx.refused(format!("refused {label}: {e:#}")),
        Err(_) => return ctx.refused(format!("refused {label}: no handshake within {} s", ctx.tuning.handshake.as_secs())),
    };
    let Admitted { s, key, name, stamp, sock, conn } = a;
    let (root, k) = (ctx.root.clone(), key.clone());
    let touched = tokio::task::spawn_blocking(move || files::controllers(&files::dir(&root)).touch(&k, crate::db::now(), stamp)).await;
    if let Ok(Err(e)) = touched {
        log(&format!("controllers.json: {e:#}"));
    }
    match link::worker_pump(s, sock, ctx.revoked(key.clone())).await {
        Ended::Revoked => log(&format!("closed {name:?} ({}): no longer a controller", noise::fingerprint(&key))),
        Ended::Unpair(tx) => unpair(&ctx, &key, &name, tx).await,
        Ended::Closed => {}
    }
    drop(conn);
}

/// A laptop's `unpair` (spec §5.5): its key leaves controllers.json (with its pairing's
/// retry record) and `allowed` is reloaded; the laptop then hears `unpaired: true` ("the key
/// is removed"). Only after that are its connections cut off from the daemon (4401 came with
/// the reload) and its ops cancelled, which can take the drain limit. The answer is best effort
/// (`ACK_LIMIT`): a laptop that stops reading never holds up its own revocation.
pub(super) async fn unpair<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: &Arc<Ctx>, key: &[u8], name: &str, mut tx: noise::SecureTx<S>) {
    let fp = noise::fingerprint(key);
    let (c, k) = (ctx.clone(), key.to_vec());
    let removed = tokio::task::spawn_blocking(move || -> Result<Result<()>> {
        let dir = files::dir(&c.root);
        {
            let _l = store::lock(&dir)?;
            files::controllers(&dir).remove_key_locked(&k)?;
            files::forget_used_locked(&c.root, Some(&[B64.encode(&k)][..]), crate::db::now())?;
        }
        Ok(c.refresh())
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r);
    let refreshed = match removed {
        Err(e) => {
            log(&format!("unpair {name:?} ({fp}): {e:#}"));
            let _ = tokio::time::timeout(ACK_LIMIT, tx.send(&dat_remote::wire::Frame::Json(serde_json::json!({"unpaired": false})))).await;
            return;
        }
        Ok(r) => r.is_ok(),
    };
    // A reload that failed admits nobody (logged): the key is out either way, but the laptop
    // only hears `true` once the reload confirmed it.
    // Not cancel-safe, so the sender is dropped whatever the send came to.
    let acked = tokio::time::timeout(ACK_LIMIT, tx.send(&dat_remote::wire::Frame::Json(serde_json::json!({"unpaired": refreshed})))).await;
    drop(tx);
    if acked.is_err() {
        log(&format!("unpair {name:?} ({fp}): its laptop didn't take the answer in {} s", ACK_LIMIT.as_secs()));
    }
    ctx.sever(key).await;
    match cli::cancel_principal(&ctx.root, &proto::key_principal(key)).await {
        Ok(Some(n)) => log(&format!("unpaired {name:?} ({fp}) at its laptop's request: {n} running ops cancelled")),
        Ok(None) => log(&format!("unpaired {name:?} ({fp}) at its laptop's request: no daemon to cancel its ops")),
        Err(e) => log(&format!("unpaired {name:?} ({fp}) at its laptop's request; cancel_principal: {e:#}")),
    }
}

/// How long `unpair` tries to send its answer before it goes on without it.
const ACK_LIMIT: Duration = if cfg!(test) { Duration::from_secs(1) } else { Duration::from_secs(5) };

/// Drops a connection at once when no handshake slot is free. Accept errors (EMFILE…) back
/// off 100 ms, doubling to 1 s while they repeat.
pub(super) async fn accept_loop(ctx: Arc<Ctx>, l: TcpListener) {
    let mut pause = Duration::ZERO;
    loop {
        match l.accept().await {
            Ok((stream, peer)) => {
                pause = Duration::ZERO;
                let Some(gate) = ctx.gates.admit(Origin::Ip(peer.ip())) else {
                    drop(stream);
                    ctx.refused(format!("refused {peer}: too many handshakes"));
                    continue;
                };
                let c = ctx.clone();
                ctx.spawn(async move {
                    let deadline = Instant::now() + c.tuning.handshake;
                    let label = peer.to_string();
                    match tokio::time::timeout_at(deadline, dat_remote::ws::accept_path(stream, "/v1/worker")).await {
                        Ok(Ok(link)) => admit_link(c, link, gate, deadline, &label).await,
                        Ok(Err(e)) => c.refused(format!("refused {label}: {e:#}")),
                        Err(_) => c.refused(format!("refused {label}: no upgrade within {} s", c.tuning.handshake.as_secs())),
                    }
                });
            }
            Err(e) => {
                ctx.refused(format!("accept: {e}"));
                pause = (pause * 2).clamp(Duration::from_millis(100), Duration::from_secs(1));
                tokio::time::sleep(pause).await;
            }
        }
    }
}
