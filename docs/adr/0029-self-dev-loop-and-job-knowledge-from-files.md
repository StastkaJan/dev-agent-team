# 0029. Self-development from chat as a target; job knowledge from files before a server

- Status: accepted
- Accepted 2026-11-30 by Jan Šťástka (directly, with the decisions below)
- Date: 2026-11-30
- Deciders: Jan Šťástka (agent-drafted from the plan audit of 2026-11-30)
- Amends: the Done targets and steps E2 and E3 of the [roadmap](../roadmap.md),
  [chat.md](../parts/chat.md), [knowledge.md](../parts/knowledge.md). ADR 0027's order stands.

## Context
An audit of the roadmap against `origin/main` at `5e7acca` and the live `state.db` on 2026-11-30
asked two questions: does the plan remove the largest pains, and can dat change and configure
itself from chat. Findings:

**The Done targets can't be measured today.**
- Done needs 20 consecutive real runs with 5 of 10 issue runs clean. The DB holds 8 issue runs in
  total (track by `ctx.review`), the last created 2026-11-12. From 2026-11-15 to 2026-11-30 there
  were 11 review runs and no issue run.
- None of E0 to E4 has started on `main`.

**The causes moved since the baseline.** 6 escalation cards in the 11 review runs since
2026-11-15 (small sample):
- 3 are "ran out of turns" (`verifier` twice, `gap_hunter` once), all after `f03726e` moved every
  sonnet role to opus. `verifier` has `max_turns: 20` in `config/agents.yaml`; `gap_hunter` has the
  default 60. The `out_of_turns` event doesn't cover them: the DB holds two, both for `lead`
  (2026-10-24, 2026-11-06). They are counted from the escalation card's reason.
- 2 are `docker pull dat/agent-base failed` (`runner.rs`, an `ensure!`, so a plain error).
  `offline()` never sees it.
- 1 is a Bitbucket request in `MY_REVIEW`: `client error (SendRequest): connection error:
  Network is unreachable`. `offline()` counts only `is_connect()` and `is_timeout()`; whether this
  error passed it and outlived the 30-minute retry, or failed it at once, is not recorded (a
  retry writes no event). Either way a state that only waits for the member escalated because
  the machine was offline. The row now has `prev_state = ESCALATED`, the pattern E0's invisible
  escalation fix targets.

**Self-change from chat rides the issue track and has never run.**
- The route on `main`: Chat → `start_chat` → the coding pipeline → PR on the dat repo → merge →
  Settings → "Update dat". Three `CHAT-*` runs exist, on `atlas` and `integrations`; none on dat.
- The dat repo entry lives in a member's git-ignored personal overlay, so no teammate has the
  loop.
- The issue track is the one at 1 of 11 runs without escalation. Nothing in the roadmap names
  the loop, and no spec describes it; parity.md only keeps "Update dat".

**Configure from chat exists on `main` and the target spec drops it.** A fenced
`dat-config:<file>` block gets an Apply button (settings action `overlay`: the member's personal
`profile.yaml`, `repos.yaml` or `mcp.yaml`, validated, rolled back when the profile stops loading,
never `.env`); `dat-skill:<name>` gets "Save skill". chat.md listed no settings intent and said
chat never edits settings; parity.md already flagged that.

**Pipeline agents get almost no knowledge, and all of it is scheduled behind a server.**
- A job gets its role prompt plus `_common.md`, and `/refs/<repo>` git dirs. No skill is mounted:
  `skills/` and the repos' `.claude/skills` go to chat only (`chat.rs`).
- Jobs start Claude with `--setting-sources user` (`runner.rs`). Checked on 2026-11-30 with the
  installed CLI: a `CLAUDE.md` in the working directory is not loaded with `user`, and is loaded
  with `user,project`. So a repo's own agent instructions never reach a pipeline role. (Skills
  also need the `Skill` tool in the role's tool list; not tested.)
- A skill saved from chat therefore changes nothing in runs.
- knowledge.md's "skills for roles" (skills in the package, mounted at `/job/skills/`) needs no
  server, gateway or manifest, but the roadmap has no row for it. Learned facts, the server and
  the code index share one row with the condition "`/refs` + grep is shown not to be enough",
  which nothing measures.
- knowledge.md and VISION.md said `kb/` is mounted at `/kb` on `main`. There is no `kb/` and no
  such mount.

**Not addressed by any step.** The member's own answer time is the longest wait in a run:
`pr_review` cards waited 10.0 h on average in the baseline window (77 cards) and 5.8 h since
(31), `pr_ready` 9.3 h (17), `local_review` 2.2 h (20). The roadmap only says to record this
first (review tiers row). This ADR does not change that; it is listed so it isn't lost.

## Decision drivers
- Q0 outcome: act on measured causes; a target that can't be measured isn't a target.
- Q1 security: a repo's instructions are text the agent can edit, and on the review track text
  the PR author wrote (threat model: untrusted input, #12).
- ADR 0027's rule: mechanisms wait for evidence; the cheapest thing that produces the evidence
  goes first.

## Considered options
1. Leave the plan; note the findings in the roadmap only.
2. Add a self-development target and three small knowledge changes that need no server, keep the
   server and catalogue where they are, and widen E2 and E3 by the new causes.
3. Pull the knowledge server (M7) forward.

## Decision
Option 2, in five parts. Each is its own change on `main`, compared with `eval_summary.py`.

**A. Self-development is a Done target and a source of issue runs.**
- New target: one change to dat asked for in chat lands through a PR and "Update dat" without an
  escalation.
- dat's own tickets run on the issue track, so the 10 issue runs the other targets need exist.
- The dat repo entry (gates as in `packages.yml`) is not added to a profile tracked in the dat
  repo: such profiles don't exist in the target. It belongs in the team profile's repo list
  ([team.md](../parts/team.md), the team profile is its own git repo). Until that exists it stays
  in the member's personal overlay.

**B. Chat keeps its settings proposal.** chat.md gets a `settings` intent with today's scope and
rules (personal overlay files, validated, rolled back, never secrets), and "save skill". Anything
tracked or shared (role models in `agents.yaml`, prompts, packages, the team profile) is changed
through a run that opens a PR (part A), never written by chat's Apply.

**C. Repo instructions reach pipeline roles.** The repo's `CLAUDE.md` / `AGENTS.md` and
`.claude/skills` are given to the code roles: `implementer`, `test_author`, `code_reviewer`,
`chunk_reviewer`, `test_reviewer`, `verifier`, `gap_hunter`, `scout`. It is a per-role flag in
the agents config, on for these eight; another role gets it when E3's read shows it rediscovering.
- They are taken from the **base branch** through `/refs`, never from the worktree or a PR head,
  mounted read-only, and are named in the job input. An edit to them in a run takes effect only
  after it is merged, and lands in `must-read` when review tiers exist.
- Not through `--setting-sources project`: that would also load the repo's `.claude/settings.json`
  with hooks and permissions, which is executable configuration from the worktree.
- Size bound as for skills (workflows.md: description ≤ 1 KB, body ≤ 8 KB per skill); a larger
  `CLAUDE.md` is truncated with a note. Codex roles get the same text in the prompt.

**D. Skills for roles from files.** knowledge.md's "skills for roles" becomes a step: skills in
`packages/<id>/skills/<name>/` and dat's `skills/`, pinned per role in the package, mounted at
`/job/skills/<name>/`, listed in `/job/input.json`. A skill saved from chat is then usable by a
role once a package names it.

**E. Facts as a file per repo.** `facts.md` beside the repo entry in the profile, mounted like a
skill. A run or chat proposes a line as a confirm card with its evidence; the member approves.
The three-confirmations rule, team approval and the server stay in knowledge.md for later.

Roadmap changes that follow:
- E1: `eval_summary.py` also counts "ran out of turns" per role and model (from the card's
  reason; the `out_of_turns` event is written for `lead` only), and turns used against
  `max_turns` per role.
- E2: `docker pull` failures and request-send errors count as lost connection; states that only
  wait for the member never escalate on one.
- E3: "ran out of turns" is the first cause read. For each card, note what the turns went on
  (finding the test command, the layout, a convention). That note is the evidence for C, D and E
  and for the knowledge row's condition.
- C starts after E3's read if it shows rediscovery; D and E after C shows a change in turns or
  escalations.

## Consequences
- Good: the Done targets become measurable; dat's own backlog is the eval set until `dat eval`
  exists.
- Good: agents get what the repos' maintainers already wrote, with no new store.
- Good: chat-authored skills stop being chat-only.
- Bad: more prompt tokens per job; a bad `CLAUDE.md` now steers every role. Measured per role
  before and after.
- Bad: self-development makes a broken issue track block dat's own fixes; direct commits stay the
  fallback.
- Bad: three more "Later" rows with conditions to track.
- Revisit when: C shows no change in turns used or escalations over 10 runs (then drop it), or
  facts files grow past the size bound (then the server's search earns its place).

## Decided with the acceptance (2026-11-30)
1. The self-development Done target is accepted.
2. No profile tracked in the dat repo gets the dat entry; see part A.
3. Chat's Apply stays on personal files; tracked and shared files change through a PR run.
4. Repo instructions go to the eight code roles, as a per-role flag.
5. `verifier`'s `max_turns` goes from 20 to 40 before part C, as a config change on `main`, with
   turns used recorded so C still has a before-number. `gap_hunter` (60) stays; its card is read
   in E3.

## Confirmation
- A: the run and PR of the first chat-started dat change recorded in the roadmap.
- B: the existing `overlay` and `skill` tests in `settings.rs`.
- C: tests that the mounted text comes from the base commit when the worktree's copy differs, that
  no `.claude/settings.json` of the repo is loaded, and that the job input names the files.
- C to E: `eval_summary.py` turns per role and escalations per cause, 10 runs before and after.
