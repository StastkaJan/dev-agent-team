//! Wire framing: plaintext parts that fit one Noise message.
use serde_json::Value;

pub const MAX_NOISE: usize = 65535;
pub const MAX_PLAIN: usize = MAX_NOISE - 16;
/// Largest JSON value the reassembler accepts (bigger: connection error).
pub const MAX_JSON: usize = 16 << 20;

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Json(Value),
    Term { session: u32, data: Vec<u8> },
}

/// Split a frame into plaintext parts, each at most `MAX_PLAIN` bytes.
pub fn encode(f: &Frame) -> Vec<Vec<u8>> {
    match f {
        Frame::Json(v) => {
            // Serializing a Value cannot fail.
            let bytes = serde_json::to_vec(v).unwrap_or_default();
            let n = bytes.chunks(MAX_PLAIN - 1).count();
            bytes
                .chunks(MAX_PLAIN - 1)
                .enumerate()
                .map(|(i, c)| {
                    let mut p = Vec::with_capacity(c.len() + 1);
                    p.push(if i + 1 == n { 0x01 } else { 0x00 });
                    p.extend_from_slice(c);
                    p
                })
                .collect()
        }
        Frame::Term { session, data } => {
            let head = |c: &[u8]| {
                let mut p = vec![0x02];
                p.extend_from_slice(&session.to_be_bytes());
                p.extend_from_slice(c);
                p
            };
            if data.is_empty() {
                return vec![head(&[])];
            }
            data.chunks(MAX_PLAIN - 5).map(head).collect()
        }
    }
}

/// Joins JSON fragments back into frames; terminal parts pass straight through.
#[derive(Default)]
pub struct Reassembler {
    buf: Vec<u8>,
}

impl Reassembler {
    /// Feed one plaintext part; returns a frame when one is complete.
    pub fn push(&mut self, part: &[u8]) -> Result<Option<Frame>, String> {
        let (&kind, rest) = part.split_first().ok_or("empty frame")?;
        match kind {
            0x00 | 0x01 => {
                if self.buf.len() + rest.len() > MAX_JSON {
                    self.buf.clear();
                    return Err("JSON frame too big".into());
                }
                self.buf.extend_from_slice(rest);
                if kind == 0x00 {
                    return Ok(None);
                }
                let parsed = serde_json::from_slice(&self.buf);
                self.buf.clear();
                parsed
                    .map(|v| Some(Frame::Json(v)))
                    .map_err(|e| format!("bad JSON frame: {e}"))
            }
            0x02 => {
                if rest.len() < 4 {
                    return Err("short terminal frame".into());
                }
                let session = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
                Ok(Some(Frame::Term {
                    session,
                    data: rest[4..].to_vec(),
                }))
            }
            k => Err(format!("unknown frame kind {k}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn roundtrip(f: Frame) -> (usize, Frame) {
        let parts = encode(&f);
        assert!(parts.iter().all(|p| p.len() <= MAX_PLAIN && !p.is_empty()));
        let mut r = Reassembler::default();
        let mut out = None;
        for (i, p) in parts.iter().enumerate() {
            let got = r.push(p).unwrap();
            if i + 1 < parts.len() {
                assert!(got.is_none() || matches!(f, Frame::Term { .. }))
            } else {
                out = got
            }
        }
        (parts.len(), out.unwrap())
    }

    #[test]
    fn small_json_is_one_part() {
        let (n, f) = roundtrip(Frame::Json(json!({"id": 1, "call": "inbox"})));
        assert_eq!((n, f), (1, Frame::Json(json!({"id": 1, "call": "inbox"}))));
    }

    #[test]
    fn big_json_is_split_and_reassembled() {
        let big = json!({"diff": "x".repeat(200_000)});
        let (n, f) = roundtrip(Frame::Json(big.clone()));
        assert!(n >= 4, "{n}");
        assert_eq!(f, Frame::Json(big));
    }

    #[test]
    fn terminal_bytes_carry_their_session() {
        let parts = encode(&Frame::Term {
            session: 7,
            data: b"hi".to_vec(),
        });
        assert_eq!(parts, vec![vec![2, 0, 0, 0, 7, b'h', b'i']]);
        let mut r = Reassembler::default();
        assert_eq!(
            r.push(&parts[0]).unwrap(),
            Some(Frame::Term {
                session: 7,
                data: b"hi".to_vec()
            })
        );
    }

    #[test]
    fn bad_parts_are_errors() {
        let mut r = Reassembler::default();
        assert!(r.push(&[]).is_err());
        assert!(r.push(&[9, 1]).is_err());
        assert!(r.push(&[2, 0, 0]).is_err());
        assert!(r.push(&[1, b'{']).is_err());
        let mut r = Reassembler::default();
        let chunk = vec![0u8; MAX_PLAIN];
        let mut failed = false;
        for _ in 0..(MAX_JSON / (MAX_PLAIN - 1) + 2) {
            if r.push(&chunk).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "unbounded JSON must fail");
    }
}
