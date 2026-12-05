//! Learned per-repo facts as files (ADR 0029 E, ADR 0009's micro-skills without the server).
//! The team's facts are `profiles/<profile>/facts/<repo>.md`, beside the repo entry and changed
//! by PR like the rest of the profile; facts a member approved here go to
//! `config/local/<profile>/facts/<repo>.md` (knowledge.md: a fact stays local until a member
//! takes it to the team). Both reach every job on that repo as `repo_facts`.
//! A candidate is a `config` or `docs` finding kept in `guardrails::RUNS` distinct runs: those
//! name what no lint can check (which command works, what a doc must say). Its `fact_proposal`
//! card is kept (`keep`, or `keep: <edited line>`) or dismissed; it never proposes twice.
use crate::flow::App;
use crate::{db, profile};
use anyhow::Result;
use rusqlite::params;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The skill size bound (workflows.md, ADR 0029 C): a longer facts text is cut with a note.
pub const MAX_BYTES: usize = 8 * 1024;

/// Rule categories whose repeats become fact proposals.
pub const CATEGORIES: &[&str] = &["config", "docs"];

/// A repo name safe as a file name (profile keys are, but a finding's repo comes from a run).
fn file_name(repo: &str) -> Option<String> {
    (!repo.is_empty() && !repo.starts_with('.') && repo.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)))
        .then(|| format!("{repo}.md"))
}

fn local_file(root: &Path, profile: &str, repo: &str) -> Option<PathBuf> {
    Some(profile::overlay_dir(root, profile).join("facts").join(file_name(repo)?))
}

/// The team's and this member's facts for `repo`, or `None` when there are none.
pub fn text(root: &Path, profile: &str, repo: &str) -> Option<String> {
    let name = file_name(repo)?;
    let team = root.join("profiles").join(profile).join("facts").join(&name);
    let parts: Vec<String> = [Some(team), local_file(root, profile, repo)].into_iter().flatten()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    if parts.is_empty() { return None }
    let mut t = parts.join("\n");
    if t.len() > MAX_BYTES {
        let mut end = MAX_BYTES;
        while !t.is_char_boundary(end) { end -= 1; }
        t.truncate(end);
        t.push_str(&format!("\n(cut at {MAX_BYTES} bytes: the facts files are longer)"));
    }
    Some(t)
}

impl App {
    /// After `runs` distinct runs kept a finding with `rule` in `repo`: one `fact_proposal` card
    /// for a `config`/`docs` rule, with the finding's suggestion (else its claim) as the line.
    pub(crate) fn fact_check(&self, key: &str, repo: &str, rule: &str, runs: &[String], finding: &Value) -> Result<()> {
        if !rule.split_once('/').is_some_and(|(c, _)| CATEGORIES.contains(&c)) || file_name(repo).is_none() { return Ok(()) }
        let proposed: bool = self.db(|c| Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbox WHERE kind = 'fact_proposal'
               AND json_extract(body_json, '$.repo') = ?1 AND json_extract(body_json, '$.rule_key') = ?2)",
            params![repo, rule], |r| r.get(0))?))?;
        if proposed { return Ok(()) }
        let text = finding["suggestion"].as_str().filter(|s| !s.trim().is_empty())
            .or(finding["claim"].as_str()).unwrap_or(rule).trim();
        self.inbox_add(key, "fact_proposal", &format!("Fact for {repo}: {rule} in {} runs", runs.len()), json!({
            "repo": repo, "rule_key": rule, "runs": runs, "line": format!("{text} ({rule})"),
            "how": "answer `keep` to give this line to every job on the repo (or `keep: <your wording>`), or `dismiss`",
        }))?;
        Ok(())
    }

    /// Answered fact cards: `keep` appends the line to this member's facts file for the repo.
    pub(crate) fn fact_answers(&self) -> Result<()> {
        let answered: Vec<(String, String, String)> = self.db(|c| {
            let mut s = c.prepare("SELECT id, body_json, COALESCE(answer_json, '') FROM inbox WHERE kind = 'fact_proposal' AND state = 'answered'")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        for (id, body, answer) in answered {
            let body: Value = serde_json::from_str(&body).unwrap_or_default();
            let answer = serde_json::from_str::<String>(&answer).unwrap_or(answer);
            let line = kept_line(&answer, body["line"].as_str().unwrap_or_default());
            let repo = body["repo"].as_str().unwrap_or_default();
            if let (Some(line), Some(path)) = (&line, local_file(&self.root, &self.profile.name, repo)) {
                std::fs::create_dir_all(path.parent().unwrap())?;
                use std::io::Write;
                writeln!(std::fs::OpenOptions::new().create(true).append(true).open(&path)?, "- {line}")?;
            }
            self.db(|c| {
                c.execute("UPDATE inbox SET state = 'closed' WHERE id = ?1", [&id])?;
                db::event(c, None, None, if line.is_some() { "fact_kept" } else { "fact_dismissed" },
                    &json!({"repo": repo, "rule_key": body["rule_key"], "line": line}))
            })?;
        }
        Ok(())
    }
}

/// The line a `keep` answer keeps (its own wording after `keep:`, else `proposed`); `None` for
/// anything else, which dismisses.
fn kept_line(answer: &str, proposed: &str) -> Option<String> {
    let a = answer.trim();
    if !a.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("keep")) { return None }
    let own = a[4..].trim_start().strip_prefix(':').map(str::trim).filter(|s| !s.is_empty());
    let line = own.unwrap_or(proposed).replace('\n', " ");
    (!line.trim().is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_and_local_facts_join_and_a_long_text_is_cut() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(text(tmp.path(), "t", "calc"), None);
        assert_eq!(text(tmp.path(), "t", "../calc"), None, "no path outside the facts folders");
        let team = tmp.path().join("profiles/t/facts");
        std::fs::create_dir_all(&team).unwrap();
        std::fs::write(team.join("calc.md"), "- tests need `npm run pacing-test`\n").unwrap();
        assert_eq!(text(tmp.path(), "t", "calc").as_deref(), Some("- tests need `npm run pacing-test`"));
        let local = local_file(tmp.path(), "t", "calc").unwrap();
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(&local, "- the db is slow to start\n").unwrap();
        assert_eq!(text(tmp.path(), "t", "calc").unwrap(), "- tests need `npm run pacing-test`\n- the db is slow to start");
        std::fs::write(&local, "é".repeat(MAX_BYTES)).unwrap();
        let t = text(tmp.path(), "t", "calc").unwrap();
        assert!(t.len() < MAX_BYTES + 100 && t.ends_with("the facts files are longer)"), "{}", t.len());
    }

    #[test]
    fn keep_takes_the_proposed_line_or_the_members_wording() {
        assert_eq!(kept_line("keep", "p").as_deref(), Some("p"));
        assert_eq!(kept_line(" Keep: run `make db` first ", "p").as_deref(), Some("run `make db` first"));
        assert_eq!(kept_line("keep:", "p").as_deref(), Some("p"));
        assert_eq!(kept_line("dismiss", "p"), None);
    }
}
