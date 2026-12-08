use super::*;

/// Drops a connection at once when no handshake slot is free, so idle peers can't queue up
/// file descriptors. Accept errors (EMFILE…) back off 100 ms, doubling to 1 s while they repeat.
pub(super) async fn accept_loop(ctx: Arc<Ctx>, l: TcpListener, tx: mpsc::Sender<Arrival>) {
    let mut pause = Duration::ZERO;
    loop {
        match l.accept().await {
            Ok((stream, peer)) => {
                pause = Duration::ZERO;
                let Some(gate) = ctx.admit(Origin::Ip(peer.ip())) else {
                    drop(stream);
                    ctx.refused(Some(format!("refused {peer}: too many handshakes")));
                    continue;
                };
                if tx.send(Arrival::Tcp(stream, peer, gate)).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                ctx.refused(Some(format!("accept: {e}")));
                pause = (pause * 2).clamp(Duration::from_millis(100), Duration::from_secs(1));
                tokio::time::sleep(pause).await;
            }
        }
    }
}

/// Local peers skip the handshake gate: the socket's file mode already admitted them.
pub(super) async fn local_accept_loop(ctx: Arc<Ctx>, l: UnixListener, tx: mpsc::Sender<UnixStream>) {
    let mut pause = Duration::ZERO;
    loop {
        match l.accept().await {
            Ok((stream, _)) => {
                pause = Duration::ZERO;
                if tx.send(stream).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                ctx.refused(Some(format!("accept local: {e}")));
                pause = (pause * 2).clamp(Duration::from_millis(100), Duration::from_secs(1));
                tokio::time::sleep(pause).await;
            }
        }
    }
}

pub(super) fn ticker(every: Duration) -> tokio::time::Interval {
    let mut t = tokio::time::interval(every);
    t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    t
}

pub(super) async fn inbox_loop(ctx: Arc<Ctx>) {
    let mut watch = dat_api::InboxWatch::default();
    let mut tick = ticker(ctx.tuning.poll_every);
    loop {
        tick.tick().await;
        match watch.poll(&ctx.host).await {
            Ok(p) if p.changed => {
                let _ = ctx
                    .events
                    .send(("inbox-changed".into(), json!(p.open.len())));
            }
            Ok(_) => {}
            Err(e) => log(&ctx.dir, &format!("inbox poll: {e}")),
        }
    }
}

/// Separate from the inbox poll so a slow `dat` can't delay a revocation.
pub(super) async fn devices_loop(ctx: Arc<Ctx>) {
    let mut tick = ticker(ctx.tuning.poll_every);
    loop {
        tick.tick().await;
        let c = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || c.refresh()).await;
        ctx.refused(None);
    }
}

/// The relay control socket's last logged state; a line is written only when it changes, so a
/// relay that stays down costs one line, not one per retry.
#[derive(Default)]
pub(super) struct RelayState(String);

impl RelayState {
    /// Log the line for an owner-loop event, if it differs from the last one.
    pub(super) fn on(&mut self, dir: &Path, e: &Event) {
        let line = match e {
            Event::Connected => "relay connected".into(),
            Event::Closed {
                code: RELAY_REPLACED,
                ..
            } => "relay: another host took this room over".into(),
            Event::Closed {
                code: RELAY_BAD_ROOM,
                ..
            } => "relay refused the host secret: run dat remote relay init again?".into(),
            Event::Closed {
                code: RELAY_FORBIDDEN,
                ..
            } => "the relay doesn't allow this room: add --allow-room <room> on the relay \
                  (dat remote relay show prints the room)"
                .into(),
            Event::Closed {
                code,
                reason,
                registered: true,
            } => format!("relay lost: {code} {reason}"),
            Event::Closed {
                code,
                reason,
                registered: false,
            } => format!("relay refused: {code} {reason}"),
            Event::Ended {
                registered: true,
                why,
            } => format!("relay lost: {why}"),
            Event::Ended {
                registered: false,
                why,
            } => format!("relay refused: {why}"),
            Event::Unreachable(e) => format!("relay unreachable: {e}"),
        };
        self.say(dir, line);
    }

    fn say(&mut self, dir: &Path, line: String) {
        if self.0 != line {
            log(dir, &line);
            self.0 = line;
        }
    }
}

/// Keep the relay control socket up (see `Owner::run`), hand every phone the relay announces
/// to `run` and log the socket's state changes. Never logs the secret: it travels only in
/// the request header.
pub(super) async fn relay_loop(ctx: Arc<Ctx>, owner: Arc<Owner>, tx: mpsc::Sender<Arrival>) {
    let mut state = RelayState::default();
    owner
        .run(|id| offer(&ctx, &tx, id), |e| state.on(&ctx.dir, &e))
        .await
}

/// Take an announced phone if the room's pre-auth cap allows (else the relay times it out).
fn offer(ctx: &Ctx, tx: &mpsc::Sender<Arrival>, id: String) {
    let Some(gate) = ctx.admit(Origin::Relay) else {
        return ctx.refused(Some("refused relay phone: too many handshakes".into()));
    };
    // Every queued arrival holds a gate, and there are no more gates than queue slots, so
    // this only fails while the server is going away.
    // As for a direct connection, one HANDSHAKE_TIMEOUT covers the dial and the handshake.
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    if tx.try_send(Arrival::Relay(id, gate, deadline)).is_err() {
        ctx.refused(Some("refused relay phone: server busy".into()));
    }
}
