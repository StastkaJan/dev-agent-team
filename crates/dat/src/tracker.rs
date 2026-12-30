//! Issue tracker adapters: Jira Cloud, and `local` (YAML files) for tests.
//! Credentials live only here, in the orchestrator (ARCHITECTURE.md §9).

use crate::profile;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Comment {
    #[serde(default)]
    pub id: String,
    /// Written by the user the system works for (only these can trigger).
    pub by_me: bool,
    pub body: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub created: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Issue {
    pub key: String,
    pub summary: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub comments: Vec<Comment>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub priority: String,
    /// Tracker's priority order, 1 = highest (Jira priority id).
    #[serde(default)]
    pub priority_rank: Option<u32>,
    /// ISO 8601 timestamps / date, as the tracker gives them.
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub due: String,
    /// The tracker's issue type (Jira `issuetype`: Bug, Story, Task); ADR 0032's escape report.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub issue_type: String,
}

impl Issue {
    /// One of my comments has the keyword as a whole word: `@dat`, not `@data`.
    pub fn triggered(&self, keyword: &str) -> bool {
        self.comments.iter().filter(|c| c.by_me).any(|c| c.body.match_indices(keyword)
            .any(|(i, k)| !c.body[i + k.len()..].starts_with(|n: char| n.is_alphanumeric() || n == '_')))
    }

    /// Changes when the issue text or my comments change; others' comments
    /// don't re-trigger work.
    pub fn content_hash(&self) -> String {
        let mut parts = vec![self.summary.as_str(), self.description.as_str()];
        parts.extend(self.comments.iter().filter(|c| c.by_me).map(|c| c.body.as_str()));
        format!("{:016x}", fnv1a(parts.join("\u{1f}").as_bytes()))
    }
}

/// Stable across Rust versions, unlike DefaultHasher; hashes are persisted.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
}

pub enum Tracker {
    Jira { http: reqwest::Client, base: String, email: String, token: String, me: String },
    /// Jira through the `acli` CLI and its browser login (no token in .env).
    Acli { base: String, me: String },
    Local { dir: PathBuf },
}

impl Tracker {
    pub async fn connect(root: &Path, p: &profile::Profile) -> Result<Self> {
        match p.tracker.kind.as_str() {
            "local" => Ok(Tracker::Local { dir: root.join(&p.tracker.local_dir) }),
            "jira" => {
                let crate::connections::Auth::Secret { user: email, token, .. } = crate::connections::resolve(root, "jira", "")? else {
                    let base = p.tracker.base_url.trim_end_matches('/').to_string();
                    // accountId never changes; looking it up costs a ~2 s acli call.
                    let cache = root.join("data/cache/jira-me");
                    let me = match std::fs::read_to_string(&cache) {
                        Ok(me) if !me.trim().is_empty() => me.trim().to_string(),
                        _ => {
                            let me = acli_me().await.context(
                                "Jira not connected: run `acli jira auth login --web`, or set JIRA_EMAIL and JIRA_TOKEN in .env")?;
                            std::fs::create_dir_all(cache.parent().unwrap())?;
                            std::fs::write(&cache, &me)?;
                            me
                        }
                    };
                    return Ok(Tracker::Acli { base, me });
                };
                let http = reqwest::Client::builder().timeout(crate::net::CALL_TIMEOUT).build()?;
                let base = p.tracker.base_url.trim_end_matches('/').to_string();
                let me: Value = http
                    .get(format!("{base}/rest/api/3/myself"))
                    .basic_auth(&email, Some(&token))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let me = me["accountId"].as_str().context("myself.accountId")?.to_string();
                Ok(Tracker::Jira { http, base, email, token, me })
            }
            other => bail!("unknown tracker kind {other}"),
        }
    }

    /// Issues matching `jql` (local tracker: all of them).
    pub async fn search(&self, jql: &str) -> Result<Vec<Issue>> {
        match self {
            Tracker::Local { dir } => {
                let Ok(entries) = std::fs::read_dir(dir) else { return Ok(vec![]) };
                let mut issues = vec![];
                for e in entries.flatten() {
                    if e.path().extension().is_some_and(|x| x == "yaml") {
                        issues.push(serde_yaml::from_str::<Issue>(&std::fs::read_to_string(e.path())?)?);
                    }
                }
                // Same order as the Jira query: recently updated first.
                issues.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.key.cmp(&b.key)));
                Ok(issues)
            }
            Tracker::Jira { http, base, email, token, me } => {
                let body = json!({"jql": jql, "maxResults": 100, "fields": FIELDS});
                let res: Value = http
                    .post(format!("{base}/rest/api/3/search/jql"))
                    .basic_auth(email, Some(token))
                    .json(&body)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                Ok(res["issues"].as_array().into_iter().flatten().map(|i| jira_issue(i, base, me)).collect())
            }
            Tracker::Acli { base, me } => {
                // acli search can't return comments or dates: list keys, then view each.
                let v = acli(&["jira", "workitem", "search", "--jql", jql, "--fields", "summary", "--limit", "100",
                    "--json"]).await?;
                let keys: Vec<String> =
                    v.as_array().into_iter().flatten().filter_map(|i| i["key"].as_str().map(String::from)).collect();
                let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
                let mut set = tokio::task::JoinSet::new();
                for (n, key) in keys.into_iter().enumerate() {
                    let sem = sem.clone();
                    set.spawn(async move {
                        let _permit = sem.acquire().await;
                        (n, acli(&["jira", "workitem", "view", &key, "--fields", &FIELDS.join(","), "--json"]).await)
                    });
                }
                let mut got = vec![];
                while let Some(r) = set.join_next().await {
                    let (n, v) = r?;
                    got.push((n, jira_issue(&v?, base, me)));
                }
                got.sort_by_key(|(n, _)| *n); // keep the JQL order
                Ok(got.into_iter().map(|(_, i)| i).collect())
            }
        }
    }

    pub async fn get(&self, key: &str) -> Result<Issue> {
        match self {
            Tracker::Local { dir } => {
                let path = dir.join(format!("{key}.yaml"));
                Ok(serde_yaml::from_str(&std::fs::read_to_string(&path).with_context(|| format!("no local issue {key}"))?)?)
            }
            Tracker::Jira { http, base, email, token, me } => {
                let v: Value = http
                    .get(format!("{base}/rest/api/3/issue/{key}"))
                    .query(&[("fields", FIELDS.join(","))])
                    .basic_auth(email, Some(token))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                Ok(jira_issue(&v, base, me))
            }
            Tracker::Acli { base, me } => {
                let v = acli(&["jira", "workitem", "view", key, "--fields", &FIELDS.join(","), "--json"]).await?;
                Ok(jira_issue(&v, base, me))
            }
        }
    }

    /// Whether a comment on `key` contains `marker`: the effect runner's check before it writes
    /// a comment again (ADR 0013).
    pub async fn has_comment(&self, key: &str, marker: &str) -> Result<bool> {
        match self {
            Tracker::Local { dir } => match std::fs::read_to_string(dir.join(format!("{key}.comments.log"))) {
                Ok(log) => Ok(log.contains(marker)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            },
            Tracker::Jira { .. } | Tracker::Acli { .. } => Ok(self.get(key).await?.comments.iter().any(|c| c.body.contains(marker))),
        }
    }

    pub async fn comment(&self, key: &str, text: &str) -> Result<()> {
        match self {
            Tracker::Local { dir } => {
                use std::io::Write;
                std::fs::create_dir_all(dir)?;
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join(format!("{key}.comments.log")))?;
                writeln!(f, "{text}\n---")?;
                Ok(())
            }
            Tracker::Jira { http, base, email, token, .. } => {
                http.post(format!("{base}/rest/api/3/issue/{key}/comment"))
                    .basic_auth(email, Some(token))
                    .json(&json!({"body": to_adf(text)}))
                    .send()
                    .await?
                    .error_for_status()?;
                Ok(())
            }
            Tracker::Acli { .. } => {
                acli(&["jira", "workitem", "comment", "create", "--key", key, "--body", &to_adf(text).to_string(), "--json"]).await?;
                Ok(())
            }
        }
    }
}

async fn acli(args: &[&str]) -> Result<Value> {
    let call = tokio::process::Command::new("acli").args(args).kill_on_drop(true).output();
    let out = tokio::time::timeout(crate::net::CALL_TIMEOUT, call).await
        .map_err(|_| crate::net::Offline(format!("acli {} timed out", args[..3.min(args.len())].join(" "))))?
        .context("running acli (https://developer.atlassian.com/cloud/acli/)")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
        return Err(crate::net::cli_error(format!("acli {}: {}", args[..3.min(args.len())].join(" "), err.trim().chars().take(300).collect::<String>()), &err));
    }
    let text = String::from_utf8(out.stdout)?;
    Ok(if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text)? })
}

/// My accountId (comment authorship decides what triggers work).
async fn acli_me() -> Result<String> {
    for jql in ["assignee = currentUser() ORDER BY updated DESC", "reporter = currentUser() ORDER BY updated DESC"] {
        let v = acli(&["jira", "workitem", "search", "--jql", jql, "--fields", "assignee,reporter", "--limit", "1", "--json"]).await?;
        let first = v.as_array().and_then(|a| a.first()).cloned().unwrap_or_else(|| v["issues"][0].clone());
        let field = if jql.starts_with("assignee") { "assignee" } else { "reporter" };
        if let Some(id) = first["fields"][field]["accountId"].as_str() {
            return Ok(id.to_string());
        }
    }
    bail!("could not find my Jira accountId (no issue assigned to or reported by me)")
}

const FIELDS: [&str; 10] =
    ["summary", "description", "labels", "comment", "status", "priority", "created", "updated", "duedate", "issuetype"];

fn jira_issue(i: &Value, base: &str, me: &str) -> Issue {
    let f = &i["fields"];
    let key = i["key"].as_str().unwrap_or_default().to_string();
    Issue {
        url: format!("{base}/browse/{key}"),
        summary: f["summary"].as_str().unwrap_or_default().to_string(),
        status: f["status"]["name"].as_str().unwrap_or_default().to_string(),
        priority: f["priority"]["name"].as_str().unwrap_or_default().to_string(),
        priority_rank: f["priority"]["id"].as_str().and_then(|id| id.parse().ok()),
        created: f["created"].as_str().unwrap_or_default().to_string(),
        updated: f["updated"].as_str().unwrap_or_default().to_string(),
        due: f["duedate"].as_str().unwrap_or_default().to_string(),
        issue_type: f["issuetype"]["name"].as_str().unwrap_or_default().to_string(),
        description: adf_text(&f["description"]),
        labels: f["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l.as_str().map(String::from))
            .collect(),
        comments: f["comment"]["comments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| Comment {
                id: c["id"].as_str().unwrap_or_default().to_string(),
                by_me: c["author"]["accountId"].as_str() == Some(me),
                body: adf_text(&c["body"]),
                author: c["author"]["displayName"].as_str().unwrap_or_default().to_string(),
                created: c["created"].as_str().unwrap_or_default().to_string(),
            })
            .collect(),
        key,
    }
}

/// Atlassian Document Format → plain text (block nodes end with a newline).
pub fn adf_text(node: &Value) -> String {
    let mut out = String::new();
    fn walk(n: &Value, out: &mut String) {
        if let Some(t) = n["text"].as_str() {
            out.push_str(t);
        }
        if let Some(url) = n["attrs"]["url"].as_str() {
            out.push_str(url);
        }
        for c in n["content"].as_array().into_iter().flatten() {
            walk(c, out);
        }
        if matches!(n["type"].as_str(), Some("paragraph" | "heading" | "listItem" | "codeBlock")) {
            out.push('\n');
        }
    }
    walk(node, &mut out);
    out.trim_end().to_string()
}

/// Plain text → ADF; one paragraph per line, URLs become links.
pub fn to_adf(text: &str) -> Value {
    let paragraph = |line: &str| {
        let mut nodes: Vec<Value> = vec![];
        let mut plain = String::new();
        for (i, word) in line.split(' ').enumerate() {
            if i > 0 {
                plain.push(' ');
            }
            if word.starts_with("http://") || word.starts_with("https://") {
                if !plain.is_empty() {
                    nodes.push(json!({"type": "text", "text": std::mem::take(&mut plain)}));
                }
                nodes.push(json!({"type": "text", "text": word,
                    "marks": [{"type": "link", "attrs": {"href": word}}]}));
            } else {
                plain.push_str(word);
            }
        }
        if !plain.is_empty() {
            nodes.push(json!({"type": "text", "text": plain}));
        }
        json!({"type": "paragraph", "content": nodes})
    };
    json!({"type": "doc", "version": 1, "content": text.lines().map(paragraph).collect::<Vec<_>>()})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(comments: Vec<(bool, &str)>) -> Issue {
        Issue {
            key: "PL-1".into(),
            summary: "S".into(),
            description: "D".into(),
            labels: vec![],
            url: String::new(),
            status: String::new(),
            priority: String::new(),
            priority_rank: None,
            created: String::new(),
            updated: String::new(),
            due: String::new(),
            issue_type: String::new(),
            comments: comments
                .into_iter()
                .map(|(by_me, b)| Comment { id: String::new(), by_me, body: b.into(), author: String::new(), created: String::new() })
                .collect(),
        }
    }

    /// Virtual time: the wait takes no real time, and a call without a limit fails here.
    #[tokio::test(start_paused = true)]
    async fn a_jira_that_never_answers_is_a_lost_connection() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), &format!("tracker: {{kind: jira, base_url: 'http://{}', trigger_keyword: '@x'}}\n", silent.local_addr().unwrap()), "{}\n");
        std::fs::write(tmp.path().join(".env"), "JIRA_EMAIL=e@example.com\nJIRA_TOKEN=t\n").unwrap();
        let p = profile::load(tmp.path(), "t").unwrap();
        let limit = crate::net::CALL_TIMEOUT * 2;
        let Err(e) = tokio::time::timeout(limit, Tracker::connect(tmp.path(), &p)).await.expect("the call has a time limit") else { panic!("connected") };
        assert!(crate::net::is_offline(&e), "{e:#}");
    }

    #[test]
    fn only_my_comments_trigger_and_change_hash() {
        assert!(!issue(vec![(false, "@dat do it")]).triggered("@dat"));
        for mine in ["@dat do it", "please @dat", "@data first, then @dat: go", "@dat\ndo it"] {
            assert!(issue(vec![(true, mine)]).triggered("@dat"), "{mine}");
        }
        for other in ["ask @data", "@dat_team", "@dať", "dat"] {
            assert!(!issue(vec![(true, other)]).triggered("@dat"), "{other}");
        }
        let base = issue(vec![(true, "@dat do it")]).content_hash();
        assert_eq!(base, issue(vec![(true, "@dat do it"), (false, "lgtm")]).content_hash());
        assert_ne!(base, issue(vec![(true, "@dat do it"), (true, "also X")]).content_hash());
        assert_eq!(base.len(), 16);
    }

    #[test]
    fn adf_round_trip() {
        let adf: Value = serde_json::from_str(r#"{"type":"doc","content":[
            {"type":"paragraph","content":[{"type":"text","text":"Fix "},{"type":"inlineCard","attrs":{"url":"https://x.io/a"}}]},
            {"type":"bulletList","content":[{"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"one"}]}]}]}]}"#).unwrap();
        assert_eq!(adf_text(&adf), "Fix https://x.io/a\none");
        let doc = to_adf("PR: https://bb.org/pr/1 done\nsecond");
        assert_eq!(doc["content"].as_array().unwrap().len(), 2);
        assert_eq!(doc["content"][0]["content"][1]["marks"][0]["attrs"]["href"], "https://bb.org/pr/1");
        assert_eq!(adf_text(&doc), "PR: https://bb.org/pr/1 done\nsecond");
    }
}

#[cfg(test)]
mod issue_type_tests {
    #[test]
    fn a_jira_issue_keeps_its_type_and_an_old_record_reads_without_one() {
        let v = serde_json::json!({"key": "PL-2", "fields": {"summary": "s", "issuetype": {"name": "Bug"}, "priority": {"id": "3", "name": "Medium"}}});
        let i = super::jira_issue(&v, "https://x.atlassian.net", "me");
        assert_eq!((i.issue_type.as_str(), i.priority_rank), ("Bug", Some(3)));
        assert_eq!(serde_json::to_value(&i).unwrap()["issue_type"], "Bug");
        let old: super::Issue = serde_json::from_value(serde_json::json!({"key": "PL-1", "summary": "s"})).unwrap();
        assert!(old.issue_type.is_empty() && serde_json::to_value(&old).unwrap().get("issue_type").is_none());
    }
}
