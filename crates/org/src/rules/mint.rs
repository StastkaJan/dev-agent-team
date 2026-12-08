use super::*;

/// POST /v1/tokens (admin): the first token of a new member handle, or a new token for a machine handle (decision 4).
pub fn mint(
    tx: &Transaction,
    by: &Caller,
    req: &wire::MintRequest,
    now: i64,
) -> Result<Minted, Refusal> {
    if !by.is_admin() {
        return Err(Refusal::forbidden(
            "minting a token for a handle takes an admin token",
        ));
    }
    check_handle(&req.handle, req.kind)?;
    if req.kind == Kind::Machine && req.admin {
        return Err(Refusal::invalid("a machine token can't be an admin token"));
    }
    check_expiry(req.expires_at, now)?;
    let (org, h) = (by.org.as_str(), req.handle.as_str());
    match handle_kind(tx, org, h)? {
        None => insert_handle(tx, org, h, req.kind, now)?,
        Some(k) if k != req.kind => {
            return Err(Refusal::invalid(format!(
                "handle {h} is a {} handle",
                kind_str(k)
            )));
        }
        Some(Kind::Machine) => {}
        Some(Kind::Member) => {
            let live = live_tokens(tx, org, h, now)?;
            if !live.is_empty() {
                let msg = format!(
                    "handle {h} has a live token; its holder adds another with `dat org token self`"
                );
                return Err(handle_live(h, msg, live));
            }
            return Err(Refusal::new(
                409,
                "handle_exists",
                format!("handle {h} exists with no live token; recover it with `dat org token recover --handle {h}`"),
            ));
        }
    }
    let scopes = match req.kind {
        Kind::Member => member_scopes(req.admin),
        Kind::Machine => vec![Scope::Relay],
    };
    let m = insert_token(
        tx,
        org,
        h,
        req.kind,
        &scopes,
        &by.token_id,
        now,
        req.expires_at,
    )?;
    audit::write(
        tx,
        org,
        now,
        &by.token_id,
        audit::Kind::TokenMinted,
        &m.id,
        minted_detail(&m),
    )?;
    Ok(m)
}

/// POST /v1/tokens/self (member): the caller's handle and exactly the caller's scopes.
pub fn mint_self(
    tx: &Transaction,
    by: &Caller,
    req: &wire::SelfRequest,
    now: i64,
) -> Result<Minted, Refusal> {
    if by.kind != Kind::Member {
        return Err(Refusal::forbidden(
            "only a member token mints its own successor",
        ));
    }
    check_expiry(req.expires_at, now)?;
    if live_tokens(tx, &by.org, &by.handle, now)?.len() >= LIVE_PER_HANDLE {
        return Err(Refusal::new(
            409,
            "too_many",
            format!(
                "handle {} has {LIVE_PER_HANDLE} live tokens, the most one handle holds: \
                 `dat org token list`, then `dat org token revoke <id>` for one no longer in use",
                by.handle
            ),
        ));
    }
    let m = insert_token(
        tx,
        &by.org,
        &by.handle,
        by.kind,
        &by.scopes,
        &by.token_id,
        now,
        req.expires_at,
    )?;
    audit::write(
        tx,
        &by.org,
        now,
        &by.token_id,
        audit::Kind::TokenSelf,
        &m.id,
        minted_detail(&m),
    )?;
    Ok(m)
}

/// POST /v1/handles/{h}/recover (admin): a member handle with no live token. The scopes are the
/// admin's choice, never inherited.
pub fn recover(
    tx: &Transaction,
    by: &Caller,
    handle: &str,
    req: &wire::RecoverRequest,
    now: i64,
) -> Result<Minted, Refusal> {
    if !by.is_admin() {
        return Err(Refusal::forbidden(
            "recovering a handle takes an admin token",
        ));
    }
    check_expiry(req.expires_at, now)?;
    let org = by.org.as_str();
    if handle_kind(tx, org, handle)? != Some(Kind::Member) {
        // The handle isn't echoed: a token pasted in its place must not come back.
        return Err(Refusal::not_found("no such member handle in this org"));
    }
    let live = live_tokens(tx, org, handle, now)?;
    if !live.is_empty() {
        let msg = format!(
            "handle {handle} has a live token; revoke it first (`dat org token revoke <id>`)"
        );
        return Err(handle_live(handle, msg, live));
    }
    let m = insert_token(
        tx,
        org,
        handle,
        Kind::Member,
        &member_scopes(req.admin),
        &by.token_id,
        now,
        req.expires_at,
    )?;
    let recovered: String = tx.query_row(
        "SELECT recovered FROM handles WHERE org = ?1 AND handle = ?2",
        params![org, handle],
        |r| r.get(0),
    )?;
    let mut list: Vec<serde_json::Value> = serde_json::from_str(&recovered).map_err(|e| {
        eprintln!("dat-org: handles.recovered doesn't parse: {e}");
        Refusal::internal()
    })?;
    list.push(json!({"at": now, "by": by.token_id}));
    tx.execute(
        "UPDATE handles SET recovered = ?1 WHERE org = ?2 AND handle = ?3",
        params![serde_json::Value::Array(list).to_string(), org, handle],
    )?;
    audit::write(
        tx,
        org,
        now,
        &by.token_id,
        audit::Kind::HandleRecovered,
        handle,
        json!({"token": m.id, "admin": req.admin}),
    )?;
    Ok(m)
}
