//! Signed tags for executable assets (ADR 0016): a tag `name@version` signed with an SSH key
//! listed in the team profile's `allowed_signers`, neither the key nor the tag in `revoked`.
//! Verification is git's own (`gpg.format=ssh`), so it needs only git and ssh-keygen.

use std::path::Path;

/// The team profile's `revoked` file: public key lines (`ssh-ed25519 AAAA…`) and tags
/// (`name@version`), one per line; `#` starts a comment.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Revoked {
    pub keys: Vec<String>,
    pub tags: Vec<String>,
}

pub fn parse_revoked(text: &str) -> Revoked {
    let mut r = Revoked::default();
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if l.starts_with("ssh-") || l.starts_with("ecdsa-") || l.starts_with("sk-") { r.keys.push(l.into()) } else { r.tags.push(l.into()) }
    }
    r
}

/// Why an executable asset is not applied.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Refused {
    #[error("tag {0} is revoked")]
    RevokedTag(String),
    #[error("tag {0} is signed by a revoked key")]
    RevokedKey(String),
    #[error("tag {tag} is not signed by a key in allowed_signers: {detail}")]
    Unsigned { tag: String, detail: String },
}

/// Checks tag `tag` of the catalogue at `dir`. Only git's exit code counts: its output says
/// "Good signature" even for a key no principal in `allowed_signers` matches.
pub fn verify_tag(dir: &Path, tag: &str, allowed_signers: &Path, revoked: &Revoked) -> Result<(), Refused> {
    if revoked.tags.iter().any(|t| t == tag) { return Err(Refused::RevokedTag(tag.into())) }
    let run = |revocations: Option<&Path>| -> Result<(), String> {
        let mut c = dat_core::git::cmd_in(dir, None).map_err(|e| e.to_string())?;
        c.args(["-c", "gpg.format=ssh"])
            .arg("-c").arg(format!("gpg.ssh.allowedSignersFile={}", allowed_signers.display()));
        if let Some(r) = revocations { c.arg("-c").arg(format!("gpg.ssh.revocationFile={}", r.display())); }
        let out = c.args(["verify-tag", "--raw", "--end-of-options", &format!("refs/tags/{tag}")]).output().map_err(|e| e.to_string())?;
        if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
    };
    run(None).map_err(|detail| Refused::Unsigned { tag: tag.into(), detail })?;
    if revoked.keys.is_empty() { return Ok(()) }
    // git takes revoked keys as a file: a temporary one with only the key lines.
    let file = tempfile::NamedTempFile::new().map_err(|e| Refused::Unsigned { tag: tag.into(), detail: e.to_string() })?;
    std::fs::write(file.path(), revoked.keys.join("\n") + "\n").map_err(|e| Refused::Unsigned { tag: tag.into(), detail: e.to_string() })?;
    run(Some(file.path())).map_err(|_| Refused::RevokedKey(tag.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::tests::{catalogue, sh};

    fn keygen(dir: &Path, name: &str) -> String {
        let key = dir.join(name);
        let ok = std::process::Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", name, "-f"]).arg(&key)
            .status().unwrap().success();
        assert!(ok);
        std::fs::read_to_string(key.with_extension("pub")).unwrap().trim().to_string()
    }

    fn sign(cat: &Path, key: &Path, tag: &str) {
        sh(cat, &["-c", "gpg.format=ssh", "-c", &format!("user.signingkey={}", key.display()), "tag", "-s", "-m", "v", tag]);
    }

    #[test]
    fn signed_unsigned_unknown_and_revoked() {
        let keys = tempfile::tempdir().unwrap();
        let admin = keygen(keys.path(), "admin");
        let stranger = keygen(keys.path(), "stranger");
        let t = catalogue();
        let cat = t.path();
        sign(cat, &keys.path().join("admin"), "fmt-hook@1.0.0");
        sign(cat, &keys.path().join("stranger"), "judge@0.1.0");
        let signers = keys.path().join("allowed_signers");
        std::fs::write(&signers, format!("admin@team {admin}\n")).unwrap();
        let none = Revoked::default();

        assert_eq!(verify_tag(cat, "fmt-hook@1.0.0", &signers, &none), Ok(()));
        // annotated but unsigned
        assert!(matches!(verify_tag(cat, "repo-conventions@1.0.0", &signers, &none), Err(Refused::Unsigned { .. })));
        // signed, but by a key nobody allowed
        assert!(matches!(verify_tag(cat, "judge@0.1.0", &signers, &none), Err(Refused::Unsigned { .. })));
        assert!(matches!(verify_tag(cat, "absent@1.0.0", &signers, &none), Err(Refused::Unsigned { .. })));

        let by_tag = parse_revoked("# withdrawn\nfmt-hook@1.0.0\n");
        assert_eq!(verify_tag(cat, "fmt-hook@1.0.0", &signers, &by_tag), Err(Refused::RevokedTag("fmt-hook@1.0.0".into())));
        let by_key = parse_revoked(&format!("{admin}\n"));
        assert_eq!(by_key.keys.len(), 1);
        assert_eq!(verify_tag(cat, "fmt-hook@1.0.0", &signers, &by_key), Err(Refused::RevokedKey("fmt-hook@1.0.0".into())));
        // revoking another key leaves this one trusted
        assert_eq!(verify_tag(cat, "fmt-hook@1.0.0", &signers, &parse_revoked(&stranger)), Ok(()));
    }
}
