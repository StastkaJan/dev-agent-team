//! The verified-mark seam of a compromised revoke (decision 10).
use rusqlite::Transaction;

/// Clears every verified mark set by `token_ids` and returns them as {item, release, token}. No marks exist before
/// spec B (plan B3 replaces this body); R3 returns an empty list.
pub fn clear_set_by(
    _tx: &Transaction,
    _org: &str,
    _token_ids: &[String],
) -> rusqlite::Result<Vec<serde_json::Value>> {
    Ok(Vec::new())
}
