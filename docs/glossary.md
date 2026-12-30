# Glossary

| Term | Meaning |
|---|---|
| **Member** | One person on the team using dat. Has their own orchestrator, accounts, inbox and identity on PRs. |
| **Orchestrator** | The `dat serve` daemon on a member's machine. Deterministic code that advances runs, holds credentials, writes the state store. |
| **Run** | One piece of work going through a workflow: from a ticket (issue track), a review request (review track) or a chat request. Identified by a key (`ABC-12`, `repo#41`, `chat-…`). |
| **Track** | Which pipeline a run follows: `issue` (ticket → PR) or `review` (someone else's PR → drafted review). |
| **Workflow** | The definition of how a run proceeds: roles, order, bounds, which user checks apply. Shipped as a package. |
| **Package** | A versioned bundle of a workflow: manifest, prompts, output schemas, role config. Built in (`team`, `light`) or installed. A run pins its package version. |
| **Route** | How much agent effort a run gets: `quick`, `standard` or `full`. Picked at triage within what the package and team floor allow; code only ever promotes it to a heavier one (ADR 0022). |
| **Engine** | How a route runs: `team` (many roles, chunks; `full`) or `single-agent` (one lead role; `quick`, `standard`). |
| **Role** | One kind of agent job with its own prompt, schema, model (exact ID), effort, mount mode, tools, MCP grants, skills and limits (refiner, scout, manager, plan_reviewer, implementer, reviewer, …). |
| **Skill** | A versioned text asset (SKILL.md + files) with the rules one role applies. Its description goes into the job's input and its body is read on demand; pinned per run. |
| **Job** | One agent call: JSON in, JSON out, in a fresh runtime. The unit of cost and of offloading. |
| **State** | Where a run is in its track (`TRIAGE`, `PLANNING`, `CHUNKS`, …). Stored, evented, shown in the UI. |
| **Suspension** | A paused run with a reason (`quota`, `host`, `escalation`) and the state it resumes into. One mechanism for all waits. |
| **User check** | A planned stop where the member decides: plan approve, local code review, remote code review. |
| **Interruption** | An unplanned stop that needs the member: missing info, escalation, CI failure, host wait. |
| **Risk tier** | Where a hunk lands in local review: `must-read` (rule-matched risk, must be opened before approving), `skim`, or `skip` (tool-verified mechanical). |
| **Trace** | Acceptance criterion → test → code hunks for one run; gaps are flagged and untraced hunks become `must-read`. |
| **Evidence pack** | Gate output, red → green, mutation results, screenshots and samples attached to a review. |
| **Inbox ("Needs you")** | The list of open user checks and interruptions. |
| **Gate** | A deterministic check run as code (test, lint, typecheck, build). Gates run before any AI review. |
| **Effect** | Something the orchestrator must do outside the state DB (start a job, open a PR, comment, clean up). Written to the `effects` outbox in the same transaction as the state change, then executed once by key. |
| **Intent** | What an agent asks code to do on its behalf (open a PR, post a comment). Executed by the orchestrator with its credentials. |
| **Runtime** | An isolated environment a job runs in: files, tools, egress allowlist, limits. Kinds: repository, own-site crawl, web crawl. |
| **Box** | A repository runtime that also runs the project's docker compose stack. |
| **Compute unit (machine)** | A machine that runs runtimes and sessions: this PC, a personal worker, a shared team machine. |
| **Session** | A named tmux session on a compute unit. Every offloaded task is one; members can attach to it. |
| **Connector** | Adapter to an outside system: tracker, VC host, knowledge server. |
| **Connection** | A named, tested account a connector uses (`jira`, `bitbucket`, …), with auth and status. |
| **Model subscription** | A Claude/Codex login or API key agents run on. Per member, rotated, quota-aware. |
| **Prefetch** | MCP tool results the gateway fetches at job start for a role and writes into `/job/input.json` (`mcp_prefetch`). |
| **Nit backlog** | Per-repo list of verified nits not fixed in their run; at a threshold the inbox proposes one cleanup issue. |
| **Feature** | What a member's profile turns on: `coding`, `reviews`, `chat` (`main`'s app packages). |
| **MCP gateway** | Process that gives agents MCP tools while holding the tools' credentials itself. |
| **Egress proxy** | Per-job network allowlist for runtimes, and a read-only mirror of the private registries a repo declares. Target, not built: injects the model credential and refuses foreign keys; every registry through the mirror, cached. |
| **Knowledge server** | Team-level remote service with AI assets, code RAG and learned facts. Reached by agents only through the MCP gateway. |
| **AI asset** | A skill, agent definition, prompt, hook, MCP config or workflow package, with a manifest and version. |
| **Team server** | The shared services a team runs: org (members, tokens, audit), relay, knowledge server, catalogue. |
| **Relay** | Service that connects members' apps and machines across networks without opening ports. |
| **Profile** | Team or member conventions: branch names, PR sections, tracker queries, review rules, repo list. |
| **Event** | An append-only record of something that happened. The current state lives in `runs`; events are its history, committed in the same transaction (ADR 0011). UI timelines and learning read events; cost reads `usage`. |
| **Guardrail** | A check in a repo (lint, dependency rule, type, test) that makes an agent mistake impossible or fail loudly, with a message naming the fix. Preferred over prose rules (ADR 0024). |
| **Feature map** | Per-repo list of user-visible features with where and how to reach them; shared vocabulary for UAT, screenshots and chat. |
