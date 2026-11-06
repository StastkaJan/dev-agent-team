//! The operator commands of `dat-org admin` (spec §7.5, decisions 14, 15, 23, 25). Each acts on the database file
//! directly and returns the text to print on stdout; a token is in that text only where it is shown once.
use crate::audit;
use crate::db::Db;
use crate::rules::{self, Refusal, LIVE};
use crate::wire::RelayQuotas;
use anyhow::{anyhow, bail, Context as _};
use rusqlite::{named_params, OptionalExtension as _, Transaction};
use serde_json::json;
use std::fmt::Write as _;
use std::path::Path;

/// `db.tx_now`, a refusal as an error with its message (never a secret).
fn tx<T>(db: &Db, f: impl FnOnce(&Transaction) -> Result<T, Refusal>) -> anyhow::Result<T> {
    db.tx_now(f).map_err(|r| anyhow!(r.message))
}

/// `<org>` is an org id or a name (decision 25); returns (id, name).
fn resolve(tx: &Transaction, org: &str) -> Result<(String, String), Refusal> {
    tx.query_row(
        "SELECT id, name FROM orgs WHERE id = ?1 OR name = ?1",
        [org],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    // Not echoed: a token pasted in its place must not come back.
    .ok_or_else(|| Refusal::not_found("no org with that id or name"))
}

fn shown_once(out: &mut String, m: &crate::wire::Minted) {
    let _ = writeln!(out, "handle {}", m.handle);
    let _ = writeln!(out, "token-id {}", m.id);
    let _ = writeln!(out, "token {}", m.token);
}

const ONCE: &str =
    "The token is shown only this once; hand it to the org's admin over a private channel.";

/// `create-org`: the org, its first admin handle and one admin token, printed once.
pub fn create_org(db: &Db, name: &str, handle: &str, now: i64) -> anyhow::Result<String> {
    let m = tx(db, |tx| rules::create_org(tx, name, handle, now))?;
    let mut out = format!("org {}\nname {name}\n", m.org_id);
    shown_once(&mut out, &m);
    let _ = writeln!(out, "\n{ONCE}");
    Ok(out)
}

/// `reset-admins`: revokes every live admin token of the org and prints the new break-glass admin token once.
pub fn reset_admins(db: &Db, org: &str, now: i64) -> anyhow::Result<String> {
    let (m, name, revoked) = tx(db, |tx| {
        let (id, name) = resolve(tx, org)?;
        let revoked = rules::live_admins(tx, &id, now)?.len();
        Ok((rules::reset_admins(tx, &id, now)?, name, revoked))
    })?;
    let mut out = format!("org {}\nname {name}\nrevoked {revoked}\n", m.org_id);
    shown_once(&mut out, &m);
    let _ = writeln!(out, "\n{ONCE}");
    Ok(out)
}

/// `delete-org`: every row of the org (tokens, handles, audit, usage), in one transaction. `secure_delete` (see
/// `Db::open`) zeroes the rows in the file and a checkpoint takes them out of the write-ahead log.
pub fn delete_org(db: &Db, org: &str) -> anyhow::Result<String> {
    let (id, name) = tx(db, |tx| {
        let (id, name) = resolve(tx, org)?;
        // The schema cascades from orgs; the rest are explicit so nothing depends on it.
        for table in ["usage", "audit", "tokens", "handles"] {
            tx.execute(&format!("DELETE FROM {table} WHERE org = ?1"), [&id])?;
        }
        tx.execute("DELETE FROM orgs WHERE id = ?1", [&id])?;
        Ok((id, name))
    })?;
    let mut out = format!("deleted org {id} ({name})\n");
    if !db.checkpoint().map_err(|r| anyhow!(r.message))? {
        out.push_str(
            "the write-ahead log is in use; its copy of the rows goes at the next checkpoint\n",
        );
    }
    Ok(out)
}

/// The quota names, in `RelayQuotas` order.
const QUOTA_NAMES: [&str; 7] = [
    "rooms_per_token",
    "rooms_per_org",
    "splices_per_room",
    "room_rate",
    "room_burst",
    "dials_per_ip_per_min",
    "pending_per_ip",
];
/// The `u64` quotas; every other one is a `u32`.
const U64_QUOTAS: [&str; 2] = ["room_rate", "room_burst"];
/// One Noise message (decision 23).
const MIN_BURST: u64 = 65_536;

/// Decision 23: a known name, and a value within its bound. No quota is 0: the relay drops a token whose quotas
/// have a 0 (R3b decision 20), which would cut every machine token of the org off.
fn check_quota(name: &str, value: u64) -> anyhow::Result<()> {
    if !QUOTA_NAMES.contains(&name) {
        bail!(
            "no quota named {name:?}; the quotas are {}",
            QUOTA_NAMES.join(", ")
        );
    }
    let min = match name {
        "room_rate" | "rooms_per_token" => 1,
        "room_burst" => MIN_BURST,
        _ => 1,
    };
    if value < min {
        bail!("{name} must be at least {min}");
    }
    if !U64_QUOTAS.contains(&name) && value > u64::from(u32::MAX) {
        bail!("{name} must be at most {}", u32::MAX);
    }
    Ok(())
}

/// Every quota within its bound (`check_quota`).
fn check_quotas(q: &RelayQuotas) -> anyhow::Result<()> {
    let v = serde_json::to_value(q)?;
    for name in QUOTA_NAMES {
        let value = v[name]
            .as_u64()
            .ok_or_else(|| anyhow!("quota {name} is missing"))?;
        check_quota(name, value)?;
    }
    Ok(())
}

/// `quotas`: shows the org's relay quotas as JSON, after setting `set` (all or none; audited as `org.quotas`).
pub fn quotas(db: &Db, org: &str, set: &[(String, u64)], now: i64) -> anyhow::Result<String> {
    for (name, value) in set {
        check_quota(name, *value)?;
    }
    let q = tx(db, |tx| {
        let (id, _) = resolve(tx, org)?;
        let q = rules::quotas(tx, &id)?;
        if set.is_empty() {
            return Ok(q);
        }
        let mut v = serde_json::to_value(&q).map_err(|_| Refusal::internal())?;
        for (name, value) in set {
            v[name.as_str()] = json!(value);
        }
        let q: RelayQuotas = serde_json::from_value(v).map_err(|_| Refusal::internal())?;
        // A value stored before this check existed is named here too.
        check_quotas(&q).map_err(|e| Refusal::invalid(e.to_string()))?;
        let text = serde_json::to_string(&q).map_err(|_| Refusal::internal())?;
        tx.execute("UPDATE orgs SET quotas = ?1 WHERE id = ?2", [&text, &id])?;
        let changed: serde_json::Map<String, serde_json::Value> =
            set.iter().map(|(n, v)| (n.clone(), json!(v))).collect();
        audit::write(
            tx,
            &id,
            now,
            "operator",
            audit::Kind::OrgQuotas,
            &id,
            json!({"set": changed, "quotas": q}),
        )?;
        Ok(q)
    })?;
    Ok(serde_json::to_string_pretty(&q)? + "\n")
}

/// `list-orgs`: id, name, created and live tokens, tab-separated, by name. Never a token.
pub fn list_orgs(db: &Db, now: i64) -> anyhow::Result<String> {
    let rows = tx(db, |tx| {
        let mut st = tx.prepare(&format!(
            "SELECT id, name, created_at, (SELECT COUNT(*) FROM tokens WHERE tokens.org = orgs.id AND {LIVE})
             FROM orgs ORDER BY name"
        ))?;
        let rows = st
            .query_map(named_params! {":now": now}, |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })?;
    if rows.is_empty() {
        return Ok("no orgs\n".into());
    }
    let mut out = String::from("id\tname\tcreated\tlive tokens\n");
    for (id, name, created, live) in rows {
        let _ = writeln!(
            out,
            "{id}\t{name}\t{}\t{live}",
            crate::day::rfc3339(created)
        );
    }
    Ok(out)
}

/// `relay-key`: a new relay service key (decision 12) in a new 0600 file, 43 base64url chars and a newline
/// (decision 24). Refuses an existing file. The key is never printed.
pub fn relay_key(path: &Path) -> anyhow::Result<String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| anyhow!("os randomness: {e}"))?;
    let key = data_encoding::BASE64URL_NOPAD.encode(&b);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| {
            format!(
                "creating {} (an existing file is never overwritten)",
                path.display()
            )
        })?;
    f.write_all(format!("{key}\n").as_bytes())
        .and_then(|_| f.sync_all())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(format!("wrote a new relay key to {}\n", path.display()))
}

/// The relay key of `--relay-key-file`: the file's text with surrounding whitespace trimmed (decision 24). An
/// empty key, or one not of the generated shape (`token::valid_relay_key`), is refused. Errors name the file,
/// never its content.
pub fn read_relay_key(path: &Path) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading the relay key file {}", path.display()))?;
    let key = text.trim();
    if key.is_empty() {
        bail!("the relay key file {} is empty", path.display());
    }
    if !crate::token::valid_relay_key(key) {
        bail!(
            "the relay key file {} doesn't hold a key from `dat-org admin relay-key` (43 base64url characters)",
            path.display()
        );
    }
    Ok(key.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_bounds() {
        assert!(check_quota("room_rate", 1).is_ok());
        assert!(check_quota("room_burst", MIN_BURST).is_ok());
        assert!(check_quota("room_burst", u64::MAX).is_ok());
        assert!(check_quota("pending_per_ip", u64::from(u32::MAX)).is_ok());
        for (n, v) in [
            ("room_rate", 0),
            ("room_burst", MIN_BURST - 1),
            ("rooms_per_token", 0),
            ("splices_per_room", u64::from(u32::MAX) + 1),
        ] {
            let e = check_quota(n, v).unwrap_err().to_string();
            assert!(e.contains(n), "{e}");
        }
        // Every name is a field of RelayQuotas, and every field has a name.
        let v = serde_json::to_value(RelayQuotas::default()).unwrap();
        let fields: Vec<&str> = v.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        let mut names = QUOTA_NAMES.to_vec();
        names.sort();
        let mut fields = fields;
        fields.sort();
        assert_eq!(names, fields);
    }

    #[test]
    fn no_quota_may_be_zero_the_relay_drops_such_a_token() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        create_org(&db, "acme", "admin", 1_900_000_000).unwrap();
        let before = quotas(&db, "acme", &[], 1_900_000_000).unwrap();
        for name in QUOTA_NAMES {
            let e = quotas(&db, "acme", &[(name.to_string(), 0)], 1_900_000_000)
                .unwrap_err()
                .to_string();
            assert!(e.contains(name) && e.contains("at least"), "{e}");
        }
        assert_eq!(quotas(&db, "acme", &[], 1_900_000_000).unwrap(), before);
        // The defaults every org is created with pass the same check.
        check_quotas(&RelayQuotas::default()).unwrap();
    }

    #[test]
    fn a_deleted_org_leaves_nothing_readable_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("org.db");
        let db = Db::open(&path).unwrap();
        create_org(&db, "Zebracorn Quux", "zebracorn-admin", 1_900_000_000).unwrap();
        create_org(&db, "keep", "admin", 1_900_000_000).unwrap();
        delete_org(&db, "Zebracorn Quux").unwrap();
        // Still open, as a serving process would be.
        for f in ["org.db", "org.db-wal"] {
            let Ok(bytes) = std::fs::read(dir.path().join(f)) else {
                continue;
            };
            for needle in [&b"Zebracorn Quux"[..], b"zebracorn-admin"] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "{f} still holds {}",
                    String::from_utf8_lossy(needle)
                );
            }
        }
        assert!(list_orgs(&db, 1_900_000_000).unwrap().contains("keep"));
    }

    #[test]
    fn a_relay_key_file_is_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k");
        relay_key(&p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert_eq!(read_relay_key(&p).unwrap(), raw.trim_end_matches('\n'));
        let key = raw.trim_end_matches('\n').to_string();
        std::fs::write(&p, format!(" {key} \r\n")).unwrap();
        assert_eq!(read_relay_key(&p).unwrap(), key);
        std::fs::write(&p, "\n").unwrap();
        let e = read_relay_key(&p).unwrap_err().to_string();
        assert!(e.contains("empty"), "{e}");
        // Only the generated shape (decision 24): 43 base64url characters, 32 bytes.
        let bad = [
            // Not "x": the error names the file, whose random temp path may contain any letter.
            "!".to_string(),
            "a long pass phrase nobody would guess at all".to_string(),
            format!("{key}A"),
            key[..42].to_string(),
            format!("{}+", &key[..42]),
            format!("{}=", &key[..42]),
        ];
        for k in bad {
            std::fs::write(&p, &k).unwrap();
            let e = read_relay_key(&p).unwrap_err().to_string();
            assert!(e.contains("dat-org admin relay-key"), "{e}");
            assert!(!e.contains(&k), "the content isn't echoed: {e}");
        }
    }
}
