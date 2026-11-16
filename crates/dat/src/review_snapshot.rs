//! A PR review pass's diffs, read on this machine from pinned commits (spec §5.3): the team
//! loop, light review, posting anchors and the app's Code review pane read the same bytes,
//! whichever machine has the checkout. Filtering stays with each caller.

use crate::git;
use anyhow::{ensure, Result};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub base: String,
    pub diff: String,
    pub changed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// `merge_base...head`: what posting anchors to.
    pub full: Part,
    /// `since...head`, when this pass looks only at what came after my last review.
    pub incremental: Option<Part>,
}

impl Snapshot {
    /// What this pass reviews.
    pub fn pass(&self) -> &Part {
        self.incremental.as_ref().unwrap_or(&self.full)
    }
}

pub fn take(repo: &Path, head: &str, merge_base: &str, since: Option<&str>) -> Result<Snapshot> {
    for sha in [Some(head), Some(merge_base), since].into_iter().flatten() {
        ensure!(git::valid_sha(sha), "review snapshot: {sha:?} is not a commit id");
    }
    let part = |base: &str| -> Result<Part> {
        Ok(Part { base: base.into(), diff: git::diff_refs(repo, base, head)?, changed: git::changed_files_refs(repo, base, head)? })
    };
    Ok(Snapshot { full: part(merge_base)?, incremental: since.map(part).transpose()? })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::testing::git;

    /// origin: main (base) → fork (two commits, `refs/pull/7/head`); `clone` of it. Returns
    /// (clone, base, first fork commit, fork head).
    fn pr_repo(tmp: &Path) -> (std::path::PathBuf, String, String, String) {
        let origin = tmp.join("origin");
        let base = crate::worker::testing::repo_with_commits(&origin, 1);
        git(&origin, &["checkout", "-qb", "fork"]);
        std::fs::write(origin.join("a.txt"), "one\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "one"]);
        let first = git(&origin, &["rev-parse", "HEAD"]);
        std::fs::write(origin.join("b.txt"), "two\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "two"]);
        let head = git(&origin, &["rev-parse", "HEAD"]);
        git(&origin, &["update-ref", "refs/pull/7/head", &head]);
        git(&origin, &["checkout", "-q", "master"]);
        let clone = tmp.join("clone");
        git(tmp, &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        git(&clone, &["fetch", "-q", "origin", "+refs/pull/7/head:refs/dat/t/head"]);
        (clone, base, first, head)
    }

    #[test]
    fn the_snapshot_matches_a_checkouts_triple_dot_diffs() {
        let tmp = tempfile::tempdir().unwrap();
        let (clone, base, first, head) = pr_repo(tmp.path());
        let wt = tmp.path().join("wt");
        git(&clone, &["worktree", "add", "-q", "--detach", wt.to_str().unwrap(), &head]);
        let s = take(&clone, &head, &base, Some(&first)).unwrap();
        assert_eq!(s.full.diff, git(&wt, &["diff", "--no-ext-diff", "--no-textconv", &format!("{base}...HEAD")]));
        assert_eq!(s.full.changed, ["a.txt", "b.txt"]);
        let inc = s.incremental.as_ref().unwrap();
        assert_eq!(inc.diff, git(&wt, &["diff", "--no-ext-diff", "--no-textconv", &format!("{first}...HEAD")]));
        assert_eq!((inc.changed.as_slice(), s.pass().base.as_str()), (&["b.txt".to_string()][..], first.as_str()));
        // A bare clone (dat's managed checkouts) gives the same.
        let bare = tmp.path().join("bare.git");
        git(tmp.path(), &["clone", "-q", "--bare", clone.to_str().unwrap(), bare.to_str().unwrap()]);
        git(&bare, &["fetch", "-q", clone.to_str().unwrap(), "+refs/dat/t/head:refs/dat/t/head"]);
        assert_eq!(take(&bare, &head, &base, None).unwrap().full.diff, s.full.diff);
        // So does a repository without an origin (local VCS): `origin` itself has no remote.
        assert_eq!(take(&tmp.path().join("origin"), &head, &base, None).unwrap().full.diff, s.full.diff);
        assert!(take(&clone, "HEAD", &base, None).is_err(), "only commit ids");
    }

    #[test]
    fn a_pass_reads_this_machines_source_else_the_runs_old_worktree() {
        use crate::flow::{App, Ctx};
        let tmp = tempfile::tempdir().unwrap();
        let (clone, base, first, head) = pr_repo(tmp.path());
        let review = crate::review::Review { head: head.clone(), merge_base: base.clone(), since: Some(first), ..Default::default() };
        let gone = tmp.path().join("gone");
        let ctx = Ctx { review: Some(review.clone()), main: crate::flow::RepoState { source: Some(clone.clone()), worktree: Some(gone.clone()), ..Default::default() }, ..Default::default() };
        let s = App::snapshot(&ctx).unwrap();
        assert_eq!(s, take(&clone, &head, &base, review.since.as_deref()).unwrap());
        // A run from before Plan 2 has only its worktree here.
        let wt = tmp.path().join("wt");
        git(&clone, &["worktree", "add", "-q", "--detach", wt.to_str().unwrap(), &head]);
        let old = Ctx { review: Some(review.clone()), main: crate::flow::RepoState { worktree: Some(wt), ..Default::default() }, ..Default::default() };
        assert_eq!(App::snapshot(&old).unwrap(), s);
        assert!(App::snapshot(&Ctx { review: Some(review), ..Default::default() }).is_err());
    }
}
