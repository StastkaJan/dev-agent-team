//! The signed release manifest `dat-release.json` and the release policy (spec §9.1).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use minisign_verify::{PublicKey, Signature};
use serde::{Deserialize, Serialize};

use crate::update::version::Release;

/// The only target that self-updates (decision 12).
pub const TARGET: &str = "linux-x86_64";
pub const MANIFEST: &str = "dat-release.json";
pub const SIGNATURE: &str = "dat-release.json.minisig";
/// Size caps (decision 9).
pub const MANIFEST_MAX: u64 = 64 << 10;
pub const SIGNATURE_MAX: u64 = 4 << 10;
pub const TARBALL_MAX: u64 = 1 << 30;

/// `dat-release.json` (spec §9.1). Not `deny_unknown_fields`: later releases add fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub released_at: String,
    pub proto: u32,
    /// The oldest protocol the release speaks (ADR 0017); absent before ranges: `proto` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proto_min: Option<u32>,
    pub min_updater: String,
    pub auto: bool,
    pub rollback_to_previous: bool,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    pub name: String,
    pub target: String,
    pub size: u64,
    pub sha256: String,
}

/// `release/policy.json` (decision 3): `not_auto` and `no_rollback` map a version to the reason.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Policy {
    pub min_updater: String,
    pub not_auto: BTreeMap<String, String>,
    pub no_rollback: BTreeMap<String, String>,
}

impl Policy {
    /// `<asset root>/release/policy.json`, refused unless `min_updater` and every key it names is a
    /// release exactly as `Release::as_str` writes it: a typo must not quietly leave a flag unset.
    pub fn read(asset_root: &Path) -> anyhow::Result<Policy> {
        let path = asset_root.join("release").join("policy.json");
        let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let policy: Policy = serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        policy.check().with_context(|| format!("check {}", path.display()))?;
        Ok(policy)
    }

    fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.min_updater.is_empty(), "min_updater is missing");
        Release::parse(&self.min_updater).context("min_updater")?;
        for (field, map) in [("not_auto", &self.not_auto), ("no_rollback", &self.no_rollback)] {
            for key in map.keys() {
                let release = Release::parse(key).with_context(|| format!("{field} key {key:?}"))?;
                anyhow::ensure!(release.as_str() == *key, "{field} key {key:?} must be written {:?}", release.as_str());
            }
        }
        Ok(())
    }

    pub fn auto(&self, v: &Release) -> bool {
        !self.not_auto.contains_key(&v.as_str())
    }

    pub fn rollback_to_previous(&self, v: &Release) -> bool {
        !self.no_rollback.contains_key(&v.as_str())
    }
}

/// What R2b keeps in each installed `releases/<v>/release.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub proto: u32,
    /// As `Manifest::proto_min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proto_min: Option<u32>,
    pub min_updater: String,
    pub auto: bool,
    pub rollback_to_previous: bool,
}

impl From<&Manifest> for ReleaseInfo {
    fn from(m: &Manifest) -> ReleaseInfo {
        ReleaseInfo {
            version: m.version.clone(),
            proto: m.proto,
            proto_min: m.proto_min,
            min_updater: m.min_updater.clone(),
            auto: m.auto,
            rollback_to_previous: m.rollback_to_previous,
        }
    }
}

impl ReleaseInfo {
    /// The protocol versions the release speaks.
    pub fn proto_range(&self) -> crate::worker::proto::Range {
        crate::worker::proto::Range { min: self.proto_min.unwrap_or(self.proto), max: self.proto }
    }
}

/// Why a verified manifest was refused.
#[derive(Debug)]
pub enum Refused {
    Signature(String),
    UnknownKey(String),
    Version { want: String, got: String },
    Parse(String),
    NoAsset,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Signature(e) => write!(f, "bad release signature: {e}"),
            Refused::UnknownKey(id) => {
                write!(f, "release signed by key {id}, which this updater does not trust; install it by hand")
            }
            Refused::Version { want, got } => write!(f, "release manifest is for {got:?}, not {want}"),
            Refused::Parse(e) => write!(f, "bad release manifest: {e}"),
            Refused::NoAsset => write!(f, "release manifest has no {TARGET} tarball"),
        }
    }
}

impl std::error::Error for Refused {}

/// The key id a `.minisig` names, as minisign prints it; for messages only.
fn key_id(sig: &str) -> String {
    sig.lines()
        .nth(1)
        .and_then(|l| B64.decode(l.trim()).ok())
        .filter(|b| b.len() >= 10)
        .map(|b| format!("{:016X}", u64::from_le_bytes(b[2..10].try_into().unwrap())))
        .unwrap_or_else(|| "?".into())
}

/// Spec §9.1's checks: the signature under one of `keys`, then the JSON, then `version == want`.
/// Nothing in `json` is parsed before the signature over it holds.
pub fn verify(json: &[u8], sig: &str, want: &Release, keys: &[PublicKey]) -> Result<Manifest, Refused> {
    if json.len() as u64 > MANIFEST_MAX {
        return Err(Refused::Parse(format!("manifest is larger than {MANIFEST_MAX} bytes")));
    }
    if sig.len() as u64 > SIGNATURE_MAX {
        return Err(Refused::Signature(format!("signature is larger than {SIGNATURE_MAX} bytes")));
    }
    let signature = Signature::decode(sig).map_err(|e| Refused::Signature(e.to_string()))?;
    // Prehashed signatures only (`allow_legacy = false`). A key whose id differs reports
    // `UnexpectedKeyId`; any other error means a trusted id with a bad signature.
    let mut bad = None;
    let mut verified = false;
    for key in keys {
        match key.verify(json, &signature, false) {
            Ok(()) => {
                verified = true;
                break;
            }
            Err(minisign_verify::Error::UnexpectedKeyId) => {}
            Err(e) => bad = Some(e.to_string()),
        }
    }
    if !verified {
        return Err(match bad {
            Some(e) => Refused::Signature(e),
            None => Refused::UnknownKey(key_id(sig)),
        });
    }
    let manifest: Manifest = serde_json::from_slice(json).map_err(|e| Refused::Parse(e.to_string()))?;
    match Release::parse(&manifest.version) {
        Ok(got) if got == *want => Ok(manifest),
        _ => Err(Refused::Version { want: want.as_str(), got: manifest.version }),
    }
}

impl Manifest {
    /// The tarball for `TARGET`: exactly one `.tar.gz` asset of that target, a plain file name,
    /// at most `TARBALL_MAX` bytes, with a hex SHA-256.
    pub fn tarball(&self) -> Result<&Asset, Refused> {
        let mut found = self.assets.iter().filter(|a| a.target == TARGET && a.name.ends_with(".tar.gz"));
        let asset = found.next().ok_or(Refused::NoAsset)?;
        if found.next().is_some() {
            return Err(Refused::Parse(format!("more than one {TARGET} tarball")));
        }
        if asset.name.contains(['/', '\\']) || asset.name.starts_with('.') {
            return Err(Refused::Parse(format!("tarball name {:?} is not a plain file name", asset.name)));
        }
        if asset.size > TARBALL_MAX {
            return Err(Refused::Parse(format!("tarball of {} bytes is too large (max {TARBALL_MAX})", asset.size)));
        }
        if asset.sha256.len() != 64 || !asset.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Refused::Parse("tarball sha256 is not 64 lowercase hex digits".into()));
        }
        Ok(asset)
    }

    /// `Ok` when an updater at `updater` may install it (`min_updater`, spec §9.1).
    #[allow(dead_code)] // used by R2c
    pub fn installable_by(&self, updater: &Release) -> Result<(), String> {
        match Release::parse(&self.min_updater) {
            Ok(min) if min <= *updater => Ok(()),
            _ => Err(format!("needs an updater of {} or newer; this worker's is {updater}", self.min_updater)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::testing::{manifest_for, TestKey};
    use crate::update::version::Release;

    fn v(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    #[test]
    fn a_signed_manifest_verifies_under_its_key_only() {
        let (k, other) = (TestKey::new(), TestKey::new());
        let m = manifest_for("0.1.0-alpha.7", b"tarball");
        let json = serde_json::to_vec(&m).unwrap();
        assert_eq!(verify(&json, &k.sign(&json), &v("0.1.0-alpha.7"), std::slice::from_ref(&k.public)).unwrap(), m);
        assert!(
            matches!(verify(&json, &other.sign(&json), &v("0.1.0-alpha.7"), std::slice::from_ref(&k.public)), Err(Refused::UnknownKey(_))),
            "another key's id (decision 15)"
        );
        let forged = other.sign_as(&k, &json);
        assert!(
            matches!(verify(&json, &forged, &v("0.1.0-alpha.7"), std::slice::from_ref(&k.public)), Err(Refused::Signature(_))),
            "another key under this key's id"
        );
        let mut changed = json.clone();
        changed[10] ^= 1;
        assert!(
            matches!(verify(&changed, &k.sign(&json), &v("0.1.0-alpha.7"), std::slice::from_ref(&k.public)), Err(Refused::Signature(_))),
            "a changed byte"
        );
        assert!(matches!(verify(&json, "not a signature", &v("0.1.0-alpha.7"), std::slice::from_ref(&k.public)), Err(Refused::Signature(_))));
    }

    #[test]
    fn a_legacy_signature_is_refused() {
        let k = TestKey::new();
        let json = serde_json::to_vec(&manifest_for("0.1.0", b"t")).unwrap();
        let e = verify(&json, &k.sign_legacy(&json), &v("0.1.0"), std::slice::from_ref(&k.public)).unwrap_err();
        assert!(matches!(e, Refused::Signature(_)), "{e}");
    }

    #[test]
    fn oversized_input_is_refused_before_anything_else() {
        let k = TestKey::new();
        let json = vec![b' '; MANIFEST_MAX as usize + 1];
        assert!(matches!(verify(&json, &k.sign(&json), &v("0.1.0"), std::slice::from_ref(&k.public)), Err(Refused::Parse(_))));
        let json = serde_json::to_vec(&manifest_for("0.1.0", b"t")).unwrap();
        let sig = format!("{}{}", k.sign(&json), " ".repeat(SIGNATURE_MAX as usize));
        assert!(matches!(verify(&json, &sig, &v("0.1.0"), std::slice::from_ref(&k.public)), Err(Refused::Signature(_))));
    }

    #[test]
    fn a_signed_but_malformed_manifest_is_a_parse_refusal() {
        let k = TestKey::new();
        let json = br#"{"version":"0.1.0"}"#;
        assert!(matches!(verify(json, &k.sign(json), &v("0.1.0"), std::slice::from_ref(&k.public)), Err(Refused::Parse(_))));
    }

    #[test]
    fn an_old_manifest_cannot_be_served_as_a_new_one() {
        let k = TestKey::new();
        let json = serde_json::to_vec(&manifest_for("0.1.0-alpha.6", b"t")).unwrap();
        let e = verify(&json, &k.sign(&json), &v("0.1.0-alpha.7"), std::slice::from_ref(&k.public)).unwrap_err();
        assert!(matches!(e, Refused::Version { .. }), "{e}");
    }

    #[test]
    fn a_rotation_verifies_under_either_slot() {
        let (old, next) = (TestKey::new(), TestKey::new());
        let json = serde_json::to_vec(&manifest_for("0.2.0", b"t")).unwrap();
        let both = [old.public.clone(), next.public.clone()];
        assert!(verify(&json, &next.sign(&json), &v("0.2.0"), &both).is_ok(), "N+1 signed with the next key, N ships both");
        assert!(verify(&json, &old.sign(&json), &v("0.2.0"), &both).is_ok(), "N signed with the old key");
        assert!(
            matches!(verify(&json, &next.sign(&json), &v("0.2.0"), std::slice::from_ref(&old.public)), Err(Refused::UnknownKey(_))),
            "an updater with only the old key: a manual install, not a bad signature"
        );
        assert!(matches!(verify(&json, &next.sign(&json), &v("0.2.0"), &[]), Err(Refused::UnknownKey(_))), "no trusted key at all");
    }

    #[test]
    fn unknown_fields_are_kept_out_and_known_ones_obeyed() {
        let k = TestKey::new();
        let mut m = serde_json::to_value(manifest_for("0.3.0", b"t")).unwrap();
        m["later_field"] = serde_json::json!({"x": 1});
        m["auto"] = false.into();
        m["min_updater"] = "0.2.0".into();
        let json = serde_json::to_vec(&m).unwrap();
        let got = verify(&json, &k.sign(&json), &v("0.3.0"), std::slice::from_ref(&k.public)).unwrap();
        assert!(!got.auto);
        assert!(got.installable_by(&v("0.1.9")).unwrap_err().contains("0.2.0"), "an old updater refuses it");
        assert!(got.installable_by(&v("0.2.0")).is_ok());
        let bad = Manifest { min_updater: "soon".into(), ..got };
        assert!(bad.installable_by(&v("9.0.0")).is_err(), "an unparsable min_updater refuses");
    }

    #[test]
    fn the_tarball_is_the_linux_x86_64_asset() {
        let m = manifest_for("0.1.0", b"abc");
        assert_eq!(m.tarball().unwrap().name, "dev-agent-team-v0.1.0-linux-x86_64.tar.gz");
        let none = Manifest { assets: vec![], ..m.clone() };
        assert!(matches!(none.tarball(), Err(Refused::NoAsset)));
        let mut big = m.clone();
        big.assets[0].size = TARBALL_MAX + 1;
        assert!(big.tarball().unwrap_err().to_string().contains("too large"));
        let mut other = m.clone();
        other.assets[0].target = "linux-aarch64".into();
        assert!(matches!(other.tarball(), Err(Refused::NoAsset)));
        let mut twice = m.clone();
        twice.assets.push(m.assets[0].clone());
        assert!(twice.tarball().is_err(), "an ambiguous manifest");
        let mut slash = m;
        slash.assets[0].name = "../x.tar.gz".into();
        assert!(slash.tarball().is_err(), "a name that is not a plain file name");
    }

    #[test]
    fn release_info_copies_the_manifest() {
        let m = manifest_for("0.1.0", b"abc");
        let i = ReleaseInfo::from(&m);
        assert_eq!(
            (i.version.as_str(), i.proto, i.min_updater.as_str(), i.auto, i.rollback_to_previous),
            ("0.1.0", m.proto, "0.0.0", true, true)
        );
    }

    #[test]
    fn the_policy_flags_only_the_versions_it_names() {
        let p: Policy =
            serde_json::from_str(r#"{"min_updater":"0.0.0","not_auto":{"0.3.0":"ops/ format"},"no_rollback":{"0.3.0":"ops/ format"}}"#)
                .unwrap();
        assert!(!p.auto(&v("0.3.0")) && !p.rollback_to_previous(&v("0.3.0")));
        assert!(p.auto(&v("0.3.1")) && p.rollback_to_previous(&v("0.3.1")), "never leaks into the next release");
        let tree: Policy = serde_json::from_str(include_str!("../../../../release/policy.json")).unwrap();
        assert_eq!(tree.min_updater, "0.0.0");
    }

    #[test]
    fn the_policy_is_read_from_the_asset_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("release")).unwrap();
        std::fs::write(dir.path().join("release/policy.json"), r#"{"min_updater":"0.0.0","not_auto":{"0.4.0":"why"}}"#).unwrap();
        let p = Policy::read(dir.path()).unwrap();
        assert!(!p.auto(&v("0.4.0")) && p.rollback_to_previous(&v("0.4.0")));
        assert!(Policy::read(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn the_trees_policy_reads() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(Policy::read(&root).unwrap().min_updater, "0.0.0");
    }

    #[test]
    fn a_policy_naming_no_release_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("release")).unwrap();
        let read = |json: &str| {
            std::fs::write(dir.path().join("release/policy.json"), json).unwrap();
            Policy::read(dir.path())
        };
        assert!(read(r#"{"min_updater":"0.0.0","not_auto":{"0.3.0":"why"},"no_rollback":{"0.3.0":"why"}}"#).is_ok());
        for (json, what) in [
            (r#"{"min_updater":"0.0.0","not_auto":{"v0.3.0":"why"}}"#, "v0.3.0"),
            (r#"{"min_updater":"0.0.0","not_auto":{"0.3":"why"}}"#, "0.3"),
            (r#"{"min_updater":"0.0.0","no_rollback":{"v0.3.0":"why"}}"#, "v0.3.0"),
            (r#"{"min_updater":"0.0.0","no_rollback":{"0.3.0-alpha.01":"why"}}"#, "0.3.0-alpha.01"),
            (r#"{"min_updater":"0.0.0","no_rollback":{" 0.3.0":"why"}}"#, " 0.3.0"),
            (r#"{"not_auto":{}}"#, "min_updater"),
            (r#"{"min_updater":"soon"}"#, "soon"),
            (r#"{"min_updater":"v0.1.0"}"#, "v0.1.0"),
        ] {
            let e = format!("{:#}", read(json).unwrap_err());
            assert!(e.contains(what), "{json}: {e}");
        }
    }
}
