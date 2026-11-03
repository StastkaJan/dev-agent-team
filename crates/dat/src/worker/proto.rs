//! RPC messages between the laptop and `dat worker daemon` (spec §4.2): one JSON object per
//! line. Every message is `{"<kind>": …}` except the handshake, `{"op":"hello",…}`.

use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Protocol version; laptop and worker must match. 2: blobs (`blob_put`, `blob_get`, results
/// over `BLOB_INLINE_MAX` as `{"$blob": …}`), `GitOp::ChangedFiles`, detached `prepare_worktree`.
/// 3: MCP calls (`mcp_call`, `mcp_reply`), `blob_get` of a stored blob, `mcp_probe`.
pub const VERSION: u32 = 3;
/// Op arguments and results above this many bytes of JSON travel as blobs (spec §4).
pub const BLOB_INLINE_MAX: usize = 1 << 20;
/// Largest blob either way.
pub const BLOB_MAX: u64 = 256 << 20;
/// Bulk data (git tunnel bytes) per chunk, at most.
pub const CHUNK_MAX: usize = 1 << 20;
/// Longest incoming line a reader takes: a full chunk in base64 plus its envelope fits.
pub const LINE_MAX: usize = 4 << 20;

/// A blob: its name on the worker, length and SHA-256. Never a credential: ids are random.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub id: String,
    pub size: u64,
    pub sha256: String,
}

impl BlobRef {
    pub fn of(id: &str, bytes: &[u8]) -> BlobRef {
        BlobRef { id: id.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) }
    }

    pub fn check(&self) -> Result<()> {
        ensure!(crate::worker::ops::valid_id(&self.id), "blob: invalid id {:?}", self.id);
        ensure!(self.size <= BLOB_MAX, "blob of {} bytes is over the 256 MiB limit", self.size);
        ensure!(
            self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "blob: sha256 must be 64 lowercase hex digits"
        );
        Ok(())
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn blob_result(r: &BlobRef) -> Value {
    json!({"$blob": r})
}

/// Worker → laptop: an agent's MCP request (run host spec §6.2). A message, never an op event:
/// nothing stores it. `body` is base64. Over `BLOB_INLINE_MAX` it is a stored blob instead, read
/// with `blob_get {"blob": …}`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCall {
    pub req: String,
    pub op: String,
    pub server: String,
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
}

/// Laptop → worker: the answer to `McpCall` `req`. A body over `BLOB_INLINE_MAX` is uploaded
/// first (`blob_put` on the same connection) and named by `blob`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct McpReply {
    pub req: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
}

impl McpReply {
    /// A JSON-RPC error for the agent, over HTTP 200.
    pub fn rpc(req: &str, request: &[u8], code: i64, text: &str) -> McpReply {
        McpReply { req: req.into(), status: 200, headers: vec![("content-type".into(), "application/json".into())],
            body: B64.encode(dat_core::mcp::rpc_error(request, code, text)), blob: None }
    }
}

impl std::fmt::Debug for McpCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpCall").field("req", &self.req).field("op", &self.op).field("server", &self.server).finish_non_exhaustive()
    }
}

impl std::fmt::Debug for McpReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpReply").field("req", &self.req).field("status", &self.status).finish_non_exhaustive()
    }
}

/// The blob a `{"$blob": …}` result stands for; any other value is a plain result.
pub fn as_blob_result(v: &Value) -> Option<BlobRef> {
    let o = v.as_object().filter(|o| o.len() == 1)?;
    serde_json::from_value(o.get("$blob")?.clone()).ok()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Msg {
    /// Handshake; encoded by hand as `{"op":"hello",…}`.
    #[serde(skip)]
    Hello { version: u32, client: String },
    /// Handshake reply: `{"version": N, "worker": "<name>"}`.
    Ok(Value),
    /// A message the other side could not handle.
    Error(String),
    /// Start op `op` under the laptop's `id`; an id the daemon knows is not started twice.
    Start {
        id: String,
        op: String,
        #[serde(default)]
        args: Value,
    },
    /// Reply to `start`: the op's state (`running`, `done`, `failed`, `cancelled`, `abandoned`,
    /// or `error: …` when it could not be created) and its next event seq.
    Started { id: String, status: String, seq: u64 },
    /// Stored events with `seq >= from_seq`, then live ones, then the result.
    Follow { id: String, from_seq: u64 },
    Event { id: String, seq: u64, data: Value },
    Result {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        err: Option<String>,
    },
    Cancel { id: String },
    Ping(u64),
    Pong(u64),
    /// Tunnel bytes, base64; `eof` closes the receiving side's input.
    Chunk {
        id: String,
        seq: u64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        b64: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        eof: bool,
    },
    /// First line from `dat worker relay`: which tunnel it is. `git_protocol` forwards
    /// `GIT_PROTOCOL` if git sets it; for `ext::` it doesn't, so tunnels speak protocol v0.
    Relay {
        id: String,
        #[serde(default)]
        git_protocol: String,
    },
    /// The laptop asks for the worker's status (`worker::status::StatusArgs`); not an op, so
    /// nothing is stored. `{"status": {"id": N, …}}`: `N` is the laptop's number for the ask
    /// (a missing id is 0). Match the reply by that id, not by order: refusals come back at
    /// once, ahead of answers still being prepared, and a reply can outlive a laptop's wait.
    /// A daemon too old to know `status` answers `{"error": "rpc: unknown message…"}` with no
    /// id: the laptop reports "update dat on <worker>".
    Status(Value),
    /// The answer to `status`: a `worker::status::Capacity` with the ask's `id`. When the
    /// worker refused or failed the ask, its `error` holds why (`status: …`).
    Capacity(Value),
    /// An agent's MCP request (`McpCall`); never stored.
    McpCall(McpCall),
    /// Its answer (`McpReply`); never stored.
    McpReply(McpReply),
}

impl Msg {
    pub fn chunk(id: &str, seq: u64, data: &[u8]) -> Msg {
        assert!(data.len() <= CHUNK_MAX, "chunk of {} bytes", data.len());
        Msg::Chunk { id: id.into(), seq, b64: B64.encode(data), eof: false }
    }

    pub fn chunk_eof(id: &str, seq: u64) -> Msg {
        Msg::Chunk { id: id.into(), seq, b64: String::new(), eof: true }
    }
}

/// One line, without the newline.
pub fn encode(m: &Msg) -> String {
    match m {
        Msg::Hello { version, client } => json!({"op": "hello", "version": version, "client": client}).to_string(),
        m => serde_json::to_string(m).expect("rpc messages serialize"),
    }
}

pub fn decode(line: &str) -> Result<Msg> {
    let v: Value = serde_json::from_str(line.trim()).context("rpc: not a JSON line")?;
    if v["op"] == "hello" {
        let version = v["version"].as_u64().context("rpc: hello without a version")?;
        let version = u32::try_from(version).context("rpc: hello version out of range")?;
        return Ok(Msg::Hello { version, client: v["client"].as_str().unwrap_or_default().into() });
    }
    serde_json::from_value(v).context("rpc: unknown message")
}

pub fn unb64(s: &str) -> Result<Vec<u8>> {
    // Checked before decoding: padded base64 of `CHUNK_MAX` bytes is at most this long.
    ensure!(s.len() <= CHUNK_MAX.div_ceil(3) * 4, "rpc: chunk of {} base64 bytes is over the 1 MiB limit", s.len());
    let data = B64.decode(s).context("rpc: chunk is not base64")?;
    ensure!(data.len() <= CHUNK_MAX, "rpc: chunk of {} bytes is over the 1 MiB limit", data.len());
    Ok(data)
}

pub async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, m: &Msg) -> Result<()> {
    let mut line = encode(m);
    line.push('\n');
    w.write_all(line.as_bytes()).await?;
    w.flush().await?;
    Ok(())
}

/// One line from a bounded reader.
#[derive(Debug, PartialEq)]
pub enum Line {
    /// Without the newline; a last line without one counts too.
    Text(String),
    /// Longer than the cap: the reader stopped in the middle of it, so the stream is unusable.
    TooLong,
    Eof,
}

/// Reads one line of at most `max` bytes (newline excluded) without buffering more than that.
pub async fn read_line_capped<R: AsyncBufRead + Unpin>(r: &mut R, max: usize) -> std::io::Result<Line> {
    let mut buf = Vec::new();
    loop {
        let avail = r.fill_buf().await?;
        if avail.is_empty() {
            return Ok(if buf.is_empty() { Line::Eof } else { Line::Text(String::from_utf8_lossy(&buf).into_owned()) });
        }
        let (take, done) = match avail.iter().position(|b| *b == b'\n') {
            Some(i) => (i, true),
            None => (avail.len(), false),
        };
        if buf.len() + take > max {
            return Ok(Line::TooLong);
        }
        buf.extend_from_slice(&avail[..take]);
        r.consume(take + usize::from(done));
        if done {
            return Ok(Line::Text(String::from_utf8_lossy(&buf).into_owned()));
        }
    }
}

/// Applies each seq once and in order: replays after a reconnect are skipped.
#[derive(Debug, Clone, Copy)]
pub struct SeqGate {
    pub next: u64,
}

impl SeqGate {
    pub fn new(next: u64) -> Self {
        Self { next }
    }

    /// True when `seq` is the next one; false for one already applied.
    pub fn accept(&mut self, seq: u64) -> Result<bool> {
        if seq < self.next {
            return Ok(false);
        }
        ensure!(seq == self.next, "rpc: sequence gap, expected {} but got {seq}", self.next);
        self.next += 1;
        Ok(true)
    }
}

/// The daemon's reply to `hello`; returns the worker's own name.
pub fn check_hello_reply(worker: &str, reply: &Msg) -> Result<String> {
    match reply {
        Msg::Ok(v) => {
            let theirs = v["version"].as_u64().map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
            if theirs != VERSION {
                return Err(crate::worker::VersionMismatch { worker: worker.into(), theirs }.into());
            }
            Ok(v["worker"].as_str().unwrap_or(worker).to_string())
        }
        Msg::Error(e) => bail!("{worker}: {e}"),
        other => bail!("{worker}: unexpected handshake reply {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wire(m: &Msg, line: &str) {
        let want: Value = serde_json::from_str(line).unwrap();
        let got: Value = serde_json::from_str(&encode(m)).unwrap();
        assert_eq!(got, want, "encode {m:?}");
        assert_eq!(&decode(line).unwrap(), m, "decode {line}");
        assert_eq!(&decode(&format!("{line}\n")).unwrap(), m, "a trailing newline is part of the framing");
    }

    #[test]
    fn mcp_messages_match_the_wire_format_and_hide_their_secrets() {
        let call = Msg::McpCall(McpCall { req: "r1".into(), op: "o1".into(), server: "loki".into(),
            headers: vec![("authorization".into(), "Bearer sekrit".into())], body: "e30=".into(), blob: None });
        let line = encode(&call);
        assert_eq!(line, r#"{"mcp_call":{"req":"r1","op":"o1","server":"loki","headers":[["authorization","Bearer sekrit"]],"body":"e30="}}"#);
        assert_eq!(decode(&line).unwrap(), call);
        let d = format!("{call:?}");
        assert!(!d.contains("sekrit") && !d.contains("e30="), "{d}");
        let reply = McpReply::rpc("r1", br#"{"id":3}"#, dat_core::mcp::REFUSED, "no");
        assert_eq!(reply.status, 200);
        let body: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
        assert_eq!((body["id"].clone(), body["error"]["code"].clone()), (json!(3), json!(-32003)));
        assert_eq!(decode(&encode(&Msg::McpReply(reply.clone()))).unwrap(), Msg::McpReply(reply));
        assert_eq!(VERSION, 3);
    }

    #[test]
    fn messages_match_the_wire_format() {
        wire(&Msg::Hello { version: 1, client: "laptop".into() }, r#"{"op":"hello","version":1,"client":"laptop"}"#);
        wire(&Msg::Ok(json!({"version": 1, "worker": "desk"})), r#"{"ok":{"version":1,"worker":"desk"}}"#);
        wire(&Msg::Error("bad".into()), r#"{"error":"bad"}"#);
        wire(&Msg::Start { id: "a1".into(), op: "git".into(), args: json!({"wt": "/w"}) }, r#"{"start":{"id":"a1","op":"git","args":{"wt":"/w"}}}"#);
        wire(&Msg::Started { id: "a1".into(), status: "running".into(), seq: 0 }, r#"{"started":{"id":"a1","status":"running","seq":0}}"#);
        wire(&Msg::Follow { id: "a1".into(), from_seq: 3 }, r#"{"follow":{"id":"a1","from_seq":3}}"#);
        wire(&Msg::Event { id: "a1".into(), seq: 3, data: json!({"line": "x"}) }, r#"{"event":{"id":"a1","seq":3,"data":{"line":"x"}}}"#);
        wire(&Msg::Result { id: "a1".into(), ok: Some(json!({"v": 1})), err: None }, r#"{"result":{"id":"a1","ok":{"v":1}}}"#);
        wire(&Msg::Result { id: "a1".into(), ok: None, err: Some("boom".into()) }, r#"{"result":{"id":"a1","err":"boom"}}"#);
        wire(&Msg::Cancel { id: "a1".into() }, r#"{"cancel":{"id":"a1"}}"#);
        wire(&Msg::Ping(4), r#"{"ping":4}"#);
        wire(&Msg::Pong(4), r#"{"pong":4}"#);
        wire(&Msg::chunk("t", 0, b"hi"), r#"{"chunk":{"id":"t","seq":0,"b64":"aGk="}}"#);
        wire(&Msg::chunk_eof("t", 1), r#"{"chunk":{"id":"t","seq":1,"eof":true}}"#);
        wire(&Msg::Relay { id: "t".into(), git_protocol: "version=2".into() }, r#"{"relay":{"id":"t","git_protocol":"version=2"}}"#);
        wire(&Msg::Status(json!({"repos": []})), r#"{"status":{"repos":[]}}"#);
        wire(&Msg::Capacity(json!({"version": "0.1.0"})), r#"{"capacity":{"version":"0.1.0"}}"#);
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(decode("not json").is_err());
        assert!(decode(r#"{"bogus":1}"#).is_err());
        assert!(decode(r#"{"op":"hello"}"#).is_err(), "hello needs a version");
        assert!(decode(r#"{"op":"hello","version":4294967297}"#).is_err(), "a version past u32 does not wrap to 1");
    }

    #[test]
    fn chunks_carry_bytes_up_to_one_mebibyte() {
        let big: Vec<u8> = (0..CHUNK_MAX).map(|i| (i % 251) as u8).collect();
        let Msg::Chunk { b64, eof, .. } = decode(&encode(&Msg::chunk("t", 7, &big))).unwrap() else { panic!("not a chunk") };
        assert!(!eof);
        assert_eq!(unb64(&b64).unwrap(), big);
        use base64::Engine;
        let too_big = base64::engine::general_purpose::STANDARD.encode(vec![0u8; CHUNK_MAX + 1]);
        assert!(unb64(&too_big).is_err());
        let long = "A".repeat(CHUNK_MAX.div_ceil(3) * 4 + 4);
        assert!(unb64(&long).unwrap_err().to_string().contains("base64 bytes"), "refused before decoding");
    }

    #[tokio::test]
    async fn lines_over_the_cap_are_refused() {
        let mut r: &[u8] = b"abc\ndefgh\nij";
        assert_eq!(read_line_capped(&mut r, 4).await.unwrap(), Line::Text("abc".into()));
        assert_eq!(read_line_capped(&mut r, 4).await.unwrap(), Line::TooLong);
        let mut r: &[u8] = b"abcd\nij";
        assert_eq!(read_line_capped(&mut r, 4).await.unwrap(), Line::Text("abcd".into()), "exactly the cap is fine");
        assert_eq!(read_line_capped(&mut r, 4).await.unwrap(), Line::Text("ij".into()));
        assert_eq!(read_line_capped(&mut r, 4).await.unwrap(), Line::Eof);
        // Across buffer refills: a 1-byte BufReader still stops at the cap.
        let mut r = tokio::io::BufReader::with_capacity(1, &b"xxxxxxxxxx\n"[..]);
        assert_eq!(read_line_capped(&mut r, 4).await.unwrap(), Line::TooLong);
        assert!(LINE_MAX > 4 * CHUNK_MAX / 3 + 1024, "a full chunk fits");
    }

    #[test]
    fn seq_gate_drops_duplicates_and_refuses_gaps() {
        let mut g = SeqGate::new(0);
        assert!(g.accept(0).unwrap());
        assert!(!g.accept(0).unwrap(), "a replayed event is applied once");
        assert!(g.accept(2).is_err(), "a gap is a bug, not something to paper over");
        assert!(g.accept(1).unwrap());
        assert_eq!(g.next, 2);
    }

    #[test]
    fn blob_refs_check_their_fields() {
        let r = BlobRef::of("b1", b"hello");
        assert_eq!(r.sha256, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
        r.check().unwrap();
        assert!(BlobRef { size: BLOB_MAX + 1, ..r.clone() }.check().is_err(), "over 256 MiB");
        assert!(BlobRef { id: "../x".into(), ..r.clone() }.check().is_err(), "ids are plain names");
        assert!(BlobRef { sha256: "ABC".into(), ..r.clone() }.check().is_err(), "64 lowercase hex digits");
        let v = blob_result(&r);
        assert_eq!(as_blob_result(&v), Some(r));
        assert_eq!(as_blob_result(&json!({"$blob": 1, "other": 2})), None, "only the exact wrapper is a blob");
    }

    #[test]
    fn handshake_checks_the_version() {
        assert_eq!(check_hello_reply("desk", &Msg::Ok(json!({"version": VERSION, "worker": "desk-pc"}))).unwrap(), "desk-pc");
        let e = check_hello_reply("desk", &Msg::Ok(json!({"version": 99, "worker": "desk-pc"}))).unwrap_err();
        assert!(e.downcast_ref::<crate::worker::VersionMismatch>().is_some());
        assert!(e.to_string().starts_with("update dat on desk"), "{e}");
        assert!(check_hello_reply("desk", &Msg::Pong(1)).is_err());
    }
}
