# Reviewing agent-written code

Decision: [ADR 0018](../adr/0018-human-reviews-intent-tests-must-read.md). Applies to the
`local_review` check (and `remote_review` when the member opens the PR in dat).

## Responsibility
Make the member's review of an agent's change possible in minutes without reading every line.
The member reviews **intent, tests and the risky hunks**; machines check the rest and attach
evidence. Nothing here replaces a gate: a change that fails a gate never reaches review.

## What the member reviews, in order
| Step | Content | Why |
|---|---|---|
| 1. Intent | Approved plan or spec, plus the agent's one-paragraph summary of what it did | Checks the right thing was built |
| 2. Trace | Acceptance criterion → test → code hunks, with gaps flagged | Shows coverage and unexplained code at a glance |
| 3. Tests | New and changed tests, red → green evidence | Tests say what the code must do, in far fewer lines |
| 4. Must-read hunks | Hunks in the `must-read` tier, each with its reason | Where an error is expensive or hidden |
| 5. Findings | Verified AI review findings only | A few trusted findings, not forty to sort |
| 6. Evidence | Gate output, mutation score, screenshots, sample requests | Proof it works, without re-running it in your head |

Approving requires every `must-read` hunk to have been opened (the approve request lists the
hunk ids opened; serve refuses an approval that misses one). Everything else is one click away.

**Someone else's PR** (review track): tiers are computed from the pinned pass (merge base → head,
in the source checkout on this machine) and shown as a view, not a gate. The review page has two
tabs, remembered per machine: **Guided** and **Full diff** (the classic diff in git order, no pack).
No trace (such PRs have no chunks); CI status and ADR 0037 checks stand in for evidence.

**Guided** ([ADR 0039](../adr/0039-guided-review-steps-function-snippets.md)), for PR reviews and
own runs with tiers: steps Intent · Trace · Tests · Must-read n/m · Skim · Findings · Evidence,
one on screen at a time. The diff is cut into **function snippets** (`file › definition`, hunks
split by enclosing definition) ordered by tier, then reason severity, with a file's snippets kept
together. Safe changes (the `skip` rules below) and parts already covered by a submitted review
(fingerprints in `ctx.reviewed`) are filtered out, listed folded under Intent with their reason.
Showing a snippet opens its hunks; Approve reads "Approve (n must-read unopened)" (PRs: confirm;
own runs: gate). Tiers and the app's diff use the same base, `-U5` and `-M`
(`git::REVIEW_DIFF_ARGS`), so hunk ids match.

## Risk tiers
Computed by **rules in code**, not by a model, when the run enters `local_review`. Each hunk gets
exactly one tier and the rule that put it there.

| Tier | Rule (any match) |
|---|---|
| `must-read` | Auth, secrets, crypto or permission code (repo-defined `sensitive_paths` + built-in patterns) · files gates execute: `package.json` scripts, test/CI config, Dockerfiles, compose files (threat model #12) · DB migrations · public API or schema files · new or upgraded dependencies · deleted tests, removed or weakened asserts, skipped tests · changes to the repo's `.claude/`, hooks or agent config · new lint suppressions (`#[allow]`, `eslint-disable`, `@ts-ignore`, `# noqa`, …) and lint/format config edits (ADR 0024) · guardrail baseline files (ADR 0036) · structure signals: a file crossing `structure.max_file_lines`, a new type escape, nesting over `structure.max_nesting` (ADR 0035) · any hunk not linked by the trace |
| `skim` | A lockfile change alone (its manifest stays `must-read`; user, 2026-12-07) · ordinary logic covered by a test that fails without it (see mutation evidence) |
| `skip` | Mechanical change checked by code (ADR 0039 §1): whitespace only (per line, never in indentation-sensitive files), comments only (no directives), imports reordered (same set), docs (`docs/**/*.md`, README, CHANGELOG, LICENSE; minus `review.doc_exclude`), generated (marker already in the base version, or `review.generated` globs), pure rename (both paths checked), a whole definition moved unchanged; later passes also skip parts already reviewed. Not yet: formatter re-runs, compiler-confirmed dead code |

Rules start strict: only tool-verified changes reach `skip`. A repo can move paths into
`must-read` freely; moving anything **out of** `must-read` is a team-profile change (check floor,
[workflows.md](workflows.md#packages)), never a package setting.

## Trace
Built by a `tracer` role plus code checks:
- Each acceptance criterion maps to one or more tests (by the test author's output schema).
- Each test maps to the hunks that make it pass: hunks touched by the commits that turned it green,
  confirmed by coverage of the test run on the changed lines.
- **Gaps:** a criterion without a test, a test without a criterion, a hunk without a test. Hunks
  without a test go to `must-read` with reason "not explained by any test".

Built so far: code checks only, no `tracer` role and no coverage. Each chunk's commits are
recorded; a hunk belongs to the chunks whose commits wrote its added lines (`git blame`; a hunk
that only deletes, to the commits touching its file). A chunk's criteria map to all its test
hunks. Runs without chunks show "trace: not available".

## Findings
Reviewer roles with fresh context (as the review track already does), stricter rules for the
member's own runs:
- A finding must cite `file:line` and give a concrete failing input or scenario.
- Exception, `structure_reviewer` (ADR 0035): cites `file:line` and gives the simpler shape and
  what it deletes; the verifier checks that claim. At most 3 kept per round; a fix reaching
  outside the diff becomes a nit.
- A verifier job confirms each finding against the code; unconfirmed findings are hidden (one
  click to see them, counted in the header).
- Nits are shown collapsed in one group; they ride along with a blocker/major fix round or go to
  the repo's nit backlog ([workflows.md](workflows.md#findings-and-nits)).
- Findings the member dismisses are recorded (`finding_dismissed` event), so the eval set can
  measure false-positive rates per reviewer role.

## Evidence pack
Attached to the review item, generated in the run's runtime:
- Gate results with logs.
- Red → green: each new test's failing output before implementation and passing after.
- **Mutation testing on changed lines only** (tool per language, e.g. `cargo-mutants`, Stryker,
  `mutmut`), time-bounded 10 min (unfinished mutants shown as not finished); survivors listed next to their hunk and those
  hunks move from `skim` to `must-read`.
- UI changes: before/after screenshots from the `box` runtime, named by the repo's **feature map**
  ([knowledge.md](knowledge.md#feature-map)); a short recording when the change is an interaction, not a static view.
- API changes: a sample request and response against the box.

Missing evidence is shown as missing, never silently left out.

## Trust per package and repo
Tracked from events: how often local review requested changes, how often problems escaped
(later CI failures, reverts, remote review "changes requested"), and the eval-set pass rate (Q0).
With a good record a member may opt in (off by default, M8) to sample `skim` hunks instead of
showing all of them.
`must-read` is never sampled or reduced by trust.

## Explain a hunk
Every hunk has "explain": a chat preloaded with the run's spec, plan, the job transcript that
wrote the hunk, and the hunk itself. Read-only, like all chat runtimes.

## Data
- Review pack (tiers, trace, findings, evidence index) stored as `data/runs/<run>/review.json`,
  versioned per review round; evidence files beside it.
- Approval is a request `answer {item, action: approve, opened: [hunk ids]}`; serve checks it
  against the pack (single writer).
- Events: `review_pack_built`, `finding_verified`, `finding_dismissed`, `hunk_opened` (from the
  approval's list, not per click).

## Port from `main`
`review.rs` (fresh reviewer rounds, per-finding verification), `ReviewView.tsx`, `Findings.tsx`,
`diff.ts`, `highlight.ts`, `findings.nit_batch_threshold` in profiles.

## Open questions
- Optional `tests_approve` check right after the first chunk's tests are written (catches wrong
  tests before implementation, costs one more stop). Not planned; revisit with eval data.
- Coverage tooling per language for the trace; start with the repo's existing coverage command.
