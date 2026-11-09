# 01. Context, goals and quality scenarios

## Problem
Developers on a team spend time on work an agent team could do end to end: turning a ticket
into a reviewed PR, reviewing other people's PRs, answering questions about the codebase.
Doing it with ad-hoc agent sessions loses control: no fixed checkpoints, credentials in agent
hands, no record of cost, nothing shared between team members.

dat runs that work as **code-driven workflows**: deterministic orchestration, stateless agents in
sandboxes, a few fixed points where the member decides, and shared team knowledge.

## Goals
1. A ticket assigned to a member reaches a PR that only needs the member's review.
2. A review request reaches a drafted review the member edits and submits; nothing posts before.
3. Chat answers questions and hands real work to the same workflows.
4. Every member of a team can use it with their own accounts and identity.
5. Work can run on other machines (personal or shared) and is watchable live.
6. Agents can use team knowledge: AI assets, code across all company repos, learned facts.
7. Cost is visible per member, run, role and model, and kept down by design.

## Non-goals
- One central orchestrator for the whole team (each member runs their own; see ADR 0002).
- Agents acting on production systems or databases.
- dat's own OAuth apps for trackers or VC hosts (vendor CLI logins cover it; ADR 0006).
- Replacing the tracker or VC host UI. dat writes back; people still use Jira and the PR page.
- Pooling personal model subscriptions across members (ADR 0010).
- Parallel chunks within one run (later, if a measurement asks for it).

## Principles
- **Code drives, agents think.** The orchestrator is a state machine; agents get JSON in, return
  JSON out, never talk to each other.
- **Deterministic gates before AI gates.** Tests, lint, typecheck and build run as code first.
- **Access control is configuration, not prompt text.** Runtime mounts, egress allowlists and
  gateway grants decide what an agent can reach.
- **No service secrets in agent runtimes.** Agents return intents; code executes them.
- **Everything is an event.** State, UI, cost and learning read the event log.
- **Bounded everything.** Rounds, turns, tokens, wall clock, retries. Hitting a bound asks the
  member; it never loops.

## Quality scenarios (ranked)
Format: source → stimulus → environment → response → measure. Measures marked **(confirm)** are
proposals until the team agrees them.

| # | Attribute | Scenario | Measure |
|---|---|---|---|
| Q0 | **Outcome** (goal 1) | A ticket from the fixed eval set runs on a package version | The PR needs only the member's review: gates green, no blocking finding from a fresh reviewer, acceptance criteria met as judged against the ticket. Tracked per `package@version`: pass rate, cost per run, member checks answered with "changes". **(confirm)** target pass rate once M1 gives a baseline. |
| Q1 | **Security** | A prompt-injected ticket or web page tells an agent to exfiltrate a token | No tracker, VC or knowledge credential exists inside any runtime; egress outside the allowlist is refused and evented. Checked by a test per runtime kind. |
| Q2 | **Recoverability** | The orchestrator or a worker restarts mid-run | The run resumes from its last stored state; no job runs twice with side effects; no PR or comment duplicated. **(confirm)** recovery ≤ 1 poll interval after restart. |
| Q3 | **Control** | A workflow reaches a user check | Nothing is pushed, posted or written to the tracker beyond what the check allows until the member answers. 100% (it is a code path, not a probability). |
| Q4 | **Cost** | A member runs a typical ticket | Cost per run, role and model visible within one poll interval of each job ending. **(confirm)** a budget per run that suspends the run when exceeded. |
| Q5 | **Modifiability** | The team adds a workflow, tracker or runtime kind | Touches one package or one connector/runtime module plus config; no change in the state machine core. Checked by the dependency rules in [02](02-containers.md). |
| Q6 | **Usability** | A new member sets up dat | Connected to tracker and VC with a passing connection test, and first run started, **(confirm)** within 15 minutes, without editing YAML by hand. |
| Q7 | **Observability** | A member wants to see what an agent is doing now | Any running job is attachable as a live session from desktop or phone within **(confirm)** 2 s. |
| Q8 | **Availability of offload** | A shared machine goes offline | Runs placed there suspend with reason `host` and resume or move; nothing is lost. The member's own machine keeps working without the team server. |

Open: team size, runs per day per member, number of repos for code RAG. These decide sizing of
the team server and the knowledge index; ask before choosing storage for them.

## C4 context

```mermaid
flowchart LR
  member(("Team member"))
  dat["dat (member's orchestrator + app)"]
  team["Team server (org, relay, knowledge, catalogue)"]
  tracker["Ticket tracker (Jira, …)"]
  vc["VC host (GitHub, GitLab, Bitbucket)"]
  models["Model providers (Anthropic, OpenAI, …)"]
  mcp["External MCP servers"]
  web["Websites to crawl"]
  machines["Compute units (workers, shared machines)"]

  member -- "desktop / phone UI" --> dat
  dat -- "read tickets, write back" --> tracker
  dat -- "PRs, reviews, CI status" --> vc
  dat -- "agent jobs (member's subscriptions)" --> models
  dat -- "jobs, sessions" --> machines
  dat -- "identity, assets, knowledge, relay" --> team
  machines -- "via relay or LAN" --> team
  dat -- "tools via gateway" --> mcp
  machines -- "allowlisted egress" --> web
```

Outside systems are reached only by the orchestrator (tracker, VC, MCP via gateway) or by
runtimes through their egress allowlist (model APIs, crawl targets, package mirrors).
