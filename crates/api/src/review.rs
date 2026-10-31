//! The branch diff behind in-app review.

use crate::Host;
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize, Debug)]
pub struct Review {
    pub diff: String,
    pub base: String,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    pub pr_body: Option<String>,
    /// Review track: team-drafted comments (verified findings) to prefill.
    pub pr_review: bool,
    pub provider: Option<String>,
    pub drafts: Vec<Value>,
}

impl Host {
    /// Branch diff for in-app review, straight from the team's worktree.
    pub async fn review(&self, key: String) -> Result<Review, String> {
        let ctx: Value = self.open()?
            .query_row("SELECT ctx FROM issues WHERE key = ?1", [&key], |r| r.get::<_, String>(0))
            .map_err(|e| format!("{key}: {e}"))
            .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?;
        let (Some(wt), Some(base)) = (ctx["worktree"].as_str(), ctx["base_sha"].as_str()) else {
            return Err("no code yet: the team hasn't started this issue's worktree".into());
        };
        if let Some(worker) = ctx["worker"].as_str() {
            return Err(format!("this run's worktree is on worker {worker}; review it there"));
        }
        // The agent can rewrite the worktree's .git: git runs on its pinned git dir, without
        // external diff drivers or textconv.
        let out = dat_core::git::pinned_cmd(std::path::Path::new(wt))
            .map_err(|e| e.to_string())?
            .args(["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-U5", &format!("{base}...HEAD")])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        let config = self.settings().await?;
        let provider = config["repos"].as_array().and_then(|repos| repos.iter().find(|r| r["name"] == ctx["repo"]))
            .and_then(|r| r["vcs"].as_str()).map(String::from);
        Ok(Review {
            provider,
            diff: String::from_utf8_lossy(&out.stdout).into_owned(),
            base: base.to_string(),
            branch: ctx["branch"].as_str().map(String::from),
            pr_url: ctx["pr"]["url"].as_str().map(String::from),
            pr_body: ctx["pr_body"].as_str().map(String::from),
            pr_review: ctx["review"].is_object(),
            drafts: ctx["review"]["findings"].as_array().cloned().unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::TestHost;

    #[tokio::test]
    async fn review_needs_a_local_worktree() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES
                   ('T-1', 'CHUNKS', 1, 1, '{}'),
                   ('T-2', 'CHUNKS', 1, 1, '{"worktree":"/w","base_sha":"abc","worker":"tower"}');"#);
        assert!(t.host.review("T-1".into()).await.unwrap_err().starts_with("no code yet"));
        assert_eq!(t.host.review("T-2".into()).await.unwrap_err(), "this run's worktree is on worker tower; review it there");
    }
}
