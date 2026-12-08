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

mod context;
mod findings;
mod my_review;
mod requests;
mod rounds;
mod self_review;
mod watch;
#[cfg(test)]
use context::*;
pub use findings::*;
pub use requests::*;
pub use self_review::*;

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


impl App {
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
}

#[cfg(test)]
mod tests;
