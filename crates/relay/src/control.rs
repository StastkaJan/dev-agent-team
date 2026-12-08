use super::*;

pub(super) async fn control(state: Arc<State>, mut ws: Ws, room: String, _guard: Guard, pass: Option<Pass>) {
    // The owner token's rate in `Tokens` mode, else `--room-rate` (decision 9).
    let rate = match &pass {
        Some(p) => Some(Rate {
            per_sec: p.quotas.room_rate,
            burst: p.quotas.room_burst,
        }),
        None => state.limits.room_rate,
    };
    let bucket = rate.and_then(Bucket::new);
    if pass.is_some() && bucket.is_none() {
        // Decision 20: a hosted room is never served without a bucket. Snapshot entries with a
        // zero quota never get here; this is the backstop.
        let r = Refused {
            code: CLOSE_TOKEN,
            reason: admission::TOKEN_REASON,
        };
        return refuse(ws, &room, r).await;
    }
    let (tx, mut rx) = mpsc::channel::<String>(CONTROL_QUEUE);
    let gen = state.gen.fetch_add(1, Ordering::Relaxed);
    let refused = {
        let mut rooms = locked(&state.rooms);
        let held = rooms.get(&room).and_then(|r| r.pass.as_ref());
        if held
            .zip(pass.as_ref())
            .is_some_and(|(old, new)| old.org != new.org)
        {
            // Decision 3: only a token of the owner's org may take the room over; the current
            // owner keeps it.
            Some((
                CLOSE_REPLACED,
                "room held by another org",
                "room held by another org",
            ))
        } else if let Some(why) = pass
            .as_ref()
            .and_then(|p| room_quota(&state.live_rooms(&room), p))
        {
            Some((CLOSE_QUOTA, why, why))
        } else if !rooms.contains_key(&room) && rooms.len() >= state.limits.max_rooms {
            Some((CLOSE_BUSY, "busy", "too many rooms"))
        } else {
            // A takeover keeps the waiting dialers; a takeover or a reconnect finds the room's
            // reservations of pairs still open.
            let pending = rooms
                .remove(&room)
                .map(|old| old.pending)
                .unwrap_or_default();
            let shared = state.per_room(&room, bucket);
            // A room whose state outlived its last registration (a pair still open) takes this
            // registration's rate: the quotas of the token's current snapshot entry.
            if let (Some(b), Some(r)) = (&shared.bucket, rate) {
                b.set_rate(r, tokio::time::Instant::now());
            }
            *locked(&shared.owner) = pass.as_ref().map(|p| (p.id.clone(), p.org.clone()));
            // Dropping the old room's sender is what closes the old control socket (4409).
            rooms.insert(
                room.clone(),
                Room {
                    gen,
                    control: tx,
                    pending,
                    pass: pass.clone(),
                    shared,
                },
            );
            None
        }
    };
    if let Some((code, why, logged)) = refused {
        log(&room, &format!("refused: {logged}"));
        return close(ws, code, why).await;
    }
    log(&room, "host connected");

    let idle = state.limits.idle;
    // The first tick is immediate: a Ping right after registering tells the host (and the
    // tests) that the room is live.
    let mut tick = tokio::time::interval((idle / 3).max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heard = Instant::now();
    let mut replaced = false;
    let mut violation = false;
    let mut quiet = false;
    let mut dropped: Option<u16> = None;
    let pass = pass.as_ref();
    loop {
        // The two sends below race a reload too: an owner that stopped reading would otherwise
        // hold a dropped room open for up to WRITE_TIMEOUT. Known gap: no test covers a send
        // blocked that way (it needs a controllable sink in place of the real socket).
        tokio::select! {
            id = rx.recv() => match id {
                Some(id) => {
                    let text = format!("{{\"incoming\":\"{id}\"}}");
                    let sent = tokio::select! {
                        ok = send(&mut ws, Message::Text(text.into())) => ok,
                        c = state.dropped(&room, pass) => { dropped = Some(c); false }
                    };
                    if !sent { break }
                }
                None => { replaced = true; break }
            },
            _ = tick.tick() => {
                if heard.elapsed() >= idle { quiet = true; break }
                let sent = tokio::select! {
                    ok = send(&mut ws, Message::Ping(Vec::new().into())) => ok,
                    c = state.dropped(&room, pass) => { dropped = Some(c); false }
                };
                if !sent { break }
            }
            m = ws.next() => match m {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => heard = Instant::now(),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                // The host says nothing on the control socket.
                Some(Ok(_)) => { violation = true; break }
            },
            c = state.dropped(&room, pass) => { dropped = Some(c); break }
        }
    }
    if replaced {
        log(&room, "host replaced");
        return close(ws, CLOSE_REPLACED, "replaced").await;
    }
    {
        let mut rooms = locked(&state.rooms);
        // Only our own entry: a newer owner is never evicted.
        if rooms.get(&room).is_some_and(|r| r.gen == gen) {
            // Dropping the pending senders fails the waiting phones right away.
            rooms.remove(&room);
        }
    }
    if let Some(code) = dropped {
        log(&room, dropped_why(code));
        return close(ws, code, reason_of(code)).await;
    }
    log(&room, "host gone");
    if violation {
        close(ws, CLOSE_POLICY, "control socket is for the relay only").await;
    } else if quiet {
        close(ws, CLOSE_TIMEOUT, "idle").await;
    }
}

/// Decision 3: the quota a new room of `pass` would exceed, if any, given the other rooms'
/// live `PerRoom`s (`State::live_rooms`). A room counts while its `PerRoom` lives: registered,
/// or with pairs still open after its control socket ended (else a token could cycle rooms and
/// get a fresh bucket for each).
pub(super) fn room_quota(others: &[Arc<PerRoom>], pass: &Pass) -> Option<&'static str> {
    let owners: Vec<(String, String)> = others
        .iter()
        .filter_map(|p| locked(&p.owner).clone())
        .collect();
    let q = &pass.quotas;
    if owners.iter().filter(|(id, _)| *id == pass.id).count() >= q.rooms_per_token as usize {
        Some("quota: rooms per token")
    } else if owners.iter().filter(|(_, org)| *org == pass.org).count() >= q.rooms_per_org as usize
    {
        Some("quota: rooms per org")
    } else {
        None
    }
}

pub(super) async fn send(ws: &mut Ws, m: Message) -> bool {
    matches!(
        tokio::time::timeout(WRITE_TIMEOUT, ws.send(m)).await,
        Ok(Ok(()))
    )
}
