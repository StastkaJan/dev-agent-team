# dev-agent-team — Architecture

Status: draft for review, 2026-10-14.

## 1. Goal

A code-driven workflow that takes Jira issues assigned to me, and runs them through
a full dev team of Claude agents (triage → plan → tests → implementation → review →
QA/pentest → PR → UAT) until the only thing left is my review of the PR.

Principles:

- **Code drives, agents think.** The orchestrator is a deterministic state machine.
  Agents are stateless workers: JSON in, JSON out. Agents never talk to each other
  directly; every handoff goes through the orchestrator.
- **Deterministic gates before AI gates.** Tests, lint, typecheck, build run as code.
  AI reviewers only see changes that already pass.
- **Access control is Docker config, not prompt text.** One container per agent call,
  with its own mounts and egress allowlist.
- **No service secrets in agent containers.** Agents return intents (PR text,
  comment text); code executes them with VCS/Jira credentials. The only credential
  an agent gets is the Claude token it runs on.
- **Shareable.** Org-specific conventions live in an editable profile, not in code
  or prompts (§10).
- **Everything is an event.** SQLite event log is the source of truth for state,
  resume, UI, cost tracking and knowledge-base learning.
- **Bounded everything.** Debate rounds, tokens, wall clock, retries. Hitting a bound
  escalates to me, never loops.

Non-goals (for now): parallel chunks within one team, vector search, multi-user.

## 2. Components

```
                      ┌──────────────────────────── laptop ────────────────────────────┐
 Jira ◄──poll────┐    │                                                                │
 Bitbucket ◄─────┤    │  orchestrator (Rust, single binary `dat serve`)                │
 GitLab ◄────────┘    │   ├─ pollers (issues, PRs)          pure code                  │
                      │   ├─ state machine (per issue)                                 │
                      │   ├─ scheduler + job queue                                     │
                      │   ├─ runner (docker run per job)  ──► agent containers         │
                      │   ├─ executors (git push, PR, Jira) hold all secrets           │
                      │   ├─ watchdog (budgets, loops)                                 │
                      │   └─ HTTP: SSE event stream + API ──► desktop app (Tauri)      │
                      │  SQLite (state.db)                                             │
                      │  proxy container: per-agent egress allowlists                  │
                      │  volumes: worktrees/<team>, kb/ (git repo)                     │
                      └────────────────────────────────────────────────────────────────┘
```

Stack — all Rust on the host side:

- **Orchestrator:** one binary `dat` (`dat serve` daemon + CLI subcommands like
  `dat credentials add`). `tokio`, `axum` (HTTP + SSE), `rusqlite`, `bollard`
  (Docker API), `serde` + `jsonschema` for agent output validation. The issue
  state machine is a Rust `enum`; exhaustive `match` makes unhandled states a
  compile error.
- **Agents:** Claude Code CLI inside agent images
  (`claude -p --output-format stream-json`); no SDK needed on the host.
- **Egress proxy:** small Rust CONNECT proxy (`hyper`) with per-job keys mapped to
  allowlists; squid with per-user ACLs is the fallback if that proves fiddly.
- **Desktop app:** Tauri v2. Rust backend shares the `core` crate (event and state
  types) with the orchestrator; webview frontend is React + React Flow, with TS
  types generated from Rust (`specta` / `tauri-specta`) so nothing is hand-synced.

The orchestrator runs headless (container in the compose bundle, or a user
systemd service), so teams keep working with the app closed. It mounts the Docker
socket to spawn agent containers; agents never get it.

## 3. Issue lifecycle

```mermaid
stateDiagram-v2
  [*] --> DETECTED
  DETECTED --> TRIAGE
  TRIAGE --> NEEDS_INFO: missing criteria / IDs / testing URL
  NEEDS_INFO --> TRIAGE: I answer (UI inbox / Jira @claude)
  TRIAGE --> PLANNING
  PLANNING --> PLAN_REVIEW: big ticket
  PLAN_REVIEW --> PLANNING: I correct
  PLAN_REVIEW --> CHUNKS: I approve
  PLANNING --> CHUNKS: small ticket
  CHUNKS --> CODE_REVIEW: all chunks done
  CODE_REVIEW --> PLANNING: confirmed findings
  CODE_REVIEW --> VERIFY
  VERIFY --> PLANNING: confirmed QA/pentest findings
  VERIFY --> LOCAL_REVIEW
  LOCAL_REVIEW --> PLANNING: I request changes
  LOCAL_REVIEW --> PR_DRAFT: I approve (vcs_defaults.review_before_pr)
  PR_DRAFT --> PLANNING: base moved, gates fail after rebase
  PR_DRAFT --> CI_WAIT: rebase on newest base, gates green, push + draft PR
  CI_WAIT --> PLANNING: real pipeline failure
  CI_WAIT --> UAT: pipeline green + testing URL
  UAT --> PLANNING: confirmed UAT findings
  UAT --> PR_READY
  PR_READY --> PR_MONITOR: Jira comment + UI ping
  PR_MONITOR --> PLANNING: actionable review comments
  PR_MONITOR --> DONE: merged
  DONE --> [*]
```

> As built (ADR 0032): `VERIFY` and `UAT` pass straight through today; no QA/pentest or UAT
> findings come back from them. The browser check that fills `UAT` is ADR 0030.

Any state can go to `ESCALATED` (watchdog, debate cap, unresolvable dispute),
`WAITING_QUOTA` (see §8) or `WAITING_HOST` (the run's worker isn't answering, or takes no new
runs; run host spec §3.5). All three resume to the state they left; `WAITING_HOST` resumes
exactly that state, and goes to the Inbox after `host_wait` minutes.

"Big ticket" (triggers `PLAN_REVIEW`): plan has > 3 chunks, OR touches > 1 repo,
OR changes DB schema / public API, OR ticket has label `needs-plan-review`.

### 3.1 Chunk loop (tests first)

For each chunk, sequentially:

1. **test_author** writes failing tests from the chunk spec + acceptance criteria.
   It cannot write to `src/`.
2. **gate: red** — orchestrator runs the tests; new tests must fail. A test that
   passes before implementation is rejected back to test_author (max 2 rounds).
3. **test_reviewer** — reviews the tests before any code exists: every acceptance
   criterion covered, edge cases from the spec present, tests assert behaviour not
   implementation details, not over-specified (would a correct alternative
   implementation pass?). Debate with test_author, max 2 rounds; unresolved →
   manager decides. Approved tests are committed and frozen for the chunk.
4. **implementer** makes the tests pass. `tests/` is mounted read-only. If it
   believes a test is wrong, it returns `dispute` instead of code; manager rules,
   and an accepted dispute goes back to step 1 for that test.
5. **gate: green** — full test suite, lint, typecheck, build. Failure goes back to
   implementer with the output (max 3 rounds).
6. **chunk_reviewer** — scope: does the chunk match its spec, is it clean.
   Debate with implementer, max 2 rounds; unresolved → manager decides.
7. Orchestrator commits the chunk on the team branch (WIP commits, squashed at PR).

### 3.2 Deploy for UAT (PR pipeline)

The build UAT tests is the one the PR pipeline deploys; nothing is deployed by
agents.

1. Executor pushes the team branch and opens a **draft** PR (draft_until_uat).
2. `CI_WAIT` (pure code): poll the PR's pipeline via the VCS adapter.
3. Pipeline failed:
   - step matches a known-flaky pattern from `repos.yaml` → rerun once (*not built*: every
     failure goes to the manager; ADR 0032, parity.md);
   - otherwise the failing step log goes to the manager → `PLANNING`.
4. Pipeline green → resolve the testing URL per `repos.yaml`
   (`uat.testing_url`), two modes:
   - `pr_comment`: wait for a PR comment containing `marker`, take URLs matching
     `url_regex` (preview pools, staging comment bots);
   - `command`: shell run by the orchestrator with `BRANCH`, `PR_ID`, `COMMIT`;
     stdout is the URL (deterministic slugs).
   `retry_when_comment` (e.g. preview pool full) → re-run the pipeline later.
   Unresolvable → `NEEDS_INFO`. Repos whose PR body feeds the deploy comment
   (`pr.required_sections`) get that section from pr_writer, sourced from the
   ticket's testing URL.
5. Optional readiness probe (`uat.ready_check`: URL must return 200 / contain the
   build id) before UAT starts, to avoid testing a stale deploy.
6. UAT passes → executor flips PR to ready, fills the testing URL into the PR
   body, Jira comment, inbox ping.

Repos without a deploying pipeline set `uat: none`; UAT is skipped and the inbox
ping says so.

### 3.3 Debate protocol

Used by implementer↔chunk_reviewer and manager↔code_reviewer.

```
round n: reviewer → findings[]           (each verified by verifier where required)
         author   → per finding: accept | rebut(reason)
         reviewer → per rebutted finding: withdraw | insist(reason)
cap reached with insisted findings → tiebreaker
  chunk level:  manager
  issue level:  me (ESCALATED, UI inbox)
```

### 3.4 Verifier

Every finding from code_reviewer, qa, pentester and uat goes to the verifier before
it reaches the manager. The verifier gets a fresh context: the finding, the relevant
code, the issue goal. It never sees the reviewer's reasoning (avoids anchoring).
Three gates:

- **real** — is the claim true in this code? No → `rejected`.
- **relevant** — is it in scope of this issue? No → `rejected`.
- **important** — verifier assigns its own severity (`blocker | major | nit`),
  independent of the reviewer's. Only `blocker`/`major` are fixed now.

Nits are never worth a fix round on their own. A real, relevant `nit` becomes
`deferred`:

- **Bundled:** if the same review round has at least one blocker/major finding,
  deferred nits touching the same files ride along in that fix round.
- **Batched:** otherwise they go to a per-repo nit backlog. When the backlog
  reaches `nit_batch_threshold` (default 8), the system proposes a cleanup issue
  in the UI inbox; on approval it runs through the normal pipeline. (*Not built*: deferred
  nits are recorded, but there is no backlog threshold or cleanup issue; ADR 0032.)
- Unbundled nits never block a PR.

### 3.5 Review track (PRs by others where I'm a reviewer)

Second, shorter lifecycle on the same machinery (state table, inbox, jobs,
credentials, quota). Key `<repo>-pr<id>`; `Ctx.review` set. Nothing reaches the
VCS before I submit my review in the app.

```mermaid
stateDiagram-v2
  [*] --> DETECTED: "Review with team" / dat review / review.auto
  DETECTED --> REVIEW_CONTEXT
  REVIEW_CONTEXT --> REVIEW_LOOP: PR head checked out, ticket, CI
  REVIEW_LOOP --> REVIEW_LOOP: round found something new / unread files
  REVIEW_LOOP --> MY_REVIEW: quiet round (or cap → flagged)
  MY_REVIEW --> REVIEW_WATCH: I submit (post) or skip
  REVIEW_WATCH --> REVIEW_CONTEXT: new commits (incremental pass)
  REVIEW_WATCH --> DONE: merged / declined
```

- **Context (code):** detached worktree at the PR head, merge base with the
  destination, Jira ticket from branch/title, CI status of the head commit.
  After new commits only the commits since my last review are reviewed; my
  previous comments go in as `previous` so unaddressed ones come back.
- **Round 1:** `code_reviewer` once per lens, independent (no one sees another's
  findings): correctness, blast radius (callers, sibling paths), ticket fit,
  simplicity, plus security when added lines touch risky APIs.
- **Verify:** every candidate goes to the `verifier` in a fresh context (§3.4
  gates) with the accepted findings as `known` → `duplicate_of`. Exact repeats
  are dropped by code first. Nits capped (`review.max_nits`). Each kept finding
  gets the comment text as it will be posted and an anchor: `line` (in the
  diff), `file` (file-level comment) or `outside_diff` (shown to me, not posted).
- **Rounds 2+:** `gap_hunter` gets known + rejected findings and the changed
  files nobody opened yet (read from job transcripts), file order rotated.
- **Stop rule:** at least `review.min_rounds` (2); stop after a round with no new
  blocker/major and every changed file opened; at `review.max_rounds` (4) stop
  and flag "still finding issues, PR probably needs rework".
- **My review:** the issue's Code review tab, drafts prefilled, editable.
  Approve / Request changes / Comment only / Skip. The inbox card also offers
  `post` (drafts as-is, comment only) and `skip`.
- **Posting (code):** inline comments only, no summary comment; team-drafted ones
  get `review.comment_prefix`. Posted comments are recorded one by one, so a
  crash mid-posting never double-posts.

**Passes and where they run.** A review runs where `run_on` or `--on` says, this laptop or a
worker, with one checkout on the run's machine (`ctx.host`). Each pass has a generation
(`ctx.review.gen`, never reused for a key, even after the key is reused) and goes:

1. **Fetch and pin** on this machine: `refs/dat/<key>/<gen>/head` and `/base` in the repository
   checkout (`ctx.source`), plus `/since` (the last reviewed head) when it is an ancestor.
2. **Record pending:** the pins are saved as `ctx.review.pending` before anything else, so a
   retry finishes this same pass and a run never mixes two heads.
3. **Settle:** an op left over from the previous pass is ended, never reused.
4. **Sync:** a worker gets the pinned commits (shallow, `history_depth`).
5. **Detached prepare:** the checkout is made, or moved, detached at the pinned head.
6. **Activate:** CI and ticket are read, the pass becomes the current one (`head`,
   `merge_base`, `since`), a `review_pass` event is logged and older generations' refs go.

Diffs come from this machine. Reviewer inputs, posting anchors and the Code review pane all
read `git diff base...head` of the pinned commits in `ctx.source` (`review_snapshot`), never
the checkout. So posting and the pane work while the worker is off, and the laptop never
needs the worker's history. The checkout is only for the reviewers to read files; reviewer
roles are refused if writable.

**Cleanup.** The step that saves `DONE` writes a `cleanup` row (key, gen, host, the run's op)
in the same transaction. A separate loop works through due rows once a minute: it removes the
checkout on its machine and the key's `refs/dat/<key>/` refs, and backs off 1, 2, 4 … 30
minutes on errors (a worker that is off). A new review of the same key first finishes the
key's pending cleanup on its machine. Issue and chat runs keep their worktree at `DONE` for 7
days, then the loop queues the same cleanup; it also queues one for any `DONE` review still
holding a checkout (one that ended before cleanups existed). `dat worker
rm` is refused while rows wait for that worker; `--drop-cleanup` forgets them.

Not yet: replies to author responses on our threads, UAT on the PR's testing URL,
GitLab.

## 4. Agents

No agent holds a service secret (VCS, Jira, KB). Egress below is in addition to
`api.anthropic.com`.

| agent | model | job | workspace | egress |
|---|---|---|---|---|
| refiner | opus | ticket readiness, asks for missing info | ro | — |
| scout | opus | compact brief: relevant files, similar PRs, KB hits | ro | — |
| manager | opus | architecture, plan, chunk specs, tiebreaks; never writes code | ro | — |
| test_author | opus | failing tests first | rw, `src/` ro | package registries |
| test_reviewer | opus | reviews tests before implementation | ro | — |
| implementer | opus | code to make tests pass | rw, `tests/` ro | package registries |
| chunk_reviewer | opus | per-chunk review | ro | — |
| code_reviewer | opus | whole-change review vs plan and ticket; lens passes in the review track (§3.5) | ro | — |
| gap_hunter | opus | review track rounds 2+: what earlier passes missed | ro | — |
| verifier | opus | real / relevant / important gates per finding | ro | — |
| qa | opus | code-level edge cases, writes `tests/qa/` | rw only `tests/qa/` | package registries |
| pentester | opus | exploit attempts on sandbox; rule-triggered | ro | sandbox network only |
| uat | opus | acceptance criteria in real env via Playwright, evidence, stats; no code | none | lab/staging hosts |
| pr_writer | haiku | PR title + body from profile template | ro | — |
| curator | opus | post-DONE learnings → KB change proposal | ro | — |

Pure code (no model): issue poller, PR poller, gates, watchdog, scheduler, and
the **executors**: git push, create/update PR, flip draft→ready, Jira comment, KB
repo PR. Executors are the only holders of VCS/Jira/KB credentials. Models only
summarize/classify/write text after code detects something.

**QA vs UAT.** QA asks "is the code correct?": pre-PR, reads code, hunts edge
cases, races, regressions, adds tests. UAT asks "does it do what the ticket
asked?": post-deploy to the testing URL, never reads code, walks each acceptance
criterion in a browser, attaches evidence (screenshots, network logs, stats).

**Pentester trigger rules** (any match): diff touches auth, input parsing, URL/HTML
construction, SQL, CSP, `postMessage`, iframes, cookies/storage, file paths,
deserialization, or a path listed in `config.security_paths`.

### 4.1 Agent config

`agents.yaml`, merged over `defaults`:

```yaml
defaults:
  image: dat/agent-base           # claude CLI, git, node, php, common toolchains
  egress: [api.anthropic.com]
  timeout: 20m
  max_turns: 60

agents:
  implementer:
    model: opus
    prompt: prompts/implementer.md
    tools: [Read, Edit, Write, Bash, Grep, Glob]
    workspace: { mode: rw, readonly: [tests/] }
    egress: [+registry.npmjs.org, +repo.packagist.org]
    output_schema: schemas/implementer.json
  pr_writer:
    model: haiku
    prompt: prompts/pr_writer.md
    workspace: { mode: ro }
    output_schema: schemas/pr_writer.json   # { title, body } — executor posts it
  # ...
```

There is deliberately no `secrets` key: agents cannot be given service secrets.

Mounts: `worktrees/<team>` → `/work` (mode per agent, read-only sub-paths
overlaid), `kb/` → `/kb` read-only, active profile → `/profile` read-only.
Container user is non-root, root FS read-only, `/tmp` tmpfs.

**Egress.** Docker cannot filter by domain. All agent containers sit on an
`internal: true` network whose only route out is the proxy. Each container gets a
per-job proxy key (random, valid for that job only); the proxy maps it to that
agent's allowlist.

**Claude auth.** The runner passes the credential picked for the job (§8) as
`CLAUDE_CODE_OAUTH_TOKEN` (or `ANTHROPIC_API_KEY`) env. Not treated as a protected
secret; the egress allowlist still limits where anything can be sent.

### 4.2 Agent I/O contract

Input (written to `/job/input.json`, referenced from the prompt):

```json
{
  "job_id": "…", "issue": "APP-123", "role": "implementer",
  "task": { "chunk": 2, "spec": "…", "acceptance": ["…"] },
  "context": { "brief": "…", "plan": "…", "prior_rounds": [] },
  "constraints": { "max_rounds_left": 1 }
}
```

Output: final message must match the role's JSON schema. Common envelope:

```json
{ "status": "done | dispute | blocked", "summary": "…", "payload": { } }
```

Findings (reviewers, qa, pentester, uat):

```json
{ "id": "…", "severity": "blocker|major|minor", "file": "src/x.ts", "line": 42,
  "claim": "…", "evidence": "…", "suggestion": "…" }
```

Verifier: `{ "finding_id": "…", "real": true, "relevant": false, "reason": "…" }`.

Invalid output → one retry with the validation error, then the job fails.

## 5. Concurrency rules

- One **rw** job per team at a time (serializes writes to the worktree).
- **ro** jobs of a team may run in parallel (e.g. verifier fan-out, qa + pentester).
- Global and per-credential concurrency caps (§8).
- Each team = one git worktree + branch per repo (pattern from profile, §10).

## 6. Data model (SQLite)

```sql
issues      (key PK, repo, status, state, prev_state, size, content_hash,
             created_at, updated_at)
teams       (id PK, issue_key, worktree, branch, state, created_at, ended_at)
jobs        (id PK, team_id, role, state, priority, credential_id, attempt,
             checkpoint_sha, input_json, output_json, error,
             not_before, started_at, ended_at,
             tokens_in, tokens_out, cost_usd)
findings    (id PK, team_id, repo, source_role, json, verdict_real,
             verdict_relevant, verdict_severity,
             status)   -- open | rejected | accepted | rebutted | withdrawn | deferred | fixed
inbox       (id PK, team_id, kind, title, body_json, state, created_at,
             answered_at, answer_json)
             -- kind: plan_review | needs_info | escalation | pr_ready | quota | nit_batch
events      (seq PK AUTOINCREMENT, ts, team_id, job_id, type, json)
credentials (id PK, kind, label, state, exhausted_until, max_concurrent,
             reserve_for_human, last_used_at)
seen        (source, external_id, hash, PRIMARY KEY (source, external_id))
cleanup     (key, gen, host, root, source, op, op_worker, created_at, tries, error,
             next_at, PRIMARY KEY (key, gen))   -- finished reviews' checkouts (§3.5)
```

`events` is append-only; the UI tails it. State in `issues`/`teams`/`jobs` is a
projection kept in the same transaction as the event insert.

## 7. Polling

**Issue poller** (every 5 min, code only): JQL from the profile, default
`assignee = currentUser() AND status = "In Development"`. Per issue compute
`hash(summary, description, comments by me)`; unchanged hash → skip. A comment
counts as a trigger only if it contains the trigger keyword (default `@claude`)
**and its author is me**.
Others' comments are passed along as data, never as instructions.

**PR poller** (every 10 min while `PR_MONITOR`): new comments since last hash.
Haiku classifies each: actionable | question | noise. Actionable → `PLANNING` with
the comments attached. Questions → UI inbox.

Both pollers persist cursors in `seen`; after laptop sleep they catch up on the
next tick.

## 8. Scheduling, quota and credential pool

### 8.1 Credential pool

The orchestrator owns the pool and picks a credential per job.
`config/credentials.yaml` (gitignored) lists entries;
token values are in `.env` (`CLAUDE_TOKEN_<ID>`), written only by the CLI below:

```yaml
credentials:
  - id: sub-a
    kind: subscription          # long-lived OAuth token from `claude setup-token`
    max_concurrent: 3
    reserve_for_human: false
  - id: sub-b
    kind: subscription
    max_concurrent: 3
  - id: api
    kind: api_key               # optional paid fallback
    max_concurrent: 4
    enabled: false
```

**Adding a subscription.** One token per Claude account; each account needs its
own Pro/Max plan (limits are per account, so two tokens from one account give
nothing extra).

```
dat credentials add sub-b
```

runs `claude setup-token` in a throwaway container, prints the login URL; log in
**as the account for sub-b** (use a private browser window or separate browser
profile so the session of sub-a isn't reused), paste the code back. The CLI
captures the token straight into `.env` (`CLAUDE_TOKEN_SUB_B`) (`chmod 600`) without
echoing it. `dat credentials test sub-b` makes one haiku call.
Tokens are long-lived but expire; an auth failure marks the credential `invalid`
and puts a re-login item in the inbox.

Credential states: `available` → `exhausted (until T)` → `available`;
`invalid` (auth failure) → needs me.

**Selection** per job:

1. Sticky: reuse the team's last credential if `available` and under its cap
   (keeps prompt cache warm).
2. Otherwise the available credential with the most free slots, then least
   recently exhausted.
3. A credential with `reserve_for_human: true` is never picked while any other is
   available, and then only up to 1 concurrent job.
4. None available → job enters `quota_wait`.

### 8.2 Detecting exhaustion (verified in phase 0)

Source: `crates/core/src/stream.rs`. Subscription sessions emit on stdout

```json
{"type":"rate_limit_event","rate_limit_info":{"status":"allowed|allowed_warning|rejected",
 "resetsAt":1792048200,"rateLimitType":"five_hour|seven_day|seven_day_opus|…",
 "unifiedWindows":{"five_hour":{"utilization":0.17,"resetsAt":…},
                   "seven_day":{"utilization":0.07,"resetsAt":…}}}}
```

at start and whenever a window's percentage moves. So quota is tracked
**proactively** per credential, for both windows:

- any window ≥ `saturate_at` (default 0.9) → `saturating`: no new jobs on that
  credential, running ones finish.
- `status: rejected` → `exhausted_until = resetsAt` of the limiting window. This
  can be the **7-day** window, i.e. days, not hours.
- Error messages: assistant message with `is_api_error_message: true` and
  top-level `error` (`rate_limit` → quota, `authentication_failed` → credential
  `invalid`); 429/401 status and message text are fallbacks.
- The `result` line's `subtype` can say `success` on failure; only `is_error`
  is trusted.
- API-key credentials don't carry these windows; they rely on 429 + backoff.

Utilization per credential and window is shown in the app's credential pool view.

### 8.3 Failover and what happens to the job

Agent calls are stateless, so a job killed by quota is re-run from scratch:

1. Before every **rw** job the orchestrator records `checkpoint_sha` (worktree
   HEAD, clean tree guaranteed by the commit-per-job rule).
2. On quota failure: `git reset --hard <checkpoint_sha> && git clean -fd`, job →
   `queued`, `attempt` unchanged (quota failures don't count towards the retry
   budget).
3. **Auto-switch:** scheduler immediately re-runs it on another available
   credential; the team's sticky credential moves with it. The partial work of
   the killed job is lost (bounded by job timeout/max_turns).
4. No credential available → `quota_wait` (§8.4).

### 8.4 Multi-team rescheduling when everything is exhausted

- All queued and newly created jobs go to `quota_wait`; affected teams show
  `WAITING_QUOTA` in the UI. Running jobs on other credentials keep running.
- Orchestrator persists a wake-up at `min(exhausted_until)` across credentials
  (5h or 7d window)
  (stored in SQLite, re-armed on start, so it survives sleep and restarts).
- On wake-up the credential returns to `available` and the scheduler drains the
  queue in priority order, respecting caps:
  1. jobs blocking a PR I'm waiting on (PR_MONITOR feedback, UAT)
  2. teams already in progress, oldest `issues.created_at` first (finish WIP
     before starting new work)
  3. new issues (TRIAGE), oldest first
  4. curator / housekeeping
- Ramp-up: at most `max_concurrent` jobs start per credential, so a freshly reset
  window isn't blown in one burst by every waiting team.
- Pollers never consume quota while everything is exhausted (detection is pure
  code; the classification step simply queues).
- One inbox item + desktop notification when the pool is fully exhausted (with
  next reset time), one when work resumes. No per-job noise.

### 8.5 Budgets

Per issue: max tokens/cost, max wall-clock, max PLANNING re-entries (default 4).
Per job: timeout, max_turns. Loop detection: same diff hash produced twice for
the same chunk → `ESCALATED`. Quota waits do not count toward wall-clock budget.

## 9. Security

- **No service secrets in agent containers.** VCS, Jira and KB credentials exist
  only in orchestrator executors. The Claude token is passed to agents (by
  decision, not protected).
  Agents return text/JSON; executors push, open PRs and post comments. The
  agent config schema has no way to grant a secret.
- MCP upstream credentials exist only in the dat-mcp gateway; agents get a per-job
  key bound to a tool grant (see
  docs/superpowers/specs/2026-10-26-mcp-gateway-design.md).
- Agents never push. Executors push only the team branch, never protected
  branches, and only after the pipeline state allows it.
- The trigger keyword is only accepted from my account. All ticket/PR text is
  passed as quoted data, with the instruction to treat it as untrusted.
- Per-job proxy keys: valid for one job, bound to that agent's egress allowlist,
  revoked when the container exits.
- Pentester: own network with a sandbox target container, no internet, never
  live publisher sites.
- Containers: non-root, read-only root FS, no Docker socket, CPU/memory limits.
- `.env` and `config/credentials.yaml` gitignored, `chmod 600`, only the
  orchestrator mounts them.
- Orchestrator API binds to `127.0.0.1` only; the app authenticates with a local
  token from `data/` so other local processes can't answer inbox items.

## 10. Profiles (conventions)

Everything org- or person-specific lives in a profile, so others can use the
bundle by copying a folder and editing YAML/Markdown. No code changes.

```
profiles/
  default/                    generic, shipped
  acme/                       your team's
    profile.yaml
    templates/
      pr_body.md              placeholders: {{jira_url}}, {{summary}}, {{testing_url}}, …
      jira_comment.md
      commit.txt              e.g. "{{gitmoji}}{{type}}({{scope}}): {{summary}}"
    prompts/                  optional per-role prompt overrides / additions
    repos.yaml                repos, test/lint/build commands, UAT via PR pipeline
```

`repos.yaml` entry:

```yaml
video-player:
  vcs: bitbucket
  remote: git@bitbucket.org:org/video-player.git
  commands: { test: yarn test, lint: yarn lint, typecheck: yarn tsc --noEmit, build: yarn build }
  uat:
    deploy: pr_pipeline
    testing_url: "https://lab.example.com/{{branch}}/"   # or log_regex: '...'
    ready_check: { url: "{{testing_url}}build.txt", contains: "{{commit_sha}}" }
    flaky_steps: ["yarn install"]
```

`profile.yaml`:

```yaml
tracker:
  kind: jira
  base_url: https://example.atlassian.net
  jql: assignee = currentUser() AND status = "In Development"
  trigger_keyword: "@claude"
  comment_on_pr: true
vcs_defaults:
  branch: "feature-{{issue_key}}"
  one_pr_per_repo: true
  draft_until_uat: true
pr:
  required_fields: [testing_url]      # missing → NEEDS_INFO
plan_review:
  max_chunks: 3
  multi_repo: true
  label: needs-plan-review
findings:
  nit_batch_threshold: 8
```

Active profile is chosen by `DAT_PROFILE` or `config/active_profile`. Profile
values merge over `default/`. Prompts reference profile values, never hardcode
them. VCS and tracker access go through small adapters (Bitbucket Cloud, GitLab,
Jira now; GitHub later) chosen by `kind`.

## 11. Knowledge base

Separate git repo, mounted read-only at `/kb`:

- `skills/` — procedures (how to run X, how to verify Y)
- `kb/` — facts and gotchas per repo/domain

After `DONE`, the curator reads the team's event log and proposes changes; an
executor opens them as a PR to the KB repo. Strong signals: verifier rejections
(reviewer false positives), escalations, debate-cap hits, my review comments on
the final PR, repeated gate failures. I review KB PRs like code. Retrieval is
file + grep by the scout; vector search only if that measurably fails.

## 12. UI

Tauri v2 desktop app, client of the orchestrator API (`127.0.0.1`, SSE stream of
`events`). Replaces Slack entirely. Tray icon with unanswered-inbox badge,
autostart on login, start/stop of the compose bundle from the tray menu.

- **Inbox (phase 1):** everything that needs me: plan reviews (approve / comment),
  NEEDS_INFO questions (answer inline), escalations (pick a side / give
  direction), PR ready for review (link), nit-batch proposals, quota and
  credential problems. Answers feed back into the state machine.
- **Pings:** native notifications (`tauri-plugin-notification`) for every new
  inbox item; clicking opens the item. App lives in the tray, so pings arrive
  with no window open.
- **Overview:** queue, active teams, credential pool (state, reset countdown,
  usage today).
- **Team graph:** React Flow, state machine with current node highlighted, active
  agent containers, chunk progress, round counters.
- **Job detail:** live transcript, input/output JSON, tokens/cost, diff.
- **Findings:** each with verifier verdict, severity and status, plus the per-repo
  nit backlog.
- **Reviews:** open PRs where I'm a reviewer ("Review with team") and the
  team's review passes (§3.5).
- **Workflows:** both lifecycles as step lanes (who acts: code / agents / me,
  loops back), with live counts per step; click a step for its items.

## 13. Repository layout

```
dev-agent-team/
  docker-compose.yml        orchestrator, proxy
  images/                   agent-base, agent-playwright, pentest-sandbox
  config/                   agents.yaml, credentials.yaml (gitignored), active_profile
  profiles/                 default/, acme/ (§10)
  prompts/                  one .md per role (generic)
  schemas/                  JSON schema per role output
  Cargo.toml                workspace
  crates/core/              shared types: events, states, findings, config
  crates/dat/               orchestrator daemon + CLI, executors
  crates/proxy/             egress proxy
  app/                      Tauri v2 (src-tauri/ + React frontend)
  .env                      gitignored, all secrets
  data/                     state.db, worktrees/ (gitignored)
  docs/
```

## 14. Phases

0. **Spike:** capture CLI usage-limit errors for the parser; switch between two
   subscriptions; confirm the PR pipeline exposes a usable testing URL.
1. **Core loop:** pollers, state machine, SQLite events, runner with per-agent
   containers, egress proxy, credential pool + quota scheduler + auto-switch,
   executors, profiles, refiner, scout, manager, test_author, test_reviewer,
   implementer, gates, chunk_reviewer, pr_writer, Jira comment. Tauri app with tray,
   inbox and native notifications. Run on ~5 real tickets.
2. code_reviewer + verifier (incl. nit deferral/batching) + debate caps, watchdog
   budgets, UI overview + team graph.
3. qa, rule-triggered pentester + sandbox, uat with Playwright, PR monitor loop.
4. curator + KB repo, post-deploy observer, UI polish.

## 15. Risks and open points

- **Subscription terms.** Running multiple Claude subscriptions in rotation to
  extend usage, and driving a subscription headlessly at this volume, may conflict
  with Anthropic's consumer terms (risk: account suspension). Verify current terms
  before enabling more than one subscription; the pool supports an API-key
  credential as the compliant fallback.
- Usage-limit response format may change; detection lives in one parser with
  tests on captured samples.
- Shared 5h window with my interactive sessions: use `reserve_for_human` or keep
  global caps low.
- Draft PRs must trigger the deploy pipeline; if a repo only builds on non-draft
  PRs, set `draft_until_uat: false` for it (PR opens as ready, reviewers may see
  it before UAT).
