//! Review track (ARCHITECTURE.md §3.5): someone else's PR where I'm a reviewer.
//! REVIEW_CONTEXT → REVIEW_LOOP (rounds until a round finds nothing new) →
//! MY_REVIEW → REVIEW_WATCH. Nothing reaches the VCS until I submit in the app.

use crate::flow::{write_tx, App, Ctx, PR_CHECK_SECS};
use crate::tracker::Issue;
use crate::vcs::{Ci, Pr, PrInfo, Vcs};
use crate::{db, git};
use crate::host::HostChoice;
use anyhow::{bail, Context, Result};
use dat_core::model::IssueState;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Round 1: independent passes, one lens each, none sees the others' findings.
const LENSES: &[(&str, &str)] = &[
    ("correctness", "Bugs in the changed code: wrong logic, off-by-one, null/undefined, error \
      paths, async ordering and races, wrong types or units. Trace each changed path end to end."),
    ("blast_radius", "Everything outside the diff that the change affects: grep every caller and \
      user of each changed function, export, config key, event name, CSS class, DB column. Sibling \
      code paths that should have changed too but didn't. Backward compatibility."),
    ("ticket_fit", "Does the PR do what the ticket (or the PR description, when there is no \
      ticket) asks? Each acceptance criterion met? Anything missing, half done, or out of scope? \
      Do the tests cover the new behaviour?"),
    ("simplicity", "Duplicated logic, existing helpers in this repo that should be reused, \
      unnecessary abstraction, dead code, misleading names. Only what a senior reviewer would \
      actually ask to change."),
];
const SECURITY: (&str, &str) = ("security", "Injection (HTML, URL, SQL, shell), XSS, postMessage \
    origin checks, CSP, secrets in code, authorization, unsafe deserialization, cookies/storage.");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Review {
    pub info: PrInfo,
    /// Full sha under review and its merge base with the destination.
    pub head: String,
    pub merge_base: String,
    /// Head I reviewed last time: this pass only looks at commits since then.
    pub since: Option<String>,
    pub last_reviewed: Option<String>,
    pub ticket: Option<Issue>,
    pub ci: String,
    /// The repo's checks on this pass (ADR 0037): `{name, ok, tail}` per check that ran, or one
    /// `{name: "checks", ok: null, tail: <why not>}`; empty when the repo has no checks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<Value>,
    pub round: u32,
    /// "" = reviewers running, "verify" = verifier on this round's candidates.
    pub stage: String,
    pub job_idx: usize,
    pub candidates: Vec<Value>,
    /// Verified, kept for my review (this pass).
    pub findings: Vec<Value>,
    pub rejected: Vec<Value>,
    /// Comments posted in earlier passes and not known to be addressed (ADR 0031):
    /// `{id: "p1"…, vcs_id, thread_id, file, line, text}`. Reviewers report their status; they're
    /// never findings again.
    pub previous: Vec<Value>,
    /// This pass's status of each `previous` comment: id → `{status, note}` (`addressed` | `open` |
    /// `outdated`), the latest reviewer's word, or `open` when the verifier matched a candidate to it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub previous_status: BTreeMap<String, Value>,
    /// The browser check on this pass (ADR 0030): `{since, done, not_run}`; empty when the repo has none.
    #[serde(skip_serializing_if = "Value::is_null")]
    pub uat: Value,
    /// `<id>:<action>` of the member's replies and resolves already done this pass.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub previous_done: Vec<String>,
    /// Changed files some reviewer actually opened (from transcripts).
    pub read: BTreeSet<String>,
    pub new_per_round: Vec<usize>,
    pub unread: Vec<String>,
    /// Stopped at max rounds while still finding things.
    pub saturated: bool,
    pub posted: Vec<Value>,
    /// Submission whose verdict is already on the forge: a retry doesn't set it twice.
    pub verdict_set: Option<String>,
    /// My comments from a submission refused because the PR moved: `{file, line, text, from}`.
    /// The next drafted review offers them again.
    pub carried: Vec<Value>,
    /// Last pass generation used for this key; never reused, even by a new run of the key.
    pub gen: u32,
    /// Pinned and recorded, not yet the current pass: a retry finishes this one.
    pub pending: Option<Pass>,
}

/// One review pass's pinned commits (spec §5.2): recorded before anything else of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pass {
    pub gen: u32,
    pub head: String,
    pub merge_base: String,
    pub since: Option<String>,
    pub dest: String,
}

pub fn review_key(repo: &str, id: u64) -> String {
    format!("{repo}-pr{id}")
}

/// Put a PR in front of the team; finished reviews start over.
pub fn enqueue_review(c: &Connection, repo: &str, info: &PrInfo, via: &str) -> Result<String> {
    enqueue_review_with_package(c, repo, info, via, None, None, &HostChoice::Default)
}

pub fn enqueue_review_with_package(c: &Connection, repo: &str, info: &PrInfo, via: &str, package: Option<crate::packages::Selection>,
    instructions: Option<String>, choice: &HostChoice) -> Result<String> {
    let key = review_key(repo, info.id);
    let state: Option<String> =
        c.query_row("SELECT state FROM issues WHERE key = ?1", [&key], |r| r.get(0)).optional()?;
    if let Some(s) = state.filter(|s| s != "DONE") {
        bail!("{key} is already with the team ({s})");
    }
    c.execute("DELETE FROM stop_requests WHERE key=?1", [&key])?;
    c.execute("DELETE FROM move_requests WHERE key=?1", [&key])?;
    // Generations are never reused (spec §5.2): a replaced run's and its pending cleanups'
    // pinned refs stay apart. Inside `start_run`'s IMMEDIATE transaction.
    let gen = db::last_review_gen(c, &key)?;
    let mut ctx = Ctx {
        package,
        instructions,
        repo: Some(repo.into()),
        review: Some(Review { info: info.clone(), gen, ..Default::default() }),
        ..Default::default()
    };
    crate::host::choose(&mut ctx, choice);
    c.execute(
        "INSERT INTO issues (key, state, repo, content_hash, ctx, created_at, updated_at)
         VALUES (?1, 'DETECTED', ?2, ?3, ?4, ?5, ?5)
         ON CONFLICT(key) DO UPDATE SET state='DETECTED', prev_state=NULL, content_hash=?3, ctx=?4, updated_at=?5",
        params![key, repo, info.head, serde_json::to_string(&ctx)?, db::now()],
    )?;
    db::event(c, Some(&key), None, "detected", &json!({"summary": info.title, "via": via, "url": info.url}))?;
    if let HostChoice::Explicit(h) = choice {
        crate::host::placed_event(c, &key, h, "--on")?;
    }
    Ok(key)
}

// ---------- pure helpers ----------

/// First Jira-style key (PL-6481) in a branch name or title.
pub fn ticket_key(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let alnum = |i: usize| b.get(i).is_some_and(|c| c.is_ascii_alphanumeric());
    for i in 0..b.len() {
        if !b[i].is_ascii_uppercase() || (i > 0 && alnum(i - 1)) {
            continue;
        }
        let mut j = i;
        while j < b.len() && (b[j].is_ascii_uppercase() || b[j].is_ascii_digit()) {
            j += 1;
        }
        let mut k = j + 1;
        while k < b.len() && b[k].is_ascii_digit() {
            k += 1;
        }
        if j - i >= 2 && b.get(j) == Some(&b'-') && k > j + 1 && !alnum(k) {
            return Some(s[i..k].to_string());
        }
    }
    None
}

/// Lockfiles and build output: nobody reviews these.
pub fn ignored(path: &str) -> bool {
    const LOCKS: &[&str] = &["package-lock.json", "yarn.lock", "composer.lock", "pnpm-lock.yaml", "Cargo.lock"];
    LOCKS.iter().any(|l| path.ends_with(l))
        || path.contains(".min.")
        || path.ends_with(".map")
        || path.ends_with(".snap")
        || path.starts_with("dist/")
        || path.contains("/dist/")
}

/// New-side line numbers present in the diff, per file (where inline comments can go).
pub fn new_side_lines(diff: &str) -> BTreeMap<String, BTreeSet<u64>> {
    let mut out: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    let mut file = String::new();
    let mut n = 0u64;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            file = rest.rsplit_once(" b/").map(|(_, f)| f.to_string()).unwrap_or_default();
            out.entry(file.clone()).or_default();
        } else if line.starts_with("+++") || line.starts_with("---") {
        } else if let Some(h) = line.strip_prefix("@@ ") {
            n = h.split(' ').nth(1).and_then(|p| p.trim_start_matches('+').split(',').next()?.parse().ok()).unwrap_or(0);
        } else if line.starts_with('+') || line.starts_with(' ') {
            out.entry(file.clone()).or_default().insert(n);
            n += 1;
        }
    }
    out
}

/// Diff adds code in an area the security lens should look at.
pub fn security_relevant(diff: &str) -> bool {
    const HINTS: &[&str] = &[
        "postmessage", "innerhtml", "outerhtml", "eval(", "new function", "document.write", "cookie",
        "localstorage", "sessionstorage", "iframe", "content-security-policy", "csp", "password", "token",
        "secret", "auth", "select ", "insert into", "update ", "delete from", "exec(", "child_process",
        "unserialize", "deserialize", "redirect", "window.location", "file_get_contents",
    ];
    diff.lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .any(|l| {
            let l = l.to_lowercase();
            HINTS.iter().any(|h| l.contains(h))
        })
}

/// Files a job opened with Read (repo-relative), from its stream transcript.
pub fn files_read(stream: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in stream.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        for c in v["message"]["content"].as_array().into_iter().flatten() {
            if c["type"] == "tool_use" && c["name"] == "Read" {
                if let Some(p) = c["input"]["file_path"].as_str() {
                    out.insert(p.trim_start_matches("/work/").to_string());
                }
            }
        }
    }
    out
}

/// After a round: Some(saturated) when the loop stops, None to run another round.
pub fn stop_after(round: u32, min: u32, max: u32, new: usize, unread: usize) -> Option<bool> {
    let quiet = new == 0 && unread == 0;
    if round >= min && quiet {
        Some(false)
    } else if round >= max {
        Some(true)
    } else {
        None
    }
}

fn same_claim(a: &Value, b: &Value) -> bool {
    let norm = |v: &Value| v["claim"].as_str().unwrap_or("").trim().to_lowercase();
    a["file"] == b["file"] && a["repo"] == b["repo"] && norm(a) == norm(b)
}

/// An earlier posted comment seen as a finding, for `same_claim` and the verifier's `known`.
fn previous_as_finding(p: &Value) -> Value {
    json!({"id": p["id"], "file": p["file"], "repo": p["repo"], "line": p["line"], "claim": p["text"], "severity": "previous"})
}

/// `previous` for the next pass: the earlier comments not reported `addressed` or `outdated`, then
/// this pass's posted ones; ids renumbered p1…pN.
pub(crate) fn carry_previous(previous: &[Value], status: &BTreeMap<String, Value>, posted: Vec<Value>) -> Vec<Value> {
    let gone = |p: &Value| p["id"].as_str().and_then(|id| status.get(id)).is_some_and(|s| s["status"] == "addressed" || s["status"] == "outdated");
    previous.iter().filter(|p| !gone(p)).cloned().chain(posted).enumerate()
        .map(|(i, mut c)| { c["id"] = json!(format!("p{}", i + 1)); c }).collect()
}

/// Earlier comments still open this pass (a reviewer said `open`, or none said otherwise), with
/// the reviewer's note: MyReview's "Still open from last review" group.
fn open_previous(r: &Review) -> Vec<Value> {
    r.previous.iter().filter_map(|p| {
        let st = p["id"].as_str().and_then(|id| r.previous_status.get(id));
        let status = st.and_then(|s| s["status"].as_str()).unwrap_or("open");
        (status == "open").then(|| { let mut p = p.clone(); p["note"] = st.map(|s| s["note"].clone()).unwrap_or(Value::Null); p })
    }).collect()
}

/// The open earlier comment a submitted comment repeats: same file, line within ±3, and a team
/// draft the member didn't edit (its text is the kept finding's comment). Member text always posts.
fn duplicate_of_open(r: &Review, c: &Value, line: Option<u64>) -> Option<String> {
    if c["source"] != "team" { return None; }
    let file = c["file"].as_str()?;
    let unedited = r.findings.iter().any(|f| f["file"] == file && f["comment"].as_str().map(str::trim) == c["text"].as_str().map(str::trim));
    if !unedited { return None; }
    open_previous(r).into_iter().find(|p| p["file"] == file && match (p["line"].as_u64(), line) {
        (Some(a), Some(b)) => a.abs_diff(b) <= 3,
        (None, None) => true,
        _ => false,
    }).and_then(|p| p["id"].as_str().map(String::from))
}

/// A candidate's `file` is `<repo>/<path>` in a multi-repo run (the diff's paths): the repo
/// goes to `repo`, the path stays. The longest matching repo name wins.
fn split_repo(repos: &[String], primary: &str, f: &mut Value) {
    let file = f["file"].as_str().unwrap_or_default().to_string();
    let hit = repos.iter().filter(|r| file.strip_prefix(r.as_str()).is_some_and(|x| x.starts_with('/'))).max_by_key(|r| r.len());
    if let Some(r) = hit {
        f["file"] = json!(file[r.len() + 1..]);
        f["repo"] = json!(r);
    } else if f["repo"].is_null() {
        f["repo"] = json!(primary);
    }
}

/// The path as the diff names it: `<repo>/<file>` when the finding has a repo.
fn prefixed(f: &Value) -> String {
    let file = f["file"].as_str().unwrap_or_default();
    f["repo"].as_str().map_or(file.to_string(), |r| format!("{r}/{file}"))
}

fn brief(f: &Value) -> Value {
    json!({"id": f["id"], "file": prefixed(f), "line": f["line"], "severity": f["severity"],
           "claim": f["claim"], "reason": f["reason"]})
}

/// ADR 0035: structure findings kept per round, at most.
const MAX_STRUCTURE: usize = 3;

/// The structure_reviewer's findings as candidates, the ones that delete the most first. The
/// shape is the suggestion; `rule_key` is `structure/<kind>` (ADR 0024 counts repeats by it).
pub(crate) fn structure_candidates(out: &Value) -> Vec<Value> {
    let mut found: Vec<Value> = out["payload"]["findings"].as_array().cloned().unwrap_or_default().into_iter()
        .filter(|f| f["shape"].as_str().is_some_and(|s| !s.trim().is_empty()))
        .map(|f| {
            let outside = f["outside_diff"] == true;
            json!({"id": f["id"], "file": f["file"], "line": f["line"], "claim": f["claim"],
                "evidence": format!("simpler shape: {}; deletes: {}", f["shape"].as_str().unwrap_or_default(), f["deletes"].as_str().unwrap_or_default()),
                "suggestion": f["shape"], "severity": if outside { "nit" } else { f["severity"].as_str().unwrap_or("nit") },
                "source": "structure", "kind": "structure", "outside_diff": outside, "deleted_lines": f["deleted_lines"],
                "rule_key": format!("structure/{}", f["sub_key"].as_str().filter(|s| !s.is_empty()).unwrap_or("shape"))})
        }).collect();
    found.sort_by_key(|f| std::cmp::Reverse(f["deleted_lines"].as_u64().unwrap_or(0)));
    found
}

fn blocks(f: &Value) -> bool {
    f["severity"] != "nit"
}

/// The team's own branch before I see it (CODE_REVIEW): one round of lens passes, then a
/// verifier per finding. Survivors show as drafts in the Code review tab.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SelfReview {
    /// Head these findings are for; a new head starts over.
    pub head: String,
    pub job_idx: usize,
    pub candidates: Vec<Value>,
    pub findings: Vec<Value>,
    pub rejected: Vec<Value>,
    /// Times blockers went back to planning without me asking.
    pub auto_fixes: u32,
    /// ADR 0035's structure_reviewer ran for this head.
    pub structure_done: bool,
    pub done: bool,
}

impl App {
    /// CODE_REVIEW: review the branch like someone else's PR. Blocker/major findings go back
    /// to PLANNING once; whatever is left waits for me in LOCAL_REVIEW.
    pub(crate) async fn self_review(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        if !self.profile.review.self_review {
            return self.before_pr(key, ctx);
        }
        // Reviewers may use the box shell: on the peers' newest commits (spec §6.5).
        self.refresh_peers(key, ctx).await?;
        Self::wt(ctx)?;
        // After a push, only what came since it, as in the Code review tab.
        if ctx.main.pushed_sha.clone().or(ctx.main.base_sha.clone()).is_none() {
            return self.before_pr(key, ctx);
        }
        // One review for the run: with writable peers, every writable repo's diff, labelled,
        // its paths under the repo's name (spec §5.4).
        let multi = ctx.has_writable_peers();
        let primary = ctx.repo.clone().unwrap_or_default();
        let repos: Vec<String> = ctx.active_repos().into_iter().map(|(n, _)| n.to_string()).collect();
        // Every read first, on the machine that has the worktree: a failed RPC loses no state.
        let exec = self.executor(ctx)?;
        let (mut diff, mut changed, mut heads) = (String::new(), vec![], vec![]);
        for name in &repos {
            let st = ctx.repo_state(name).context("repo state")?;
            let (Some(rwt), Some(base)) = (st.worktree.clone(), st.pushed_sha.clone().or(st.base_sha.clone())) else { continue };
            let head = exec.head(&rwt).await?;
            if !multi {
                diff = exec.diff(&rwt, &base, false).await?;
                changed = exec.changed_files(&rwt, &base).await?.into_iter().filter(|f| !ignored(f)).collect();
                heads.push(head);
                continue;
            }
            let d = exec.diff_prefixed(&rwt, &base, name).await?;
            if !d.trim().is_empty() {
                if !diff.is_empty() { diff.push('\n'); }
                diff.push_str(&format!("=== {name} ===\n{d}"));
            }
            changed.extend(exec.changed_files(&rwt, &base).await?.into_iter().filter(|f| !ignored(f)).map(|f| format!("{name}/{f}")));
            heads.push(format!("{name}={head}"));
        }
        let head = heads.join(",");
        let mut sr = ctx.self_review.take().unwrap_or_default();
        if sr.head != head {
            sr = SelfReview { head: head.clone(), auto_fixes: sr.auto_fixes, ..Default::default() };
        }
        if sr.done || diff.trim().is_empty() {
            ctx.self_review = Some(sr);
            return self.after_self_review(key, ctx);
        }
        let title = ctx.issue.as_ref().map_or(key, |i| i.summary.as_str());
        let pr = json!({"title": title, "description": ctx.main.pr_body.clone().unwrap_or_default(),
            "author": "dev team", "branch": ctx.main.branch, "dest": null, "url": null});
        let ticket = ctx.issue.as_ref().map_or(Value::Null, |t| json!({"key": t.key, "summary": t.summary,
            "description": t.description, "url": t.url}));

        let mut jobs: Vec<(&str, &str)> = LENSES.to_vec();
        if security_relevant(&diff) {
            jobs.push(SECURITY);
        }
        for (i, (lens, focus)) in jobs.iter().enumerate().skip(sr.job_idx) {
            let input = json!({"lens": lens, "focus": focus, "pr": pr, "ticket": ticket, "ci": "gates green",
                "diff": diff, "changed_files": changed, "incremental": ctx.main.pushed_sha.is_some(),
                "previous": [], "known": [], "rejected": [], "unread_files": []});
            ctx.self_review = Some(sr.clone());
            let out = self.agent(key, ctx, "code_reviewer", input).await?;
            for mut f in out["payload"]["findings"].as_array().cloned().unwrap_or_default() {
                f["source"] = json!(lens);
                if multi { split_repo(&repos, &primary, &mut f); }
                sr.candidates.push(f);
            }
            sr.job_idx = i + 1;
            ctx.self_review = Some(sr.clone());
            self.save_ctx(key, ctx)?;
        }
        if !sr.structure_done && self.agents.contains_key("structure_reviewer") {
            // The signals code measured (ADR 0035), from this machine's worktree when it has one.
            self.compute_tiers(ctx);
            let signals: Vec<Value> = ctx.tiers.iter().flat_map(|h| h.reasons.iter().filter(|r| r.starts_with("structure:"))
                .map(move |r| json!({"at": h.id, "signal": r.trim_start_matches("structure: ")}))).collect();
            let input = json!({"diff": diff, "changed_files": changed, "ticket": ticket, "signals": signals,
                "signals_missing": ctx.tiers_missing});
            ctx.self_review = Some(sr.clone());
            let out = self.agent(key, ctx, "structure_reviewer", input).await?;
            let mut found = structure_candidates(&out);
            if multi { for f in &mut found { split_repo(&repos, &primary, f); } }
            sr.candidates.extend(found);
            sr.structure_done = true;
            ctx.self_review = Some(sr.clone());
            self.save_ctx(key, ctx)?;
        }

        let anchors = new_side_lines(&diff);
        let max_nits = self.profile.review.max_nits;
        while let Some(c) = sr.candidates.first().cloned() {
            if sr.findings.iter().chain(&sr.rejected).any(|k| same_claim(k, &c)) {
                sr.candidates.remove(0);
                continue;
            }
            let n = sr.findings.len() + sr.rejected.len() + 1;
            let fid = match c["repo"].as_str().filter(|_| multi) {
                Some(r) => format!("{r}:self-{n}"),
                None => format!("self-{n}"),
            };
            let input = json!({
                "finding": {"claim": c["claim"], "file": prefixed(&c), "line": c["line"], "evidence": c["evidence"],
                            "suggestion": c["suggestion"], "severity": c["severity"], "kind": c["kind"]},
                "pr": pr, "ticket": ticket, "diff": diff,
                "known": sr.findings.iter().map(brief).collect::<Vec<_>>(),
            });
            ctx.self_review = Some(sr.clone());
            let out = self.agent(key, ctx, "verifier", input).await?;
            let v = &out["payload"];
            let mut f = c.clone();
            f["id"] = json!(fid);
            f["severity"] = v["severity"].clone();
            f["verdict"] = v.clone();
            f["reason"] = v["reason"].clone();
            if let Some(file) = v["file"].as_str().filter(|s| !s.is_empty()) {
                f["file"] = json!(file);
                f["line"] = v["line"].clone();
                if multi { split_repo(&repos, &primary, &mut f); }
            }
            f["anchor"] = json!(match anchors.get(&prefixed(&f)) {
                None => "outside_diff",
                Some(lines) if f["line"].as_u64().is_some_and(|l| lines.contains(&l)) => "line",
                Some(_) => "file",
            });
            let dup = v["duplicate_of"].as_str().is_some_and(|d| !d.is_empty());
            let structure = c["kind"] == "structure";
            // ADR 0035: a shape that reaches outside the diff never blocks; 3 kept per round at most.
            if structure && c["outside_diff"] == true { f["severity"] = json!("nit"); }
            let over_cap = structure && sr.findings.iter().filter(|x| x["kind"] == "structure").count() >= MAX_STRUCTURE;
            if over_cap { f["reason"] = json!(format!("over the cap of {MAX_STRUCTURE} structure findings")); }
            let nits = sr.findings.iter().filter(|x| !blocks(x)).count();
            let keep = v["real"] == true && v["relevant"] == true && !dup && !over_cap && (blocks(&f) || nits < max_nits);
            if keep { f["comment"] = v["comment"].clone(); }
            // Stored like the review track's, so ADR 0024 counts the team's own runs too.
            let repo = f["repo"].as_str().map(String::from).or(ctx.repo.clone());
            self.db(|c| {
                c.execute("INSERT OR REPLACE INTO findings (id, team_id, repo, source_role, json, verdict_real, verdict_relevant,
                    verdict_severity, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![format!("{key}-{fid}"), key, repo, f["source"].as_str(), f.to_string(), v["real"] == true,
                        v["relevant"] == true, f["severity"].as_str(), if keep { "kept" } else { "rejected" }])?;
                Ok(())
            })?;
            if keep {
                self.guardrail_check(key, repo.as_deref(), &f)?;
                sr.findings.push(f);
            } else {
                sr.rejected.push(f);
            }
            sr.candidates.remove(0);
            ctx.self_review = Some(sr.clone());
            self.save_ctx(key, ctx)?;
        }
        sr.done = true;
        self.event(key, "self_review", json!({"head": sr.head, "kept": sr.findings.len(), "rejected": sr.rejected.len()}))?;
        ctx.self_review = Some(sr);
        self.after_self_review(key, ctx)
    }

    fn after_self_review(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let multi = ctx.has_writable_peers();
        let sr = ctx.self_review.as_mut().context("no self review")?;
        let must: Vec<&Value> = sr.findings.iter().filter(|f| blocks(f)).collect();
        // ponytail: one automatic fix round per run; after that the findings are mine to judge.
        if !must.is_empty() && sr.auto_fixes < 1 {
            let mut text = "Review of your branch found problems; fix them:".to_string();
            for f in &must {
                let repo = f["repo"].as_str().filter(|_| multi).map(|r| format!("[{r}] ")).unwrap_or_default();
                text.push_str(&format!("\n- {repo}{}:{}: {}", f["file"].as_str().unwrap_or("?"),
                    f["line"].as_u64().map_or("?".into(), |l| l.to_string()), f["comment"].as_str().unwrap_or_default()));
            }
            sr.auto_fixes += 1;
            ctx.feedback.push(text);
            // ADR 0022: on `standard` a confirmed blocking finding means the route was too light.
            if ctx.route == Some(crate::workflow::Route::Standard) {
                return self.promote(ctx, crate::workflow::Trigger::BlockingFinding);
            }
            return Ok(IssueState::Planning);
        }
        self.before_pr(key, ctx)
    }

    fn rv(ctx: &mut Ctx) -> Result<&mut Review> {
        ctx.review.as_mut().context("not a review")
    }

    /// What the agent can diff against; a worker's checkout may lack older history (spec §5.7).
    fn revisions(r: &Review) -> Value {
        json!({"head": r.head, "merge_base": r.merge_base, "since": r.since})
    }

    fn pr_json(r: &Review) -> Value {
        json!({"title": r.info.title, "description": r.info.description, "author": r.info.author,
               "branch": r.info.branch, "dest": r.info.dest, "url": r.info.url})
    }

    fn ticket_json(r: &Review) -> Value {
        r.ticket.as_ref().map_or(Value::Null, |t| json!({"key": t.key, "summary": t.summary,
            "description": t.description, "url": t.url}))
    }

    pub(crate) async fn review_closed(&self, ctx: &mut Ctx) -> Result<bool> {
        let repo = self.repo(ctx)?;
        let name = ctx.repo.as_deref().unwrap_or_default();
        let id = ctx.review.as_ref().context("not a review")?.info.id;
        let info = Vcs::for_repo(&self.root, repo)?.pr_info(repo, name, id).await?;
        let closed = info.state != "OPEN";
        if closed {
            ctx.note = Some(format!("PR {}", info.state.to_lowercase()));
            ctx.inbox = None;
        }
        Self::rv(ctx)?.info = info;
        Ok(closed)
    }

    /// This pass's diffs, from this machine (spec §5.3).
    pub(crate) fn snapshot(ctx: &Ctx) -> Result<crate::review_snapshot::Snapshot> {
        let r = ctx.review.as_ref().context("not a review")?;
        let repo = ctx.main.source.clone().or_else(|| ctx.main.worktree.clone()).context("no checkout of this review on this machine")?;
        crate::review_snapshot::take(&repo, &r.head, &r.merge_base, r.since.as_deref())
    }

    /// A review pass (spec §5.2): pinned on this machine and recorded as pending first, then
    /// checked out detached on the run's machine, then made the current pass. A retry finishes
    /// the same pending pass, so a pass never mixes heads.
    pub(crate) async fn review_context(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let vcs = Vcs::for_repo(&self.root, &repo)?;
        let info = vcs.pr_info(&repo, &name, Self::rv(ctx)?.info.id).await?;
        if info.state != "OPEN" {
            ctx.note = Some(format!("PR is {}", info.state));
            ctx.inbox = None;
            Self::rv(ctx)?.info = info;
            return Ok(IssueState::Done);
        }
        let source = repo.ensure_source(&self.root, &name).await?;
        // 1-2: pinned on this machine and recorded first; a retry finishes this same pass,
        // unless the PR has moved past its head since (Bitbucket gives a prefix; empty is
        // unknown): then a new generation is pinned, so the pass is for the PR's head.
        let moved = |head: &str| !info.head.is_empty() && !head.starts_with(&info.head);
        let pass = match Self::rv(ctx)?.pending.clone() {
            Some(p) if !moved(&p.head) => p,
            _ => {
                let gen = Self::rv(ctx)?.gen + 1;
                let last = Self::rv(ctx)?.last_reviewed.clone();
                let pins = git::fetch_pr(&source, key, gen, &vcs.fetch_ref(info.id, &info.branch), &info.dest, last.as_deref())?;
                let p = Pass { gen, head: pins.head, merge_base: pins.merge_base, since: pins.since, dest: info.dest.clone() };
                let r = Self::rv(ctx)?;
                r.gen = gen;
                r.pending = Some(p.clone());
                ctx.main.source = Some(source.clone());
                self.save_ctx(key, ctx)?;
                p
            }
        };
        // 3: an op of the previous pass, settled by `settle_remote`, never stands in for this one.
        self.drop_stale_op(key, ctx, "stale: a new review pass").await?;
        let exec = self.executor(ctx)?;
        // 4: the run's machine gets the pinned commits (nothing to do here).
        if let Some(w) = exec.worker() {
            crate::flow::check_run_key(key, w)?;
            let mut wants = vec![pass.head.clone(), pass.merge_base.clone()];
            wants.extend(pass.since.clone());
            wants.dedup();
            let depth = repo.stack.as_ref().and_then(|s| s.history_depth).unwrap_or(crate::executor::DEFAULT_HISTORY_DEPTH);
            exec.sync_code(&crate::executor::SyncSpec {
                repo: name.clone(), wants, depth, author_name: None, author_email: None,
                export: String::new(), source: source.clone(), branches: None, extra: vec![],
            }).await?;
        }
        // 5: a finished run of this key on this machine is cleaned up first (spec §5.6, key
        // reuse), so its forget can't remove the new checkout; then detached at the pinned head.
        self.finish_cleanups(key, Some(&self.run_host(ctx))).await?;
        self.prepare_review_checkout(key, ctx, &*exec, &name, &source, &pass.head).await?;
        // 0037: the repo's checks, once per pass, before it is activated. A failed check is a
        // result; an error from the gate call itself (Docker down, a lost worker) is retried.
        let checks = match review_checks_skip(&repo, exec.worker().is_some()) {
            Some(skip) => skip,
            None => self.run_gate(key, ctx, crate::executor::GateKind::Green).await?.iter()
                .map(|g| json!({"name": g.name, "ok": g.ok, "tail": crate::gates::tail(&g.output)})).collect(),
        };
        // 6: the remaining network reads, then the pass becomes the current one.
        let mut ticket = Self::rv(ctx)?.ticket.clone();
        if ticket.is_none() {
            if let Some(k) = ticket_key(&info.branch).or_else(|| ticket_key(&info.title)) {
                ticket = self.tracker.get(&k).await.ok();
            }
        }
        let ci = match vcs.ci(&repo, &name, &pass.head).await? {
            Ci::Success => "green".into(),
            Ci::Pending => "running".into(),
            Ci::None => "no status".into(),
            Ci::Failed { url } => format!("failed: {url}"),
        };
        let r = Self::rv(ctx)?;
        r.info = info;
        r.ticket = ticket;
        r.ci = ci;
        r.checks = checks;
        r.previous = carry_previous(&r.previous, &r.previous_status, std::mem::take(&mut r.posted));
        r.previous_status.clear();
        r.previous_done.clear();
        r.uat = Value::Null;
        // `carried` and `verdict_set` (#24) are left alone: they belong to my submissions.
        r.head = pass.head.clone();
        r.merge_base = pass.merge_base.clone();
        r.since = pass.since.clone();
        r.pending = None;
        r.round = 0;
        r.stage.clear();
        r.job_idx = 0;
        r.saturated = false;
        r.candidates.clear();
        r.findings.clear();
        r.rejected.clear();
        r.read.clear();
        r.new_per_round.clear();
        r.unread.clear();
        let r = r.clone();
        ctx.lead_output = None;
        ctx.main.base_sha = Some(pass.merge_base.clone());
        ctx.main.pr = Some(Pr { id: r.info.id, url: r.info.url.clone() });
        ctx.main.pr_body = Some(r.info.description.clone());
        // ADR 0018's risk tiers for the Guided view, from the pinned commits.
        self.compute_tiers(ctx);
        // Logged with the save of the activated pass: a retry before it doesn't log it twice.
        ctx.save_events.push(("review_pass", json!({"head": r.head, "gen": pass.gen, "incremental": r.since.is_some(), "ci": r.ci})));
        // Older generations are no longer read: `since` is pinned under this one.
        if let Err(e) = git::drop_review_refs(&source, key, pass.gen) {
            eprintln!("{key}: dropping old review refs: {e:#}");
        }
        Ok(IssueState::ReviewLoop)
    }

    /// Rounds of review → verify until a round adds nothing and every changed
    /// file was opened (§3.5 stop rule). Progress is saved after every job.
    pub(crate) async fn review_loop_rounds(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let rules = self.profile.review.clone();
        loop {
            if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
            let r = Self::rv(ctx)?.clone();
            let snap = Self::snapshot(ctx)?;
            let diff = snap.pass().diff.clone();
            let mut changed: Vec<String> = snap.pass().changed.iter().filter(|f| !ignored(f)).cloned().collect();

            if r.stage == "verify" {
                if self.verify_round(key, ctx, &diff).await? { return Ok(IssueState::Done); }
                let r = Self::rv(ctx)?;
                let new = r.new_per_round.last().copied().unwrap_or(0);
                r.unread = changed.iter().filter(|f| !r.read.contains(*f)).cloned().collect();
                r.round += 1;
                r.stage.clear();
                r.job_idx = 0;
                let stop = stop_after(r.round, rules.min_rounds, rules.max_rounds, new, r.unread.len());
                let event = json!({"round": r.round, "new": new, "unread": r.unread, "kept": r.findings.len()});
                self.event(key, "review_round", event)?;
                if let Some(saturated) = stop {
                    if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
                    Self::rv(ctx)?.saturated = saturated;
                    return self.draft_ready(key, ctx);
                }
                self.save_ctx(key, ctx)?;
                continue;
            }

            // The browser check joins the first round it can run in (CI green, a testing URL).
            self.review_uat(key, ctx).await?;
            let r = Self::rv(ctx)?.clone();
            let mut jobs: Vec<(&str, &str, &str)> = vec![];
            if r.round == 0 {
                jobs.extend(LENSES.iter().map(|(l, f)| ("code_reviewer", *l, *f)));
                if security_relevant(&diff) {
                    jobs.push(("code_reviewer", SECURITY.0, SECURITY.1));
                }
            } else {
                jobs.push(("gap_hunter", "gaps", "Whatever the earlier rounds missed."));
            }
            if !changed.is_empty() {
                let n = changed.len();
                changed.rotate_left(r.round as usize % n); // a different reading order each round
            }
            for (i, (role, lens, focus)) in jobs.iter().enumerate().skip(r.job_idx) {
                if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
                let later = r.round > 0;
                let input = json!({
                    "lens": lens, "focus": focus, "pr": Self::pr_json(&r), "ticket": Self::ticket_json(&r),
                    "ci": r.ci, "checks": r.checks, "diff": diff, "changed_files": changed, "incremental": r.since.is_some(),
                    "revisions": Self::revisions(&r), "previous": r.previous,
                    "known": if later { r.findings.iter().map(brief).collect() } else { vec![] },
                    "rejected": if later { r.rejected.iter().map(brief).collect() } else { vec![] },
                    "unread_files": if later { r.unread.clone() } else { vec![] },
                });
                let out = self.agent(key, ctx, role, input).await?;
                let stream = out["_job"].as_str().map(|j| self.root.join("data/jobs").join(j).join("stream.jsonl"));
                let read = stream.and_then(|p| std::fs::read_to_string(p).ok()).map(|s| files_read(&s)).unwrap_or_default();
                let rv = Self::rv(ctx)?;
                for mut f in out["payload"]["findings"].as_array().cloned().unwrap_or_default() {
                    f["source"] = json!(lens);
                    f["round"] = json!(rv.round);
                    rv.candidates.push(f);
                }
                rv.read.extend(read);
                for st in out["payload"]["previous_status"].as_array().cloned().unwrap_or_default() {
                    if let Some(id) = st["id"].as_str().filter(|id| rv.previous.iter().any(|p| p["id"] == *id)) {
                        rv.previous_status.insert(id.to_string(), json!({"status": st["status"], "note": st["note"]}));
                    }
                }
                rv.job_idx = i + 1;
                self.save_ctx(key, ctx)?;
            }
            Self::rv(ctx)?.stage = "verify".into();
            self.save_ctx(key, ctx)?;
        }
    }

    /// The review track's browser check (ADR 0030), for repos whose `uat.tracks` has `review`.
    /// Runs once per pass, in the first round where CI is green on the head and the CI bot's
    /// testing URL is there; gives up after `uat.wait`. Its findings join this round's candidates.
    async fn review_uat(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        let repo = self.repo(ctx)?.clone();
        let Some(cfg) = crate::uat::parse(&serde_json::to_value(&repo.uat)?)? else { return Ok(()) };
        if !cfg.on_track("review") || Self::rv(ctx)?.uat["done"] == true { return Ok(()) }
        let now = db::now();
        let name = ctx.repo.clone().unwrap_or_default();
        let r = Self::rv(ctx)?.clone();
        let since = r.uat["since"].as_i64().unwrap_or(now);
        let give_up = now - since >= cfg.wait_secs() as i64;
        let not_run = |why: String| json!({"since": since, "done": true, "not_run": why});
        let decided: Option<Value> = 'check: {
            let Some(t) = &cfg.testing_url else { break 'check Some(not_run("no uat.testing_url (local mode runs on the issue track)".into())) };
            if let Some(sec) = t.pr_comment.requires_section.as_deref().filter(|s| !r.info.description.contains(*s)) {
                break 'check Some(not_run(format!("the PR body has no `{sec}`")));
            }
            let vcs = Vcs::for_repo(&self.root, &repo)?;
            if r.ci != "green" {
                let ci = vcs.ci(&repo, &name, &r.head).await?;
                if ci != Ci::Success {
                    break 'check give_up.then(|| not_run(format!("CI not green on the head within {} min", cfg.wait_secs() / 60)));
                }
            }
            match cfg.testing_urls(&vcs.pr_comments(&repo, &name, r.info.id).await?) {
                Err(why) if give_up || why.contains("not set") || why.contains("not on uat.hosts") => Some(not_run(why)),
                Err(_) => None,
                Ok(pages) => {
                    let context = json!({"title": r.info.title, "description": r.info.description});
                    let (findings, why) = self.run_uat(key, ctx, &cfg, &pages, context, None).await?;
                    let rv = Self::rv(ctx)?;
                    for mut f in findings {
                        f["round"] = json!(rv.round);
                        rv.candidates.push(f);
                    }
                    Some(json!({"since": since, "done": true, "not_run": why}))
                }
            }
        };
        Self::rv(ctx)?.uat = decided.unwrap_or_else(|| json!({"since": since, "done": false}));
        self.save_ctx(key, ctx)
    }

    pub(crate) async fn light_review(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let r = Self::rv(ctx)?.clone();
        if r.stage == "light_done" { return self.draft_ready(key, ctx); }
        let snap = Self::snapshot(ctx)?;
        let diff = snap.pass().diff.clone();
        let changed = snap.pass().changed.clone();
        let input = json!({
            "pr": Self::pr_json(&r), "ticket": Self::ticket_json(&r), "ci": r.ci, "checks": r.checks,
            "diff": diff, "changed_files": changed, "previous": r.previous,
            "incremental": r.since.is_some(), "revisions": Self::revisions(&r),
        });
        let sel = ctx.package.clone().context("light review without a package")?;
        // A finished reviewer's findings wait in `candidates` (`job_idx` counts reviewers),
        // so a restart doesn't run it again.
        let reviewers = [(sel.claude, "code_reviewer", "lead", "Claude"), (sel.codex, "codex_reviewer", "codex", "Codex")];
        for (i, (on, role, source, name)) in reviewers.into_iter().enumerate().skip(r.job_idx) {
            if !on { continue; }
            let summary = if role == "codex_reviewer" && !self.creds.iter().any(|c| c.codex) {
                "skipped, no Codex credential.".to_string()
            } else {
                let out = self.agent(key, ctx, role, input.clone()).await?;
                for mut f in out["payload"]["findings"].as_array().cloned().unwrap_or_default() {
                    f["source"] = json!(source);
                    Self::rv(ctx)?.candidates.push(f);
                }
                out["summary"].as_str().unwrap_or_default().to_string()
            };
            let before = ctx.lead_output.as_ref().and_then(|o| o["summary"].as_str()).map(|s| format!("{s} ")).unwrap_or_default();
            ctx.lead_output = Some(json!({"summary": format!("{before}{name}: {summary}")}));
            Self::rv(ctx)?.job_idx = i + 1;
            self.save_ctx(key, ctx)?;
        }
        if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
        let anchors = new_side_lines(&diff);
        let mut findings: Vec<Value> = vec![];
        // ponytail: dedupe by exact claim text; Claude and Codex word the same issue differently, so both drafts show.
        for mut f in std::mem::take(&mut Self::rv(ctx)?.candidates) {
            if findings.iter().any(|old| same_claim(old, &f)) { continue; }
            if !blocks(&f) && findings.iter().filter(|f| !blocks(f)).count() >= self.profile.review.max_nits { continue; }
            f["id"] = json!(format!("light-{}", findings.len() + 1));
            f["anchor"] = json!(match anchors.get(f["file"].as_str().unwrap_or_default()) {
                None => "outside_diff",
                Some(lines) if f["line"].as_u64().is_some_and(|l| lines.contains(&l)) => "line",
                Some(_) => "file",
            });
            f["comment"] = json!(format!("{}\n\n{}\n\n{}", f["claim"].as_str().unwrap_or_default(),
                f["evidence"].as_str().unwrap_or_default(), f["suggestion"].as_str().unwrap_or_default()));
            self.db(|c| {
                c.execute("INSERT OR REPLACE INTO findings (id, team_id, repo, source_role, json, verdict_severity, status)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'draft')",
                    params![format!("{key}-{}", f["id"].as_str().unwrap()), key, ctx.repo, f["source"].as_str(), f.to_string(), f["severity"].as_str()])?;
                Ok(())
            })?;
            findings.push(f);
        }
        let rv = Self::rv(ctx)?;
        rv.round = 1;
        rv.new_per_round = vec![findings.iter().filter(|f| blocks(f)).count()];
        rv.findings = findings;
        rv.stage = "light_done".into();
        self.save_ctx(key, ctx)?;
        self.draft_ready(key, ctx)
    }

    /// Each candidate in a fresh verifier context (real / relevant / important).
    pub(crate) async fn verify_round(&self, key: &str, ctx: &mut Ctx, diff: &str) -> Result<bool> {
        let anchors = new_side_lines(diff);
        let max_nits = self.profile.review.max_nits;
        {
            let r = Self::rv(ctx)?;
            while r.new_per_round.len() <= r.round as usize {
                r.new_per_round.push(0);
            }
        }
        loop {
            let r = Self::rv(ctx)?.clone();
            let Some(c) = r.candidates.first().cloned() else { return Ok(false) };
            if r.findings.iter().chain(&r.rejected).chain(&r.previous.iter().map(previous_as_finding).collect::<Vec<_>>()).any(|k| same_claim(k, &c)) {
                Self::rv(ctx)?.candidates.remove(0);
                self.save_ctx(key, ctx)?;
                continue;
            }
            let fid = format!("r{}-{}", r.round + 1, r.findings.len() + r.rejected.len() + 1);
            let input = json!({
                "finding": {"claim": c["claim"], "file": c["file"], "line": c["line"], "evidence": c["evidence"],
                            "suggestion": c["suggestion"], "severity": c["severity"]},
                "pr": Self::pr_json(&r), "ticket": Self::ticket_json(&r), "diff": diff,
                "revisions": Self::revisions(&r), "checks": r.checks,
                // Earlier posted comments, as `p…` ids: a candidate making one of their points is a duplicate.
                "known": r.findings.iter().map(brief).chain(r.previous.iter().map(|p| brief(&previous_as_finding(p)))).collect::<Vec<_>>(),
            });
            if self.review_closed(ctx).await? { return Ok(true); }
            let out = self.agent(key, ctx, "verifier", input).await?;
            let v = &out["payload"];
            let mut f = c.clone();
            f["id"] = json!(fid);
            f["severity"] = v["severity"].clone();
            f["verdict"] = v.clone();
            f["reason"] = v["reason"].clone();
            if let Some(file) = v["file"].as_str().filter(|s| !s.is_empty()) {
                f["file"] = json!(file);
                f["line"] = v["line"].clone();
            }
            let r = Self::rv(ctx)?;
            let nits = r.findings.iter().filter(|x| !blocks(x)).count();
            let dup = v["duplicate_of"].as_str().is_some_and(|d| !d.is_empty());
            let mut keep = v["real"] == true && v["relevant"] == true && !dup;
            if let Some(p) = v["duplicate_of"].as_str().filter(|d| r.previous.iter().any(|p| p["id"] == *d)) {
                f["reason"] = json!(format!("already posted as {p}, still open"));
                let note = r.previous_status.get(p).and_then(|s| s["note"].as_str()).unwrap_or_default().to_string();
                r.previous_status.insert(p.to_string(), json!({"status": "open", "note": note}));
            }
            if keep && !blocks(&f) && nits >= max_nits {
                keep = false;
                f["reason"] = json!(format!("nit over the cap of {max_nits}"));
            }
            let file = f["file"].as_str().unwrap_or_default().to_string();
            f["anchor"] = json!(match anchors.get(&file) {
                None => "outside_diff",
                Some(lines) if f["line"].as_u64().is_some_and(|l| lines.contains(&l)) => "line",
                Some(_) => "file",
            });
            if keep {
                f["comment"] = v["comment"].clone();
                if blocks(&f) {
                    *r.new_per_round.last_mut().unwrap() += 1;
                }
                r.findings.push(f.clone());
            } else {
                r.rejected.push(f.clone());
            }
            r.candidates.remove(0);
            self.db(|c| {
                c.execute(
                    "INSERT OR REPLACE INTO findings (id, team_id, repo, source_role, json, verdict_real,
                       verdict_relevant, verdict_severity, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![format!("{key}-{fid}"), key, ctx.repo, f["source"].as_str(), f.to_string(),
                        v["real"] == true, v["relevant"] == true, f["severity"].as_str(),
                        if keep { "draft" } else { "rejected" }],
                )?;
                Ok(())
            })?;
            if keep { self.guardrail_check(key, ctx.repo.as_deref(), &f)?; }
            self.save_ctx(key, ctx)?;
        }
    }

    pub(crate) fn draft_ready(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        let kept = Self::rv(ctx)?.carried.len();
        if kept > 0 {
            // The fallible reads come first: an error leaves my comments carried for the retry.
            // From this machine's pinned pass: a worker review's worktree isn't here.
            let anchors = new_side_lines(&Self::snapshot(ctx)?.full.diff);
            let r = Self::rv(ctx)?;
            for (i, c) in std::mem::take(&mut r.carried).into_iter().enumerate() {
                let anchor = match anchors.get(c["file"].as_str().unwrap_or_default()) {
                    None => "outside_diff",
                    Some(lines) if c["line"].as_u64().is_some_and(|l| lines.contains(&l)) => "line",
                    Some(_) => "file",
                };
                r.findings.push(json!({"id": format!("carried-{}", i + 1), "file": c["file"], "line": c["line"],
                    "comment": c["text"], "severity": "nit", "source": "carried", "carried_from": c["from"],
                    "anchor": anchor}));
            }
        }
        let r = Self::rv(ctx)?.clone();
        let major = r.findings.iter().filter(|f| blocks(f)).count();
        let mut summary = format!(
            "{major} blocker/major + {} nit after {} rounds (new per round: {:?}); CI {}.",
            r.findings.len() - major, r.round, r.new_per_round, r.ci
        );
        if self.is_light(ctx)? {
            summary = format!("{major} blocker/major + {} nit in one light pass; CI {}. {}",
                r.findings.len() - major, r.ci,
                ctx.lead_output.as_ref().and_then(|o| o["summary"].as_str()).unwrap_or_default());
        }
        if r.saturated {
            summary.push_str(" Still finding issues at the round cap: the PR probably needs rework.");
        }
        if !r.unread.is_empty() {
            summary.push_str(&format!(" Never opened: {}.", r.unread.join(", ")));
        }
        let outside = r.findings.iter().filter(|f| f["anchor"] == "outside_diff").count();
        if outside > 0 {
            summary.push_str(&format!(" {outside} finding(s) point outside the diff and won't be posted inline."));
        }
        if kept > 0 {
            summary.push_str(&format!(" {kept} of my comment(s) carried over from the earlier review, which wasn't posted because the PR changed."));
        }
        if let Some(why) = r.uat["not_run"].as_str() {
            summary.push_str(&format!(" Browser check not run: {why}."));
        }
        let still_open = open_previous(&r).len();
        if still_open > 0 {
            summary.push_str(&format!(" {still_open} earlier comment(s) still open."));
        }
        ctx.inbox = Some(self.inbox_add(key, "pr_review", &format!("{key}: review drafted — {}", r.info.title),
            json!({"url": r.info.url, "summary": summary, "findings": r.findings, "still_open": open_previous(&r), "models": self.models_used(key)?, "quota": self.quota_used(key)?,
                   "how": "open the issue's Code review tab to edit and submit; `skip` = don't post"}))?);
        Ok(IssueState::MyReview)
    }

    /// Waits for my review from the app; `post` / `skip` also work on the inbox card.
    pub(crate) async fn my_review(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        self.backfill_tiers(ctx);
        // Browser-check findings left unverified (e.g. the hand-off back to the loop failed): verify them.
        let r = Self::rv(ctx)?;
        if r.stage == "verify" && !r.candidates.is_empty() {
            ctx.inbox = None;
            self.db(|c| {
                c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='pr_review' AND state='open'", [key])?;
                Ok(())
            })?;
            return Ok(IssueState::ReviewLoop);
        }
        if self.uat_now_possible(ctx)? {
            // The browser check was skipped for a missing skill that is there now: run it, and
            // let the verifier see what it found before the review comes back to me.
            if Self::rv(ctx)?.uat["done"] == true { Self::rv(ctx)?.uat = Value::Null; }
            // The review is already mine: a check that can't run is said in it, not escalated.
            if let Err(e) = self.review_uat(key, ctx).await {
                let Some(b) = e.downcast_ref::<crate::flow::Blocked>() else { return Err(e) };
                Self::rv(ctx)?.uat = json!({"since": db::now(), "done": true, "not_run": format!("blocked: {}", b.summary)});
                self.save_ctx(key, ctx)?;
            }
            let r = Self::rv(ctx)?;
            if !r.candidates.is_empty() {
                r.stage = "verify".into();
                ctx.inbox = None;
                self.db(|c| {
                    c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='pr_review' AND state='open'", [key])?;
                    Ok(())
                })?;
                return Ok(IssueState::ReviewLoop);
            }
        }
        if let Some(a) = ctx.inbox.as_deref().map(|id| self.inbox_answer(id)).transpose()?.flatten() {
            match a.trim() {
                v @ ("skip" | "post") => self.submit_drafts(key, ctx, if v == "post" { "comment" } else { "skip" })?,
                _ => ctx.inbox = None,
            }
        }
        let reviews = self.pending_reviews(key)?;
        if reviews.is_empty() {
            return Ok(IssueState::MyReview);
        }
        self.post_reviews(key, ctx, IssueState::MyReview, reviews).await
    }

    /// The pr_review card's `post` / `skip` becomes a submission like the app's, in the same
    /// transaction that lets go of the card: a failed post can't lose it.
    fn submit_drafts(&self, key: &str, ctx: &mut Ctx, verdict: &str) -> Result<()> {
        let r = Self::rv(ctx)?;
        let comments: Vec<Value> = r.findings.iter()
            .map(|f| json!({"file": f["file"], "line": f["line"], "text": f["comment"],
                "source": if f["source"] == "carried" { "me" } else { "team" }}))
            .collect();
        let answer = json!({"verdict": verdict, "summary": "", "head": r.head, "comments": comments});
        ctx.inbox = None;
        let json = serde_json::to_string(ctx)?;
        let now = db::now();
        self.db(|c| {
            let tx = write_tx(c)?;
            tx.execute(
                "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at, answered_at, answer_json)
                 VALUES (?1, ?2, 'review', ?3, '{}', 'answered', ?4, ?4, ?5)",
                params![format!("{key}-review-card-{now}"), key, format!("{key}: your review"), now, answer.to_string()],
            )?;
            tx.execute("UPDATE issues SET ctx = ?2 WHERE key = ?1", params![key, json])?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Every submitted review, oldest first: "Comment only" then "Approve" posts both. Each
    /// stays open until its outcome is saved with the state it leads to, so a forge outage
    /// keeps it for the retry and a crash right after can't strand the run in `from`, the
    /// state it stays in when nothing moves the issue on.
    async fn post_reviews(&self, key: &str, ctx: &mut Ctx, from: IssueState, reviews: Vec<(String, Value)>) -> Result<IssueState> {
        let mut state = from;
        for (id, review) in reviews {
            let head = Self::rv(ctx)?.head.clone();
            state = match review["verdict"].as_str().unwrap_or("") {
                // A skip of an earlier pass (or of an unknown one) says nothing about this one.
                "skip" if review["head"].as_str() != Some(head.as_str()) => {
                    self.finish_review(key, ctx, &id, from, state)?;
                    self.event(key, "review_ignored", json!({"verdict": "skip", "reviewed": review["head"], "now": head}))?;
                    continue;
                }
                "skip" => self.pass_done(key, ctx, "skipped")?,
                v => {
                    let comments = review["comments"].as_array().cloned().unwrap_or_default();
                    let actions = review["previous_actions"].as_array().cloned().unwrap_or_default();
                    self.post_review(key, ctx, &id, v, review["head"].as_str(), &comments, &actions).await?
                }
            };
            self.finish_review(key, ctx, &id, from, state)?;
            self.event(key, "review", review)?;
            // Done, or a refused (stale) submission: the rest waits for the next step.
            if state != IssueState::ReviewWatch { break; }
        }
        Ok(state)
    }

    /// Inline comments only (no summary comment); team-drafted ones carry the prefix.
    /// `head` is the PR head the submission was made on; none (saved by an older version) may
    /// be any earlier pass's, so it's refused like a stale one.
    #[allow(clippy::too_many_arguments)]
    async fn post_review(&self, key: &str, ctx: &mut Ctx, id: &str, verdict: &str, head: Option<&str>, comments: &[Value], actions: &[Value]) -> Result<IssueState> {
        if self.review_closed(ctx).await? { return Ok(IssueState::Done); }
        let r = Self::rv(ctx)?;
        let live = r.info.head.clone();
        let moved = !live.is_empty() && !r.head.starts_with(&live);
        if head != Some(r.head.as_str()) || moved {
            return self.refuse_stale(key, ctx, verdict, head, &live, moved, comments);
        }
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let vcs = Vcs::for_repo(&self.root, &repo)?;
        let r = Self::rv(ctx)?.clone();
        let anchors = new_side_lines(&Self::snapshot(ctx)?.full.diff);
        let prefix = &self.profile.review.comment_prefix;
        let mut skipped = vec![];
        for c in comments {
            let file = c["file"].as_str().unwrap_or_default();
            let body = c["text"].as_str().unwrap_or_default().trim();
            let Some(lines) = anchors.get(file).filter(|_| !body.is_empty()) else {
                skipped.push(c.clone());
                continue;
            };
            let line = c["line"].as_u64().filter(|l| lines.contains(l));
            let text = if c["source"] == "team" { format!("{prefix}{body}") } else { body.to_string() };
            let mut rec = json!({"file": file, "line": line, "text": text});
            let same = |p: &Value| p["file"] == rec["file"] && p["line"] == rec["line"] && p["text"] == rec["text"];
            if Self::rv(ctx)?.posted.iter().any(same) {
                continue; // resumed after a crash mid-posting
            }
            // A team draft the member didn't edit that repeats an open earlier comment: not posted.
            if let Some(p) = duplicate_of_open(&r, c, line) {
                self.event(key, "comment_deduped", json!({"file": file, "line": line, "previous": p}))?;
                continue;
            }
            let posted = vcs.post_comment(&repo, &name, r.info.id, &r.head, file, line, &text).await?;
            rec["vcs_id"] = json!(posted.id);
            rec["thread_id"] = json!(posted.thread);
            Self::rv(ctx)?.posted.push(rec);
            self.save_ctx(key, ctx)?;
        }
        // The member's choice per open earlier comment (ADR 0031): `reply` on its thread, or
        // `resolve` it; `leave` (or nothing) posts nothing. Done ones are remembered across a crash.
        for a in actions {
            let (Some(pid), Some(action)) = (a["id"].as_str(), a["action"].as_str()) else { continue };
            let Some(p) = r.previous.iter().find(|p| p["id"] == pid) else { continue };
            let thread = p["thread_id"].as_str().unwrap_or_default();
            let done = format!("{pid}:{action}");
            if thread.is_empty() || action == "leave" || Self::rv(ctx)?.previous_done.contains(&done) { continue; }
            match action {
                "reply" => {
                    let text = a["text"].as_str().map(str::trim).filter(|t| !t.is_empty()).unwrap_or("Still not addressed.");
                    vcs.reply(&repo, &name, r.info.id, thread, text).await?;
                }
                "resolve" => vcs.resolve(&repo, &name, r.info.id, thread).await?,
                _ => continue,
            }
            Self::rv(ctx)?.previous_done.push(done);
            self.save_ctx(key, ctx)?;
        }
        if matches!(verdict, "approve" | "request_changes") && r.verdict_set.as_deref() != Some(id) {
            vcs.set_review(&repo, &name, r.info.id, &r.head, verdict).await?;
            Self::rv(ctx)?.verdict_set = Some(id.to_string());
            self.save_ctx(key, ctx)?;
        }
        self.event(key, "review_posted", json!({"verdict": verdict, "posted": Self::rv(ctx)?.posted.len(),
            "skipped": skipped, "url": r.info.url}))?;
        self.pass_done(key, ctx, verdict)
    }

    /// A submission made on another head than the PR's: posting it would put comments and a
    /// verdict on code I didn't review. Nothing is posted; my comments come back as drafts.
    #[allow(clippy::too_many_arguments)]
    fn refuse_stale(&self, key: &str, ctx: &mut Ctx, verdict: &str, sub_head: Option<&str>, live: &str, moved: bool, comments: &[Value]) -> Result<IssueState> {
        // Team drafts come back with the next pass's findings; only mine are carried.
        let kept: Vec<Value> = comments.iter()
            .filter(|c| c["source"] != "team" && !c["text"].as_str().unwrap_or_default().trim().is_empty())
            .map(|c| json!({"file": c["file"], "line": c["line"], "text": c["text"], "from": sub_head}))
            .collect();
        let n = kept.len();
        // A retry after a failed refusal (the submission is still open) carries them once.
        let carried = &mut Self::rv(ctx)?.carried;
        for c in kept {
            if !carried.contains(&c) { carried.push(c); }
        }
        self.event(key, "review_stale", json!({"reviewed": sub_head, "now": live, "kept": n, "verdict": verdict}))?;
        let short = |h: &str| h.chars().take(12).collect::<String>();
        let now = if moved { live.to_string() } else { Self::rv(ctx)?.head.clone() };
        let made_on = sub_head.map_or("an unknown head".into(), short);
        ctx.note = Some(format!("your {verdict} was made on {made_on} but the PR is now at {}: nothing posted; \
            {n} comment(s) kept as drafts for the next review", short(&now)));
        // Also a card drafted by an attempt that crashed before its state was saved.
        ctx.inbox = None;
        self.db(|c| {
            c.execute("UPDATE inbox SET state='closed' WHERE team_id=?1 AND kind='pr_review' AND state='open'", [key])?;
            Ok(())
        })?;
        if moved {
            return Ok(IssueState::ReviewContext);
        }
        self.draft_ready(key, ctx)
    }

    fn pass_done(&self, key: &str, ctx: &mut Ctx, how: &str) -> Result<IssueState> {
        // ADR 0039 §4: the parts this pass showed are omitted from later passes while unchanged.
        // A skipped pass was not read, so it doesn't count.
        if how != "skipped" {
            let seen: Vec<String> = crate::tiers::fingerprints(&ctx.tiers).collect();
            ctx.reviewed.extend(seen);
        }
        let r = Self::rv(ctx)?;
        r.last_reviewed = Some(r.head.clone());
        ctx.inbox = None; // the pr_review card closes with the state change
        ctx.note = Some(format!("review {how}; watching for new commits"));
        ctx.next_check = db::now() + PR_CHECK_SECS;
        self.db(|c| {
            c.execute("UPDATE findings SET status='closed' WHERE team_id=?1 AND status='draft'", [key])?;
            Ok(())
        })?;
        Ok(IssueState::ReviewWatch)
    }

    /// New commits → another pass (incremental); merged/declined → done.
    /// The pass's browser check didn't run because its skill was missing, and the skill resolves
    /// now (committed, or the local profile's copy, ADR 0030); not after a light review.
    fn uat_now_possible(&self, ctx: &mut Ctx) -> Result<bool> {
        let r = Self::rv(ctx)?.clone();
        if r.stage == "light_done" { return Ok(false) }
        // Re-run, still waiting for CI or the testing URL: try again every PR_CHECK_SECS until `uat.wait`.
        if r.uat["done"] == false {
            if db::now() < ctx.next_check { return Ok(false) }
            ctx.next_check = db::now() + PR_CHECK_SECS;
            return Ok(true);
        }
        let repo = self.repo(ctx)?.clone();
        let Some(cfg) = crate::uat::parse(&serde_json::to_value(&repo.uat)?)? else { return Ok(false) };
        // Reset by an interrupted re-run (e.g. it escalated): try again.
        if r.uat.is_null() && cfg.on_track("review") { return Ok(true) }
        if !r.uat["not_run"].as_str().is_some_and(|w| w.starts_with("skill ")) { return Ok(false) }
        let Some(skill) = cfg.skill.as_deref() else { return Ok(false) };
        Ok(self.uat_skill(ctx, skill)?.is_some())
    }

    /// Reviews whose pass activated before tiers (or ADR 0039's parts) existed get them once,
    /// here (saved with the step).
    fn backfill_tiers(&self, ctx: &mut Ctx) {
        let never = ctx.tiers.is_empty() && ctx.tiers_missing.is_empty();
        let old = !ctx.tiers.is_empty() && ctx.tiers_version < crate::tiers::VERSION;
        if never || old { self.compute_tiers(ctx); }
    }

    pub(crate) async fn review_watch(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
        self.backfill_tiers(ctx);
        // A review submitted while watching (e.g. Approve after the first pass) still gets posted.
        let reviews = self.pending_reviews(key)?;
        if !reviews.is_empty() {
            return self.post_reviews(key, ctx, IssueState::ReviewWatch, reviews).await;
        }
        if db::now() < ctx.next_check {
            return Ok(IssueState::ReviewWatch);
        }
        let repo = self.repo(ctx)?.clone();
        let name = ctx.repo.clone().unwrap_or_default();
        let r = Self::rv(ctx)?.clone();
        let info = Vcs::for_repo(&self.root, &repo)?.pr_info(&repo, &name, r.info.id).await?;
        ctx.next_check = db::now() + PR_CHECK_SECS;
        Self::rv(ctx)?.info = info.clone();
        if info.state != "OPEN" {
            ctx.note = Some(format!("PR {}", info.state.to_lowercase()));
            ctx.inbox = None;
            return Ok(IssueState::Done);
        }
        let last = r.last_reviewed.unwrap_or_default();
        if !info.head.is_empty() && !last.starts_with(&info.head) {
            self.event(key, "pr_updated", json!({"head": info.head}))?;
            return Ok(IssueState::ReviewContext);
        }
        Ok(IssueState::ReviewWatch)
    }

    /// `review.auto`: every new review request goes to the team.
    pub async fn poll_reviews(&self) -> Result<()> {
        if !self.profile.review.auto {
            return Ok(());
        }
        let (found, errors) = all_requests(&self.root, &self.profile).await;
        for (name, e) in errors {
            eprintln!("review requests {name}: {e}");
        }
        for (name, info) in found {
            let key = review_key(&name, info.id);
            let known = self.db(|c| {
                Ok(c.query_row("SELECT 1 FROM issues WHERE key = ?1", [&key], |_| Ok(())).optional()?.is_some())
            })?;
            if !known {
                self.start_default_run(|c| enqueue_review(c, &name, &info, "auto"))?;
            }
        }
        Ok(())
    }
}

/// Review requests across the profile's repos, all repos at once. The user
/// lookup happens once per VCS kind, not per repo.
pub async fn all_requests(root: &Path, profile: &crate::profile::Profile) -> (Vec<(String, PrInfo)>, Vec<(String, String)>) {
    let mut errors = vec![];
    let mut me: BTreeMap<String, String> = BTreeMap::new();
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(12));
    let mut set = tokio::task::JoinSet::new();
    for (name, repo) in &profile.repos {
        let vcs = match Vcs::for_repo(root, repo) {
            Ok(v) => v,
            Err(e) => {
                errors.push((name.clone(), format!("{e:#}")));
                continue;
            }
        };
        let account = format!("{}:{}", repo.vcs, repo.api_url);
        let who = match me.get(&account) {
            Some(w) => w.clone(),
            None => match vcs.me().await {
                Ok(w) => {
                    me.insert(account, w.clone());
                    w
                }
                Err(e) => {
                    errors.push((name.clone(), format!("{e:#}")));
                    continue;
                }
            },
        };
        let (name, repo, sem) = (name.clone(), repo.clone(), sem.clone());
        set.spawn(async move {
            let _permit = sem.acquire().await;
            let res = vcs.review_requests(&repo, &name, &who).await;
            (name, res)
        });
    }
    let mut found = vec![];
    while let Some(r) = set.join_next().await {
        match r {
            // Drafts aren't ready for review yet; they show up once marked ready.
            Ok((name, Ok(list))) => found.extend(list.into_iter().filter(|i| !i.draft).map(|i| (name.clone(), i))),
            Ok((name, Err(e))) => errors.push((name, format!("{e:#}"))),
            Err(e) => errors.push(("?".into(), e.to_string())),
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.id.cmp(&b.1.id)));
    (found, errors)
}

/// Fetch into private temporary refs: viewing a PR never changes a team's pinned pass.
pub fn preview_diff(source: &Path, provider_ref: &str, dest: &str) -> Result<(String, String)> {
    let key = format!("preview-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos());
    let result = (|| {
        let pins = git::fetch_pr(source, &key, 1, provider_ref, dest, None)?;
        let diff = git::diff_refs(source, &pins.merge_base, &pins.head)?;
        anyhow::ensure!(diff.len() <= 16 << 20, "diff is too large to review in the app (more than 16 MiB)");
        Ok((diff, pins.head))
    })();
    let cleanup = git::drop_review_refs(source, &key, 2);
    let diff = result?;
    cleanup?;
    Ok(diff)
}

#[derive(Debug, Deserialize)]
pub struct ManualSubmission {
    pub head: String,
    pub verdict: String,
    pub comments: Vec<ManualComment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManualComment {
    pub file: String,
    pub line: Option<u64>,
    pub text: String,
}

#[derive(Default, Serialize, Deserialize)]
struct ManualPosted {
    comments: Vec<ManualComment>,
    verdict: Option<String>,
}

/// A personal review posts through the same provider API, without creating or changing a team run.
pub async fn submit_manual(root: &Path, profile: &crate::profile::Profile, name: &str, id: u64, submission: ManualSubmission) -> Result<()> {
    let ManualSubmission { head, verdict, mut comments } = submission;
    anyhow::ensure!(["approve", "request_changes", "comment", "skip"].contains(&verdict.as_str()), "unknown verdict {verdict}");
    if verdict == "skip" { return Ok(()); }
    anyhow::ensure!(git::valid_sha(&head), "reload the review: its commit id is missing or invalid");
    let repo = profile.repos.get(name).with_context(|| format!("repo {name} not in profile"))?;
    let vcs = Vcs::for_repo(root, repo)?;
    let info = vcs.pr_info(repo, name, id).await?;
    anyhow::ensure!(info.state == "OPEN", "PR is no longer open ({})", info.state);
    let source = repo.ensure_source(root, name).await?;
    let (diff, live_head) = preview_diff(&source, &vcs.fetch_ref(id, &info.branch), &info.dest)?;
    anyhow::ensure!(head == live_head && (info.head.is_empty() || head.starts_with(&info.head)),
        "PR changed since you opened it: nothing posted; reload the diff and check your draft comments");
    let anchors = new_side_lines(&diff);
    for comment in &mut comments {
        comment.text = comment.text.trim().to_string();
        let lines = anchors.get(&comment.file).context("comment file is outside the current diff")?;
        anyhow::ensure!(!comment.text.is_empty(), "comment is empty");
        anyhow::ensure!(comment.line.is_none_or(|line| lines.contains(&line)), "comment line is outside the current diff");
    }
    anyhow::ensure!(verdict != "comment" || !comments.is_empty(), "add a comment before submitting");
    // A separate journal leaves running team reviews alone and resumes after a partial post.
    use sha2::{Digest, Sha256};
    let key: String = Sha256::digest(format!("{}:{name}:{id}:{head}", profile.name)).iter().map(|b| format!("{b:02x}")).collect();
    let dir = root.join("data/reviews/manual");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{key}.lock")))?;
    lock.try_lock().context("this PR review is already being submitted; retry when it finishes")?;
    let path = dir.join(format!("{key}.json"));
    let mut posted: ManualPosted = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ManualPosted::default(),
        Err(error) => return Err(error.into()),
    };
    for comment in comments {
        if posted.comments.contains(&comment) { continue; }
        vcs.post_comment(repo, name, id, &head, &comment.file, comment.line, &comment.text).await?;
        posted.comments.push(comment);
        crate::settings::atomic_write(&path, &serde_json::to_vec(&posted)?, true)?;
    }
    if matches!(verdict.as_str(), "approve" | "request_changes") && posted.verdict.as_deref() != Some(&verdict) {
        vcs.set_review(repo, name, id, &head, &verdict).await?;
        posted.verdict = Some(verdict);
        crate::settings::atomic_write(&path, &serde_json::to_vec(&posted)?, true)?;
    }
    Ok(())
}

/// `dat review-requests`: open PRs where I'm a reviewer, across the profile's repos.
pub async fn list_requests(root: &Path, profile: &crate::profile::Profile, conn: &Connection) -> Value {
    let (found, errors) = all_requests(root, profile).await;
    let rows: Vec<Value> = found
        .into_iter()
        .map(|(name, i)| {
            let key = review_key(&name, i.id);
            let state: Option<String> = conn
                .query_row("SELECT state FROM issues WHERE key = ?1", [&key], |r| r.get(0))
                .optional()
                .ok()
                .flatten();
            json!({"repo": name, "key": key, "team_state": state, "pr": i})
        })
        .collect();
    let errors: Vec<Value> = errors.into_iter().map(|(repo, error)| json!({"repo": repo, "error": error})).collect();
    json!({"requests": rows, "errors": errors})
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn review_checks_run_only_where_they_can() {
        use super::review_checks_skip;
        let repo = |y: &str| serde_yaml::from_str::<crate::profile::Repo>(&format!("vcs: local\n{y}")).unwrap();
        assert_eq!(review_checks_skip(&repo(""), false), Some(vec![]), "no checks: nothing shown");
        assert_eq!(review_checks_skip(&repo("commands: {test: t}"), false), None);
        assert_eq!(review_checks_skip(&repo("commands: {test: t}"), true), None, "a worker runs plain checks");
        let host = repo("commands: {test: t, setup_host: npm ci}");
        assert_eq!(review_checks_skip(&host, false), None);
        let skipped = review_checks_skip(&host, true).unwrap();
        assert!(skipped[0]["ok"].is_null() && skipped[0]["tail"].as_str().unwrap().contains("setup_host"), "{skipped:?}");
    }

    #[test]
    fn earlier_comments_carry_until_addressed_and_never_post_twice() {
        use super::*;
        // Pass 1 posted one comment; pass 2 starts with it as p1.
        let posted = vec![json!({"file": "a.rs", "line": 10, "text": "x can overflow", "vcs_id": "41", "thread_id": "41"})];
        let prev = carry_previous(&[], &BTreeMap::new(), posted);
        assert_eq!(prev[0]["id"], "p1");
        // A reviewer says it's still open; nothing else posted: it stays p1 and shows as open.
        let mut r = Review { previous: prev.clone(), ..Default::default() };
        r.previous_status.insert("p1".into(), json!({"status": "open", "note": "still unchecked"}));
        let open = open_previous(&r);
        assert_eq!((open.len(), open[0]["note"].as_str()), (1, Some("still unchecked")));
        // An unedited team draft at a nearby line repeats it: dropped. Member text, or an edit, posts.
        r.findings = vec![json!({"file": "a.rs", "line": 12, "comment": "x can overflow here"})];
        let draft = json!({"file": "a.rs", "line": 12, "text": "x can overflow here", "source": "team"});
        assert_eq!(duplicate_of_open(&r, &draft, Some(12)).as_deref(), Some("p1"));
        let edited = json!({"file": "a.rs", "line": 12, "text": "x can overflow here, see #12", "source": "team"});
        assert_eq!(duplicate_of_open(&r, &edited, Some(12)), None);
        let mine = json!({"file": "a.rs", "line": 12, "text": "x can overflow here"});
        assert_eq!(duplicate_of_open(&r, &mine, Some(12)), None);
        assert_eq!(duplicate_of_open(&r, &draft, Some(20)), None, "more than 3 lines away");
        // Addressed: gone next pass; a new posted comment is renumbered after the open ones.
        r.previous_status.insert("p1".into(), json!({"status": "addressed"}));
        let next = carry_previous(&r.previous, &r.previous_status, vec![json!({"file": "b.rs", "line": 1, "text": "new"})]);
        assert_eq!(next.len(), 1);
        assert_eq!((next[0]["id"].as_str(), next[0]["file"].as_str()), (Some("p1"), Some("b.rs")));
    }

    use super::*;

    #[test]
    fn preview_shows_code_without_changing_checkout_or_review_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(source).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(source.join("code.rs"), "old\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "base"]);
        let base = run(&["rev-parse", "HEAD"]);
        run(&["checkout", "-qb", "feature"]);
        std::fs::write(source.join("code.rs"), "new\n").unwrap();
        run(&["commit", "-qam", "change"]);
        run(&["checkout", "-q", "main"]);
        run(&["update-ref", "refs/dat/repo-pr7/1/head", &base]);
        let before = run(&["show-ref"]);
        let (diff, head) = preview_diff(source, "feature", "main").unwrap();
        assert_eq!(head, run(&["rev-parse", "feature"]));
        assert!(diff.contains("-old\n+new"));
        assert_eq!(run(&["show-ref"]), before);
        assert_eq!(run(&["branch", "--show-current"]), "main");
        assert_eq!(std::fs::read_to_string(source.join("code.rs")).unwrap(), "old\n");
        assert!(preview_diff(source, "feature", "missing").is_err());
        assert_eq!(run(&["show-ref"]), before, "failed previews clean partial pins too");
    }

    #[tokio::test]
    async fn manual_review_posts_once_and_rejects_invalid_or_stale_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let source = root.join("source");
        std::fs::create_dir(&source).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&source).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(source.join("code.rs"), "old\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "base"]);
        run(&["checkout", "-qb", "feature"]);
        std::fs::write(source.join("code.rs"), "new\n").unwrap();
        run(&["commit", "-qam", "change"]);
        let head = run(&["rev-parse", "HEAD"]);
        run(&["checkout", "-q", "main"]);
        let mut profile: crate::profile::Profile = serde_yaml::from_str(&format!("name: test\n{}", include_str!("../../../profiles/default/profile.yaml"))).unwrap();
        let repo = serde_json::from_value(json!({"vcs": "local", "source": source, "base": "main"})).unwrap();
        profile.repos.insert("demo".into(), repo);
        let dir = root.join("data/local/prs/demo");
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("7.json");
        std::fs::write(&record, json!({"pr": {"id": 7, "url": "local://demo/pr/7"}, "branch": "feature", "dest": "main", "state": "OPEN"}).to_string()).unwrap();
        let comment = json!({"file": "code.rs", "line": 1, "text": " Please check this "});
        let submission = |verdict: &str, comments: Value| serde_json::from_value(json!({"head": head, "verdict": verdict, "comments": comments})).unwrap();
        let log = dir.join("7.review.jsonl");
        // Validate every comment before posting the first one.
        assert!(submit_manual(root, &profile, "demo", 7, submission("comment", json!([comment, {"file":"code.rs", "line":99, "text":"invalid"}]))).await.is_err());
        assert!(!log.exists());
        assert!(submit_manual(root, &profile, "demo", 7, submission("unknown", json!([]))).await.is_err());
        assert!(submit_manual(root, &profile, "demo", 7, submission("comment", json!([]))).await.is_err());
        for _ in 0..2 {
            submit_manual(root, &profile, "demo", 7, submission("request_changes", json!([comment]))).await.unwrap();
        }
        let posted = std::fs::read_to_string(&log).unwrap();
        assert_eq!(posted.lines().count(), 1, "retry must not duplicate comments");
        let posted: Value = serde_json::from_str(posted.trim()).unwrap();
        assert_eq!(posted["text"], "Please check this");
        assert_eq!(posted["head"], head);
        let rec: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(rec["my_review"], "request_changes");
        submit_manual(root, &profile, "demo", 7, submission("approve", json!([]))).await.unwrap();
        let rec: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(rec["my_review"], "approve");
        let lock_path = std::fs::read_dir(root.join("data/reviews/manual")).unwrap()
            .map(|entry| entry.unwrap().path()).find(|path| path.extension().is_some_and(|ext| ext == "lock")).unwrap();
        let lock = std::fs::File::open(lock_path).unwrap();
        // Another test's fork can hold a copy of the submit's lock fd until it execs: retry briefly.
        let mut tries = 0;
        while let Err(e) = lock.try_lock() {
            tries += 1;
            assert!(tries < 200, "{e:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(submit_manual(root, &profile, "demo", 7, submission("approve", json!([]))).await.unwrap_err().to_string().contains("already being submitted"));
        drop(lock);
        run(&["checkout", "-q", "feature"]);
        std::fs::write(source.join("code.rs"), "newer\n").unwrap();
        run(&["commit", "-qam", "new head"]);
        run(&["checkout", "-q", "main"]);
        let error = submit_manual(root, &profile, "demo", 7, submission("approve", json!([comment]))).await.unwrap_err();
        assert!(error.to_string().contains("PR changed"));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
        assert!(!root.join("data/state.db").exists(), "manual reviews do not create team runs");
    }

    #[test]
    fn ticket_keys() {
        assert_eq!(ticket_key("shelly-PL-6481").as_deref(), Some("PL-6481"));
        assert_eq!(ticket_key("feature/AD-1814-gateway").as_deref(), Some("AD-1814"));
        assert_eq!(ticket_key("AD-1814: port gateway").as_deref(), Some("AD-1814"));
        assert_eq!(ticket_key("no key here, PL-x"), None);
        // ponytail: key-shaped words match too; the tracker lookup just fails and is ignored.
        assert_eq!(ticket_key("fix UTF-8 bug").as_deref(), Some("UTF-8"));
    }

    #[test]
    fn diff_anchors() {
        let d = "diff --git a/src/a.js b/src/a.js\n--- a/src/a.js\n+++ b/src/a.js\n@@ -10,3 +10,4 @@ fn\n ctx\n-old\n+new1\n+new2\n ctx2\n";
        let m = new_side_lines(d);
        assert_eq!(m["src/a.js"].iter().copied().collect::<Vec<_>>(), vec![10, 11, 12, 13]);
    }

    #[test]
    fn coverage_from_transcript() {
        let s = concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/work/src/a.js"}}]}}"#, "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{"path":"/work/src/b.js"}}]}}"#, "\n",
            "garbage\n"
        );
        assert_eq!(files_read(s).into_iter().collect::<Vec<_>>(), vec!["src/a.js"]);
    }

    #[test]
    fn stop_rule() {
        assert_eq!(stop_after(1, 2, 4, 0, 0), None); // always at least min rounds
        assert_eq!(stop_after(2, 2, 4, 0, 0), Some(false));
        assert_eq!(stop_after(2, 2, 4, 1, 0), None); // still finding
        assert_eq!(stop_after(2, 2, 4, 0, 1), None); // a changed file nobody opened
        assert_eq!(stop_after(4, 2, 4, 2, 0), Some(true)); // cap, saturated
    }

    #[test]
    fn lockfiles_and_security_hints() {
        assert!(ignored("app/package-lock.json") && ignored("dist/caroda.min.js") && !ignored("src/dist.ts"));
        assert!(security_relevant("+++ b/x\n+window.addEventListener('message', e => el.innerHTML = e.data)"));
        assert!(!security_relevant("-el.innerHTML = x\n+const y = 1"));
    }
}

/// What `ReviewContext` stores instead of running the repo's checks (ADR 0037 decision 4), or
/// `None` when they run: no checks → nothing; `stack:` → not run (a review is no box state);
/// a worker with `setup_host` → not run (workers refuse it).
fn review_checks_skip(repo: &crate::profile::Repo, worker: bool) -> Option<Vec<Value>> {
    let not_run = |why: &str| Some(vec![json!({"name": "checks", "ok": null, "tail": why})]);
    if crate::gates::check_commands(repo).next().is_none() {
        Some(vec![])
    } else if repo.stack.is_some() {
        not_run("the repository has a stack box, and reviews don't start one yet")
    } else if worker && repo.commands.setup_host.is_some() {
        not_run("the review runs on a worker, and this repository's setup_host runs only on the local host")
    } else {
        None
    }
}
