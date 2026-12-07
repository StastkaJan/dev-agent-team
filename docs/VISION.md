# dev-agent-team — Vision

Status: draft, 2026-11-09. Target picture for the refactor. Each part lists what exists and what
is missing; "Today" paths refer to the `main` branch, where the previous code and docs remain.

## Picture

```
                         ┌───────────── each member's orchestrator ─────────────┐
 work sources            │                                                      │   outputs
 ticket connectors ──┐   │  workflows (packages) ◄──► user checks               │
 review requests ────┼──►│     ▲     │              · plan approve              ├──► VC connectors
   (from VC)         │   │     │     │              · local code review        │    (PR, comments)
 Chat ───────────────┘   │   Chat    │              · remote code review       │──► ticket connectors
   (starts runs,         │  (creates │              + interruptions            │    (write-back)
    creates workflows)   │  workflows)             (questions, escalations,    │
                         │           ▼              CI failures, waits)        │
                         │  sandboxed runtimes: repo · own-site crawl ·        │
                         │                      web crawl  (+ MCP, egress)     │
                         └───────────┬───────────────────────┬──────────────────┘
                                     │ runs on               │ agents ask (MCP via gateway)
                                     ▼                       ▼
         compute units: this PC · personal workers ·   knowledge server (team, remote):
         shared team machines (tmux, attachable)       AI assets · company code RAG · kb facts

 accounts (tested, with status): trackers · VC · MCP · knowledge server
 model subscriptions: unchanged (per member, rotation, quota waits)
 team layer: shared settings · workflow catalogue · shared machines · org admin
 observability: event log · usage & cost per member     plumbing: update · cleanup · doctor
 UIs: desktop · mobile (same parts)
```

Principles: code drives, agents think; deterministic gates before AI
gates; corrections become checks before prose (ADR 0024); no service secrets in agent runtimes;
everything is an event; bounded everything.

## Parts

### 1. Ticket connectors
Bring work in (assigned or `@claude`-tagged tickets → one normalized issue) and write back
(comments, questions, status, PR link). One named, tested account per tracker; credentials stay
with the orchestrator; no flow logic.
- Today: `crates/dat/src/tracker.rs` (Jira via token or `acli`, local sandbox).
- Missing: connection model with test + status; more trackers (GitHub Issues first, cheap).

### 2. Workflows
How work becomes a change: roles, order, bounds, and which user checks apply. Versioned packages
(`team`, `light`, installed, chat-made); a deterministic state machine runs them; agents
return intents, code executes them.
- Today: `flow.rs`, `review.rs`, `packages.rs`, `prompts/`, `schemas/`, `IssueState` in `crates/core`.
- Missing: issue/review tracks split; one suspend/resume for quota/host/escalation; a route per
  run (picked at triage, promoted on evidence); explicit transition table; user checks declared
  by the package, not hard-coded.

### 3. User checks
Planned checkpoints in order — plan approve, local code review (before push), remote code review
(on the PR) — plus interruptions (missing info, escalations, CI failures, host waits). All land in
one "Needs you" inbox with the same approve / request changes / stop actions, also answerable in
Chat.
- Today: `PLAN_REVIEW`, `LOCAL_REVIEW` (`review_before_pr` flag), `PR_READY`/`PR_MONITOR`, inbox
  kinds in `App.tsx` `InboxCard`.
- Missing: checks configurable per package; inbox card as a kind → actions table.
- Reviewing agent code: the member reviews intent, the criterion → test → code trace, tests and
  rule-based `must-read` hunks; verified findings and an evidence pack cover the rest
  ([parts/review.md](parts/review.md), ADR 0018).

### 4. Chat
Conversational entry point without a ticket. Development or testing asked for in chat starts a
normal workflow run (same runtimes, checks, VC output) and shows its progress in the
conversation. Chat can author new workflows: write a package, `package-check` it, install only
after the user approves, publish to the team catalogue. Chat uses tools (knowledge, MCP servers,
read-only dat tools) and can debug dat itself: why a run is stuck, why a ticket wasn't picked up,
why a job or gate failed; fixes it proposes (retry, move, re-run, new package version) need the
member's confirm.
- Today: `chat.rs`, Chat tab, skills menu, `dat package-new` / `package-check`.
- Missing: start/follow a run from chat; answer checks in chat; author + approve + publish flow;
  dat debug tools.

### 5. Sandboxed runtimes
Isolated places where agents work: own files, tools, egress allowlist, limits. Each kind declares
what it provides so a workflow asks for capabilities, not mechanics.
- Repository: worktree + docker compose box + gates. Today: `stack.rs`, `boxshell/`, `runner.rs`,
  `gates.rs`, `crates/proxy`, `crates/mcp-gateway`.
- Own-site crawl and web crawl: sandboxed browser, allowlisted. Missing entirely.

### 6. Compute units
Paired machines that take offloaded work. Orchestrator stays on the member's machine. One daemon
per machine owns tmux sessions; every offloaded task (job, gate, runtime, shell) is a named session
that survives disconnects and can be attached from desktop or phone. Machines get only what the
runtime needs, never tracker/VC credentials.
- Today: two systems — worker daemon (`worker/`, jobs, not tmux) and `dat remote serve`
  (`crates/remote`, tmux terminals); relay in `crates/relay`.
- Missing: worker jobs inside tmux sessions (first step); later one daemon, one pairing, one
  "Machines" list.

### 7. VC connectors
Take results out (push, PRs, review comments, CI status, review feedback) and feed the review
track (PRs where the member is reviewer). Named, tested accounts; repos find their connector from
the git remote.
- Today: `vcs.rs` (Bitbucket, local), `hosted_vcs.rs` (GitHub, GitLab), `executor.rs`,
  `config::provider_token`.
- Missing: Bitbucket inside `Hosted`; one auth resolution (secret → vendor CLI → actionable
  error); `connections:` in the profile; whoami + scope test before runs; repo picker in the GUI.

### 8. Knowledge server (connector)
A remote team server holding everything knowledge-related; agents ask it while they work.
- AI assets: skills, agent definitions, prompts, hooks, MCP configs, workflow packages — one
  manifest format (name, version, kind), versioned like packages.
- Code knowledge: RAG over all company repos, plus learned kb facts and gotchas.
- Access: the server is an MCP server; agents use its tools only through the gateway; the server credential is a member
  token held by the gateway, never by the agent. A run records which assets and versions it used.
- Trust split: skills, prompts and facts may be fetched on demand by the agent; hooks and MCP
  configs execute code, so dat applies them at job start from approved/signed versions — never
  agent-fetched mid-job.
- Indexing runs on the team server with a read-only indexing account (or on a compute unit with a
  short-lived token from it); results filtered by each member's VC access (ADR 0014).
- Today: `skills/` (chat loads it and repos' `.claude/skills`; pipeline jobs get neither), `prompts/`,
  `/refs/<repo>` git dirs. No `kb/`.
  Vector search was a non-goal before; it is a goal now.
- Missing: the server itself, the asset manifest, MCP tools (`search_assets`, `get_asset`,
  `search_code`, …), indexer, egress rule (runtimes reach it only through the gateway).

### 9. Accounts and connections
Trackers, VC, MCP servers and the knowledge server share one model: named account, auth via
secret store or vendor CLI login, a test (whoami + scopes), a status chip. Model subscriptions stay
as today.

## Borrowed ideas
Both Apache-2.0; we take ideas (and EGM's skills as assets), not their runtimes. Notes from their
READMEs only, code not reviewed.

### TokenEconomizer (github.com/microsoft/TokenEconomizer) — cost
Built natively, not as the plugin: its state lives in `~/.tokeneconomizer` on one machine, while
dat agents are stateless containers. Its learned state (facts, tool stats, judge prompt) is shared
through the knowledge server, so the whole team learns once.
- Micro-skills (repo facts injected after 3 confirming sessions) → part 8: learned per-repo facts
  as knowledge-server content, shared by the team; 3 confirmations from distinct sources.
- Tool pruning → part 5: roles already have explicit tool lists; the gain is MCP tools — each
  role keeps a base set, and the gateway hides only MCP extras the role never used in past runs.
- Failure-loop judge (redirect note, never stops a turn) → runner: a soft step before the hard
  bounds (`OutOfTurns`, max rounds) so fewer runs escalate. Cheap model; its cost shows in Usage.
- Gate: measure first. Sandbox e2e with and without the judge, compare per-job cost and pass rate.
  Keep it only if it saves more than it spends.

### Elephant-Goldfish Model (github.com/google/elephant-goldfish-model) — design first
Elephant drafts a spec with full context, fresh-context goldfish reviewers check it, the user
approves. dat agents are already stateless, so reviewers are goldfish by default; what EGM adds is
the spec as a document and drift checking.
- Brainstorm → draft → goldfish review loop → resolve → part 2: a "design-first" workflow package
  for big tickets; part 3: plan approve approves the spec instead of the chunk list.
- Drift report → part 3: a check before local code review (diff vs approved spec), shown in the
  review screen.
- Its skills → part 8: AI assets; Chat (part 4) can use them nearly as-is for brainstorming and
  drafting.
- First step: load the skills into Chat; then the design-first package.

## Team layer
For every team member. Each member keeps their own orchestrator, accounts, inbox and identity on
PRs. Shared: profiles/settings and repo list, workflow and AI-asset catalogue (knowledge server),
shared machines with per-member admission and usage, org admin (members, machine tokens, scopes,
audit).
- Today: `crates/org`, `crates/relay`, profiles.
- Not planned: one central orchestrator holding everyone's credentials.

## UI
Navigation by intent: Needs you · Runs · Start (Tickets, Reviews) · Chat · Terminals | Usage ·
Settings (Workspace, Connections, Subscriptions, Packages + Workflows, Machines, Remote). Hash
routes (`#/runs/KEY`) for back button and deep links; desktop and mobile share routes. Stay on
Tauri + React.

## Build order
`main` is refactored in place in steps E0–E4 with exit checks and done targets; the rest
waits for evidence (ADR 0025, order in ADR 0027): see [roadmap.md](roadmap.md). Details per
part: [docs/README.md](README.md).
