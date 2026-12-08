use super::*;

/// `<org>` is replaced by the org **id** (decision 25).
pub const RESET_HINT: &str = "ask the operator for `dat-org admin reset-admins <org>`";

pub(super) fn reset_hint(org: &str) -> String {
    RESET_HINT.replace("<org>", org)
}

/// Live admin tokens of an org, oldest first (the last-admin rule; the CLI's y/N preview reads the
/// same through GET /v1/tokens).
pub fn live_admins(tx: &Transaction, org: &str, now: i64) -> rusqlite::Result<Vec<String>> {
    let mut st = tx.prepare(&format!(
        "SELECT id, scopes FROM tokens WHERE org = :org AND kind = 'member' AND {LIVE}
         ORDER BY created_at, rowid"
    ))?;
    let rows = st.query_map(named_params! {":org": org, ":now": now}, |r| {
        let scopes = scopes_of(&r.get::<_, String>(1)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                e.message.into(),
            )
        })?;
        Ok((r.get::<_, String>(0)?, scopes.contains(&Scope::Admin)))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, admin) = row?;
        if admin {
            out.push(id);
        }
    }
    Ok(out)
}

/// Every token id of a handle, live or not, oldest first.
pub(super) fn handle_token_ids(tx: &Transaction, org: &str, handle: &str) -> Result<Vec<String>, Refusal> {
    let mut st = tx.prepare(
        "SELECT id FROM tokens WHERE org = ?1 AND handle = ?2 ORDER BY created_at, rowid",
    )?;
    let ids = st
        .query_map(params![org, handle], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

/// Sets `revoked_at` on each id of the org that has none yet.
pub(super) fn mark_revoked(tx: &Transaction, org: &str, ids: &[String], now: i64) -> Result<(), Refusal> {
    for id in ids {
        tx.execute(
            "UPDATE tokens SET revoked_at = ?1 WHERE id = ?2 AND org = ?3 AND revoked_at IS NULL",
            params![now, id, org],
        )?;
    }
    Ok(())
}

/// DELETE /v1/tokens/{id}[?compromised=true] (spec §7.5 "Revocation").
pub fn revoke(
    tx: &Transaction,
    by: &Caller,
    id: &str,
    compromised: bool,
    now: i64,
) -> Result<wire::Revoked, Refusal> {
    let org = by.org.as_str();
    // Scoped to the caller's org: another org's id is 404, never 403 (no probing).
    let target = tx
        .query_row(
            &format!("SELECT {TOKEN_COLUMNS} FROM tokens WHERE id = ?1 AND org = ?2"),
            params![id, org],
            token_info,
        )
        .optional()?
        // The id isn't echoed: a token pasted in its place must not come back.
        .ok_or_else(|| Refusal::not_found("no such token in this org"))?;
    if compromised {
        revoke_compromised(tx, by, target, now)
    } else {
        revoke_plain(tx, by, target, now)
    }
}

pub(super) fn revoke_plain(
    tx: &Transaction,
    by: &Caller,
    target: wire::TokenInfo,
    now: i64,
) -> Result<wire::Revoked, Refusal> {
    let org = by.org.as_str();
    let own = by.kind == Kind::Member && target.handle == by.handle;
    if !(by.is_admin() || own) {
        return Err(Refusal::forbidden(
            "an admin token revokes any token of the org, a member token only its own handle's",
        ));
    }
    let mut out = wire::Revoked {
        revoked: Vec::new(),
        cleared_marks: Vec::new(),
        actions: Vec::new(),
        actions_omitted: 0,
        no_admin_left: false,
        hint: None,
    };
    if target.revoked_at.is_some() {
        return Ok(out);
    }
    let admins = live_admins(tx, org, now)?;
    if admins.contains(&target.id) && admins.len() == 1 {
        return Err(Refusal::new(
            409,
            "last_admin",
            format!("this is {org}'s last admin token; mint another admin first"),
        ));
    }
    mark_revoked(tx, org, std::slice::from_ref(&target.id), now)?;
    audit::write(
        tx,
        org,
        now,
        &by.token_id,
        audit::Kind::TokenRevoked,
        &target.id,
        json!({"handle": target.handle}),
    )?;
    out.revoked.push(target.id);
    Ok(out)
}

pub(super) fn revoke_compromised(
    tx: &Transaction,
    by: &Caller,
    target: wire::TokenInfo,
    now: i64,
) -> Result<wire::Revoked, Refusal> {
    if !by.is_admin() {
        return Err(Refusal::forbidden(
            "a compromised revoke takes an admin token",
        ));
    }
    let org = by.org.as_str();
    // A member's stolen token can mint successors (tokens/self): the whole handle goes. A machine
    // token can't, so only it goes.
    let (revoked, scope_ids) = match target.kind {
        Kind::Member => {
            let mut revoked: Vec<String> = live_tokens(tx, org, &target.handle, now)?
                .into_iter()
                .map(|l| l.id)
                .collect();
            if !revoked.contains(&target.id) {
                revoked.insert(0, target.id.clone());
            }
            (revoked, handle_token_ids(tx, org, &target.handle)?)
        }
        Kind::Machine => (vec![target.id.clone()], vec![target.id.clone()]),
    };
    mark_revoked(tx, org, &revoked, now)?;
    let cleared_marks = crate::marks::clear_set_by(tx, org, &scope_ids)?;
    let mut actions = match target.kind {
        Kind::Member => audit::by_handle(tx, org, &target.handle)?,
        Kind::Machine => audit::by_actors(tx, org, &scope_ids)?,
    };
    let actions_omitted = actions.len().saturating_sub(ACTIONS_MAX);
    actions.drain(..actions_omitted);
    let no_admin_left = live_admins(tx, org, now)?.is_empty();
    audit::write(
        tx,
        org,
        now,
        &by.token_id,
        audit::Kind::TokenRevokedCompromised,
        &target.id,
        json!({"revoked": revoked, "cleared_marks": cleared_marks}),
    )?;
    Ok(wire::Revoked {
        revoked,
        cleared_marks,
        actions,
        actions_omitted: actions_omitted as u64,
        no_admin_left,
        hint: no_admin_left.then(|| reset_hint(org)),
    })
}

/// `dat-org admin reset-admins` (operator; no caller): revokes every live admin token of the org and
/// mints one under a fresh `admin-reset-<yyyymmdd>-<n>` handle (decision 16). Returns the new admin token.
pub fn reset_admins(tx: &Transaction, org: &str, now: i64) -> Result<Minted, Refusal> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM orgs WHERE id = ?1)",
        [org],
        |r| r.get(0),
    )?;
    if !exists {
        return Err(Refusal::not_found("no such org"));
    }
    let revoked = live_admins(tx, org, now)?;
    mark_revoked(tx, org, &revoked, now)?;
    let prefix = format!(
        "{RESET_PREFIX}{}-",
        crate::day::utc_day(now).replace('-', "")
    );
    let taken: i64 = tx.query_row(
        "SELECT COUNT(*) FROM handles WHERE org = ?1 AND substr(handle, 1, ?2) = ?3",
        params![org, prefix.len() as i64, prefix],
        |r| r.get(0),
    )?;
    let handle = format!("{prefix}{}", taken + 1);
    insert_handle(tx, org, &handle, Kind::Member, now)?;
    let m = insert_token(
        tx,
        org,
        &handle,
        Kind::Member,
        &member_scopes(true),
        "operator",
        now,
        None,
    )?;
    audit::write(
        tx,
        org,
        now,
        "operator",
        audit::Kind::AdminsReset,
        &m.id,
        json!({"handle": handle, "revoked": revoked}),
    )?;
    Ok(m)
}
