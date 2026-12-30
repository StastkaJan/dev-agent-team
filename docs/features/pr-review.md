# PR review

[← Features](README.md)

## What it does

- Lists open PRs where you are a requested reviewer, across all repos.
- Multi-lens independent reviewers, verifier per finding, gap hunter for missed files, bounded rounds.
- Drafted inline comments you edit, then Approve / Request changes / Comment only / Skip.
- Nothing is posted until you submit. Posting is recorded per comment (no double posts).
- Runs the repo's checks once per pass, in containers. For a repo with `setup_host`, which would run the PR's install scripts on your machine, the checks run only after you allow it with `commands.setup_host_in_reviews: true`.
- Incremental pass on new commits; optional auto-start (`review.auto`).

## Flow charts

### PR review lifecycle

```mermaid
flowchart TD
  S[Review with team / dat review / review.auto] --> CTX[REVIEW_CONTEXT<br/>worktree at PR head, merge base, ticket, CI status]
  CTX --> R1[Round 1: code_reviewer per lens<br/>correctness, blast radius, ticket fit, simplicity, security]
  R1 --> VF[verifier per candidate<br/>dedupe, duplicate_of, nit cap]
  VF --> Q{stop rule met?<br/>min 2 rounds, no new blocker/major,<br/>all files opened}
  Q -- no, under max 4 --> GH[gap_hunter on unopened files + known/rejected] --> VF
  Q -- cap reached --> FL[flag: PR probably needs rework]
  Q -- yes --> MY
  FL --> MY[MY_REVIEW: drafts in inbox]
  MY --> ED[you edit, delete, add inline comments]
  ED --> DEC{decision}
  DEC -- Approve / Request changes / Comment --> POST[post inline comments, one by one]
  DEC -- Skip --> WATCH
  POST --> WATCH[REVIEW_WATCH]
  WATCH -- new commits --> CTX
  WATCH -- merged / declined --> DONE
```
