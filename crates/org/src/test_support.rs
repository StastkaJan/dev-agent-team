//! Fixtures shared by the unit tests of `rules`, `relay` and `retention`.
use crate::db::Db;
use crate::rules::{self, Caller};
use crate::wire::{Kind, MintRequest, Minted};

pub const T0: i64 = 1_900_000_000;

/// An in-memory database holding org `acme` with its first admin token (handle `admin`). The admin
/// `Caller` is built from the minted token, not authenticated, so its `last_used_at` stays unset.
pub fn fixture() -> (Db, String, Caller, String) {
    let db = Db::open(std::path::Path::new(":memory:")).unwrap();
    let m = db
        .tx_now(|tx| rules::create_org(tx, "acme", "admin", T0))
        .unwrap();
    let admin = Caller {
        token_id: m.id.clone(),
        org: m.org_id.clone(),
        handle: m.handle.clone(),
        kind: m.kind,
        scopes: m.scopes.clone(),
        expires_at: m.expires_at,
    };
    (db, m.org_id, admin, m.token)
}

/// A `MintRequest` without admin or expiry.
pub fn req(handle: &str, kind: Kind) -> MintRequest {
    MintRequest {
        handle: handle.into(),
        kind,
        admin: false,
        expires_at: None,
    }
}

pub fn mint_member(db: &Db, admin: &Caller, handle: &str, is_admin: bool) -> Minted {
    let r = MintRequest {
        admin: is_admin,
        ..req(handle, Kind::Member)
    };
    db.tx_now(|tx| rules::mint(tx, admin, &r, T0)).unwrap()
}

pub fn mint_machine(db: &Db, admin: &Caller, handle: &str, expires_at: Option<i64>) -> Minted {
    let r = MintRequest {
        expires_at,
        ..req(handle, Kind::Machine)
    };
    db.tx_now(|tx| rules::mint(tx, admin, &r, T0)).unwrap()
}

/// Authenticates `m` at `T0`.
pub fn caller_of(db: &Db, m: &Minted) -> Caller {
    db.tx_now(|tx| rules::authenticate(tx, &m.token, T0))
        .unwrap()
}
