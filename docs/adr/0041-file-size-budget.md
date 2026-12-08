# 0041. Source files have a line budget, held by a ratchet

- Status: accepted
- Accepted 2026-12-08 by Jan Šťástka (directly)
- Date: 2026-12-08
- Deciders: Jan Šťástka (agent-drafted)
- Builds on: [0024](0024-corrections-become-checks.md), [0036](0036-guardrails-baseline-then-ratchet.md)

## Context
`crates/dat/src/flow.rs` has 11,787 lines (about 5,600 code, 6,100 inline tests); 35 tracked source
files are over 1,000 lines. Every agent that touches one reads tens of thousands of tokens it doesn't
need, and the next change lands in the same file because that is where the pattern lives (ADR 0024).
ADR 0035 already flags a file crossing `structure.max_file_lines` (default 1000) in the repos dat
works on, as a review signal, and rejects a hard gate there because member repos have long files for
good reasons dat can't see. This ADR is about the dat repo itself, where we own every file.

## Decision drivers
- Context cost: an agent should be able to read the module it changes, whole, cheaply.
- Q3 control: a check, not a prose rule (ADR 0024).
- Reviewable changes: splitting 35 files is not one PR (ADR 0036).

## Considered options
1. **Budget + ratchet in `scripts/check`:** no tracked source file over 1,000 lines; today's
   over-budget files are listed in a baseline with their current count, which may only go down.
2. ESLint `max-lines` for `app/` and clippy `too_many_lines` for Rust: two configs, and clippy is a
   report here, not a gate; neither counts a file.
3. A line in `AGENTS.md` only.

## Decision
Option 1.
- **Scope:** files tracked by git with extension `rs`, `ts`, `tsx`, `mts`, `js`, `jsx`, `mjs`,
  `cjs`, `py`, `sh`, `css`. Markdown is out: docs already follow one topic per file. All
  lines count, inline tests included: moving tests out is the cheapest first split and keeps them
  out of the code an agent reads.
- **Budget:** 1,000 lines, the same number as ADR 0035's default (`scripts/file_lines.py`,
  `LIMIT`).
- **Baseline:** `checks/baseline/file-lines.txt`, one `<lines> <path>` per over-budget file. The
  check fails when a listed file grows past its entry, when an entry is higher than the file or the
  file is gone or under budget (run `scripts/file_lines.py --ratchet` to lower it), and when,
  against the base ref, an entry is raised or the baseline total grows. A split may move lines to
  new baselined paths (`flow.rs` to `flow/mod.rs` + `flow/tests.rs`) if the total doesn't grow.
  The base ref is `FILE_LINES_BASE`: CI sets the PR base branch or the previous push
  (`fetch-depth: 0`); locally `origin/main`. A missing ref fails the check, it never skips.
- **Review:** the baseline is a file gates execute, so it is `must-read` (ADR 0036, 0018); a split
  into `misc`-style modules or a sibling `foo_more.rs` is a structure finding (ADR 0035).
- **Splitting shape** (judgment, so in `AGENTS.md`): a big `foo.rs` becomes `foo/mod.rs` with the
  public API and submodules by reason to change (one per state, protocol, or concern), tests in
  `foo/tests.rs` (`#[cfg(test)] mod tests;`) or split next to what they test. No `part1.rs`,
  `misc.rs`, `helpers.rs`. A split is a refactor commit of its own, tests green before and after.
- **Touching a baselined file:** a feature that needs to add lines to it splits first (refactor
  commit), then adds the change to the smaller module.
- **Cleanup:** one file per PR, largest first, starting with `flow.rs` tests.

Option 2 adds two tools for one number and never gates Rust. Option 3 is what produced `flow.rs`.

## Consequences
- Good: no file grows; new files stay under 1,000 lines; the baseline shows the debt in one place.
- Bad: a feature touching a baselined file now carries a split first; the baseline must be lowered
  by hand (`--ratchet`) when a file shrinks.
- Not covered: function length, nesting (ADR 0035 signals cover member repos) and very long lines
  (a byte budget if line-joining shows up; rustfmt is off on existing crates).
- Revisit when: the baseline stops shrinking, or splits produce `mod.rs` files that only re-export.

## Confirmation
- `scripts/file_lines.py --selftest`: a new file over budget fails; a baselined file growing fails;
  a stale entry fails; a file at its entry passes; a raised entry or a grown total fails; a split
  into baselined parts that keeps the total passes. A missing base ref exits non-zero.
- `scripts/check` runs the check; CI runs `scripts/check`.
