//! Release versions: a dat release is its git tag without the `v`, ordered as SemVer 2.0.

use anyhow::{bail, Context};

/// A dat release version: a tag without its `v`, SemVer 2.0 without build metadata.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Release(semver::Version);

impl Release {
    /// `0.1.0-alpha.7`; refuses a leading `v`, `+…`, `/`, and anything over 64 bytes.
    pub fn parse(s: &str) -> anyhow::Result<Release> {
        if s.len() > 64 {
            bail!("release version is longer than 64 bytes");
        }
        if s.contains('/') {
            bail!("release version {s:?} contains '/'");
        }
        if s.starts_with('v') {
            bail!("release version {s:?} must not start with 'v'");
        }
        let version = semver::Version::parse(s).with_context(|| format!("release version {s:?}"))?;
        if !version.build.is_empty() {
            bail!("release version {s:?} must not carry build metadata");
        }
        Ok(Release(version))
    }

    pub fn as_str(&self) -> String {
        self.0.to_string()
    }

    /// The git tag: `v<version>`.
    pub fn tag(&self) -> String {
        format!("v{}", self.0)
    }

    /// The Docker tag suffix R2b retains images under: `dat-<version>`.
    #[allow(dead_code)] // used by R2b
    pub fn image_tag(&self) -> String {
        format!("dat-{}", self.as_str())
    }
}

impl std::fmt::Display for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.as_str())
    }
}

impl std::str::FromStr for Release {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> anyhow::Result<Release> {
        Release::parse(s)
    }
}

/// This build's release (`worker::link::release()`), parsed; `None` for a dev build.
pub fn this() -> Option<Release> {
    crate::worker::link::release().and_then(|s| Release::parse(&s).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_order_as_semver_with_prereleases_first() {
        let v = |s: &str| Release::parse(s).unwrap();
        assert!(v("0.1.0-alpha.6") < v("0.1.0-alpha.7"));
        assert!(v("0.1.0-alpha.10") > v("0.1.0-alpha.9"), "numeric identifiers compare as numbers");
        assert!(v("0.1.0-alpha.7") < v("0.1.0-beta.1"));
        assert!(v("0.1.0-rc.2") < v("0.1.0"));
        assert!(v("0.1.0") < v("0.2.0"));
        assert_eq!(v("0.1.0-alpha.7").tag(), "v0.1.0-alpha.7");
        assert_eq!(v("0.1.0-alpha.7").image_tag(), "dat-0.1.0-alpha.7");
    }

    #[test]
    fn a_release_is_a_bare_version() {
        for bad in ["v0.1.0", "0.1.0+build.5", "0.1", "../0.1.0", "0.1.0/x", "", &"1".repeat(65), "0.1.0-", "0.1.0+"] {
            assert!(Release::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_release_is_at_most_64_bytes() {
        // Valid SemVer either way, so only the cap tells them apart (R2b's directory names and
        // image_tag() rely on it).
        let at_cap = format!("0.0.0-{}", "a".repeat(58));
        let over = format!("0.0.0-{}", "a".repeat(59));
        assert_eq!((at_cap.len(), over.len()), (64, 65));
        assert!(semver::Version::parse(&over).is_ok());
        assert_eq!(Release::parse(&at_cap).unwrap().as_str(), at_cap);
        let e = Release::parse(&over).unwrap_err();
        assert!(e.to_string().contains("longer than 64 bytes"), "{e:#}");
    }
}
