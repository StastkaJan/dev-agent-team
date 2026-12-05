//! Pull requests and CI status: Bitbucket Cloud, and `local` for tests.

use crate::profile::Repo;
use crate::git;
use crate::tracker::Comment;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    Hosted(crate::hosted_vcs::Hosted),
    /// `auth: None` → requests go through the `bkt` CLI and its login.
    Bitbucket { http: reqwest::Client, auth: Option<(String, String)> },
    Local { dir: PathBuf },
}

const API: &str = "https://api.bitbucket.org/2.0/repositories";

impl Vcs {
    pub fn for_repo(root: &Path, repo: &Repo) -> Result<Self> {
        match repo.vcs.as_str() {
            "github" | "gitlab" => Ok(Vcs::Hosted(crate::hosted_vcs::Hosted::new(root, repo)?)),
            "local" => Ok(Vcs::Local { dir: root.join("data/local/prs") }),
            "bitbucket" => {
                let env = crate::config::secrets(root)?;
                let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
                let auth = match (get("BITBUCKET_EMAIL"), get("BITBUCKET_TOKEN")) {
                    (Some(e), Some(t)) => Some((e, t)),
                    (None, None) => None,
                    _ => bail!(".env needs both BITBUCKET_EMAIL and BITBUCKET_TOKEN (or neither: bkt is used)"),
                };
                // The same timeout as hosted_vcs.rs: a stalled request is a lost connection, not a hang.
                let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(45)).build()?;
                Ok(Vcs::Bitbucket { http, auth })
            }
            other => bail!("unknown vcs {other}"),
        }
    }

    pub fn fetch_ref(&self, id: u64, branch: &str) -> String {
        match self { Vcs::Hosted(v) => v.fetch_ref(id), _ => branch.to_string() }
    }

    async fn bb(&self, method: reqwest::Method, url: String, body: Option<Value>) -> Result<Value> {
        let text = self.bb_text(method, url, body).await?;
        Ok(if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text)? })
    }

    async fn bb_text(&self, method: reqwest::Method, url: String, body: Option<Value>) -> Result<String> {
        let Vcs::Bitbucket { http, auth } = self else { unreachable!() };
        let Some((email, token)) = auth else { return bkt(method, &url, body).await };
        let mut req = http.request(method, url).basic_auth(email, Some(token));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await?;
        let status = res.status();
        let text = res.text().await?;
        if !status.is_success() {
            return Err(crate::net::status_error(status, format!("bitbucket {status}: {}", text.chars().take(300).collect::<String>())));
        }
        Ok(text)
    }

    fn local_pr(dir: &Path, name: &str, id: u64) -> PathBuf {
        dir.join(name).join(format!("{id}.json"))
    }

    /// Review page for a sandbox PR (`local://<repo>/pr/<id>` opens this file).
    fn write_local_page(dir: &Path, repo: &Repo, name: &str, id: u64, rec: &Value) -> Result<()> {
        let branch = rec["branch"].as_str().unwrap_or_default();
        let diff = repo
            .source_path()
            .and_then(|src| git::diff_refs(&src, &repo.base, branch).ok())
            .unwrap_or_default();
        std::fs::write(dir.join(name).join(format!("{id}.html")), local_page(name, id, rec, &diff))?;
        Ok(())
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
        match self {
            Vcs::Hosted(v) => v.create_pr(repo, name, branch, target, title, body, draft).await,
            Vcs::Local { dir } => {
                std::fs::create_dir_all(dir.join(name))?;
                let id = std::fs::read_dir(dir.join(name))?
                    .filter_map(|e| e.ok()?.path().file_stem()?.to_str()?.parse::<u64>().ok())
                    .max()
                    .unwrap_or(0)
                    + 1;
                let pr = Pr { id, url: format!("local://{name}/pr/{id}") };
                let rec = json!({"pr": pr, "branch": branch, "dest": target, "title": title, "body": body,
                    "draft": draft, "state": "OPEN"});
                std::fs::write(Self::local_pr(dir, name, id), serde_json::to_vec_pretty(&rec)?)?;
                Self::write_local_page(dir, repo, name, id, &rec)?;
                Ok(pr)
            }
            Vcs::Bitbucket { .. } => {
                let v = self
                    .bb(
                        reqwest::Method::POST,
                        format!("{API}/{}/pullrequests", repo.remote(name)),
                        Some(json!({"title": title, "description": body, "draft": draft,
                            "source": {"branch": {"name": branch}},
                            "destination": {"branch": {"name": target}},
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

    /// The open PR whose source is `branch`, if any (a publish that died after creating it).
    pub async fn open_pr_for(&self, repo: &Repo, name: &str, branch: &str) -> Result<Option<Pr>> {
        match self {
            Vcs::Hosted(v) => v.open_pr_for(repo, name, branch).await,
            Vcs::Local { dir } => {
                let Ok(entries) = std::fs::read_dir(dir.join(name)) else { return Ok(None) };
                let mut found = vec![];
                for p in entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")) {
                    let rec: Value = serde_json::from_slice(&std::fs::read(&p)?)?;
                    if rec["branch"] == branch && rec["state"].as_str().unwrap_or("OPEN") == "OPEN" {
                        found.push(serde_json::from_value::<Pr>(rec["pr"].clone())?);
                    }
                }
                Ok(found.into_iter().min_by_key(|p| p.id))
            }
            Vcs::Bitbucket { .. } => {
                let url = reqwest::Url::parse_with_params(
                    &format!("{API}/{}/pullrequests", repo.remote(name)),
                    &[("state", "OPEN".to_string()), ("q", format!("source.branch.name=\"{branch}\""))],
                )?;
                let v = self.bb(reqwest::Method::GET, url.to_string(), None).await?;
                Ok(v["values"].as_array().and_then(|a| a.first()).map(bb_info).map(|i| Pr { id: i.id, url: i.url }))
            }
        }
    }

    pub async fn update_pr(&self, repo: &Repo, name: &str, id: u64, body: &str, draft: bool) -> Result<()> {
        match self {
            Vcs::Hosted(v) => v.update_pr(repo, name, id, body, draft).await,
            Vcs::Local { dir } => {
                let path = Self::local_pr(dir, name, id);
                let mut rec: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
                rec["body"] = body.into();
                rec["draft"] = draft.into();
                std::fs::write(path, serde_json::to_vec_pretty(&rec)?)?;
                Self::write_local_page(dir, repo, name, id, &rec)?;
                Ok(())
            }
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/pullrequests/{id}", repo.remote(name));
                self.bb(reqwest::Method::PUT, url, Some(json!({"description": body, "draft": draft})))
                    .await?;
                Ok(())
            }
        }
    }

    /// OPEN | MERGED | DECLINED | SUPERSEDED
    pub async fn pr_state(&self, repo: &Repo, name: &str, id: u64) -> Result<String> {
        match self {
            Vcs::Hosted(v) => Ok(v.pr_info(repo, name, id).await?.state),
            Vcs::Local { dir } => {
                let rec: Value = serde_json::from_slice(&std::fs::read(Self::local_pr(dir, name, id))?)?;
                Ok(rec["state"].as_str().unwrap_or("OPEN").to_string())
            }
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/pullrequests/{id}", repo.remote(name));
                let v = self.bb(reqwest::Method::GET, url, None).await?;
                Ok(v["state"].as_str().unwrap_or("OPEN").to_string())
            }
        }
    }

    /// Comments on the PR; `by_me` is unknown for Bitbucket here (false).
    pub async fn pr_comments(&self, repo: &Repo, name: &str, id: u64) -> Result<Vec<Comment>> {
        match self {
            Vcs::Hosted(v) => v.pr_comments(repo, name, id).await,
            Vcs::Local { dir } => {
                let path = dir.join(name).join(format!("{id}.comments.yaml"));
                if !path.exists() {
                    return Ok(vec![]);
                }
                Ok(serde_yaml::from_str(&std::fs::read_to_string(path)?)?)
            }
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/pullrequests/{id}/comments?pagelen=100", repo.remote(name));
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
                        author: c["user"]["display_name"].as_str().unwrap_or_default().to_string(),
                        created: c["created_on"].as_str().unwrap_or_default().to_string(),
                    })
                    .collect())
            }
        }
    }

    /// Aggregate CI status of a commit (Bitbucket Pipelines reports here too).
    pub async fn ci(&self, repo: &Repo, name: &str, commit: &str) -> Result<Ci> {
        match self {
            Vcs::Hosted(v) => v.ci(repo, name, commit).await,
            // Local repos have no CI; gates already ran. Tests may script one per commit in
            // `<repo>/ci.json`: `{commit: "success" | "pending" | "none" | <failed url>}`.
            Vcs::Local { dir } => Ok(std::fs::read(dir.join(name).join("ci.json")).ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v[commit].as_str().map(str::to_string))
                .map_or(Ci::Success, |s| match s.as_str() {
                    "success" => Ci::Success,
                    "pending" => Ci::Pending,
                    "none" => Ci::None,
                    url => Ci::Failed { url: url.to_string() },
                })),
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/commit/{commit}/statuses?pagelen=50", repo.remote(name));
                let v = self.bb(reqwest::Method::GET, url, None).await?;
                Ok(aggregate(v["values"].as_array().map(Vec::as_slice).unwrap_or_default()))
            }
        }
    }

    /// Tail of the failed job's log behind a `Ci::Failed` URL, so the fixing agent sees
    /// why CI failed. Keep retrieval errors so the runner can wait for evidence.
    pub async fn ci_log(&self, repo: &Repo, name: &str, url: &str) -> Result<String> {
        let log = match self {
            Vcs::Hosted(v) => v.ci_log(repo, name, url).await,
            Vcs::Local { .. } => return Ok(String::new()),
            Vcs::Bitbucket { .. } => self.pipeline_log(repo, name, url).await,
        };
        log.map(|l| crate::gates::tail(&l))
    }

    /// Bitbucket Pipelines: log of the first failed step of the build in the status URL.
    async fn pipeline_log(&self, repo: &Repo, name: &str, url: &str) -> Result<String> {
        let build = job_id(url, "/results/").context("not a Pipelines URL")?;
        let steps = format!("{API}/{}/pipelines/{build}/steps", repo.remote(name));
        let v = self.bb(reqwest::Method::GET, format!("{steps}?pagelen=100"), None).await?;
        let step = v["values"].as_array().into_iter().flatten()
            .find(|s| matches!(s["state"]["result"]["name"].as_str(), Some("FAILED" | "ERROR")))
            .and_then(|s| s["uuid"].as_str())
            .context("no failed step")?;
        self.bb_text(reqwest::Method::GET, format!("{steps}/{step}/log"), None).await
    }

    // ---------- review track (§3.5): PRs by others ----------

    /// Who "me" is for `review_requests` (Bitbucket user uuid); look it up once.
    pub async fn me(&self) -> Result<String> {
        match self {
            Vcs::Hosted(v) => v.me().await,
            Vcs::Local { .. } => Ok("me".into()),
            Vcs::Bitbucket { .. } => {
                let me = self.bb(reqwest::Method::GET, "https://api.bitbucket.org/2.0/user".into(), None).await?;
                Ok(me["uuid"].as_str().context("bitbucket user uuid")?.to_string())
            }
        }
    }

    /// Open PRs in this repo where `me` is a reviewer.
    pub async fn review_requests(&self, repo: &Repo, name: &str, me: &str) -> Result<Vec<PrInfo>> {
        match self {
            Vcs::Hosted(v) => v.review_requests(repo, name, me).await,
            Vcs::Local { dir } => {
                let Ok(entries) = std::fs::read_dir(dir.join(name)) else { return Ok(vec![]) };
                let mut out = vec![];
                for e in entries.flatten() {
                    let p = e.path();
                    if p.extension().is_some_and(|x| x == "json") {
                        let rec: Value = serde_json::from_slice(&std::fs::read(&p)?)?;
                        let mine = rec["reviewers"].as_array().is_some_and(|r| r.iter().any(|x| x == me));
                        if mine && rec["state"].as_str().unwrap_or("OPEN") == "OPEN" {
                            out.push(local_info(repo, &rec)?);
                        }
                    }
                }
                out.sort_by_key(|p| p.id);
                Ok(out)
            }
            Vcs::Bitbucket { .. } => {
                let uuid = me;
                let url = reqwest::Url::parse_with_params(
                    &format!("{API}/{}/pullrequests", repo.remote(name)),
                    &[("q", format!("reviewers.uuid=\"{uuid}\" AND state=\"OPEN\"")), ("pagelen", "50".into())],
                )?;
                let v = self.bb(reqwest::Method::GET, url.to_string(), None).await?;
                Ok(v["values"].as_array().into_iter().flatten().map(bb_info).collect())
            }
        }
    }

    pub async fn pr_info(&self, repo: &Repo, name: &str, id: u64) -> Result<PrInfo> {
        match self {
            Vcs::Hosted(v) => v.pr_info(repo, name, id).await,
            Vcs::Local { dir } => local_info(repo, &serde_json::from_slice(&std::fs::read(Self::local_pr(dir, name, id))?)?),
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/pullrequests/{id}", repo.remote(name));
                Ok(bb_info(&self.bb(reqwest::Method::GET, url, None).await?))
            }
        }
    }

    /// Inline comment on the new side of the diff; `line: None` = file-level.
    /// `head` is the reviewed commit: GitHub and GitLab bind the comment (and
    /// `set_review` the verdict) to it. Bitbucket has no revision binding, so
    /// there it is ignored and the caller's head pre-check is the only guard.
    #[allow(clippy::too_many_arguments)]
    pub async fn post_comment(&self, repo: &Repo, name: &str, id: u64, head: &str, file: &str, line: Option<u64>, text: &str) -> Result<Posted> {
        match self {
            Vcs::Hosted(v) => v.post_comment(repo, name, id, head, file, line, text).await,
            Vcs::Local { dir } => {
                // The comment's id is its line number in the log.
                let path = dir.join(name).join(format!("{id}.review.jsonl"));
                let n = std::fs::read_to_string(&path).map(|s| s.lines().count()).unwrap_or(0) + 1;
                Self::local_append(&path, json!({"file": file, "line": line, "text": text, "head": head, "id": format!("c{n}")}))?;
                Ok(Posted { id: format!("c{n}"), thread: format!("c{n}") })
            }
            Vcs::Bitbucket { .. } => {
                let mut inline = json!({"path": file});
                if let Some(l) = line {
                    inline["to"] = l.into();
                }
                let url = format!("{API}/{}/pullrequests/{id}/comments", repo.remote(name));
                let v = self.bb(reqwest::Method::POST, url, Some(json!({"content": {"raw": text}, "inline": inline}))).await?;
                Ok(Posted::from_response(&v))
            }
        }
    }

    /// A reply on the thread of an earlier comment (ADR 0031): never a new top-level comment.
    pub async fn reply(&self, repo: &Repo, name: &str, id: u64, thread: &str, text: &str) -> Result<()> {
        match self {
            Vcs::Hosted(v) => v.reply(repo, name, id, thread, text).await,
            Vcs::Local { dir } => Self::local_append(&dir.join(name).join(format!("{id}.review.jsonl")), json!({"reply_to": thread, "text": text})),
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/pullrequests/{id}/comments", repo.remote(name));
                let parent: Value = thread.parse::<u64>().map(Value::from).unwrap_or_else(|_| thread.into());
                self.bb(reqwest::Method::POST, url, Some(json!({"content": {"raw": text}, "parent": {"id": parent}}))).await?;
                Ok(())
            }
        }
    }

    /// Marks an earlier comment's thread resolved (ADR 0031).
    pub async fn resolve(&self, repo: &Repo, name: &str, id: u64, thread: &str) -> Result<()> {
        match self {
            Vcs::Hosted(v) => v.resolve(repo, name, id, thread).await,
            Vcs::Local { dir } => Self::local_append(&dir.join(name).join(format!("{id}.review.jsonl")), json!({"resolve": thread})),
            Vcs::Bitbucket { .. } => {
                let url = format!("{API}/{}/pullrequests/{id}/comments/{thread}/resolve", repo.remote(name));
                self.bb(reqwest::Method::POST, url, None).await?;
                Ok(())
            }
        }
    }

    fn local_append(path: &Path, rec: Value) -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(f, "{rec}")?;
        Ok(())
    }

    /// `approve` | `request_changes`.
    pub async fn set_review(&self, repo: &Repo, name: &str, id: u64, head: &str, verdict: &str) -> Result<()> {
        match self {
            Vcs::Hosted(v) => v.set_review(repo, name, id, head, verdict).await,
            Vcs::Local { dir } => {
                let path = Self::local_pr(dir, name, id);
                let mut rec: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
                rec["my_review"] = verdict.into();
                rec["my_review_head"] = head.into();
                std::fs::write(path, serde_json::to_vec_pretty(&rec)?)?;
                Ok(())
            }
            Vcs::Bitbucket { .. } => {
                let action = match verdict {
                    "approve" => "approve",
                    "request_changes" => "request-changes",
                    other => bail!("unknown verdict {other}"),
                };
                let url = format!("{API}/{}/pullrequests/{id}/{action}", repo.remote(name));
                self.bb(reqwest::Method::POST, url, None).await?;
                Ok(())
            }
        }
    }
}

/// A posted comment's identity on the forge: its id and the thread a reply goes to.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Posted {
    pub id: String,
    pub thread: String,
}

impl Posted {
    /// From a forge's create response: Bitbucket and GitHub return the comment `id` (replies go
    /// to it); a GitLab discussion returns its own `id` (string), a note its numeric `id`.
    pub fn from_response(v: &Value) -> Posted {
        let id = match &v["id"] { Value::String(s) => s.clone(), Value::Number(n) => n.to_string(), _ => String::new() };
        Posted { thread: id.clone(), id }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrInfo {
    pub id: u64,
    pub url: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub branch: String,
    pub dest: String,
    /// Head commit; Bitbucket gives a 12-char prefix.
    pub head: String,
    /// OPEN | MERGED | DECLINED | SUPERSEDED
    pub state: String,
    #[serde(default)]
    pub draft: bool,
}

fn bb_info(v: &Value) -> PrInfo {
    let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or_default().to_string();
    PrInfo {
        id: v["id"].as_u64().unwrap_or_default(),
        url: s("/links/html/href"),
        title: s("/title"),
        description: s("/description"),
        author: s("/author/display_name"),
        branch: s("/source/branch/name"),
        dest: s("/destination/branch/name"),
        head: s("/source/commit/hash"),
        state: s("/state"),
        draft: v["draft"] == true,
    }
}

/// Sandbox PR record → info; head read from the source checkout.
fn local_info(repo: &Repo, rec: &Value) -> Result<PrInfo> {
    let s = |k: &str| rec[k].as_str().unwrap_or_default().to_string();
    let branch = s("branch");
    let head = match repo.source_path() {
        Some(src) => git::rev_parse(&src, &branch).unwrap_or_default(),
        None => String::new(),
    };
    Ok(PrInfo {
        id: rec["pr"]["id"].as_u64().context("pr.id")?,
        url: rec["pr"]["url"].as_str().unwrap_or_default().to_string(),
        title: s("title"),
        description: s("body"),
        author: s("author"),
        dest: rec["dest"].as_str().unwrap_or(&repo.base).to_string(),
        branch,
        head,
        state: rec["state"].as_str().unwrap_or("OPEN").to_string(),
        draft: rec["draft"] == true,
    })
}

/// Same request through `bkt api` (uses the CLI's own Bitbucket login).
async fn bkt(method: reqwest::Method, url: &str, body: Option<Value>) -> Result<String> {
    let u = reqwest::Url::parse(url)?;
    let mut cmd = tokio::process::Command::new("bkt");
    cmd.args(["api", u.path(), "-X", method.as_str()]);
    for (k, v) in u.query_pairs() {
        cmd.arg("-P").arg(format!("{k}={v}"));
    }
    if let Some(b) = body {
        cmd.arg("-d").arg(b.to_string());
    }
    let out = cmd.output().await.context("running bkt (install it, or set BITBUCKET_EMAIL/BITBUCKET_TOKEN in .env)")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(crate::net::cli_error(format!("bkt api {}: {}", u.path(), err.trim().chars().take(300).collect::<String>()), &err));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Number after `marker` in a CI page URL: `.../job/123`, `.../-/jobs/123`, `...#!/results/123`.
pub(crate) fn job_id(url: &str, marker: &str) -> Option<u64> {
    let rest = url.rsplit_once(marker)?.1;
    rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())].parse().ok()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn local_page(name: &str, id: u64, rec: &Value, diff: &str) -> String {
    let text = |k: &str| esc(rec[k].as_str().unwrap_or_default());
    let lines: String = diff
        .lines()
        .map(|l| {
            let class = match l.chars().next() {
                Some('+') if !l.starts_with("+++") => "add",
                Some('-') if !l.starts_with("---") => "del",
                Some('@') => "hunk",
                _ if l.starts_with("diff ") => "file",
                _ => "",
            };
            format!("<div class=\"{class}\">{}</div>", esc(l))
        })
        .collect();
    format!(
        r#"<!doctype html><meta charset="utf-8"><title>{name} PR {id}: {title}</title>
<style>body{{font:14px/1.45 system-ui,sans-serif;max-width:1100px;margin:24px auto;padding:0 16px}}
.meta{{color:#6b7486}}pre.body{{white-space:pre-wrap;background:#f6f7f9;padding:12px;border-radius:8px}}
.diff{{font:12px/1.4 ui-monospace,monospace;border:1px solid #e1e4ea;border-radius:8px;overflow:auto}}
.diff div{{white-space:pre;padding:0 8px}}.add{{background:#e6ffec}}.del{{background:#ffebe9}}
.hunk{{color:#6b7486;background:#f6f8fa}}.file{{font-weight:600;background:#eef1f6;padding:4px 8px!important}}</style>
<h1>{title}</h1>
<p class="meta">{name} · PR {id} · branch <code>{branch}</code> · {state}{draft} · local sandbox PR</p>
<pre class="body">{body}</pre><h2>Diff</h2><div class="diff">{lines}</div>"#,
        title = text("title"),
        branch = text("branch"),
        state = text("state"),
        draft = if rec["draft"] == true { " (draft)" } else { "" },
        body = text("body"),
    )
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

    #[tokio::test]
    async fn local_pr_ids_ignore_review_pages() {
        let tmp = tempfile::tempdir().unwrap();
        let vcs = Vcs::Local { dir: tmp.path().to_path_buf() };
        let repo: Repo = serde_yaml::from_str("vcs: local").unwrap();
        let a = vcs.create_pr(&repo, "calc", "b1", "master", "t", "", false).await.unwrap();
        let b = vcs.create_pr(&repo, "calc", "b2", "master", "t", "", false).await.unwrap();
        assert_eq!((a.id, b.id), (1, 2));
        assert!(tmp.path().join("calc/1.html").exists());
    }

    #[tokio::test]
    async fn local_open_pr_for_finds_the_open_pr_of_a_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let vcs = Vcs::Local { dir: tmp.path().to_path_buf() };
        let repo: Repo = serde_yaml::from_str("vcs: local").unwrap();
        assert_eq!(vcs.open_pr_for(&repo, "calc", "b1").await.unwrap(), None, "no PR directory yet");
        let a = vcs.create_pr(&repo, "calc", "b1", "release", "t", "", false).await.unwrap();
        vcs.create_pr(&repo, "calc", "b2", "master", "t", "", false).await.unwrap();
        assert_eq!(vcs.open_pr_for(&repo, "calc", "b1").await.unwrap(), Some(a.clone()));
        assert_eq!(vcs.pr_info(&repo, "calc", a.id).await.unwrap().dest, "release");
        let path = tmp.path().join("calc/1.json");
        let mut rec: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        rec["state"] = "MERGED".into();
        std::fs::write(&path, rec.to_string()).unwrap();
        assert_eq!(vcs.open_pr_for(&repo, "calc", "b1").await.unwrap(), None, "only an open one");
    }

    #[test]
    fn local_page_escapes_and_colours() {
        let rec = json!({"title": "Add <b>", "branch": "e2e-X", "state": "OPEN", "draft": true, "body": "a & b"});
        let html = local_page("calc", 3, &rec, "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new <i>");
        assert!(html.contains("Add &lt;b&gt;") && html.contains("a &amp; b") && html.contains("(draft)"));
        assert!(html.contains(r#"<div class="add">+new &lt;i&gt;</div>"#));
        assert!(html.contains(r#"<div class="del">-old</div>"#));
        assert!(html.contains(r#"<div class="">+++ b/x</div>"#));
    }

    #[test]
    fn ci_job_ids() {
        assert_eq!(job_id("https://github.com/o/r/actions/runs/9/job/123", "/job/"), Some(123));
        assert_eq!(job_id("https://gitlab.com/g/p/-/jobs/77", "/-/jobs/"), Some(77));
        assert_eq!(job_id("https://bitbucket.org/w/r/addon/pipelines/home#!/results/42", "/results/"), Some(42));
        assert_eq!(job_id("https://ci.example/build", "/job/"), None);
    }

    #[test]
    fn ci_aggregation() {
        let s = |v: &str| json!({"state": v, "url": "u"});
        assert_eq!(aggregate(&[]), Ci::None);
        assert_eq!(aggregate(&[s("SUCCESSFUL"), s("INPROGRESS")]), Ci::Pending);
        assert_eq!(aggregate(&[s("SUCCESSFUL"), s("SUCCESSFUL")]), Ci::Success);
        assert_eq!(aggregate(&[s("INPROGRESS"), s("FAILED")]), Ci::Failed { url: "u".into() });
    }
}
