use super::*;

pub(super) enum Route {
    Control(String),
    Phone(String),
    Data(String, String),
    /// A well-formed path whose secret, room or connection id isn't the right base64url.
    BadId,
}

pub(super) fn is_b64url(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

pub(super) fn valid_id(s: &str) -> bool {
    s.len() == 22 && s.bytes().all(is_b64url)
}

/// The room a host secret (32 random bytes, base64url, 43 chars) owns: the first 16 bytes of
/// its SHA-256, base64url. None when it isn't a well-formed secret.
pub fn room_of_secret(secret: &str) -> Option<String> {
    if secret.len() != 43 || !secret.bytes().all(is_b64url) {
        return None;
    }
    let bytes = B64.decode(secret).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    Some(B64.encode(&Sha256::digest(&bytes)[..16]))
}

/// Header carrying the host secret (never the path: proxies log request lines).
pub const SECRET_HEADER: &str = "x-dat-relay-secret";

/// None for a path that isn't one of ours at all. `secret` is the secret header's value.
pub(super) fn route(path: &str, secret: Option<&str>) -> Option<Route> {
    let parts: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    let room = secret.and_then(room_of_secret);
    Some(match parts.as_slice() {
        // Each role-neutral path aliases the phone-era one.
        ["v1", "host"] | ["v1", "room"] => match room {
            Some(room) => Route::Control(room),
            None => Route::BadId,
        },
        ["v1", "phone", r] | ["v1", "dial", r] if valid_id(r) => Route::Phone(r.to_string()),
        // Anything that isn't a live connection id (a secret-like segment included) simply
        // finds nothing: 4404.
        ["v1", "host", id] | ["v1", "room", id] => match room {
            Some(room) => Route::Data(room, id.to_string()),
            None => Route::BadId,
        },
        ["v1", "phone" | "dial", _] => Route::BadId,
        _ => return None,
    })
}

/// The client IP in the last `X-Forwarded-For` entry (the one our proxy appended).
pub(super) fn forwarded_ip(h: &str) -> Option<IpAddr> {
    h.rsplit(',').next()?.trim().parse().ok()
}

/// What a per-IP slot is counted on: IPv4-mapped IPv6 is the IPv4 address, and an IPv6 client
/// is its /64 (one subscriber can use any address in it).
pub(super) fn ip_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let mut o = v6.octets();
                o[8..].fill(0);
                IpAddr::V6(o.into())
            }
        },
    }
}

pub(super) fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_NOISE + 1))
        .max_frame_size(Some(MAX_NOISE + 1))
}

pub(super) fn log(room: &str, event: &str) {
    // A room id is a capability: only a prefix is ever logged.
    eprintln!("room {} {event}", &room[..room.len().min(6)]);
}

/// What the upgrade callback saw: the route, the forwarded client IP and the
/// `Authorization` value (an owner's bearer token; kept only until it is checked).
pub(super) type Found = Arc<Mutex<Option<(Route, Option<IpAddr>, Option<String>)>>>;

#[allow(clippy::result_large_err)]
pub(super) async fn connection(state: Arc<State>, stream: TcpStream, peer: SocketAddr) {
    // Before the upgrade the per-IP slots are keyed by the TCP peer, unless a proxy fronts us
    // (then every peer is the proxy: no upgrade cap, and the open-socket slot is taken after
    // the upgrade). Refusals here just drop the TCP connection: there is no WS to close yet.
    let (pre_slot, upgrading) = if state.limits.trust_forwarded {
        (None, None)
    } else {
        let Some(open) = state.ip_slot(peer.ip()) else {
            return;
        };
        let Some(up) = state.upgrade_slot(peer.ip()) else {
            return;
        };
        (Some(open), Some(up))
    };
    let Ok(permit) = state.upgrades.clone().try_acquire_owned() else {
        return;
    };
    let found: Found = Arc::new(Mutex::new(None));
    let slot = found.clone();
    let check = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        let secret = req
            .headers()
            .get(SECRET_HEADER)
            .and_then(|v| v.to_str().ok());
        match route(req.uri().path(), secret) {
            Some(r) => {
                let fwd = req
                    .headers()
                    .get_all("x-forwarded-for")
                    .iter()
                    .next_back()
                    .and_then(|v| v.to_str().ok())
                    .and_then(forwarded_ip);
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                *locked(&slot) = Some((r, fwd, auth));
                Ok(resp)
            }
            None => {
                let mut r = ErrorResponse::new(Some("not found".into()));
                *r.status_mut() = StatusCode::NOT_FOUND;
                Err(r)
            }
        }
    };
    let up = tokio::time::timeout(
        UPGRADE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config())),
    )
    .await;
    drop((permit, upgrading));
    let Ok(Ok(ws)) = up else { return };
    let Some((route, fwd, auth)) = locked(&found).take() else {
        return;
    };
    let client = if state.limits.trust_forwarded {
        fwd.unwrap_or(peer.ip())
    } else {
        peer.ip()
    };
    if let (Admission::Tokens(t), Route::Control(_) | Route::Data(..)) =
        (&state.limits.admission, &route)
    {
        let t = t.clone();
        return hosted_owner(state, ws, route, t, auth, pre_slot, client).await;
    }
    let guard = match pre_slot {
        Some(g) => g,
        None => match state.ip_slot(client) {
            Some(g) => g,
            None => return close(ws, CLOSE_BUSY, "busy").await,
        },
    };
    match route {
        Route::BadId => close(ws, CLOSE_BAD_ROOM, "bad room").await,
        Route::Control(room) if !state.allowed(&room) => {
            log(&room, "refused: room not allowed");
            close(ws, CLOSE_FORBIDDEN, "room not allowed").await
        }
        Route::Control(room) => control(state, ws, room, Guard::Ip { _slot: guard }, None).await,
        // As if offline: a phone learns nothing about which rooms are allowed.
        Route::Phone(room) if !state.allowed(&room) => {
            close(ws, CLOSE_OFFLINE, "host offline").await
        }
        Route::Phone(room) => phone(state, ws, room, guard, ip_key(client)).await,
        Route::Data(room, _) if !state.allowed(&room) => {
            close(ws, CLOSE_FORBIDDEN, "room not allowed").await
        }
        Route::Data(room, id) => {
            let tx = locked(&state.rooms)
                .get_mut(&room)
                .and_then(|r| r.pending.remove(&id));
            // A reload since the lookup above may have removed the entry or the waiting dialer:
            // check again before choosing the code.
            match tx {
                None if !state.allowed(&room) => {
                    close(ws, CLOSE_FORBIDDEN, "room not allowed").await
                }
                None => close(ws, CLOSE_OFFLINE, "unknown connection").await,
                Some(tx) => {
                    let handoff = Handoff {
                        ws,
                        _guard: Guard::Ip { _slot: guard },
                        pass: None,
                    };
                    if let Err(h) = tx.send(handoff) {
                        if state.allowed(&room) {
                            close(h.ws, CLOSE_OFFLINE, "phone gone").await;
                        } else {
                            close(h.ws, CLOSE_FORBIDDEN, "room not allowed").await;
                        }
                    }
                }
            }
        }
    }
}

/// An owner socket (control or data) of a `Tokens`-mode relay. Admitted, it counts against its
/// token, not its IP (decision 8): it takes a token slot and gives back the slot taken before
/// the upgrade (behind a proxy no IP slot is taken). Refused, it holds an IP slot while it is
/// closed, as any unauthenticated socket.
pub(super) async fn hosted_owner(
    state: Arc<State>,
    ws: Ws,
    route: Route,
    t: Tokens,
    auth: Option<String>,
    pre_slot: Option<IpGuard>,
    client: IpAddr,
) {
    let max_pending = state.limits.max_pending;
    match route {
        Route::Control(room) => {
            let pass = match t.admit_fresh(auth.as_deref()).await {
                Ok(p) => p,
                Err(r) => return refuse_unslotted(&state, ws, pre_slot, client, &room, r).await,
            };
            let Some(slot) = state.token_slot(&pass.id, token_cap(&pass, max_pending)) else {
                return refuse_unslotted(&state, ws, pre_slot, client, &room, TOKEN_BUSY).await;
            };
            drop(pre_slot);
            control(state, ws, room, Guard::Token { _slot: slot }, Some(pass)).await
        }
        Route::Data(room, id) => {
            // Ok(None): no such room; Ok(Some((slot, None, _))): an admitted owner socket for no
            // waiting dialer; Err: the owner's token doesn't hold the room, or its sockets are
            // at the cap (the entry is kept for a data socket that gets a slot).
            let found = {
                let mut rooms = locked(&state.rooms);
                match rooms.get_mut(&room) {
                    None => Ok(None),
                    Some(r) => match &r.pass {
                        None => Err(Refused {
                            code: CLOSE_TOKEN,
                            reason: admission::TOKEN_REASON,
                        }),
                        Some(p) => t
                            .check_data(auth.as_deref(), p)
                            .and_then(|()| {
                                state
                                    .token_slot(&p.id, token_cap(p, max_pending))
                                    .ok_or(TOKEN_BUSY)
                            })
                            .map(|slot| Some((slot, r.pending.remove(&id), p.clone()))),
                    },
                }
            };
            match found {
                Err(r) => refuse_unslotted(&state, ws, pre_slot, client, &room, r).await,
                Ok(None) => {
                    let Some(_ip) = pre_slot.or_else(|| state.ip_slot(client)) else {
                        return close(ws, CLOSE_BUSY, "busy").await;
                    };
                    close(ws, CLOSE_OFFLINE, "unknown connection").await
                }
                Ok(Some((slot, tx, pass))) => {
                    drop(pre_slot);
                    let Some(tx) = tx else {
                        return close(ws, CLOSE_OFFLINE, "unknown connection").await;
                    };
                    let handoff = Handoff {
                        ws,
                        _guard: Guard::Token { _slot: slot },
                        pass: Some(pass),
                    };
                    if let Err(h) = tx.send(handoff) {
                        if h.pass.as_ref().is_some_and(|p| t.valid(p)) {
                            close(h.ws, CLOSE_OFFLINE, "phone gone").await;
                        } else {
                            close(h.ws, CLOSE_TOKEN, reason_of(CLOSE_TOKEN)).await;
                        }
                    }
                }
            }
        }
        // `connection` routes only owner sockets here.
        Route::Phone(_) | Route::BadId => close(ws, CLOSE_BAD_ROOM, "bad room").await,
    }
}

/// A token's owner already holds all the sockets its rooms may need (decision 8).
pub(super) const TOKEN_BUSY: Refused = Refused {
    code: CLOSE_BUSY,
    reason: "busy",
};

/// Close a refused owner socket, holding an IP slot meanwhile (none free: 4429, unlogged).
pub(super) async fn refuse_unslotted(
    state: &Arc<State>,
    ws: Ws,
    pre_slot: Option<IpGuard>,
    client: IpAddr,
    room: &str,
    r: Refused,
) {
    let Some(_ip) = pre_slot.or_else(|| state.ip_slot(client)) else {
        return close(ws, CLOSE_BUSY, "busy").await;
    };
    if r == TOKEN_BUSY {
        log(room, "refused: its token's sockets are at the cap");
        return close(ws, r.code, r.reason).await;
    }
    refuse(ws, room, r).await
}

/// Close an owner socket that admission refused, with one log line naming the reason.
pub(super) async fn refuse(ws: Ws, room: &str, r: Refused) {
    log(room, &format!("refused: {}", r.reason));
    close(ws, r.code, r.reason).await
}

/// Send a close frame, then wait briefly for the peer's answer so the frame isn't lost to a reset.
pub(super) async fn close(mut ws: Ws, code: u16, reason: &str) {
    let frame = CloseFrame {
        code: code.into(),
        reason: reason.into(),
    };
    if tokio::time::timeout(CLOSE_TIMEOUT_EACH, ws.send(Message::Close(Some(frame))))
        .await
        .is_err()
    {
        return;
    }
    let _ = tokio::time::timeout(CLOSE_TIMEOUT_EACH, async {
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
}
