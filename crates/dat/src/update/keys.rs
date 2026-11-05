//! The compiled-in minisign public keys releases are verified under (spec §9.1).

use minisign_verify::PublicKey;

/// The maintainer's minisign public keys (spec §9.1): `CURRENT` signs today, `NEXT` is the
/// next key during a rotation (release N ships both, N+1 signs with NEXT, a later release
/// drops the old one). The placeholder parses as no key (decision 6). CI's `verify` job fails a
/// release whose signer isn't in the last published release's slots
/// (`scripts/release-key-check.sh`; docs/MANUAL.md, "Signing").
pub const CURRENT: &str = "PLACEHOLDER: the maintainer pastes the base64 line of release/minisign.pub here";
pub const NEXT: Option<&str> = None;

/// The build-time test slot (decision 8): only a build with `DAT_UPDATE_TEST_KEY` set has it;
/// `release-info` reports it and the `sign` job refuses such a build.
const TEST_KEY: Option<&str> = option_env!("DAT_UPDATE_TEST_KEY");

fn slots() -> impl Iterator<Item = &'static str> {
    std::iter::once(CURRENT).chain(NEXT).chain(TEST_KEY)
}

/// Every compiled-in key that parses, plus the build-time test slot (decision 8).
pub fn trusted() -> Vec<PublicKey> {
    slots().filter_map(|s| PublicKey::from_base64(s.trim()).ok()).collect()
}

/// The base64 of each, for `release-info`.
pub fn trusted_b64() -> Vec<String> {
    slots().filter(|s| PublicKey::from_base64(s.trim()).is_ok()).map(|s| s.trim().to_owned()).collect()
}

/// True when `DAT_UPDATE_TEST_KEY` was set at build time.
pub fn has_test_key() -> bool {
    TEST_KEY.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_placeholder_is_no_key() {
        // Holds until the maintainer pastes the real key; then the real key parses.
        let parsed = minisign_verify::PublicKey::from_base64(CURRENT.trim()).is_ok();
        assert_eq!(trusted_b64().len(), usize::from(parsed) + NEXT.map_or(0, |_| 1) + usize::from(has_test_key()));
    }
}
