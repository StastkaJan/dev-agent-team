//! Test helpers for the update module: throwaway minisign keys generated at run time (decision 7).

use std::io::Cursor;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use sha2::Digest;

use crate::update::manifest::{Asset, Manifest, TARGET};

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
