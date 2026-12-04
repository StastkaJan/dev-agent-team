# Run host selection, Plan 0: review posting fixes — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** My review submissions survive forge outages, and never post against a PR head other than the one reviewed.

**Architecture:** A submitted review stays an `answered` inbox row until its posting outcome is saved; closing it and saving ctx share one transaction. Each submission carries the head of the pass it was made on; posting refuses when that head, or the PR's live head, differs from the reviewed head, and carries the comments into the next pass's drafts. GitHub/GitLab requests are bound to the reviewed SHA.

**Tech Stack:** Rust (tokio, rusqlite, reqwest, serde_json), React/TS app (one line).

**Spec:** `docs/superpowers/specs/2026-11-02-run-host-selection-design.md` §7 (delivery row "Plan 0" in §8).

## Global Constraints

- Two small PRs: Tasks 1 (§7.2 lost submissions) and Tasks 2–3 (§7.1 stale posting), the second stacked on the first. Branches from `origin/main`.
- Issue-track reviews (`App::step` consuming `review` rows for non-review runs) keep today's behaviour.
- Per-comment retry records (`Review.posted`, `review.rs:727-733`) stay; they are the dedupe on retry.
- Bitbucket can't bind a comment or verdict to a revision: document it on `Vcs::post_comment`, rely on the pre-check.
- `cargo test -p dat` and `cargo test -p dat-api` green; `cargo clippy --workspace` no new warnings.

---

### Task 1: Submissions stay pending until posted (§7.2)

**Files:**
- Modify: `crates/dat/src/flow.rs` (`take_reviews` ~786; tests module)
- Modify: `crates/dat/src/review.rs` (`Review` struct, `my_review`, `post_reviews`, `post_review`, `review_watch`)

**Interfaces:**
- Produces: `App::pending_reviews(&self, key) -> Result<Vec<(String, Value)>>` (answered `review` rows, oldest first, not closed); `App::finish_review(&self, key, ctx: &Ctx, id: &str) -> Result<()>` (closes row `id` and saves ctx in one transaction); `App::submit_drafts(&self, key, ctx: &mut Ctx, verdict: &str) -> Result<()>` (turns a card `post`/`skip` into a submission row); `Review.verdict_set: Option<String>`; `post_review(&self, key, ctx, id: &str, verdict, comments)`.

- [ ] **Step 1: failing test** in `flow.rs` tests: `a_failed_post_keeps_my_review`. Set up a local-VCS review run at `MY_REVIEW` with a git worktree whose branch changes `a.txt`; insert an answered `review` row (`verdict: comment`, one comment on `a.txt` line 1); make `data/local/prs/calc/7.review.jsonl` a directory so posting fails. Step → `Escalated`, row still `answered`. Remove the directory, put state back to `MY_REVIEW`, step → `REVIEW_WATCH`, row `closed`, the jsonl has exactly one line. Second case: answer the `pr_review` card `post` while posting fails → a `review` row exists and is still `answered` after the failed step.
- [ ] **Step 2:** `cargo test -p dat a_failed_post_keeps_my_review` → FAIL (row closed).
- [ ] **Step 3: implement.**
  - `flow.rs`: add `pending_reviews` (the current SELECT without the UPDATE) and `finish_review` (`BEGIN IMMEDIATE`-style `self.db` closure doing both UPDATEs). Keep `take_reviews` for the issue track, written as `pending_reviews` + closing every row.
  - `review.rs` `my_review`: on card answer `post`/`skip`, call `submit_drafts` (inserts `{key}-review-card-{now}` row with `verdict` = `comment`/`skip` and the drafts as `comments`, and saves ctx with `inbox = None`, both in one transaction), then fall through to `pending_reviews`.
  - `post_reviews(key, ctx, Vec<(String, Value)>)`: per row, post or skip, then `finish_review(key, ctx, &id)` and write the `review` event; stop at `Done`.
  - `post_review`: before `set_review`, skip if `r.verdict_set == Some(id)`; after it, set `verdict_set = Some(id)` and `save_ctx`.
  - `review_watch`: use `pending_reviews`.
- [ ] **Step 4:** the new test and `closed_prs_finish_resumed_reviews_without_jobs_or_posts`, `local_review_waits_for_my_verdict_before_the_pr` pass; full `cargo test -p dat`.
- [ ] **Step 5: commit** `fix(review): keep a submitted review until its posting outcome is saved`.

### Task 2: Posting is bound to the reviewed head (§7.1, VCS layer)

**Files:**
- Modify: `crates/dat/src/hosted_vcs.rs` (`post_comment`, `set_review`, tests)
- Modify: `crates/dat/src/vcs.rs` (`post_comment`, `set_review`)

**Interfaces:**
- Produces: `Vcs::post_comment(&self, repo, name, id, head: &str, file, line, text)`, `Vcs::set_review(&self, repo, name, id, head: &str, verdict)`; same on `Hosted`.

- [ ] **Step 1: failing tests**: update `github_create_review_comments_and_ci_use_native_endpoints` (no `raw_pr` before the comment; comment and review carry `"commit_id":"h1"` passed in, not the PR's `abc`); update `gitlab_nested_project_uses_iid_and_diff_positions` (two versions, picks the one whose `head_commit_sha` is the passed head; approve sends `"sha":"<head>"` with no `raw_pr`); new `gitlab_refuses_a_head_without_a_diff_version`.
- [ ] **Step 2:** `cargo test -p dat hosted_vcs` → FAIL (signature).
- [ ] **Step 3: implement.** GitHub: `commit_id = head` for comments and reviews. GitLab: `versions.iter().find(|v| v["head_commit_sha"] == head)` else `bail!("the MR has no diff version for the reviewed head {head}: it has moved")`; approve with `{"sha": head}` (GitLab refuses a moved MR). Local: write `"head"` into each jsonl record and `my_review_head` beside `my_review`. Bitbucket: doc comment on `Vcs::post_comment` — no revision binding; the caller's pre-check is the only guard.
- [ ] **Step 4:** tests pass (callers in `review.rs` pass `&r.head`).
- [ ] **Step 5: commit** `fix(vcs): bind review comments and verdicts to the reviewed head`.

### Task 3: Refuse stale submissions, keep their drafts (§7.1, flow)

**Files:**
- Modify: `crates/api/src/db.rs` (`submit_review` + its test)
- Modify: `crates/dat/src/review.rs` (`Review.carried`, `post_review`, `draft_ready`)
- Modify: `crates/dat/src/flow.rs` (tests)
- Modify: `app/src/ReviewView.tsx` (`fromDrafts`)

**Interfaces:**
- Consumes: Task 1's `post_reviews`/`finish_review`, Task 2's `head` parameter.
- Produces: submission JSON gains `"head"` (pass head at submit time, or null); `Review.carried: Vec<Value>` (`{file, line, text, from}`); findings with `"source": "carried"`; event `review_stale {reviewed, now, kept, verdict}`.

- [ ] **Step 1: failing tests.** `dat-api`: `a_review_needs_a_known_verdict` expects `"head": null`, plus a review ctx with `review.head = "h1"` stamping `"head": "h1"`. `dat` flow test `a_moved_pr_refuses_the_post_and_keeps_my_comments`: worktree at h1, repo `source` set to a repo whose branch is at h2 (so local `pr_info.head` = h2); submission stamped h1 → state `REVIEW_CONTEXT`, no jsonl, row closed, `review_stale` event, `ctx.review.carried` holds the comment. Then call `draft_ready` → carried comment is a finding with `source: carried` and `carried` empty.
- [ ] **Step 2:** run → FAIL.
- [ ] **Step 3: implement.**
  - `submit_review`: `SELECT json_extract(ctx, '$.review.head') FROM issues WHERE key=?1` (optional) into `answer["head"]`.
  - `submit_drafts` (Task 1) stamps `r.head`.
  - `post_review`, after `review_closed`: `stale = sub_head != r.head || (!live.is_empty() && !r.head.starts_with(live))` where `sub_head = review["head"].as_str().unwrap_or(&r.head)`. Non-`skip` stale: push non-empty comments to `r.carried` with `from`, write `review_stale`, set note; next state is `ReviewContext` when live moved, else `draft_ready` (close the open card first). Nothing is posted.
  - `draft_ready`: drain `carried` into `findings` as `{id: "carried-N", file, line, comment, severity: "nit", source: "carried", carried_from, anchor}` with anchors from `new_side_lines(git::diff(wt, merge_base))`; summary says how many were carried. Card `post` maps `source: carried` to `"me"` (no team prefix).
  - `ReviewView.tsx`: `source: f.source === "carried" ? undefined : "team"`.
- [ ] **Step 4:** `cargo test -p dat -p dat-api`; `cd app && npx tsc --noEmit`.
- [ ] **Step 5: commit** `fix(review): refuse posting to a PR that moved; carry my comments into the next pass`.
