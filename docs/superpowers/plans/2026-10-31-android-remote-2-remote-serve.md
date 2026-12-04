# Android remote, Plan 2: `dat remote serve`

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A long-running `dat remote serve` that paired phones reach over a Noise-encrypted WebSocket and use to call the allowlisted dat-api commands and receive `inbox-changed` events. It comes with QR pairing, a device list and revocation, and a client library the Android app (Plan 4) uses as is.

**Architecture:** A new crate `crates/remote` (`dat-remote`). Its always-compiled part is the protocol and the client: wire framing, messages, pairing codes, the Noise handshakes and transport, `Client` and the reconnecting `Remote`. That part has no dat-api, rusqlite or Tauri, so Android can build it. The `server` feature adds the pairing and device store, the command dispatch onto `dat_api::Host`, and the accept loop. The `dat remote …` CLI in `crates/dat` is a thin layer over the server. The server tests live in `crates/remote/tests/`, in their own binary (needed because `TestHost` serializes only its own users).

**Tech Stack:** Rust 2021, tokio, tokio-tungstenite (WebSocket), snow (Noise `IK` and `XXpsk3`, 25519/ChaChaPoly/BLAKE2s), base64, getrandom, serde_json, qrcode (terminal QR in the CLI).

**Spec:** `docs/superpowers/specs/2026-10-31-android-remote-design.md` (§3.2, §4, §8 phase 2).

## Global Constraints

- **No TLS.** Everything after the handshake is Noise transport frames. Noise patterns: `Noise_IK_25519_ChaChaPoly_BLAKE2s` for normal connections, and `Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s` with the one-time secret as the PSK for pairing.
- **One WebSocket binary message carries exactly one Noise message**, of at most 65535 bytes. A plaintext frame is at most 65519 bytes (65535 − 16 tag). The sender chunks bigger payloads.
- **The host serves only the allowlist** `REMOTE_COMMANDS`. Any other call gets `err: "not allowed remotely"`.
- **Calls are never replayed after a disconnect.** Pending calls fail with `err: "disconnected"`.
- **Bind addresses come from config.** `remote.listen` lives in `config/local/<profile>/profile.yaml` only, and the server never binds `0.0.0.0` unless it's listed. An empty list means the server starts but doesn't listen on the network.
- **Files under `data/remote/`:** `host.key` (mode 0600), `devices.json`, `pairing.json`, `remote.log`. Writes to these are atomic: write a temp file, then rename.
- **Pairing:** one pending pairing at a time, a 32-byte random secret, a 5-minute expiry, single use.
- **dat-remote's always-compiled part** must not depend on dat-api, rusqlite or tauri.
- **Wording:** user-visible strings follow the spec. These are exact: `not allowed remotely`, `disconnected`, `update the app`.
- **Style:** match the repo. Short doc comments, `anyhow` inside, `Result<_, String>` at the call boundary.
- **Commits:** conventional subjects (a hook enforces this). Write each message to a file and run `git commit -F`.
- **Verification:** `cargo test` (workspace) and `cargo clippy -p dat-remote --all-features -- -D warnings`.

## File structure

| File | Responsibility |
|---|---|
| `crates/remote/Cargo.toml` | crate `dat-remote`; feature `server` = dat-api and the server modules |
| `crates/remote/src/lib.rs` | module list; `REMOTE_COMMANDS`; `PROTOCOL_PATH = "/v1"` |
| `crates/remote/src/wire.rs` | `Frame` (JSON or terminal bytes), splitting a frame into plaintext parts, the `Reassembler` |
| `crates/remote/src/msg.rs` | `Msg`: call, ok, err, event, pair, paired |
| `crates/remote/src/pair.rs` | `PairCode` and the `dat-pair:v1:…` text form |
| `crates/remote/src/noise.rs` | `Keypair`, the `Link` trait, `Secure<L>`, `connect_ik`, `connect_pair`, `accept` |
| `crates/remote/src/ws.rs` | `WsLink` (tokio-tungstenite stream as a `Link`), `dial(addr)` |
| `crates/remote/src/client.rs` | `Client` (one connection: calls, events) and `pair()` |
| `crates/remote/src/remote.rs` | `Remote`: a reconnecting handle over `Client`, with `Status` |
| `crates/remote/src/server/mod.rs` | `Server::bind`, `run`, the per-connection loop, the poll loop (events and revocation) |
| `crates/remote/src/server/store.rs` | `devices.json` and `pairing.json` |
| `crates/remote/src/server/dispatch.rs` | `dispatch(host, call, args)`: the allowlist calling into dat-api |
| `crates/remote/tests/remote.rs` | end-to-end tests: pair, connect, call, events, revoke, reconnect |
| `crates/dat/src/remote_cli.rs` | `dat remote serve/pair/devices/devices rm`, the systemd unit, the QR code |
| `crates/dat/src/profile.rs` | `remote: Remote { listen, max_terminals }`, local layer only |

---

### Task 1: crate skeleton, wire framing, messages, pairing codes, spec touch-up

**Files:**
- Create: `crates/remote/Cargo.toml`, `crates/remote/src/{lib,wire,msg,pair}.rs`
- Modify: `Cargo.toml` (members and default-members gain `crates/remote`), the spec (§4.1, §4.3)

**Interfaces (produces):**

```rust
// lib.rs
pub const PROTOCOL_PATH: &str = "/v1";
/// Commands a paired phone may call; everything else is "not allowed remotely".
pub const REMOTE_COMMANDS: &[&str] = &["inbox", "answer", "issues", "creds", "issue_detail", "job", "review",
    "submit_review", "findings", "review_requests", "start_review", "stop_action", "packages", "app_packages",
    "cached", "log_ui_error"];

// wire.rs
pub const MAX_NOISE: usize = 65535;
pub const MAX_PLAIN: usize = MAX_NOISE - 16;
/// Largest JSON value the reassembler accepts (bigger: connection error).
pub const MAX_JSON: usize = 16 << 20;
#[derive(Debug, Clone, PartialEq)]
pub enum Frame { Json(serde_json::Value), Term { session: u32, data: Vec<u8> } }
pub fn encode(f: &Frame) -> Vec<Vec<u8>>;          // plaintext parts, each <= MAX_PLAIN
#[derive(Default)] pub struct Reassembler { /* JSON bytes so far */ }
impl Reassembler { pub fn push(&mut self, part: &[u8]) -> Result<Option<Frame>, String>; }

// msg.rs: untagged; the key set tells them apart
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Msg {
    Call { id: u64, call: String, #[serde(default)] args: Value },
    Ok { id: u64, ok: Value },
    Err { id: u64, err: String },
    Event { event: String, payload: Value },
    Pair { pair: PairRequest },
    Paired { paired: PairedReply },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct PairRequest { pub device_name: String }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct PairedReply { pub host_name: String }

// pair.rs
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairCode { pub addr: String, pub host_pubkey: String /* b64, 32 bytes */, pub secret: String /* b64, 32 bytes */, pub exp: i64 }
impl PairCode {
    pub fn encode(&self) -> String;                  // "dat-pair:v1:" + base64(json)
    pub fn decode(s: &str) -> Result<PairCode, String>;  // checks prefix, json, both keys 32 bytes
    pub fn host_key(&self) -> [u8; 32];
    pub fn secret_bytes(&self) -> [u8; 32];
}
```

**Wire envelope**, the first byte of every plaintext part:
- `0x00`: a JSON fragment, with more to follow;
- `0x01`: the last JSON fragment (it is valid to have only this one);
- `0x02`: terminal data, `[0x02][session u32 BE][bytes]`.

Each part is at most `MAX_PLAIN` bytes. Terminal data bigger than `MAX_PLAIN - 5` becomes several `0x02` parts.

- [ ] **Step 1: Manifest.** Create `crates/remote/Cargo.toml`:

```toml
[package]
name = "dat-remote"
version = "0.1.0"
edition = "2021"

[features]
# The host side: pairing store, dispatch onto dat-api, accept loop.
server = ["dep:dat-api"]

[dependencies]
anyhow = { workspace = true }
base64 = { workspace = true }
serde = { workspace = true }
serde_json = { workspace = true }
tokio = { workspace = true }
dat-api = { path = "../api", optional = true }

[dev-dependencies]
dat-api = { path = "../api", features = ["testing"] }
```

Add `"crates/remote"` to both `members` and `default-members` in the root `Cargo.toml`. Tasks 2–4 add more dependencies with `cargo add -p dat-remote …`. Use whatever versions resolve, and adapt the calls to the resolved API (snow's builder methods return `Result` in 0.10).

- [ ] **Step 2: Write the failing tests** in `wire.rs`, `msg.rs` and `pair.rs`:

```rust
// wire.rs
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
            if i + 1 < parts.len() { assert!(got.is_none() || matches!(f, Frame::Term { .. })) } else { out = got }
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
        let parts = encode(&Frame::Term { session: 7, data: b"hi".to_vec() });
        assert_eq!(parts, vec![vec![2, 0, 0, 0, 7, b'h', b'i']]);
        let mut r = Reassembler::default();
        assert_eq!(r.push(&parts[0]).unwrap(), Some(Frame::Term { session: 7, data: b"hi".to_vec() }));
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
            if r.push(&chunk).is_err() { failed = true; break; }
        }
        assert!(failed, "unbounded JSON must fail");
    }
}

// msg.rs
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_keep_their_shape() {
        for (m, j) in [
            (Msg::Call { id: 7, call: "inbox".into(), args: json!({}) }, json!({"id": 7, "call": "inbox", "args": {}})),
            (Msg::Ok { id: 7, ok: json!(null) }, json!({"id": 7, "ok": null})),
            (Msg::Err { id: 7, err: "nope".into() }, json!({"id": 7, "err": "nope"})),
            (Msg::Event { event: "inbox-changed".into(), payload: json!(2) }, json!({"event": "inbox-changed", "payload": 2})),
            (Msg::Pair { pair: PairRequest { device_name: "pixel".into() } }, json!({"pair": {"device_name": "pixel"}})),
            (Msg::Paired { paired: PairedReply { host_name: "desk".into() } }, json!({"paired": {"host_name": "desk"}})),
        ] {
            assert_eq!(serde_json::to_value(&m).unwrap(), j);
            assert_eq!(serde_json::from_value::<Msg>(j).unwrap(), m);
        }
        assert_eq!(serde_json::from_value::<Msg>(json!({"id": 1, "call": "x"})).unwrap(), Msg::Call { id: 1, call: "x".into(), args: json!(null) });
    }
}

// pair.rs
#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn codes_roundtrip_and_check_their_keys() {
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let c = PairCode { addr: "100.64.0.1:7777".into(), host_pubkey: b64(&[1; 32]), secret: b64(&[2; 32]), exp: 99 };
        let s = c.encode();
        assert!(s.starts_with("dat-pair:v1:"), "{s}");
        assert_eq!(PairCode::decode(&s).unwrap(), c);
        assert_eq!((c.host_key(), c.secret_bytes()), ([1; 32], [2; 32]));
        assert!(PairCode::decode("dat-pair:v2:xx").is_err());
        let short = PairCode { secret: b64(&[2; 5]), ..c };
        assert!(PairCode::decode(&short.encode()).is_err());
        assert!(PairCode::decode(&format!("  {s}\n")).is_ok(), "pasted text has whitespace");
    }
}
```

- [ ] **Step 3: Run them to verify they fail.** Run `cargo test -p dat-remote` and expect compile errors.

- [ ] **Step 4: Implement.**
  - **`encode`:**
    - `Json`: serialize with `serde_json::to_vec`. Split into chunks of at most `MAX_PLAIN - 1` bytes. Prefix every chunk with `0x00`, except the last, which gets `0x01`. Empty JSON can't happen.
    - `Term`: split `data` into chunks of at most `MAX_PLAIN - 5`, each `[0x02][session BE][chunk]`. Empty data gives one part with no bytes after the header.
  - **`Reassembler::push`:**
    - An empty part errors with `empty frame`.
    - `0x00` appends to the buffer; error `JSON frame too big` if the buffer would exceed `MAX_JSON`.
    - `0x01` appends, parses, clears the buffer and returns `Json`. A parse failure errors with `bad JSON frame: …`.
    - `0x02` needs at least 5 bytes, otherwise it errors with `short terminal frame`. It returns `Term` without touching the JSON buffer.
    - Any other kind errors with `unknown frame kind N`.
  - **`PairCode`:**
    - `encode` is `"dat-pair:v1:" + base64(STANDARD, json)`.
    - `decode` trims the input, strips the prefix (missing: `not a dat pairing code`), decodes the base64 and the JSON, and checks that both keys decode to 32 bytes (`bad pairing code`).
    - `host_key` and `secret_bytes` decode the base64 and panic only on a code that wasn't decoded first. They're used only after `decode`, so document that.
  - `lib.rs` lists `pub mod wire; pub mod msg; pub mod pair;` plus the two constants.

- [ ] **Step 5: Update the spec.** In §4.1 add the wire envelope (the three kinds above). In §4.3, change the terminal data row to `binary part 0x02 [session u32 BE][bytes]`. Replace the "stream chunk" row with "(not used in v1: no allowlisted command streams)". Add one line naming the crate: "Protocol and client: `crates/remote` (dat-remote); the server is its `server` feature."

- [ ] **Step 6: Run the tests to verify they pass.** Run `cargo test -p dat-remote` (6 passed) and `cargo clippy -p dat-remote -- -D warnings`.

- [ ] **Step 7: Commit:** `feat: dat-remote crate with wire framing, messages and pairing codes`.

---

### Task 2: Noise keys, handshakes and the secure transport

**Files:** Create `crates/remote/src/noise.rs`. Modify `lib.rs` and `Cargo.toml` (`cargo add -p dat-remote snow getrandom`).

**Interfaces:**

```rust
pub const IK: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
pub const XX_PSK: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";
/// First byte of the first handshake message: which handshake the client wants.
pub const MODE_DEVICE: u8 = b'I';
pub const MODE_PAIR: u8 = b'P';

#[derive(Clone)]
pub struct Keypair { pub private: Vec<u8>, pub public: Vec<u8> }
impl Keypair {
    pub fn generate() -> Keypair;
    /// JSON {"private","public"} (base64) at `path`, created 0600 if missing.
    pub fn load_or_create(path: &Path) -> anyhow::Result<Keypair>;
}
/// Short form of a public key for lists: first 8 bytes, hex, `ab12-cd34-…`.
pub fn fingerprint(public: &[u8]) -> String;
pub fn random32() -> [u8; 32];

/// A message pipe (one binary WebSocket message = one call).
pub trait Link: Send {
    fn send(&mut self, msg: Vec<u8>) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
    /// None: the peer closed.
    fn recv(&mut self) -> impl std::future::Future<Output = anyhow::Result<Option<Vec<u8>>>> + Send;
}

pub struct Secure<L: Link> { link: L, noise: snow::TransportState, re: crate::wire::Reassembler, remote: Vec<u8> }
impl<L: Link> Secure<L> {
    pub fn remote_key(&self) -> &[u8];
    pub async fn send(&mut self, f: &crate::wire::Frame) -> anyhow::Result<()>;
    /// Cancel-safe between parts: state lives in self. None: the peer closed.
    pub async fn recv(&mut self) -> anyhow::Result<Option<crate::wire::Frame>>;
}

pub async fn connect_ik<L: Link>(link: L, me: &Keypair, host: &[u8]) -> anyhow::Result<Secure<L>>;
/// Pairing handshake; fails unless the host's static key is the code's.
pub async fn connect_pair<L: Link>(link: L, me: &Keypair, code: &crate::pair::PairCode) -> anyhow::Result<Secure<L>>;

pub enum Accepted<L: Link> { Device(Secure<L>), Pairing(Secure<L>) }
/// Host side. `known` decides IK clients by their static key (checked before the host answers);
/// `psk` yields the pending pairing secret (None: no pairing open → refused).
pub async fn accept<L: Link>(link: L, me: &Keypair, known: impl Fn(&[u8]) -> bool, psk: impl FnOnce() -> Option<[u8; 32]>) -> anyhow::Result<Accepted<L>>;
```

**Handshake on the wire:**
- **IK (two messages):**
  - client → `[MODE_DEVICE] + msg1`;
  - host → `msg2`.
  The host reads msg1 and calls `get_remote_static()`. If `known` returns false, it bails with `unknown device` without sending anything (the caller closes).
- **XXpsk3 (three messages):**
  - client → `[MODE_PAIR] + msg1`;
  - host → `msg2`;
  - client → `msg3`.
  The host calls `psk()` before building its responder. If that returns `None`, it bails with `no pairing open`. The client checks that `get_remote_static()` equals `code.host_key()` after msg2. If they differ, it bails with `host key differs from the pairing code` before sending msg3.
- A link that closes mid-handshake gives `closed during handshake`.

`Secure::send` encrypts each `wire::encode` part into its own Noise message. `Secure::recv` decrypts one message, pushes it into the reassembler, and loops until there's a frame.

- [ ] **Step 1: Write the failing tests** in `noise.rs`, using an in-memory link:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Frame;
    use serde_json::json;
    use tokio::sync::mpsc;

    pub struct Mem { tx: mpsc::UnboundedSender<Vec<u8>>, rx: mpsc::UnboundedReceiver<Vec<u8>> }
    impl Link for Mem {
        async fn send(&mut self, m: Vec<u8>) -> anyhow::Result<()> { self.tx.send(m).map_err(|_| anyhow::anyhow!("closed")) }
        async fn recv(&mut self) -> anyhow::Result<Option<Vec<u8>>> { Ok(self.rx.recv().await) }
    }
    fn pipe() -> (Mem, Mem) {
        let (a, b) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
        (Mem { tx: a.0, rx: b.1 }, Mem { tx: b.0, rx: a.1 })
    }

    #[tokio::test]
    async fn a_known_device_gets_a_secure_channel_both_ways() {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let pk = phone.public.clone();
        let server = tokio::spawn({ let host = host.clone(); async move { accept(s, &host, |k| k == pk, || None).await } });
        let mut client = connect_ik(c, &phone, &host.public).await.unwrap();
        let Accepted::Device(mut srv) = server.await.unwrap().unwrap() else { panic!("not a device") };
        assert_eq!(srv.remote_key(), phone.public.as_slice());
        let big = Frame::Json(json!({"x": "y".repeat(150_000)}));
        client.send(&big).await.unwrap();
        assert_eq!(srv.recv().await.unwrap(), Some(big));
        srv.send(&Frame::Term { session: 3, data: b"ok".to_vec() }).await.unwrap();
        assert_eq!(client.recv().await.unwrap(), Some(Frame::Term { session: 3, data: b"ok".to_vec() }));
    }

    #[tokio::test]
    async fn an_unknown_device_is_refused() {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let server = tokio::spawn({ let host = host.clone(); async move { accept(s, &host, |_| false, || None).await.err().unwrap().to_string() } });
        let client = tokio::spawn(async move { connect_ik(c, &phone, &host.public).await.is_err() });
        assert_eq!(server.await.unwrap(), "unknown device");
        assert!(client.await.unwrap());
    }

    #[tokio::test]
    async fn pairing_needs_the_secret_and_the_right_host() {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let secret = random32();
        let code = crate::pair::PairCode { addr: "x".into(), host_pubkey: b64(&host.public), secret: b64(&secret), exp: 0 };
        // right secret
        let (c, s) = pipe();
        let srv = tokio::spawn({ let host = host.clone(); async move { accept(s, &host, |_| false, || Some(secret)).await } });
        let mut cl = connect_pair(c, &phone, &code).await.unwrap();
        let Accepted::Pairing(mut sv) = srv.await.unwrap().unwrap() else { panic!() };
        assert_eq!(sv.remote_key(), phone.public.as_slice());
        cl.send(&Frame::Json(json!(1))).await.unwrap();
        assert_eq!(sv.recv().await.unwrap(), Some(Frame::Json(json!(1))));
        // wrong secret: the host can't decrypt msg3
        let (c, s) = pipe();
        let srv = tokio::spawn({ let host = host.clone(); async move { accept(s, &host, |_| false, || Some([9; 32])).await.is_err() } });
        let _ = connect_pair(c, &phone, &code).await;
        assert!(srv.await.unwrap());
        // no pairing open
        let (c, s) = pipe();
        let srv = tokio::spawn({ let host = host.clone(); async move { accept(s, &host, |_| false, || None).await.err().unwrap().to_string() } });
        let _ = connect_pair(c, &phone, &code).await;
        assert_eq!(srv.await.unwrap(), "no pairing open");
        // a different host answering
        let other = Keypair::generate();
        let (c, s) = pipe();
        tokio::spawn(async move { let _ = accept(s, &other, |_| false, || Some(secret)).await; });
        assert_eq!(connect_pair(c, &phone, &code).await.err().unwrap().to_string(), "host key differs from the pairing code");
    }

    #[test]
    fn keys_persist_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("remote/host.key");
        let a = Keypair::load_or_create(&p).unwrap();
        let b = Keypair::load_or_create(&p).unwrap();
        assert_eq!((a.public.len(), a.public.clone()), (32, b.public));
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fingerprint(&[0xab; 32]), "abab-abab-abab-abab");
    }
}
```

Add `tempfile = { workspace = true }` to the dev-dependencies.

- [ ] **Step 2: Run them to verify they fail.** Run `cargo test -p dat-remote noise::` and expect compile errors.
- [ ] **Step 3: Implement it as specified above.**
  - `Keypair::generate` uses `snow::Builder::new(IK.parse()?).generate_keypair()`.
  - `load_or_create` creates the parent dir, writes with `OpenOptions` and `.mode(0o600)` through a temp file plus rename, and reads it back if the file already exists.
  - `random32` uses `getrandom` (`getrandom::fill` in 0.3, `getrandom::getrandom` in 0.2).
  - Map snow errors with `anyhow::anyhow!("{e}")`.
  - Handshake buffers are 65535 bytes.
- [ ] **Step 4: Run the tests to verify they pass.** Run `cargo test -p dat-remote` (10 passed) and clippy.
- [ ] **Step 5: Commit:** `feat: Noise IK and XXpsk3 handshakes over a message link`.

---

### Task 3: Host store and command dispatch

**Files:** Create `crates/remote/src/server/{mod,store,dispatch}.rs` (`mod.rs` holds only the module list in this task). Modify `lib.rs` (`#[cfg(feature = "server")] pub mod server;`).

**Interfaces:**

```rust
// store.rs: data/remote/ (`dir`)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device { pub name: String, pub pubkey: String /* b64 */, pub paired_at: i64, pub last_seen: Option<i64> }
pub fn devices(dir: &Path) -> anyhow::Result<Vec<Device>>;             // missing file: []
pub fn add_device(dir: &Path, name: &str, pubkey: &[u8], now: i64) -> anyhow::Result<Device>;
pub fn remove_device(dir: &Path, name: &str) -> anyhow::Result<bool>;
pub fn touch_device(dir: &Path, pubkey: &[u8], now: i64) -> anyhow::Result<()>;
/// New pending pairing (replaces any): writes pairing.json {secret, exp}, returns the code.
pub fn open_pairing(dir: &Path, addr: &str, host_pubkey: &[u8], now: i64, ttl_secs: i64) -> anyhow::Result<PairCode>;
/// The pending secret if there is one and it hasn't expired at `now`.
pub fn pending_secret(dir: &Path, now: i64) -> Option<[u8; 32]>;
pub fn close_pairing(dir: &Path);
pub const PAIRING_TTL: i64 = 300;

// dispatch.rs
/// One allowlisted call onto dat-api; sync dat-api methods run in spawn_blocking.
pub async fn dispatch(host: std::sync::Arc<dat_api::Host>, call: &str, args: serde_json::Value) -> Result<serde_json::Value, String>;
```

Store rules:
- A device name is 1–64 chars of `[A-Za-z0-9 ._-]`, otherwise `invalid device name`.
- Re-pairing an existing name replaces that entry and gets a new key.
- Adding a pubkey that's already present under another name replaces that entry too.
- `remove_device` returns `false` if the name is unknown.
- Every write goes to a temp file plus rename. Files are created mode 0600.

Dispatch argument rules: `arg::<T>(&args, "key")` deserializes `args[key]`, so a missing key reads as `null`, which is fine for `Option`. A wrong type gives an error `bad argument key: …`. The calls map onto the dat-api methods with the same names and argument names as the desktop wrappers:

| call | args | dat-api |
|---|---|---|
| inbox, issues, creds | none | sync |
| answer | id, text | sync, returns null |
| issue_detail | key | sync |
| job | id, from | sync |
| findings | key (optional) | sync |
| submit_review | key, verdict, summary, comments | sync, returns null |
| cached | name | sync (`None` → null) |
| log_ui_error | message | sync, returns null; the message gets the prefix `[remote] ` |
| review | key | async |
| review_requests, packages, app_packages | none | async |
| start_review | repo, id, package, subagents, claude, codex, instructions | async, returns null |
| stop_action | key | async, returns null |
| anything else | | `Err("not allowed remotely")` |

Every name in `REMOTE_COMMANDS` must have an arm. A test checks this.

- [ ] **Step 1: Write the failing tests.**

```rust
// store.rs
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_added_replaced_and_removed() {
        let d = tempfile::tempdir().unwrap();
        assert!(devices(d.path()).unwrap().is_empty());
        add_device(d.path(), "pixel", &[1; 32], 10).unwrap();
        add_device(d.path(), "tab", &[2; 32], 11).unwrap();
        add_device(d.path(), "pixel", &[3; 32], 12).unwrap();     // re-pair: new key
        add_device(d.path(), "pixel 2", &[2; 32], 13).unwrap();   // same key, new name
        let names: Vec<_> = devices(d.path()).unwrap().into_iter().map(|x| x.name).collect();
        assert_eq!(names, ["pixel", "pixel 2"]);
        touch_device(d.path(), &[3; 32], 20).unwrap();
        assert_eq!(devices(d.path()).unwrap()[0].last_seen, Some(20));
        assert!(remove_device(d.path(), "pixel").unwrap());
        assert!(!remove_device(d.path(), "pixel").unwrap());
        assert!(add_device(d.path(), "a/b", &[4; 32], 1).is_err());
        assert!(add_device(d.path(), "", &[4; 32], 1).is_err());
    }

    #[test]
    fn a_pairing_is_single_and_expires() {
        let d = tempfile::tempdir().unwrap();
        assert!(pending_secret(d.path(), 0).is_none());
        let a = open_pairing(d.path(), "h:1", &[7; 32], 100, PAIRING_TTL).unwrap();
        let b = open_pairing(d.path(), "h:1", &[7; 32], 100, PAIRING_TTL).unwrap();
        assert_ne!(a.secret, b.secret);
        assert_eq!(pending_secret(d.path(), 399), Some(b.secret_bytes()));
        assert_eq!(pending_secret(d.path(), 401), None);
        close_pairing(d.path());
        assert_eq!(pending_secret(d.path(), 100), None);
        assert_eq!((b.addr.as_str(), b.exp, b.host_key()), ("h:1", 400, [7; 32]));
    }
}

// dispatch.rs
#[cfg(test)]
mod tests {
    use super::*;
    use dat_api::testing::TestHost;
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn allowlisted_calls_reach_dat_api() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
        let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
        assert_eq!(dispatch(host.clone(), "inbox", json!({})).await.unwrap()[0]["id"], "q1");
        assert_eq!(dispatch(host.clone(), "answer", json!({"id": "q1", "text": "yes"})).await.unwrap(), json!(null));
        assert_eq!(dispatch(host.clone(), "answer", json!({"id": "q1", "text": "again"})).await.unwrap_err(), "q1 is no longer open");
        assert!(dispatch(host.clone(), "answer", json!({"id": 5})).await.unwrap_err().starts_with("bad argument id"));
        assert_eq!(dispatch(host.clone(), "findings", json!({})).await.unwrap(), json!([]));
        assert_eq!(dispatch(host.clone(), "cached", json!({"name": "tickets"})).await.unwrap(), json!(null));
        t.fake_dat(r#"shift 2; [ "$*" = "stop -- T-1" ] || { echo "Error: got $*" >&2; exit 1; }"#);
        assert_eq!(dispatch(host.clone(), "stop_action", json!({"key": "T-1"})).await.unwrap(), json!(null));
        for denied in ["settings_action", "worker_setup", "chat", "start_ticket", "open_config", "nope"] {
            assert_eq!(dispatch(host.clone(), denied, json!({})).await.unwrap_err(), "not allowed remotely", "{denied}");
        }
    }

    #[tokio::test]
    async fn every_remote_command_has_an_arm() {
        let t = TestHost::new();
        let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
        t.fake_dat("echo '{}'");
        for c in crate::REMOTE_COMMANDS {
            let r = dispatch(host.clone(), c, json!({})).await;
            assert_ne!(r.as_ref().err().map(String::as_str), Some("not allowed remotely"), "{c}");
        }
    }
}
```

Add `tempfile` to the dev-dependencies if Task 2 didn't already.

- [ ] **Step 2: Run them to verify they fail.** Run `cargo test -p dat-remote --features server` and expect compile errors.
- [ ] **Step 3: Implement `store.rs` and `dispatch.rs`** following the rules and the table above.
  - `dispatch` clones the `Arc<Host>` into `tokio::task::spawn_blocking` for the sync calls, and maps a `JoinError` to `String`.
  - Results go through `serde_json::to_value(..).map_err(|e| e.to_string())`.
  - `log_ui_error` with an empty message still logs, matching dat-api.
- [ ] **Step 4: Run the tests to verify they pass.** Run `cargo test -p dat-remote --features server` (14 passed) and `cargo clippy -p dat-remote --all-features -- -D warnings`.
- [ ] **Step 5: Commit:** `feat: remote device store and allowlisted dispatch onto dat-api`.

---

### Task 4: WebSocket link, server loop, client, end-to-end tests

**Files:**
- Create `crates/remote/src/{ws,client}.rs` and `crates/remote/tests/remote.rs`.
- Fill in `server/mod.rs`.
- Run `cargo add -p dat-remote tokio-tungstenite futures-util`.

**Interfaces:**

```rust
// ws.rs
pub struct WsLink<S> { inner: tokio_tungstenite::WebSocketStream<S> }
impl<S: AsyncRead + AsyncWrite + Unpin + Send> Link for WsLink<S> { … }  // Binary only; Ping/Pong ignored; Close → None
/// ws://<addr>/v1 as a client.
pub async fn dial(addr: &str) -> anyhow::Result<WsLink<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>>;
// max message size for both sides: MAX_NOISE + 1 (the mode byte)

// client.rs
pub struct Client { /* tx to the connection task, pending map, events broadcast, closed watch */ }
impl Client {
    pub async fn connect(addr: &str, me: &Keypair, host: &[u8]) -> anyhow::Result<Client>;
    pub async fn call(&self, call: &str, args: Value) -> Result<Value, String>;   // "disconnected" if the link drops
    pub fn events(&self) -> tokio::sync::broadcast::Receiver<(String, Value)>;
    pub async fn closed(&self);                                                  // resolves when the link is gone
}
/// Pair with the host in `code`; returns the host's name. The connection closes afterwards.
pub async fn pair(code: &PairCode, me: &Keypair, device_name: &str) -> anyhow::Result<String>;

// server/mod.rs
pub struct Server { /* listeners, state */ }
impl Server {
    /// Binds every address in `listen` (an empty list binds nothing). Loads or creates data/remote/host.key.
    pub async fn bind(host: Arc<dat_api::Host>, listen: &[String]) -> anyhow::Result<Server>;
    pub fn local_addrs(&self) -> Vec<std::net::SocketAddr>;
    pub fn public_key(&self) -> Vec<u8>;
    /// Inbox poll + device-list refresh period (default 3 s; tests use less).
    pub fn poll_every(self, d: Duration) -> Server;
    pub async fn run(self) -> anyhow::Result<()>;
}
pub fn remote_dir(root: &Path) -> PathBuf;    // root/data/remote
pub fn host_name() -> String;                 // /proc/sys/kernel/hostname, trimmed, else "dat host"
```

Server behaviour:
- **Binding:** each address goes through `tokio::net::TcpSocket` with `set_reuseaddr(true)`, then `bind` and `listen(128)`. That way a restarted server can take the same port back while old connections sit in TIME_WAIT. Task 5's test relies on this.
- **Accepting:** `tokio_tungstenite::accept_hdr_async` with a callback that refuses any path other than `PROTOCOL_PATH`. The refusal is an HTTP 426 whose body is `update the app`.
- **Per connection:** a spawned task runs `noise::accept` with `known` set to "the key is in the current allowed set" and `psk` set to `store::pending_secret(dir, now)`.
- **`Accepted::Pairing`:**
  - Read one frame, which must be `Msg::Pair`. Call `store::add_device(dir, device_name, remote_key, now)` and `store::close_pairing(dir)`.
  - Reply `Msg::Paired { host_name }`, refresh the allowed set right away, and close.
  - Any other first frame: close.
- **`Accepted::Device`:**
  - `touch_device`, then loop with `tokio::select!` over three things:
    1. `secure.recv()`: a `Msg::Call` spawns `dispatch` and sends `Ok` or `Err` back through an mpsc queue the loop drains. Other messages are ignored, and an unparseable frame closes the connection.
    2. The events broadcast: send `Msg::Event`.
    3. The allowed-set watch: if this key is no longer in the set, close.
  - Calls may finish out of order.
- **Poll loop (one task):** every `poll_every`:
  1. Run `dat_api::InboxWatch::poll(&host)`. If `changed`, broadcast `("inbox-changed", json!(open.len()))`.
  2. Reload `devices.json` into the allowed set (`watch::Sender::send_if_modified`).
  Errors are written to `data/remote/remote.log` with a timestamp, and the loop keeps going.
- **Log lines** (one line each in `remote.log`): accept failures (`refused <peer>: <reason>`), pairings (`paired <name> <fingerprint>`) and revocation closes.

Client behaviour:
- `connect` dials and runs `connect_ik`, then spawns the connection task.
- `call` takes a fresh id from an `AtomicU64`, registers a `oneshot`, and sends `Msg::Call`.
- When the task ends (peer closed or error), every pending oneshot gets `Err("disconnected")`, and later calls return `Err("disconnected")` straight away.
- Events go to a `broadcast` channel of capacity 64.

- [ ] **Step 1: Write the failing end-to-end tests** in `crates/remote/tests/remote.rs`. This needs `[[test]] name = "remote" required-features = ["server"]` in the manifest.

```rust
use dat_api::testing::TestHost;
use dat_remote::{client::{pair, Client}, noise::Keypair, server::{remote_dir, store, Server}};
use serde_json::json;
use std::{sync::Arc, time::Duration};

async fn start(t: &TestHost) -> (String, Vec<u8>) {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
    let s = Server::bind(host, &["127.0.0.1:0".to_string()]).await.unwrap().poll_every(Duration::from_millis(100));
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());
    (addr, key)
}

fn code(t: &TestHost, addr: &str, key: &[u8]) -> dat_remote::pair::PairCode {
    store::open_pairing(&remote_dir(&t.host.root), addr, key, dat_api::now(), store::PAIRING_TTL).unwrap()
}

#[tokio::test]
async fn a_paired_phone_calls_the_host_and_hears_the_inbox() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    assert!(Client::connect(&addr, &phone, &key).await.is_err(), "unpaired phones are refused");
    let c = code(&t, &addr, &key);
    assert_eq!(pair(&c, &phone, "pixel").await.unwrap(), dat_remote::server::host_name());
    assert!(pair(&c, &Keypair::generate(), "again").await.is_err(), "a code works once");
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let mut events = cl.events();
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
    assert_eq!(cl.call("settings", json!({})).await.unwrap_err(), "not allowed remotely");
    t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'NEEDS_INFO', 1, 1, '{}');
             INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
    let (name, payload) = loop {
        let e = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
        if e.1 == json!(1) { break e; }
    };
    assert_eq!((name.as_str(), payload), ("inbox-changed", json!(1)));
    assert_eq!(cl.call("answer", json!({"id": "q1", "text": "go"})).await.unwrap(), json!(null));
    let dev = &store::devices(&remote_dir(&t.host.root)).unwrap()[0];
    assert_eq!(dev.name, "pixel");
    assert!(dev.last_seen.is_some());
}

#[tokio::test]
async fn revoking_a_phone_cuts_it_off() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    assert!(store::remove_device(&remote_dir(&t.host.root), "pixel").unwrap());
    tokio::time::timeout(Duration::from_secs(5), cl.closed()).await.expect("closed after revoke");
    assert_eq!(cl.call("inbox", json!({})).await.unwrap_err(), "disconnected");
    assert!(Client::connect(&addr, &phone, &key).await.is_err());
}

#[tokio::test]
async fn an_expired_code_and_a_wrong_path_are_refused() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let c = store::open_pairing(&remote_dir(&t.host.root), &addr, &key, dat_api::now() - 1000, store::PAIRING_TTL).unwrap();
    assert!(pair(&c, &Keypair::generate(), "late").await.is_err());
    let r = tokio_tungstenite::connect_async(format!("ws://{addr}/v2")).await;
    assert!(r.is_err());
}
```

Add `tokio-tungstenite` to the dev-dependencies too. Because the integration test is its own binary, `TestHost`'s serial lock covers every test in it.

- [ ] **Step 2: Run them to verify they fail.** Run `cargo test -p dat-remote --features server --test remote` and expect compile errors.
- [ ] **Step 3: Implement `ws.rs`, `client.rs` and `server/mod.rs`** as specified.
- [ ] **Step 4: Run the tests to verify they pass.** Run `cargo test -p dat-remote --all-features` and then loop the `remote` test 10 times. All must pass, with no `sleep`-based flakiness other than the bounded timeouts above. Then run clippy.
- [ ] **Step 5: Commit:** `feat: dat remote server and client over Noise WebSockets`.

---

### Task 5: Reconnecting `Remote` handle

**Files:** Create `crates/remote/src/remote.rs` and add a test in `crates/remote/tests/remote.rs`.

**Interfaces:**

```rust
#[derive(Debug, Clone, PartialEq)]
pub enum Status { Connecting, Connected, Reconnecting { attempt: u32 }, Refused(String) }
pub struct Remote { /* current Client behind a Mutex<Option<Arc<Client>>>, status watch, events broadcast */ }
impl Remote {
    /// Keeps a connection to the host: backoff 1 s, doubling, max 30 s. A handshake refusal
    /// (unknown device) is `Refused` and keeps retrying at the max interval.
    pub fn start(addr: String, me: Keypair, host: Vec<u8>) -> Remote;
    /// Forwards to the current connection; "disconnected" when there is none. Never queued or replayed.
    pub async fn call(&self, call: &str, args: Value) -> Result<Value, String>;
    /// Events from whichever connection is current.
    pub fn events(&self) -> tokio::sync::broadcast::Receiver<(String, Value)>;
    pub fn status(&self) -> tokio::sync::watch::Receiver<Status>;
    /// Reconnect now instead of waiting out the backoff (app resumed, network changed).
    pub fn kick(&self);
    pub fn stop(&self);
}
```

- [ ] **Step 1: Write the failing test**, which reconnects after the server restarts on the same port:

```rust
#[tokio::test]
async fn remote_comes_back_after_the_host_restarts() {
    let t = TestHost::new();
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
    let s = Server::bind(host.clone(), &["127.0.0.1:0".to_string()]).await.unwrap();
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    let phone = Keypair::generate();
    let run = tokio::spawn(s.run());
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let r = dat_remote::remote::Remote::start(addr.clone(), phone, key);
    let mut st = r.status();
    tokio::time::timeout(Duration::from_secs(5), st.wait_for(|s| *s == dat_remote::remote::Status::Connected)).await.unwrap().unwrap();
    assert_eq!(r.call("inbox", json!({})).await.unwrap(), json!([]));
    run.abort();
    let _ = run.await;
    tokio::time::timeout(Duration::from_secs(5), st.wait_for(|s| *s != dat_remote::remote::Status::Connected)).await.unwrap().unwrap();
    assert_eq!(r.call("inbox", json!({})).await.unwrap_err(), "disconnected");
    let s = Server::bind(host, &[addr.clone()]).await.unwrap();
    tokio::spawn(s.run());
    r.kick();
    tokio::time::timeout(Duration::from_secs(10), st.wait_for(|s| *s == dat_remote::remote::Status::Connected)).await.unwrap().unwrap();
    assert_eq!(r.call("inbox", json!({})).await.unwrap(), json!([]));
    r.stop();
}
```

Aborting `run` must also drop the open connections. `Server::run` keeps its per-connection tasks in a `JoinSet` that it owns, so dropping `run` cancels them. Implement it that way.

- [ ] **Step 2: Run it to verify it fails.**
- [ ] **Step 3: Implement it.**
  - One supervisor task loops: connect, set `Connected`, then `select!` on `client.closed()` or stop. After that it sets `Reconnecting { attempt }`, then `select!`s the backoff sleep against a `Notify` for `kick`.
  - A connect error whose message is `unknown device`, or a closed-during-handshake right after a TCP connect, is `Refused(msg)`. Use the error text, and don't add new error types.
  - Events from each new `Client` are forwarded into the `Remote`'s own broadcast.
- [ ] **Step 4: Run the tests to verify they pass.** Loop the whole `remote` test binary 10 times, then run clippy.
- [ ] **Step 5: Commit:** `feat: reconnecting Remote handle for clients`.

---

### Task 6: `dat remote` CLI, profile config, systemd unit

**Files:** Create `crates/dat/src/remote_cli.rs`. Modify:
- `crates/dat/src/main.rs`: `mod remote_cli;`, and a `Remote { #[command(subcommand)] action: RemoteCmd }` arm;
- `crates/dat/src/profile.rs`: `remote` and the local-only check;
- `crates/dat/Cargo.toml`: `dat-remote = { path = "../remote", features = ["server"] }`, `dat-api = { path = "../api" }`, and `cargo add -p dat qrcode --no-default-features`.

**Interfaces:**

```rust
// profile.rs
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Remote { pub listen: Vec<String>, pub max_terminals: usize }
impl Default for Remote { fn default() -> Self { Remote { listen: vec![], max_terminals: 8 } } }
// Profile gains: #[serde(default)] pub remote: Remote,
// load(): like `workers`, `remote` in profiles/default or profiles/<name> is an error:
//   "{file}: remote belongs in config/local/{name}/profile.yaml"

// main.rs
#[derive(Subcommand)]
enum RemoteCmd {
    /// Serve paired phones (Android app) on profile `remote.listen`.
    Serve { #[arg(long)] systemd: bool },
    /// Open a 5-minute pairing and print its QR code and text.
    Pair { #[arg(long)] addr: Option<String>, #[arg(long)] json: bool },
    /// Paired phones; `rm <name>` revokes one.
    Devices { #[command(subcommand)] action: Option<DevicesCmd>, #[arg(long)] json: bool },
}
#[derive(Subcommand)] enum DevicesCmd { Rm { name: String } }

// remote_cli.rs
pub async fn serve(root: &Path, listen: &[String]) -> anyhow::Result<()>;   // Host::with_bin(root, current_exe)
pub fn systemd_unit(dat: &str, root: &str) -> String;
pub fn install_unit(dat: &Path, root: &Path) -> anyhow::Result<()>;          // ~/.config/systemd/user/dat-remote.service + enable --now
pub fn pair(root: &Path, listen: &[String], addr: Option<String>, json: bool) -> anyhow::Result<()>;
pub fn devices(root: &Path, rm: Option<&str>, json: bool) -> anyhow::Result<()>;
pub fn qr_text(s: &str) -> String;                                            // unicode half-block QR
```

Behaviour:
- **`serve`** runs `Server::bind(...).run()` with `profile.remote.listen`. It prints `serving <addr> …` for each bound address, or `no remote.listen configured: only paired-device management works` when the list is empty, and then still runs, so the local socket of Plan 3 can come later.
- **`serve --systemd`** writes the unit and enables it, then returns without serving.
  - The unit text is `[Unit]\nDescription=dat remote server for {root}\n\n[Service]\nExecStart={dat} --root {root} remote serve\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n`.
  - Install it like the worker's `systemd_script`: refuse a different existing unit, use `systemctl --user daemon-reload` and `enable --now dat-remote.service`.
  - Paths with whitespace or `%` fail with a clear message.
- **`pair`:**
  - The address is `--addr`, else the first `remote.listen` entry. If that entry's host is `0.0.0.0` or `[::]`, or there's no entry at all, it fails with `pass --addr <ip:port the phone can reach>`.
  - It loads or creates the host key in `remote_dir(root)/host.key`, then runs `store::open_pairing`.
  - It prints `qr_text(code.encode())`, a blank line, the `dat-pair:…` text and `valid for 5 minutes`.
  - `--json` prints `{"code": "<text>", "exp": …}` instead. The desktop's Settings → Remote uses that (Plan 3).
- **`devices`** prints `name  fingerprint  paired_at  last_seen` (local time), or JSON. `devices rm <name>` prints `revoked <name>`, or fails with `no paired device <name>`.
- **Dispatch in `main.rs`:** `Cmd::Remote` runs after the bundle check and before `db::open`. It loads the profile with `profile::load(&root, &profile::active_name(&root))`.

- [ ] **Step 1: Write the failing tests** in `remote_cli.rs` and `profile.rs`:

```rust
// remote_cli.rs
#[test]
fn the_unit_runs_remote_serve_for_this_root() {
    let u = systemd_unit("/usr/bin/dat", "/home/u/dat");
    assert!(u.contains("ExecStart=/usr/bin/dat --root /home/u/dat remote serve\n"), "{u}");
    assert!(u.contains("WantedBy=default.target"));
}

#[test]
fn pairing_needs_a_reachable_address() {
    let d = tempfile::tempdir().unwrap();
    assert!(pair(d.path(), &[], None, true).unwrap_err().to_string().contains("pass --addr"));
    assert!(pair(d.path(), &["0.0.0.0:7777".into()], None, true).unwrap_err().to_string().contains("pass --addr"));
    pair(d.path(), &["100.64.0.2:7777".into()], None, true).unwrap();
    assert!(dat_remote::server::store::pending_secret(&d.path().join("data/remote"), dat_api::now()).is_some());
}

#[test]
fn the_qr_code_is_printable() {
    let q = qr_text("dat-pair:v1:abc");
    assert!(q.lines().count() > 10 && q.contains('█'), "{q}");
}

// profile.rs (next to the workers test)
#[test]
fn remote_settings_are_personal() { /* a profiles/default/profile.yaml with `remote: {listen: [x]}` → load() errors with "remote belongs in config/local/"; in config/local it loads with listen == ["x"] and max_terminals == 8 */ }
```

Write `remote_settings_are_personal` in the same way as the existing test that checks workers are local-only in `profile.rs`. Find it with `grep -n "workers belong" crates/dat/src/profile.rs`, and copy its temp-bundle setup.

- [ ] **Step 2: Run them to verify they fail.**
- [ ] **Step 3: Implement it.** Use the `qrcode` crate: `QrCode::new(s)?.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build()`.
- [ ] **Step 4: Verify.**
  - Run `cargo test` (workspace) and clippy for `dat` and `dat-remote`.
  - Manual check against a temp root (not the user's live root):
    1. `cargo run -p dat -- --root <tmp copy of a bundle> remote pair --addr 127.0.0.1:7777` prints a QR code.
    2. `remote devices` prints an empty list.
- [ ] **Step 5: Update the docs.** Add a short "Remote (phone) access" section to `docs/MANUAL.md` covering:
  - `remote.listen` in config/local;
  - `dat remote serve [--systemd]`;
  - `dat remote pair`;
  - `dat remote devices [rm]`;
  - the warning that a paired phone gets a shell in Plan 3, so revoke a lost phone.
- [ ] **Step 6: Commit:** `feat: dat remote serve, pair and devices commands`.

---

## Self-review notes

- **Spec coverage:**
  - §3.2: server, config, files, systemd (Tasks 3, 4, 6).
  - §4.1: handshakes (Task 2).
  - §4.2: pairing (Tasks 3, 4, 6).
  - §4.3: messages, allowlist, disconnect semantics, version path (Tasks 1, 3, 4).
  - §4.4: the relay is out of scope.
  - Reconnect (spec §3.3) is Task 5, as the phone's library.
  - Terminals are Plan 3. The binary frames already exist, and the dispatch gains `term_*` there.
- **Carry-overs from Plan 1:**
  - Fake-`dat` tests sit in their own integration binary.
  - `Host` is shared as `Arc` and built with `with_bin`.
  - The poll's DB work already runs in `spawn_blocking` (6eb8dad).
  - `CHAT`/`RUNNING`/`SETTINGS_WRITE` stay out of scope, because `chat`, `worker_setup` and `settings_action` aren't on the allowlist.
- **Test counts:** dat-remote unit tests 6 (Task 1) → 10 (Task 2) → 14 (Task 3, server feature). Integration tests: 3 (Task 4) → 4 (Task 5).
