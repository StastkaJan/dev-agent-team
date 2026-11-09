//! Wire framing: plaintext parts that fit one Noise message.
//!
//! Part kinds (first byte): `0x00` JSON fragment, `0x01` final JSON fragment, `0x02` terminal
//! bytes (4-byte session id first), `0x03` raw byte stream (1 to `MAX_STREAM` bytes).
use serde_json::Value;

pub const MAX_NOISE: usize = 65535;
pub const MAX_PLAIN: usize = MAX_NOISE - 16;
/// Most raw bytes one `0x03` stream part carries.
pub const MAX_STREAM: usize = MAX_PLAIN - 1;
/// Largest JSON value the reassembler accepts (bigger: connection error).
pub const MAX_JSON: usize = 16 << 20;

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Json(Value),
    Term { session: u32, data: Vec<u8> },
    /// Raw bytes (worker RPC); not used on phone connections.
    Stream(Vec<u8>),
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
        Frame::Stream(b) => b
            .chunks(MAX_STREAM)
            .map(|c| {
                let mut p = Vec::with_capacity(c.len() + 1);
                p.push(0x03);
                p.extend_from_slice(c);
                p
            })
            .collect(),
    }
}

/// Joins JSON fragments back into frames; terminal and stream parts pass straight through.
pub struct Reassembler {
    buf: Vec<u8>,
    cap: usize,
}

impl Default for Reassembler {
    fn default() -> Reassembler {
        Reassembler {
            buf: Vec::new(),
            cap: MAX_JSON,
        }
    }
}

impl Reassembler {
    /// A reassembler that refuses JSON messages over `cap` bytes (never more than `MAX_JSON`).
    pub fn with_json_cap(cap: usize) -> Reassembler {
        Reassembler {
            buf: Vec::new(),
            cap: cap.min(MAX_JSON),
        }
    }

    /// Feed one plaintext part; returns a frame when one is complete.
    pub fn push(&mut self, part: &[u8]) -> Result<Option<Frame>, String> {
        let (&kind, rest) = part.split_first().ok_or("empty frame")?;
        match kind {
            0x00 | 0x01 => {
                if self.buf.len() + rest.len() > self.cap {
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
            0x03 if rest.is_empty() => Err("empty stream part".into()),
            0x03 => Ok(Some(Frame::Stream(rest.to_vec()))),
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
    fn a_terminal_part_between_json_fragments_passes_through() {
        let big = json!({"diff": "x".repeat(3 * MAX_PLAIN)});
        let json_parts = encode(&Frame::Json(big.clone()));
        assert!(json_parts.len() >= 3);
        let term = Frame::Term {
            session: 3,
            data: b"ls\n".to_vec(),
        };
        let mut r = Reassembler::default();
        assert_eq!(r.push(&json_parts[0]).unwrap(), None);
        assert_eq!(r.push(&encode(&term)[0]).unwrap(), Some(term.clone()));
        for p in &json_parts[1..json_parts.len() - 1] {
            assert_eq!(r.push(p).unwrap(), None);
            assert_eq!(r.push(&encode(&term)[0]).unwrap(), Some(term.clone()));
        }
        assert_eq!(
            r.push(json_parts.last().unwrap()).unwrap(),
            Some(Frame::Json(big))
        );
    }

    #[test]
    fn an_empty_terminal_frame_is_one_part() {
        let f = Frame::Term {
            session: u32::MAX,
            data: vec![],
        };
        let parts = encode(&f);
        assert_eq!(parts, vec![vec![2, 0xff, 0xff, 0xff, 0xff]]);
        assert_eq!(Reassembler::default().push(&parts[0]).unwrap(), Some(f));
    }

    #[test]
    fn a_terminal_frame_bigger_than_a_part_is_split_and_rejoined() {
        let data: Vec<u8> = (0..(2 * MAX_PLAIN + 7)).map(|i| i as u8).collect();
        let parts = encode(&Frame::Term {
            session: 5,
            data: data.clone(),
        });
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.len() <= MAX_PLAIN));
        let mut r = Reassembler::default();
        let mut joined = vec![];
        for p in &parts {
            match r.push(p).unwrap() {
                Some(Frame::Term { session: 5, data }) => joined.extend(data),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(joined, data);
    }

    #[test]
    fn json_at_the_part_boundary() {
        // A JSON string of n bytes serializes to n + 2 with its quotes.
        let of = |n: usize| Frame::Json(json!("y".repeat(n - 2)));
        let one = encode(&of(MAX_PLAIN - 1));
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].len(), MAX_PLAIN);
        let two = encode(&of(MAX_PLAIN));
        assert_eq!(two.len(), 2);
        assert_eq!((two[0].len(), two[1].len()), (MAX_PLAIN, 2));
        for n in [MAX_PLAIN - 1, MAX_PLAIN] {
            assert_eq!(roundtrip(of(n)).1, of(n));
        }
    }

    #[test]
    fn stream_bytes_split_at_max_stream_and_keep_order() {
        assert_eq!(MAX_STREAM, 65_518);
        let data: Vec<u8> = (0..(2 * MAX_STREAM + 7)).map(|i| (i % 251) as u8).collect();
        let parts = encode(&Frame::Stream(data.clone()));
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p[0] == 0x03 && p.len() <= MAX_PLAIN && p.len() > 1));
        let mut r = Reassembler::default();
        let mut joined = vec![];
        for p in &parts {
            match r.push(p).unwrap() {
                Some(Frame::Stream(b)) => joined.extend(b),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(joined, data);
    }

    #[test]
    fn empty_stream_frames_send_nothing_and_bare_parts_are_refused() {
        assert!(encode(&Frame::Stream(vec![])).is_empty());
        assert!(Reassembler::default().push(&[0x03]).is_err());
    }

    #[test]
    fn stream_parts_do_not_disturb_a_pending_json_fragment() {
        let mut r = Reassembler::default();
        assert_eq!(r.push(&[0x00, b'{']).unwrap(), None);
        assert_eq!(r.push(&[0x03, 7]).unwrap(), Some(Frame::Stream(vec![7])));
        assert_eq!(r.push(&[0x01, b'}']).unwrap(), Some(Frame::Json(serde_json::json!({}))));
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

    #[test]
    fn a_json_cap_refuses_bigger_messages_and_keeps_smaller_ones() {
        let mut r = Reassembler::with_json_cap(16);
        assert_eq!(
            r.push(&[0x01, b'{', b'}']).unwrap(),
            Some(Frame::Json(serde_json::json!({})))
        );
        let mut big = vec![0x00];
        big.extend(br#"{"a":"xxxxxxxxxxx"#); // 17 bytes: one over the cap of 16
        assert!(r.push(&big).is_err(), "over the cap while still in fragments");
        assert_eq!(
            r.push(&[0x01, b'1']).unwrap(),
            Some(Frame::Json(serde_json::json!(1))),
            "the buffer was cleared"
        );
    }
}
