# 0039. Guided review: safe changes filtered out, function snippets, step by step

- Status: accepted (2026-12-07, Jan Šťástka in chat, with the goldfish review fixes)
- Date: 2026-12-07
- Deciders: Jan Šťástka (agent-drafted)
- Amends: [0018](0018-human-reviews-intent-tests-must-read.md) (what `skip` may rely on)

## Context
ADR 0018 says the member reads intent, tests and `must-read` hunks and machines handle the rest.
The UI mockup (`docs/ui-mockups/index.html`, section `#review`) shows the flow: a step bar
(Intent · Trace · Tests · Must-read n/m · Findings · Evidence), a must-read table, one focused
snippet at a time, findings and evidence cards, then the verdict.

The first Guided tab (refactor `4d634a1`, `56644ae`) is the full diff re-sorted by tier. Causes:
- Nothing is filtered: `tiers::classify` sends every hunk no rule matches to `skim`; `skip` is
  only "whitespace only". The tool-verified `skip` rules in `docs/parts/review.md` were never built.
- The unit is a git hunk in git's file order: often half a function, or two functions glued.
- Tier hunks don't match the UI's hunks: tiers come from `git diff` with 3 context lines
  (`git.rs` `diff_refs`/`diff`), the UI diff uses `-U5` (`crates/api/src/review.rs` `diff_of`,
  `branch_diff`), so `new_start` differs and the UI lookup misses. Own runs after a push also
  diff from different bases (UI: `pushed_sha`, tiers: `base_sha`).
- A second pass of the same PR shows everything again, including code already reviewed.

## Decision drivers
- Member time: the safe part and the already-reviewed part should not be on screen by default.
- No model decides what is safe; every filter rule is code with a stated reason.
- A filter may only hide a change whose behaviour can't differ; when unsure, show it.
- Read code as it runs: one function at a time, most risky first.
- One view for both review kinds: someone else's PR (tiers are a view, Approve warns) and the
  member's own run (`local_review`, tiers gate Approve).

## Decision

### 0. One diff for tiers and UI
Tiers are computed on exactly the diff the UI shows: same refs, same base (own runs:
`pushed_sha` else `base_sha`, as `since()` in `crates/api/src/review.rs`), `-U5`, `-M` (rename
detection on). Hunk ids `file:new_start` then match one to one.

### 1. Safe filter
A hunk is `skip` when no `must-read` rule matched and one rule below holds; the reason is shown.

| Rule | Check (all must hold) |
|---|---|
| Whitespace only | same number of added and removed lines; each pair equal after trimming leading and trailing whitespace; never for indentation-sensitive files (`.py`, `.yml`/`.yaml`, `Makefile`, `.haml`, `.pug`) |
| Moved code | the removed lines of one hunk equal the added lines of another hunk of the diff (trimmed per line), at least 3 lines that are not only brackets/punctuation; every changed line of both hunks is part of the moved block; the block starts with a definition line (`fn`, `function`, `def`, `class`, …, see §2) and its brackets balance, so it is a whole definition, not a fragment placed into new control flow. Both ends: "moved from/to `file:line`" |
| Imports reordered | every changed line is an import (Rust `use`, TS/JS `import … from`, PHP `use`, Python `import`/`from … import`; Go not yet: its import block lines look like any string) and the multiset of trimmed import lines is the same before and after. Side-effect imports (`import './x'`, `require(`), `mod x;` and any added or removed import do not qualify |
| Comments only | language known (§2 list); every changed line is a whole-line `//` or `#` comment (not `#[`/`#!` in Rust), or inside a `/* … */` block whose both edges are unchanged context; no changed line contains a directive: `//go:build`, `// +build`, `@jsx`, `@ts-`, `eslint`, `prettier-ignore`, `# type:`, `noqa`, `pragma`, `#region`, doc-test fences (```` ``` ````) |
| Docs | `*.md`/`*.rst`/`*.adoc` under `docs/`, or a `README*`/`CHANGELOG*`/`LICENSE*` file; never agent config (`must-read` wins) and never repo-configured `review.doc_exclude` paths (e.g. prompt files) |
| Generated | the file's **base** version already starts with a `@generated` or `DO NOT EDIT` marker in its first 5 lines (a marker added by the change does not count), or the path matches the repo's `review.generated` globs. No built-in `dist/`/`build/` guess |
| Pure rename | git reports `similarity index 100%`; listed as one file-level entry "renamed from `old`". The path rules and `is_test` run on **both** paths: a rename into `.github/`, out of a test name, or into a sensitive path is `must-read` |

Snapshot files (`*.snap`, `__snapshots__/`) are test expectations: Tests step, never `skip`.

Everything else stays as today: rule hits `must-read`, ordinary logic `skim`. A lockfile hunk
whose only reason is "lockfile" is `skim` (its manifest stays `must-read`); a file without a known
language is one snippet `(whole file)`.

ADR 0018 said `skip` needs a tool to verify the change (formatter, AST diff, regenerate,
compiler). These rules are narrower syntactic checks instead; this ADR accepts that, with the
mitigations below. Formatter re-runs and compiler-confirmed dead code stay future work
(ADR 0037 checks). Each `skip` hunk records its rule, so escapes can be counted per rule.

### 2. Function snippets
Changed lines are assigned to their **enclosing definition** and grouped into snippets titled
`file › symbol` (e.g. `crates/api/src/usage.rs › usage_by_role`).
- Enclosing definition of a changed line: nearest line above it (in the new text; old text for
  removed lines) with smaller indentation that matches the language's definition pattern. A
  changed definition line is its own definition.
  - Rust: `^\s*(pub(\(.*\))?\s+)?(async\s+)?(unsafe\s+)?(fn|impl|struct|enum|trait|mod|macro_rules!)\b`
  - TS/JS/Vue: `function` declarations, `class`, class methods (`name(…) {` at class indent,
    with optional `async`/`static`/`get`/`set`/access modifiers), `const|let name = (…) =>` and
    `= function`, object methods inside `export default {` (Vue options API)
  - PHP: `function`, `class`, `interface`, `trait`; Python: `def`, `class`; Go: `func`, `type`
  - Others: git's hunk-header context text, else `file (top level)`.
- A hunk that spans two definitions is **split**: each part goes to its definition's snippet.
  The hunk id counts as opened when all its parts were shown.
- A snippet shows its parts in line order with a `⋯ n lines` marker between parts, and always
  starts with the definition's own line (from the hunk's context if present, else shown as the
  snippet title only).
- A snippet's tier is its highest part's tier; its reasons are the union.

**Order** (never alphabetical by file first):
1. tier: `must-read`, `skim`;
2. highest reason severity: (a) auth/secrets/sensitive path, (b) files gates execute,
   dependencies, agent config, (c) migration, public API/schema, (d) weakened or skipped tests,
   (e) lint suppression or lint config, guardrail baseline, (f) structure signals;
3. snippets of one file stay together, in line order; files ordered by their best snippet.

### 3. Steps
Guided is a stepper: one step on screen at a time, Back/Next, step bar with state (✓ done,
current, `n/m`). A step without data is greyed with why ("no trace for someone else's PR"), not
hidden.

1. **Intent.** PR title, description and linked ticket (or the run's ticket and plan). Summary:
   snippets to read, and what was filtered, by reason ("14 hunks hidden: 6 imports reordered,
   5 moved, 3 generated; 9 already reviewed"). The filtered list is folded here; each entry opens
   read-only.
2. **Trace.** Own runs only (ADR 0018 trace panel as is). PRs: greyed.
3. **Tests.** Snippets from test files and snapshots, `must-read` ones first (deleted test,
   weakened asserts, skipped test).
4. **Must-read n/m.** The mockup's table (○/✓, `file › symbol`, reasons), then one snippet at a
   time with Prev/Next; showing a snippet marks its hunks opened. `n/m` counts every `must-read`
   hunk, test ones included (opened in step 3 counts). Inline comments work as in Full diff.
5. **Skim.** Remaining non-test `skim` snippets, one at a time; never blocks.
6. **Findings.** The reviewers' kept findings (the drafted comments) by severity, blockers
   first; nits folded; "n rejected by the verifier" one click away (from `review.rejected`).
   Each links to its snippet.
7. **Evidence.** PRs: CI status and ADR 0037 checks. Own runs: gates; red→green and mutation
   testing show as "not available" (they aren't built).

A step with nothing in it (no trace, tests, must-read, skim, findings or evidence) shows ✓ and
can't be opened; Back/Next skip it. Intent renders the description as Markdown; each finding
shows the diff lines around it (±4), commentable.

The verdict bar (comment count, Request changes, Approve) stays under every step. Approve reads
"Approve (3 must-read unopened)" while some are: PR reviews confirm on click, own runs keep the
ADR 0018 gate. Full diff tab stays as the escape hatch, with everything.

### 4. Already reviewed code is omitted in later passes
Each hunk part gets a **fingerprint**: hash of its file path and its trimmed removed and added
lines (no line numbers, no context), so it survives rebases and moves within the file.
- When the member submits a review on a PR pass (`last_reviewed` is set, `review.rs`), the
  fingerprints of that pass's hunks are added to `review.reviewed` (kept across passes).
- On an own run, approving or requesting changes at `local_review` adds them to
  `ctx.reviewed` likewise.
- A later pass: a part whose fingerprint is in the set is filtered with reason "reviewed in an
  earlier pass" and counts as opened. A part that changed in any way gets a new fingerprint and
  shows again.
- `must-read` parts are omitted too once reviewed unchanged: the member already opened them.

## Considered options
1. Above.
2. Keep the hunk list, only improve tiers: still a re-sorted diff.
3. Model-written walkthrough: breaks "no model decides what is safe"; a per-snippet **Explain**
   button may come later on top of this.
4. Already-reviewed by commit range (`since…head`, as `review.since` does today): lost on every
   rebase or force-push; fingerprints are not.

## Consequences
- Good: a typical PR shows its risky functions first and hides the mechanical and already-seen
  bulk; the mockup's flow is real for both review kinds; tiers finally match the UI's hunks.
- Bad: a wrong skip rule hides a real change; the regex symbol finder misnames some
  definitions; an identical edit at a new place in the same file is taken as reviewed.
- Mitigation: rules are narrow and say why; filtered entries stay one click away with their
  reason; Full diff shows everything; escapes are counted per skip rule.
- Revisit when: members often open the filtered list (filter too eager), most snippets are
  "top level" (consider tree-sitter), or an escape is traced to a skip rule.

## Confirmation
Rust unit tests in `tiers.rs`: each skip rule hits on a minimal diff and does not hit for its
listed counter-examples (Python re-indent, `"a b"`→`"ab"`, block moved into a loop, side-effect
import, `*/` removed, marker added by the change, rename out of a test name); a `must-read` rule
beats every skip rule; a hunk across two functions splits; order follows §2. Fingerprints: a
rebased unchanged hunk is "reviewed", a one-character change is not. UI: screenshot of each step
on a mocked PR review (`dat-ui-screenshot`).

## Implementation notes
- `tiers.rs`: `classify` takes old and new file text (`FileFacts.old_text`); `Hunk` gains
  `symbol`, `parts` (`{symbol, new_start, new_end, old_start, old_end, fp}`), `rule` for skip;
  renames become file-level hunks with `new_start: 0`. Serde defaults keep old stored tiers loadable.
- `compute_tiers` (`flow.rs`) and the API diff share one context size constant and base choice.
- `backfill_tiers` (`review.rs`): recompute when tiers are empty **or** a hunk lacks `parts`;
  called for PR reviews (`my_review`, `review_watch`). Own runs compute tiers on entering
  `local_review`; an older run without `parts` shows one snippet per hunk.
- Guided steps show only when tiers exist and the run has one repo; otherwise the diff and the
  must-read list as before.
- API `Review` gains `pr_title`, `ticket` (`{key, title, url}`), `rejected`.
- UI: grouping and ordering are a pure TS function over `tiers` + parsed diff (unit-tested);
  Guided becomes a `GuidedReview` component; Full diff keeps today's code path.
