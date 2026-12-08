use super::*;

/// A review pass's commits, pinned on this machine (spec §5.2).
#[derive(Debug, Clone, PartialEq)]
pub struct PrPins {
    pub head: String,
    pub merge_base: String,
    pub since: Option<String>,
}

/// Fetches PR `provider_ref` and its destination `dest` into `source` and pins them as
/// `refs/dat/<key>/<gen>/head` and `/base`; with `last_reviewed` an ancestor of the new head
/// (and not it), that as `/since` too. No origin (a local fixture): the names are local refs.
pub fn fetch_pr(source: &Path, key: &str, gen: u32, provider_ref: &str, dest: &str, last_reviewed: Option<&str>) -> Result<PrPins> {
    check_review_key(key)?;
    let pin = |what: &str| format!("refs/dat/{key}/{gen}/{what}");
    let (head_ref, base_ref) = (pin("head"), pin("base"));
    check_branch(dest)?;
    // A full ref (`refs/pull/7/head`) or a branch name; never revision syntax or a refspec.
    let branch = if provider_ref.starts_with("refs/") {
        ensure!(refname_ok(provider_ref), "invalid PR ref {provider_ref:?}");
        provider_ref.to_string()
    } else {
        check_branch(provider_ref)?;
        format!("refs/heads/{provider_ref}")
    };
    if has_origin(source)? {
        git(source, &["fetch", "-q", "origin", &format!("+{branch}:{head_ref}"), &format!("+refs/heads/{dest}:{base_ref}")])?;
    } else {
        update_ref(source, &head_ref, &git(source, &["rev-parse", "--verify", "-q", &format!("{branch}^{{commit}}")])?)?;
        update_ref(source, &base_ref, &git(source, &["rev-parse", "--verify", "-q", &format!("refs/heads/{dest}^{{commit}}")])?)?;
    }
    let head = git(source, &["rev-parse", &head_ref])?;
    let merge_base = git(source, &["merge-base", &base_ref, &head])?;
    let since = last_reviewed.filter(|s| valid_sha(s) && *s != head && is_ancestor(source, s, &head)).map(String::from);
    if let Some(s) = &since {
        update_ref(source, &pin("since"), s)?;
    }
    Ok(PrPins { head, merge_base, since })
}

/// A review key names one directory under `refs/dat/`: `a/7` would pin inside key `a`'s
/// generations, and `drop_review_refs` for `a` would take it for one.
fn check_review_key(key: &str) -> Result<()> {
    crate::stack::check_key(key)?;
    ensure!(!key.starts_with(['-', '.']) && refname_ok(&format!("refs/dat/{key}")), "invalid review key {key:?}");
    Ok(())
}

/// Drops review `key`'s pinned refs of generations below `below`, and the flat ones a review
/// made before passes had generations.
pub fn drop_review_refs(source: &Path, key: &str, below: u32) -> Result<()> {
    check_review_key(key)?;
    let prefix = format!("refs/dat/{key}/");
    for name in git(source, &["for-each-ref", "--format=%(refname)", &prefix])?.lines() {
        let rest = &name[prefix.len()..];
        let old = match rest.split_once('/') {
            Some((g, _)) => g.parse::<u32>().is_ok_and(|g| g < below),
            None => rest == "head" || rest == "base",
        };
        if old {
            delete_ref(source, name)?;
        }
    }
    Ok(())
}
