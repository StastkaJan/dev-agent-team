//! The pairing code shown as a QR and as pasteable text.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PairCode {
    pub addr: String,
    /// base64, 32 bytes
    pub host_pubkey: String,
    /// base64, 32 bytes
    pub secret: String,
    pub exp: i64,
}

impl std::fmt::Debug for PairCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairCode")
            .field("addr", &self.addr)
            .field("host_pubkey", &self.host_pubkey)
            .field("secret", &"<redacted>")
            .field("exp", &self.exp)
            .finish()
    }
}

const PREFIX: &str = "dat-pair:v1:";

pub(crate) fn key32(b64: &str) -> Option<[u8; 32]> {
    B64.decode(b64).ok()?.try_into().ok()
}

impl PairCode {
    /// `dat-pair:v1:` + base64 of the JSON.
    pub fn encode(&self) -> String {
        // Serializing plain strings and an integer cannot fail.
        let json = serde_json::to_vec(self).unwrap_or_default();
        format!("{PREFIX}{}", B64.encode(json))
    }

    /// Parse pasted text; both keys must be 32 bytes.
    pub fn decode(s: &str) -> Result<PairCode, String> {
        let body = s
            .trim()
            .strip_prefix(PREFIX)
            .ok_or("not a dat pairing code")?;
        let json = B64.decode(body).map_err(|_| "bad pairing code")?;
        let c: PairCode = serde_json::from_slice(&json).map_err(|_| "bad pairing code")?;
        if key32(&c.host_pubkey).is_none() || key32(&c.secret).is_none() {
            return Err("bad pairing code".into());
        }
        Ok(c)
    }

    /// The host key bytes. Only call on a code that came out of `decode`.
    pub fn host_key(&self) -> [u8; 32] {
        key32(&self.host_pubkey).expect("code was checked by decode")
    }

    /// The secret bytes. Only call on a code that came out of `decode`.
    pub fn secret_bytes(&self) -> [u8; 32] {
        key32(&self.secret).expect("code was checked by decode")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_roundtrip_and_check_their_keys() {
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let c = PairCode {
            addr: "100.64.0.1:7777".into(),
            host_pubkey: b64(&[1; 32]),
            secret: b64(&[2; 32]),
            exp: 99,
        };
        let s = c.encode();
        assert!(s.starts_with("dat-pair:v1:"), "{s}");
        assert_eq!(PairCode::decode(&s).unwrap(), c);
        assert_eq!((c.host_key(), c.secret_bytes()), ([1; 32], [2; 32]));
        assert!(PairCode::decode("dat-pair:v2:xx").is_err());
        let short = PairCode {
            secret: b64(&[2; 5]),
            ..c
        };
        assert!(PairCode::decode(&short.encode()).is_err());
        assert!(
            PairCode::decode(&format!("  {s}\n")).is_ok(),
            "pasted text has whitespace"
        );
    }
}
