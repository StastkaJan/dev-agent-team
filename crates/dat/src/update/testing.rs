//! Test helpers for the update module: throwaway minisign keys generated at run time (decision 7).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use sha2::Digest;

use crate::executor::BoxFut;
use crate::update::fetch::{release_url, Fetch, FetchError};
use crate::update::sys::{Docker, Systemd};
use crate::update::engine::UpdateTuning;
use crate::update::manifest::{Asset, Manifest, Policy, MANIFEST, SIGNATURE, TARGET};
use crate::update::version::Release;

/// A throwaway minisign key pair (dev-dependency `minisign`).
pub struct TestKey {
    pub public: minisign_verify::PublicKey,
    pub b64: String,
    sk: minisign::SecretKey,
    pk: minisign::PublicKey,
}

impl TestKey {
    pub fn new() -> TestKey {
        let minisign::KeyPair { pk, sk } = minisign::KeyPair::generate_unencrypted_keypair().expect("generate a test key");
        let b64 = pk.to_base64();
        let public = minisign_verify::PublicKey::from_base64(&b64).expect("parse the test key");
        TestKey { public, b64, sk, pk }
    }

    /// A `.minisig` text over `data` (prehashed, as `minisign -S` writes by default).
    pub fn sign(&self, data: &[u8]) -> String {
        minisign::sign(Some(&self.pk), &self.sk, Cursor::new(data), None, None).expect("sign").to_string()
    }

    /// This key's signature relabelled with `claimed`'s key id: a forgery under a trusted id.
    pub fn sign_as(&self, claimed: &TestKey, data: &[u8]) -> String {
        let claimed_id = B64.decode(&claimed.b64).unwrap()[2..10].to_vec();
        self.rewrite_sig_line(data, |bin| bin[2..10].copy_from_slice(&claimed_id))
    }

    /// The same signature marked legacy (`Ed`, not prehashed), which the verifier must refuse.
    pub fn sign_legacy(&self, data: &[u8]) -> String {
        self.rewrite_sig_line(data, |bin| bin[..2].copy_from_slice(b"Ed"))
    }

    fn rewrite_sig_line(&self, data: &[u8], edit: impl FnOnce(&mut Vec<u8>)) -> String {
        let sig = self.sign(data);
        let mut lines: Vec<String> = sig.lines().map(str::to_owned).collect();
        let mut bin = B64.decode(&lines[1]).unwrap();
        edit(&mut bin);
        lines[1] = B64.encode(bin);
        lines.join("\n") + "\n"
    }
}

/// A manifest for `version` with one tarball asset of `tarball`'s size and SHA-256.
pub fn manifest_for(version: &str, tarball: &[u8]) -> Manifest {
    Manifest {
        version: version.into(),
        released_at: "2026-11-05T00:00:00Z".into(),
        proto: crate::worker::proto::VERSION,
        proto_min: Some(crate::worker::proto::MIN_VERSION),
        min_updater: "0.0.0".into(),
        auto: true,
        rollback_to_previous: true,
        assets: vec![Asset {
            name: format!("dev-agent-team-v{version}-linux-x86_64.tar.gz"),
            target: TARGET.into(),
            size: tarball.len() as u64,
            sha256: sha2::Sha256::digest(tarball).iter().map(|b| format!("{b:02x}")).collect(),
        }],
    }
}

/// Runs when a `trickle` get is dropped before its body is written.
pub type DropHook = Box<dyn Fn() + Send + Sync>;

/// url → body, or the error to return. (The brief's `Result<_, String>` can't tell `fail` from
/// `reject`, so the error is kept as the `FetchError` itself.)
pub struct FakeFetch {
    pub files: Mutex<HashMap<String, Result<Vec<u8>, FetchError>>>,
    pub asked: Mutex<Vec<String>>,
    /// URLs whose get never completes.
    pub hangs: Mutex<BTreeSet<String>>,
    /// URL → (body, real time per small chunk).
    pub trickles: Mutex<HashMap<String, (Vec<u8>, Duration)>>,
    pub on_drop: Mutex<Option<DropHook>>,
}

impl FakeFetch {
    pub fn new() -> FakeFetch {
        FakeFetch { files: Mutex::new(HashMap::new()), asked: Mutex::new(Vec::new()), hangs: Mutex::new(BTreeSet::new()),
            trickles: Mutex::new(HashMap::new()), on_drop: Mutex::new(None) }
    }

    /// The get of `url` never completes.
    pub fn hang(&self, url: &str) {
        self.hangs.lock().unwrap().insert(url.into());
    }

    /// The get of `url` writes `body` one small chunk per real `per_chunk`.
    pub fn trickle(&self, url: &str, body: Vec<u8>, per_chunk: Duration) {
        self.trickles.lock().unwrap().insert(url.into(), (body, per_chunk));
    }

    async fn trickle_into(&self, body: &[u8], per_chunk: Duration, max: u64, to: &Path) -> anyhow::Result<()> {
        /// Calls `on_drop` unless disarmed: the get was dropped mid-body.
        struct Guard<'a>(&'a FakeFetch, bool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if self.1 {
                    if let Some(f) = self.0.on_drop.lock().unwrap().as_ref() {
                        f();
                    }
                }
            }
        }
        if body.len() as u64 > max {
            return Err(FetchError::Rejected("over max".into()).into());
        }
        let mut guard = Guard(self, true);
        let mut f = std::fs::File::create(to)?;
        for chunk in body.chunks(256) {
            tokio::time::sleep(per_chunk).await;
            f.write_all(chunk)?;
        }
        guard.1 = false;
        Ok(())
    }

    pub fn put(&self, url: &str, body: Vec<u8>) {
        self.files.lock().unwrap().insert(url.into(), Ok(body));
    }

    pub fn fail(&self, url: &str, why: &str) {
        self.files.lock().unwrap().insert(url.into(), Err(FetchError::Transient(why.into())));
    }

    #[allow(dead_code)] // used by R2c
    pub fn reject(&self, url: &str, why: &str) {
        self.files.lock().unwrap().insert(url.into(), Err(FetchError::Rejected(why.into())));
    }
}

/// Writes the body to `to`; a body over `max` is `Rejected("over max")`, as `Http` does; an
/// unknown url is `Transient`, as a 404 is.
impl Fetch for FakeFetch {
    fn get<'a>(&'a self, url: &'a str, max: u64, to: &'a Path) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.asked.lock().unwrap().push(url.into());
            if self.hangs.lock().unwrap().contains(url) {
                return std::future::pending().await;
            }
            let trickle = self.trickles.lock().unwrap().get(url).cloned();
            if let Some((body, per_chunk)) = trickle {
                return self.trickle_into(&body, per_chunk, max, to).await;
            }
            let body = match self.files.lock().unwrap().get(url) {
                Some(Ok(body)) => body.clone(),
                Some(Err(FetchError::Transient(why))) => return Err(FetchError::Transient(why.clone()).into()),
                Some(Err(FetchError::Rejected(why))) => return Err(FetchError::Rejected(why.clone()).into()),
                None => return Err(FetchError::Transient(format!("HTTP 404 for {url}")).into()),
            };
            if body.len() as u64 > max {
                return Err(FetchError::Rejected("over max".into()).into());
            }
            std::fs::write(to, body).map_err(|e| FetchError::Transient(format!("write {}: {e}", to.display())))?;
            Ok(())
        })
    }
}

/// A `.tar.gz` of `files` (path under dev-agent-team/, mode, bytes).
pub fn tarball(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (path, mode, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_path(path).unwrap();
        h.set_mode(*mode);
        h.set_size(data.len() as u64);
        h.set_cksum();
        b.append(&h, *data).unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&b.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

/// Publishes `version` (manifest, signature, tarball) on `fetch` under `source`, signed by `key`.
pub fn publish(fetch: &FakeFetch, source: &str, key: &TestKey, version: &str, tgz: &[u8]) -> Manifest {
    let m = manifest_for(version, tgz);
    let json = serde_json::to_vec_pretty(&m).unwrap();
    let v = Release::parse(version).unwrap();
    fetch.put(&release_url(source, &v, SIGNATURE), key.sign(&json).into_bytes());
    fetch.put(&release_url(source, &v, MANIFEST), json);
    fetch.put(&release_url(source, &v, &m.assets[0].name), tgz.to_vec());
    m
}

/// Tags -> (image id, dat.setup label), in memory. Builds succeed unless `fail_build` names the image.
pub struct FakeDocker {
    pub tags: Mutex<BTreeMap<String, (String, String)>>,
    pub calls: Mutex<Vec<String>>,
    pub fail_build: Mutex<HashMap<String, VecDeque<String>>>,
    /// Runs at the start of each build, with its tag.
    pub on_build: Mutex<Option<RestartHook>>,
    /// Runs at the start of each untag, with its tag (tests block it: a slow `docker rmi`).
    pub on_untag: Mutex<Option<RestartHook>>,
    /// Runs at the start of each label read, with its tag, outside every lock (tests block it: a hung
    /// `docker image inspect`).
    pub on_label: Mutex<Option<LabelHook>>,
}

/// What a fake label read runs first (called without holding any of the fake's locks).
pub type LabelHook = Arc<dyn Fn(&str) + Send + Sync>;

impl FakeDocker {
    pub fn new() -> FakeDocker {
        FakeDocker { tags: Mutex::new(BTreeMap::new()), calls: Mutex::new(Vec::new()), fail_build: Mutex::new(HashMap::new()),
            on_build: Mutex::new(None), on_untag: Mutex::new(None), on_label: Mutex::new(None) }
    }

    /// `tag` points at a fresh id labelled `label`.
    pub fn put(&self, tag: &str, label: &str) -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = format!("sha256:{:064x}", NEXT.fetch_add(1, Ordering::SeqCst));
        self.tags.lock().unwrap().insert(tag.into(), (id.clone(), label.into()));
        id
    }

    /// The next builds of `image` fail with these output tails, in order.
    /// Each tail goes through `emit` line by line and the build returns `images::setup_build`'s own error, so the
    /// caller classifies on what it saw (R2c decision 6).
    pub fn fail_next(&self, image: &str, tails: &[&str]) {
        self.fail_build.lock().unwrap().entry(image.into()).or_default().extend(tails.iter().map(|t| t.to_string()));
    }
}

impl Docker for FakeDocker {
    fn build<'a>(&'a self, _root: &'a Path, image: &'a str, tag: &'a str, digest: &'a str, _tar: &'a [u8],
        emit: &'a (dyn Fn(&str) + Send + Sync)) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(format!("build {tag}"));
            if let Some(f) = self.on_build.lock().unwrap().as_ref() {
                f(tag);
            }
            let failure = self.fail_build.lock().unwrap().get_mut(image).and_then(VecDeque::pop_front);
            if let Some(tail) = failure {
                for line in tail.lines() {
                    emit(line);
                }
                anyhow::bail!("docker build of {image} failed (exit status: 1); its output is above");
            }
            emit(&format!("built {tag}"));
            self.put(tag, digest);
            Ok(())
        })
    }

    fn tag(&self, src: &str, dst: &str) -> anyhow::Result<()> {
        self.calls.lock().unwrap().push(format!("tag {src} {dst}"));
        let mut tags = self.tags.lock().unwrap();
        let entry = tags.get(src).cloned().ok_or_else(|| anyhow::anyhow!("No such image: {src}"))?;
        tags.insert(dst.into(), entry);
        Ok(())
    }

    fn untag(&self, tag: &str) -> anyhow::Result<()> {
        self.calls.lock().unwrap().push(format!("untag {tag}"));
        if let Some(f) = self.on_untag.lock().unwrap().as_ref() {
            f(tag);
        }
        self.tags.lock().unwrap().remove(tag);
        Ok(())
    }

    fn label(&self, tag: &str) -> anyhow::Result<Option<String>> {
        let hook = self.on_label.lock().unwrap().clone();
        if let Some(f) = hook {
            f(tag);
        }
        Ok(self.tags.lock().unwrap().get(tag).map(|(_, l)| l.clone()))
    }

    fn id(&self, tag: &str) -> anyhow::Result<Option<String>> {
        Ok(self.tags.lock().unwrap().get(tag).map(|(i, _)| i.clone()))
    }

    fn tags(&self, image: &str, prefix: &str) -> anyhow::Result<Vec<String>> {
        let head = format!("{image}:");
        Ok(self.tags.lock().unwrap().keys().filter_map(|t| t.strip_prefix(&head)).filter(|t| t.starts_with(prefix)).map(str::to_owned).collect())
    }
}

/// What a fake `systemctl restart|start|enable --now` runs for each unit.
pub type RestartHook = Box<dyn Fn(&str) + Send + Sync>;

/// Records every call; `active` units; `on_restart` runs on `systemctl restart|start` (tests write a
/// health marker there).
pub struct FakeSystemd {
    pub calls: Mutex<Vec<String>>,
    pub active: Mutex<BTreeSet<String>>,
    pub linger: Option<bool>,
    pub unit_dir: PathBuf,
    pub journal: String,
    pub on_restart: Mutex<Option<RestartHook>>,
    /// Runs on `systemctl stop` for each unit (tests end an in-process daemon there).
    pub on_stop: Mutex<Option<RestartHook>>,
    pub fail_run: AtomicBool,
    /// Runs inside `run_transient` (unit name), before it fails or succeeds: what the started unit does at once.
    pub on_run: Mutex<Option<RunHook>>,
    /// `systemctl` calls (args joined by spaces, e.g. `restart dat-worker.service`) that fail, after being recorded
    /// and without their hooks.
    pub fail: Mutex<BTreeSet<String>>,
}

/// What a fake `systemd-run` starts: gets the fake itself (to mark the unit active) and the unit.
pub type RunHook = Box<dyn Fn(&FakeSystemd, &str) + Send + Sync>;

impl FakeSystemd {
    pub fn new(unit_dir: PathBuf) -> FakeSystemd {
        FakeSystemd {
            calls: Mutex::new(Vec::new()),
            active: Mutex::new(BTreeSet::new()),
            linger: Some(true),
            unit_dir,
            journal: String::new(),
            on_restart: Mutex::new(None),
            on_stop: Mutex::new(None),
            fail_run: AtomicBool::new(false),
            on_run: Mutex::new(None),
            fail: Mutex::new(BTreeSet::new()),
        }
    }
}

impl Systemd for FakeSystemd {
    fn systemctl(&self, args: &[&str]) -> anyhow::Result<()> {
        self.calls.lock().unwrap().push(format!("systemctl {}", args.join(" ")));
        if self.fail.lock().unwrap().contains(&args.join(" ")) {
            anyhow::bail!("systemctl --user {} failed (exit status: 1)", args.join(" "));
        }
        let units = || args.iter().skip(1).filter(|a| !a.starts_with('-')).map(|a| a.to_string()).collect::<Vec<_>>();
        // `enable --now` starts the unit, as real systemd does.
        let starts = matches!(args.first().copied(), Some("restart" | "start")) || (args.first() == Some(&"enable") && args.contains(&"--now"));
        match args.first().copied() {
            _ if starts => {
                for u in units() {
                    self.active.lock().unwrap().insert(u.clone());
                    if let Some(f) = self.on_restart.lock().unwrap().as_ref() {
                        f(&u);
                    }
                }
            }
            Some("stop") => {
                for u in units() {
                    self.active.lock().unwrap().remove(&u);
                    if let Some(f) = self.on_stop.lock().unwrap().as_ref() {
                        f(&u);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn is_active(&self, unit: &str) -> bool {
        self.active.lock().unwrap().contains(unit)
    }

    fn run_transient(&self, unit: &str, _env: &[(String, String)], argv: &[String]) -> anyhow::Result<()> {
        self.calls.lock().unwrap().push(format!("run {unit} {}", argv.join(" ")));
        if let Some(f) = self.on_run.lock().unwrap().as_ref() {
            f(self, unit);
        }
        if self.fail_run.load(Ordering::SeqCst) {
            anyhow::bail!("systemd-run for {unit} failed");
        }
        Ok(())
    }

    fn journal_tail(&self, _unit: &str, _n: usize) -> String {
        self.journal.clone()
    }

    fn linger(&self) -> Option<bool> {
        self.linger
    }

    fn unit_dir(&self) -> PathBuf {
        self.unit_dir.clone()
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dst = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), &dst).unwrap();
        }
    }
}

/// A release tree as a tarball unpacks: this repository's images/, dat, dat-proxy, release/policy.json.
pub fn tree(at: &Path) {
    use std::os::unix::fs::PermissionsExt;
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images"), &at.join("images"));
    std::fs::create_dir_all(at.join("target/release")).unwrap();
    std::fs::create_dir_all(at.join("release")).unwrap();
    std::fs::write(at.join("target/release/dat"), "#!dat").unwrap();
    std::fs::set_permissions(at.join("target/release/dat"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(at.join("target/release/dat-proxy"), "proxy").unwrap();
    std::fs::write(at.join("target/release/dat-mcp"), "mcp").unwrap();
    std::fs::write(at.join("release/policy.json"), r#"{"min_updater": "0.1.0"}"#).unwrap();
}

/// A release tarball for `version` whose asset root has this checkout's images/, a fake dat-proxy and
/// `release/policy.json` = `policy`.
pub fn release_tarball(version: &str, policy: &str) -> Vec<u8> {
    release_tarball_with(version, policy, |_| {})
}

/// `release_tarball`, its asset root changed by `edit` before it is packed (other image contexts).
pub fn release_tarball_with(version: &str, policy: &str, edit: impl FnOnce(&Path)) -> Vec<u8> {
    let d = tempfile::tempdir().unwrap();
    let at = d.path().join(crate::update::unpack::TOP);
    tree(&at);
    edit(&at);
    std::fs::write(at.join("release/policy.json"), policy).unwrap();
    std::fs::write(at.join("target/release/dat"), format!("#!dat {version}")).unwrap();
    let mut b = tar::Builder::new(Vec::new());
    b.follow_symlinks(false);
    b.append_dir_all(crate::update::unpack::TOP, &at).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&b.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

/// `publish` of `release_tarball(version, policy)`, the manifest's `auto`, `rollback_to_previous` and `min_updater`
/// taken from `policy` as the release `sign` job writes them. Returns the tarball.
pub fn publish_release(fetch: &FakeFetch, source: &str, key: &TestKey, version: &str, policy: &str) -> Vec<u8> {
    let tgz = release_tarball(version, policy);
    let p: Policy = serde_json::from_str(policy).unwrap();
    let v = Release::parse(version).unwrap();
    let mut m = manifest_for(version, &tgz);
    m.auto = p.auto(&v);
    m.rollback_to_previous = p.rollback_to_previous(&v);
    m.min_updater = p.min_updater.clone();
    let json = serde_json::to_vec_pretty(&m).unwrap();
    fetch.put(&release_url(source, &v, SIGNATURE), key.sign(&json).into_bytes());
    fetch.put(&release_url(source, &v, MANIFEST), json);
    fetch.put(&release_url(source, &v, &m.assets[0].name), tgz.clone());
    tgz
}

/// A settable clock (unix seconds): `now()` reads it, tests advance it.
#[derive(Clone)]
pub struct Clock(pub Arc<AtomicI64>);

impl Clock {
    pub fn new(at: i64) -> Clock {
        Clock(Arc::new(AtomicI64::new(at)))
    }

    pub fn advance(&self, by: Duration) {
        self.0.fetch_add(i64::try_from(by.as_secs()).unwrap(), Ordering::SeqCst);
    }

    /// For `Updater::now`.
    pub fn reader(&self) -> Arc<dyn Fn() -> i64 + Send + Sync> {
        let c = self.0.clone();
        Arc::new(move || c.load(Ordering::SeqCst))
    }
}

impl UpdateTuning {
    /// Millisecond retries, the real 6 h bound (moved by the `Clock`), 2 s health, 20 ms polls and watch.
    pub fn fast() -> UpdateTuning {
        UpdateTuning {
            retry_first: Duration::from_millis(5),
            retry_max: Duration::from_millis(20),
            give_up: Duration::from_secs(6 * 3600),
            health: Duration::from_secs(2),
            poll: Duration::from_millis(20),
            watch: Duration::from_millis(20),
        }
    }
}
