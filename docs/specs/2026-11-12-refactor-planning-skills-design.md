# Refactor planning: grill-me in Chat, a target-shape gate in the flow

Status: accepted, 2026-11-12. Reviewed against `main` 7a65a17 by two fresh reviewers
(design, codebase fit); their findings are folded in below.

## 1. Goal

Big refactors go wrong when an agent picks the direction. The human settles the
direction first, then dat does the work, and the flow checks that the first step
happened.

- **Plan with a human (Chat):** `/grill-me` interviews the user round by round until the
  plan is sharp, then prints issue drafts that carry the decisions.
- **Execute unattended (Flow):** an issue labelled `refactor` must state its target
  shape before work starts. The manager follows it and plans behaviour-preserving chunks.

**Not in scope:** agents grilling themselves (a grilling needs a live human), a new
package or engine, Rust changes to the flow, and wayfinder (§5).

## 2. Constraints from the code

- **Chat is read-only and stateless.** Every mount is `:ro`, the tools are
  `Read,Grep,Glob,Bash,Agent,Skill` (`crates/dat/src/chat.rs:223,258`), and each message is
  a fresh `claude -p --no-session-persistence` run. Later turns see the history only as
  "Conversation so far" text (`chat.rs:182`). A skill therefore has to be reloadable by
  the model on every message, so `disable-model-invocation` must stay off, and its output
  must be text the user pastes.
- **Agents see the issue only.** The refiner and manager get `issue` (summary,
  description, labels, comments) and `answers` (`flow.rs:1171` `issue_json`). They cannot
  open linked issues, so the decisions must be copied into the issue itself.
- **Jira strips markdown.** `adf_text` (`tracker.rs:288`) turns a heading into its plain
  text. The gate must not depend on a literal `## Decisions`.
- **Re-triage.** A NeedsInfo issue goes back to Triage on an Inbox answer (into
  `answers`, `flow.rs:1532`), or on a change to the summary, the description or dat's own
  comments (`tracker.rs:58` `content_hash`). A label-only change does not wake it.

## 3. Skills (Chat)

- `skills/grilling/SKILL.md`: upstream mattpocock/skills@5863806
  `skills/productivity/grilling`, text unchanged, with an MIT attribution comment. It is
  model-invocable.
- `skills/grill-me/SKILL.md`: calls `grilling`, and again on every message until the user
  confirms. It then ends with one fenced issue draft per piece of work: title, the label
  `refactor` (when behaviour must stay the same), Goal, Decisions (in full), Acceptance.

### 3.1 Keep the grilling context small (idea from mksglu/context-mode)

context-mode keeps raw tool output out of the model's context (scripts print only the
answer) and survives compaction with a small structured state block instead of the full
transcript. Chat has the same problem: every message replays the whole history as
"Conversation so far" (`chat.rs:186`), so a long grilling grows on every turn and each
fresh run has to re-derive what was settled. Two prompt rules in `grill-me` carry the idea
over without a plugin:

- **Decision ledger.** Every grilling reply ends with a `Settled so far` list: one line per
  decision, at most ~15 lines, replaced (not appended) each round. The next run reads the
  latest ledger as the state and the older turns only for wording. The issue draft's
  Decisions are built from the final ledger.
- **Explore without dumping.** When a question can be answered from the code, answer it
  with an `Agent` subagent or a `Bash` command that prints only the finding (file:line,
  counts), not whole files. The reply quotes the finding, so later turns don't re-run it.

## 4. Flow gate (prompts only)

- `prompts/refiner.md` and `packages/opus-light/triage.md` (opus-light's refiner,
  `packages.rs:152`): a `refactor` issue is ready only when the description or `answers`
  settle the target shape. A plain rename or move settles itself. Otherwise return
  `ready: false` with design questions, each with a recommended answer, and point to
  `/grill-me`. `refiner.md` now lists `answers` as an input.
- `prompts/manager.md`: lists `answers` as an input. For `refactor` issues, it follows the
  settled shape. Every tested chunk gets `refactor: true` and keeps `tests: true`. A
  behaviour change a Decision asks for goes in its own chunk with `refactor: false`.
  (`refactor: true` makes the flow require the guard tests to pass on the current code,
  `flow.rs:2513`.)

Packages created from opus-light before this change keep their own copy of
`triage.md`, so they do not get the gate.

Also fixed: `chat.rs` mounted every skill twice. The duplicate loop is removed, and the
test now asserts one mount per skill.

## 5. Future work

- **Wayfinder** (multi-session decision map). Chat cannot persist a map today. Add it
  once Chat has a save action for it (a `dat-map:` fenced block like `dat-skill:`) or
  tracker write access through a Jira MCP with `write: true`.
- A Rust check for the `refactor` label, if the prompt gate proves unreliable.
- The context-mode plugin itself (MCP server, SQLite FTS index, PreToolUse/PostToolUse
  hooks) in agent containers. Not now: it adds a dependency and a writable DB to
  hardened, read-only jobs. Revisit if job logs show refactor chunks spending most of
  their context on large reads or test output; the cheap first step is then a line in
  `prompts/implementer.md` ("find call sites with `rg -n`, don't read whole files").

## 6. Verification

- Done: `cargo test -p dat` passes for chat and packages. The other failures (stack,
  daemon, update engine) also fail on clean `main`.
- To do: `dat-sandbox-e2e` on the local tracker.
  - A `refactor` issue with no target shape must reach NeedsInfo.
  - A refactor issue with a Decisions section, and also a plain-rename refactor issue,
    must reach Planning with `refactor: true` chunks.
  - Repeat with the opus-light package.
- To do: a three-message `/grill-me` chat whose third reply still uses the ❓/➡️ round
  format and ends with a `Settled so far` ledger that replaces, not repeats, the
  earlier one.
