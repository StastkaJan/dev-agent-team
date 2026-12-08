use super::*;

/// After `rx.close()`: a handoff sent before the close, but not yet received.
pub(super) fn take_buffered<T>(rx: &mut oneshot::Receiver<T>) -> Option<T> {
    rx.try_recv().ok()
}

pub(super) enum Waited {
    Host(Box<Handoff>),
    HostGone,
    PhoneGone,
    /// The phone sent a close frame: it gets the reply.
    PhoneClosed,
    Timeout,
    Refuse(u16, &'static str),
    /// The room may no longer be served (an allow-list reload, a token no longer valid): the
    /// owner-side close code.
    Dropped(u16),
}

/// Milliseconds since `base` of the last frame received from one leg.
pub(super) struct Activity {
    base: Instant,
    last: AtomicU64,
}

impl Activity {
    fn new(base: Instant) -> Activity {
        Activity {
            base,
            last: AtomicU64::new(0),
        }
    }
    fn touch(&self) {
        self.last
            .store(self.base.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    fn since(&self) -> Duration {
        Duration::from_millis(
            (self.base.elapsed().as_millis() as u64)
                .saturating_sub(self.last.load(Ordering::Relaxed)),
        )
    }
}

pub(super) enum End {
    /// The peer closed (or dropped); carries its close frame if any.
    Closed(Option<CloseFrame>),
    /// The peer sent something the relay doesn't carry.
    Violation,
    /// The other side stopped reading.
    Stalled,
    /// Reading from the peer failed (1009 for an oversize message, else 1011).
    Failed(u16),
    /// The room went over its bytes for today.
    Quota,
}

pub(super) type Sink = tokio::sync::Mutex<SplitSink<Ws, Message>>;

/// Forward every binary message from `rx` to `tx` as is, each once `charge` lets it pass (the
/// room's bucket: a fast leg is read more slowly; its daily cap). `to_owner`: `rx` is the
/// dialer's. Ping and Pong are per hop: they count as this leg's activity (`act`) and go no
/// further, so neither end can take the relay's answers for the other end's. A leg waiting on
/// the bucket is not read, so the wait counts as its activity: it is never idle (`idle`).
pub(super) async fn pump(
    rx: &mut SplitStream<Ws>,
    tx: &Sink,
    act: &Activity,
    charge: &Charge,
    to_owner: bool,
    idle: Duration,
) -> End {
    loop {
        let m = match rx.next().await {
            Some(Ok(m)) => m,
            None => return End::Closed(None),
            Some(Err(WsError::Capacity(_))) => return End::Failed(1009),
            Some(Err(_)) => return End::Failed(1011),
        };
        act.touch();
        let out = match m {
            Message::Binary(b) => {
                let take = charge.take(b.len(), to_owner);
                tokio::pin!(take);
                let mut tick = tokio::time::interval((idle / 3).max(Duration::from_millis(10)));
                let taken = loop {
                    tokio::select! {
                        r = &mut take => break r,
                        _ = tick.tick() => act.touch(),
                    }
                };
                act.touch();
                if taken.is_err() {
                    return End::Quota;
                }
                Message::Binary(b)
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(f) => return End::Closed(f),
            // Text frames have no place on a data socket.
            Message::Text(_) | Message::Frame(_) => return End::Violation,
        };
        if !send_on(tx, out).await {
            return End::Stalled;
        }
    }
}

/// One send on a shared half, the wait for the lock included, within the write timeout.
pub(super) async fn send_on(tx: &Sink, m: Message) -> bool {
    matches!(
        tokio::time::timeout(WRITE_TIMEOUT, async { tx.lock().await.send(m).await }).await,
        Ok(Ok(()))
    )
}

/// What to tell (`a`, the dialer; `b`, the owner) and why the pair ended.
pub(super) type Verdict = (Option<CloseFrame>, Option<CloseFrame>, &'static str);

/// The verdict for the pump that read `a` (`from_a`) or `b` ending with `e`.
pub(super) fn verdict(e: End, from_a: bool) -> Verdict {
    // (the side that was read, the side that was written, why)
    let (src, dst, why) = match e {
        // Pair-oriented, whichever leg went over the cap.
        End::Quota => return over_quota(),
        End::Closed(f) => (None, f.or_else(|| frame(1000, "closed")), "closed"),
        End::Violation => (
            frame(CLOSE_UNSUPPORTED, "binary only"),
            frame(CLOSE_UNSUPPORTED, "binary only"),
            "text frame",
        ),
        // The side that was read is the healthy one.
        End::Stalled => (frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled"),
        End::Failed(c) => (None, frame(c, "relay read error"), "read error"),
    };
    if from_a {
        (src, dst, why)
    } else {
        (dst, src, why)
    }
}

/// The room went over its bytes for today: the dialer is busy, the owner hears the quota.
pub(super) fn over_quota() -> Verdict {
    (
        frame(CLOSE_BUSY, "busy"),
        frame(CLOSE_QUOTA, "quota: room bytes per day"),
        "room bytes per day",
    )
}

/// The log line of a pair that ended (decision 15).
pub fn closed_line(why: &str, to_owner: u64, from_owner: u64) -> String {
    format!("pair closed: {why}, {to_owner} B to owner, {from_owner} B from owner")
}

/// Carry the pair until either side ends or either leg is silent for `idle`: the relay pings
/// each leg every `idle / 3`, and a leg that answers nothing is dead. Returns why it ended.
/// `early` is what the phone sent while waiting; it goes to the host first, unchanged, charged
/// as any other message. `charge` meters the pair (bucket, daily cap, counts).
/// `stop` resolving with an owner-side code (a reload dropped the room: 4403; the owner's token
/// is no longer valid: 4411) ends the pair with 4404 to `a` and that code to `b`.
/// It is raced in here, never by cancelling the splice from outside: the splice owns both
/// sockets, and dropping it would drop them without a close frame.
pub(super) async fn splice(
    a: Ws,
    b: Ws,
    idle: Duration,
    early: Vec<Message>,
    stop: impl Future<Output = u16>,
    charge: &Charge,
) -> &'static str {
    tokio::pin!(stop);
    let capped = charge.capped();
    tokio::pin!(capped);
    let dropped = |code: u16| -> Verdict {
        (
            frame(CLOSE_OFFLINE, "host offline"),
            frame(code, reason_of(code)),
            dropped_why(code),
        )
    };
    let (a_tx, mut a_rx) = a.split();
    let (b_tx, mut b_rx) = b.split();
    let (a_tx, b_tx): (Sink, Sink) = (a_tx.into(), b_tx.into());
    // None: all flushed; else how the pair ends.
    let mut early_end: Option<Verdict> = None;
    for m in early {
        let forward = async {
            if charge.take(m.len(), true).await.is_err() {
                return Err(());
            }
            Ok(send_on(&b_tx, m).await)
        };
        tokio::select! {
            r = forward => match r {
                Ok(true) => {}
                Ok(false) => {
                    early_end = Some((frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled"));
                    break;
                }
                Err(()) => { early_end = Some(over_quota()); break }
            },
            c = &mut stop => { early_end = Some(dropped(c)); break }
            () = &mut capped => { early_end = Some(over_quota()); break }
        }
    }
    // Both legs are heard from here: a flush that waited on the bucket is never idleness.
    let base = Instant::now();
    let (a_act, b_act) = (Activity::new(base), Activity::new(base));
    // (close for a, close for b, reason)
    let (to_a, to_b, why) = if let Some(end) = early_end {
        end
    } else {
        let watch = async {
            loop {
                let quiet = a_act.since().max(b_act.since());
                if quiet >= idle {
                    return;
                }
                tokio::time::sleep(idle - quiet).await;
            }
        };
        // true: the ping to `a` didn't go out (a stopped reading); false: the one to `b`.
        let keepalive = async {
            let mut tick = tokio::time::interval((idle / 3).max(Duration::from_millis(10)));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick is immediate: both legs were just heard.
            tick.tick().await;
            loop {
                tick.tick().await;
                if !send_on(&a_tx, Message::Ping(Vec::new().into())).await {
                    return true;
                }
                if !send_on(&b_tx, Message::Ping(Vec::new().into())).await {
                    return false;
                }
            }
        };
        tokio::select! {
            e = pump(&mut a_rx, &b_tx, &a_act, charge, true, idle) => verdict(e, true),
            e = pump(&mut b_rx, &a_tx, &b_act, charge, false, idle) => verdict(e, false),
            () = &mut capped => over_quota(),
            _ = watch => (frame(CLOSE_TIMEOUT, "idle"), frame(CLOSE_TIMEOUT, "idle"), "idle"),
            a_stalled = keepalive => if a_stalled {
                (None, frame(CLOSE_TIMEOUT, "peer stalled"), "peer stalled")
            } else {
                (frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled")
            },
            c = &mut stop => dropped(c),
        }
    };
    let (mut a_tx, mut b_tx) = (a_tx.into_inner(), b_tx.into_inner());
    tokio::join!(
        finish(&mut a_tx, &mut a_rx, to_a),
        finish(&mut b_tx, &mut b_rx, to_b)
    );
    why
}

pub(super) fn frame(code: u16, reason: &str) -> Option<CloseFrame> {
    Some(CloseFrame {
        code: code.into(),
        reason: reason.into(),
    })
}

/// Close one half with `f` (reserved codes such as 1005/1006 can't go on the wire: use 1000),
/// then wait briefly for the peer to answer.
pub(super) async fn finish(tx: &mut SplitSink<Ws, Message>, rx: &mut SplitStream<Ws>, f: Option<CloseFrame>) {
    let f = f.map(|mut f| {
        if !f.code.is_allowed() {
            f.code = 1000.into();
        }
        f
    });
    let sent = tokio::time::timeout(CLOSE_TIMEOUT_EACH, tx.send(Message::Close(f))).await;
    if !matches!(sent, Ok(Ok(()))) {
        return;
    }
    let _ = tokio::time::timeout(CLOSE_TIMEOUT_EACH, async {
        while let Some(Ok(_)) = rx.next().await {}
    })
    .await;
}
