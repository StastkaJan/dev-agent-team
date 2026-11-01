//! Messages inside JSON frames. Untagged: the key set tells them apart.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Msg {
    Call {
        id: u64,
        call: String,
        #[serde(default)]
        args: Value,
    },
    Ok {
        id: u64,
        ok: Value,
    },
    Err {
        id: u64,
        err: String,
    },
    Event {
        event: String,
        payload: Value,
    },
    Pair {
        pair: PairRequest,
    },
    Paired {
        paired: PairedReply,
    },
    /// A liveness check inside the encrypted channel: only the real peer can answer it, so no
    /// relay or proxy can keep a dead link looking alive. Either side may send one.
    Ping {
        ping: u64,
    },
    /// The answer to `Ping`, with its number.
    Pong {
        pong: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairRequest {
    pub device_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedReply {
    pub host_name: String,
    /// The name the host stored the phone under (sanitized, maybe suffixed).
    #[serde(default)]
    pub device_name: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_keep_their_shape() {
        for (m, j) in [
            (
                Msg::Call {
                    id: 7,
                    call: "inbox".into(),
                    args: json!({}),
                },
                json!({"id": 7, "call": "inbox", "args": {}}),
            ),
            (
                Msg::Ok {
                    id: 7,
                    ok: json!(null),
                },
                json!({"id": 7, "ok": null}),
            ),
            (
                Msg::Err {
                    id: 7,
                    err: "nope".into(),
                },
                json!({"id": 7, "err": "nope"}),
            ),
            (
                Msg::Event {
                    event: "inbox-changed".into(),
                    payload: json!(2),
                },
                json!({"event": "inbox-changed", "payload": 2}),
            ),
            (
                Msg::Pair {
                    pair: PairRequest {
                        device_name: "pixel".into(),
                    },
                },
                json!({"pair": {"device_name": "pixel"}}),
            ),
            (
                Msg::Paired {
                    paired: PairedReply {
                        host_name: "desk".into(),
                        device_name: "pixel 2".into(),
                    },
                },
                json!({"paired": {"host_name": "desk", "device_name": "pixel 2"}}),
            ),
            (Msg::Ping { ping: 3 }, json!({"ping": 3})),
            (Msg::Pong { pong: 3 }, json!({"pong": 3})),
        ] {
            assert_eq!(serde_json::to_value(&m).unwrap(), j);
            assert_eq!(serde_json::from_value::<Msg>(j).unwrap(), m);
        }
        assert_eq!(
            serde_json::from_value::<Msg>(json!({"id": 1, "call": "x"})).unwrap(),
            Msg::Call {
                id: 1,
                call: "x".into(),
                args: json!(null)
            }
        );
        let old = Msg::Paired {
            paired: PairedReply {
                host_name: "desk".into(),
                device_name: String::new(),
            },
        };
        assert_eq!(
            serde_json::from_value::<Msg>(json!({"paired": {"host_name": "desk"}})).unwrap(),
            old
        );
    }
}
