//! The one definition of every JSON body (spec §7.4, §7.5).
use serde::{Deserialize, Serialize};
use std::fmt;

pub const ADMISSION_PATH: &str = "/v1/relay/admission";
pub const USAGE_PATH: &str = "/v1/relay/usage";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Member,
    Machine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Store,
    Admin,
    Relay,
}

/// Spec §7.3, per org.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayQuotas {
    pub rooms_per_token: u32,
    pub rooms_per_org: u32,
    pub splices_per_room: u32,
    /// Bytes per second.
    pub room_rate: u64,
    pub room_burst: u64,
    pub dials_per_ip_per_min: u32,
    pub pending_per_ip: u32,
}

impl Default for RelayQuotas {
    fn default() -> Self {
        RelayQuotas {
            rooms_per_token: 2,
            rooms_per_org: 20,
            splices_per_room: 16,
            room_rate: 8 << 20,
            room_burst: 64 << 20,
            dials_per_ip_per_min: 30,
            pending_per_ip: 4,
        }
    }
}

impl RelayQuotas {
    /// The first field that is 0, if any. The relay drops a snapshot entry whose quotas have one (R3b decision
    /// 20), so `dat-org` never stores such quotas.
    pub fn zero_field(&self) -> Option<&'static str> {
        [
            ("rooms_per_token", u64::from(self.rooms_per_token)),
            ("rooms_per_org", u64::from(self.rooms_per_org)),
            ("splices_per_room", u64::from(self.splices_per_room)),
            ("room_rate", self.room_rate),
            ("room_burst", self.room_burst),
            ("dials_per_ip_per_min", u64::from(self.dials_per_ip_per_min)),
            ("pending_per_ip", u64::from(self.pending_per_ip)),
        ]
        .into_iter()
        .find_map(|(name, v)| (v == 0).then_some(name))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdmissionToken {
    pub hash: String,
    pub id: String,
    pub org: String,
    pub quotas: RelayQuotas,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub issued_at: i64,
    pub tokens: Vec<AdmissionToken>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCounter {
    pub token_id: String,
    pub room_prefix: String,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub splices: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    pub relay_id: String,
    pub day: String,
    pub counters: Vec<UsageCounter>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveToken {
    pub id: String,
    pub created_by: String,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live: Vec<LiveToken>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: ErrorBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Used {
    pub relay_bytes_today: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Whoami {
    pub org_id: String,
    pub org_name: String,
    pub token_id: String,
    pub handle: String,
    pub kind: Kind,
    pub scopes: Vec<Scope>,
    pub expires_at: Option<i64>,
    pub quotas: RelayQuotas,
    pub used: Used,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MintRequest {
    pub handle: String,
    pub kind: Kind,
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SelfRequest {
    #[serde(default)]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecoverRequest {
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

/// Returned once at minting; `Debug` redacts `token`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Minted {
    pub id: String,
    pub token: String,
    pub org_id: String,
    pub handle: String,
    pub kind: Kind,
    pub scopes: Vec<Scope>,
    pub expires_at: Option<i64>,
}

impl fmt::Debug for Minted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Minted")
            .field("id", &self.id)
            .field("token", &"<redacted>")
            .field("org_id", &self.org_id)
            .field("handle", &self.handle)
            .field("kind", &self.kind)
            .field("scopes", &self.scopes)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenInfo {
    pub id: String,
    pub handle: String,
    pub kind: Kind,
    pub scopes: Vec<Scope>,
    pub created_by: String,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

/// `GET /v1/tokens/{id}`: the token, and how many live admin tokens of the org a compromised revoke of it
/// leaves (0: the org is left with no admin).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenDetail {
    #[serde(flatten)]
    pub token: TokenInfo,
    pub admins_left: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenList {
    pub tokens: Vec<TokenInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: i64,
    pub at: i64,
    pub actor: String,
    pub kind: String,
    pub subject: String,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditList {
    pub events: Vec<AuditEvent>,
}

/// A revoke's outcome. `actions`: the audit events whose actor is a revoked token (compromised only), the
/// newest `rules::ACTIONS_MAX`; `actions_omitted` older ones are left out (`GET /v1/audit` has them).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Revoked {
    pub revoked: Vec<String>,
    pub cleared_marks: Vec<serde_json::Value>,
    pub actions: Vec<AuditEvent>,
    #[serde(default)]
    pub actions_omitted: u64,
    pub no_admin_left: bool,
    #[serde(default)]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    pub day: String,
    pub token_id: String,
    pub handle: String,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub splices: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageList {
    pub days: Vec<UsageRow>,
}

/// What `--token-file` reads: JSON written by `dat org token … --out`, or a bare token line.
/// `Debug` redacts `token`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenFile {
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

impl fmt::Debug for TokenFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenFile")
            .field("token", &"<redacted>")
            .field("id", &self.id)
            .field("org_id", &self.org_id)
            .field("handle", &self.handle)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl From<&Minted> for TokenFile {
    fn from(m: &Minted) -> Self {
        TokenFile {
            token: m.token.clone(),
            id: Some(m.id.clone()),
            org_id: Some(m.org_id.clone()),
            handle: Some(m.handle.clone()),
            expires_at: m.expires_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_spec_quotas_and_kinds_are_lowercase() {
        let q = RelayQuotas::default();
        assert_eq!(
            (q.rooms_per_token, q.rooms_per_org, q.splices_per_room),
            (2, 20, 16)
        );
        assert_eq!((q.room_rate, q.room_burst), (8 << 20, 64 << 20));
        assert_eq!((q.dials_per_ip_per_min, q.pending_per_ip), (30, 4));
        assert_eq!(serde_json::to_value(Kind::Machine).unwrap(), "machine");
        assert_eq!(serde_json::to_value(Scope::Relay).unwrap(), "relay");
        let m = Minted {
            id: "t".into(),
            token: "dat_org_secret".into(),
            org_id: "o".into(),
            handle: "h".into(),
            kind: Kind::Member,
            scopes: vec![Scope::Store],
            expires_at: None,
        };
        assert!(!format!("{m:?}").contains("secret"));
    }
}
