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
mod tests {
    use super::*;
    use crate::testlink::{pipe, Mem};
    use crate::wire::Frame;
    use serde_json::json;

    /// A check that admits only `pk`, at any stamp.
    fn only(pk: Vec<u8>) -> impl FnOnce(&[u8], &Stamp) -> Result<(), &'static str> {
        move |k, _| {
            if k == pk {
                Ok(())
            } else {
                Err("unknown device")
            }
        }
    }
    fn nobody(_: &[u8], _: &Stamp) -> Result<(), &'static str> {
        Err("unknown device")
    }

    const T: std::time::Duration = std::time::Duration::from_secs(5);

    #[test]
    fn purposes_have_fixed_prologues() {
        assert_eq!(Purpose::Phone.prologue(), b"");
        assert_eq!(Purpose::Worker.prologue(), b"dat-worker/1");
    }

    #[tokio::test]
    async fn ik_never_completes_across_purposes() {
        for (client, server) in [
            (Purpose::Phone, Purpose::Worker),
            (Purpose::Worker, Purpose::Phone),
        ] {
            let (host, phone) = (Keypair::generate(), Keypair::generate());
            let (c, s) = pipe();
            let pk = phone.public.clone();
            let srv = tokio::spawn({
                let host = host.clone();
                async move { accept(s, &host, server, only(pk), || None).await.is_err() }
            });
            let cl = tokio::time::timeout(T, connect_ik(c, &phone, &host.public, client))
                .await
                .unwrap();
            assert!(
                cl.is_err(),
                "{client:?} client vs {server:?} host: client must fail"
            );
            assert!(
                tokio::time::timeout(T, srv).await.unwrap().unwrap(),
                "{client:?} vs {server:?}: host must fail"
            );
        }
    }

    #[tokio::test]
    async fn pairing_never_completes_across_purposes() {
        for (client, server) in [
            (Purpose::Phone, Purpose::Worker),
            (Purpose::Worker, Purpose::Phone),
        ] {
            let (host, laptop) = (Keypair::generate(), Keypair::generate());
            let secret = random32();
            let (c, s) = pipe();
            let srv = tokio::spawn({
                let host = host.clone();
                async move {
                    accept(s, &host, server, nobody, || Some(secret))
                        .await
                        .is_err()
                }
            });
            let key: [u8; 32] = host.public.clone().try_into().unwrap();
            let cl = tokio::time::timeout(T, connect_pair_keys(c, &laptop, &key, &secret, client))
                .await
                .unwrap();
            assert!(cl.is_err(), "{client:?} vs {server:?}");
            assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
        }
    }

    #[tokio::test]
    async fn worker_purpose_ik_and_pairing_work_end_to_end() {
        let (host, laptop) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let pk = laptop.public.clone();
        let srv = tokio::spawn({
            let host = host.clone();
            async move { accept(s, &host, Purpose::Worker, only(pk), || None).await }
        });
        let mut cl = connect_ik(c, &laptop, &host.public, Purpose::Worker)
            .await
            .unwrap();
        let Accepted::Device(mut sv, _) = srv.await.unwrap().unwrap() else {
            panic!("device")
        };
        cl.send(&Frame::Json(json!({"hi": 1}))).await.unwrap();
        assert_eq!(
            sv.recv().await.unwrap(),
            Some(Frame::Json(json!({"hi": 1})))
        );

        let secret = random32();
        let (c, s) = pipe();
        let srv = tokio::spawn({
            let host = host.clone();
            async move { accept(s, &host, Purpose::Worker, nobody, || Some(secret)).await }
        });
        let key: [u8; 32] = host.public.clone().try_into().unwrap();
        connect_pair_keys(c, &laptop, &key, &secret, Purpose::Worker)
            .await
            .unwrap();
        assert!(matches!(srv.await.unwrap().unwrap(), Accepted::Pairing(_)));
    }

    #[tokio::test]
    async fn a_known_device_gets_a_secure_channel_both_ways() {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let pk = phone.public.clone();
        let server = tokio::spawn({
            let host = host.clone();
            async move { accept(s, &host, Purpose::Phone, only(pk), || None).await }
        });
        let mut client = connect_ik_at(c, &phone, &host.public, [3; 12], Purpose::Phone)
            .await
            .unwrap();
        let Accepted::Device(mut srv, stamp) = server.await.unwrap().unwrap() else {
            panic!("not a device")
        };
        assert_eq!(stamp, [3; 12]);
        assert_eq!(srv.remote_key(), phone.public.as_slice());
        let big = Frame::Json(json!({"x": "y".repeat(150_000)}));
        client.send(&big).await.unwrap();
        assert_eq!(srv.recv().await.unwrap(), Some(big));
        srv.send(&Frame::Term {
            session: 3,
            data: b"ok".to_vec(),
        })
        .await
        .unwrap();
        assert_eq!(
            client.recv().await.unwrap(),
            Some(Frame::Term {
                session: 3,
                data: b"ok".to_vec()
            })
        );
    }

    #[tokio::test]
    async fn an_unknown_device_is_refused() {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let server = tokio::spawn({
            let host = host.clone();
            async move {
                accept(s, &host, Purpose::Phone, nobody, || None)
                    .await
                    .err()
                    .unwrap()
                    .to_string()
            }
        });
        let client = tokio::spawn(async move {
            connect_ik(c, &phone, &host.public, Purpose::Phone)
                .await
                .is_err()
        });
        assert_eq!(server.await.unwrap(), "unknown device");
        assert!(client.await.unwrap());
    }

    #[tokio::test]
    async fn pairing_needs_the_secret_and_the_right_host() {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let secret = random32();
        let code = crate::pair::PairCode {
            addr: "x".into(),
            host_pubkey: b64(&host.public),
            secret: b64(&secret),
            exp: 0,
            relay: None,
            room: None,
        };
        // right secret
        let (c, s) = pipe();
        let srv = tokio::spawn({
            let host = host.clone();
            async move { accept(s, &host, Purpose::Phone, nobody, || Some(secret)).await }
        });
        let mut cl = connect_pair(c, &phone, &code).await.unwrap();
        let Accepted::Pairing(mut sv) = srv.await.unwrap().unwrap() else {
            panic!()
        };
        assert_eq!(sv.remote_key(), phone.public.as_slice());
        cl.send(&Frame::Json(json!(1))).await.unwrap();
        assert_eq!(sv.recv().await.unwrap(), Some(Frame::Json(json!(1))));
        // wrong secret: the host can't decrypt msg3
        let (c, s) = pipe();
        let srv = tokio::spawn({
            let host = host.clone();
            async move {
                accept(s, &host, Purpose::Phone, nobody, || Some([9; 32]))
                    .await
                    .is_err()
            }
        });
        let _ = connect_pair(c, &phone, &code).await;
        assert!(srv.await.unwrap());
        // no pairing open
        let (c, s) = pipe();
        let srv = tokio::spawn({
            let host = host.clone();
            async move {
                accept(s, &host, Purpose::Phone, nobody, || None)
                    .await
                    .err()
                    .unwrap()
                    .to_string()
            }
        });
        let _ = connect_pair(c, &phone, &code).await;
        assert_eq!(srv.await.unwrap(), "no pairing open");
        // a different host answering
        let other = Keypair::generate();
        let (c, s) = pipe();
        tokio::spawn(async move {
            let _ = accept(s, &other, Purpose::Phone, nobody, || Some(secret)).await;
        });
        assert_eq!(
            connect_pair(c, &phone, &code)
                .await
                .err()
                .unwrap()
                .to_string(),
            "host key differs from the pairing code"
        );
    }

    #[test]
    fn keys_persist_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("remote/host.key");
        let a = Keypair::load_or_create(&p).unwrap();
        let b = Keypair::load_or_create(&p).unwrap();
        assert_eq!((a.public.len(), a.public.clone()), (32, b.public));
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fingerprint(&[0xab; 32]), "abab-abab-abab-abab");
    }

    #[test]
    fn racing_creators_agree_on_one_key() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("remote/host.key");
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let p = p.clone();
                std::thread::spawn(move || Keypair::load_or_create(&p).unwrap().public)
            })
            .collect();
        let keys: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
        let disk = Keypair::load_or_create(&p).unwrap().public;
        assert!(keys.iter().all(|k| *k == disk));
        let left: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().collect();
        assert_eq!(left.len(), 1, "temp files left behind");
    }

    #[test]
    fn an_inconsistent_key_file_is_refused() {
        use base64::Engine;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("host.key");
        let (a, b) = (Keypair::generate(), Keypair::generate());
        let e = base64::engine::general_purpose::STANDARD;
        std::fs::write(
            &p,
            json!({"private": e.encode(&a.private), "public": e.encode(&b.public)}).to_string(),
        )
        .unwrap();
        assert_eq!(
            Keypair::load_or_create(&p).unwrap_err().to_string(),
            "host.key is inconsistent"
        );
    }

    #[tokio::test]
    async fn a_link_closing_mid_handshake_is_an_error() {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        drop(c);
        assert_eq!(
            accept(s, &host, Purpose::Phone, |_, _| Ok(()), || None)
                .await
                .err()
                .unwrap()
                .to_string(),
            "closed during handshake"
        );
        let (c, s) = pipe();
        drop(s);
        assert_eq!(
            connect_ik(c, &phone, &host.public, Purpose::Phone)
                .await
                .err()
                .unwrap()
                .to_string(),
            "closed"
        );
    }

    #[tokio::test]
    async fn bad_first_messages_are_refused() {
        let host = Keypair::generate();
        for first in [vec![], vec![b'Z', 1, 2, 3]] {
            let (mut c, s) = pipe();
            c.send(first).await.unwrap();
            assert!(
                accept(s, &host, Purpose::Phone, |_, _| Ok(()), || Some([1; 32]))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn a_tampered_message_kills_the_channel() {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let pk = phone.public.clone();
        let server = tokio::spawn({
            let host = host.clone();
            async move { accept(s, &host, Purpose::Phone, only(pk), || None).await }
        });
        let mut client = connect_ik(c, &phone, &host.public, Purpose::Phone)
            .await
            .unwrap();
        let Accepted::Device(mut srv, _) = server.await.unwrap().unwrap() else {
            panic!()
        };
        srv.link.tx.send(vec![7u8; 40]).unwrap(); // not a valid ciphertext
        assert!(client.recv().await.is_err());
        srv.send(&Frame::Json(json!(1))).await.unwrap(); // a good message afterwards
        let e = client.recv().await.unwrap_err().to_string();
        assert_eq!(e, "secure channel is closed after an error");
        assert!(client.send(&Frame::Json(json!(2))).await.is_err());
    }

    #[tokio::test]
    async fn an_undecoded_code_is_an_error_not_a_panic() {
        let (c, _s) = pipe();
        let code = crate::pair::PairCode {
            addr: "x".into(),
            host_pubkey: "!".into(),
            secret: "SECRETVALUE".into(),
            exp: 0,
            relay: None,
            room: None,
        };
        let e = connect_pair(c, &Keypair::generate(), &code)
            .await
            .err()
            .unwrap();
        assert_eq!(e.to_string(), "bad pairing code");
        let dbg = format!("{code:?}");
        assert!(!dbg.contains("SECRETVALUE") && dbg.contains("<redacted>"));
    }

    /// Records what the phone sends, so a test can replay it.
    struct Tap(Mem, std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>);
    impl Link for Tap {
        async fn send(&mut self, m: Vec<u8>) -> anyhow::Result<()> {
            self.1.lock().unwrap().push(m.clone());
            self.0.send(m).await
        }
        async fn recv(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
            self.0.recv().await
        }
    }

    #[tokio::test]
    async fn a_replayed_first_message_carries_the_old_stamp_and_is_refused() {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        // The host's rule: a stamp must be newer than the last one it accepted.
        let last = std::sync::Arc::new(std::sync::Mutex::new([0u8; 12]));
        let fresh = |last: std::sync::Arc<std::sync::Mutex<Stamp>>| {
            move |_: &[u8], s: &Stamp| {
                let mut l = last.lock().unwrap();
                if *s <= *l {
                    return Err("replayed handshake");
                }
                *l = *s;
                Ok(())
            }
        };
        let sent = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let (c, s) = pipe();
        let srv = tokio::spawn({
            let (host, f) = (host.clone(), fresh(last.clone()));
            async move { accept(s, &host, Purpose::Phone, f, || None).await.is_ok() }
        });
        let before = stamp_now();
        connect_ik(Tap(c, sent.clone()), &phone, &host.public, Purpose::Phone)
            .await
            .unwrap();
        assert!(srv.await.unwrap());
        assert!(
            *last.lock().unwrap() >= before,
            "the stamp is the phone's clock"
        );
        // Replay msg1 on a new link.
        let (mut c, s) = pipe();
        let msg1 = sent.lock().unwrap()[0].clone();
        c.send(msg1).await.unwrap();
        let e = accept(s, &host, Purpose::Phone, fresh(last.clone()), || None)
            .await
            .err()
            .unwrap()
            .to_string();
        assert_eq!(e, "replayed handshake");
        // A fresh handshake from the same phone still gets in.
        let (c, s) = pipe();
        let srv = tokio::spawn({
            let (host, f) = (host.clone(), fresh(last.clone()));
            async move { accept(s, &host, Purpose::Phone, f, || None).await.is_ok() }
        });
        connect_ik(c, &phone, &host.public, Purpose::Phone)
            .await
            .unwrap();
        assert!(srv.await.unwrap());
    }

    #[test]
    fn stamps_sort_by_time() {
        let a = stamp_now();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(stamp_now() > a);
        assert_eq!(
            u64::from_be_bytes(a[..8].try_into().unwrap()) as i64 / 10,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                / 10
        );
    }

    struct Telling(Mem, std::sync::Arc<std::sync::Mutex<Option<String>>>);
    impl Link for Telling {
        async fn send(&mut self, m: Vec<u8>) -> Result<()> {
            self.0.send(m).await
        }
        async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
            self.0.recv().await
        }
        async fn refuse(&mut self, reason: &str) {
            *self.1.lock().unwrap() = Some(reason.into())
        }
    }

    #[tokio::test]
    async fn a_worker_says_key_mismatch_to_a_laptop_that_pinned_another_key() {
        for (purpose, told, told_pair) in [
            (
                Purpose::Worker,
                Some("key mismatch".to_string()),
                Some("no pairing open".to_string()),
            ),
            (Purpose::Phone, None, None),
        ] {
            let (host, other, laptop) =
                (Keypair::generate(), Keypair::generate(), Keypair::generate());
            let (c, s) = pipe();
            let said = std::sync::Arc::new(std::sync::Mutex::new(None));
            let srv = tokio::spawn({
                let (host, said) = (host.clone(), said.clone());
                async move {
                    accept(Telling(s, said), &host, purpose, |_, _| Ok(()), || None)
                        .await
                        .is_err()
                }
            });
            let cl = tokio::time::timeout(T, connect_ik(c, &laptop, &other.public, purpose))
                .await
                .unwrap();
            assert!(cl.is_err());
            assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
            assert_eq!(*said.lock().unwrap(), told, "{purpose:?}");

            // A pairing attempt while none is open.
            let (c, s) = pipe();
            let said = std::sync::Arc::new(std::sync::Mutex::new(None));
            let srv = tokio::spawn({
                let (host, said) = (host.clone(), said.clone());
                async move {
                    accept(Telling(s, said), &host, purpose, |_, _| Ok(()), || None)
                        .await
                        .is_err()
                }
            });
            let key: [u8; 32] = host.public.clone().try_into().unwrap();
            let cl = tokio::time::timeout(
                T,
                connect_pair_keys(c, &laptop, &key, &random32(), purpose),
            )
            .await
            .unwrap();
            assert!(cl.is_err());
            assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
            assert_eq!(*said.lock().unwrap(), told_pair, "pair {purpose:?}");
        }
    }

    /// XXpsk3 mixes the PSK in at msg3: a laptop with another code's secret gets through msg2,
    /// and a worker tells it why msg3 failed; a phone host just drops the link.
    #[tokio::test]
    async fn a_worker_refuses_a_pairing_under_another_secret() {
        for (purpose, told) in [
            (Purpose::Worker, Some("code used or expired".to_string())),
            (Purpose::Phone, None),
        ] {
            let (host, laptop) = (Keypair::generate(), Keypair::generate());
            let (c, s) = pipe();
            let said = std::sync::Arc::new(std::sync::Mutex::new(None));
            let srv = tokio::spawn({
                let (host, said) = (host.clone(), said.clone());
                async move {
                    accept(Telling(s, said), &host, purpose, nobody, || Some(random32()))
                        .await
                        .is_err()
                }
            });
            let key: [u8; 32] = host.public.clone().try_into().unwrap();
            let _ = tokio::time::timeout(
                T,
                connect_pair_keys(c, &laptop, &key, &random32(), purpose),
            )
            .await
            .unwrap();
            assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
            assert_eq!(*said.lock().unwrap(), told, "{purpose:?}");
        }
    }

    #[tokio::test]
    async fn a_reply_that_does_not_decrypt_is_a_key_mismatch() {
        // A responder that answers msg1 with garbage stands in for "another machine".
        let (laptop, pinned) = (Keypair::generate(), Keypair::generate());
        let (c, mut s) = pipe();
        let srv = tokio::spawn(async move {
            let _ = s.recv().await;
            s.send(vec![7; 96]).await.unwrap();
        });
        let e = tokio::time::timeout(T, connect_ik(c, &laptop, &pinned.public, Purpose::Worker))
            .await
            .unwrap()
            .err()
            .expect("the reply is garbage");
        assert!(e.downcast_ref::<KeyMismatch>().is_some(), "{e:#}");
        srv.await.unwrap();
        let secret = random32();
        let (host, wrong) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let srv = tokio::spawn({
            let host = host.clone();
            async move {
                let _ = accept(s, &host, Purpose::Worker, nobody, || Some(secret)).await;
            }
        });
        let key: [u8; 32] = wrong.public.clone().try_into().unwrap();
        let e = connect_pair_keys(c, &laptop, &key, &secret, Purpose::Worker)
            .await
            .err()
            .expect("another host key");
        assert!(
            e.downcast_ref::<KeyMismatch>().is_some()
                && e.to_string() == "host key differs from the pairing code"
        );
        srv.abort();
        let _ = srv.await;
    }

    #[tokio::test]
    async fn a_capped_secure_channel_refuses_a_big_json_message() {
        let (host, laptop) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let pk = laptop.public.clone();
        let srv = tokio::spawn({
            let host = host.clone();
            async move { accept(s, &host, Purpose::Worker, only(pk), || None).await }
        });
        let mut cl = connect_ik(c, &laptop, &host.public, Purpose::Worker)
            .await
            .unwrap();
        let Accepted::Device(mut sv, _) = srv.await.unwrap().unwrap() else {
            panic!("device")
        };
        sv.cap_json(64 << 10);
        cl.send(&Frame::Json(json!({"a": "x".repeat(70_000)})))
            .await
            .unwrap();
        assert!(sv.recv().await.is_err());
    }

    #[tokio::test]
    async fn split_halves_never_wait_on_each_other() {
        let (host, laptop) = (Keypair::generate(), Keypair::generate());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let pk = laptop.public.clone();
        let srv = tokio::spawn({
            let host = host.clone();
            async move {
                let (s, _) = l.accept().await.unwrap();
                let link = crate::ws::accept_path(s, "/v1/worker").await.unwrap();
                match accept(link, &host, Purpose::Worker, only(pk), || None).await {
                    Ok(Accepted::Device(sec, _)) => sec,
                    _ => panic!("device"),
                }
            }
        });
        let link = crate::ws::dial_path(&addr, "/v1/worker").await.unwrap();
        let cl = connect_ik(link, &laptop, &host.public, Purpose::Worker)
            .await
            .unwrap();
        let sv = srv.await.unwrap();
        const N: usize = 8 << 20;
        // Each side sends N bytes, and reads nothing until its own send is done.
        async fn side(sec: Secure<crate::ws::WsLink<impl AsyncRw>>) {
            let (mut tx, mut rx) = sec.split();
            let sender = tokio::spawn(async move {
                let chunk = vec![5u8; 1 << 20];
                for _ in 0..N / chunk.len() {
                    tx.send(&Frame::Stream(chunk.clone())).await.unwrap();
                }
                tx
            });
            let mut got = 0;
            while got < N {
                match rx.recv().await.unwrap() {
                    Some(Frame::Stream(b)) => got += b.len(),
                    other => panic!("{other:?}"),
                }
            }
            let _tx = sender.await.unwrap();
        }
        trait AsyncRw: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static {}
        impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static> AsyncRw
            for T
        {
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            futures_util::future::join(side(cl), side(sv)),
        )
        .await
        .expect("both directions complete");
    }
}
