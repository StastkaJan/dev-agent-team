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

/// Decision 3: the charset, `machine-` for machine handles and only those, `admin-reset-` never.
fn check_handle(handle: &str, kind: Kind) -> Result<(), Refusal> {
    if !token::valid_handle(handle) {
        return Err(Refusal::invalid(format!(
            "handle {handle:?}: use 1-64 of a-z, 0-9 and -, starting with a letter or digit"
        )));
    }
    if handle.starts_with(RESET_PREFIX) {
        return Err(Refusal::invalid(format!(
            "handle {handle}: {RESET_PREFIX}* is reserved for the operator"
        )));
    }
    let machine = handle.starts_with(MACHINE_PREFIX);
    match kind {
        Kind::Machine if !machine || handle.len() == MACHINE_PREFIX.len() => Err(Refusal::invalid(
            format!("a machine handle is {MACHINE_PREFIX}<name>, not {handle}"),
        )),
        Kind::Member if machine => Err(Refusal::invalid(format!(
            "handle {handle}: {MACHINE_PREFIX}* is for machine tokens only"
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
pub(crate) fn live_tokens(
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
    let quotas =
        serde_json::to_string(&wire::RelayQuotas::default()).map_err(|_| Refusal::internal())?;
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
        return Err(Refusal::not_found(format!(
            "no member handle {handle:?} in this org"
        )));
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

/// GET /v1/tokens: admin all of the org, member its own handle's, machine 403.
pub fn list(tx: &Transaction, by: &Caller) -> Result<wire::TokenList, Refusal> {
    // An admin sees the org's tokens; a member its own handle's (`:handle` NULL matches every handle).
    let handle = if by.is_admin() {
        None
    } else if by.kind == Kind::Member {
        Some(by.handle.as_str())
    } else {
        return Err(Refusal::forbidden("a machine token can't list tokens"));
    };
    let mut st = tx.prepare(&format!(
        "SELECT {TOKEN_COLUMNS} FROM tokens WHERE org = :org AND (:handle IS NULL OR handle = :handle)
         ORDER BY created_at, rowid"
    ))?;
    let tokens = st
        .query_map(
            named_params! {":org": by.org, ":handle": handle},
            token_info,
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(wire::TokenList { tokens })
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

pub fn whoami(tx: &Transaction, by: &Caller, now: i64) -> Result<wire::Whoami, Refusal> {
    let org_name: String = tx.query_row("SELECT name FROM orgs WHERE id = ?1", [&by.org], |r| {
        r.get(0)
    })?;
    let bytes: i64 = tx.query_row(
        "SELECT COALESCE(SUM(bytes_in + bytes_out), 0) FROM usage WHERE org = ?1 AND token_id = ?2 AND day = ?3",
        params![by.org, by.token_id, crate::day::utc_day(now)],
        |r| r.get(0),
    )?;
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
            relay_bytes_today: bytes.max(0) as u64,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit;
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
        revoke_plain(&db, &admin, &alice.id); // Task 3's function; until then: UPDATE tokens SET revoked_at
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
        let listed = db.tx_now(|tx| list(tx, &alice)).unwrap();
        assert_eq!(listed.tokens.len(), 2);
        assert!(listed.tokens.iter().all(|t| t.handle == "alice"));
        assert_eq!(
            db.tx_now(|tx| list(tx, &admin)).unwrap().tokens.len(),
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
        revoke_plain(&db, &admin, &a1.id);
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
        assert_eq!(db.tx_now(|tx| list(tx, &m)).unwrap_err().status, 403);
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
        revoke_plain(&db, &admin, &alice.id);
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
}
