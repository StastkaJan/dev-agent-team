//! The verified download of a release (spec §9.1 "Verification", §9.4 step 1; decisions 10, 16, 17).
//!
//! Order: the manifest and its signature (each capped while streaming) → `manifest::verify` →
//! the tarball (capped at its signed size) → its size and SHA-256 against the verified manifest →
//! only then `unpack` → `release.json`. Nothing from a file is trusted before the step that
//! vouches for it.


use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use minisign_verify::PublicKey;
use sha2::Digest;

use crate::executor::BoxFut;
use crate::update::manifest::{self, Manifest, Refused, ReleaseInfo, MANIFEST, MANIFEST_MAX, SIGNATURE, SIGNATURE_MAX, TARBALL_MAX};
use crate::update::unpack;
use crate::update::version::Release;

#[allow(dead_code)] // used by R2c
pub const DEFAULT_SOURCE: &str = "https://github.com/StastkaJan/dev-agent-team/releases/download";

/// One GET to a file, at most `max` bytes (spec §9.1: any mirror; trust is the signature).
/// An error should carry a `FetchError`; one that doesn't is taken as `Transient`.
#[allow(dead_code)] // used by R2c
pub trait Fetch: Send + Sync {
    fn get<'a>(&'a self, url: &'a str, max: u64, to: &'a Path) -> BoxFut<'a, ()>;
}

/// Decision 10. Every error `download_release` returns is one of these (downcast).
#[derive(Debug)]
pub enum FetchError {
    /// Worth retrying: connect, timeout, HTTP 5xx or 404, a local I/O error.
    Transient(String),
    /// Fails the attempt at once: a bad signature, version, size or hash, an unsafe tarball.
    Rejected(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Transient(e) | FetchError::Rejected(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for FetchError {}

fn transient(msg: impl std::fmt::Display) -> anyhow::Error {
    anyhow::Error::new(FetchError::Transient(msg.to_string()))
}

fn rejected(msg: impl std::fmt::Display) -> anyhow::Error {
    anyhow::Error::new(FetchError::Rejected(msg.to_string()))
}

/// One GET through `f`: its own error is kept if it is a `FetchError`, else `Transient`
/// (decision 10: every error the download returns is classified).
async fn get(f: &dyn Fetch, url: &str, max: u64, to: &Path) -> anyhow::Result<()> {
    f.get(url, max, to).await.map_err(|e| if e.is::<FetchError>() { e } else { transient(format!("{e:#}")) })
}

/// A refused manifest: `Rejected`, with the `Refused` kept underneath so R2c can tell
/// `Refused::UnknownKey` (decision 15) from a bad signature by downcasting.
fn refused(r: Refused) -> anyhow::Error {
    let msg = r.to_string();
    anyhow::Error::new(r).context(FetchError::Rejected(msg))
}

/// `<source>/v<version>/<file>`; `source` without a trailing slash.
pub fn release_url(source: &str, version: &Release, file: &str) -> String {
    format!("{source}/{}/{file}", version.tag())
}

const CONNECT: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(60);

/// reqwest (rustls): 30 s connect, 60 s idle, no total limit (decision 17), read with
/// `Response::chunk()` into `to`, refused past `max`.
#[allow(dead_code)] // used by R2c
pub struct Http;

impl Fetch for Http {
    fn get<'a>(&'a self, url: &'a str, max: u64, to: &'a Path) -> BoxFut<'a, ()> {
        Box::pin(http_get(url, max, to))
    }
}

async fn http_get(url: &str, max: u64, to: &Path) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut client = reqwest::Client::builder().connect_timeout(CONNECT);
    if cfg!(test) {
        // The loopback tests must not go through a proxy from the environment.
        client = client.no_proxy();
    }
    let client = client.build().map_err(|e| transient(format!("HTTP client: {e}")))?;
    let mut resp = tokio::time::timeout(IDLE, client.get(url).send())
        .await
        .map_err(|_| transient(format!("no response from {url} in {}s", IDLE.as_secs())))?
        .map_err(|e| transient(format!("GET {url}: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        let msg = format!("HTTP {} for {url}", status.as_u16());
        let retry = status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::REQUEST_TIMEOUT
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error();
        return Err(if retry { transient(msg) } else { rejected(msg) });
    }
    let over = || rejected(format!("{url} is over {max} bytes"));
    if resp.content_length().is_some_and(|n| n > max) {
        return Err(over());
    }
    let local = |e: std::io::Error| transient(format!("write {}: {e}", to.display()));
    let mut file = tokio::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o644).open(to).await.map_err(local)?;
    let mut got = 0u64;
    loop {
        let chunk = tokio::time::timeout(IDLE, resp.chunk())
            .await
            .map_err(|_| transient(format!("{url}: no data for {}s", IDLE.as_secs())))?
            .map_err(|e| transient(format!("read {url}: {e}")))?;
        let Some(chunk) = chunk else { break };
        got += chunk.len() as u64;
        if got > max {
            return Err(over());
        }
        file.write_all(&chunk).await.map_err(local)?;
    }
    file.sync_all().await.map_err(local)?;
    Ok(())
}

/// Decision 16, first half: removes a leftover `dest`, creates it (0700), fetches and verifies
/// `dat-release.json` and its signature into it. The caller checks the policy before the tarball.
/// On an error `dest` is removed.
#[allow(dead_code)] // used by R2c
pub async fn fetch_manifest(f: &dyn Fetch, source: &str, version: &Release, keys: &[PublicKey], dest: &Path) -> anyhow::Result<Manifest> {
    let r = manifest_into(f, source, version, keys, dest).await;
    if r.is_err() {
        remove(dest);
    }
    r
}

async fn manifest_into(f: &dyn Fetch, source: &str, version: &Release, keys: &[PublicKey], dest: &Path) -> anyhow::Result<Manifest> {
    let local = |e: std::io::Error| transient(format!("prepare {}: {e}", dest.display()));
    match std::fs::remove_dir_all(dest) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(local(e)),
        _ => {}
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dest).map_err(local)?;
    let (json_path, sig_path) = (dest.join(MANIFEST), dest.join(SIGNATURE));
    get(f, &release_url(source, version, MANIFEST), MANIFEST_MAX, &json_path).await?;
    get(f, &release_url(source, version, SIGNATURE), SIGNATURE_MAX, &sig_path).await?;
    let read = |p: &Path| std::fs::read(p).map_err(|e| transient(format!("read {}: {e}", p.display())));
    let json = read(&json_path)?;
    let sig = String::from_utf8(read(&sig_path)?).map_err(|_| refused(Refused::Signature("the signature is not text".into())))?;
    let m = manifest::verify(&json, &sig, version, keys).map_err(refused)?;
    m.tarball().map_err(refused)?;
    Ok(m)
}

/// Second half: the tarball (size, SHA-256), unpacked into `dest/dev-agent-team/` on a blocking
/// thread that checks `cancel` between entries (and removes `dest` itself when cancelled), then
/// `dest/release.json`; the tarball is deleted. On any error `dest` is removed **after** the
/// blocking job ended (it is awaited, never detached).
#[allow(dead_code)] // used by R2c
pub async fn fetch_release(f: &dyn Fetch, source: &str, m: &Manifest, dest: &Path, cancel: Arc<AtomicBool>) -> anyhow::Result<()> {
    let r = release_into(f, source, m, dest, cancel).await;
    if r.is_err() {
        remove(dest);
    }
    r
}

async fn release_into(f: &dyn Fetch, source: &str, m: &Manifest, dest: &Path, cancel: Arc<AtomicBool>) -> anyhow::Result<()> {
    let asset = m.tarball().map_err(refused)?.clone();
    let version = Release::parse(&m.version).map_err(|e| refused(Refused::Parse(format!("version: {e:#}"))))?;
    let tgz = dest.join(&asset.name);
    get(f, &release_url(source, &version, &asset.name), asset.size.min(TARBALL_MAX), &tgz).await?;
    let job = {
        let (tgz, dest) = (tgz.clone(), dest.to_path_buf());
        tokio::task::spawn_blocking(move || {
            let r = check_and_unpack(&tgz, &asset, &dest, &cancel);
            if cancel.load(Ordering::SeqCst) {
                remove(&dest);
                drop(r);
                return Err(transient("unpacking cancelled"));
            }
            r
        })
    };
    job.await.map_err(|e| transient(format!("the unpack job failed: {e}")))??;
    let info = serde_json::to_vec_pretty(&ReleaseInfo::from(m)).map_err(|e| transient(format!("encode release.json: {e}")))?;
    write_atomic(&dest.join("release.json"), &info).map_err(|e| transient(format!("write release.json: {e}")))?;
    std::fs::remove_file(&tgz).map_err(|e| transient(format!("remove {}: {e}", tgz.display())))?;
    Ok(())
}

/// The tarball's actual size and SHA-256 against the verified manifest, then (only then) unpack.
/// Also `release-verify --tarball` (CI runs it on the real artifact before publishing).
pub fn check_and_unpack(tgz: &Path, asset: &manifest::Asset, dest: &Path, cancel: &AtomicBool) -> anyhow::Result<()> {
    let local = |e: std::io::Error| transient(format!("read {}: {e}", tgz.display()));
    let mut file = std::fs::File::open(tgz).map_err(local)?;
    let mut hash = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut size = 0u64;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(transient("unpacking cancelled"));
        }
        let n = file.read(&mut buf).map_err(local)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hash.update(&buf[..n]);
    }
    let sha: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if size != asset.size || sha != asset.sha256 {
        return Err(rejected(format!("the tarball doesn't match its signed hash ({size} bytes, sha256 {sha})")));
    }
    unpack::unpack(tgz, dest, cancel).map_err(|f| match f {
        unpack::Failure::Content(e) => rejected(format!("{e:#}")),
        unpack::Failure::Local(e) => transient(format!("{e:#}")),
    })
}

/// Both halves, for callers with no policy check between them (tests, the harness).
#[allow(dead_code)] // used by R2c
pub async fn download_release(f: &dyn Fetch, source: &str, version: &Release, keys: &[PublicKey], dest: &Path) -> anyhow::Result<Manifest> {
    let m = fetch_manifest(f, source, version, keys, dest).await?;
    fetch_release(f, source, &m, dest, Arc::new(AtomicBool::new(false))).await?;
    Ok(m)
}

fn remove(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut f, data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::manifest::ReleaseInfo;
    use crate::update::testing::{publish, tarball, FakeFetch, TestKey};

    const SRC: &str = "https://mirror.example/releases";

    fn rel(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    fn release_tree() -> Vec<u8> {
        tarball(&[("dev-agent-team/target/release/dat", 0o755, b"#!dat"), ("dev-agent-team/images/box/Dockerfile", 0o644, b"FROM x")])
    }

    #[tokio::test]
    async fn a_verified_release_lands_unpacked_with_its_manifest() {
        let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
        publish(&f, SRC, &k, "0.1.0-alpha.7", &release_tree());
        let dest = d.path().join("0.1.0-alpha.7.partial");
        let m = download_release(&f, SRC, &rel("0.1.0-alpha.7"), std::slice::from_ref(&k.public), &dest).await.unwrap();
        assert_eq!(m.version, "0.1.0-alpha.7");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(dest.join("dev-agent-team/target/release/dat")).unwrap().permissions().mode() & 0o777, 0o755);
        let info: ReleaseInfo = serde_json::from_slice(&std::fs::read(dest.join("release.json")).unwrap()).unwrap();
        assert_eq!((info.version.as_str(), info.proto), ("0.1.0-alpha.7", crate::worker::proto::VERSION));
        assert!(dest.join("dat-release.json.minisig").is_file() && !dest.join("dev-agent-team-v0.1.0-alpha.7-linux-x86_64.tar.gz").exists());
        assert_eq!(f.asked.lock().unwrap()[0], format!("{SRC}/v0.1.0-alpha.7/dat-release.json"));
    }

    #[tokio::test]
    async fn a_bad_signature_version_or_hash_is_rejected_at_once_and_leaves_nothing() {
        let (k, d) = (TestKey::new(), tempfile::tempdir().unwrap());
        #[allow(clippy::type_complexity)]
        let cases: Vec<(&str, Box<dyn Fn(&FakeFetch)>)> = vec![
            ("signature", Box::new(|f: &FakeFetch| f.put(&format!("{SRC}/v0.2.0/dat-release.json.minisig"), TestKey::new().sign(b"x").into_bytes()))),
            ("hash", Box::new(|f: &FakeFetch| f.put(&format!("{SRC}/v0.2.0/dev-agent-team-v0.2.0-linux-x86_64.tar.gz"), release_tree().into_iter().rev().collect()))),
        ];
        for (what, spoil) in cases {
            let f = FakeFetch::new();
            publish(&f, SRC, &k, "0.2.0", &release_tree());
            spoil(&f);
            let dest = d.path().join(format!("{what}.partial"));
            let e = download_release(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &dest).await.unwrap_err();
            assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Rejected(_))), "{what}: {e:#}");
            assert!(!dest.exists(), "{what}: nothing left behind");
        }
        // An old release's manifest served under a new tag.
        let f = FakeFetch::new();
        let old = publish(&f, SRC, &k, "0.1.0", &release_tree());
        let json = serde_json::to_vec(&old).unwrap();
        f.put(&format!("{SRC}/v0.2.0/dat-release.json"), json.clone());
        f.put(&format!("{SRC}/v0.2.0/dat-release.json.minisig"), k.sign(&json).into_bytes());
        let dest = d.path().join("old.partial");
        let e = download_release(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &dest).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Rejected(_))), "{e:#}");
        assert!(!dest.exists(), "old: nothing left behind");
    }

    #[tokio::test]
    async fn an_unknown_key_is_rejected_and_keeps_its_kind() {
        let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
        publish(&f, SRC, &k, "0.2.0", &release_tree());
        let e = download_release(&f, SRC, &rel("0.2.0"), &[TestKey::new().public], &d.path().join("x.partial")).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Rejected(_))), "{e:#}");
        assert!(matches!(e.downcast_ref::<Refused>(), Some(Refused::UnknownKey(_))), "{e:#}");
    }

    #[tokio::test]
    async fn an_unreachable_source_is_transient() {
        let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
        f.fail(&format!("{SRC}/v0.2.0/dat-release.json"), "connection refused");
        let e = download_release(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &d.path().join("x.partial")).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Transient(_))), "{e:#}");
    }

    #[tokio::test]
    async fn a_leftover_partial_is_replaced() {
        let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
        publish(&f, SRC, &k, "0.2.0", &release_tree());
        let dest = d.path().join("0.2.0.partial");
        std::fs::create_dir_all(dest.join("dev-agent-team/junk")).unwrap();
        std::fs::write(dest.join("dev-agent-team/junk/half"), b"killed").unwrap();
        download_release(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &dest).await.unwrap();
        assert!(!dest.join("dev-agent-team/junk").exists());
        assert!(dest.join("dev-agent-team/target/release/dat").is_file());
    }

    #[tokio::test]
    async fn a_cancelled_unpack_leaves_nothing() {
        let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
        publish(&f, SRC, &k, "0.2.0", &release_tree());
        let dest = d.path().join("0.2.0.partial");
        let m = fetch_manifest(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &dest).await.unwrap();
        crate::update::unpack::cancel_after_first_entry(&dest);
        let cancel = Arc::new(AtomicBool::new(false));
        let e = fetch_release(&f, SRC, &m, &dest, cancel.clone()).await.unwrap_err();
        assert!(cancel.load(Ordering::SeqCst), "the hook ran: {e:#}");
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Transient(_))), "{e:#}");
        assert!(!dest.exists());
    }

    /// A `Fetch` whose own errors are plain `anyhow` (no `FetchError`) for URLs ending in `fail`.
    struct Plain {
        inner: FakeFetch,
        fail: &'static str,
    }

    impl Fetch for Plain {
        fn get<'a>(&'a self, url: &'a str, max: u64, to: &'a Path) -> BoxFut<'a, ()> {
            if url.ends_with(self.fail) {
                return Box::pin(async { Err(anyhow::anyhow!("a proxy said no")) });
            }
            self.inner.get(url, max, to)
        }
    }

    #[tokio::test]
    async fn a_fetchers_own_errors_are_classified() {
        let (k, d) = (TestKey::new(), tempfile::tempdir().unwrap());
        for fail in [".json", ".minisig", ".tar.gz"] {
            let f = Plain { inner: FakeFetch::new(), fail };
            publish(&f.inner, SRC, &k, "0.2.0", &release_tree());
            let dest = d.path().join(format!("{fail}.partial"));
            let e = download_release(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &dest).await.unwrap_err();
            assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Transient(_))), "{fail}: {e:#}");
            assert!(format!("{e:#}").contains("a proxy said no"), "{fail}: the cause is kept: {e:#}");
            assert!(!dest.exists());
        }
    }

    #[tokio::test]
    async fn a_failed_write_while_unpacking_is_transient() {
        let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
        publish(&f, SRC, &k, "0.2.0", &release_tree());
        let dest = d.path().join("0.2.0.partial");
        crate::update::unpack::fail_writes_into(&dest);
        let e = download_release(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &dest).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Transient(_))), "disk full is not a bad release: {e:#}");
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn size_caps_are_enforced() {
        let (k, d) = (TestKey::new(), tempfile::tempdir().unwrap());
        let f = FakeFetch::new();
        publish(&f, SRC, &k, "0.2.0", &release_tree());
        f.put(&format!("{SRC}/v0.2.0/dat-release.json"), vec![b' '; 65 << 10]);
        let dest = d.path().join("big-manifest.partial");
        let e = download_release(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &dest).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Rejected(_))), "{e:#}");
        assert!(!dest.exists());

        let f = FakeFetch::new();
        publish(&f, SRC, &k, "0.2.0", &release_tree());
        let mut longer = release_tree();
        longer.push(0);
        f.put(&format!("{SRC}/v0.2.0/dev-agent-team-v0.2.0-linux-x86_64.tar.gz"), longer);
        let dest = d.path().join("big-tarball.partial");
        let e = download_release(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &dest).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Rejected(_))), "{e:#}");
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn the_manifest_comes_before_the_tarball() {
        let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
        publish(&f, SRC, &k, "0.2.0", &release_tree());
        fetch_manifest(&f, SRC, &rel("0.2.0"), std::slice::from_ref(&k.public), &d.path().join("m.partial")).await.unwrap();
        let asked = f.asked.lock().unwrap().clone();
        assert_eq!(asked, vec![format!("{SRC}/v0.2.0/dat-release.json"), format!("{SRC}/v0.2.0/dat-release.json.minisig")]);
    }

    #[test]
    fn release_urls_name_the_tag() {
        assert_eq!(release_url(DEFAULT_SOURCE, &rel("0.1.0-alpha.7"), "dat-release.json"), format!("{DEFAULT_SOURCE}/v0.1.0-alpha.7/dat-release.json"));
    }

    /// A one-shot HTTP/1.1 server on 127.0.0.1: answers each connection with `status` and `body`
    /// (no Content-Length, closed after the body) so the cap is checked while streaming.
    async fn serve(status: &'static str, body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n").as_bytes()).await;
                let _ = s.write_all(&body).await;
                let _ = s.shutdown().await;
            }
        });
        format!("http://{addr}/f")
    }

    #[tokio::test]
    async fn http_streams_into_the_file_and_maps_failures() {
        let d = tempfile::tempdir().unwrap();
        let to = d.path().join("f");
        let url = serve("200 OK", b"0123456789".to_vec()).await;
        Http.get(&url, 10, &to).await.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"0123456789");

        let e = Http.get(&url, 9, &to).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Rejected(_))), "{e:#}");

        for (status, transient) in [("404 Not Found", true), ("408 Request Timeout", true), ("429 Too Many Requests", true), ("503 Service Unavailable", true), ("403 Forbidden", false)] {
            let url = serve(status, Vec::new()).await;
            let e = Http.get(&url, 10, &to).await.unwrap_err();
            let got = e.downcast_ref::<FetchError>();
            assert!(if transient { matches!(got, Some(FetchError::Transient(_))) } else { matches!(got, Some(FetchError::Rejected(_))) }, "{status}: {e:#}");
        }

        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let e = Http.get(&format!("http://{closed}/f"), 10, &to).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Transient(_))), "{e:#}");
    }
}
