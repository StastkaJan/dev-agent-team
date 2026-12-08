//! Every §7.5 rule, as functions over a transaction and an explicit `now`. Authorization is checked
//! here, not only in the handlers.
use crate::audit;
use crate::token;
use crate::wire::{self, Kind, LiveToken, Minted, Scope};
use rusqlite::{named_params, params, OptionalExtension as _, Row, Transaction};
use serde_json::json;

mod lookup;
mod mint;
mod org;
mod revoke;
pub use lookup::*;
pub use mint::*;
pub use org::*;
pub use revoke::*;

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

#[cfg(test)]
mod tests;
