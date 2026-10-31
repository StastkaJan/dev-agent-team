//! Noise keys, the two handshakes and the encrypted frame transport.
use crate::pair::PairCode;
use crate::wire::{self, Frame, Reassembler, MAX_NOISE};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use std::path::Path;

pub const IK: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
pub const XX_PSK: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";
/// First byte of the first handshake message: which handshake the client wants.
pub const MODE_DEVICE: u8 = b'I';
pub const MODE_PAIR: u8 = b'P';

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
        Keypair { private: kp.private, public: kp.public }
    }

    /// JSON {"private","public"} (base64) at `path`, created 0600 if missing.
    pub fn load_or_create(path: &Path) -> Result<Keypair> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if path.exists() {
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
            let get = |k: &str| -> Result<Vec<u8>> {
                Ok(b64().decode(v[k].as_str().ok_or_else(|| anyhow!("host key file lacks {k}"))?)?)
            };
            let kp = Keypair { private: get("private")?, public: get("public")? };
            if kp.private.len() != 32 || kp.public.len() != 32 {
                bail!("host key file is malformed");
            }
            return Ok(kp);
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let kp = Keypair::generate();
        let body = serde_json::json!({"private": b64().encode(&kp.private), "public": b64().encode(&kp.public)});
        let tmp = path.with_extension("key.tmp");
        {
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
            f.write_all(body.to_string().as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(kp)
    }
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
}

/// An encrypted, framed channel over a `Link`.
pub struct Secure<L: Link> {
    link: L,
    noise: snow::TransportState,
    re: Reassembler,
    remote: Vec<u8>,
}

impl<L: Link> Secure<L> {
    fn new(link: L, noise: snow::HandshakeState) -> Result<Secure<L>> {
        let remote = noise.get_remote_static().ok_or_else(|| anyhow!("peer sent no static key"))?.to_vec();
        let noise = noise.into_transport_mode().map_err(se)?;
        Ok(Secure { link, noise, re: Reassembler::default(), remote })
    }

    /// The peer's static public key.
    pub fn remote_key(&self) -> &[u8] {
        &self.remote
    }

    pub async fn send(&mut self, f: &Frame) -> Result<()> {
        for part in wire::encode(f) {
            let mut out = vec![0u8; MAX_NOISE];
            let n = self.noise.write_message(&part, &mut out).map_err(se)?;
            out.truncate(n);
            self.link.send(out).await?;
        }
        Ok(())
    }

    /// Cancel-safe between parts: state lives in self. None: the peer closed.
    pub async fn recv(&mut self) -> Result<Option<Frame>> {
        loop {
            let Some(msg) = self.link.recv().await? else { return Ok(None) };
            let mut out = vec![0u8; MAX_NOISE];
            let n = self.noise.read_message(&msg, &mut out).map_err(se)?;
            if let Some(f) = self.re.push(&out[..n]).map_err(|e| anyhow!("{e}"))? {
                return Ok(Some(f));
            }
        }
    }
}

fn se(e: snow::Error) -> anyhow::Error {
    anyhow!("{e}")
}

fn builder<'a>(pattern: &str, me: &'a Keypair) -> Result<snow::Builder<'a>> {
    snow::Builder::new(pattern.parse().map_err(se)?).local_private_key(&me.private).map_err(se)
}

fn write_hs(hs: &mut snow::HandshakeState, mode: Option<u8>) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; MAX_NOISE];
    let n = hs.write_message(&[], &mut buf).map_err(se)?;
    buf.truncate(n);
    if let Some(m) = mode {
        buf.insert(0, m);
    }
    Ok(buf)
}

fn read_hs(hs: &mut snow::HandshakeState, msg: &[u8]) -> Result<()> {
    let mut buf = vec![0u8; MAX_NOISE];
    hs.read_message(msg, &mut buf).map_err(se)?;
    Ok(())
}

async fn recv_hs<L: Link>(link: &mut L) -> Result<Vec<u8>> {
    link.recv().await?.ok_or_else(|| anyhow!("closed during handshake"))
}

pub async fn connect_ik<L: Link>(mut link: L, me: &Keypair, host: &[u8]) -> Result<Secure<L>> {
    let mut hs = builder(IK, me)?.remote_public_key(host).map_err(se)?.build_initiator().map_err(se)?;
    link.send(write_hs(&mut hs, Some(MODE_DEVICE))?).await?;
    let m2 = recv_hs(&mut link).await?;
    read_hs(&mut hs, &m2)?;
    Secure::new(link, hs)
}

/// Pairing handshake; fails unless the host's static key is the code's.
pub async fn connect_pair<L: Link>(mut link: L, me: &Keypair, code: &PairCode) -> Result<Secure<L>> {
    let mut hs = builder(XX_PSK, me)?.psk(3, &code.secret_bytes()).map_err(se)?.build_initiator().map_err(se)?;
    link.send(write_hs(&mut hs, Some(MODE_PAIR))?).await?;
    let m2 = recv_hs(&mut link).await?;
    read_hs(&mut hs, &m2)?;
    // Check the host before revealing anything more (msg3 carries our static key).
    if hs.get_remote_static() != Some(&code.host_key()[..]) {
        bail!("host key differs from the pairing code");
    }
    link.send(write_hs(&mut hs, None)?).await?;
    Secure::new(link, hs)
}

pub enum Accepted<L: Link> {
    Device(Secure<L>),
    Pairing(Secure<L>),
}

/// Host side. `known` decides IK clients by their static key (checked before the host answers);
/// `psk` yields the pending pairing secret (None: no pairing open → refused).
pub async fn accept<L: Link>(
    mut link: L,
    me: &Keypair,
    known: impl Fn(&[u8]) -> bool,
    psk: impl FnOnce() -> Option<[u8; 32]>,
) -> Result<Accepted<L>> {
    let first = recv_hs(&mut link).await?;
    let (mode, m1) = first.split_first().ok_or_else(|| anyhow!("empty handshake"))?;
    match *mode {
        MODE_DEVICE => {
            let mut hs = builder(IK, me)?.build_responder().map_err(se)?;
            read_hs(&mut hs, m1)?;
            if !hs.get_remote_static().is_some_and(&known) {
                bail!("unknown device");
            }
            link.send(write_hs(&mut hs, None)?).await?;
            Ok(Accepted::Device(Secure::new(link, hs)?))
        }
        MODE_PAIR => {
            let secret = psk().ok_or_else(|| anyhow!("no pairing open"))?;
            let mut hs = builder(XX_PSK, me)?.psk(3, &secret).map_err(se)?.build_responder().map_err(se)?;
            read_hs(&mut hs, m1)?;
            link.send(write_hs(&mut hs, None)?).await?;
            let m3 = recv_hs(&mut link).await?;
            read_hs(&mut hs, &m3)?;
            Ok(Accepted::Pairing(Secure::new(link, hs)?))
        }
        _ => bail!("unknown handshake mode"),
    }
}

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
