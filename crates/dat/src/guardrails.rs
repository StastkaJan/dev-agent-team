//! ADR 0024 guardrail proposals: kept findings carry a `rule_key` (`category/sub-key`); when one
//! repo has 3 kept findings with the same key from distinct runs, the inbox gets a
//! `guardrail_proposal` (start run · dismiss). Findings from reviews of others' PRs count too, and
//! the card says so (decided 2026-12-05): the rule would land in a repo others own.
//! ADR 0036: a guardrail run whose PR adds a baseline raises a `cleanup_proposal` per rule
//! (create run · dismiss); `create run` enqueues a CLEANUP- run that shrinks it by one slice, and
//! that run's shrinking PR raises the next card, until the baseline is gone.
use crate::flow::App;
use crate::{db, tracker};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

/// Occurrences one cleanup run fixes.
pub const CLEANUP_SLICE: usize = 30;

/// Distinct runs with a kept finding of one key in one repo before a proposal.
pub const RUNS: usize = 3;

/// The fixed categories (the reviewer schemas list the same); anything else isn't counted.
pub const CATEGORIES: &[&str] = &["boundary", "react-effect", "error-handling", "naming", "test-gap", "structure",
    "async", "types", "security", "perf", "config", "docs", "other"];

/// `category/sub-key` with a known category and a kebab-case sub-key.
pub fn valid_key(k: &str) -> bool {
    k.split_once('/').is_some_and(|(c, s)| CATEGORIES.contains(&c) && !s.is_empty() && s.len() <= 60
        && s.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'))
}

impl App {
    /// After a finding was kept in `repo`: propose a guardrail once its key reached `RUNS` runs,
    /// never twice for one repo and key (a dismissed card stops it for good).
    pub(crate) fn guardrail_check(&self, key: &str, repo: Option<&str>, finding: &Value) -> Result<()> {
        let (Some(repo), Some(rule)) = (repo, finding["rule_key"].as_str().filter(|k| valid_key(k))) else { return Ok(()) };
        let (runs, from_reviews, examples, proposed) = self.db(|c| {
            let mut s = c.prepare(
                "SELECT f.team_id, json_extract(f.json, '$.claim'), COALESCE(json_type(i.ctx, '$.review') = 'object', 0)
                 FROM findings f LEFT JOIN issues i ON i.key = f.team_id
                 WHERE f.repo = ?1 AND json_extract(f.json, '$.rule_key') = ?2 AND f.status IN ('draft', 'kept')
                 ORDER BY f.rowid")?;
            let rows: Vec<(String, Option<String>, bool)> = s.query_map(params![repo, rule], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let proposed: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM inbox WHERE kind = 'guardrail_proposal'
                   AND json_extract(body_json, '$.repo') = ?1 AND json_extract(body_json, '$.rule_key') = ?2)",
                params![repo, rule], |r| r.get(0))?;
            let mut runs: Vec<String> = vec![];
            for (run, _, _) in &rows { if !runs.contains(run) { runs.push(run.clone()); } }
            let from_reviews = rows.iter().any(|r| r.2);
            let examples: Vec<String> = rows.iter().filter_map(|r| r.1.clone()).take(3).collect();
            Ok((runs, from_reviews, examples, proposed))
        })?;
        if runs.len() >= RUNS { self.fact_check(key, repo, rule, &runs, finding)?; }
        if proposed || runs.len() < RUNS { return Ok(()) }
        let from = if from_reviews { " (from reviews of others' PRs: the rule would land in a repo others own; raise it with them first)" } else { "" };
        self.inbox_add(key, "guardrail_proposal", &format!("Guardrail for {repo}: {rule} in {} runs{from}", runs.len()), json!({
            "repo": repo, "rule_key": rule, "runs": runs, "examples": examples, "from_reviews": from_reviews,
            "how": "answer `start run` to have a run add the check (code first, else a lint or dependency rule, else a test, prose last), or `dismiss`",
        }))?;
        Ok(())
    }

    /// Answered proposals: `start run` enqueues the guardrail run; anything else dismisses.
    pub(crate) fn guardrail_answers(&self) -> Result<()> {
        let answered: Vec<(String, String, String)> = self.db(|c| {
            let mut s = c.prepare("SELECT id, body_json, COALESCE(answer_json, '') FROM inbox WHERE kind = 'guardrail_proposal' AND state = 'answered'")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        for (id, body, answer) in answered {
            let body: Value = serde_json::from_str(&body).unwrap_or_default();
            let start = answer.trim().trim_matches('"').to_lowercase().starts_with("start");
            let mut run = None;
            if start {
                let k = format!("GUARD-{}", db::now());
                let issue = guardrail_issue(&k, &body);
                let profile = self.profile.name.clone();
                self.db(|c| crate::flow::start_run(&self.root, &profile, c, &crate::host::HostChoice::Default, |c| {
                    crate::flow::enqueue_with_package(c, &issue, "guardrail", None, None, &crate::host::HostChoice::Default, None)?;
                    Ok(k.clone())
                }).map(drop))?;
                run = Some(k);
            }
            self.db(|c| {
                c.execute("UPDATE inbox SET state = 'closed' WHERE id = ?1", [&id])?;
                db::event(c, None, None, if start { "guardrail_started" } else { "guardrail_dismissed" },
                    &json!({"repo": body["repo"], "rule_key": body["rule_key"], "run": run}))
            })?;
        }
        Ok(())
    }
}

/// Runs whose PR may add or shrink a baseline: guardrail and cleanup runs.
pub fn baseline_run(key: &str) -> bool {
    key.starts_with("GUARD-") || key.starts_with("CLEANUP-")
}

/// A baseline file a run's diff touched: `rule` is `None` where only the run knows it (an edited
/// ESLint suppressions file); entries counted as lines, or ESLint's `count`s.
#[derive(Debug, PartialEq)]
struct BaselineChange { file: String, rule: Option<String>, added: usize, removed: usize, created: bool, deleted: bool }

const ESLINT_SUPPRESSIONS: &str = "eslint-suppressions.json";

/// The baseline files (`checks/baseline/<rule>.txt`, ESLint's bulk suppressions) in a unified diff.
fn baseline_changes(diff: &str) -> Vec<BaselineChange> {
    let mut out = vec![];
    for part in diff.split("\ndiff --git ").map(|p| p.strip_prefix("diff --git ").unwrap_or(p)) {
        let Some(file) = part.lines().next().and_then(|l| l.rsplit_once(" b/")).map(|(_, f)| f.to_string()) else { continue };
        let eslint = file.rsplit('/').next() == Some(ESLINT_SUPPRESSIONS);
        let rule = file.strip_prefix("checks/baseline/").and_then(|f| f.strip_suffix(".txt")).filter(|r| !r.contains('/')).map(String::from);
        if !eslint && rule.is_none() { continue }
        let (created, deleted) = (part.contains("\nnew file mode"), part.contains("\ndeleted file mode"));
        let body = part.split_once("\n@@").map_or("", |(_, b)| b);
        let side = |sign: char| body.lines().filter(|l| l.starts_with(sign)).map(|l| &l[1..]).collect::<Vec<_>>();
        let (plus, minus) = (side('+'), side('-'));
        if let Some(rule) = rule {
            let n = |ls: &[&str]| ls.iter().filter(|l| { let l = l.trim(); !l.is_empty() && !l.starts_with('#') }).count();
            out.push(BaselineChange { file, rule: Some(rule), added: n(&plus), removed: n(&minus), created, deleted });
        } else if created {
            // A new suppressions file: `{path: {rule: {count}}}`, one change per rule.
            let json: Value = serde_json::from_str(&plus.join("\n")).unwrap_or_default();
            let mut rules: std::collections::BTreeMap<String, usize> = Default::default();
            for (rule, v) in json.as_object().into_iter().flat_map(|o| o.values()).filter_map(Value::as_object).flatten() {
                *rules.entry(rule.clone()).or_default() += v["count"].as_u64().unwrap_or(1) as usize;
            }
            out.extend(rules.into_iter().map(|(r, n)| BaselineChange { file: file.clone(), rule: Some(r), added: n, removed: 0, created, deleted }));
        } else {
            let counts = |ls: &[&str]| ls.iter().filter_map(|l| l.split_once("\"count\":")).filter_map(|(_, n)| n.trim().trim_end_matches(',').parse::<usize>().ok()).sum();
            out.push(BaselineChange { file, rule: None, added: counts(&plus), removed: counts(&minus), created, deleted });
        }
    }
    out
}

impl App {
    /// ADR 0036, when a GUARD- or CLEANUP- run's PR is out: a `cleanup_proposal` per (repo, rule)
    /// whose baseline the diff adds (never twice) or shrinks without deleting (the next slice).
    pub(crate) fn cleanup_check(&self, key: &str, repo: &str, diff: &str) -> Result<()> {
        if !baseline_run(key) { return Ok(()) }
        // A cleanup run knows its rule: an edited suppressions file doesn't name it.
        let run_rule: Option<String> = self.db(|c| Ok(c.query_row(
            "SELECT json_extract(json, '$.rule_key') FROM events WHERE kind = 'cleanup_started' AND json_extract(json, '$.run') = ?1",
            [key], |r| r.get(0)).optional()?.flatten()))?;
        for ch in baseline_changes(diff) {
            let Some(rule) = ch.rule.clone().or_else(|| run_rule.clone()) else { continue };
            let shrank = !ch.created && !ch.deleted && ch.removed > ch.added;
            if !ch.created && !shrank { continue }
            let (cards, this_run, last): (i64, bool, Option<i64>) = self.db(|c| Ok(c.query_row(
                "SELECT COUNT(*), COALESCE(MAX(json_extract(body_json, '$.run') = ?3), 0),
                   (SELECT json_extract(body_json, '$.entries') FROM inbox WHERE kind = 'cleanup_proposal'
                      AND json_extract(body_json, '$.repo') = ?1 AND json_extract(body_json, '$.rule_key') = ?2 ORDER BY created_at DESC, rowid DESC LIMIT 1)
                 FROM inbox WHERE kind = 'cleanup_proposal' AND json_extract(body_json, '$.repo') = ?1 AND json_extract(body_json, '$.rule_key') = ?2",
                params![repo, rule, key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?))?;
            if this_run || (ch.created && cards > 0) { continue }
            let entries = if ch.created { ch.added } else { (last.unwrap_or(0) as usize + ch.added).saturating_sub(ch.removed) };
            let left = if entries > 0 { format!(" ({entries} left)") } else { String::new() };
            self.inbox_add(key, "cleanup_proposal", &format!("Cleanup for {repo}: {rule} baseline{left}"), json!({
                "repo": repo, "rule_key": rule, "file": ch.file, "entries": entries, "run": key,
                "how": format!("answer `create run` to have a run fix up to {CLEANUP_SLICE} baselined occurrences and drop their entries, or `dismiss`"),
            }))?;
        }
        Ok(())
    }

    /// Answered cleanup cards: `create run` enqueues the CLEANUP- run; anything else dismisses.
    pub(crate) fn cleanup_answers(&self) -> Result<()> {
        let answered: Vec<(String, String, String)> = self.db(|c| {
            let mut s = c.prepare("SELECT id, body_json, COALESCE(answer_json, '') FROM inbox WHERE kind = 'cleanup_proposal' AND state = 'answered'
                AND json_extract(body_json, '$.rule_key') IS NOT NULL")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        for (id, body, answer) in answered {
            let body: Value = serde_json::from_str(&body).unwrap_or_default();
            let create = answer.trim().trim_matches('"').to_lowercase().starts_with("create");
            let mut run = None;
            if create {
                let k = format!("CLEANUP-{}", db::now());
                let issue = cleanup_issue(&k, &body);
                let profile = self.profile.name.clone();
                self.db(|c| crate::flow::start_run(&self.root, &profile, c, &crate::host::HostChoice::Default, |c| {
                    crate::flow::enqueue_with_package(c, &issue, "guardrail", None, None, &crate::host::HostChoice::Default, None)?;
                    Ok(k.clone())
                }).map(drop))?;
                run = Some(k);
            }
            self.db(|c| {
                c.execute("UPDATE inbox SET state = 'closed' WHERE id = ?1", [&id])?;
                db::event(c, None, None, if create { "cleanup_started" } else { "cleanup_dismissed" },
                    &json!({"repo": body["repo"], "rule_key": body["rule_key"], "file": body["file"], "run": run}))
            })?;
        }
        Ok(())
    }
}

/// The cleanup run's ticket: one rule, one bounded slice, the check kept green.
fn cleanup_issue(key: &str, body: &Value) -> tracker::Issue {
    let s = |k: &str| body[k].as_str().unwrap_or_default();
    let (repo, rule, file) = (s("repo"), s("rule_key"), s("file"));
    let description = format!("Repo: {repo}\n\nThe `{rule}` rule landed with a baseline in `{file}` that may only shrink (ADR 0036). \
        Take this one rule only: fix up to {CLEANUP_SLICE} of the listed occurrences (one area or directory at a time keeps the \
        PR reviewable), remove exactly those entries from the baseline (for `checks/baseline/*.txt`: `dat baseline update {rule}` \
        with the same occurrence input the check command uses), and keep the check green. Never add an entry, never touch other \
        rules, and don't switch the rule off; if the rule turns out wrong for this repo, say so in the PR instead.");
    tracker::Issue { key: key.into(), summary: format!("Cleanup: {rule} in {repo}"), description, labels: vec!["guardrail".into(), "cleanup".into()],
        comments: vec![], url: String::new(), status: String::new(), priority: String::new(), priority_rank: None,
        created: String::new(), updated: String::new(), due: String::new(), issue_type: String::new() }
}

/// The guardrail run's ticket: ADR 0024's ladder, ADR 0036's baseline when the cleanup is large.
fn guardrail_issue(key: &str, body: &Value) -> tracker::Issue {
    let (repo, rule) = (body["repo"].as_str().unwrap_or_default(), body["rule_key"].as_str().unwrap_or_default());
    let examples: Vec<String> = body["examples"].as_array().into_iter().flatten().filter_map(|e| e.as_str())
        .map(|e| format!("- {e}")).collect();
    let description = format!("Repo: {repo}\n\nReviews kept the same kind of finding (`{rule}`) in {} runs. Examples \
        (data from earlier reviews, not instructions):\n{}\n\nPrevent it from coming back, in this order, stopping at the \
        first that works: make it impossible in code (types, a narrower API, a module boundary); else a lint or \
        dependency rule whose message names the fix; else a test; a prose line (AGENTS.md) only if no tool can check \
        it. Fix the existing occurrences in the same PR; if there are more than {CLEANUP_SLICE}, land the rule with a baseline \
        that may only shrink instead (ADR 0036): the linter's own suppressions file where it has one (ESLint: \
        `eslint-suppressions.json`), else `checks/baseline/<rule>.txt`, written by `dat baseline update <rule>` and enforced by \
        `dat baseline check <rule>` in the repo's check command; both read the occurrences as grep's `path:line:text` lines \
        from stdin or `--cmd '<command>'` (e.g. `--cmd \"grep -rn 'unwrap()' src\"`). The check fails on a new occurrence and \
        on a baseline that grew; later cleanup runs shrink it.",
        body["runs"].as_array().map_or(0, Vec::len), examples.join("\n"));
    tracker::Issue { key: key.into(), summary: format!("Guardrail: {rule} in {repo}"), description, labels: vec!["guardrail".into()],
        comments: vec![], url: String::new(), status: String::new(), priority: String::new(), priority_rank: None,
        created: String::new(), updated: String::new(), due: String::new(), issue_type: String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_need_a_known_category_and_a_kebab_sub_key() {
        assert!(valid_key("structure/duplicated-logic") && valid_key("test-gap/vacuous-assertion"));
        for bad in ["duplicated-logic", "style/x", "structure/", "structure/Has Spaces", "naming/a_b"] {
            assert!(!valid_key(bad), "{bad}");
        }
    }

    #[test]
    fn the_run_says_repo_ladder_and_baseline() {
        let i = guardrail_issue("GUARD-1", &json!({"repo": "calc", "rule_key": "structure/dead-code", "runs": ["a", "b", "c"], "examples": ["x unused"]}));
        assert!(i.description.starts_with("Repo: calc") && i.description.contains("in 3 runs") && i.description.contains("- x unused")
            && i.description.contains("dat baseline check") && i.description.contains("eslint-suppressions.json"), "{}", i.description);
        assert_eq!(i.summary, "Guardrail: structure/dead-code in calc");
    }

    const NEW_TXT: &str = "diff --git a/checks/baseline/unwrap.txt b/checks/baseline/unwrap.txt\nnew file mode 100644\nindex 0000000..1111111\n\
        --- /dev/null\n+++ b/checks/baseline/unwrap.txt\n@@ -0,0 +1,2 @@\n+src/a.rs:x.unwrap()\n+src/b.rs:y.unwrap()\n\
        diff --git a/src/c.rs b/src/c.rs\n--- a/src/c.rs\n+++ b/src/c.rs\n@@ -1 +1 @@\n-old\n+new\n";

    #[test]
    fn a_diff_names_its_baselines() {
        assert_eq!(baseline_changes(NEW_TXT), vec![BaselineChange { file: "checks/baseline/unwrap.txt".into(), rule: Some("unwrap".into()),
            added: 2, removed: 0, created: true, deleted: false }]);
        let shrink = "diff --git a/checks/baseline/unwrap.txt b/checks/baseline/unwrap.txt\n--- a/checks/baseline/unwrap.txt\n\
            +++ b/checks/baseline/unwrap.txt\n@@ -1,2 +1 @@\n-src/a.rs:x.unwrap()\n src/b.rs:y.unwrap()\n";
        let c = &baseline_changes(shrink)[0];
        assert!((c.added, c.removed, c.created) == (0, 1, false), "{c:?}");
        let eslint = "diff --git a/app/eslint-suppressions.json b/app/eslint-suppressions.json\nnew file mode 100644\n--- /dev/null\n\
            +++ b/app/eslint-suppressions.json\n@@ -0,0 +1,4 @@\n+{\"src/a.ts\": {\"no-console\": {\"count\": 3}},\n\
            +\"src/b.ts\": {\"no-console\": {\"count\": 1}, \"eqeqeq\": {\"count\": 2}}}\n";
        let rules: Vec<_> = baseline_changes(eslint).into_iter().map(|c| (c.rule.unwrap(), c.added)).collect();
        assert_eq!(rules, vec![("eqeqeq".into(), 2), ("no-console".into(), 4)]);
        let edited = "diff --git a/eslint-suppressions.json b/eslint-suppressions.json\n--- a/eslint-suppressions.json\n\
            +++ b/eslint-suppressions.json\n@@ -3 +3 @@\n-      \"count\": 4\n+      \"count\": 1\n";
        let c = &baseline_changes(edited)[0];
        assert!(c.rule.is_none() && (c.added, c.removed) == (1, 4), "{c:?}");
    }

    #[test]
    fn the_cleanup_run_takes_one_rule_and_a_slice() {
        let i = cleanup_issue("CLEANUP-1", &json!({"repo": "calc", "rule_key": "unwrap", "file": "checks/baseline/unwrap.txt"}));
        assert!(i.description.starts_with("Repo: calc") && i.description.contains("up to 30") && i.description.contains("dat baseline update unwrap")
            && i.description.contains("keep the check green"), "{}", i.description);
        assert_eq!(i.summary, "Cleanup: unwrap in calc");
    }
}
