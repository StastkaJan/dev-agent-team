use super::*;

/// Refuse every path but the protocol's with 426 "update the app".
/// The large Err type is the signature tungstenite requires.
#[allow(clippy::result_large_err)]
fn check_path(req: &Request, resp: Response) -> Result<Response, ErrorResponse> {
    if req.uri().path() == crate::PROTOCOL_PATH {
        return Ok(resp);
    }
    let mut r = ErrorResponse::new(Some("update the app".into()));
    *r.status_mut() = StatusCode::UPGRADE_REQUIRED;
    r.headers_mut()
        .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    Err(r)
}

pub(super) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

/// Send within the write timeout; a peer that stops reading is closed.
pub(super) async fn send<F: FrameIo>(s: &mut F, f: &Frame, within: Duration) -> Result<()> {
    tokio::time::timeout(within, s.send(f))
        .await
        .map_err(|_| anyhow!("peer stopped reading"))?
}

pub(super) fn json(m: &Msg) -> Frame {
    // Serializing a Msg cannot fail.
    Frame::Json(serde_json::to_value(m).unwrap_or_default())
}

pub(super) fn answer(id: u64, r: Result<Value, String>) -> Msg {
    match r {
        Ok(ok) => Msg::Ok { id, ok },
        Err(err) => Msg::Err { id, err },
    }
}

/// The keepalive tick: close a peer nothing decrypted from for the idle time, else ping it
/// (within the write timeout): a WS ping for the hop and an encrypted `Ping` the phone itself
/// answers, so a relay that answers WS pings can't keep a dead phone looking alive.
pub(super) fn keepalive<'a, F: FrameIo>(
    s: &'a mut F,
    ctx: &Ctx,
    n: u64,
) -> Result<impl std::future::Future<Output = Result<()>> + 'a> {
    if s.last_heard()
        .is_some_and(|h| h.elapsed() >= ctx.tuning.idle_after)
    {
        bail!("idle");
    }
    let wt = ctx.tuning.write_timeout;
    Ok(async move {
        tokio::time::timeout(wt, async {
            s.ping().await?;
            s.send(&json(&Msg::Ping { ping: n })).await
        })
        .await
        .map_err(|_| anyhow!("peer stopped reading"))?
    })
}

/// A direct connection: the WebSocket upgrade, then `serve_ws`. `gate` is held through the
/// upgrade and the handshake only, and both share one HANDSHAKE_TIMEOUT.
pub(super) async fn connection(ctx: Arc<Ctx>, stream: TcpStream, peer: SocketAddr, gate: Gate) {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let ws = tokio::time::timeout_at(
        deadline,
        tokio_tungstenite::accept_hdr_async_with_config(stream, check_path, Some(ws::config())),
    )
    .await;
    let e = match ws {
        Ok(Ok(ws)) => {
            return serve_ws(ctx, WsLink::new(ws), peer.to_string(), gate, deadline).await
        }
        Ok(Err(e)) => anyhow::Error::from(e),
        Err(_) => anyhow!("handshake timed out"),
    };
    drop(gate);
    ctx.refused(Some(format!("refused {peer}: {e:#}")));
}

/// A phone the relay announced: dial its data socket, then `serve_ws`. `deadline` (set when
/// the phone was offered) covers both, as HANDSHAKE_TIMEOUT covers upgrade and handshake.
pub(super) async fn relayed(
    ctx: Arc<Ctx>,
    relay: Arc<Owner>,
    id: String,
    gate: Gate,
    deadline: tokio::time::Instant,
) {
    let dialed = tokio::time::timeout_at(deadline, relay.dial_data(&id))
        .await
        .unwrap_or_else(|_| Err(anyhow!("timed out")));
    match dialed {
        Ok(ws) => serve_ws(ctx, WsLink::new(ws), "relay phone".into(), gate, deadline).await,
        Err(e) => {
            drop(gate);
            ctx.refused(Some(format!("refused relay phone: dial: {e:#}")));
        }
    }
}

/// Everything after the WebSocket is up, the same for direct and relayed phones: the Noise
/// handshake (by `deadline`, holding `gate`), then the pairing or the device loop. `label`
/// names the peer in refusal lines.
async fn serve_ws<S>(
    ctx: Arc<Ctx>,
    link: WsLink<S>,
    label: String,
    gate: Gate,
    deadline: tokio::time::Instant,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let used_secret = std::sync::Mutex::new(None);
    let accepted = tokio::time::timeout_at(deadline, async {
        let dir = ctx.dir.clone();
        noise::accept(
            link,
            &ctx.key,
            Purpose::Phone,
            |k, stamp| ctx.check(k, stamp),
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
    drop(gate);
    let s = match accepted {
        Ok(a) => a,
        Err(e) => return ctx.refused(Some(format!("refused {label}: {e:#}"))),
    };
    let (res, fp) = match s {
        Accepted::Pairing(s) => {
            let fp = fingerprint(s.remote_key());
            let secret = used_secret.lock().expect("secret lock").take();
            (pairing(&ctx, s, secret).await, fp)
        }
        Accepted::Device(s, stamp) => {
            let fp = fingerprint(s.remote_key());
            let key = s.remote_key().to_vec();
            (device(&ctx, s, Some((key, stamp))).await, fp)
        }
    };
    if let Err(e) = res {
        log(&ctx.dir, &format!("closed {fp}: {e:#}"));
    }
}

/// A desktop on the local socket: no key, so no stamp, take-over, touch or revocation.
pub(super) async fn local(ctx: Arc<Ctx>, stream: UnixStream) {
    if let Err(e) = device(&ctx, Plain::new(UnixLink::new(stream)), None).await {
        log(&ctx.dir, &format!("closed local: {e:#}"));
    }
}

pub(super) async fn pairing<L: noise::Link>(
    ctx: &Ctx,
    mut s: Secure<L>,
    secret: Option<[u8; 32]>,
) -> Result<()> {
    let first = tokio::time::timeout(HANDSHAKE_TIMEOUT, s.recv())
        .await
        .map_err(|_| anyhow!("no pairing request"))??;
    let Some(Frame::Json(v)) = first else {
        bail!("no pairing request")
    };
    let Ok(Msg::Pair { pair }) = serde_json::from_value::<Msg>(v) else {
        bail!("first message is not a pairing request")
    };
    let secret = secret.ok_or_else(|| anyhow!("no pairing open"))?;
    let (dir, name, key) = (
        ctx.dir.clone(),
        pair.device_name.clone(),
        s.remote_key().to_vec(),
    );
    let d =
        blocking(move || store::consume_pairing(&dir, secret, &name, &key, dat_api::now())).await?;
    log(
        &ctx.dir,
        &format!("paired {} {}", d.name, fingerprint(s.remote_key())),
    );
    // Before the reply, so the phone can connect as soon as it hears back.
    ctx.refresh();
    let reply = Msg::Paired {
        paired: PairedReply {
            host_name: host_name(),
            device_name: d.name,
        },
    };
    send(&mut s, &json(&reply), ctx.tuning.write_timeout).await
}

/// `changed()` of a watch that may be absent; an absent one never changes.
pub(super) async fn changed<T>(rx: &mut Option<watch::Receiver<T>>) -> Result<(), watch::error::RecvError> {
    match rx {
        Some(r) => r.changed().await,
        None => std::future::pending().await,
    }
}

/// The call loop. `who` is a phone's key and handshake stamp; None is the local socket,
/// which has no device record, no newest-wins and no revocation.
pub(super) async fn device<F: FrameIo>(ctx: &Ctx, mut s: F, who: Option<(Vec<u8>, Stamp)>) -> Result<()> {
    let fp = who
        .as_ref()
        .map_or_else(|| "local".to_string(), |(k, _)| fingerprint(k));
    let wt = ctx.tuning.write_timeout;
    let (mut generation, mut allowed, mut mine, mut key) = (None, None, None, None);
    if let Some((k, stamp)) = who {
        // Newest wins: a phone that reconnects replaces its old (maybe half-dead) connection.
        (generation, mine) = (ctx.generation(&k), Some(stamp));
        {
            let (dir, k) = (ctx.dir.clone(), k.clone());
            blocking(move || store::touch_device(&dir, &k, dat_api::now(), stamp)).await?;
        }
        allowed = Some(ctx.allowed.clone());
        key = Some(k);
    }
    let replaced = |g: &mut Option<watch::Receiver<Stamp>>| match (g, &mine) {
        (Some(g), Some(m)) => *g.borrow_and_update() != *m,
        _ => false,
    };
    if replaced(&mut generation) {
        bail!("replaced by a newer connection");
    }
    let mut events = ctx.events.subscribe();
    let mut calls: JoinSet<Msg> = JoinSet::new();
    let mut terms = Terminals::new(ctx.terms.clone(), ctx.sessions.clone());
    let mut ping = ticker(ctx.tuning.ping_every);
    ping.tick().await;
    // The number of the last encrypted `Ping` sent.
    let mut pings: u64 = 0;
    let revoked = |a: &mut Option<watch::Receiver<HashSet<Vec<u8>>>>| match (a, &key) {
        (Some(a), Some(k)) => !a.borrow_and_update().contains(k),
        _ => false,
    };
    if revoked(&mut allowed) {
        log(&ctx.dir, &format!("revoked {fp}: closed"));
        return Ok(());
    }
    loop {
        // Calls run concurrently and may answer out of order. Sends happen in the arm bodies,
        // never inside a select branch, since a send is not cancel-safe.
        tokio::select! {
            biased;
            r = changed(&mut allowed) => {
                if r.is_err() {
                    return Ok(()); // the server is shutting down
                }
                if revoked(&mut allowed) {
                    log(&ctx.dir, &format!("revoked {fp}: closed"));
                    return Ok(());
                }
            }
            _ = changed(&mut generation) => {
                if replaced(&mut generation) {
                    bail!("replaced by a newer connection");
                }
            }
            // Always read: past the in-flight cap a call is answered "busy" at once, so pongs
            // and terminal input keep flowing and the idle check stays truthful.
            f = s.recv() => match f? {
                Some(Frame::Json(v)) => {
                    let msg_id = v.get("id").and_then(Value::as_u64);
                    match serde_json::from_value::<Msg>(v) {
                        Ok(Msg::Call { id, call, args }) => {
                            // resize and detach are inline and cheap: never "busy".
                            let cheap = matches!(call.as_str(), "term_resize" | "term_detach");
                            if calls.len() >= MAX_INFLIGHT && !cheap {
                                let busy = Msg::Err { id, err: "busy".into() };
                                send(&mut s, &json(&busy), wt).await?;
                            } else if crate::TERM_COMMANDS.contains(&call.as_str()) {
                                if let Some(m) = terms.call(id, &call, args, &mut calls).await {
                                    send(&mut s, &json(&m), wt).await?;
                                }
                            } else {
                                let host = ctx.host.clone();
                                calls.spawn(async move {
                                    let r = std::panic::AssertUnwindSafe(dispatch::dispatch(host, &call, args)).catch_unwind().await;
                                    answer(id, r.unwrap_or_else(|_| Err("internal error".into())))
                                });
                            }
                        }
                        Ok(Msg::Ping { ping }) => {
                            send(&mut s, &json(&Msg::Pong { pong: ping }), wt).await?;
                        }
                        Ok(_) => {}
                        // Valid JSON that isn't a Msg: answered when it carries an id (so the
                        // caller isn't left waiting), else skipped as something from a newer app.
                        Err(e) => match msg_id {
                            Some(id) => {
                                let bad = Msg::Err { id, err: "bad message".into() };
                                send(&mut s, &json(&bad), wt).await?;
                            }
                            None => ctx.refused(Some(format!("skipped a message from {fp}: {e}"))),
                        },
                    }
                }
                Some(Frame::Term { session, data }) => {
                    if let Some(why) = terms.input(session, data) {
                        send(&mut s, &detached(session, why), wt).await?;
                    }
                }
                Some(Frame::Stream(_)) => bail!("unexpected stream frame"),
                None => return Ok(()),
            },
            Some(first) = terms.next_out() => terms.output(&mut s, first, wt).await?,
            Some(done) = calls.join_next() => {
                if let Ok(m) = done {
                    send(&mut s, &json(&m), wt).await?;
                }
            }
            e = events.recv() => match e {
                Ok((event, payload)) => send(&mut s, &json(&Msg::Event { event, payload }), wt).await?,
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            _ = ping.tick() => {
                pings += 1;
                keepalive(&mut s, ctx, pings)?.await?
            }
        }
        // Fairness: whichever arm woke, every lower one gets a bounded, non-blocking turn now,
        // so a flood of input or output can delay the others by one pass but never starve them.
        if let Some(first) = terms.try_next_out() {
            terms.output(&mut s, first, wt).await?;
        }
        for _ in 0..MAX_INFLIGHT {
            let Some(Some(done)) = calls.join_next().now_or_never() else {
                break;
            };
            if let Ok(m) = done {
                send(&mut s, &json(&m), wt).await?;
            }
        }
        for _ in 0..EVENT_BURST {
            match events.try_recv() {
                Ok((event, payload)) => {
                    send(&mut s, &json(&Msg::Event { event, payload }), wt).await?
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(broadcast::error::TryRecvError::Closed) => return Ok(()),
                Err(broadcast::error::TryRecvError::Empty) => break,
            }
        }
        if ping.tick().now_or_never().is_some() {
            pings += 1;
            keepalive(&mut s, ctx, pings)?.await?;
        }
    }
}
