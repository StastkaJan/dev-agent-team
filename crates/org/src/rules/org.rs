use super::*;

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
