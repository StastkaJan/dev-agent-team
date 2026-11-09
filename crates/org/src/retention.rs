//! Retention (spec §7.5 "data kept", decision 17): usage for 13 months, audit for a year.
use rusqlite::{params, Transaction};

/// Usage days kept: 13 months, rounded up.
pub const USAGE_DAYS: i64 = 395;
/// Audit days kept.
pub const AUDIT_DAYS: i64 = 365;

/// Deletes usage before utc_day(now − 395 d) and audit before now − 365 d; returns (usage rows, audit rows) deleted.
pub fn run(tx: &Transaction, now: i64) -> rusqlite::Result<(usize, usize)> {
    let oldest_day = crate::day::utc_day(now - USAGE_DAYS * 86_400);
    let usage = tx.execute("DELETE FROM usage WHERE day < ?1", params![oldest_day])?;
    let audit = tx.execute(
        "DELETE FROM audit WHERE at < ?1",
        params![now - AUDIT_DAYS * 86_400],
    )?;
    Ok((usage, audit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit;
    use crate::day;
    use crate::test_support::*;
    use crate::wire::{UsageCounter, UsageReport};
    use serde_json::json;

    #[test]
    fn retention_keeps_13_months_of_usage_and_a_year_of_audit() {
        let (db, org, admin, _) = fixture();
        let m = mint_machine(&db, &admin, "machine-a", None);
        let now = T0 + 400 * 86400;
        for (age_days, prefix) in [(394, "AAAAAA"), (396, "BBBBBB")] {
            let r = UsageReport {
                relay_id: "r".into(),
                day: day::utc_day(now - age_days * 86400),
                counters: vec![UsageCounter {
                    token_id: m.id.clone(),
                    room_prefix: prefix.into(),
                    bytes_in: 1,
                    bytes_out: 1,
                    splices: 1,
                }],
            };
            db.tx_now(|tx| crate::relay::record_usage(tx, &r, now))
                .unwrap();
        }
        db.tx_now(|tx| {
            Ok(audit::write(
                tx,
                &org,
                now - 366 * 86400,
                "operator",
                audit::Kind::OrgQuotas,
                &org,
                json!({}),
            )?)
        })
        .unwrap();
        let (u, a) = db.tx_now(|tx| Ok(run(tx, now)?)).unwrap();
        assert_eq!(
            (u, a),
            (
                1,
                1 + 2 /* org.created and token.minted at T0, 400 days ago */ + 1 /* machine-a's mint */
            )
        );
        let left: Vec<String> = db
            .tx_now(|tx| {
                let mut st = tx.prepare("SELECT room_prefix FROM usage")?;
                let v = st
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(v)
            })
            .unwrap();
        assert_eq!(left, ["AAAAAA"]);
        // A second run deletes nothing.
        assert_eq!(db.tx_now(|tx| Ok(run(tx, now)?)).unwrap(), (0, 0));
    }
}
