# 0032. From the software-factory research: preflight, one turn handoff, escape metrics

- Status: accepted (2026-12-04)
- Date: 2026-12-04
- Deciders: Jan Šťástka (agent-drafted from [the research report](../research/ai-software-factories-vs-dat.md))
- Amends: the E1 and E3 contents of [0027](0027-measured-fixes-first-extraction-on-fakes.md)
  and the "Later" table of the [roadmap](../roadmap.md). Nothing in 0027's order or Done targets
  changes.

## Context
A research pass (2026-12-04) compared dat with how frontier labs (Anthropic, OpenAI, Google,
Meta), their people and production teams (Stripe, Spotify, Uber, Airbnb, StrongDM) run coding
agents. Main result: dat's design already matches what they converged on (code-driven workflow,
sandbox per call, tests the implementer can't edit, fresh reviewer plus verifier, capped loops,
a human merges). Most "factory" mechanisms are already proposed here (0018, 0021, 0022, 0024,
0029, 0030) and correctly gated by 0027. The gaps are reliability and measurement, which 0027
already targets. Four items fit inside E1 and E3 at low cost; the rest go to "Later".

Facts on `main` (`ba13e6d`) that the items rest on:
- **Failures surface mid-run.** A wrong repo, a package that fails to parse, a missing image
  (`docker pull dat/agent-base failed`, 2 cards since the baseline) or a repo without gate
  commands escalate after jobs have run. `dat doctor` (`settings::doctor`) checks the machine,
  not a run. Baseline causes this covers: wrong repo 8, package or config 7, setup 3, plus the
  2 pull failures.
- **Only `lead` survives running out of turns.** `agent_job` (`flow.rs` ~1364) checkpoints a
  writing role's work and returns `OutOfTurns`; only the `lead` arm (`flow.rs` ~1717) turns that
  into one more planning round with "continue the remaining work". Everywhere else the error
  goes up to `step` and escalates (`review.rs` ~372, ~732). For read-only roles (`verifier`,
  `gap_hunter`) the transcript is kept (`data/jobs/<id>/stream.jsonl`) but nothing feeds it
  back. 3 of the 6 cards since the baseline are "ran out of turns". The finalize path
  (`flow.rs` ~1352) already reruns a job with its previous report as input; that is the pattern
  to reuse.
- **Nothing measures escapes.** ADR 0021's default-on condition ("escapes don't rise") and the
  Done targets have no number for work that merged and then needed a revert or a fix.
- **The base-branch test run keeps one bit.** `ctx.main.baseline_ok` (`flow.rs` ~2247) stores
  pass/fail of the Tests gate on the unmodified base; its output is not kept (`event_gate`
  records name and ok, ~2932). `test_author`'s red-first check reads the bit (~3414). The
  "red baseline" note to the manager exists for peer repos only (~2474, ~4621). A later red gate
  can't tell "already failing on base" from "the change broke it". Red check: 5 escalations.
- **No merge sha is stored.** The PR monitor sees `MERGED` (`vcs.rs`, `hosted_vcs.rs` ~598) but
  keeps no merge commit, and `pushed_sha` is overwritten on each push (~3695).

## Decision drivers
- 0027: act on measured causes first; new mechanisms wait for a baseline.
- Labs agree on two cheap habits: fail before spending tokens (Factory Agent Readiness, Stripe
  warm devboxes, Jules environment setup), and continue long work from state on disk, not from
  the transcript (Anthropic's progress file, OpenAI ExecPlans and `/goal`, Huntley's loop).
- Google's migration paper: base-branch test failures blocked good changes, and the share of an
  agent's diff that survives to merge is the metric they track.
- A harness part should earn its place by measurement (Anthropic harness design), so each item
  carries its exit check.

## Considered options
1. Fold the four items into E1/E3 of 0027; put the rest in "Later" with entry conditions.
2. A new step E5 after E4 for all research items.
3. Record the research only; change no step.

## Decision
Option 1. Option 2 delays items that act on the largest causes until after the structural step.
Option 3 leaves "escapes don't rise" unmeasurable, which blocks 0021 and 0022 anyway.

1. **Run preflight (E3, first candidate widened).** One code check, no model, run (a) after
   triage has chosen the repo and before `ensure_worktree`, and (b) in `waiting_for_me` when an
   answer resumes an `ESCALATED` run, except when the run goes back to `TRIAGE` (repo not known
   yet). Checks, each reusing what exists:
   - the repo is in the profile and its checkout resolves (the same lookup `ensure_worktree`
     does);
   - the package loads for that repo (`packages::select`, as `dat start` already does);
   - the images the run needs are present or pull, on the machine that will run the jobs:
     `run_images` + `runner::ensure_image` locally, `worker::stale::needed` / `images_ready`
     for a worker.
   A failed check sets `ESCALATED` with reason `preflight: <check>: <what to do>` on the existing
   `escalation` card, wording like `dat doctor`'s `detail` text; no job runs. A repo without a
   `test` command stays allowed (supported today); preflight adds a line to the run log, not a
   card. This replaces E3's "validate the package when the run starts". E0's refiner fix stays:
   it handles a ticket that names the wrong repo.
2. **One turn handoff for every role (E3).** Entry: after 0029's `verifier` 20 → 40, at least 3
   "ran out of turns" escalations in `eval_summary.py` over the following runs. Then, inside
   `agent_job`, next to the finalize rerun: on max turns, one more job of the same role with
   fresh context, the same input, plus
   `previous_attempt: {note, last_messages}`. `last_messages` is the last assistant texts of the
   first job's `stream.jsonl`, capped at 8 KB; `note` says "your previous run ran out of turns;
   do not redo what it finished". Writing roles also continue from their checkpoint commit, as
   `lead` does today. A second max turns returns `OutOfTurns` as today, so `lead` keeps its own
   per-round continuation on top. The limit is one rerun per `agent_job` call (a flag, like
   `finalize`), no ctx field. No new mount or tool: read-only roles stay read-only (REVIEW_ROLES
   rule, `config.rs`). The `out_of_turns` event is written for every role, with `rerun: bool`.
3. **Escape metrics (E1).** Two new events, then a read-only script part:
   - `pushed {sha}` on every push (today only `pushed_sha` is kept, overwritten); the first one
     is the agent's first head.
   - `merged {head_sha, base_tip}` when the PR monitor first sees `MERGED`: the last pushed sha
     and the base branch tip fetched at that moment.
   `eval_summary.py` then reads each merged run's repo checkout (the profile's `source`, else
   `data/repos/<repo>`) and, over the 14 days after `merged`:
   - **revert:** a commit on the base branch whose message contains `revert` and the PR's
     title or branch name;
   - **follow-up fix:** a commit on the base branch whose subject matches `fix|bug|hotfix`
     (case-insensitive) and that changes a file the PR changed (the PR's files from
     `git diff --name-only <first pushed>^ <head_sha>`, a commit's files from
     `git show --name-only`). File-level, so it over-counts; read it, don't gate on it;
   - **rework:** added + deleted lines of `git diff --shortstat <first pushed> <head_sha>`.
   Per run it also prints task size (files and lines of the PR) and the tracker issue type from
   the run's stored issue JSON, and for each escalation card the cause rule it matched.
   Runs merged before the events exist are skipped, not guessed.
4. **Failing test names on the base (E3).** Entry: E1 shows at least 3 red-check escalations
   where the failing test also fails on the base (checked by hand from the cards). Then:
   - `commands.test_report`, an optional path to a JUnit XML file the test command writes.
     No path: today's behaviour.
   - The base Tests gate stores the failing test ids it reads there in
     `ctx.main.base_failures: Vec<String>` (`#[serde(default)]`).
   - A later red Tests gate whose failing ids are non-empty and all in `base_failures` passes,
     uses no fix round, and the PR description lists them under "Already failing on base".
     An empty or unreadable report never matches.

Docs to correct on `main` while doing E0 (claims the code doesn't back): "Known flaky: rerun
once" (parity.md already lists it), `VERIFY` and `UAT` described as stages while they pass
through, `nit_batch_threshold` described as working, `log_checker` described as called.

Added to the roadmap's "Later" table, each with an entry condition:

| Change | Source | Starts when |
|---|---|---|
| Flaky rerun-once on a red gate | OpenAI harness, Meta TestGen-LLM repeat runs | E1 shows a red check that passed on rerun of the same commit |
| Review address rate (posted comments that led to a change) | Uber uReview, Atlassian, OpenAI review paper | the review-track Done reading after E4 |
| Second-opinion model before an escalation (Codex `--codex` role) | Amp Oracle, OpenAI best-of-N | `dat eval` exists |
| Property-based tests as a `test_author` option | Kiro (properties from requirements) | `dat eval` exists and a repo has a property-testing library |
| Security scanners as gate commands (`gitleaks`, dependency audit) in `repos.yaml` | GitHub Copilot coding agent pre-PR checks | a repo owner asks; no new mechanism |
| Scheduled package runs (cleanup, docs upkeep, TODO-sourced tickets); revives the nit backlog | OpenAI cleanup agents, Jules scheduled tasks | the issue-run Done target is met |
| One change across many repos | AWS Transform custom, Ona Automations | a second member installs dat |
| 0018 review UI: grouped hunks, moved-code detection, findings by severity | Devin Review | with ADR 0018's first step |

Rejected, with reason, so they are not re-proposed without new evidence: holdout scenarios with
no human review (StrongDM; dat keeps a human merge), a permission classifier (the sandbox already
bounds actions), swarms of agents (Gas Town: cost and broken merges), a separate scope judge
(the `ticket_fit` lens and in-scope prompts of `ba13e6d` do it), Linear-style delegate field
(single member).

## Consequences
- Good: preflight and the handoff act on up to 20 + 15 baseline escalations without a new role
  (preflight needs no model call); escape metrics make 0021's and 0022's conditions measurable.
- Good: the research is in one place with sources; "Later" rows say when each idea starts.
- Bad: the handoff adds one job per out-of-turns event; its cost shows in `eval_summary.py`.
- Bad: escape detection by `git log` heuristics is approximate (file-level, message-based);
  it is a signal to read, not a gate.
- Bad: two new events and an optional profile field (`commands.test_report`).
- Revisit when: the handoff's reruns end in a second out-of-turns in most cases (then the cap,
  not the context, is the problem), or preflight cards are mostly false alarms.

## Confirmation
- Preflight: a unit test per check (repo not in profile, package fails to load, image missing)
  ends in `ESCALATED` with the `preflight:` reason naming the fix, and no job; a repo without
  `test` passes with a log line; the scripted e2e still reaches `DONE`.
- Handoff: `FakeExecutor` tests where `verifier` hits max turns once then succeeds (no
  escalation, `previous_attempt` in the second input, `out_of_turns` event with `rerun: true`);
  where a writing role does the same (the rerun starts on its checkpoint commit); and where the
  second job also hits max turns (escalates as today).
- Escapes: a fixture repo with one merged run, one revert commit, one `fix:` commit on a PR file
  and one extra push; `eval_summary.py` counts 1 revert, 1 follow-up fix and the rework lines.
- Base failures: gate fixtures where the red ids equal the base's (passes, no fix round, listed
  in the PR), where one id is new (fix round as today), and with an empty report (today's path).
