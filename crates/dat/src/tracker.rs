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
}

impl Issue {
    pub fn triggered(&self, keyword: &str) -> bool {
        self.comments.iter().any(|c| c.by_me && c.body.contains(keyword))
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
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
}

pub enum Tracker {
    Jira { http: reqwest::Client, base: String, email: String, token: String, jql: String, me: String },
    Local { dir: PathBuf },
}

/// KEY=VALUE lines of a secrets/*.env file.
pub fn env_file(path: &Path) -> Result<std::collections::HashMap<String, String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("missing {}", path.display()))?;
    Ok(text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect())
}

impl Tracker {
    pub async fn connect(root: &Path, p: &profile::Profile) -> Result<Self> {
        match p.tracker.kind.as_str() {
            "local" => Ok(Tracker::Local { dir: root.join("data/local/issues") }),
            "jira" => {
                let env = env_file(&root.join("secrets/jira.env"))?;
                let (email, token) = (env.get("JIRA_EMAIL").cloned(), env.get("JIRA_TOKEN").cloned());
                let (Some(email), Some(token)) = (email, token) else {
                    bail!("secrets/jira.env needs JIRA_EMAIL and JIRA_TOKEN");
                };
                let http = reqwest::Client::new();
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
                Ok(Tracker::Jira { http, base, email, token, jql: p.tracker.jql.clone(), me })
            }
            other => bail!("unknown tracker kind {other}"),
        }
    }

    pub async fn poll(&self) -> Result<Vec<Issue>> {
        match self {
            Tracker::Local { dir } => {
                let Ok(entries) = std::fs::read_dir(dir) else { return Ok(vec![]) };
                let mut issues = vec![];
                for e in entries.flatten() {
                    if e.path().extension().is_some_and(|x| x == "yaml") {
                        issues.push(serde_yaml::from_str(&std::fs::read_to_string(e.path())?)?);
                    }
                }
                Ok(issues)
            }
            Tracker::Jira { http, base, email, token, jql, me } => {
                let body = json!({"jql": jql, "maxResults": 50,
                    "fields": ["summary", "description", "labels", "comment"]});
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
        }
    }
}

fn jira_issue(i: &Value, base: &str, me: &str) -> Issue {
    let f = &i["fields"];
    let key = i["key"].as_str().unwrap_or_default().to_string();
    Issue {
        url: format!("{base}/browse/{key}"),
        summary: f["summary"].as_str().unwrap_or_default().to_string(),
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
            comments: comments
                .into_iter()
                .map(|(by_me, b)| Comment { id: String::new(), by_me, body: b.into() })
                .collect(),
        }
    }

    #[test]
    fn only_my_comments_trigger_and_change_hash() {
        assert!(!issue(vec![(false, "@claude do it")]).triggered("@claude"));
        assert!(issue(vec![(true, "@claude do it")]).triggered("@claude"));
        let base = issue(vec![(true, "@claude do it")]).content_hash();
        assert_eq!(base, issue(vec![(true, "@claude do it"), (false, "lgtm")]).content_hash());
        assert_ne!(base, issue(vec![(true, "@claude do it"), (true, "also X")]).content_hash());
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
