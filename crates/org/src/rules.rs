//! Every §7.5 rule, as functions over a transaction and an explicit `now`. Authorization is checked
//! here, not only in the handlers.
use crate::audit;
use crate::token;
use crate::wire::{self, Kind, LiveToken, Minted, Scope};
use rusqlite::{named_params, params, OptionalExtension as _, Row, Transaction};
use serde_json::json;

/// The SQL "live" condition, with `:now` bound by name (decision 5).
pub const LIVE: &str = "revoked_at IS NULL AND (expires_at IS NULL OR expires_at > :now)";

/// `last_used_at` is written at most once per this many seconds (decision 8).
const LAST_USED_EVERY: i64 = 60;
const MACHINE_PREFIX: &str = "machine-";
const RESET_PREFIX: &str = "admin-reset-";

/// The most live tokens a member handle mints for itself (`tokens/self`): a stolen token can't mint
/// successors without limit, and a compromised revoke's answer stays small.
pub const LIVE_PER_HANDLE: usize = 20;

/// A compromised revoke returns at most this many of the revoked tokens' actions, the newest; the rest
/// are counted (`actions_omitted`) and stay readable through `GET /v1/audit`.
pub const ACTIONS_MAX: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub live: Vec<LiveToken>,
}

impl Refusal {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Refusal {
        Refusal {
            status,
            code,
            message: message.into(),
            live: Vec::new(),
        }
    }
    pub fn invalid(message: impl Into<String>) -> Refusal {
        Refusal::new(400, "invalid", message)
    }
    pub fn unauthorized() -> Refusal {
        Refusal::new(401, "unauthorized", "token invalid, expired or revoked")
    }
    pub fn forbidden(message: impl Into<String>) -> Refusal {
        Refusal::new(403, "forbidden", message)
    }
    pub fn not_found(message: impl Into<String>) -> Refusal {
        Refusal::new(404, "not_found", message)
    }
    pub fn internal() -> Refusal {
        Refusal::new(500, "internal", "internal error")
    }
}

impl From<rusqlite::Error> for Refusal {
    fn from(e: rusqlite::Error) -> Refusal {
        // Decision 26: the detail goes to stderr only. Statements are parameterized, so no value is in it.
        eprintln!("dat-org: database error: {e}");
        Refusal::internal()
    }
}

/// The authenticated caller (a live token).
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    pub token_id: String,
    pub org: String,
    pub handle: String,
    pub kind: Kind,
    pub scopes: Vec<Scope>,
    pub expires_at: Option<i64>,
}

impl Caller {
    /// `kind == Member` and `scopes` contains `admin` (decision 20).
    pub fn is_admin(&self) -> bool {
        self.kind == Kind::Member && self.scopes.contains(&Scope::Admin)
    }
}

fn kind_str(k: Kind) -> &'static str {
    match k {
        Kind::Member => "member",
        Kind::Machine => "machine",
    }
}

fn kind_of(s: &str) -> Result<Kind, Refusal> {
    match s {
        "member" => Ok(Kind::Member),
        "machine" => Ok(Kind::Machine),
        other => {
            eprintln!("dat-org: stored kind {other:?} is unknown");
            Err(Refusal::internal())
        }
    }
}

fn scopes_of(s: &str) -> Result<Vec<Scope>, Refusal> {
    serde_json::from_str(s).map_err(|e| {
        eprintln!("dat-org: stored scopes don't parse: {e}");
        Refusal::internal()
    })
}

fn member_scopes(admin: bool) -> Vec<Scope> {
    if admin {
        vec![Scope::Store, Scope::Admin]
    } else {
        vec![Scope::Store]
    }
}

/// The only scope sets a token may hold (decision 20, §7.5 "no token holds both relay and store").
fn scopes_allowed(kind: Kind, scopes: &[Scope]) -> bool {
    match kind {
        Kind::Machine => scopes == [Scope::Relay],
        Kind::Member => scopes == [Scope::Store] || scopes == [Scope::Store, Scope::Admin],
    }
}

fn check_expiry(expires_at: Option<i64>, now: i64) -> Result<(), Refusal> {
    match expires_at {
        Some(e) if e <= now => Err(Refusal::invalid("expires_at must be in the future")),
        _ => Ok(()),
    }
}

/// Decision 3: the charset, `machine-` for machine handles and only those, `admin-reset-` never. The messages
/// never echo the handle: a token pasted in its place must not come back.
fn check_handle(handle: &str, kind: Kind) -> Result<(), Refusal> {
    if !token::valid_handle(handle) {
        return Err(Refusal::invalid(
            "a handle is 1-64 of a-z, 0-9 and -, starting with a letter or digit",
        ));
    }
    if handle.starts_with(RESET_PREFIX) {
        return Err(Refusal::invalid(format!(
            "handles starting with {RESET_PREFIX} are reserved for the operator"
        )));
    }
    let machine = handle.starts_with(MACHINE_PREFIX);
    match kind {
        Kind::Machine if !machine || handle.len() == MACHINE_PREFIX.len() => Err(Refusal::invalid(
            format!("a machine handle is {MACHINE_PREFIX}<name>"),
        )),
        Kind::Member if machine => Err(Refusal::invalid(format!(
            "handles starting with {MACHINE_PREFIX} are for machine tokens only"
        ))),
        _ => Ok(()),
    }
}

/// Decision 15 and 25: 1-64 of `[A-Za-z0-9 ._-]`, never shaped like an org id.
fn check_org_name(name: &str) -> Result<(), Refusal> {
    let charset = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b));
    if !(1..=64).contains(&name.len()) || !charset {
        return Err(Refusal::invalid(
            "an org name is 1-64 of A-Z, a-z, 0-9, space, '.', '_' and '-'",
        ));
    }
    let b = name.as_bytes();
    let id_shaped = b.len() == 13
        && b[0] == b'o'
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || (b'2'..=b'7').contains(c));
    if id_shaped {
        return Err(Refusal::invalid(
            "an org name can't have the shape of an org id (o + 12 base32 chars)",
        ));
    }
    Ok(())
}

/// The one insert of a token: a fresh id and secret, only the secret's hash stored. Refuses any scope
/// set other than a machine's `[relay]` or a member's `[store]` / `[store, admin]` (decision 20).
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_token(
    tx: &Transaction,
    org: &str,
    handle: &str,
    kind: Kind,
    scopes: &[Scope],
    created_by: &str,
    now: i64,
    expires_at: Option<i64>,
) -> Result<Minted, Refusal> {
    if !scopes_allowed(kind, scopes) {
        eprintln!(
            "dat-org: refused to store a {} token with scopes {scopes:?}",
            kind_str(kind)
        );
        return Err(Refusal::internal());
    }
    let id = token::new_id('t');
    let secret = token::new_token(org);
    let scopes_json = serde_json::to_string(scopes).map_err(|_| Refusal::internal())?;
    tx.execute(
        "INSERT INTO tokens (id, org, handle, kind, scopes, hash, created_by, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![id, org, handle, kind_str(kind), scopes_json, token::hash(&secret), created_by, now, expires_at],
    )?;
    Ok(Minted {
        id,
        token: secret,
        org_id: org.to_string(),
        handle: handle.to_string(),
        kind,
        scopes: scopes.to_vec(),
        expires_at,
    })
}

fn insert_handle(
    tx: &Transaction,
    org: &str,
    handle: &str,
    kind: Kind,
    now: i64,
) -> Result<(), Refusal> {
    tx.execute(
        "INSERT INTO handles (org, handle, kind, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![org, handle, kind_str(kind), now],
    )?;
    Ok(())
}

fn handle_kind(tx: &Transaction, org: &str, handle: &str) -> Result<Option<Kind>, Refusal> {
    let k: Option<String> = tx
        .query_row(
            "SELECT kind FROM handles WHERE org = ?1 AND handle = ?2",
            params![org, handle],
            |r| r.get(0),
        )
        .optional()?;
    k.as_deref().map(kind_of).transpose()
}

/// The handle's live tokens, oldest first.
pub fn live_tokens(
    tx: &Transaction,
    org: &str,
    handle: &str,
    now: i64,
) -> Result<Vec<LiveToken>, Refusal> {
    let mut st = tx.prepare(&format!(
        "SELECT id, created_by, last_used_at FROM tokens WHERE org = :org AND handle = :handle AND {LIVE}
         ORDER BY created_at, rowid"
    ))?;
    let rows = st.query_map(
        named_params! {":org": org, ":handle": handle, ":now": now},
        |r| {
            Ok(LiveToken {
                id: r.get(0)?,
                created_by: r.get(1)?,
                last_used_at: r.get(2)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn handle_live(handle: &str, message: String, live: Vec<LiveToken>) -> Refusal {
    debug_assert!(!live.is_empty(), "{handle}");
    Refusal {
        status: 409,
        code: "handle_live",
        message,
        live,
    }
}

fn minted_detail(m: &Minted) -> serde_json::Value {
    json!({"handle": m.handle, "kind": m.kind, "scopes": m.scopes, "expires_at": m.expires_at})
}

/// The operator's `create-org`: the org, its first admin handle and one admin token.
pub fn create_org(
    tx: &Transaction,
    name: &str,
    admin_handle: &str,
    now: i64,
) -> Result<Minted, Refusal> {
    check_org_name(name)?;
    check_handle(admin_handle, Kind::Member)?;
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM orgs WHERE name = ?1)",
        [name],
        |r| r.get(0),
    )?;
    if taken {
        return Err(Refusal::invalid(format!("an org named {name:?} exists")));
    }
    let org = token::new_id('o');
    let defaults = wire::RelayQuotas::default();
    if let Some(field) = defaults.zero_field() {
        eprintln!("dat-org: the default quota {field} is 0");
        return Err(Refusal::internal());
    }
    let quotas = serde_json::to_string(&defaults).map_err(|_| Refusal::internal())?;
    tx.execute(
        "INSERT INTO orgs (id, name, created_at, quotas) VALUES (?1, ?2, ?3, ?4)",
        params![org, name, now, quotas],
    )?;
    audit::write(
        tx,
        &org,
        now,
        "operator",
        audit::Kind::OrgCreated,
        &org,
        json!({"name": name}),
    )?;
    insert_handle(tx, &org, admin_handle, Kind::Member, now)?;
    let m = insert_token(
        tx,
        &org,
        admin_handle,
        Kind::Member,
        &member_scopes(true),
        "operator",
        now,
        None,
    )?;
    audit::write(
        tx,
        &org,
        now,
        "operator",
        audit::Kind::TokenMinted,
        &m.id,
        minted_detail(&m),
    )?;
    Ok(m)
}

/// The columns `token_info` reads, in order.
const TOKEN_COLUMNS: &str =
    "id, handle, kind, scopes, created_by, created_at, expires_at, last_used_at, revoked_at";

fn token_info(r: &Row) -> rusqlite::Result<wire::TokenInfo> {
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

/// `<org>` is replaced by the org **id** (decision 25).
pub const RESET_HINT: &str = "ask the operator for `dat-org admin reset-admins <org>`";

fn reset_hint(org: &str) -> String {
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
fn handle_token_ids(tx: &Transaction, org: &str, handle: &str) -> Result<Vec<String>, Refusal> {
    let mut st = tx.prepare(
        "SELECT id FROM tokens WHERE org = ?1 AND handle = ?2 ORDER BY created_at, rowid",
    )?;
    let ids = st
        .query_map(params![org, handle], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

/// Sets `revoked_at` on each id of the org that has none yet.
fn mark_revoked(tx: &Transaction, org: &str, ids: &[String], now: i64) -> Result<(), Refusal> {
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

fn revoke_plain(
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

fn revoke_compromised(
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

/// The org's relay quotas.
pub fn quotas(tx: &Transaction, org: &str) -> Result<wire::RelayQuotas, Refusal> {
    let q: Option<String> = tx
        .query_row("SELECT quotas FROM orgs WHERE id = ?1", [org], |r| r.get(0))
        .optional()?;
    let q = q.ok_or_else(|| Refusal::not_found("no such org"))?;
    serde_json::from_str(&q).map_err(|e| {
        eprintln!("dat-org: quotas of {org} don't parse: {e}");
        Refusal::internal()
    })
}

/// GET /v1/audit (admin): the org's events at or after `since`, oldest first.
pub fn audit(tx: &Transaction, by: &Caller, since: i64) -> Result<wire::AuditList, Refusal> {
    if !by.is_admin() {
        return Err(Refusal::forbidden(
            "reading the audit log takes an admin token",
        ));
    }
    Ok(wire::AuditList {
        events: audit::since(tx, &by.org, since)?,
    })
}

pub fn whoami(tx: &Transaction, by: &Caller, now: i64) -> Result<wire::Whoami, Refusal> {
    let org_name: String = tx.query_row("SELECT name FROM orgs WHERE id = ?1", [&by.org], |r| {
        r.get(0)
    })?;
    // Summed here, saturating: SQLite's SUM fails on overflow, which would turn whoami into a 500.
    let mut st = tx.prepare(
        "SELECT bytes_in, bytes_out FROM usage WHERE org = ?1 AND token_id = ?2 AND day = ?3",
    )?;
    let mut rows = st.query(params![by.org, by.token_id, crate::day::utc_day(now)])?;
    let mut bytes: u64 = 0;
    while let Some(r) = rows.next()? {
        for i in 0..2 {
            bytes = bytes.saturating_add(r.get::<_, i64>(i)?.max(0) as u64);
        }
    }
    drop(rows);
    drop(st);
    Ok(wire::Whoami {
        org_id: by.org.clone(),
        org_name,
        token_id: by.token_id.clone(),
        handle: by.handle.clone(),
        kind: by.kind,
        scopes: by.scopes.clone(),
        expires_at: by.expires_at,
        quotas: quotas(tx, &by.org)?,
        used: wire::Used {
            relay_bytes_today: bytes,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit;
    use crate::day;
    use crate::test_support::*;
    use crate::token;
    use crate::wire::{Kind, MintRequest, RecoverRequest, Scope, SelfRequest};

    #[test]
    fn create_org_prints_one_admin_token_and_audits() {
        let (db, org, admin, tok) = fixture();
        assert_eq!(admin.handle, "admin");
        assert_eq!(admin.scopes, vec![Scope::Store, Scope::Admin]);
        assert_eq!(token::org_of(&tok), Some(org.as_str()));
        let stored: String = db
            .tx_now(|tx| Ok(tx.query_row("SELECT hash FROM tokens", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(stored, token::hash(&tok), "only the hash is kept");
        let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
        assert_eq!(
            ev.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["org.created", "token.minted"]
        );
        assert!(
            db.tx_now(|tx| create_org(tx, "acme", "admin", T0)).is_err(),
            "names are unique"
        );
    }

    #[test]
    fn an_admin_cannot_mint_a_second_token_for_a_live_member_handle_but_can_for_a_machine() {
        let (db, _, admin, _) = fixture();
        let alice = mint_member(&db, &admin, "alice", false);
        let again = db
            .tx_now(|tx| mint(tx, &admin, &req("alice", Kind::Member), T0))
            .unwrap_err();
        assert_eq!((again.status, again.code), (409, "handle_live"));
        assert_eq!(
            again.live.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
            [alice.id.as_str()]
        );
        let m1 = db
            .tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0))
            .unwrap();
        let m2 = db
            .tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0))
            .unwrap();
        assert_ne!(m1.id, m2.id);
        assert_eq!(m2.scopes, vec![Scope::Relay]);
        for (h, k) in [
            ("desk", Kind::Machine),
            ("machine-x", Kind::Member),
            ("admin-reset-20260101-1", Kind::Member),
            ("Bad", Kind::Member),
        ] {
            let e = db
                .tx_now(|tx| mint(tx, &admin, &req(h, k), T0))
                .unwrap_err();
            assert_eq!(e.status, 400, "{h}");
        }
        // A machine token never gets admin (decision 20).
        let e = db
            .tx_now(|tx| {
                mint(
                    tx,
                    &admin,
                    &MintRequest {
                        admin: true,
                        ..req("machine-desk", Kind::Machine)
                    },
                    T0,
                )
            })
            .unwrap_err();
        assert_eq!((e.status, e.code), (400, "invalid"));
        assert!(!caller_of(&db, &m2).is_admin());
    }

    #[test]
    fn a_member_handle_without_a_live_token_is_recovered_not_minted() {
        let (db, _, admin, _) = fixture();
        let alice = mint_member(&db, &admin, "alice", false);
        db.tx_now(|tx| revoke(tx, &admin, &alice.id, false, T0))
            .unwrap();
        let e = db
            .tx_now(|tx| mint(tx, &admin, &req("alice", Kind::Member), T0))
            .unwrap_err();
        assert_eq!(e.code, "handle_exists");
        assert!(e.message.contains("dat org token recover --handle alice"));
    }

    #[test]
    fn a_store_member_mints_a_successor_lists_its_own_handle_only() {
        let (db, _, admin, _) = fixture();
        let alice = caller_of(&db, &mint_member(&db, &admin, "alice", false));
        mint_member(&db, &admin, "bob", false);
        let next = db
            .tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0))
            .unwrap();
        assert_eq!(
            (next.handle.as_str(), next.scopes.clone()),
            ("alice", vec![Scope::Store])
        );
        let listed = db
            .tx_now(|tx| list(tx, &alice, &ListFilter::default(), T0))
            .unwrap();
        assert_eq!(listed.tokens.len(), 2);
        assert!(listed.tokens.iter().all(|t| t.handle == "alice"));
        assert_eq!(
            db.tx_now(|tx| list(tx, &admin, &ListFilter::default(), T0))
                .unwrap()
                .tokens
                .len(),
            4,
            "admin, alice ×2, bob"
        );
        assert_eq!(
            db.tx_now(|tx| mint(tx, &alice, &req("carol", Kind::Member), T0))
                .unwrap_err()
                .status,
            403
        );
    }

    /// A compromised revoke's preview reads one handle's live tokens and the live admins, never the whole
    /// inventory (which a stolen token, or years of rotation, can grow past the client's 1 MiB cap).
    #[test]
    fn the_list_narrows_to_a_handles_live_tokens() {
        let (db, _, admin, _) = fixture();
        let alice = caller_of(&db, &mint_member(&db, &admin, "alice", false));
        let old = db
            .tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0))
            .unwrap();
        db.tx_now(|tx| revoke(tx, &alice, &old.id, false, T0))
            .unwrap();
        let short = db
            .tx_now(|tx| {
                mint_self(
                    tx,
                    &alice,
                    &SelfRequest {
                        expires_at: Some(T0 + 10),
                    },
                    T0,
                )
            })
            .unwrap();
        let ids = |by: &Caller, f: ListFilter, now: i64| -> Result<Vec<String>, Refusal> {
            Ok(db
                .tx_now(|tx| list(tx, by, &f, now))?
                .tokens
                .into_iter()
                .map(|t| t.id)
                .collect())
        };
        let handle = |h: &str, live: bool| ListFilter {
            handle: Some(h.into()),
            live,
        };
        assert_eq!(ids(&admin, handle("alice", false), T0).unwrap().len(), 3);
        assert_eq!(
            ids(&admin, handle("alice", true), T0).unwrap(),
            [alice.token_id.clone(), short.id.clone()]
        );
        assert_eq!(
            ids(&admin, handle("alice", true), T0 + 10).unwrap(),
            std::slice::from_ref(&alice.token_id),
            "expired is not live"
        );
        assert_eq!(
            ids(&alice, handle("alice", true), T0).unwrap().len(),
            2,
            "a member names its own handle"
        );
        assert_eq!(
            ids(&alice, handle("bob", false), T0).unwrap_err().status,
            403
        );
    }

    #[test]
    fn an_admin_reads_one_token_by_id() {
        let (db, _, admin, _) = fixture();
        let alice = mint_member(&db, &admin, "alice", false);
        let t = db.tx_now(|tx| token(tx, &admin, &alice.id, T0)).unwrap();
        assert_eq!(
            (t.token.id.as_str(), t.token.handle.as_str(), t.admins_left),
            (alice.id.as_str(), "alice", 1)
        );
        assert_eq!(
            db.tx_now(|tx| token(tx, &admin, "tzzzzzzzzzzzz", T0))
                .unwrap_err()
                .status,
            404
        );
        let a = caller_of(&db, &alice);
        assert_eq!(
            db.tx_now(|tx| token(tx, &a, &alice.id, T0))
                .unwrap_err()
                .status,
            403
        );
    }

    /// The admins a compromised revoke leaves: every live token of the target's member handle goes; a
    /// machine target leaves them all; revoked and expired admin tokens never count.
    #[test]
    fn the_token_lookup_counts_the_admins_a_compromised_revoke_leaves() {
        let (db, _, admin, _) = fixture();
        let second = db
            .tx_now(|tx| mint_self(tx, &admin, &SelfRequest::default(), T0))
            .unwrap();
        let left = |id: &str, now: i64| {
            db.tx_now(|tx| token(tx, &admin, id, now))
                .unwrap()
                .admins_left
        };
        assert_eq!(left(&second.id, T0), 0, "the only admin handle goes whole");
        let bob = mint_member(&db, &admin, "bob", true);
        let carol = db
            .tx_now(|tx| {
                mint(
                    tx,
                    &admin,
                    &MintRequest {
                        admin: true,
                        expires_at: Some(T0 + 10),
                        ..req("carol", Kind::Member)
                    },
                    T0,
                )
            })
            .unwrap();
        assert_eq!(left(&second.id, T0), 2, "bob and carol");
        assert_eq!(left(&second.id, T0 + 10), 1, "carol expired");
        db.tx_now(|tx| revoke(tx, &admin, &bob.id, false, T0))
            .unwrap();
        assert_eq!(left(&second.id, T0), 1);
        let desk = db
            .tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0))
            .unwrap();
        assert_eq!(
            left(&desk.id, T0),
            3,
            "a machine target leaves both admin tokens and carol"
        );
        assert_eq!(left(&carol.id, T0), 2);
    }

    /// A stolen member token can't mint successors without limit.
    #[test]
    fn a_handle_holds_at_most_live_per_handle_tokens() {
        let (db, _, admin, _) = fixture();
        let alice = caller_of(&db, &mint_member(&db, &admin, "alice", false));
        let mut last = None;
        for _ in 1..LIVE_PER_HANDLE {
            last = Some(
                db.tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0))
                    .unwrap(),
            );
        }
        let e = db
            .tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0))
            .unwrap_err();
        assert_eq!((e.status, e.code), (409, "too_many"));
        assert!(
            e.message.contains("dat org token list") && e.message.contains("dat org token revoke"),
            "{}",
            e.message
        );
        db.tx_now(|tx| revoke(tx, &alice, &last.unwrap().id, false, T0))
            .unwrap();
        db.tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0))
            .unwrap();
    }

    /// The revoke's answer stays bounded however long the handle's history: the newest actions only.
    #[test]
    fn a_compromised_revoke_returns_the_newest_actions_and_counts_the_rest() {
        let (db, _, admin, _) = fixture();
        let alice = caller_of(&db, &mint_member(&db, &admin, "alice", false));
        for _ in 0..(ACTIONS_MAX / 2 + 10) {
            let m = db
                .tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0))
                .unwrap();
            db.tx_now(|tx| revoke(tx, &alice, &m.id, false, T0))
                .unwrap();
        }
        let total = db
            .tx_now(|tx| Ok(audit::by_handle(tx, &alice.org, "alice")?))
            .unwrap();
        assert!(total.len() > ACTIONS_MAX);
        let r = db
            .tx_now(|tx| revoke(tx, &admin, &alice.token_id, true, T0))
            .unwrap();
        assert_eq!(r.actions.len(), ACTIONS_MAX);
        assert_eq!(r.actions_omitted, (total.len() - ACTIONS_MAX) as u64);
        assert_eq!(
            r.actions.last().unwrap().id,
            total.last().unwrap().id,
            "the newest kept"
        );
    }

    #[test]
    fn recovery_is_refused_while_a_token_is_live_then_minted_with_the_scopes_the_admin_picks() {
        let (db, org, admin, _) = fixture();
        let a1 = mint_member(&db, &admin, "alice", true);
        let e = db
            .tx_now(|tx| recover(tx, &admin, "alice", &RecoverRequest::default(), T0))
            .unwrap_err();
        assert_eq!((e.status, e.code), (409, "handle_live"));
        assert_eq!(e.live[0].id, a1.id);
        assert_eq!(e.live[0].created_by, admin.token_id);
        db.tx_now(|tx| revoke(tx, &admin, &a1.id, false, T0))
            .unwrap();
        let r = db
            .tx_now(|tx| recover(tx, &admin, "alice", &RecoverRequest::default(), T0 + 5))
            .unwrap();
        assert_eq!(
            r.scopes,
            vec![Scope::Store],
            "never inherited: alice had admin before"
        );
        let recovered: String = db
            .tx_now(|tx| {
                Ok(tx.query_row(
                    "SELECT recovered FROM handles WHERE handle='alice'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&recovered).unwrap(),
            serde_json::json!([{"at": T0 + 5, "by": admin.token_id}])
        );
        let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
        assert_eq!(ev.last().unwrap().kind, "handle.recovered");
        assert_eq!(
            db.tx_now(|tx| recover(tx, &admin, "machine-x", &RecoverRequest::default(), T0))
                .unwrap_err()
                .status,
            404
        );
    }

    #[test]
    fn an_expired_token_is_unauthorized_and_frees_its_handle_for_recovery() {
        let (db, _, admin, _) = fixture();
        let t = db
            .tx_now(|tx| {
                mint(
                    tx,
                    &admin,
                    &MintRequest {
                        expires_at: Some(T0 + 60),
                        ..req("alice", Kind::Member)
                    },
                    T0,
                )
            })
            .unwrap();
        assert!(db.tx_now(|tx| authenticate(tx, &t.token, T0 + 59)).is_ok());
        let e = db
            .tx_now(|tx| authenticate(tx, &t.token, T0 + 60))
            .unwrap_err();
        assert_eq!((e.status, e.code), (401, "unauthorized"));
        assert!(db
            .tx_now(|tx| recover(tx, &admin, "alice", &RecoverRequest::default(), T0 + 61))
            .is_ok());
        let past = db
            .tx_now(|tx| {
                mint(
                    tx,
                    &admin,
                    &MintRequest {
                        expires_at: Some(T0),
                        ..req("bob", Kind::Member)
                    },
                    T0,
                )
            })
            .unwrap_err();
        assert_eq!(past.status, 400);
    }

    #[test]
    fn insert_token_stores_no_other_scope_set() {
        let (db, org, admin, _) = fixture();
        mint_machine(&db, &admin, "machine-a", None);
        for (h, k, s) in [
            ("machine-a", Kind::Machine, vec![Scope::Relay, Scope::Admin]),
            ("machine-a", Kind::Machine, vec![Scope::Relay, Scope::Store]),
            ("machine-a", Kind::Machine, vec![]),
            ("admin", Kind::Member, vec![Scope::Store, Scope::Relay]),
            ("admin", Kind::Member, vec![Scope::Admin]),
            ("admin", Kind::Member, vec![Scope::Relay]),
        ] {
            let e = db
                .tx_now(|tx| insert_token(tx, &org, h, k, &s, "operator", T0, None))
                .unwrap_err();
            assert_eq!((e.status, e.code), (500, "internal"), "{s:?}");
        }
    }

    #[test]
    fn a_machine_token_only_authenticates() {
        let (db, _, admin, _) = fixture();
        let m = caller_of(&db, &mint_machine(&db, &admin, "machine-a", None));
        assert_eq!(
            db.tx_now(|tx| list(tx, &m, &ListFilter::default(), T0))
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(
            db.tx_now(|tx| mint_self(tx, &m, &SelfRequest::default(), T0))
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(
            db.tx_now(|tx| mint(tx, &m, &req("machine-b", Kind::Machine), T0))
                .unwrap_err()
                .status,
            403
        );
        let rec = db
            .tx_now(|tx| recover(tx, &m, "admin", &RecoverRequest::default(), T0))
            .unwrap_err();
        assert_eq!(rec.status, 403);
        // A store member can't recover either.
        let alice = caller_of(&db, &mint_member(&db, &admin, "alice", false));
        assert_eq!(
            db.tx_now(|tx| recover(tx, &alice, "bob", &RecoverRequest::default(), T0))
                .unwrap_err()
                .status,
            403
        );
    }

    #[test]
    fn unknown_malformed_revoked_and_foreign_tokens_are_unauthorized() {
        let (db, org, admin, tok) = fixture();
        let other = db
            .tx_now(|tx| create_org(tx, "globex", "boss", T0))
            .unwrap();
        // The right secret under another org's prefix.
        let swapped = tok.replacen(&org, &other.org_id, 1);
        let alice = mint_member(&db, &admin, "alice", false);
        db.tx_now(|tx| revoke(tx, &admin, &alice.id, false, T0))
            .unwrap();
        for t in [
            "",
            "garbage",
            &token::new_token(&org),
            &swapped,
            &alice.token,
        ] {
            let e = db.tx_now(|tx| authenticate(tx, t, T0)).unwrap_err();
            assert_eq!(
                (e.status, e.code, e.message.as_str()),
                (401, "unauthorized", "token invalid, expired or revoked")
            );
        }
    }

    #[test]
    fn whoami_names_the_org_and_counts_todays_relay_bytes() {
        let (db, org, admin, _) = fixture();
        let m = caller_of(&db, &mint_machine(&db, &admin, "machine-a", None));
        let (today, yesterday) = (crate::day::utc_day(T0), crate::day::utc_day(T0 - 86_400));
        db.tx_now(|tx| {
            for (p, d, b) in [
                ("aaaaaa", &today, 10),
                ("bbbbbb", &today, 5),
                ("aaaaaa", &yesterday, 1000),
            ] {
                tx.execute(
                    "INSERT INTO usage VALUES ('r1', ?1, ?2, ?3, ?4, ?5, ?5, 0)",
                    rusqlite::params![m.token_id, p, d, org, b],
                )?;
            }
            Ok(())
        })
        .unwrap();
        let w = db.tx_now(|tx| whoami(tx, &m, T0)).unwrap();
        assert_eq!(
            (w.org_name.as_str(), w.handle.as_str(), w.kind),
            ("acme", "machine-a", Kind::Machine)
        );
        assert_eq!(w.used.relay_bytes_today, 30);
        assert_eq!(w.quotas, crate::wire::RelayQuotas::default());
        assert_eq!(
            db.tx_now(|tx| whoami(tx, &admin, T0))
                .unwrap()
                .used
                .relay_bytes_today,
            0
        );
    }

    #[test]
    fn whoami_saturates_where_sql_sum_would_overflow() {
        let (db, org, admin, _) = fixture();
        let m = caller_of(&db, &mint_machine(&db, &admin, "machine-a", None));
        let today = crate::day::utc_day(T0);
        db.tx_now(|tx| {
            for p in ["aaaaaa", "bbbbbb"] {
                tx.execute(
                    "INSERT INTO usage VALUES ('r1', ?1, ?2, ?3, ?4, ?5, ?5, 0)",
                    rusqlite::params![m.token_id, p, today, org, i64::MAX],
                )?;
            }
            Ok(())
        })
        .unwrap();
        let w = db.tx_now(|tx| whoami(tx, &m, T0)).unwrap();
        assert_eq!(w.used.relay_bytes_today, u64::MAX);
    }

    #[test]
    fn org_names_are_checked() {
        let (db, _, _, _) = fixture();
        for bad in ["", "a/b", "oaaaaaaaaaaaa", &"n".repeat(65)] {
            assert_eq!(
                db.tx_now(|tx| create_org(tx, bad, "admin", T0))
                    .unwrap_err()
                    .status,
                400,
                "{bad}"
            );
        }
        assert_eq!(
            db.tx_now(|tx| create_org(tx, "x", "machine-a", T0))
                .unwrap_err()
                .status,
            400
        );
        assert!(db
            .tx_now(|tx| create_org(tx, "Globex Inc.", "admin", T0))
            .is_ok());
        // A token pasted as the first admin's handle doesn't come back in the error (the operator's stderr).
        let pasted = token::new_token("oaaaaaaaaaaaa");
        let secret = pasted.rsplit('_').next().unwrap();
        for h in [pasted.clone(), format!("admin-reset-{secret}")] {
            let e = db
                .tx_now(|tx| create_org(tx, "y", &h, T0))
                .unwrap_err()
                .message;
            assert!(!e.contains(secret), "{e}");
        }
    }

    #[test]
    fn last_used_is_written_at_most_once_a_minute() {
        let (db, _, _, tok) = fixture();
        let used = |at| {
            db.tx_now(|tx| authenticate(tx, &tok, at)).unwrap();
            db.tx_now(|tx| {
                Ok(tx.query_row(
                    "SELECT last_used_at FROM tokens WHERE hash=?1",
                    [token::hash(&tok)],
                    |r| r.get::<_, Option<i64>>(0),
                )?)
            })
            .unwrap()
        };
        assert_eq!(used(T0 + 1), Some(T0 + 1));
        assert_eq!(used(T0 + 30), Some(T0 + 1));
        assert_eq!(used(T0 + 62), Some(T0 + 62));
    }

    #[test]
    fn a_member_revokes_its_own_old_token_but_not_others_nor_compromised() {
        let (db, _, admin, _) = fixture();
        let a1 = mint_member(&db, &admin, "alice", false);
        let alice = caller_of(&db, &a1);
        let a2 = db
            .tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0))
            .unwrap();
        let bob = mint_member(&db, &admin, "bob", false);
        let alice2 = caller_of(&db, &a2);
        assert_eq!(
            db.tx_now(|tx| revoke(tx, &alice2, &a1.id, false, T0))
                .unwrap()
                .revoked,
            vec![a1.id.clone()]
        );
        assert_eq!(
            db.tx_now(|tx| revoke(tx, &alice2, &bob.id, false, T0))
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(
            db.tx_now(|tx| revoke(tx, &alice2, &a2.id, true, T0))
                .unwrap_err()
                .status,
            403
        );
    }

    #[test]
    fn compromised_revokes_the_successor_minted_with_tokens_self_then_recovery_succeeds() {
        let (db, _, admin, _) = fixture();
        let a1 = mint_member(&db, &admin, "alice", false);
        let thief = caller_of(&db, &a1);
        let succ = db
            .tx_now(|tx| mint_self(tx, &thief, &SelfRequest::default(), T0))
            .unwrap();
        let r = db
            .tx_now(|tx| revoke(tx, &admin, &a1.id, true, T0 + 1))
            .unwrap();
        let mut got = r.revoked.clone();
        got.sort();
        let mut want = vec![a1.id.clone(), succ.id.clone()];
        want.sort();
        assert_eq!(got, want);
        assert_eq!(
            r.actions
                .iter()
                .map(|e| e.kind.as_str())
                .collect::<Vec<_>>(),
            ["token.self"],
            "the thief's mint is listed"
        );
        assert!(db
            .tx_now(|tx| recover(tx, &admin, "alice", &RecoverRequest::default(), T0 + 2))
            .is_ok());
    }

    #[test]
    fn compromised_on_an_already_revoked_token_is_accepted_and_audited() {
        let (db, org, admin, _) = fixture();
        let a1 = mint_member(&db, &admin, "alice", false);
        db.tx_now(|tx| revoke(tx, &admin, &a1.id, false, T0))
            .unwrap();
        let r = db
            .tx_now(|tx| revoke(tx, &admin, &a1.id, true, T0 + 1))
            .unwrap();
        assert_eq!(r.revoked, vec![a1.id.clone()]);
        assert!(r.cleared_marks.is_empty(), "no marks before spec B");
        let last = db
            .tx_now(|tx| Ok(audit::since(tx, &org, 0)?))
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(last.kind, "token.revoked_compromised");
        assert_eq!(last.detail["cleared_marks"], serde_json::json!([]));
    }

    #[test]
    fn a_compromised_machine_token_revokes_that_token_only() {
        let (db, _, admin, _) = fixture();
        let m1 = db
            .tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0))
            .unwrap();
        let m2 = db
            .tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0))
            .unwrap();
        assert_eq!(
            db.tx_now(|tx| revoke(tx, &admin, &m1.id, true, T0))
                .unwrap()
                .revoked,
            vec![m1.id.clone()]
        );
        assert!(db.tx_now(|tx| authenticate(tx, &m2.token, T0)).is_ok());
    }

    #[test]
    fn a_sole_admin_handle_with_two_tokens_compromised_revokes_both_and_hints_reset() {
        let (db, org, admin, _) = fixture();
        let second = db
            .tx_now(|tx| mint_self(tx, &admin, &SelfRequest::default(), T0))
            .unwrap();
        let r = db
            .tx_now(|tx| revoke(tx, &admin, &second.id, true, T0 + 1))
            .unwrap();
        assert_eq!(r.revoked.len(), 2);
        assert!(r.no_admin_left);
        assert!(
            r.hint
                .as_deref()
                .unwrap()
                .contains(&format!("dat-org admin reset-admins {org}")),
            "the org id (decision 25)"
        );
    }

    #[test]
    fn the_same_handle_plain_revokes_the_first_but_not_the_last_admin_token() {
        let (db, _, admin, _) = fixture();
        let second = db
            .tx_now(|tx| mint_self(tx, &admin, &SelfRequest::default(), T0))
            .unwrap();
        assert!(
            db.tx_now(|tx| revoke(tx, &admin, &admin.token_id, false, T0))
                .is_ok(),
            "own first token"
        );
        let me2 = caller_of(&db, &second);
        let e = db
            .tx_now(|tx| revoke(tx, &me2, &second.id, false, T0))
            .unwrap_err();
        assert_eq!((e.status, e.code), (409, "last_admin"));
    }

    #[test]
    fn reset_admins_mints_fresh_handles_and_the_new_admin_recovers_with_admin() {
        let (db, org, _admin, tok) = fixture();
        let r1 = db.tx_now(|tx| reset_admins(tx, &org, T0)).unwrap();
        let r2 = db.tx_now(|tx| reset_admins(tx, &org, T0 + 10)).unwrap();
        let day = day::utc_day(T0).replace('-', "");
        assert_eq!(
            (r1.handle.clone(), r2.handle.clone()),
            (
                format!("admin-reset-{day}-1"),
                format!("admin-reset-{day}-2")
            )
        );
        assert!(
            db.tx_now(|tx| authenticate(tx, &tok, T0)).is_err(),
            "the old admin is revoked"
        );
        let reset = caller_of(&db, &r2);
        let back = db
            .tx_now(|tx| {
                recover(
                    tx,
                    &reset,
                    "admin",
                    &RecoverRequest {
                        admin: true,
                        expires_at: None,
                    },
                    T0 + 20,
                )
            })
            .unwrap();
        assert_eq!(back.scopes, vec![Scope::Store, Scope::Admin]);
        let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
        let reset_ev = ev.iter().find(|e| e.kind == "admins.reset").unwrap();
        assert_eq!(
            (reset_ev.actor.as_str(), reset_ev.detail["handle"].as_str()),
            ("operator", Some(r1.handle.as_str()))
        );
    }

    #[test]
    fn a_plain_revoke_is_idempotent_audited_and_refused_to_a_machine() {
        let (db, org, admin, _) = fixture();
        let a1 = mint_member(&db, &admin, "alice", false);
        let m = caller_of(&db, &mint_machine(&db, &admin, "machine-a", None));
        assert_eq!(
            db.tx_now(|tx| revoke(tx, &m, &a1.id, false, T0))
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(
            db.tx_now(|tx| revoke(tx, &m, &m.token_id, false, T0))
                .unwrap_err()
                .status,
            403
        );
        let r = db
            .tx_now(|tx| revoke(tx, &admin, &a1.id, false, T0 + 1))
            .unwrap();
        assert_eq!(
            (r.revoked, r.no_admin_left, r.hint),
            (vec![a1.id.clone()], false, None)
        );
        assert!(db
            .tx_now(|tx| revoke(tx, &admin, &a1.id, false, T0 + 2))
            .unwrap()
            .revoked
            .is_empty());
        let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
        let revoked: Vec<_> = ev.iter().filter(|e| e.kind == "token.revoked").collect();
        assert_eq!(revoked.len(), 1, "the idempotent repeat writes nothing");
        assert_eq!(
            (revoked[0].actor.as_str(), revoked[0].subject.as_str()),
            (admin.token_id.as_str(), a1.id.as_str())
        );
        assert_eq!(
            db.tx_now(|tx| revoke(tx, &admin, "tnosuchtoken0", false, T0))
                .unwrap_err()
                .status,
            404
        );
    }

    #[test]
    fn a_compromised_revoke_lists_the_actions_of_every_token_of_the_handle() {
        let (db, org, admin, _) = fixture();
        let a1 = mint_member(&db, &admin, "alice", true);
        let thief = caller_of(&db, &a1);
        let succ = db
            .tx_now(|tx| mint_self(tx, &thief, &SelfRequest::default(), T0))
            .unwrap();
        let carol = db
            .tx_now(|tx| mint(tx, &thief, &req("carol", Kind::Member), T0))
            .unwrap();
        // The thief revokes the first token itself; the cascade still lists what that token did.
        let succ_c = caller_of(&db, &succ);
        db.tx_now(|tx| revoke(tx, &succ_c, &a1.id, false, T0))
            .unwrap();
        let r = db
            .tx_now(|tx| revoke(tx, &admin, &succ.id, true, T0 + 1))
            .unwrap();
        assert_eq!(
            r.revoked,
            vec![succ.id.clone()],
            "a1 was already revoked and isn't the target"
        );
        assert_eq!(
            r.actions
                .iter()
                .map(|e| (e.kind.as_str(), e.subject.as_str()))
                .collect::<Vec<_>>(),
            [
                ("token.self", succ.id.as_str()),
                ("token.minted", carol.id.as_str()),
                ("token.revoked", a1.id.as_str())
            ]
        );
        assert!(!r.no_admin_left && r.hint.is_none());
        assert!(
            db.tx_now(|tx| authenticate(tx, &carol.token, T0 + 2))
                .is_ok(),
            "the admin revokes carol by id"
        );
        let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
        let last = ev.last().unwrap();
        assert_eq!(
            (last.kind.as_str(), last.actor.as_str()),
            ("token.revoked_compromised", admin.token_id.as_str())
        );
        assert_eq!(last.detail["revoked"], serde_json::json!([succ.id]));
    }

    #[test]
    fn a_compromised_revoke_covers_a_handle_with_more_tokens_than_sqlite_binds() {
        let (db, org, admin, _) = fixture();
        let a1 = mint_member(&db, &admin, "alice", false);
        // Past SQLite's default bound-parameter limit (32 766): what a stolen token minting successors reaches.
        const N: usize = 33_000;
        db.tx_now(|tx| {
            let mut st = tx.prepare(
                "INSERT INTO tokens (id, org, handle, kind, scopes, hash, created_by, created_at, revoked_at)
                 VALUES (?1, ?2, 'alice', 'member', '[\"store\"]', ?1, ?3, ?4, ?4)",
            )?;
            for i in 0..N {
                st.execute(params![format!("told{i:09}"), org, a1.id, T0])?;
            }
            Ok(())
        })
        .unwrap();
        let thief = caller_of(&db, &a1);
        let succ = db
            .tx_now(|tx| mint_self(tx, &thief, &SelfRequest::default(), T0))
            .unwrap();
        let r = db
            .tx_now(|tx| revoke(tx, &admin, &a1.id, true, T0 + 1))
            .expect("the cascade commits");
        assert_eq!(r.revoked, vec![a1.id.clone(), succ.id.clone()]);
        assert_eq!(
            r.actions
                .iter()
                .map(|e| (e.kind.as_str(), e.subject.as_str()))
                .collect::<Vec<_>>(),
            [("token.self", succ.id.as_str())]
        );
        for t in [&a1.token, &succ.token] {
            assert!(db.tx_now(|tx| authenticate(tx, t, T0 + 2)).is_err());
        }
    }

    #[test]
    fn reset_admins_on_an_org_without_admins_only_mints_and_an_unknown_org_is_404() {
        let (db, org, admin, _) = fixture();
        db.tx_now(|tx| revoke(tx, &admin, &admin.token_id, true, T0))
            .unwrap();
        assert!(db
            .tx_now(|tx| Ok(live_admins(tx, &org, T0)?))
            .unwrap()
            .is_empty());
        let r = db.tx_now(|tx| reset_admins(tx, &org, T0 + 1)).unwrap();
        assert_eq!(
            (r.scopes.clone(), r.kind),
            (vec![Scope::Store, Scope::Admin], Kind::Member)
        );
        assert_eq!(
            db.tx_now(|tx| Ok(live_admins(tx, &org, T0 + 1)?)).unwrap(),
            vec![r.id.clone()]
        );
        let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
        assert_eq!(ev.last().unwrap().detail["revoked"], serde_json::json!([]));
        assert_eq!(
            db.tx_now(|tx| reset_admins(tx, "onosuchorg000", T0))
                .unwrap_err()
                .status,
            404
        );
    }

    #[test]
    fn another_orgs_admin_sees_and_touches_nothing_of_acme() {
        let (db, org, admin, _) = fixture();
        let alice = mint_member(&db, &admin, "alice", false);
        let g = db
            .tx_now(|tx| create_org(tx, "globex", "boss", T0))
            .unwrap();
        let boss = caller_of(&db, &g);
        let listed = db
            .tx_now(|tx| list(tx, &boss, &ListFilter::default(), T0))
            .unwrap();
        assert_eq!(
            listed
                .tokens
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            [g.id.as_str()]
        );
        assert_eq!(
            db.tx_now(|tx| recover(tx, &boss, "alice", &RecoverRequest::default(), T0))
                .unwrap_err()
                .status,
            404
        );
        for compromised in [false, true] {
            for id in [&alice.id, &admin.token_id] {
                let e = db
                    .tx_now(|tx| revoke(tx, &boss, id, compromised, T0))
                    .unwrap_err();
                assert_eq!(e.status, 404, "never 403: no probing of other orgs' ids");
            }
        }
        // Minting "alice" in globex makes globex's own handle; acme's alice is untouched.
        let ga = db
            .tx_now(|tx| mint(tx, &boss, &req("alice", Kind::Member), T0))
            .unwrap();
        assert_eq!(ga.org_id, g.org_id);
        assert_eq!(caller_of(&db, &alice).org, org);
        assert_eq!(
            db.tx_now(|tx| list(tx, &admin, &ListFilter::default(), T0))
                .unwrap()
                .tokens
                .len(),
            2,
            "acme: admin, alice"
        );
        assert_eq!(
            db.tx_now(|tx| Ok(live_admins(tx, &org, T0)?)).unwrap(),
            vec![admin.token_id.clone()]
        );
    }

    #[test]
    fn a_stored_hash_presented_under_another_orgs_binding_is_unauthorized() {
        let (db, org, admin, _) = fixture();
        let other = db
            .tx_now(|tx| create_org(tx, "globex", "boss", T0))
            .unwrap();
        let alice = mint_member(&db, &admin, "alice", false);
        // The same secret under globex's prefix, and acme's row made to hold exactly that hash: only
        // `org = :org` can refuse it.
        let swapped = alice.token.replacen(&org, &other.org_id, 1);
        assert_eq!(token::org_of(&swapped), Some(other.org_id.as_str()));
        db.tx_now(|tx| {
            Ok(tx.execute(
                "UPDATE tokens SET hash = ?1 WHERE id = ?2",
                rusqlite::params![token::hash(&swapped), alice.id],
            )?)
        })
        .unwrap();
        let e = db.tx_now(|tx| authenticate(tx, &swapped, T0)).unwrap_err();
        assert_eq!((e.status, e.code), (401, "unauthorized"));
    }
}
