//! The pairing code a worker shows: `dat-worker-pair:v1:` + base64 of the JSON (spec §5.2, §5.4).
//! A pairing code carries a one-time `secret` and its `exp`; an endpoints code carries neither.
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};

pub const PREFIX: &str = "dat-worker-pair:v1:";

/// What a worker's code carries. A pairing code has `secret` and `exp`; an endpoints code (§5.4) has neither.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerCode {
    /// base64, 32 bytes
    pub worker_pubkey: String,
    /// base64, 32 bytes
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exp: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<String>,
    pub name: String,
}

impl std::fmt::Debug for WorkerCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerCode")
            .field("worker_pubkey", &self.worker_pubkey)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("exp", &self.exp)
            .field("relay", &self.relay)
            .field("room", &self.room.as_ref().map(|_| "<redacted>"))
            .field("direct", &self.direct)
            .field("name", &self.name)
            .finish()
    }
}

fn key32(b64: &str) -> Option<[u8; 32]> {
    B64.decode(b64).ok()?.try_into().ok()
}

impl WorkerCode {
    pub fn encode(&self) -> String {
        // Plain strings and an integer cannot fail to serialize.
        let json = serde_json::to_vec(self).unwrap_or_default();
        format!("{PREFIX}{}", B64.encode(json))
    }

    /// Refuses other prefixes (a phone's `dat-pair:v1:` included), bad keys, a secret without
    /// an expiry or the reverse, a relay without a room or the reverse, no way to the worker, a bad name.
    pub fn decode(s: &str) -> Result<WorkerCode> {
        let Some(body) = s.trim().strip_prefix(PREFIX) else { bail!("not a dat worker code") };
        let Ok(json) = B64.decode(body) else { bail!("bad worker code") };
        let Ok(c) = serde_json::from_slice::<WorkerCode>(&json) else { bail!("bad worker code") };
        if key32(&c.worker_pubkey).is_none() {
            bail!("bad worker code: the worker key is not 32 bytes");
        }
        if c.secret.is_some() != c.exp.is_some() {
            bail!("bad worker code: a secret and its expiry go together");
        }
        if c.secret.as_deref().is_some_and(|s| key32(s).is_none()) {
            bail!("bad worker code: the secret is not 32 bytes");
        }
        match (&c.relay, &c.room) {
            (None, None) => {}
            (Some(url), Some(room)) => {
                dat_remote::endpoint::check_relay_url(url)?;
                if !dat_remote::endpoint::valid_room(room) {
                    bail!("bad worker code: bad room");
                }
            }
            _ => bail!("bad worker code: a relay and its room go together"),
        }
        if c.direct.is_none() && c.relay.is_none() {
            bail!("bad worker code: no way to reach the worker");
        }
        if c.direct.as_deref().is_some_and(|d| d.is_empty() || d.chars().any(|ch| ch.is_whitespace() || ch.is_control())) {
            bail!("bad worker code: bad direct address");
        }
        if !super::ops::valid_id(&c.name) {
            bail!("bad worker code: bad worker name");
        }
        Ok(c)
    }

    pub fn is_pairing(&self) -> bool {
        self.secret.is_some()
    }

    /// The worker key bytes. Only call on a code that came out of `decode`.
    pub fn key(&self) -> [u8; 32] {
        key32(&self.worker_pubkey).expect("code was checked by decode")
    }

    pub fn secret_bytes(&self) -> Option<[u8; 32]> {
        self.secret.as_deref().map(|s| key32(s).expect("code was checked by decode"))
    }

    pub fn endpoints(&self) -> dat_remote::endpoint::Endpoints {
        dat_remote::endpoint::Endpoints::new(self.direct.as_deref().unwrap_or(""), self.relay.as_deref(), self.room.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD as B64, Engine};

    fn code(secret: bool) -> WorkerCode {
        WorkerCode {
            worker_pubkey: B64.encode([1u8; 32]), secret: secret.then(|| B64.encode([2u8; 32])), exp: secret.then_some(1_000),
            relay: Some("wss://relay.example".into()), room: Some("AAAAAAAAAAAAAAAAAAAAAA".into()), direct: Some("192.168.1.20:7790".into()),
            name: "desk-pc".into(),
        }
    }

    #[test]
    fn worker_codes_round_trip_with_their_own_prefix() {
        let c = code(true);
        let text = c.encode();
        assert!(text.starts_with("dat-worker-pair:v1:"));
        assert_eq!(WorkerCode::decode(&format!("  {text}\n")).unwrap(), c);
        assert!(c.is_pairing() && !code(false).is_pairing());
        assert_eq!(WorkerCode::decode(&code(false).encode()).unwrap().secret, None, "an endpoints code carries no secret");
        assert!(!format!("{c:?}").contains(&B64.encode([2u8; 32])), "Debug hides the secret");
    }

    #[test]
    fn bad_worker_codes_are_refused() {
        let phone = dat_remote::pair::PairCode { addr: "h:1".into(), host_pubkey: B64.encode([1u8; 32]), secret: B64.encode([2u8; 32]), exp: 1, relay: None, room: None };
        assert!(WorkerCode::decode(&phone.encode()).is_err(), "a phone's code is not a worker's");
        let bad = |f: &dyn Fn(&mut WorkerCode)| { let mut c = code(true); f(&mut c); WorkerCode::decode(&c.encode()).is_err() };
        assert!(bad(&|c| c.worker_pubkey = B64.encode([1u8; 31])));
        assert!(bad(&|c| c.exp = None), "a secret needs an expiry");
        assert!(bad(&|c| c.secret = None), "an expiry needs a secret");
        assert!(bad(&|c| c.room = None), "a relay needs its room");
        assert!(bad(&|c| c.relay = Some("https://x".into())));
        assert!(bad(&|c| { c.relay = None; c.room = None; c.direct = None }), "no way to the worker");
        assert!(bad(&|c| c.name = "a b".into()));
        assert!(WorkerCode::decode("dat-worker-pair:v1:!!!").is_err());
    }
}
