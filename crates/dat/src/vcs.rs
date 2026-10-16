//! Pull requests and CI status: Bitbucket Cloud, and `local` for tests.

use crate::profile::Repo;
use crate::tracker::{env_file, Comment};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pr {
    pub id: u64,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ci {
    /// No status reported yet.
    None,
    Pending,
    Success,
    Failed { url: String },
}

pub enum Vcs {
    Bitbucket { http: reqwest::Client, email: String, token: String },
    Local { dir: PathBuf },
}

const API: &str = "https://api.bitbucket.org/2.0/repositories";

impl Vcs {
    pub fn for_repo(root: &Path, repo: &Repo) -> Result<Self> {
        match repo.vcs.as_str() {
            "local" => Ok(Vcs::Local { dir: root.join("data/local/prs") }),
            "bitbucket" => {
                let env = env_file(&root.join("secrets/bitbucket.env"))?;
                let (Some(email), Some(token)) = (env.get("BITBUCKET_EMAIL"), env.get("BITBUCKET_TOKEN"))
                else {
                    bail!("secrets/bitbucket.env needs BITBUCKET_EMAIL and BITBUCKET_TOKEN");
                };
                Ok(Vcs::Bitbucket { http: reqwest::Client::new(), email: email.clone(), token: token.clone() })
            }
            other => bail!("unknown vcs {other}"),
        }
    }

    async fn bb(&self, method: reqwest::Method, url: String, body: Option<Value>) -> Result<Value> {
        let Vcs::Bitbucket { http, email, token } = self else { unreachable!() };
        let mut req = http.request(method, url).basic_auth(email, Some(token));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await?;
        let status = res.status();
        let text = res.text().await?;
        if !status.is_success() {
            bail!("bitbucket {status}: {}", text.chars().take(300).collect::<String>());
        }
        Ok(if text.is_empty() { Value::Null } else { serde_json::from_str(&text)? })
    }

    fn local_pr(dir: &Path, name: &str, id: u64) -> PathBuf {
        dir.join(name).join(format!("{id}.json"))
    }

    pub async fn create_pr(
        &self,
        repo: &Repo,
        name: &str,
        branch: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<Pr> {
        match self {
            Vcs::Local { dir } => {
                std::fs::create_dir_all(dir.join(name))?;
                let id = std::fs::read_dir(dir.join(name))?.count() as u64 + 1;
                let pr = Pr { id, url: format!("local://{name}/pr/{id}") };
                let rec = json!({"pr": pr, "branch": branch, "title": title, "body": body,
                    "draft": draft, "state": "OPEN"});
                std::fs::write(Self::local_pr(dir, name, id), serde_json::to_vec_pretty(&rec)?)?;
                Ok(pr)
            }
            Vcs::Bitbucket { .. } => {
                let v = self
                    .bb(
                        reqwest::Method::POST,
                        format!("{API}/{}/{name}/pullrequests", repo.workspace),
                        Some(json!({"title": title, "description": body, "draft": draft,
                            "source": {"branch": {"name": branch}},
                            "destination": {"branch": {"name": repo.base}},
                            "close_source_branch": true})),
                    )
                    .await?;
                Ok(Pr {
                    id: v["id"].as_u64().context("pr id")?,
                    url: v["links"]["html"]["href"].as_str().unwrap_or_default().to_string(),
                })
            }
        }
    }

    pub async fn update_pr(&self, repo: &Repo, name: &str, id: u64, body: &str, draft: bool) -> Result<()> {
        match self {
            Vcs::Local { dir } => {
                let path = Self::local_pr(dir, name, id);
                let mut rec: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
                rec["body"] = body.into();
                rec["draft"] = draft.into();
                std::fs::write(path, serde_json::to_vec_pretty(&rec)?)?;
                Ok(())
            }
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/{name}/pullrequests/{id}", repo.workspace);
                self.bb(reqwest::Method::PUT, url, Some(json!({"description": body, "draft": draft})))
                    .await?;
                Ok(())
            }
        }
    }

    /// OPEN | MERGED | DECLINED | SUPERSEDED
    pub async fn pr_state(&self, repo: &Repo, name: &str, id: u64) -> Result<String> {
        match self {
            Vcs::Local { dir } => {
                let rec: Value = serde_json::from_slice(&std::fs::read(Self::local_pr(dir, name, id))?)?;
                Ok(rec["state"].as_str().unwrap_or("OPEN").to_string())
            }
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/{name}/pullrequests/{id}", repo.workspace);
                let v = self.bb(reqwest::Method::GET, url, None).await?;
                Ok(v["state"].as_str().unwrap_or("OPEN").to_string())
            }
        }
    }

    /// Comments on the PR; `by_me` is unknown for Bitbucket here (false).
    pub async fn pr_comments(&self, repo: &Repo, name: &str, id: u64) -> Result<Vec<Comment>> {
        match self {
            Vcs::Local { dir } => {
                let path = dir.join(name).join(format!("{id}.comments.yaml"));
                if !path.exists() {
                    return Ok(vec![]);
                }
                Ok(serde_yaml::from_str(&std::fs::read_to_string(path)?)?)
            }
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/{name}/pullrequests/{id}/comments?pagelen=100", repo.workspace);
                let v = self.bb(reqwest::Method::GET, url, None).await?;
                Ok(v["values"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| c["deleted"] != true)
                    .map(|c| Comment {
                        id: c["id"].to_string(),
                        by_me: false,
                        body: c["content"]["raw"].as_str().unwrap_or_default().to_string(),
                    })
                    .collect())
            }
        }
    }

    /// Aggregate CI status of a commit (Bitbucket Pipelines reports here too).
    pub async fn ci(&self, repo: &Repo, name: &str, commit: &str) -> Result<Ci> {
        match self {
            // Local repos have no CI; gates already ran.
            Vcs::Local { .. } => Ok(Ci::Success),
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/{name}/commit/{commit}/statuses?pagelen=50", repo.workspace);
                let v = self.bb(reqwest::Method::GET, url, None).await?;
                Ok(aggregate(v["values"].as_array().map(Vec::as_slice).unwrap_or_default()))
            }
        }
    }
}

fn aggregate(statuses: &[Value]) -> Ci {
    if statuses.is_empty() {
        return Ci::None;
    }
    if let Some(f) = statuses.iter().find(|s| matches!(s["state"].as_str(), Some("FAILED" | "STOPPED"))) {
        return Ci::Failed { url: f["url"].as_str().unwrap_or_default().to_string() };
    }
    if statuses.iter().all(|s| s["state"] == "SUCCESSFUL") {
        Ci::Success
    } else {
        Ci::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_aggregation() {
        let s = |v: &str| json!({"state": v, "url": "u"});
        assert_eq!(aggregate(&[]), Ci::None);
        assert_eq!(aggregate(&[s("SUCCESSFUL"), s("INPROGRESS")]), Ci::Pending);
        assert_eq!(aggregate(&[s("SUCCESSFUL"), s("SUCCESSFUL")]), Ci::Success);
        assert_eq!(aggregate(&[s("INPROGRESS"), s("FAILED")]), Ci::Failed { url: "u".into() });
    }
}
