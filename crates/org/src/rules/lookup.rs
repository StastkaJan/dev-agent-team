use super::*;

/// The columns `token_info` reads, in order.
pub(super) const TOKEN_COLUMNS: &str =
    "id, handle, kind, scopes, created_by, created_at, expires_at, last_used_at, revoked_at";

pub(super) fn token_info(r: &Row) -> rusqlite::Result<wire::TokenInfo> {
    let bad = |i, e: Refusal| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, e.message.into())
    };
    Ok(wire::TokenInfo {
        id: r.get(0)?,
        handle: r.get(1)?,
        kind: kind_of(&r.get::<_, String>(2)?).map_err(|e| bad(2, e))?,
        scopes: scopes_of(&r.get::<_, String>(3)?).map_err(|e| bad(3, e))?,
        created_by: r.get(4)?,
        created_at: r.get(5)?,
        expires_at: r.get(6)?,
        last_used_at: r.get(7)?,
        revoked_at: r.get(8)?,
    })
}

/// Bearer → Caller: 401 for malformed, unknown, revoked or expired; bumps last_used_at (decision 8).
pub fn authenticate(tx: &Transaction, bearer: &str, now: i64) -> Result<Caller, Refusal> {
    let org = token::org_of(bearer).ok_or_else(Refusal::unauthorized)?;
    let t = tx
        .query_row(
            &format!(
                "SELECT {TOKEN_COLUMNS} FROM tokens WHERE hash = :hash AND org = :org AND {LIVE}"
            ),
            named_params! {":hash": token::hash(bearer), ":org": org, ":now": now},
            token_info,
        )
        .optional()?
        .ok_or_else(Refusal::unauthorized)?;
    if t.last_used_at.is_none_or(|at| now - at >= LAST_USED_EVERY) {
        tx.execute(
            "UPDATE tokens SET last_used_at = ?1 WHERE id = ?2",
            params![now, t.id],
        )?;
    }
    Ok(Caller {
        token_id: t.id,
        org: org.to_string(),
        handle: t.handle,
        kind: t.kind,
        scopes: t.scopes,
        expires_at: t.expires_at,
    })
}

/// `GET /v1/tokens`'s query: `?handle=<h>` one handle's tokens, `?live=true` without revoked and expired
/// ones. A compromised revoke's preview reads `?handle=<h>&live=true` (at most `LIVE_PER_HANDLE` rows for
/// a member handle), never the whole inventory.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ListFilter {
    pub handle: Option<String>,
    #[serde(default)]
    pub live: bool,
}

/// GET /v1/tokens: admin all of the org, member its own handle's, machine 403; narrowed by `f`.
pub fn list(
    tx: &Transaction,
    by: &Caller,
    f: &ListFilter,
    now: i64,
) -> Result<wire::TokenList, Refusal> {
    // An admin sees the org's tokens; a member its own handle's (`:handle` NULL matches every handle).
    let handle = if by.is_admin() {
        f.handle.as_deref()
    } else if by.kind == Kind::Member {
        if f.handle.as_deref().is_some_and(|h| h != by.handle) {
            return Err(Refusal::forbidden(
                "a member token lists only its own handle's tokens",
            ));
        }
        Some(by.handle.as_str())
    } else {
        return Err(Refusal::forbidden("a machine token can't list tokens"));
    };
    let mut st = tx.prepare(&format!(
        "SELECT {TOKEN_COLUMNS} FROM tokens WHERE org = :org AND (:handle IS NULL OR handle = :handle)
         AND (:live = 0 OR ({LIVE}))
         ORDER BY created_at, rowid"
    ))?;
    let tokens = st
        .query_map(
            named_params! {":org": by.org, ":handle": handle, ":live": f.live, ":now": now},
            token_info,
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(wire::TokenList { tokens })
}

/// GET /v1/tokens/{id} (admin): one token of the org, with how many live admin tokens a compromised
/// revoke of it leaves (a count: the org's admins can be too many to list). Another org's id is 404 (no
/// probing).
pub fn token(
    tx: &Transaction,
    by: &Caller,
    id: &str,
    now: i64,
) -> Result<wire::TokenDetail, Refusal> {
    if !by.is_admin() {
        return Err(Refusal::forbidden(
            "reading a token by id takes an admin token",
        ));
    }
    let token = tx
        .query_row(
            &format!("SELECT {TOKEN_COLUMNS} FROM tokens WHERE id = ?1 AND org = ?2"),
            params![id, by.org],
            token_info,
        )
        .optional()?
        // The id isn't echoed: a token pasted in its place must not come back.
        .ok_or_else(|| Refusal::not_found("no such token in this org"))?;
    // A compromised revoke takes every live token of a member's handle, a machine token alone (never an
    // admin).
    let gone = (token.kind == Kind::Member).then_some(token.handle.as_str());
    let mut st = tx.prepare(&format!(
        "SELECT id, handle, scopes FROM tokens WHERE org = :org AND kind = 'member' AND {LIVE}"
    ))?;
    let mut rows = st.query(named_params! {":org": by.org, ":now": now})?;
    let mut admins_left = 0u64;
    while let Some(r) = rows.next()? {
        let (tid, handle, scopes): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
        if tid != token.id
            && gone != Some(handle.as_str())
            && scopes_of(&scopes)?.contains(&Scope::Admin)
        {
            admins_left += 1;
        }
    }
    Ok(wire::TokenDetail { token, admins_left })
}
