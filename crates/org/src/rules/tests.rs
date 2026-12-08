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
