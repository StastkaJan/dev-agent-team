//! Test helpers for the update module: throwaway minisign keys generated at run time (decision 7).

use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::Mutex;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use sha2::Digest;

use crate::executor::BoxFut;
use crate::update::fetch::{release_url, Fetch, FetchError};
use crate::update::manifest::{Asset, Manifest, MANIFEST, SIGNATURE, TARGET};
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

/// url → body, or the error to return. (The brief's `Result<_, String>` can't tell `fail` from
/// `reject`, so the error is kept as the `FetchError` itself.)
pub struct FakeFetch {
    pub files: Mutex<HashMap<String, Result<Vec<u8>, FetchError>>>,
    pub asked: Mutex<Vec<String>>,
}

impl FakeFetch {
    pub fn new() -> FakeFetch {
        FakeFetch { files: Mutex::new(HashMap::new()), asked: Mutex::new(Vec::new()) }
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
