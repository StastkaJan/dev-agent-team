//! Noise keys, the two handshakes and the encrypted frame transport.
use crate::pair::{key32, PairCode};
use crate::wire::{self, Frame, Reassembler, MAX_NOISE};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use std::path::Path;
use tokio::io::{AsyncRead, AsyncWrite};

pub const IK: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
pub const XX_PSK: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";
/// First byte of the first handshake message: which handshake the client wants.
pub const MODE_DEVICE: u8 = b'I';
pub const MODE_PAIR: u8 = b'P';

/// When an IK handshake was made, TAI64N style: unix seconds (u64 BE) then nanos (u32 BE).
/// Byte order is time order, so the host can refuse a replayed first message.
pub type Stamp = [u8; 12];

/// Now as a `Stamp`.
pub fn stamp_now() -> Stamp {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let mut s = [0u8; 12];
    s[..8].copy_from_slice(&d.as_secs().to_be_bytes());
    s[8..].copy_from_slice(&d.subsec_nanos().to_be_bytes());
    s
}

/// A static X25519 keypair. Debug never prints the private half.
#[derive(Clone)]
pub struct Keypair {
    pub private: Vec<u8>,
    pub public: Vec<u8>,
}

impl std::fmt::Debug for Keypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Keypair({})", fingerprint(&self.public))
    }
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

impl Keypair {
    pub fn generate() -> Keypair {
        let kp = snow::Builder::new(IK.parse().expect("static pattern"))
            .generate_keypair()
            .expect("keypair generation");
        Keypair {
            private: kp.private,
            public: kp.public,
        }
    }

    /// JSON {"private","public"} (base64) at `path`, created 0600 if missing.
    /// Race-free: the first writer wins and every caller returns the key on disk.
    pub fn load_or_create(path: &Path) -> Result<Keypair> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if !path.exists() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let kp = Keypair::generate();
            let body = serde_json::json!({"private": b64().encode(&kp.private), "public": b64().encode(&kp.public)});
            let tmp = path.with_extension(format!(
                "key.{}.{}.tmp",
                std::process::id(),
                hex(&random32()[..8])
            ));
            let written = (|| -> Result<()> {
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp)?;
                f.write_all(body.to_string().as_bytes())?;
                f.sync_all()?;
                Ok(())
            })();
            let linked = written.and_then(|_| match std::fs::hard_link(&tmp, path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                // Android's SELinux policy denies apps `link`. An app is the only writer
                // of its own data dir, so a rename that skips an existing key suffices.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    if path.exists() {
                        Ok(())
                    } else {
                        std::fs::rename(&tmp, path).map_err(Into::into)
                    }
                }
                Err(e) => Err(e.into()),
            });
            let _ = std::fs::remove_file(&tmp);
            linked?;
        }
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let get = |k: &str| -> Result<Vec<u8>> {
            Ok(b64().decode(
                v[k].as_str()
                    .ok_or_else(|| anyhow!("host key file lacks {k}"))?,
            )?)
        };
        let kp = Keypair {
            private: get("private")?,
            public: get("public")?,
        };
        if kp.private.len() != 32 || kp.public.len() != 32 {
            bail!("host key file is malformed");
        }
        if derive_public(&kp.private)? != kp.public {
            bail!("host.key is inconsistent");
        }
        Ok(kp)
    }
}

fn derive_public(private: &[u8]) -> Result<Vec<u8>> {
    use snow::params::DHChoice;
    use snow::resolvers::{CryptoResolver, DefaultResolver};
    let mut dh = DefaultResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or_else(|| anyhow!("no x25519"))?;
    dh.set(private);
    Ok(dh.pubkey().to_vec())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Short form of a public key for lists: first 8 bytes, hex, `ab12-cd34-…`.
pub fn fingerprint(public: &[u8]) -> String {
    public
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .chunks(2)
        .map(|c| c.concat())
        .collect::<Vec<_>>()
        .join("-")
}

pub fn random32() -> [u8; 32] {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("os randomness");
    b
}

/// A message pipe (one binary WebSocket message = one call).
pub trait Link: Send {
    fn send(&mut self, msg: Vec<u8>) -> impl std::future::Future<Output = Result<()>> + Send;
    /// None: the peer closed.
    fn recv(&mut self) -> impl std::future::Future<Output = Result<Option<Vec<u8>>>> + Send;
    /// Best effort: tell the peer why it is being turned away before the link is dropped.
    fn refuse(&mut self, _reason: &str) -> impl std::future::Future<Output = ()> + Send {
        async {}
    }
    /// When the peer was last heard (data, ping or pong); None: the link can't tell.
    fn last_heard(&self) -> Option<std::time::Instant> {
        None
    }
    /// A transport keepalive the peer answers; a no-op where there is none.
    fn ping(&mut self) -> impl std::future::Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
}

/// An encrypted, framed channel over a `Link`.
pub struct Secure<L: Link> {
    link: L,
    noise: snow::TransportState,
    re: Reassembler,
    remote: Vec<u8>,
    dead: bool,
    /// When a message from the peer last decrypted: the only liveness a relay can't fake.
    heard: std::time::Instant,
}

impl<L: Link> Secure<L> {
    fn new(link: L, noise: snow::HandshakeState) -> Result<Secure<L>> {
        let remote = noise
            .get_remote_static()
            .ok_or_else(|| anyhow!("peer sent no static key"))?
            .to_vec();
        let noise = noise.into_transport_mode().map_err(se)?;
        Ok(Secure {
            link,
            noise,
            re: Reassembler::default(),
            remote,
            dead: false,
            heard: std::time::Instant::now(),
        })
    }

    /// The peer's static public key.
    pub fn remote_key(&self) -> &[u8] {
        &self.remote
    }

    /// When a message from the peer last decrypted (or the channel opened).
    pub fn last_decrypted(&self) -> std::time::Instant {
        self.heard
    }

    /// The link underneath, for transport-level keepalive.
    pub fn link(&self) -> &L {
        &self.link
    }

    pub fn link_mut(&mut self) -> &mut L {
        &mut self.link
    }

    /// Not cancel-safe: don't put it in a `select!` arm.
    pub async fn send(&mut self, f: &Frame) -> Result<()> {
        if self.dead {
            bail!(DEAD);
        }
        for part in wire::encode(f) {
            let mut out = vec![0u8; MAX_NOISE];
            let n = self.noise.write_message(&part, &mut out).map_err(se)?;
            out.truncate(n);
            self.link.send(out).await?;
        }
        Ok(())
    }

    /// Cancel-safe between parts: state lives in self. None: the peer closed.
    /// Any error is fatal: later calls fail too.
    pub async fn recv(&mut self) -> Result<Option<Frame>> {
        if self.dead {
            bail!(DEAD);
        }
        let r = self.recv_inner().await;
        if r.is_err() {
            self.dead = true;
            self.re = Reassembler::default();
        }
        r
    }

    async fn recv_inner(&mut self) -> Result<Option<Frame>> {
        loop {
            let Some(msg) = self.link.recv().await? else {
                return Ok(None);
            };
            let mut out = vec![0u8; MAX_NOISE];
            let n = self.noise.read_message(&msg, &mut out).map_err(se)?;
            self.heard = std::time::Instant::now();
            if let Some(f) = self.re.push(&out[..n]).map_err(|e| anyhow!("{e}"))? {
                return Ok(Some(f));
            }
        }
    }
}

const DEAD: &str = "secure channel is closed after an error";

impl<L: Link> Secure<L> {
    /// Refuse JSON messages over `cap` bytes from now on (the worker layer's 64 KiB). Call it
    /// before the first `recv`.
    pub fn cap_json(&mut self, cap: usize) {
        self.re = Reassembler::with_json_cap(cap);
    }
}

/// The peer isn't the key this side pinned: msg2 didn't decrypt, or a pairing's key differs.
#[derive(Debug)]
pub struct KeyMismatch(pub &'static str);

impl std::fmt::Display for KeyMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for KeyMismatch {}

type SharedNoise = std::sync::Arc<std::sync::Mutex<snow::TransportState>>;

/// The sending half of a split `Secure` over a WebSocket.
pub struct SecureTx<S> {
    noise: SharedNoise,
    sink: crate::ws::WsSink<S>,
}

/// The receiving half of a split `Secure` over a WebSocket.
pub struct SecureRx<S> {
    noise: SharedNoise,
    stream: crate::ws::WsStream<S>,
    re: Reassembler,
    heard: std::time::Instant,
    dead: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Secure<crate::ws::WsLink<S>> {
    /// Two halves that never wait on each other: the Noise state sits behind a mutex held
    /// only while one message is encrypted or decrypted (each direction has its own nonce
    /// inside `TransportState`), and the WebSocket is split into its sink and stream.
    pub fn split(self) -> (SecureTx<S>, SecureRx<S>) {
        let noise: SharedNoise = std::sync::Arc::new(std::sync::Mutex::new(self.noise));
        let (sink, stream) = self.link.split();
        (
            SecureTx {
                noise: noise.clone(),
                sink,
            },
            SecureRx {
                noise,
                stream,
                re: self.re,
                heard: self.heard,
                dead: self.dead,
            },
        )
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> SecureTx<S> {
    /// Not cancel-safe, as `Secure::send`.
    pub async fn send(&mut self, f: &Frame) -> Result<()> {
        for part in wire::encode(f) {
            let mut out = vec![0u8; MAX_NOISE];
            let n = {
                let mut noise = self.noise.lock().unwrap_or_else(|e| e.into_inner());
                noise.write_message(&part, &mut out).map_err(se)?
            };
            out.truncate(n);
            self.sink.send(out).await?;
        }
        Ok(())
    }

    /// A 4401 close with `reason`.
    pub async fn refuse(&mut self, reason: &str) {
        self.sink.refuse(reason).await;
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> SecureRx<S> {
    /// Cancel-safe between parts, as `Secure::recv`. None: the peer closed. Any error is
    /// fatal: later calls fail too.
    pub async fn recv(&mut self) -> Result<Option<Frame>> {
        if self.dead {
            bail!(DEAD);
        }
        let r = self.recv_inner().await;
        if r.is_err() {
            self.dead = true;
            self.re = Reassembler::default();
        }
        r
    }

    async fn recv_inner(&mut self) -> Result<Option<Frame>> {
        loop {
            let Some(msg) = self.stream.recv().await? else {
                return Ok(None);
            };
            let mut out = vec![0u8; MAX_NOISE];
            let n = {
                let mut noise = self.noise.lock().unwrap_or_else(|e| e.into_inner());
                noise.read_message(&msg, &mut out).map_err(se)?
            };
            self.heard = std::time::Instant::now();
            if let Some(f) = self.re.push(&out[..n]).map_err(|e| anyhow!("{e}"))? {
                return Ok(Some(f));
            }
        }
    }

    /// When a message from the peer last decrypted (or the channel opened).
    pub fn last_decrypted(&self) -> std::time::Instant {
        self.heard
    }
}

fn se(e: snow::Error) -> anyhow::Error {
    anyhow!("{e}")
}

/// What a channel is for. The purpose is the Noise prologue, so a handshake can only
/// complete between peers that agree on it. The phone's prologue is empty (the same as none),
/// which keeps deployed phones working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Phone,
    Worker,
}

impl Purpose {
    pub fn prologue(self) -> &'static [u8] {
        match self {
            Purpose::Phone => b"",
            Purpose::Worker => b"dat-worker/1",
        }
    }
}

fn builder<'a>(pattern: &str, me: &'a Keypair, purpose: Purpose) -> Result<snow::Builder<'a>> {
    snow::Builder::new(pattern.parse().map_err(se)?)
        .prologue(purpose.prologue())
        .map_err(se)?
        .local_private_key(&me.private)
        .map_err(se)
}

fn write_hs(hs: &mut snow::HandshakeState, mode: Option<u8>, payload: &[u8]) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; MAX_NOISE];
    let n = hs.write_message(payload, &mut buf).map_err(se)?;
    buf.truncate(n);
    if let Some(m) = mode {
        buf.insert(0, m);
    }
    Ok(buf)
}

/// The message's payload.
fn read_hs(hs: &mut snow::HandshakeState, msg: &[u8]) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; MAX_NOISE];
    let n = hs.read_message(msg, &mut buf).map_err(se)?;
    buf.truncate(n);
    Ok(buf)
}

async fn recv_hs<L: Link>(link: &mut L) -> Result<Vec<u8>> {
    link.recv()
        .await?
        .ok_or_else(|| anyhow!("closed during handshake"))
}

/// Device handshake; msg1 carries the current `Stamp` (encrypted and authenticated).
pub async fn connect_ik<L: Link>(
    link: L,
    me: &Keypair,
    host: &[u8],
    purpose: Purpose,
) -> Result<Secure<L>> {
    connect_ik_at(link, me, host, stamp_now(), purpose).await
}

/// `connect_ik` with a given stamp.
pub async fn connect_ik_at<L: Link>(
    mut link: L,
    me: &Keypair,
    host: &[u8],
    stamp: Stamp,
    purpose: Purpose,
) -> Result<Secure<L>> {
    let mut hs = builder(IK, me, purpose)?
        .remote_public_key(host)
        .map_err(se)?
        .build_initiator()
        .map_err(se)?;
    link.send(write_hs(&mut hs, Some(MODE_DEVICE), &stamp)?)
        .await?;
    let m2 = recv_hs(&mut link).await?;
    read_hs(&mut hs, &m2).map_err(|_| {
        anyhow::Error::new(KeyMismatch(
            "the host's reply didn't decrypt under its pinned key",
        ))
    })?;
    Secure::new(link, hs)
}

/// Phone pairing handshake; fails unless the host's static key is the code's.
pub async fn connect_pair<L: Link>(link: L, me: &Keypair, code: &PairCode) -> Result<Secure<L>> {
    let (host_key, secret) = match (key32(&code.host_pubkey), key32(&code.secret)) {
        (Some(h), Some(s)) => (h, s),
        _ => bail!("bad pairing code"),
    };
    connect_pair_keys(link, me, &host_key, &secret, Purpose::Phone).await
}

/// XXpsk3 against a known responder key and secret; fails before msg3 if the key differs.
pub async fn connect_pair_keys<L: Link>(
    mut link: L,
    me: &Keypair,
    host_key: &[u8; 32],
    secret: &[u8; 32],
    purpose: Purpose,
) -> Result<Secure<L>> {
    let mut hs = builder(XX_PSK, me, purpose)?
        .psk(3, secret)
        .map_err(se)?
        .build_initiator()
        .map_err(se)?;
    link.send(write_hs(&mut hs, Some(MODE_PAIR), &[])?).await?;
    let m2 = recv_hs(&mut link).await?;
    read_hs(&mut hs, &m2)?;
    // Check the host before revealing anything more (msg3 carries our static key).
    if hs.get_remote_static() != Some(&host_key[..]) {
        return Err(KeyMismatch("host key differs from the pairing code").into());
    }
    link.send(write_hs(&mut hs, None, &[])?).await?;
    Secure::new(link, hs)
}

pub enum Accepted<L: Link> {
    /// A known device, and the stamp of its handshake.
    Device(Secure<L>, Stamp),
    Pairing(Secure<L>),
}

/// Host side. `check` decides IK clients by their static key and handshake stamp before the
/// host answers; its Err is the refusal reason sent to the phone.
/// `psk` yields the pending pairing secret (None: no pairing open → refused).
pub async fn accept<L: Link>(
    mut link: L,
    me: &Keypair,
    purpose: Purpose,
    check: impl FnOnce(&[u8], &Stamp) -> Result<(), &'static str>,
    psk: impl FnOnce() -> Option<[u8; 32]>,
) -> Result<Accepted<L>> {
    let first = recv_hs(&mut link).await?;
    let (mode, m1) = first
        .split_first()
        .ok_or_else(|| anyhow!("empty handshake"))?;
    match *mode {
        MODE_DEVICE => {
            let mut hs = builder(IK, me, purpose)?.build_responder().map_err(se)?;
            let first = match read_hs(&mut hs, m1) {
                Ok(p) => p,
                Err(e) => {
                    if purpose == Purpose::Worker {
                        link.refuse("key mismatch").await;
                    }
                    return Err(e);
                }
            };
            let stamp: Stamp = first
                .try_into()
                .map_err(|_| anyhow!("no handshake stamp"))?;
            let key = hs
                .get_remote_static()
                .ok_or_else(|| anyhow!("peer sent no static key"))?;
            if let Err(reason) = check(key, &stamp) {
                link.refuse(reason).await;
                bail!("{reason}");
            }
            link.send(write_hs(&mut hs, None, &[])?).await?;
            Ok(Accepted::Device(Secure::new(link, hs)?, stamp))
        }
        MODE_PAIR => {
            let Some(secret) = psk() else {
                if purpose == Purpose::Worker {
                    link.refuse("no pairing open").await;
                }
                bail!("no pairing open");
            };
            let mut hs = builder(XX_PSK, me, purpose)?
                .psk(3, &secret)
                .map_err(se)?
                .build_responder()
                .map_err(se)?;
            read_hs(&mut hs, m1)?;
            link.send(write_hs(&mut hs, None, &[])?).await?;
            let m3 = recv_hs(&mut link).await?;
            // XXpsk3 mixes the PSK in here: a laptop with another code's secret (used,
            // expired, or replaced by a newer one) got through msg2, so it is told why. That
            // tells it nothing the dropped link wouldn't.
            if let Err(e) = read_hs(&mut hs, &m3) {
                if purpose == Purpose::Worker {
                    link.refuse("code used or expired").await;
                }
                return Err(e);
            }
            Ok(Accepted::Pairing(Secure::new(link, hs)?))
        }
        _ => bail!("unknown handshake mode"),
    }
}

#[cfg(test)]
mod tests;
