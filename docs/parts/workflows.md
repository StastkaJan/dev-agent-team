# Workflows and user checks

Covers VISION parts 2 (workflows) and 3 (user checks).

## Responsibility
Decide what happens next in a run. The `workflow` crate is pure: given a run's state, context
and the last outcome, it returns the next state and the effects to perform. The orchestrator
performs effects (jobs, gates, connector calls) and feeds outcomes back.

```rust
fn step(run: &Run, outcome: Outcome) -> Decision;   // pure
struct Decision { next: State, effects: Vec<Effect>, events: Vec<Event> }
```

This makes the transition table testable without Docker, network or a DB.

The orchestrator saves `next`, `events` and `effects` in **one transaction**: effects go to the
`effects` outbox table, and an executor runs them afterwards with an idempotency key each
([ADR 0013](../adr/0013-effects-outbox.md)). A crash between saving and executing loses nothing
and repeats nothing outbound.

## Tracks and states
Two tracks, each with its own state enum, sharing the suspension and terminal states.

```mermaid
stateDiagram-v2
  direction LR
  state "Issue track" as I {
    [*] --> Detected
    Detected --> Triage
    Triage --> NeedsInfo
    NeedsInfo --> Triage
    Triage --> Planning
    Planning --> PlanApprove: check enabled (full)
    PlanApprove --> Planning: corrections
    PlanApprove --> Chunks
    Planning --> Chunks: full
    Planning --> CodeReview: quick, standard (gates green)
    Chunks --> CodeReview
    Planning --> UatLocal: quick, standard, repo has uat.local
    Chunks --> UatLocal: repo has uat.local
    UatLocal --> CodeReview
    UatLocal --> Planning: build fails (gate fix)
    CodeReview --> LocalReview: check enabled
    CodeReview --> PrDraft
    LocalReview --> Planning: changes
    LocalReview --> PrDraft: approve
    PrDraft --> CiWait
    PrDraft --> Planning: gates fail after rebase
    CiWait --> RemoteReview
    CiWait --> Uat: repo has uat.testing_url
    Uat --> RemoteReview
    Uat --> Planning: confirmed UAT findings
    CiWait --> Chunks: CI fix (full)
    CiWait --> Planning: CI fix (quick, standard)
    RemoteReview --> Planning: changes requested
    RemoteReview --> Done: merged / dismissed
    Planning --> Planning: route promoted (gates)
    CodeReview --> Planning: route promoted (diff, must-read, blocking)
  }
```

```mermaid
stateDiagram-v2
  direction LR
  state "Review track" as R {
    [*] --> Context
    Context --> Loop
    Context --> Uat: uat.tracks has review (beside Loop)
    Uat --> Loop: findings join the next round
    Loop --> MyReview
    MyReview --> Watch: posted
    Watch --> Context: new commits
    Watch --> Done: closed
  }
```

Every non-terminal state may suspend (see below) or end with `stop`. Runs on the `quick` and
`standard` routes have no `Chunks` and no `PlanApprove`: `lead` implements and runs gates inside
`Planning`, which goes straight to `CodeReview`. Promotion edges (see [Routes](#routes)) start
only on `quick` and `standard`; `full` is the heaviest route.

Transition table: `fn allowed(track, route, from) -> &[State]`, checked on every save (debug
assert + test that walks all decisions). The diagrams above are generated from it.

States removed compared to `main`: `VERIFY` (its QA and pentest roles were never called; folded
into `CodeReview`), `PR_READY` and `PR_MONITOR` (now `RemoteReview`), `WAITING_QUOTA`,
`WAITING_HOST`, `ESCALATED` (now suspension reasons). `Uat` stays but does real work now (a
pass-through on `main`): see [PR pipeline](#pr-pipeline). Old names parse to their successor.

## Suspension
```rust
struct Suspension { reason: Reason, resume: State, since: i64, detail: String }
enum Reason { Quota, Host { machine: String, next_probe: i64 }, Escalation { kind: EscKind } }
```
- `quota`: resumes when a subscription is available.
- `host`: resumes when the machine answers; the member may move the run.
- `escalation`: resumes on `retry`, or on direction (text added to feedback, resumes `Planning`).
  A `retry` back into a check puts that check's card again.
- `stop` from any state → `Done` with the reason; cancels live jobs.

## Routes
Decision: [ADR 0022](../adr/0022-per-run-routes-promoted-on-evidence.md). The path is chosen per
run, not per package: Triage (`refiner`) returns a `route` (with a reason) and code stores it on
the run. A run that skips Triage (a complete chat brief) starts on the package's lightest allowed
route; promotion corrects it.

**Forced route.** `start --route <r>` (CLI) or `route` in chat's `start_run` replaces triage's
pick; a ticket with the profile's `plan_approve.label` is forced to `full` (it asks for a plan
check, which only `full` has). A forced route must still be allowed, and promotion still applies.

**Plan check.** Only `full` has a separate plan (the manager's), so `plan_approve` applies only
there, as on `main` where the `lead` never had one. A package with `plan_approve: always` may list
only `full` in `routes` (`package check`); a check floor of `always` forbids `quick` and
`standard` for the team.

| Route | Engine | Planning | Chunks | CodeReview |
|---|---|---|---|---|
| `quick` | `single-agent` | `lead` implements, no scout | — | one `code_reviewer` pass; `verifier` only on its candidates; no Codex reviewer, no `gap_hunter` |
| `standard` | `single-agent` | `lead` implements | — | one review role (+ Codex reviewer when the member has a Codex credential), deduped, no verifier |
| `full` | `team` | scout, manager | [chunk loop](#chunk-loop-team-engine) | review-track `Loop` as a sub-flow (below) |

Gates, the checks of the floor (`local_review`, …), the PR pipeline, the redactor and "outbound
only in allowed states" are the same on every route; only agent-effort stages differ.

- **Allowed routes:** the package lists them (`routes:`); the team profile may forbid some (check
  floor). Triage returning a route outside both is a schema rejection, not a fallback.
- **Promotion** goes only heavier (`quick → standard → full`) and is decided by code after gates
  or review, from facts:
  - the diff is over the route's `max_diff_lines`;
  - on `quick` only: any hunk lands in `must-read` (the [risk tiers](review.md#risk-tiers), no
    second rule set); on `standard` that would promote nearly every run (lockfiles, migrations);
  - gate fix rounds are exhausted;
  - a confirmed blocking review finding.

  A promotion records `route_promoted {from, to, trigger}` and re-enters `Planning` on the new
  route, keeping committed work, with the trigger as feedback. No heavier route allowed →
  `escalation`, as before. Planning rounds restart at 0 on the new route (at most two promotions
  per run bound it); the run budget does not restart.

Built so far (refactor): `quick` runs the lead's light path (no code review pass yet), `standard`
runs the lead, then the team's whole CodeReview; the bounds sit in the profile, not the package:
`routes: { forbid: [..], quick: { max_diff_lines: 40, rounds: 2 }, standard: { max_diff_lines: 300,
rounds: 3 } }` (`rounds`: lead attempts with failing gates). A run started with a package and no
route keeps that package's path and never promotes. A member's `route: <r>` answer to an
escalation or the review card promotes too.

### Engines
The engine is derived from the route:
- `team`: Triage → Planning (scout, manager, plan_reviewer) → Chunks (test_author, test_reviewer,
  implementer, gates, chunk_reviewer) → CodeReview (code_reviewer, gap_hunter, verifier).
- `single-agent`: Planning runs one `lead` role that implements; gates; then CodeReview as the
  route says. No Chunks state.

CodeReview (team) runs the review track's `Loop` as a sub-flow (lenses, `gap_hunter`, verifier,
min/max rounds; decided 2026-11-10), on the run's own branch; confirmed blocking findings go back
to Planning once per head (`auto_fixes` bound), the rest go to the review pack. This costs more
per run than `main`'s single self-review pass; the eval set measures it.

### Plan review (team engine)
The plan is the cheapest place to catch a wrong decomposition: no code is written yet. After the
`manager` returns its chunk list, a `plan_reviewer` job (mode `ro`, fresh context) reviews it:
every plan, re-plans after code review, a chunk lead or a rebase included.
It gets the ticket with its acceptance criteria, the scout report and the plan. It doesn't get
the manager's reasoning.
- Findings use their own schema (`schemas/plan_reviewer.json`) with a fixed category list: `criteria-gap` (a criterion no
  chunk covers), `chunk-kind` (a `refactor` chunk that changes behaviour, or the reverse; the
  red check depends on it), `chunk-order`, `chunk-size`, `scope` (work the ticket doesn't ask
  for), `missing-context` (a module the change must reach that the plan doesn't name), `risk`
  (a `must-read` path with no test chunk), `premise` (a chunk built on a claim about the code
  that the code contradicts, e.g. one taken from a review comment). Each finding is `blocking` or `nit`; nits never block.
  They are about the plan, not code: no `rule_key`, not counted for guardrails, never in the nit
  backlog. Nits are shown on the `plan_approve` item, or dropped if it doesn't run.
- Blocking findings go back to the `manager`, which revises or rejects each with a reason. Up to
  `plan_review_rounds` (2) review rounds, counted inside `planning_rounds`.
- When the rounds run out, unresolved blocking findings and the manager's rejections are attached
  to the `plan_approve` item for the member. If `plan_approve` doesn't run for this run, they go
  to `escalation` instead, because a plan with open blocking findings never proceeds silently.
- It runs on the `full` route only, since `quick` and `standard` have no separate plan. The eval
  set compares runs with and without it (cost per run, pass rate, `plan_approve` corrections);
  it stays in `team` only if it pays for itself. Decision rule, fixed before the first result:
  keep it if, on the multi-chunk tickets, its kept blocking findings catch at least one problem
  per five runs that would otherwise surface at `plan_approve`, the red check or a `dispute`,
  at no lower pass rate.

### Chunk loop (team engine)
Per chunk, saved after every sub-step so a restart resumes inside the chunk:
1. `test_author` writes tests (`src` read-only). **Red check:** a behaviour change must make the
   suite fail on a green baseline; a chunk marked `refactor` (also coverage-only chunks: tests for behaviour the code already has) must pass; a behaviour chunk whose new tests can't fail escalates. Up to 2 more rounds.
2. `test_reviewer`; unresolved findings after the bound go to `manager_tiebreak`. Tests are then
   frozen for the chunk.
3. `implementer` (tests read-only) makes them pass, or returns `dispute` ("the test is wrong"):
   `manager_tiebreak` decides; if the tests lose, `test_author` fixes them first. A second dispute
   in the chunk → escalation.
4. Gates (green): initial run + up to `gate_fix_rounds` (3) implementer fix jobs with the gate
   output (last 6000 bytes); then escalation.
5. `chunk_reviewer`, up to 3 rounds; nits are deferred and never block; unresolved blocking
   findings → `manager_tiebreak`. Then the chunk is committed on the run branch.

**[ADR 0021](../adr/0021-chunk-lead-at-escalation-points.md) (accepted):** the order above stays.
General rules, no model: replans get `done_chunks`; findings go to the role that owns the fix
(`fix_by`, so a missing test goes to `test_author`); a tiebreak's instruction is re-reviewed; a
member's answer buys one more planning round; setup failure blocks only before the baseline.
Where the loop would escalate (red/guard check, implementer `dispute`, implementer or `test_author` `blocked`, gate fixes,
review after the tiebreak), a `chunk_lead` (package `chunk_lead`, on for `team` unless `false`)
picks one of `retry` (`write_tests`/`implement`, once each), `route`, `reclassify` (refactor →
behaviour), `request_replan` (`merge_next`/`split`/`reorder`/`revise`; the manager decides, with the stuck point's failure as feedback) or `escalate` (the answer goes back to the lead).
It can unblock a chunk but never pass one: a chunk still ends only on a head both green and
approved by `chunk_reviewer`, and tests-first stays hard. 3 lead calls per chunk, then a plain
escalation with the history. The stuck point, the chosen action and the loops' round counters are
saved in the run's ctx before the effect, so a restart replays the action.

`design-first` (later, from EGM) is a **package on the `team` engine**, not an engine: it sets
`planning: design-first`, so Planning becomes brainstorm → draft spec → [plan review](#plan-review-team-engine)
loop with the spec as its subject → resolve; PlanApprove approves the spec; a drift check runs before LocalReview.

## PR pipeline
Each outbound step is an effect with an idempotency key ([ADR 0013](../adr/0013-effects-outbox.md)).

| State | What code does | Idempotent by |
|---|---|---|
| `PrDraft` | Rebase the run's commits on the newest base (conflict → escalation; gates fail after the rebase → Planning with the output); `pr_writer` (or the `lead`'s output) writes title and body from the profile's PR template and required sections; squash commits after `pushed_sha`; push `--force-with-lease` against the tip the run itself knows (see below); open the PR as draft, or update the known one (a continued PR keeps its description) | `pushed_sha`; PR found by branch before create |
| `CiWait` | Poll CI of the pushed commit every 60 s. Failure with a new, readable log → fix round (Chunks / Planning) with the log; unreadable log or a failure already attempted → `ci_failure` interruption (paste output · `retry` · `stop`) while polling continues; the same interruption when CI has no result 2 h after the push; CI green closes it | Last attempted commit + execution stored, so a restart doesn't repeat a fix |
| `Uat` (only when the repo has `uat.testing_url`) | Resolve the testing URL (from the CI bot's PR comment or a command; unresolvable → `needs_info`); optional `ready_check` probe; [browser check](#browser-check) in `web-crawl`; findings verified like review findings | URL + head SHA |
| leaving `CiWait`/`Uat` | Mark the PR ready (PRs stay draft until UAT when `draft_until_uat`); tracker comment from the profile template once if `comment_on_pr` (not for chat runs); open the `remote_review` check | `pr.commented`; comment marker |
| `RemoteReview` | Poll PR state and comments every 10 min (on GitHub also people's inline comments and review texts, not a review bot's: it answers every push); new non-empty comments → Planning with them; merged → Done; closed → Done | Seen comment ids |

**Push lease** (from `main`, 2026-11-11): the lease is what the run knows the remote branch
holds: a continued PR's tip it built on or rebased onto, then its own last push; `None` for a new
branch. Never the tracking ref, which a background fetch moves past someone else's commit. A
continued PR's branch may differ from the local branch name. The commit being pushed is saved
before the push, so a retry after a crash adopts a push that went through; a branch the run
expects but that is gone (deleted on merge) is pushed as new. Anything else that moved the
branch refuses the push → escalation.

Templates live in the profile: PR body, commit message, tracker comment; `pr.required_sections`
and `required_fields` are checked before the PR is opened. Local VC: PR records under
`data/local/prs/<repo>/`, CI always green.

## Review track
| State | What happens |
|---|---|
| `Context` | PR still open (else Done); pin the head as a new generation, check it out detached on the placed machine, read CI status and the linked ticket. Then the repo's checks run once (`Green`: setup, lint, typecheck, test, build) and go to every reviewer and `MyReview` as `checks`; a red check is a result, a gate error retries; `stack:` repos, worker runs of `setup_host` repos, and `setup_host` repos without `setup_host_in_reviews: true` store "checks not run" with the reason (ADRs [0037](../adr/0037-review-runs-the-repo.md), [0042](../adr/0042-reviews-dont-run-host-setup.md)) |
| `Uat` (repos with `uat.tracks` containing `review`) | Runs beside `Loop`'s round 0, never holding it. [Browser check](#browser-check) against `uat.testing_url`, read once CI is green on the head (the pipeline that deploys staging), so never an older build. PR body without `pr_comment.requires_section` → skip at once; no URL within `uat.wait` (30 min) → give up; both shown in `MyReview` as "browser check not run" with the reason, never `needs_info` (the PR is not the member's). Findings join the next round as `verifier` candidates |
| `Loop` | Round 0: `code_reviewer` per lens; later rounds: `gap_hunter` with known, rejected and unread files; `verifier` per candidate (kept = real, relevant, not a duplicate; nits over `review.max_nits` rejected with a reason). Stop when round ≥ `review.min_rounds` (2), no new kept blocking finding and every changed file was opened; or at `review.max_rounds` (4), flagged "PR probably needs rework" Comments posted in the previous review are never re-drafted: reviewers report their status (addressed · open · outdated), the verifier and a pre-post check drop duplicates ([ADR 0031](../adr/0031-review-comments-posted-once.md)). |
| `MyReview` | `my_review` check, its header showing CI state (red, missing or running is a flag with the failing job's link) and the browser check result: drafted inline comments (prefixed `review.comment_prefix`) to edit, delete or add; submit as approve · request changes · comment, or skip. Posting checks the PR head is still the reviewed one; else nothing is posted, the member's comments carry to the next draft and the run returns to `Context` |
| `Watch` | New head → `Context` with an incremental pass (diff since the last reviewed head when it's an ancestor); merged or declined → Done |

Each inline comment is its own effect (no double posts); comments on lines outside the diff become
file-level, files outside the diff are skipped. `review.auto` (default `false`) starts a review
run for every new review request; otherwise a member click or a chat intent starts it. Review
checkouts are removed by a `cleanup` effect at Done.

## Browser check
[ADR 0030](../adr/0030-browser-check-both-tracks.md). For repos where only a browser shows whether
a change works (e.g. a frontend, or a script other sites embed). The `uat` role follows the repo's own
skill (`uat.skill`, read by code from the repo's `.claude/skills` on the base branch and put in
the job input) against a list of pages, driving a Playwright MCP from the gateway. It returns
structured findings (URL, check, expected and observed value, screenshot and console refs; no free
text from a page); the `verifier` checks them like any finding (one pass on `standard`).

| Mode | Where | Pages | Runtime |
|---|---|---|---|
| staging | issue `Uat` after `CiWait`; review `Uat` beside `Loop` | `uat.testing_url`: the CI bot's comment (`pr_comment.author`), host on `uat.hosts` | `web-crawl`, allowlist per job |
| `local` | issue `UatLocal`, gates green, before `CodeReview` | the run's spec (the list that fills a required `## Sample URLs`), host on `uat.local.page_hosts` | `own-site-crawl`, mount `built` |

Code, not the model, sets up the browser context before the role gets it:
- appends `uat.debug_param` to every page URL before the first request;
- aborts `uat.block_hosts` (e.g. analytics) and allows only the page hosts plus
  `uat.allow_hosts`;
- after load evaluates `uat.debug_check` (a JS expression); `false` → "not run", never a pass;
- in `local`, serves `uat.local.serve_at` (a fixed non-resolving URL) from the build output only
  (path canonicalised; `..` and encoded slashes refused). The build is `uat.local.build`, default
  the repo's `commands.build`.
- in `local`, answers requests matching a `uat.local.rewrite` rule with the named build output
  file instead of the network response (for a page that inlines its script).

`UatLocal` edges: build fails → gate fix round; no pages, "not run" or every page refused → on to
`CodeReview`, the result shown in `local_review`; after a `CodeReview → Planning` round it runs
again only when the build output's hash changed. A `uat:` block with neither `testing_url` nor
`local` is refused when the profile is parsed. `uat.tracks` (`[issue]` by default) turns on the
review-track state. Everything comes from the profile's repo entry, never from the worktree.

## Findings and nits
Every verifier verdict is stored in `findings` (kept or rejected, with reason). Kept nits never
block: they ride along when the same round fixes a blocker or major finding, else they go to the
repo's **nit backlog**. When a repo's backlog reaches `findings.nit_batch_threshold` (default 8)
the inbox gets a `cleanup_proposal` item (create issue · dismiss); "create issue" opens one
tracker issue listing them as an effect and clears the backlog.

**Guardrails (ADR 0024).** Every kept finding carries a `rule_key` = `category/sub-key`. The
category comes from a fixed list in the reviewer schema (e.g. `boundary`, `react-effect`,
`error-handling`, `naming`, `test-gap`, `structure` (ADR 0035)), so keys don't fragment; the sub-key is free text
(e.g. `boundary/main-import-in-renderer`). Counting starts at M2; proposals start at M8, and only
if the counts show real repeats. When **3 kept findings
with the same `rule_key` from distinct runs** hit one repo, the inbox gets a `guardrail_proposal`
(start run · dismiss). "Start run" opens a normal issue-track run whose spec is: prevent this in
code if possible, else add a lint or dependency rule whose message names the fix, clean up the
existing occurrences in the same PR, and add a prose line only if no tool can check it. If the
occurrences exceed the route's diff limit (or `guardrails.max_inline_fixes`, default 30) the rule
lands with a baseline that may only shrink, plus a `cleanup_proposal` for one-rule cleanup runs
(ADR 0036). The baseline is the linter's suppressions file (ESLint) or `checks/baseline/<rule>.txt`,
held by `dat baseline check <rule>` in the repo's check command (occurrences on stdin or `--cmd`
as grep's `path:line:text`; an entry is `path:` + the whitespace-collapsed line text, so moved code
isn't new; it fails on a new occurrence and on a file that grew against `--base`, default
`origin/HEAD`); `dat baseline update <rule>` only removes entries (a missing file starts full).
When a `GUARD-` run's PR adds a baseline, one `cleanup_proposal` per repo and rule (create run ·
dismiss); `create run` enqueues a `CLEANUP-` run that fixes up to 30 occurrences of that rule and
drops their entries, and its shrinking PR raises the next card. The change touches lint config, so it lands in `must-read`. Dismissed proposals are evented and
stop that `rule_key` from proposing again in that repo.

## Packages
```yaml
# packages/team/package.yaml
id: team
version: 1.4.0
routes: [quick, standard, full]
route_limits: { quick: { max_diff_lines: 40 }, standard: { max_diff_lines: 300 } }
capabilities: [ticket, review]
checks: { plan_approve: big_only, local_review: true, remote_review: true }
roles:
  refiner:  { model: claude-opus-5-5, effort: medium, prompt: prompts/refiner.md, schema: schemas/refiner.json, max_turns: 30 }
  manager:  { model: claude-opus-5-5, effort: high, … }
  plan_reviewer:
    model: claude-opus-5-5                     # exact model ID, never an alias
    effort: high
    prompt: prompts/plan_reviewer.md
    schema: schemas/plan_reviewer.json
    max_turns: 20
    mode: ro                                   # mounts per role (runtimes.md)
    tools: [Read, Grep, Glob]                  # agent CLI tools
    mcp: []                                    # gateway tools (gateway.md)
    skills: [skills/plan-review@^1]            # text assets (knowledge.md#skills-for-roles)
bounds: { planning_rounds: 3, plan_review_rounds: 2, chunk_review_rounds: 2, gate_fix_rounds: 3, budget_usd: null }
assets: [skills/repo-conventions@^1]
```
- **Role definition:** each role sets `model`, `prompt`, `schema`, `max_turns`, `mode`, `tools`,
  `mcp` and `skills`. Start a role with the fewest tools it needs, and widen it only when a job
  escalated for lack of a tool. Reviewer-type roles never get write tools. **Models:** every role
  runs on `claude-opus-5-5` except mechanical ones: `pr_writer` stays on `claude-haiku-5-5`.
  `model` is an exact model ID, never an alias like `opus`, so a package version always means the
  same model and eval results stay comparable; a new model is a package version bump. Moving a
  role to a cheaper model needs an eval-set run showing an equal pass rate at a lower cost per
  completed run. Opus spends subscription quota faster than Sonnet, so expect more `quota`
  suspensions.
- **Effort:** each role sets `effort` (`low` · `medium` · `high` · `xhigh` · `max`); Opus 5.5's
  own default is `medium`; every role sets it explicitly so it never changes silently. Starting
  values: `high` for roles that write or review code or plans (`implementer`, `test_author`,
  `lead`, `manager`, `manager_tiebreak`, all reviewers, `plan_reviewer`); `medium` for `refiner`,
  `scout`, `verifier` and crawl roles; `low` for `pr_writer`. The eval set tunes them per role.
- `assets:` at package level applies to every role; a role's `skills:` adds to it.
- `package check` validates: schema, every referenced role/prompt/schema/skill exists, bounds
  present, `model` an exact ID the runner supports and `effort` set on every role, tools within
  the allowed set, `mode: ro` roles without write tools, routes known with
  their limits set, checks valid for the routes, skill sizes (description ≤ 1 KB, body ≤ 8 KB;
  the error says "distill it for the role"), and checks **not below the team's check floor**
  (which may also forbid routes).
- **Check floor:** the team profile sets the minimum checks in `checks_floor:` (same keys as a
  package's `checks`, e.g. `local_review: true` for every issue-track package). A package without
  `checks` (or a key it leaves out) runs as before: `plan_approve: big_only`, `local_review` from
  `vcs_defaults.review_before_pr`, `remote_review: true`; a run never goes below the floor. Packages may add checks but never lower them; installs of a package below
  the floor are refused, including chat-drafted ones (threat model #14).
- A run pins `id@version`; upgrades apply to new runs only.
- Built-in: `team` (all routes), `light` (`quick`, `standard`; `opus-light` on `main`, renamed
  now while the rebuild starts with a fresh DB and no run pins the old id). Installed: from Git or
  the team catalogue.

## User checks
| Check | Track | When | Answers | Nothing happens before it |
|---|---|---|---|---|
| `plan_approve` | issue | after the manager's plan, `full` route only: `always`; `big_only` (plan `size: big`, more chunks than the profile's `plan_approve.max_chunks`, or the ticket has `plan_approve.label`; as `main`); `never` | approve · corrections | no code written |
| `local_review` | issue | branch done, gates green, review pack built ([review.md](review.md)) | approve (only after every `must-read` hunk is opened) · request changes (comments on diff) | nothing pushed |
| `remote_review` | issue | PR open, CI green | merged/approved → Done · changes → Planning | — (PR is the member's) |
| `my_review` | review | drafted review ready | edit · submit · skip | nothing posted |
| `asset_approve` | chat | chat drafted a package/asset | install · discard | nothing installed |

Interruptions (unplanned): `needs_info`, `escalation`, `ci_failure`, `host_wait`; not tied to one
run: `relogin` (no usable login for a model provider, [subscriptions.md](subscriptions.md)),
`mcp_login` / `mcp_down` ([gateway.md](gateway.md)), `cleanup_proposal` (nit backlog, baseline),
`guardrail_proposal` (repeated finding). Each new
item also raises a desktop notification ([ui.md](ui.md#tray-and-notifications)).

Inbox item = `{id, run, kind, title, body, actions[]}`. The UI renders actions from the item; it
doesn't know kinds (see [ui.md](ui.md)). Answering inserts one request
`answer {item, action, text?, member}`; serve applies it with a `check_answered` event in the same
transaction (single writer, see [data-model.md](../data-model.md#write-rules)).

## Bounds
Per package: planning rounds, review rounds, gate fix rounds; per role: turns, wall clock,
tokens; per run: budget, none by default (the team profile may set one; USD is an estimate on
subscriptions). Hitting one → `escalation` with which bound and the
numbers. Out of turns in a single-agent run continues next round from committed work, counted
against planning rounds.

## Port from `main`
`flow/` (handlers per state), `review/`, `review_snapshot.rs`, `gates.rs`, `packages.rs`,
`prompts/`, `schemas/`, `config/agents.yaml` roles, `profiles/*/templates/`. Scaffolding
(`package new`) and the `create-package` GitHub workflow that shares a package as a draft PR. Order: [roadmap](../roadmap.md).

## Open questions
- `route_limits` defaults (`max_diff_lines`) are guesses until the eval set tunes them (ADR 0022).
- Per-role `effort` starting values are guesses until the eval set tunes them.
- How the Codex CLI takes a model ID and an effort level, and how our five levels map to its
  levels: settled by the M1 CLI spike. Claude is confirmed ([runtimes.md](runtimes.md#agent-cli-invocation)).
- Decisions of 2026-11-10 are in [parity.md](../parity.md#decisions-jan-šťástka-2026-11-10).
