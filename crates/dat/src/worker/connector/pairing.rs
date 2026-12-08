use super::*;

/// How long a pairing laptop has to send `pair` after its handshake.
const PAIR_REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// How long the connector waits for a laptop to close after its answer, so the answer isn't
/// cut off by the close.
const ANSWER_LINGER: Duration = Duration::from_secs(5);

/// A stored controller name: `raw` transliterated (`sanitize_name`) into `code_name`'s
/// alphabet, which has no spaces; the key's fingerprint when nothing of it is left.
pub(super) fn controller_name(raw: &str, fingerprint: &str) -> String {
    // `sanitize_name` turns an empty result into "phone": a name of its own is one that
    // survives with a character after it.
    if store::sanitize_name(&format!("{raw}x")) == "x" {
        return fingerprint.to_string();
    }
    // At most the store's 64 chars, so the store keeps it as it is.
    let name: String = cli::code_name(&store::sanitize_name(raw)).chars().take(64).collect();
    name.trim_end_matches('-').to_string()
}

/// Sends the laptop its answer, then lets it close first (within `ANSWER_LINGER`).
async fn answer<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(mut s: Secure<WsLink<S>>, m: Ctl) -> Result<()> {
    link::send_ctl(&mut s, &m).await?;
    let _ = tokio::time::timeout(ANSWER_LINGER, s.recv()).await;
    Ok(())
}

/// A commit's outcome: the controller as stored, the keys `--replace` removed and the reply.
struct Committed {
    name: String,
    removed: Vec<Vec<u8>>,
    reply: serde_json::Value,
}

/// The commit of a confirmed pairing (spec §5.2 step 5), under the store lock; then
/// `allowed` is reloaded, so removed keys' links close with 4401. `Ok(Err(why))`: refused.
/// Blocking: call it off the runtime.
fn commit(ctx: &Ctx, secret: &str, key: &[u8], controller: &str) -> Result<Result<Committed, String>> {
    let Ok(abs) = std::fs::canonicalize(&ctx.root) else { return Ok(Err("the worker's root can't be resolved".into())) };
    let reply = serde_json::json!({"worker": cli::code_name(&hostname()), "root": abs.display().to_string(), "release": link::release(), "proto": proto::VERSION});
    let dir = files::dir(&ctx.root);
    let done = {
        let _l = store::lock(&dir)?;
        let now = crate::db::now();
        let Some(p) = files::pending(&ctx.root, now).filter(|p| p.secret == secret) else {
            return Ok(Err("code used or expired".into()));
        };
        let recs = files::controllers(&dir);
        let me = B64.encode(key);
        let others: Vec<_> = recs.list()?.into_iter().filter(|d| d.pubkey != me).collect();
        if !others.is_empty() && !p.replace {
            return Ok(Err(format!("{} has a controller already", hostname())));
        }
        // The same key pairing again is no revocation (spec §5.4).
        let mut removed = vec![];
        for k in others.iter().filter_map(|d| B64.decode(&d.pubkey).ok()) {
            if recs.remove_key_locked(&k)? {
                removed.push(k);
            }
        }
        let gone: Vec<String> = removed.iter().map(|k| B64.encode(k)).collect();
        files::forget_used_locked(&ctx.root, Some(gone.as_slice()), now)?;
        let d = recs.add_locked(controller, key, now)?;
        let used = files::Used { secret_sha256: files::secret_digest(secret), key: me, exp: p.exp, reply: reply.clone() };
        files::record_used_locked(&ctx.root, used, now)?;
        files::remove_pending_locked(&ctx.root)?;
        Committed { name: d.name, removed, reply }
    };
    // The commit stands; a file that doesn't read back was logged and admits nobody.
    let _ = ctx.refresh();
    Ok(Ok(done))
}

/// A pairing attempt (spec §5.2, §4.3): `pair`, then a used code's stored answer, or the
/// owner's y/N and the commit. A refusal is worded to the laptop; `Err` is a broken link.
pub(super) async fn pairing<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: Arc<Ctx>, mut s: Secure<WsLink<S>>, secret: [u8; 32]) -> Result<()> {
    s.cap_json(JSON_CAP);
    let key = s.remote_key().to_vec();
    let fp = noise::fingerprint(&key);
    let refuse = |s, why: String| {
        ctx.refused(format!("refused pairing {fp}: {why}"));
        answer(s, Ctl::Refused { why })
    };
    let controller = match tokio::time::timeout(PAIR_REQUEST_LIMIT, link::recv_ctl(&mut s)).await {
        Ok(Ok(Some(Ctl::Pair { controller }))) => controller_name(&controller, &fp),
        Ok(Err(e)) => return Err(e),
        _ => bail!("{fp}: no pair request"),
    };
    let secret_b64 = B64.encode(secret);
    let digest = files::secret_digest(&secret_b64);
    let now = crate::db::now();
    if let Some(u) = files::used(&ctx.root, now).into_iter().find(|u| u.secret_sha256 == digest) {
        if u.key != B64.encode(&key) {
            return refuse(s, "code used".into()).await;
        }
        // A retry after a lost reply: the same answer, no prompt.
        return answer(s, Ctl::Paired(u.reply)).await;
    }
    let Some(p) = files::pending(&ctx.root, now).filter(|p| p.secret == secret_b64) else {
        return refuse(s, "code used or expired".into()).await;
    };
    let asking = match ctl::ask(&ctx) {
        Ok(a) => a,
        Err(why) => return refuse(s, why).await,
    };
    let (tx, rx) = oneshot::channel();
    let pending = ctl::ToCli::Pending { controller: controller.clone(), fingerprint: fp.clone(), answer: tx };
    let yes = if asking.tx.send(pending).await.is_err() {
        Some(false)
    } else {
        let until = Instant::now() + Duration::from_secs((p.exp - now).max(0) as u64);
        // The link is read meanwhile: the relay's pings are answered only while it is polled,
        // and anything the laptop sends (or its close) ends the attempt.
        tokio::select! {
            a = rx => Some(a.unwrap_or(false)),
            _ = tokio::time::sleep_until(until) => None,
            _ = s.recv() => {
                ctx.refused(format!("pairing {fp}: the laptop left before the owner answered"));
                return Ok(());
            }
        }
    };
    match yes {
        None => return refuse(s, "the code expired".into()).await,
        Some(false) => return refuse(s, "the worker's owner declined".into()).await,
        Some(true) => {}
    }
    let (c, k, name, sb) = (ctx.clone(), key.clone(), controller.clone(), secret_b64.clone());
    let done = match tokio::task::spawn_blocking(move || commit(&c, &sb, &k, &name)).await? {
        Ok(Ok(d)) => d,
        Ok(Err(why)) => return refuse(s, why).await,
        Err(e) => {
            log(&format!("pairing {fp}: {e:#}"));
            return refuse(s, "the worker couldn't save the pairing".into()).await;
        }
    };
    ctx.keep_secret(digest, secret, p.exp);
    // Each removed key's links got their 4401 from the refresh; cut what they wrote toward the
    // daemon, and only then cancel their ops (the tombstone covers a `via` that races it).
    for k in &done.removed {
        ctx.sever(k).await;
        match cli::cancel_principal(&ctx.root, &proto::key_principal(k)).await {
            Ok(Some(n)) => log(&format!("revoked {}: {n} running ops cancelled", noise::fingerprint(k))),
            Ok(None) => log(&format!("revoked {}: no daemon to cancel its ops", noise::fingerprint(k))),
            Err(e) => log(&format!("revoked {}: cancel_principal: {e:#}", noise::fingerprint(k))),
        }
    }
    log(&format!("paired {:?} ({fp})", done.name));
    // `controllers rm`, `--replace` or `unpair` revoked this key a moment ago: the daemon's
    // tombstone may refuse its first connections for up to a minute (the laptop hears why).
    let note = ctx.left_lately(&key).then(|| {
        format!("{} was removed a moment ago: its connections may be refused (\"was just revoked\") for up to a minute, then it works", done.name)
    });
    let sent = answer(s, Ctl::Paired(done.reply)).await;
    let _ = asking.tx.send(ctl::ToCli::Paired { controller: done.name, note }).await;
    sent
}
