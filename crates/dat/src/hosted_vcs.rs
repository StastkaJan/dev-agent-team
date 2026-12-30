//! GitHub and GitLab implementations of the host's PR contract.
use crate::{
    profile::Repo,
    tracker::Comment,
    vcs::{Ci, Pr, PrInfo},
};
use anyhow::{bail, ensure, Context, Result};
use reqwest::{Client, Method, Url};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Github,
    Gitlab,
}

pub struct Hosted {
    provider: Provider,
    http: Client,
    api: String,
    token: String,
}

fn segment(s: &str) -> String {
    let mut url = Url::parse("https://example.invalid/").unwrap();
    url.path_segments_mut().unwrap().push(s);
    url.path().trim_start_matches('/').to_string()
}

/// The provider, API base URL and login host (github.com for api.github.com) of a hosted repo.
pub fn api_host(repo: &Repo) -> Result<(Provider, Url, String)> {
    let (provider, default) = match repo.vcs.as_str() {
        "github" => (Provider::Github, "https://api.github.com"),
        "gitlab" => (Provider::Gitlab, "https://gitlab.com/api/v4"),
        _ => bail!("unknown hosted PR provider"),
    };
    let url = Url::parse(if repo.api_url.is_empty() { default } else { repo.api_url.trim_end_matches('/') })?;
    let host = match url.host_str().unwrap_or_default() {
        "api.github.com" => "github.com",
        h => h,
    }.to_string();
    Ok((provider, url, host))
}

impl Hosted {
    pub fn new(root: &Path, repo: &Repo) -> Result<Self> {
        let (provider, url, host) = api_host(repo)?;
        let api = url.as_str().trim_end_matches('/').to_string();
        let auth = crate::connections::resolve_for_repo(root, repo, &host)?;
        let token = auth.token().context("hosted providers authenticate with a token")?.to_string();
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.host_str().is_some()
                && url.query().is_none()
                && url.fragment().is_none(),
            "PR API URL must use HTTPS without credentials, query, or fragment"
        );
        let http = Client::builder()
            .user_agent("dev-agent-team")
            .timeout(std::time::Duration::from_secs(45))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            provider,
            http,
            api: api.into(),
            token,
        })
    }

    async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        self.request_url(method, format!("{}{}", self.api, path), body)
            .await
    }

    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.provider == Provider::Github {
            req.bearer_auth(&self.token)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
        } else {
            // Bearer covers personal, project and OAuth (glab login) tokens alike.
            req.bearer_auth(&self.token)
        }
    }

    async fn request_url(&self, method: Method, url: String, body: Option<Value>) -> Result<Value> {
        let mut req = self.authed(self.http.request(method, url));
        if let Some(body) = body {
            req = req.json(&body);
        }
        // Kept as the source (its URL dropped) so a lost connection retries instead of escalating.
        let response = req.send().await.map_err(|e| {
            anyhow::Error::new(e.without_url()).context("PR provider request failed; check connectivity and API URL")
        })?;
        let status = response.status();
        // Provider bodies may echo submitted content; don't put them into logs.
        if !status.is_success() {
            return Err(crate::net::status_error(status,
                format!("PR provider returned {status}; check permissions, token, and repository configuration")));
        }
        let bytes = response.bytes().await?;
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice(&bytes).context("invalid PR provider response")?)
    }

    fn repo_path(&self, repo: &Repo, name: &str) -> String {
        let remote = repo.remote(name);
        match self.provider {
            Provider::Github => format!(
                "/repos/{}",
                remote.split('/').map(segment).collect::<Vec<_>>().join("/")
            ),
            Provider::Gitlab => format!("/projects/{}", segment(&remote)),
        }
    }

    fn prs(&self, repo: &Repo, name: &str) -> String {
        format!(
            "{}/{}",
            self.repo_path(repo, name),
            if self.provider == Provider::Github {
                "pulls"
            } else {
                "merge_requests"
            }
        )
    }

    async fn pages(&self, path: &str, field: Option<&str>) -> Result<Vec<Value>> {
        let mut out = vec![];
        for page in 1..=1000 {
            let sep = if path.contains('?') { '&' } else { '?' };
            let v = self
                .request(
                    Method::GET,
                    &format!("{path}{sep}per_page=100&page={page}"),
                    None,
                )
                .await?;
            let rows = field
                .map_or(&v, |f| &v[f])
                .as_array()
                .context("provider list response")?;
            out.extend(rows.iter().cloned());
            if rows.len() < 100 {
                return Ok(out);
            }
        }
        bail!("provider result too large; narrow the configured repository scope")
    }

    pub fn fetch_ref(&self, id: u64) -> String {
        match self.provider {
            Provider::Github => format!("refs/pull/{id}/head"),
            Provider::Gitlab => format!("refs/merge-requests/{id}/head"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_pr(
        &self,
        repo: &Repo,
        name: &str,
        branch: &str,
        target: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<Pr> {
        let data = match self.provider {
            Provider::Github => {
                json!({"head": branch, "base": target, "title": title, "body": body, "draft": draft})
            }
            Provider::Gitlab => {
                json!({"source_branch": branch, "target_branch": target, "title": draft_title(title, draft), "description": body, "remove_source_branch": true})
            }
        };
        let result = self
            .request(Method::POST, &self.prs(repo, name), Some(data))
            .await?;
        let info = info(self.provider, &result);
        ensure!(
            info.id > 0 && !info.url.is_empty(),
            "provider did not return a PR identifier"
        );
        Ok(Pr {
            id: info.id,
            url: info.url,
        })
    }

    /// The open PR from `branch` (in the repository's own namespace on GitHub), if any.
    pub async fn open_pr_for(&self, repo: &Repo, name: &str, branch: &str) -> Result<Option<Pr>> {
        let mut q = Url::parse("https://example.invalid/").unwrap();
        match self.provider {
            Provider::Github => {
                let owner = repo.remote(name).split('/').next().unwrap_or_default().to_string();
                q.query_pairs_mut().append_pair("state", "open").append_pair("head", &format!("{owner}:{branch}"));
            }
            Provider::Gitlab => {
                q.query_pairs_mut().append_pair("state", "opened").append_pair("source_branch", branch);
            }
        }
        let v = self
            .request(Method::GET, &format!("{}?{}", self.prs(repo, name), q.query().unwrap_or_default()), None)
            .await?;
        Ok(v.as_array()
            .and_then(|a| a.first())
            .map(|v| info(self.provider, v))
            .map(|i| Pr { id: i.id, url: i.url }))
    }

    async fn raw_pr(&self, repo: &Repo, name: &str, id: u64) -> Result<Value> {
        self.request(Method::GET, &format!("{}/{id}", self.prs(repo, name)), None)
            .await
    }

    pub async fn pr_info(&self, repo: &Repo, name: &str, id: u64) -> Result<PrInfo> {
        Ok(info(self.provider, &self.raw_pr(repo, name, id).await?))
    }

    pub async fn update_pr(
        &self,
        repo: &Repo,
        name: &str,
        id: u64,
        body: &str,
        draft: bool,
    ) -> Result<()> {
        let existing = self.raw_pr(repo, name, id).await?;
        let (method, data) = match self.provider {
            Provider::Github => (Method::PATCH, json!({"body": body})),
            Provider::Gitlab => (
                Method::PUT,
                json!({"description": body, "title": draft_title(existing["title"].as_str().unwrap_or_default(), draft)}),
            ),
        };
        self.request(
            method,
            &format!("{}/{id}", self.prs(repo, name)),
            Some(data),
        )
        .await?;
        if self.provider == Provider::Github && existing["draft"].as_bool() != Some(draft) {
            let action = if draft {
                "convertPullRequestToDraft"
            } else {
                "markPullRequestReadyForReview"
            };
            let query = format!("mutation($id:ID!){{{action}(input:{{pullRequestId:$id}}){{pullRequest{{isDraft}}}}}}");
            let url = if self.api == "https://api.github.com" {
                "https://api.github.com/graphql".into()
            } else {
                format!("{}/graphql", self.api.trim_end_matches("/v3"))
            };
            let v = self
                .request_url(
                    Method::POST,
                    url,
                    Some(json!({"query": query, "variables": {"id": existing["node_id"]}})),
                )
                .await?;
            ensure!(
                v["errors"].is_null(),
                "GitHub could not change PR draft state; check token permissions"
            );
        }
        Ok(())
    }

    pub async fn me(&self) -> Result<String> {
        let v = self.request(Method::GET, "/user", None).await?;
        if self.provider == Provider::Github {
            Ok(v["login"].as_str().context("GitHub login")?.into())
        } else {
            Ok(v["id"].as_u64().context("GitLab user id")?.to_string())
        }
    }

    pub async fn review_requests(&self, repo: &Repo, name: &str, me: &str) -> Result<Vec<PrInfo>> {
        let path = match self.provider {
            Provider::Github => format!("{}?state=open", self.prs(repo, name)),
            Provider::Gitlab => format!(
                "{}?state=opened&reviewer_id={}&scope=all",
                self.prs(repo, name),
                segment(me)
            ),
        };
        let rows = self.pages(&path, None).await?;
        Ok(rows
            .iter()
            .filter(|v| {
                self.provider == Provider::Gitlab
                    || v["requested_reviewers"]
                        .as_array()
                        .is_some_and(|r| r.iter().any(|u| u["login"].as_str() == Some(me)))
            })
            .map(|v| info(self.provider, v))
            .collect())
    }

    /// Everything people wrote on the PR, oldest first.
    pub async fn pr_comments(&self, repo: &Repo, name: &str, id: u64) -> Result<Vec<Comment>> {
        let path = match self.provider {
            Provider::Github => format!("{}/issues/{id}/comments", self.repo_path(repo, name)),
            Provider::Gitlab => format!("{}/{id}/notes", self.prs(repo, name)),
        };
        let mut comments = match self.provider {
            Provider::Github => self.github_review_comments(repo, name, id).await?,
            Provider::Gitlab => vec![],
        };
        let rows = self.pages(&path, None).await?;
        comments.extend(rows
            .iter()
            .map(|v| Comment {
                id: v["id"].to_string(),
                by_me: false,
                body: v["body"].as_str().unwrap_or_default().into(),
                author: if self.provider == Provider::Github {
                    &v["user"]["login"]
                } else {
                    &v["author"]["name"]
                }
                .as_str()
                .unwrap_or_default()
                .into(),
                created: v["created_at"].as_str().unwrap_or_default().into(),
            }));
        comments.sort_by(|a, b| a.created.cmp(&b.created));
        Ok(comments)
    }

    /// GitHub's other two comment lists: inline comments and the texts of submitted reviews.
    /// Their ids overlap with the conversation's, so they get a prefix. People's only: a review
    /// bot answers every push, which would send the run round until its planning limit.
    async fn github_review_comments(&self, repo: &Repo, name: &str, id: u64) -> Result<Vec<Comment>> {
        let base = format!("{}/{id}", self.prs(repo, name));
        let reviews = self.pages(&format!("{base}/reviews"), None).await?;
        let comment = |v: &Value, kind: &str, created: &str, body: String| Comment {
            id: format!("{kind}-{}", v["id"]),
            by_me: false,
            body,
            author: v["user"]["login"].as_str().unwrap_or_default().into(),
            created: v[created].as_str().unwrap_or_default().into(),
        };
        let person = |v: &&Value| v["user"]["type"] != "Bot";
        // The member's own unsent review is visible to their token; a dismissed one no longer counts.
        let skipped: Vec<&Value> = reviews.iter().filter(|r| r["state"] == "PENDING" || r["state"] == "DISMISSED").map(|r| &r["id"]).collect();
        let mut out: Vec<Comment> = self.pages(&format!("{base}/comments"), None).await?.iter()
            .filter(person)
            .filter(|v| !skipped.contains(&&v["pull_request_review_id"]))
            .map(|v| {
                let line = v["line"].as_u64().or(v["original_line"].as_u64()).map(|l| format!(":{l}")).unwrap_or_default();
                let body = format!("`{}{line}` {}", v["path"].as_str().unwrap_or_default(), v["body"].as_str().unwrap_or_default());
                comment(v, "inline", "created_at", body)
            })
            .collect();
        // An approval's text ("LGTM") asks for nothing.
        out.extend(reviews.iter()
            .filter(person)
            .filter(|v| matches!(v["state"].as_str(), Some("CHANGES_REQUESTED" | "COMMENTED")))
            .map(|v| comment(v, "review", "submitted_at", v["body"].as_str().unwrap_or_default().into()))
            .filter(|c| !c.body.is_empty()));
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn post_comment(
        &self,
        repo: &Repo,
        name: &str,
        id: u64,
        head: &str,
        file: &str,
        line: Option<u64>,
        text: &str,
    ) -> Result<crate::vcs::Posted> {
        let base = format!("{}/{id}", self.prs(repo, name));
        let (path, data) = match self.provider {
            Provider::Github => {
                let mut data =
                    json!({"body": text, "path": file, "commit_id": head, "subject_type": "file"});
                if let Some(line) = line {
                    data["line"] = line.into();
                    data["side"] = "RIGHT".into();
                    data["subject_type"] = "line".into();
                }
                (format!("{base}/comments"), data)
            }
            Provider::Gitlab => {
                if let Some(line) = line {
                    let versions = self.pages(&format!("{base}/versions"), None).await?;
                    let Some(version) = versions.iter().find(|v| v["head_commit_sha"] == head)
                    else {
                        bail!(
                            "the MR has no diff version for the reviewed head {head}: it has moved"
                        );
                    };
                    // Paths and hunks of that same version: the MR's current diff may be newer.
                    let version = self
                        .request(
                            Method::GET,
                            &format!("{base}/versions/{}", version["id"]),
                            None,
                        )
                        .await?;
                    let diff = version["diffs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|d| d["new_path"].as_str() == Some(file))
                        .with_context(|| {
                            format!(
                                "{file} is missing from the MR's diff at the reviewed head {head}"
                            )
                        })?;
                    let old_path = diff["old_path"].as_str().unwrap_or(file);
                    let mut data = json!({"body": text, "position": {
                        "position_type": "text", "base_sha": version["base_commit_sha"], "start_sha": version["start_commit_sha"], "head_sha": version["head_commit_sha"],
                        "new_path": file, "old_path": old_path, "new_line": line}});
                    if let Some(old) = context_line(diff["diff"].as_str().unwrap_or_default(), line)
                    {
                        data["position"]["old_line"] = old.into();
                    }
                    (format!("{base}/discussions"), data)
                } else {
                    (
                        format!("{base}/notes"),
                        json!({"body": format!("`{file}`\n\n{text}")}),
                    )
                }
            }
        };
        let v = self.request(Method::POST, &path, Some(data)).await?;
        Ok(crate::vcs::Posted::from_response(&v))
    }

    /// A reply on an existing thread (ADR 0031); never a new top-level comment.
    pub async fn reply(&self, repo: &Repo, name: &str, id: u64, thread: &str, text: &str) -> Result<()> {
        let base = format!("{}/{id}", self.prs(repo, name));
        let (path, data) = match self.provider {
            Provider::Github => (format!("{base}/comments/{thread}/replies"), json!({"body": text})),
            Provider::Gitlab => (format!("{base}/discussions/{thread}/notes"), json!({"body": text})),
        };
        self.request(Method::POST, &path, Some(data)).await?;
        Ok(())
    }

    /// Marks a thread resolved. GitHub resolves review threads only through GraphQL by a thread
    /// node id dat doesn't have: there it is refused with a hint.
    pub async fn resolve(&self, repo: &Repo, name: &str, id: u64, thread: &str) -> Result<()> {
        match self.provider {
            Provider::Github => bail!("resolving a thread isn't available on GitHub from dat; resolve it on the PR page"),
            Provider::Gitlab => {
                let base = format!("{}/{id}", self.prs(repo, name));
                self.request(Method::PUT, &format!("{base}/discussions/{thread}?resolved=true"), None).await?;
                Ok(())
            }
        }
    }

    pub async fn set_review(
        &self,
        repo: &Repo,
        name: &str,
        id: u64,
        head: &str,
        verdict: &str,
    ) -> Result<()> {
        ensure!(
            matches!(verdict, "approve" | "request_changes"),
            "unknown review verdict"
        );
        let base = format!("{}/{id}", self.prs(repo, name));
        match self.provider {
            Provider::Github => {
                self.request(Method::POST, &format!("{base}/reviews"), Some(json!({"commit_id": head, "event": if verdict == "approve" { "APPROVE" } else { "REQUEST_CHANGES" }, "body": if verdict == "approve" { "Approved." } else { "Changes requested. See the review comments." }}))).await?;
            }
            Provider::Gitlab => {
                if verdict == "approve" {
                    // GitLab refuses the approval when the MR has moved past `head`.
                    self.request(
                        Method::POST,
                        &format!("{base}/approve"),
                        Some(json!({"sha": head})),
                    )
                    .await?;
                } else {
                    // GitLab's REST API has no blocking change-request verdict.
                    // Remove our previous approval, then record the request as a visible note.
                    let me = self.me().await?;
                    let approvals = self
                        .request(Method::GET, &format!("{base}/approvals"), None)
                        .await?;
                    if approvals["approved_by"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|u| u["user"]["id"].to_string() == me))
                    {
                        self.request(Method::POST, &format!("{base}/unapprove"), None)
                            .await?;
                    }
                    self.request(Method::POST, &format!("{base}/notes"), Some(json!({"body": "Changes requested. Please address the review comments before merging. (Recorded as a note; this does not set a blocking GitLab review verdict.)"}))).await?;
                }
            }
        }
        Ok(())
    }

    pub async fn ci(&self, repo: &Repo, name: &str, commit: &str) -> Result<Ci> {
        let base = self.repo_path(repo, name);
        let sha = segment(commit);
        let mut statuses = vec![];
        if self.provider == Provider::Github {
            let v = self
                .request(Method::GET, &format!("{base}/commits/{sha}/status"), None)
                .await?;
            if v["total_count"].as_u64().unwrap_or(0) > 0 {
                statuses.push((
                    v["state"].as_str().unwrap_or("pending").to_string(),
                    String::new(),
                ));
            }
            for check in self
                .pages(
                    &format!("{base}/commits/{sha}/check-runs?filter=latest"),
                    Some("check_runs"),
                )
                .await?
            {
                let state = if check["status"] != "completed" {
                    "pending"
                } else {
                    match check["conclusion"].as_str() {
                        Some("success" | "neutral" | "skipped") => "success",
                        _ => "failed",
                    }
                };
                statuses.push((
                    state.into(),
                    check["html_url"].as_str().unwrap_or_default().into(),
                ));
            }
        } else {
            for status in self
                .pages(&format!("{base}/repository/commits/{sha}/statuses"), None)
                .await?
            {
                statuses.push((
                    status["status"].as_str().unwrap_or("pending").into(),
                    status["target_url"].as_str().unwrap_or_default().into(),
                ));
            }
        }
        Ok(ci_status(&statuses))
    }

    /// Raw log of the failed job behind a `Ci::Failed` URL (Actions job / GitLab job page).
    pub async fn ci_log(&self, repo: &Repo, name: &str, url: &str) -> Result<String> {
        let base = self.repo_path(repo, name);
        let path = match self.provider {
            Provider::Github => format!("{base}/actions/jobs/{}/logs", crate::vcs::job_id(url, "/job/").context("not an Actions job URL")?),
            Provider::Gitlab => format!("{base}/jobs/{}/trace", crate::vcs::job_id(url, "/-/jobs/").context("not a GitLab job URL")?),
        };
        let res = self.authed(self.http.get(format!("{}{path}", self.api))).send().await
            .map_err(|_| anyhow::anyhow!("CI log request failed; check connectivity and provider access"))?;
        // GitHub answers with a redirect to a short-lived signed URL; the token stays here.
        let res = match res.headers().get(reqwest::header::LOCATION) {
            Some(to) if res.status().is_redirection() => self.http.get(to.to_str()?).send().await
                .map_err(|_| anyhow::anyhow!("CI log download failed; check connectivity and provider access"))?,
            _ => res,
        };
        ensure!(res.status().is_success(), "CI log request returned {}", res.status());
        Ok(res.text().await?)
    }
}

/// GitLab needs both line numbers for unchanged context in a diff discussion.
fn context_line(diff: &str, target: u64) -> Option<u64> {
    let (mut old, mut new) = (0, 0);
    for line in diff.lines() {
        if line.starts_with("@@ ") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            old = parts
                .get(1)?
                .trim_start_matches('-')
                .split(',')
                .next()?
                .parse()
                .ok()?;
            new = parts
                .get(2)?
                .trim_start_matches('+')
                .split(',')
                .next()?
                .parse()
                .ok()?;
        } else if line.starts_with(' ') {
            if new == target {
                return Some(old);
            }
            old += 1;
            new += 1;
        } else if line.starts_with('+') {
            new += 1;
        } else if line.starts_with('-') {
            old += 1;
        }
    }
    None
}

fn draft_title(title: &str, draft: bool) -> String {
    let title = title
        .strip_prefix("Draft: ")
        .or_else(|| title.strip_prefix("WIP: "))
        .unwrap_or(title);
    if draft {
        format!("Draft: {title}")
    } else {
        title.into()
    }
}

fn ci_status(statuses: &[(String, String)]) -> Ci {
    if statuses.is_empty() {
        return Ci::None;
    }
    if let Some((_, url)) = statuses
        .iter()
        .find(|(s, _)| matches!(s.as_str(), "failed" | "failure" | "error" | "canceled"))
    {
        return Ci::Failed { url: url.clone() };
    }
    if statuses
        .iter()
        .all(|(s, _)| matches!(s.as_str(), "success" | "skipped"))
    {
        Ci::Success
    } else {
        Ci::Pending
    }
}

fn info(provider: Provider, v: &Value) -> PrInfo {
    let s = |p: &str| {
        v.pointer(p)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let state = match provider {
        Provider::Github if v["merged_at"].is_string() || v["merged"] == true => "MERGED",
        Provider::Github if v["state"] == "closed" => "DECLINED",
        Provider::Gitlab if v["state"] == "merged" => "MERGED",
        Provider::Gitlab if v["state"] == "closed" => "DECLINED",
        _ => "OPEN",
    }
    .into();
    match provider {
        Provider::Github => PrInfo {
            id: v["number"].as_u64().unwrap_or_default(),
            url: s("/html_url"),
            title: s("/title"),
            description: s("/body"),
            author: s("/user/login"),
            branch: s("/head/ref"),
            dest: s("/base/ref"),
            head: s("/head/sha"),
            state,
            draft: v["draft"] == true,
        },
        Provider::Gitlab => PrInfo {
            id: v["iid"].as_u64().unwrap_or_default(),
            url: s("/web_url"),
            title: s("/title"),
            description: s("/description"),
            author: s("/author/name"),
            branch: s("/source_branch"),
            dest: s("/target_branch"),
            head: s("/sha"),
            state,
            draft: v["draft"] == true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Real HTTP requests against local fixtures; no provider accounts or posts.
    async fn server(
        provider: Provider,
        responses: Vec<Value>,
    ) -> (Hosted, tokio::task::JoinHandle<Vec<String>>) {
        let n = responses.len();
        let mut responses = responses.into_iter();
        serve(provider, n, move |_| responses.next().unwrap()).await
    }

    /// `n` requests, each answered by the first route whose path the request line contains.
    async fn routed(
        provider: Provider,
        n: usize,
        routes: Vec<(&'static str, Value)>,
    ) -> (Hosted, tokio::task::JoinHandle<Vec<String>>) {
        serve(provider, n, move |req| {
            let line = req.lines().next().unwrap_or_default();
            let path = line.split(['?', ' ']).nth(1).unwrap_or_default();
            routes
                .iter()
                .find(|(p, _)| path.ends_with(p))
                .unwrap_or_else(|| panic!("no route for {line}"))
                .1
                .clone()
        })
        .await
    }

    async fn serve(
        provider: Provider,
        n: usize,
        mut respond: impl FnMut(&str) -> Value + Send + 'static,
    ) -> (Hosted, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let mut requests = vec![];
            for _ in 0..n {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![];
                loop {
                    let mut chunk = [0u8; 4096];
                    let size = socket.read(&mut chunk).await.unwrap();
                    assert!(size > 0);
                    request.extend_from_slice(&chunk[..size]);
                    if let Some(start) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&request[..start]).to_lowercase();
                        let length = header
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(0);
                        if request.len() >= start + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8(request).unwrap();
                let body = respond(&request).to_string();
                requests.push(request);
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        (
            Hosted {
                provider,
                api,
                token: "test-token".into(),
                http: Client::builder().no_proxy().build().unwrap(),
            },
            handle,
        )
    }

    #[tokio::test]
    async fn github_create_review_comments_and_ci_use_native_endpoints() {
        let pr = json!({"number": 4, "html_url": "https://github.com/org/calc/pull/4", "state": "open", "head": {"sha": "abc", "ref": "feature"}, "base": {"ref": "main"}});
        let (vcs, server) = server(Provider::Github, vec![pr, json!({}), json!({}), json!({"total_count": 0}), json!({"check_runs": [{"status": "completed", "conclusion": "failure", "html_url": "https://ci/fail"}]})]).await;
        let repo: Repo = serde_yaml::from_str("vcs: github\nworkspace: org\nbase: main").unwrap();
        let pr = vcs
            .create_pr(&repo, "calc", "feature", "main", "Title", "Body", true)
            .await
            .unwrap();
        assert_eq!(pr.id, 4);
        vcs.post_comment(&repo, "calc", 4, "h1", "src/a.rs", Some(7), "fix")
            .await
            .unwrap();
        vcs.set_review(&repo, "calc", 4, "h1", "request_changes")
            .await
            .unwrap();
        assert_eq!(
            vcs.ci(&repo, "calc", "abc").await.unwrap(),
            Ci::Failed {
                url: "https://ci/fail".into()
            }
        );
        assert_eq!(vcs.fetch_ref(4), "refs/pull/4/head");
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /repos/org/calc/pulls "));
        assert!(requests[0].contains("\"draft\":true"));
        assert!(requests[1].starts_with("POST /repos/org/calc/pulls/4/comments "));
        assert!(
            requests[1].contains("\"commit_id\":\"h1\"")
                && requests[1].contains("\"side\":\"RIGHT\"")
        );
        assert!(requests[2].starts_with("POST /repos/org/calc/pulls/4/reviews "));
        assert!(requests[2].contains("REQUEST_CHANGES"));
        assert!(requests[2].contains("\"commit_id\":\"h1\""));
    }

    #[tokio::test]
    async fn gitlab_nested_project_uses_iid_and_diff_positions() {
        let pr = json!({"id": 900, "iid": 4, "web_url": "https://gitlab.com/group/nested/calc/-/merge_requests/4", "state": "opened", "source_branch": "feature", "target_branch": "main", "sha": "abc"});
        // The MR moved on (abc) after h1 was reviewed: its current diff renamed a different
        // file and changed the hunk, so the position must come from h1's version.
        let (vcs, server) = routed(Provider::Gitlab, 5, vec![
            ("/merge_requests", pr),
            ("/merge_requests/4/versions", json!([
                {"id": 12, "base_commit_sha": "base2", "start_commit_sha": "start2", "head_commit_sha": "abc"},
                {"id": 11, "base_commit_sha": "base", "start_commit_sha": "start", "head_commit_sha": "h1"}])),
            ("/merge_requests/4/versions/11", json!({"id": 11, "base_commit_sha": "base", "start_commit_sha": "start", "head_commit_sha": "h1",
                "diffs": [{"old_path": "src/orig.rs", "new_path": "src/a.rs", "diff": "@@ -3,2 +1,2 @@\n ctx\n-old\n+new"}]})),
            ("/merge_requests/4/diffs", json!([{"old_path": "src/old.rs", "new_path": "src/a.rs", "diff": "@@ -1 +1 @@\n-old\n+new"}])),
            ("/discussions", json!({})),
            ("/approve", json!({})),
        ]).await;
        let repo: Repo =
            serde_yaml::from_str("vcs: gitlab\nproject: group/nested/calc\nbase: main").unwrap();
        assert_eq!(
            vcs.create_pr(&repo, "alias", "feature", "release", "Title", "Body", true)
                .await
                .unwrap()
                .id,
            4
        );
        vcs.post_comment(&repo, "alias", 4, "h1", "src/a.rs", Some(1), "fix")
            .await
            .unwrap();
        vcs.set_review(&repo, "alias", 4, "h1", "approve")
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /projects/group%2Fnested%2Fcalc/merge_requests "));
        assert!(requests[0].contains("Draft: Title"));
        assert!(requests[0].contains("\"target_branch\":\"release\""), "the MR targets the given branch");
        assert!(requests[1]
            .starts_with("GET /projects/group%2Fnested%2Fcalc/merge_requests/4/versions"));
        assert!(requests[2]
            .starts_with("GET /projects/group%2Fnested%2Fcalc/merge_requests/4/versions/11 "));
        assert!(!requests.iter().any(|r| r.contains("/diffs")), "not the MR's current diff");
        assert!(requests[3].contains("/merge_requests/4/discussions "));
        assert!(requests[3].contains("\"old_path\":\"src/orig.rs\""));
        assert!(requests[3].contains("\"old_line\":3"));
        assert!(requests[3].contains("\"head_sha\":\"h1\""));
        assert!(requests[3].contains("\"base_sha\":\"base\""));
        assert!(requests[4]
            .starts_with("POST /projects/group%2Fnested%2Fcalc/merge_requests/4/approve "));
        assert!(requests[4].contains("\"sha\":\"h1\""));
        assert_eq!(vcs.fetch_ref(4), "refs/merge-requests/4/head");
    }

    #[tokio::test]
    async fn open_pr_for_looks_up_by_source_branch() {
        let gh = json!([{"number": 7, "html_url": "https://github.com/org/calc/pull/7", "state": "open"}]);
        let (vcs, srv) = server(Provider::Github, vec![gh, json!([])]).await;
        let repo: Repo = serde_yaml::from_str("vcs: github\nworkspace: org\nbase: main").unwrap();
        let pr = vcs.open_pr_for(&repo, "calc", "feat/P-1").await.unwrap();
        assert_eq!(pr, Some(Pr { id: 7, url: "https://github.com/org/calc/pull/7".into() }));
        assert_eq!(vcs.open_pr_for(&repo, "calc", "other").await.unwrap(), None);
        let requests = srv.await.unwrap();
        assert!(requests[0].starts_with("GET /repos/org/calc/pulls?state=open&head=org%3Afeat%2FP-1 "), "{}", requests[0]);

        let gl = json!([{"iid": 4, "web_url": "https://gitlab.com/group/calc/-/merge_requests/4", "state": "opened"}]);
        let (vcs, server) = server(Provider::Gitlab, vec![gl]).await;
        let repo: Repo = serde_yaml::from_str("vcs: gitlab\nproject: group/calc\nbase: main").unwrap();
        let pr = vcs.open_pr_for(&repo, "calc", "feat/P-1").await.unwrap().unwrap();
        assert_eq!((pr.id, pr.url.as_str()), (4, "https://gitlab.com/group/calc/-/merge_requests/4"));
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /projects/group%2Fcalc/merge_requests?state=opened&source_branch=feat%2FP-1 "), "{}", requests[0]);
    }

    /// GitHub keeps a PR's feedback in three lists: the conversation, inline comments, reviews.
    #[tokio::test]
    async fn github_pr_comments_include_inline_comments_and_review_texts() {
        let by = |login: &str| json!({"login": login, "type": "User"});
        let bot = json!({"login": "reviewer[bot]", "type": "Bot"});
        let (vcs, server) = routed(Provider::Github, 3, vec![
            ("/issues/4/comments", json!([{"id": 1, "body": "please add a test", "user": by("ann"), "created_at": "t3"}])),
            ("/pulls/4/comments", json!([
                {"id": 1, "body": "off by one", "path": "src/a.rs", "line": 7, "user": by("bob"), "created_at": "t1", "pull_request_review_id": 10},
                {"id": 2, "body": "moved since", "path": "src/a.rs", "line": null, "original_line": 3, "user": by("bob"), "created_at": "t2", "pull_request_review_id": 10},
                {"id": 3, "body": "whole file", "path": "src/b.rs", "line": null, "user": by("bob"), "created_at": "t2", "pull_request_review_id": 10},
                {"id": 4, "body": "my unsent draft", "path": "src/a.rs", "line": 9, "user": by("me"), "created_at": "t2", "pull_request_review_id": 11},
                {"id": 5, "body": "withdrawn", "path": "src/a.rs", "line": 9, "user": by("bob"), "created_at": "t2", "pull_request_review_id": 14},
                {"id": 6, "body": "nit", "path": "src/a.rs", "line": 9, "user": bot, "created_at": "t2", "pull_request_review_id": 15}])),
            ("/pulls/4/reviews", json!([
                {"id": 10, "body": "split this function", "state": "CHANGES_REQUESTED", "user": by("bob"), "submitted_at": "t2"},
                {"id": 11, "body": "unsent", "state": "PENDING", "user": by("me")},
                {"id": 12, "body": "LGTM", "state": "APPROVED", "user": by("ann"), "submitted_at": "t4"},
                {"id": 13, "body": "", "state": "COMMENTED", "user": by("ann"), "submitted_at": "t4"},
                {"id": 14, "body": "withdrawn too", "state": "DISMISSED", "user": by("bob"), "submitted_at": "t4"},
                {"id": 15, "body": "summary", "state": "COMMENTED", "user": bot, "submitted_at": "t4"}])),
        ]).await;
        let repo: Repo = serde_yaml::from_str("vcs: github\nworkspace: org\nbase: main").unwrap();
        let got: Vec<(String, String, String)> = vcs.pr_comments(&repo, "calc", 4).await.unwrap()
            .into_iter().map(|c| (c.id, c.author, c.body)).collect();
        let want = [
            // Ids of the three lists overlap; a conversation comment keeps the id runs have already stored as seen.
            ("inline-1", "bob", "`src/a.rs:7` off by one"),
            ("inline-2", "bob", "`src/a.rs:3` moved since"),
            ("inline-3", "bob", "`src/b.rs` whole file"),
            ("review-10", "bob", "split this function"),
            ("1", "ann", "please add a test"),
        ].map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()));
        assert_eq!(got, want);
        assert!(server.await.unwrap().iter().all(|r| r.starts_with("GET /repos/org/calc/")));
    }

    #[tokio::test]
    async fn gitlab_refuses_a_head_without_a_diff_version() {
        let (vcs, server) = server(
            Provider::Gitlab,
            vec![json!([
            {"base_commit_sha": "base", "start_commit_sha": "start", "head_commit_sha": "abc"}])],
        )
        .await;
        let repo: Repo =
            serde_yaml::from_str("vcs: gitlab\nproject: group/calc\nbase: main").unwrap();
        let err = vcs
            .post_comment(&repo, "calc", 4, "h1", "src/a.rs", Some(1), "fix")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("no diff version for the reviewed head h1"),
            "{err}"
        );
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("/merge_requests/4/versions"));
    }

    #[tokio::test]
    async fn external_ci_log_errors_are_not_silently_discarded() {
        let (hosted, server) = server(Provider::Gitlab, vec![]).await;
        let vcs = crate::vcs::Vcs::Hosted(hosted);
        let repo: Repo = serde_yaml::from_str("vcs: gitlab\nproject: group/calc").unwrap();
        let error = vcs.ci_log(&repo, "calc", "https://app.buddy.works/workspace/project/pipeline/1").await.unwrap_err();
        assert!(error.to_string().contains("not a GitLab job URL"), "{error}");
        assert!(server.await.unwrap().is_empty(), "provider token never goes to external CI");
    }

    #[test]
    fn provider_states_and_ci_fail_closed() {
        assert_eq!(
            info(
                Provider::Github,
                &json!({"state": "closed", "merged_at": "now"})
            )
            .state,
            "MERGED"
        );
        assert_eq!(
            info(
                Provider::Gitlab,
                &json!({"id": 900, "iid": 3, "state": "closed"})
            )
            .id,
            3
        );
        assert_eq!(ci_status(&[]), Ci::None);
        assert_eq!(ci_status(&[("running".into(), "".into())]), Ci::Pending);
        assert_eq!(
            ci_status(&[
                ("success".into(), "".into()),
                ("canceled".into(), "ci".into())
            ]),
            Ci::Failed { url: "ci".into() }
        );
        assert_eq!(segment("group/subgroup/repo"), "group%2Fsubgroup%2Frepo");
        assert_eq!(
            context_line("@@ -4,3 +4,4 @@\n keep\n+added\n more", 6),
            Some(5)
        );
        assert_eq!(
            context_line("@@ -4,3 +4,4 @@\n keep\n+added\n more", 5),
            None
        );
    }
}
