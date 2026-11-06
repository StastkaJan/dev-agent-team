//! The verified-mark seam of a compromised revoke (decision 10).
use rusqlite::Transaction;

/// Clears every verified mark set by `token_ids` and returns them as {item, release, token}. No marks exist before
/// spec B (plan B3 replaces this body); R3 returns an empty list.
///
/// B3: `token_ids` can be every token a handle ever held, more than SQLite binds in one statement (32 766); the
/// real body must not bind one parameter per id. Select by the org-scoped subquery `audit::by_handle` uses
/// (`… IN (SELECT id FROM tokens WHERE org = ?1 AND handle = ?2)`), or bind in bounded batches.
pub fn clear_set_by(
    _tx: &Transaction,
    _org: &str,
    _token_ids: &[String],
) -> rusqlite::Result<Vec<serde_json::Value>> {
    Ok(Vec::new())
}
