//! The relay's side of spec §7.4: the admission snapshot, the usage reports, and the admins' usage view.
use crate::day;
use crate::rules::{Caller, Refusal, LIVE};
use crate::wire::{self, Scope};
use rusqlite::{named_params, params, OptionalExtension as _, Transaction};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Counters one usage post may carry (decision 22).
pub const MAX_COUNTERS: usize = 10_000;
/// The largest counter value stored: 2^53, exact in every JSON reader, and far from SQLite's i64 when summed.
pub const MAX_COUNTER: u64 = 1 << 53;
const MAX_RELAY_ID: usize = 64;
const MAX_TOKEN_ID: usize = 64;
const ROOM_PREFIX_LEN: usize = 6;

/// Live tokens with the `relay` scope, each with its org's quotas (spec §7.4). Hashes only, never a secret.
pub fn snapshot(tx: &Transaction, now: i64) -> rusqlite::Result<wire::Snapshot> {
    let bad = |i, e: String| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, e.into())
    };
    let mut st = tx.prepare(&format!(
        "SELECT tokens.hash, tokens.id, tokens.org, orgs.quotas, tokens.expires_at, tokens.scopes
         FROM tokens JOIN orgs ON orgs.id = tokens.org
         WHERE tokens.kind = 'machine' AND {LIVE} ORDER BY tokens.id"
    ))?;
    let mut quotas: HashMap<String, wire::RelayQuotas> = HashMap::new();
    let mut tokens = Vec::new();
    let mut rows = st.query(named_params! {":now": now})?;
    while let Some(r) = rows.next()? {
        let scopes: Vec<Scope> =
            serde_json::from_str(&r.get::<_, String>(5)?).map_err(|e| bad(5, e.to_string()))?;
        if !scopes.contains(&Scope::Relay) {
            continue;
        }
        let org: String = r.get(2)?;
        let q = match quotas.get(&org) {
            Some(q) => q.clone(),
            None => {
                let q: wire::RelayQuotas = serde_json::from_str(&r.get::<_, String>(3)?)
                    .map_err(|e| bad(3, e.to_string()))?;
                quotas.insert(org.clone(), q.clone());
                q
            }
        };
        tokens.push(wire::AdmissionToken {
            hash: r.get(0)?,
            id: r.get(1)?,
            org,
            quotas: q,
            expires_at: r.get(4)?,
        });
    }
    Ok(wire::Snapshot {
        issued_at: now,
        tokens,
    })
}

fn validate(r: &wire::UsageReport, now: i64) -> Result<(), Refusal> {
    let id_ok = |s: &str, max: usize| {
        !s.is_empty()
            && s.len() <= max
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !id_ok(&r.relay_id, MAX_RELAY_ID) {
        return Err(Refusal::invalid(format!(
            "relay_id must be 1-{MAX_RELAY_ID} chars of [A-Za-z0-9._-]"
        )));
    }
    let Ok(start) = day::day_start(&r.day) else {
        return Err(Refusal::invalid("day must be a YYYY-MM-DD day"));
    };
    // Tomorrow is a relay's clock ahead of ours; later is a broken relay.
    if start > now.div_euclid(86_400) * 86_400 + 86_400 {
        return Err(Refusal::invalid("day is more than a day ahead"));
    }
    if r.counters.len() > MAX_COUNTERS {
        return Err(Refusal::invalid(format!(
            "a usage post carries at most {MAX_COUNTERS} counters"
        )));
    }
    for c in &r.counters {
        if !id_ok(&c.token_id, MAX_TOKEN_ID) {
            return Err(Refusal::invalid(format!(
                "token_id must be 1-{MAX_TOKEN_ID} chars of [A-Za-z0-9._-]"
            )));
        }
        let prefix_ok = c.room_prefix.len() == ROOM_PREFIX_LEN
            && c.room_prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if !prefix_ok {
            return Err(Refusal::invalid(format!(
                "room_prefix must be {ROOM_PREFIX_LEN} base64url chars"
            )));
        }
        if [c.bytes_in, c.bytes_out, c.splices]
            .iter()
            .any(|&n| n > MAX_COUNTER)
        {
            return Err(Refusal::invalid(format!(
                "a counter is at most {MAX_COUNTER}"
            )));
        }
    }
    Ok(())
}

/// Upserts MAX per column for each counter of a known token (decision 13); bumps last_used_at when a counter grew
/// (decision 8). Returns how many counters were stored. A malformed report stores nothing.
pub fn record_usage(tx: &Transaction, r: &wire::UsageReport, now: i64) -> Result<usize, Refusal> {
    validate(r, now)?;
    // Only a machine token with the relay scope holds relay bytes; any other id is as unknown as a missing one.
    let mut owner =
        tx.prepare("SELECT org, scopes FROM tokens WHERE id = ?1 AND kind = 'machine'")?;
    let mut seen = tx.prepare(
        "SELECT bytes_in, bytes_out, splices FROM usage
         WHERE relay_id = ?1 AND token_id = ?2 AND room_prefix = ?3 AND day = ?4",
    )?;
    let mut upsert = tx.prepare(
        "INSERT INTO usage (relay_id, token_id, room_prefix, day, org, bytes_in, bytes_out, splices)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (relay_id, token_id, room_prefix, day) DO UPDATE SET
           bytes_in = MAX(bytes_in, excluded.bytes_in), bytes_out = MAX(bytes_out, excluded.bytes_out),
           splices = MAX(splices, excluded.splices)",
    )?;
    let (mut stored, mut unknown) = (0usize, 0usize);
    let mut grew: BTreeSet<&str> = BTreeSet::new();
    for c in &r.counters {
        let Some((org, scopes)) = owner
            .query_row([&c.token_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?
        else {
            unknown += 1;
            continue;
        };
        if !serde_json::from_str::<Vec<Scope>>(&scopes).is_ok_and(|s| s.contains(&Scope::Relay)) {
            unknown += 1;
            continue;
        }
        // Validated: every counter is at most 2^53, so the casts are exact.
        let new = [c.bytes_in as i64, c.bytes_out as i64, c.splices as i64];
        let old: Option<[i64; 3]> = seen
            .query_row(
                params![r.relay_id, c.token_id, c.room_prefix, r.day],
                |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]),
            )
            .optional()?;
        if old.is_none_or(|o| new.iter().zip(o).any(|(n, o)| *n > o)) {
            grew.insert(&c.token_id);
        }
        upsert.execute(params![
            r.relay_id,
            c.token_id,
            c.room_prefix,
            r.day,
            org,
            new[0],
            new[1],
            new[2]
        ])?;
        stored += 1;
    }
    for id in grew {
        tx.execute(
            "UPDATE tokens SET last_used_at = ?1 WHERE id = ?2 AND (last_used_at IS NULL OR last_used_at < ?1)",
            params![now, id],
        )?;
    }
    if unknown > 0 {
        // No ids: a counter's token id is only ever logged as a count.
        eprintln!("dat-org: usage: {unknown} counters for unknown tokens ignored");
    }
    Ok(stored)
}

/// GET /v1/usage (admin): per (day, token), summed over relays and room prefixes, days in [from, to].
pub fn usage(
    tx: &Transaction,
    by: &Caller,
    from: &str,
    to: &str,
) -> Result<wire::UsageList, Refusal> {
    if !by.is_admin() {
        return Err(Refusal::forbidden("reading usage takes an admin token"));
    }
    let (Ok(f), Ok(t)) = (day::day_start(from), day::day_start(to)) else {
        return Err(Refusal::invalid("from and to must be YYYY-MM-DD days"));
    };
    if f > t {
        return Err(Refusal::invalid("from is after to"));
    }
    let mut st = tx.prepare(
        "SELECT usage.day, usage.token_id, COALESCE(tokens.handle, ''), usage.bytes_in, usage.bytes_out, usage.splices
         FROM usage LEFT JOIN tokens ON tokens.id = usage.token_id AND tokens.org = usage.org
         WHERE usage.org = ?1 AND usage.day >= ?2 AND usage.day <= ?3",
    )?;
    // Summed here, saturating: SQLite's SUM fails on overflow, and one bad row must not hide a year of usage.
    let mut sums: BTreeMap<(String, String), wire::UsageRow> = BTreeMap::new();
    let mut rows = st.query(params![by.org, from, to])?;
    while let Some(r) = rows.next()? {
        let (day, token_id): (String, String) = (r.get(0)?, r.get(1)?);
        let n = |i| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
        let (bi, bo, sp) = (n(3)?, n(4)?, n(5)?);
        let row = sums
            .entry((day.clone(), token_id.clone()))
            .or_insert(wire::UsageRow {
                day,
                token_id,
                handle: r.get(2)?,
                bytes_in: 0,
                bytes_out: 0,
                splices: 0,
            });
        row.bytes_in = row.bytes_in.saturating_add(bi);
        row.bytes_out = row.bytes_out.saturating_add(bo);
        row.splices = row.splices.saturating_add(sp);
    }
    Ok(wire::UsageList {
        days: sums.into_values().collect(),
    })
}

/// The relay service key check (decision 12): SHA-256 equality, compared in constant time. An empty key on either
/// side never matches.
pub fn key_ok(configured: &str, presented: &str) -> bool {
    use sha2::{Digest as _, Sha256};
    if configured.is_empty() || presented.is_empty() {
        return false;
    }
    let (a, b) = (
        Sha256::digest(configured.as_bytes()),
        Sha256::digest(presented.as_bytes()),
    );
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::day;
    use crate::rules;
    use crate::test_support::*;
    use crate::token;
    use crate::wire::{UsageCounter, UsageReport};

    #[test]
    fn the_snapshot_holds_live_relay_tokens_only_with_their_org_quotas() {
        let (db, org, admin, _) = fixture();
        let live = mint_machine(&db, &admin, "machine-a", None);
        let gone = mint_machine(&db, &admin, "machine-b", None);
        let soon = mint_machine(&db, &admin, "machine-c", Some(T0 + 10));
        mint_member(&db, &admin, "alice", false);
        db.tx_now(|tx| rules::revoke(tx, &admin, &gone.id, false, T0))
            .unwrap();
        let s = db.tx_now(|tx| Ok(snapshot(tx, T0)?)).unwrap();
        let ids: Vec<_> = s.tokens.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&live.id.as_str()) && ids.contains(&soon.id.as_str()));
        let c = s.tokens.iter().find(|t| t.id == soon.id).unwrap();
        assert_eq!(
            (c.org.as_str(), c.expires_at, c.hash.clone()),
            (org.as_str(), Some(T0 + 10), token::hash(&soon.token))
        );
        assert!(
            db.tx_now(|tx| Ok(snapshot(tx, T0 + 10)?))
                .unwrap()
                .tokens
                .iter()
                .all(|t| t.id != soon.id),
            "expired: absent"
        );
    }

    #[test]
    fn a_duplicated_and_a_lost_post_count_once_and_two_rooms_are_summed() {
        let (db, _, admin, _) = fixture();
        let m = mint_machine(&db, &admin, "machine-a", None);
        let day = day::utc_day(T0);
        let post = |prefix: &str, bytes: u64| UsageReport {
            relay_id: "r1".into(),
            day: day.clone(),
            counters: vec![UsageCounter {
                token_id: m.id.clone(),
                room_prefix: prefix.into(),
                bytes_in: bytes,
                bytes_out: bytes,
                splices: 1,
            }],
        };
        for r in [
            post("AAAAAA", 100),
            post("AAAAAA", 100),
            /* a later post, an earlier one lost */ post("AAAAAA", 300),
            post("BBBBBB", 50),
        ] {
            db.tx_now(|tx| record_usage(tx, &r, T0)).unwrap();
        }
        let rows = db.tx_now(|tx| usage(tx, &admin, &day, &day)).unwrap().days;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].bytes_in, rows[0].bytes_out, rows[0].splices),
            (350, 350, 2)
        );
        assert_eq!(rows[0].handle, "machine-a");
        // A second relay instance (or a relay that lost its state file) adds its own maxima.
        db.tx_now(|tx| {
            record_usage(
                tx,
                &UsageReport {
                    relay_id: "r2".into(),
                    ..post("AAAAAA", 10)
                },
                T0,
            )
        })
        .unwrap();
        assert_eq!(
            db.tx_now(|tx| usage(tx, &admin, &day, &day)).unwrap().days[0].bytes_in,
            360
        );
    }

    #[test]
    fn usage_ignores_unknown_tokens_and_refuses_malformed_reports() {
        let (db, _, _, _) = fixture();
        let r = UsageReport {
            relay_id: "r1".into(),
            day: day::utc_day(T0),
            counters: vec![UsageCounter {
                token_id: "tunknown00000".into(),
                room_prefix: "AAAAAA".into(),
                bytes_in: 1,
                bytes_out: 1,
                splices: 1,
            }],
        };
        assert_eq!(db.tx_now(|tx| record_usage(tx, &r, T0)).unwrap(), 0);
        for bad in [
            UsageReport {
                day: "2026-1-1".into(),
                ..r.clone()
            },
            UsageReport {
                counters: vec![UsageCounter {
                    room_prefix: "AAAAAAA".into(),
                    ..r.counters[0].clone()
                }],
                ..r.clone()
            },
        ] {
            assert_eq!(
                db.tx_now(|tx| record_usage(tx, &bad, T0))
                    .unwrap_err()
                    .status,
                400
            );
        }
    }

    fn report(token_id: &str, bytes: u64) -> UsageReport {
        UsageReport {
            relay_id: "r1".into(),
            day: day::utc_day(T0),
            counters: vec![UsageCounter {
                token_id: token_id.into(),
                room_prefix: "AAAAAA".into(),
                bytes_in: bytes,
                bytes_out: bytes,
                splices: 1,
            }],
        }
    }

    #[test]
    fn bounds_on_every_field_and_nothing_stored_from_a_bad_post() {
        let (db, _, admin, _) = fixture();
        let m = mint_machine(&db, &admin, "machine-a", None);
        let good = report(&m.id, 1);
        let c = &good.counters[0];
        let many = UsageReport {
            counters: vec![c.clone(); MAX_COUNTERS + 1],
            ..good.clone()
        };
        let with = |f: &dyn Fn(&mut UsageCounter)| {
            let mut r = good.clone();
            // A good counter first: a refusal must roll it back too.
            let mut bad = c.clone();
            f(&mut bad);
            r.counters.push(bad);
            r
        };
        for (name, bad) in [
            ("many", many),
            (
                "relay_id empty",
                UsageReport {
                    relay_id: "".into(),
                    ..good.clone()
                },
            ),
            (
                "relay_id long",
                UsageReport {
                    relay_id: "r".repeat(65),
                    ..good.clone()
                },
            ),
            (
                "relay_id space",
                UsageReport {
                    relay_id: "r 1".into(),
                    ..good.clone()
                },
            ),
            (
                "day",
                UsageReport {
                    day: "2026-02-30".into(),
                    ..good.clone()
                },
            ),
            ("token_id", with(&|c| c.token_id = "t".repeat(65))),
            ("prefix short", with(&|c| c.room_prefix = "AAAAA".into())),
            ("prefix chars", with(&|c| c.room_prefix = "AAA/A=".into())),
            ("bytes", with(&|c| c.bytes_in = MAX_COUNTER + 1)),
            ("splices", with(&|c| c.splices = u64::MAX)),
        ] {
            let e = db.tx_now(|tx| record_usage(tx, &bad, T0)).unwrap_err();
            assert_eq!((e.status, e.code), (400, "invalid"), "{name}");
        }
        let n: i64 = db
            .tx_now(|tx| Ok(tx.query_row("SELECT COUNT(*) FROM usage", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, 0, "nothing stored");
        let max = with(&|c| {
            c.room_prefix = "b-_9Zz".into();
            c.bytes_in = MAX_COUNTER;
        });
        assert_eq!(db.tx_now(|tx| record_usage(tx, &max, T0)).unwrap(), 2);
    }

    #[test]
    fn a_machine_is_used_when_its_counters_grow() {
        let (db, _, admin, _) = fixture();
        let m = mint_machine(&db, &admin, "machine-a", None);
        let used = || -> Option<i64> {
            db.tx_now(|tx| {
                Ok(tx.query_row(
                    "SELECT last_used_at FROM tokens WHERE id = ?1",
                    [&m.id],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
        };
        assert_eq!(used(), None);
        db.tx_now(|tx| record_usage(tx, &report(&m.id, 5), T0 + 100))
            .unwrap();
        assert_eq!(used(), Some(T0 + 100));
        // The same counters again: no growth, no use.
        db.tx_now(|tx| record_usage(tx, &report(&m.id, 5), T0 + 200))
            .unwrap();
        assert_eq!(used(), Some(T0 + 100));
        db.tx_now(|tx| record_usage(tx, &report(&m.id, 6), T0 + 300))
            .unwrap();
        assert_eq!(used(), Some(T0 + 300));
        // A revoked token's late counters still count (the bytes were used), and it never comes back to life.
        db.tx_now(|tx| crate::rules::revoke(tx, &admin, &m.id, false, T0 + 400))
            .unwrap();
        assert_eq!(
            db.tx_now(|tx| record_usage(tx, &report(&m.id, 7), T0 + 500))
                .unwrap(),
            1
        );
        assert!(db
            .tx_now(|tx| Ok(snapshot(tx, T0 + 500)?))
            .unwrap()
            .tokens
            .is_empty());
    }

    #[test]
    fn usage_is_admin_only_and_scoped_to_the_callers_org() {
        let (db, _, admin, _) = fixture();
        let m = mint_machine(&db, &admin, "machine-a", None);
        let alice = caller_of(&db, &mint_member(&db, &admin, "alice", false));
        let day = day::utc_day(T0);
        assert_eq!(
            db.tx_now(|tx| usage(tx, &alice, &day, &day))
                .unwrap_err()
                .status,
            403
        );
        let other = db
            .tx_now(|tx| rules::create_org(tx, "globex", "boss", T0))
            .unwrap();
        let boss = caller_of(&db, &other);
        let om = mint_machine(&db, &boss, "machine-x", None);
        let mut r = report(&m.id, 5);
        r.counters.extend(report(&om.id, 9).counters);
        assert_eq!(db.tx_now(|tx| record_usage(tx, &r, T0)).unwrap(), 2);
        let mine = db.tx_now(|tx| usage(tx, &admin, &day, &day)).unwrap().days;
        assert_eq!(
            mine.iter().map(|r| r.token_id.as_str()).collect::<Vec<_>>(),
            [m.id.as_str()]
        );
        let theirs = db.tx_now(|tx| usage(tx, &boss, &day, &day)).unwrap().days;
        assert_eq!((theirs.len(), theirs[0].bytes_in), (1, 9));
        // Other orgs' machines appear in the snapshot with their own org.
        let s = db.tx_now(|tx| Ok(snapshot(tx, T0)?)).unwrap();
        assert_eq!(s.tokens.len(), 2);
        assert!(s
            .tokens
            .iter()
            .any(|t| t.id == om.id && t.org == other.org_id));
    }

    #[test]
    fn only_machine_tokens_with_the_relay_scope_are_credited() {
        let (db, _, admin, _) = fixture();
        let m = mint_machine(&db, &admin, "machine-a", None);
        let alice = mint_member(&db, &admin, "alice", false);
        let mut r = report(&m.id, 5);
        r.counters.extend(report(&alice.id, 7).counters);
        r.counters.extend(report(&admin.token_id, 9).counters);
        assert_eq!(db.tx_now(|tx| record_usage(tx, &r, T0)).unwrap(), 1);
        let ids: Vec<String> = db
            .tx_now(|tx| {
                let mut st = tx.prepare("SELECT token_id FROM usage")?;
                let ids = st
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(ids)
            })
            .unwrap();
        assert_eq!(ids, std::slice::from_ref(&m.id));
    }

    #[test]
    fn a_day_more_than_one_day_ahead_is_refused() {
        let (db, _, admin, _) = fixture();
        let m = mint_machine(&db, &admin, "machine-a", None);
        let at = |days: i64| UsageReport {
            day: day::utc_day(T0 + days * 86_400),
            ..report(&m.id, 1)
        };
        for ok in [-30, 0, 1] {
            assert_eq!(
                db.tx_now(|tx| record_usage(tx, &at(ok), T0)).unwrap(),
                1,
                "{ok}"
            );
        }
        for bad in [2, 400] {
            let e = db.tx_now(|tx| record_usage(tx, &at(bad), T0)).unwrap_err();
            assert_eq!((e.status, e.code), (400, "invalid"), "{bad}");
        }
    }

    #[test]
    fn the_relay_key_matches_only_itself() {
        let k = "k".repeat(43);
        assert!(key_ok(&k, &k));
        assert!(!key_ok(&k, &format!("{k}x")));
        assert!(!key_ok(&k, ""));
        assert!(!key_ok("", ""));
    }
}
