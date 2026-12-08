use super::*;

/// An admitted dialer: its handoff channel, connection id, the room's pass, its reservation
/// (decision 6) and, hosted, its place among its IP's waiting dialers (decision 7).
pub(super) struct Admitted {
    rx: oneshot::Receiver<Handoff>,
    id: String,
    pass: Option<Pass>,
    slot: SpliceSlot,
    dial: Option<DialGuard>,
}

pub(super) enum Admit {
    Wait(Box<Admitted>),
    Refuse(u16, &'static str),
}

/// `ip` is the dialer's `ip_key`.
pub(super) async fn phone(state: Arc<State>, ws: Ws, room: String, guard: IpGuard, ip: IpAddr) {
    let mut id = [0u8; 16];
    if getrandom::fill(&mut id).is_err() {
        return close(ws, CLOSE_OFFLINE, "unavailable").await;
    }
    let id = B64.encode(id);
    let daily = state.daily(&room);
    // Self-hosted: a room over its bytes for today takes no dialer until UTC midnight.
    let capped = daily.as_ref().is_some_and(Daily::at_cap);
    let admit = {
        let mut rooms = locked(&state.rooms);
        match rooms.get_mut(&room) {
            None => Admit::Refuse(CLOSE_OFFLINE, "host offline"),
            Some(_) if capped => Admit::Refuse(CLOSE_BUSY, "busy"),
            Some(r) if r.pending.len() >= state.limits.max_pending => {
                Admit::Refuse(CLOSE_BUSY, "busy")
            }
            // Hosted: the room's pairs, waiting or spliced, are capped (decision 6).
            Some(Room {
                pass: Some(p),
                shared,
                ..
            }) if shared.reserved.load(Ordering::Relaxed) >= p.quotas.splices_per_room as usize => {
                Admit::Refuse(CLOSE_BUSY, "busy")
            }
            Some(r) => {
                let dial = match &r.pass {
                    None => Ok(None),
                    Some(p) => DialRates::admit(
                        &state.dials,
                        &room,
                        ip,
                        &p.quotas,
                        tokio::time::Instant::now(),
                    )
                    .map(Some),
                };
                match dial {
                    Err(()) => Admit::Refuse(CLOSE_BUSY, "busy"),
                    Ok(dial) => match r.control.try_send(id.clone()) {
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            Admit::Refuse(CLOSE_BUSY, "busy")
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            Admit::Refuse(CLOSE_OFFLINE, "host offline")
                        }
                        Ok(()) => {
                            let (tx, rx) = oneshot::channel();
                            r.pending.insert(id.clone(), tx);
                            Admit::Wait(Box::new(Admitted {
                                rx,
                                id,
                                pass: r.pass.clone(),
                                slot: SpliceSlot::new(&r.shared),
                                dial,
                            }))
                        }
                    },
                }
            }
        }
    };
    let Admitted {
        rx,
        id,
        pass,
        slot,
        dial,
    } = match admit {
        Admit::Refuse(code, why) => return close(ws, code, why).await,
        Admit::Wait(a) => *a,
    };
    let pass = pass.as_ref();
    log(&room, "phone waiting");

    // While waiting, keep reading the phone: its Noise first message usually arrives before
    // the host's data socket does (a little is kept and passed on), and a phone that goes away
    // frees its slots at once.
    let mut ws = ws;
    let mut rx = rx;
    let mut early: Vec<Message> = Vec::new();
    let mut early_bytes = 0;
    let deadline = tokio::time::sleep(state.limits.splice_timeout);
    tokio::pin!(deadline);
    let waited = loop {
        tokio::select! {
            h = &mut rx => break match h {
                Ok(h) => Waited::Host(Box::new(h)),
                Err(_) => Waited::HostGone,
            },
            _ = &mut deadline => break Waited::Timeout,
            m = ws.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    early_bytes += b.len();
                    if early.len() >= MAX_EARLY_MSGS || early_bytes > MAX_EARLY_BYTES {
                        break Waited::Refuse(CLOSE_POLICY, "wait for the host");
                    }
                    early.push(Message::Binary(b));
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Text(_) | Message::Frame(_))) => {
                    break Waited::Refuse(CLOSE_UNSUPPORTED, "binary only")
                }
                Some(Ok(Message::Close(_))) => break Waited::PhoneClosed,
                _ => break Waited::PhoneGone,
            },
            c = state.dropped(&room, pass) => break Waited::Dropped(c),
        }
    };
    // No longer waiting: the IP's pending count goes back (its dial stays in the window).
    drop(dial);
    if !matches!(waited, Waited::Host(_) | Waited::HostGone) {
        if let Some(r) = locked(&state.rooms).get_mut(&room) {
            r.pending.remove(&id);
        }
    }
    // Any way out but a handoff: our pending entry is gone (above), so no new handoff can
    // come; one the data handler sent before that is still in the channel and gets its own
    // close code, so its owner is not left hanging. Each owner close runs together with the
    // dialer's: each waits for its peer, and the owner mustn't delay the dialer.
    let buffered = if matches!(waited, Waited::Host(_) | Waited::HostGone) {
        None
    } else {
        rx.close();
        take_buffered(&mut rx)
    };
    let dropped = match waited {
        Waited::Dropped(c) => Some(c),
        _ => None,
    };
    let owner = async move {
        if let Some(h) = buffered {
            if let Some(code) = dropped {
                close(h.ws, code, reason_of(code)).await
            } else {
                close(h.ws, CLOSE_OFFLINE, "phone gone").await
            }
        }
    };
    match waited {
        Waited::Host(host) => {
            log(&room, "spliced");
            let Handoff {
                ws: owner_ws,
                _guard: owner_slot,
                pass: owner_pass,
            } = *host;
            let pass = owner_pass.as_ref().or(pass);
            let stop = state.dropped(&room, pass);
            let shared = &slot.0;
            // Hosted: the pair counts to its owner token's usage, one splice now (decision 11).
            let usage = match (&state.limits.admission, pass) {
                (Admission::Tokens(t), Some(p)) => Some(t.usage_key(p, &room)),
                _ => None,
            };
            if let Some(u) = &usage {
                u.add(0, 0, 1);
            }
            let charge = Charge::new(shared.bucket.clone(), daily, usage, shared.capped.clone());
            let how = splice(ws, owner_ws, state.limits.idle, early, stop, &charge).await;
            drop((guard, owner_slot));
            let to_owner = charge.to_owner.load(Ordering::Relaxed);
            let from_owner = charge.from_owner.load(Ordering::Relaxed);
            log(&room, &closed_line(how, to_owner, from_owner));
        }
        Waited::HostGone => close(ws, CLOSE_OFFLINE, "host offline").await,
        Waited::PhoneGone => {
            log(&room, "phone left while waiting");
            owner.await;
        }
        Waited::PhoneClosed => {
            log(&room, "phone left while waiting");
            // Reading on sends the close reply tungstenite queued, then ends.
            tokio::join!(
                async {
                    let _ = tokio::time::timeout(CLOSE_TIMEOUT_EACH, async {
                        while let Some(Ok(_)) = ws.next().await {}
                    })
                    .await;
                },
                owner
            );
        }
        Waited::Timeout => {
            log(&room, "splice timeout");
            tokio::join!(close(ws, CLOSE_TIMEOUT, "splice timeout"), owner);
        }
        Waited::Refuse(code, why) => {
            tokio::join!(close(ws, code, why), owner);
        }
        Waited::Dropped(_) => {
            tokio::join!(close(ws, CLOSE_OFFLINE, "host offline"), owner);
        }
    }
}
