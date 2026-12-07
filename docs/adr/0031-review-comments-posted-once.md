# 0031. A review comment is posted once; open ones stay on their thread

- Status: accepted (2026-12-04)
- Date: 2026-12-02
- Deciders: Jan Šťástka (agent-drafted)

## Context
On a re-review (new commits after my last review), the review track drafts comments that are
already on the PR. Seen on `sales-agent-pr186` (2026-12-02, main `ba13e6d`): 4 of 6 drafted
comments restated comments posted in the previous review that the author had not addressed yet.
The member had to find and delete them by hand.

How main produces them:
- `prompts/code_reviewer.md:21`: "`previous`: a comment that is still not addressed gets reported
  again." Reviewers emit it as a new finding ("Not yet addressed. …").
- `review.rs` `verify_round`: the verifier's `known` list is this pass's kept findings only.
  `previous` (my posted comments, `review.rs:537`) is never in it, so `duplicate_of` cannot point
  at a posted comment, and `same_claim` only compares against this pass's findings and rejects.
- `previous` keeps only `{file, line, text}`, no PR comment or thread id, so nothing can reply to
  or check the existing thread.

## Decision drivers
- The PR author already sees the open comment; a second copy is noise and splits the discussion.
- The member still needs to know which earlier comments are not addressed.
- Dedup must not depend only on a model remembering an instruction (ADR 0024: corrections become
  checks).

## Considered options
1. Previous comments are not findings. Reviewers report each one's status separately; the
   verifier's `known` includes them; a code check drops any draft comment that duplicates one.
2. Prompt-only: tell reviewers not to repeat `previous`.
3. Keep re-reporting; collapse repeats in the UI.

## Decision
Option 1. Option 2 is the instruction that already fails today (the prompt asks for the opposite,
and a reworded claim slips past any wording rule). Option 3 still posts the copy if the member
does not notice.

1. **Posted comments keep their identity.** `previous` stores `{id, thread_id, file, line, text}`
   from the VCS response when posting (`post_review`), ids `p1…pN`.
2. **Status, not findings.** `code_reviewer` and `gap_hunter` get `previous` and return
   `previous_status: [{id, status: addressed | open | outdated, note}]` in the payload. They never
   put an earlier comment's point into `findings`. Prompt line `code_reviewer.md:21` is replaced.
3. **Verifier sees them.** `known` = kept findings + `previous` (as `p…` ids). A candidate that makes
   the same point gets `duplicate_of: "p…"` and goes to `rejected` with reason
   "already posted as p…, still open"; the matching `previous_status` becomes `open` if it was not.
4. **Check before posting.** `same_claim` also runs against `previous`; `post_review` refuses
   (drops, logs `comment_deduped` event) a draft whose `file` and line ±3 match an open previous
   comment unless the member wrote or edited that comment in `my_review`. Member edits always win.
5. **MyReview shows them.** A "Still open from last review (N)" group lists `open` previous
   comments with the reviewer's note. Per item the member may: leave (default, nothing posted),
   reply on the existing thread ("Still not addressed: …"), or resolve. A reply never creates a new
   top-level comment.
6. **Summary** counts new findings only and states "N earlier comments still open".

## Consequences
- Re-reviews post only new points; unaddressed ones are visible to the member without a copy on the PR.
- Needs the VCS port to return comment/thread ids on post and to reply on a thread (Bitbucket,
  GitLab, GitHub all support it; local VC stores replies).
- Eval: add one re-review case (an unaddressed comment, one new bug) to the baseline set (ADR 0027).
  Pass = the draft contains the new bug and zero comments duplicating `previous`.
- Old runs: a `previous` entry without `id` is matched by `file` and line ±3 only (step 4).

## Affects
- [workflows.md](../parts/workflows.md#review-track): `Loop` and `MyReview` rows.
- Port notes: `review.rs` (`verify_round`, `post_review`, `same_claim`), `prompts/code_reviewer.md`,
  `prompts/gap_hunter.md`, `prompts/verifier.md`, `vcs.rs` / `hosted_vcs.rs` (ids, thread reply).
