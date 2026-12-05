//! Code search over the repos' default branches (knowledge.md "Code index"): `git grep` on the
//! read-only git dirs dat already keeps for `/refs`, at the default branch's commit.

use crate::{git, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One indexed repo: its git dir and the revision that is its default branch (`origin/main`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeRepo {
    pub git_dir: PathBuf,
    pub rev: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hit {
    pub repo: String,
    pub path: String,
    pub line: u64,
    pub text: String,
    pub sha: String,
}

/// A snippet line longer than this is cut: minified files would fill the result cap.
const MAX_LINE: usize = 240;

/// Up to `k` lines containing `query` (fixed string, case-insensitive) across `repos`, in order.
// ponytail: grep per query, no index or embeddings; a real index when search gets slow (knowledge.md "Start small").
pub fn search(repos: &[(&str, &CodeRepo)], query: &str, k: usize) -> Result<Vec<Hit>> {
    let mut hits = vec![];
    if query.trim().is_empty() { return Ok(hits) }
    for (name, r) in repos {
        if hits.len() >= k { break }
        let sha = git(&r.git_dir, &["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", r.rev)], &[])?.trim().to_string();
        let max = (k - hits.len()).to_string();
        let out = git(&r.git_dir, &["grep", "-z", "-n", "-I", "-i", "-F", "--max-count", &max, "-e", query, &sha, "--"], &[1])?;
        // `<sha>:<path>\0<line>\0<text>`
        for l in out.lines() {
            let mut f = l.splitn(3, '\0');
            let (Some(p), Some(n), Some(text)) = (f.next(), f.next(), f.next()) else { continue };
            let (Some(path), Ok(line)) = (p.strip_prefix(&format!("{sha}:")), n.parse()) else { continue };
            let mut text = text.trim().to_string();
            if text.len() > MAX_LINE { text.truncate(text.floor_char_boundary(MAX_LINE)); text.push('…') }
            hits.push(Hit { repo: name.to_string(), path: path.into(), line, text, sha: sha.clone() });
            if hits.len() >= k { break }
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::tests::sh;

    #[test]
    fn finds_lines_on_the_default_branch_only() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        sh(d, &["init", "-q", "-b", "main"]);
        std::fs::write(d.join("lib.rs"), "fn pacing_test() {}\n// PACING again\n").unwrap();
        sh(d, &["add", "."]);
        sh(d, &["commit", "-qm", "one"]);
        sh(d, &["checkout", "-qb", "feature"]);
        std::fs::write(d.join("new.rs"), "pacing on a branch\n").unwrap();
        sh(d, &["add", "."]);
        sh(d, &["commit", "-qm", "two"]);
        let r = CodeRepo { git_dir: d.join(".git"), rev: "main".into() };
        let hits = search(&[("api", &r)], "pacing", 10).unwrap();
        assert_eq!(hits.iter().map(|h| (h.path.as_str(), h.line)).collect::<Vec<_>>(), [("lib.rs", 1), ("lib.rs", 2)]);
        assert_eq!(hits[0].sha.len(), 40);
        assert_eq!(search(&[("api", &r)], "pacing", 1).unwrap().len(), 1);
        assert!(search(&[("api", &r)], "absent-word", 10).unwrap().is_empty());
    }
}
