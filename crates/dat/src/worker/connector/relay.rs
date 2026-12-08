use super::*;

/// The relay control socket's last state; logged and written to connector-state.json only
/// when it changes, so a relay that stays down costs one line.
#[derive(Default)]
pub(super) struct RelayState(String);

/// The connector's log line for a relay event (decision 6); a close reason comes from the relay, so it is
/// cleaned first (decision 11).
pub(super) fn relay_line(e: &Event) -> String {
    match e {
        Event::Connected => "relay connected".to_string(),
        Event::Closed { code, reason, registered } => {
            let reason = crate::worker::paired::peer_text(reason);
            match *code {
                RELAY_REPLACED => "relay: another connector took this room over".into(),
                RELAY_BAD_ROOM => "the relay refused the room secret: run `dat worker connector relay init <url> --force`?".into(),
                RELAY_FORBIDDEN => "the relay doesn't allow this room: add --allow-room <room> on the relay \
                                    (`dat worker connector relay show` prints the room)"
                    .into(),
                dat_relay::CLOSE_TOKEN => "the relay refused this worker's token (invalid, expired or revoked): an org admin mints a new one \
                                           (`dat org token create --handle <name> --machine --out <f>`), then \
                                           `dat worker connector relay token --token-file <f>`; retrying every 5 min \
                                           (every 15 s in the 2 min after a token is stored)"
                    .into(),
                dat_relay::CLOSE_ADMISSION => "the relay can't check tokens now (its org service is unreachable); retrying every 60 s".into(),
                dat_relay::CLOSE_QUOTA => format!("relay quota exceeded ({reason}): close another connector using this token or org, \
                                                   or ask an org admin; retrying every 30 s"),
                _ if *registered => format!("relay lost: {code} {reason}"),
                _ => format!("relay refused: {code} {reason}"),
            }
        }
        Event::Ended { registered: true, why } => format!("relay lost: {why}"),
        Event::Ended { registered: false, why } => format!("relay refused: {why}"),
        Event::Unreachable(why) => format!("relay unreachable: {why}"),
    }
}

impl RelayState {
    pub(super) fn on(&mut self, root: &Path, e: &Event) {
        let line = relay_line(e);
        let event = match e {
            Event::Connected => "connected".to_string(),
            Event::Closed { code, reason, .. } => format!("closed {code} {}", crate::worker::paired::peer_text(reason)).trim_end().to_string(),
            Event::Ended { registered: true, why } => format!("lost: {why}"),
            Event::Ended { registered: false, why } => format!("refused: {why}"),
            Event::Unreachable(why) => format!("unreachable: {why}"),
        };
        if self.0 == line {
            return;
        }
        log(&line);
        self.0 = line;
        let mut relay = serde_json::json!({"event": event, "at": crate::db::now()});
        if let Event::Closed { code, .. } = e {
            relay["code"] = serde_json::json!(code);
        }
        let state = serde_json::json!({"relay": relay});
        if let Err(e) = files::write(root, STATE, &state) {
            log(&format!("{STATE}: {e:#}"));
        }
    }
}

/// Keeps the room up and admits every connection the relay announces, if the room's
/// pre-auth cap allows (else the relay times the dialer out).
pub(super) async fn relay_loop(ctx: Arc<Ctx>, owner: Arc<Owner>) {
    let mut state = RelayState::default();
    let incoming = |id: String| {
        let Some(gate) = ctx.gates.admit(Origin::Room) else {
            return ctx.refused("refused a relay connection: too many handshakes".into());
        };
        let (c, o) = (ctx.clone(), owner.clone());
        ctx.spawn(async move {
            let deadline = Instant::now() + c.tuning.handshake;
            match tokio::time::timeout_at(deadline, o.dial_data(&id)).await {
                Ok(Ok(ws)) => admit_link(c, WsLink::new(ws), gate, deadline, "a relay connection").await,
                Ok(Err(e)) => c.refused(format!("relay data socket: {e:#}")),
                Err(_) => c.refused(format!("relay data socket: not dialed within {} s", c.tuning.handshake.as_secs())),
            }
        });
    };
    owner.run(incoming, |e| state.on(&ctx.root, &e)).await
}
