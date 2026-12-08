use super::*;

/// A full commit id (SHA-1 or SHA-256), as a worker accepts revisions from the laptop: never a
/// name or anything that could pass for an option.
pub fn valid_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A branch name git accepts and that can't pass for an option, as `refs/heads/<name>` (never
/// `--branch`, which expands `@{-N}` against a repository). Checked in Rust: no git process.
pub fn check_branch(name: &str) -> Result<()> {
    if !branch_ok(name) {
        bail!("invalid branch name {name:?}");
    }
    Ok(())
}

pub(super) fn branch_ok(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && !name.contains("@{") && refname_ok(&format!("refs/heads/{name}"))
}

/// git's `check_refname_format` for a full ref name, without options: every `/`-component is
/// non-empty, doesn't start with `.` and doesn't end in `.lock`; no `..`, `@{`, control
/// character, DEL, space or any of `~ ^ : ? * [ \`; no trailing `.`; not the name `@`.
pub fn refname_ok(name: &str) -> bool {
    let bad_byte = |b: u8| b < 0x20 || b == 0x7f || b" ~^:?*[\\".contains(&b);
    name != "@" && !name.ends_with('.') && !name.contains("..") && !name.contains("@{") && !name.bytes().any(bad_byte)
        && name.split('/').all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

/// Ref names dat makes itself: full, under `refs/`, never an option.
pub(super) fn check_own_ref(name: &str) -> Result<()> {
    ensure!(name.starts_with("refs/") && !name.contains("@{"), "invalid ref name {name:?}");
    Ok(())
}
