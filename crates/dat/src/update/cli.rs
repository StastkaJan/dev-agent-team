//! The hidden `dat worker release-info` and `release-verify` commands (decisions 4, 8, 13).

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context};
use minisign_verify::PublicKey;
use serde_json::json;

use crate::update::manifest::{self, MANIFEST_MAX, SIGNATURE_MAX};
use crate::update::{fetch, keys, version};

/// `{"release": "0.1.0-alpha.7" | null, "release_raw": "<DAT_RELEASE>" | null, "proto": 3, "arch": "x86_64", "keys": ["RW…"], "test_key": false}`
/// `release` is `version::this()`: null when `DAT_RELEASE` is unset **or doesn't parse**.
pub fn release_info() -> serde_json::Value {
    json!({
        "release": version::this().map(|r| r.as_str()),
        "release_raw": crate::worker::link::release(),
        "proto": crate::worker::proto::VERSION,
        "arch": std::env::consts::ARCH,
        "keys": keys::trusted_b64(),
        "test_key": keys::has_test_key(),
    })
}

/// Verifies with `keys::trusted()`; prints the manifest's version, proto and policy on success.
/// With `tarball`, also installs it as the updater would (CI's `verify` job, on the real
/// artifact): its name, size and SHA-256 against the verified manifest, then unpacked under the
/// updater's rules into a temporary directory, which must hold an executable
/// `dev-agent-team/target/release/dat`. A tarball the updater would refuse never publishes.
pub fn release_verify(manifest: &Path, signature: &Path, version: &str, tarball: Option<&Path>) -> anyhow::Result<String> {
    verify_with(manifest, signature, version, &keys::trusted(), tarball)
}

/// `{"auto": bool, "rollback_to_previous": bool, "min_updater": "0.0.0"}` for `version`, from
/// `<root>/release/policy.json` read with the updater's own `Policy::read` (a typo fails).
pub fn release_policy(root: &Path, version: &str) -> anyhow::Result<serde_json::Value> {
    let release = version::Release::parse(version)?;
    let policy = manifest::Policy::read(root)?;
    Ok(json!({
        "auto": policy.auto(&release),
        "rollback_to_previous": policy.rollback_to_previous(&release),
        "min_updater": policy.min_updater,
    }))
}

/// At most `max` bytes of `path`; more is an error, not a truncation.
fn read_capped(path: &Path, max: u64) -> anyhow::Result<Vec<u8>> {
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf).with_context(|| format!("read {}", path.display()))?;
    if buf.len() as u64 > max {
        bail!("{} is larger than {max} bytes", path.display());
    }
    Ok(buf)
}

fn verify_with(manifest: &Path, signature: &Path, version: &str, keys: &[PublicKey], tarball: Option<&Path>) -> anyhow::Result<String> {
    let want = version::Release::parse(version)?;
    let json = read_capped(manifest, MANIFEST_MAX)?;
    let sig = String::from_utf8(read_capped(signature, SIGNATURE_MAX)?)
        .with_context(|| format!("{} is not UTF-8", signature.display()))?;
    if keys.is_empty() {
        bail!("this dat trusts no release key (keys.rs holds the placeholder)");
    }
    let m = manifest::verify(&json, &sig, &want, keys)?;
    let asset = m.tarball()?;
    let mut out = format!(
        "{} proto {} auto {} rollback_to_previous {} min_updater {}",
        m.version, m.proto, m.auto, m.rollback_to_previous, m.min_updater
    );
    if let Some(t) = tarball {
        if t.file_name() != Some(asset.name.as_ref()) {
            bail!("{} is not the signed asset {}", t.display(), asset.name);
        }
        let into = tempfile::tempdir().context("a temporary directory to unpack into")?;
        fetch::check_and_unpack(t, asset, into.path(), &AtomicBool::new(false))?;
        let dat = into.path().join("dev-agent-team/target/release/dat");
        if !std::fs::metadata(&dat).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
            bail!("the tarball has no executable dev-agent-team/target/release/dat");
        }
        out += &format!(" tarball {} unpacks", asset.name);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::testing::{manifest_for, TestKey};

    fn files(json: &[u8], sig: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("m.json"), json).unwrap();
        std::fs::write(d.path().join("m.sig"), sig).unwrap();
        d
    }

    #[test]
    fn release_info_reports_the_build() {
        let v = release_info();
        assert_eq!(v["proto"], crate::worker::proto::VERSION);
        assert_eq!(v["arch"], std::env::consts::ARCH);
        assert_eq!(v["test_key"], crate::update::keys::has_test_key());
        assert_eq!(v["keys"], serde_json::json!(crate::update::keys::trusted_b64()));
        assert_eq!(v["release_raw"], serde_json::json!(crate::worker::link::release()));
        assert_eq!(v["release"], serde_json::json!(crate::update::version::this().map(|r| r.as_str())));
    }

    #[test]
    fn a_signed_manifest_prints_what_ci_and_the_updater_read() {
        let k = TestKey::new();
        let mut m = manifest_for("0.1.0-alpha.7", b"tarball");
        m.auto = false;
        let json = serde_json::to_vec(&m).unwrap();
        let d = files(&json, &k.sign(&json));
        let out = verify_with(&d.path().join("m.json"), &d.path().join("m.sig"), "0.1.0-alpha.7", std::slice::from_ref(&k.public), None).unwrap();
        assert_eq!(out, format!("0.1.0-alpha.7 proto {} auto false rollback_to_previous true min_updater 0.0.0", m.proto));
    }

    #[test]
    fn release_verify_refuses_what_the_updater_refuses() {
        let (k, other) = (TestKey::new(), TestKey::new());
        let json = serde_json::to_vec(&manifest_for("0.1.0", b"t")).unwrap();
        let keys = std::slice::from_ref(&k.public);
        let run = |json: &[u8], sig: &str, version: &str, keys: &[PublicKey]| {
            let d = files(json, sig);
            verify_with(&d.path().join("m.json"), &d.path().join("m.sig"), version, keys, None).map_err(|e| format!("{e:#}"))
        };
        assert!(run(&json, &other.sign(&json), "0.1.0", keys).unwrap_err().contains("does not trust"));
        assert!(run(&json, &k.sign(&json), "0.1.1", keys).unwrap_err().contains("not 0.1.1"));
        assert!(run(&json, &k.sign(&json), "v0.1.0", keys).is_err(), "a tag is not a version");
        assert!(run(&json, &k.sign(&json), "0.1.0", &[]).unwrap_err().contains("this dat trusts no release key"));
        let mut none = manifest_for("0.1.0", b"t");
        none.assets.clear();
        let json = serde_json::to_vec(&none).unwrap();
        assert!(run(&json, &k.sign(&json), "0.1.0", keys).unwrap_err().contains("no linux-x86_64 tarball"));
        let big = vec![b' '; crate::update::manifest::MANIFEST_MAX as usize + 1];
        assert!(run(&big, &k.sign(&big), "0.1.0", keys).unwrap_err().contains("larger than"));
        let d = files(b"{}", "s");
        assert!(verify_with(&d.path().join("missing.json"), &d.path().join("m.sig"), "0.1.0", keys, None).is_err());
    }

    /// The manifest for `tgz`, signed by `k`, and `tgz` itself under `name` (the asset's name
    /// unless given), in one directory. Runs `verify_with --tarball` on them.
    fn verify_tarball(k: &TestKey, tgz: &[u8], name: Option<&str>) -> Result<String, String> {
        let m = manifest_for("0.1.0", tgz);
        let json = serde_json::to_vec(&m).unwrap();
        let d = files(&json, &k.sign(&json));
        let t = d.path().join(name.unwrap_or(&m.assets[0].name));
        std::fs::write(&t, tgz).unwrap();
        verify_with(&d.path().join("m.json"), &d.path().join("m.sig"), "0.1.0", std::slice::from_ref(&k.public), Some(&t)).map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn release_verify_installs_the_real_tarball_as_the_updater_would() {
        use crate::update::testing::tarball;
        let k = TestKey::new();
        let good = tarball(&[("dev-agent-team/target/release/dat", 0o755, b"#!dat")]);
        let out = verify_tarball(&k, &good, None).unwrap();
        assert!(out.ends_with("tarball dev-agent-team-v0.1.0-linux-x86_64.tar.gz unpacks"), "{out}");

        // Signed for its exact bytes, so only the updater's own checks can refuse these.
        let unsafe_entry = tarball(&[("dev-agent-team/target/release/dat", 0o755, b"#!dat"), ("evil/x", 0o644, b"x")]);
        assert!(verify_tarball(&k, &unsafe_entry, None).unwrap_err().contains("refused tarball entry"));
        let no_dat = tarball(&[("dev-agent-team/README", 0o644, b"x")]);
        assert!(verify_tarball(&k, &no_dat, None).unwrap_err().contains("target/release/dat"));
        assert!(verify_tarball(&k, &good, Some("other.tar.gz")).unwrap_err().contains("not the signed asset"));

        // Bytes other than the signed ones.
        let m = manifest_for("0.1.0", &good);
        let json = serde_json::to_vec(&m).unwrap();
        let d = files(&json, &k.sign(&json));
        let t = d.path().join(&m.assets[0].name);
        std::fs::write(&t, &no_dat).unwrap();
        let e = verify_with(&d.path().join("m.json"), &d.path().join("m.sig"), "0.1.0", std::slice::from_ref(&k.public), Some(&t)).unwrap_err();
        assert!(format!("{e:#}").contains("signed hash"), "{e:#}");
    }
}
