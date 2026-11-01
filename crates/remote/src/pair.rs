//! The pairing code shown as a QR and as pasteable text.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PairCode {
    /// `host:port` to dial directly; empty when the host is reachable through the relay only.
    #[serde(default)]
    pub addr: String,
    /// base64, 32 bytes
    pub host_pubkey: String,
    /// base64, 32 bytes
    pub secret: String,
    pub exp: i64,
    /// The relay's URL (`ws://` or `wss://`), when the host takes phones through one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// The host's room on the relay (derived from the host's secret, which never leaves it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
}

impl std::fmt::Debug for PairCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairCode")
            .field("addr", &self.addr)
            .field("host_pubkey", &self.host_pubkey)
            .field("secret", &"<redacted>")
            .field("exp", &self.exp)
            .field("relay", &self.relay)
            .field("room", &self.room.as_ref().map(|_| "<redacted>"))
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

    /// Parse pasted text; both keys must be 32 bytes, and there must be a way to the host: an
    /// address, or a relay URL with a room.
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
        match (&c.relay, &c.room) {
            (None, None) if !c.addr.is_empty() => {}
            (Some(url), Some(room))
                if crate::endpoint::check_relay_url(url).is_ok()
                    && crate::endpoint::valid_room(room) => {}
            _ => return Err("bad pairing code".into()),
        }
        Ok(c)
    }

    /// Where to reach the host: direct first, then the relay.
    pub fn endpoints(&self) -> crate::endpoint::Endpoints {
        crate::endpoint::Endpoints::new(&self.addr, self.relay.as_deref(), self.room.as_deref())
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
            relay: None,
            room: None,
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
        assert!(
            !s.contains("relay"),
            "no relay fields when there is no relay"
        );
    }

    /// A code as hosts printed it before the relay: no `relay` or `room` keys.
    #[test]
    fn an_old_code_still_decodes() {
        let json = serde_json::json!({
            "addr": "100.64.0.1:7777",
            "host_pubkey": B64.encode([1; 32]),
            "secret": B64.encode([2; 32]),
            "exp": 99,
        });
        let old = format!("dat-pair:v1:{}", B64.encode(json.to_string()));
        let c = PairCode::decode(&old).unwrap();
        assert_eq!(
            (c.addr.as_str(), &c.relay, &c.room),
            ("100.64.0.1:7777", &None, &None)
        );
        let e = c.endpoints();
        assert_eq!(
            (e.direct.as_deref(), e.relay),
            (Some("100.64.0.1:7777"), None)
        );
    }

    #[test]
    fn relay_codes_need_a_url_and_a_room() {
        let room = "AAAAAAAAAAAAAAAAAAAAAA".to_string();
        let c = PairCode {
            addr: String::new(),
            host_pubkey: B64.encode([1; 32]),
            secret: B64.encode([2; 32]),
            exp: 99,
            relay: Some("wss://relay.example.com".into()),
            room: Some(room.clone()),
        };
        let d = PairCode::decode(&c.encode()).unwrap();
        assert_eq!(d, c);
        let e = d.endpoints();
        assert_eq!(e.direct, None);
        assert_eq!(
            e.relay,
            Some(("wss://relay.example.com".into(), room.clone()))
        );
        assert!(!format!("{c:?}").contains(&room), "the room isn't logged");
        let bad = [
            PairCode {
                room: None,
                ..c.clone()
            },
            PairCode {
                relay: None,
                ..c.clone()
            },
            PairCode {
                relay: Some("https://r".into()),
                ..c.clone()
            },
            PairCode {
                room: Some("short".into()),
                ..c.clone()
            },
        ];
        for b in bad {
            assert!(PairCode::decode(&b.encode()).is_err(), "{b:?}");
        }
        // Without a relay, a code needs an address.
        let none = PairCode {
            relay: None,
            room: None,
            ..c
        };
        assert!(PairCode::decode(&none.encode()).is_err());
    }
}
