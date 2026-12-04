//! The audit log (decision 9): a closed list of event kinds, stored as text.
use crate::wire::AuditEvent;
use rusqlite::{params, params_from_iter, Row, Transaction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    OrgCreated,
    TokenMinted,
    TokenSelf,
    TokenRevoked,
    TokenRevokedCompromised,
    HandleRecovered,
    AdminsReset,
    OrgQuotas,
    // Reserved for spec B, never written in R3.
    ReleasePublished,
    ReleaseVerified,
    ReleaseUnverified,
    ReleaseYanked,
    ReleasePurged,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::OrgCreated => "org.created",
            Kind::TokenMinted => "token.minted",
            Kind::TokenSelf => "token.self",
            Kind::TokenRevoked => "token.revoked",
            Kind::TokenRevokedCompromised => "token.revoked_compromised",
            Kind::HandleRecovered => "handle.recovered",
            Kind::AdminsReset => "admins.reset",
            Kind::OrgQuotas => "org.quotas",
            Kind::ReleasePublished => "release.published",
            Kind::ReleaseVerified => "release.verified",
            Kind::ReleaseUnverified => "release.unverified",
            Kind::ReleaseYanked => "release.yanked",
            Kind::ReleasePurged => "release.purged",
        }
    }
}

/// `actor` is a token id or `operator`.
pub fn write(
    tx: &Transaction,
    org: &str,
    at: i64,
    actor: &str,
    kind: Kind,
    subject: &str,
    detail: serde_json::Value,
) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO audit (org, at, actor, kind, subject, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![org, at, actor, kind.as_str(), subject, detail.to_string()],
    )?;
    Ok(tx.last_insert_rowid())
}

const COLUMNS: &str = "id, at, actor, kind, subject, detail";

fn event(r: &Row) -> rusqlite::Result<AuditEvent> {
    let detail: String = r.get(5)?;
    Ok(AuditEvent {
        id: r.get(0)?,
        at: r.get(1)?,
        actor: r.get(2)?,
        kind: r.get(3)?,
        subject: r.get(4)?,
        detail: serde_json::from_str(&detail).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
        })?,
    })
}

/// The org's events at or after `since`, oldest first.
pub fn since(tx: &Transaction, org: &str, since: i64) -> rusqlite::Result<Vec<AuditEvent>> {
    let mut st = tx.prepare(&format!(
        "SELECT {COLUMNS} FROM audit WHERE org = ?1 AND at >= ?2 ORDER BY id"
    ))?;
    let rows = st.query_map(params![org, since], event)?;
    rows.collect()
}

/// Events whose actor is any token of `handle` (live or not), oldest first. A subquery, not one bound value per
/// token: a handle can hold more tokens than SQLite binds in one statement.
pub fn by_handle(tx: &Transaction, org: &str, handle: &str) -> rusqlite::Result<Vec<AuditEvent>> {
    let mut st = tx.prepare(&format!(
        "SELECT {COLUMNS} FROM audit WHERE org = ?1
         AND actor IN (SELECT id FROM tokens WHERE org = ?1 AND handle = ?2) ORDER BY id"
    ))?;
    let rows = st.query_map(params![org, handle], event)?;
    rows.collect()
}

/// Events whose actor is one of `token_ids` (a few; see `by_handle` for a whole handle), oldest first.
pub fn by_actors(
    tx: &Transaction,
    org: &str,
    token_ids: &[String],
) -> rusqlite::Result<Vec<AuditEvent>> {
    if token_ids.is_empty() {
        return Ok(Vec::new());
    }
    // Placeholders only; every value is bound.
    let marks = (2..token_ids.len() + 2)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql =
        format!("SELECT {COLUMNS} FROM audit WHERE org = ?1 AND actor IN ({marks}) ORDER BY id");
    let mut st = tx.prepare(&sql)?;
    let values = std::iter::once(org).chain(token_ids.iter().map(String::as_str));
    let rows = st.query_map(params_from_iter(values), event)?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::rules::Refusal;
    use serde_json::json;

    #[test]
    fn events_are_read_back_by_time_and_by_actor() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let (all, mine, none, other) = db
            .tx_now(|tx| {
                tx.execute(
                    "INSERT INTO orgs VALUES ('o1', 'a', 0, '{}'), ('o2', 'b', 0, '{}')",
                    [],
                )?;
                write(tx, "o1", 10, "ta", Kind::TokenMinted, "tx", json!({"n": 1}))?;
                write(tx, "o1", 20, "tb", Kind::TokenSelf, "ty", json!({}))?;
                write(tx, "o1", 30, "ta", Kind::TokenRevoked, "tz", json!({}))?;
                write(tx, "o2", 30, "ta", Kind::TokenRevoked, "tw", json!({}))?;
                let ids = |v: Vec<AuditEvent>| v.into_iter().map(|e| e.subject).collect::<Vec<_>>();
                Ok::<_, Refusal>((
                    ids(since(tx, "o1", 20)?),
                    ids(by_actors(tx, "o1", &["ta".into(), "tq".into()])?),
                    by_actors(tx, "o1", &[])?.len(),
                    since(tx, "o2", 0)?[0].kind.clone(),
                ))
            })
            .unwrap();
        assert_eq!(all, ["ty", "tz"]);
        assert_eq!(mine, ["tx", "tz"]);
        assert_eq!((none, other.as_str()), (0, "token.revoked"));
        assert_eq!(
            Kind::TokenRevokedCompromised.as_str(),
            "token.revoked_compromised"
        );
    }
}
