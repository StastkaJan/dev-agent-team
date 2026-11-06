use crate::wire::TokenFile;
use data_encoding::BASE32_NOPAD;

pub const PREFIX: &str = "dat_org_";

fn b32(bytes: &[u8]) -> String {
    BASE32_NOPAD.encode(bytes).to_ascii_lowercase()
}
fn is_b32(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
}
fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("os randomness");
    b
}

/// `o` / `t` + 12 lowercase base32 chars.
pub fn new_id(prefix: char) -> String {
    format!("{prefix}{}", &b32(&random::<8>())[..12])
}

/// The shape `new_id('t')` makes: `t` + 12 lowercase base32 chars.
pub fn is_token_id(s: &str) -> bool {
    s.len() == 13 && s.starts_with('t') && is_b32(&s[1..])
}

/// `dat_org_<org_id>_<52 lowercase base32 chars>`.
pub fn new_token(org_id: &str) -> String {
    format!("{PREFIX}{org_id}_{}", b32(&random::<32>()))
}

/// The org id of a well-formed token; None otherwise.
pub fn org_of(token: &str) -> Option<&str> {
    let rest = token.strip_prefix(PREFIX)?;
    let (org, secret) = rest.split_once('_')?;
    let org_ok = org.len() == 13 && org.starts_with('o') && is_b32(&org[1..]);
    (org_ok && secret.len() == 52 && is_b32(secret)).then_some(org)
}

/// Lowercase hex SHA-256 of the whole token.
pub fn hash(token: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A token file: JSON (`TokenFile`) or one line holding only the token; the token must be well formed.
pub fn read_token_file(text: &str) -> anyhow::Result<TokenFile> {
    let t = text.trim();
    let f = if t.starts_with('{') {
        // serde quotes a value of the wrong type in its message: say where, never what.
        serde_json::from_str::<TokenFile>(t).map_err(|e| {
            anyhow::anyhow!(
                "token file: not a token file (JSON {:?} error at line {}, column {})",
                e.classify(),
                e.line(),
                e.column()
            )
        })?
    } else {
        anyhow::ensure!(!t.contains('\n'), "token file: one token per file");
        TokenFile {
            token: t.to_string(),
            id: None,
            org_id: None,
            handle: None,
            expires_at: None,
        }
    };
    anyhow::ensure!(
        org_of(&f.token).is_some(),
        "token file: not a dat org token (dat_org_<org>_<secret>)"
    );
    Ok(f)
}

/// `[a-z0-9-]`, 1-64 chars, starting with a letter or digit.
pub fn valid_handle(h: &str) -> bool {
    let b = h.as_bytes();
    (1..=64).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A relay service key of the generated shape (decisions 12 and 24): 32 bytes as 43 base64url characters
/// without padding.
pub fn valid_relay_key(key: &str) -> bool {
    key.len() == 43
        && data_encoding::BASE64URL_NOPAD
            .decode(key.as_bytes())
            .is_ok_and(|b| b.len() == 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_malformed_token_file_is_never_quoted() {
        let t = new_token(&new_id('o'));
        let e = read_token_file(&format!(r#"{{"token":"{t}","expires_at":"{t}"}}"#))
            .unwrap_err()
            .to_string();
        assert!(!e.contains(&t) && e.contains("line 1, column"), "{e}");
    }

    #[test]
    fn a_token_names_its_org_and_hashes_to_hex() {
        let org = new_id('o');
        assert!(org.starts_with('o') && org.len() == 13 && !org.contains('_'));
        let t = new_token(&org);
        assert!(t.starts_with(&format!("dat_org_{org}_")));
        assert_eq!(t.len(), "dat_org_".len() + 13 + 1 + 52);
        assert_eq!(org_of(&t), Some(org.as_str()));
        assert_ne!(new_token(&org), t, "fresh randomness each time");
        let h = hash(&t);
        assert_eq!(h.len(), 64);
        assert!(h
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    }

    #[test]
    fn malformed_tokens_have_no_org() {
        for t in [
            "",
            "dat_org_",
            "dat_org_oabc_xyz",
            "dat_org_oAAAAAAAAAAAA_",
            "xat_org_oaaaaaaaaaaaa_aaaa",
            &format!("dat_org_oaaaaaaaaaaaa_{}", "A".repeat(52)),
            &format!("dat_org_oaaaaaaaaaaaa_{}", "a".repeat(51)),
        ] {
            assert_eq!(org_of(t), None, "{t}");
        }
    }

    #[test]
    fn a_token_file_is_json_or_one_line() {
        let t = new_token("oaaaaaaaaaaaa");
        assert_eq!(read_token_file(&format!("{t}\n")).unwrap().token, t);
        let j = format!(r#"{{"token":"{t}","id":"tbbbbbbbbbbbb","expires_at":1900000000}}"#);
        let f = read_token_file(&j).unwrap();
        assert_eq!(
            (f.id.as_deref(), f.expires_at),
            (Some("tbbbbbbbbbbbb"), Some(1_900_000_000))
        );
        assert!(read_token_file("not a token\n").is_err());
        assert!(
            read_token_file(&format!("{t}\n{t}\n")).is_err(),
            "one token per file"
        );
        assert!(!format!("{f:?}").contains(&t), "Debug redacts the token");
    }

    #[test]
    fn handles_are_the_publisher_charset() {
        for ok in ["alice", "a", "machine-desk-pc", "x9", &"a".repeat(64)] {
            assert!(valid_handle(ok), "{ok}");
        }
        for bad in ["", "-a", "Alice", "a_b", "a/b", &"a".repeat(65)] {
            assert!(!valid_handle(bad), "{bad}");
        }
    }
}
