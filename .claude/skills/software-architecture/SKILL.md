---
name: software-architecture
description: System-level software architecture for web apps, client sites, browser/multiplayer games on Cloudflare Workers/Durable Objects, CLIs, Rust daemons/gateways and LLM-agent systems - quality attributes and trade-offs (scenarios, utility tree, ATAM-lite, fitness functions), modular monolith vs microservices vs serverless/edge, module and service boundaries (information hiding, connascence, bounded contexts, context maps, Event Storming), layered/hexagonal/clean/onion vs vertical slices, event-driven architecture, messaging, outbox, sagas, CQRS at system level, API design and versioning, distributed-systems failure rules (timeouts, retries, backoff, idempotency, backpressure), SLOs and error budgets, observability, threat modelling (STRIDE), ADRs, C4, arc42, design docs/RFCs, evolutionary architecture, technical debt, Conway's law and team topologies, cost, and agent/LLM system architecture (workflows vs agents, MCP, agent-friendly codebases). Distills Parnas, Conway, Brooks, Shaw & Garlan, Bass/Clements/Kazman, Kruchten, Fowler, Tilkov, Newman, Ford & Richards, Parsons, Hohpe, Brown, Nygard, Cockburn, Martin, Bogard, Evans, Vernon, Brandolini, Dahan, Richardson, Skelton & Pais, Ubl, Orosz, Majors, Google SRE, Brooker, Vogels, Shostack, Stripe/Leach, Google AIP, Cloudflare, Anthropic, Horthy, DORA, and the microservice, erosion, ADR and LLM-architecture studies plus critics (Spolsky, DHH, Hightower, Three Dots Labs). Use for "software architecture", "system design", "how should I structure this app/system", "monolith or microservices", "should I split this into services", "serverless or not", "hexagonal", "clean architecture", "ports and adapters", "vertical slices", "ADR", "C4", "architecture diagram", "design doc", "RFC", "event-driven", "message queue", "saga", "outbox", "bounded context", "DDD strategic", "scalability", "will this scale", "API versioning", "retries/timeouts", "SLO", "threat model", "architecture review", "tech debt", "evolve the architecture", "agent architecture".
argument-hint: "[decide|design|review|evolve|document]"
---

# Software architecture

Core idea: **the simplest architecture that meets the actual quality attributes, with the hard-to-reverse decisions written down and the boundaries checked by machines.** Architecture is the important, expensive-to-change decisions (Johnson/Fowler). Everything is a trade-off and the why matters more than the how (Ford & Richards). Default to one deployable with strong internal modules (Fowler MonolithFirst; Newman; DHH; Vogels). Distribution is a cost you pay for a named reason (Deutsch fallacies).

Detail: `references/people.md` (who said what), `references/patterns.md` (styles, failure rules, messaging, API versioning, agent patterns, glossary). KB: `C:\Users\martin\Desktop\projects\software-architecture-kb\` (cheatsheet, checklists, debates, templates: ADR, design doc, C4, threat model, fitness functions, AGENTS.md block). Notes: `C:\Users\martin\Desktop\projects\research_notes\Software architecture\` (`_synthesis.md`, `expert_skills.md`). Report: `C:\Users\martin\Desktop\projects\reports\Software architecture.md`. If you change a rule here, update the KB too.

Siblings, don't duplicate:
- `code-design`: inside a module (functions, types, DDD tactical: aggregates, value objects). This skill: between modules, processes and services.
- `databases`: which store, transactions, outbox table, idempotency keys, migrations. This skill decides *where* data lives and how consistency crosses boundaries; that one implements it.
- `agentic-engineering`: the working loop and harness. This skill supplies the architecture block for AGENTS.md and the fitness functions for the check command.
- `ponytail`: smallest change. This skill never adds a layer, service or broker without a quality attribute that needs it.
- Plugin `engineering:architecture`: formats an ADR with an options table. Use it after `decide`/`document` here, when you want its layout. Plugin `engineering:system-design`: generic requirements → design → scale walkthrough (interview style). Use it for a broad first pass; use this skill for the small-team defaults, the failure rules, the agent rules and the review checklist.

## Inputs (gather first)
- What exists: read README, ARCHITECTURE.md/AGENTS.md, `docs/adr/`, the deploy config (wrangler.toml, Cargo workspace, docker-compose). **Extend the existing structure; never propose a rewrite first** (Spolsky; Newman strangler fig).
- Real numbers: users, requests/s, data size, latency target, uptime need, budget/month, team size (often 1 + agents), deadline. **Ask; never invent "millions of users"** (Bass: scenarios need measures).
- Platform constraints: Cloudflare (Workers, DO, D1, Queues), Supabase/Postgres, single Rust binary, static hosting.

## Modes

### `decide`: one architecture choice ("monolith or microservices", "queue or not", "serverless?", "which pattern")
1. **State the decision and why now.** Is it a one-way door (data of record, public API, auth/tenancy, trust boundary, platform) or reversible? Reversible → pick the simplest, note it in one line, move on (Vogels "few one-way doors"; Hohpe options).
2. **Write 3-6 quality attribute scenarios** (source, stimulus, environment, response, measure) and rank them by importance × difficulty: a one-page utility tree (Bass/Clements/Kazman; ATAM). Example: "Player reconnects mid-match → state restored ≤ 2 s, no lost moves."
3. **List 2-3 real options, always including the simplest** (one process / one Worker / one table / a cron).
4. **Score each against the top scenarios plus cost and operational load.** Name the trade-off point: which attribute each option sacrifices (ATAM; Ford & Richards first law; Vogels cost as NFR).
5. **Default rules:** modular monolith unless a named disintegrator applies: different scaling, fault isolation, security boundary, very different change rate, or separate teams needing independent deploys (Ford/Richards *Hard Parts*; Newman). Integrators pull back together: shared transactions, tight workflow, shared code, related data. No microservices without fast provisioning, monitoring and automated deploys (Fowler 2014).
6. **Write an ADR** (KB `templates\adr.md`): context, drivers, options, decision, consequences including cons, and a **Confirmation** line saying which check proves it holds (Nygard; MADR 4). LLM-drafted rationale is one-sided: add the cons yourself (Zhou et al. 2025).

### `design`: new system or major feature
1. **Frame** goals and **non-goals** (Ubl). Non-goals stop scope creep.
2. **Quality scenarios** as in `decide` step 2.
3. **Find boundaries:** list the domain events of the main flows in past tense ("RoomCreated", "MovePlayed", "InvoicePaid"); mark where vocabulary or owner changes = bounded contexts (Brandolini; Evans). List the decisions likely to change (provider, rules, storage): each gets a module that hides it (Parnas).
4. **Pick the style** (`references/patterns.md`): web app → modular monolith with feature slices (Bogard), two layers (domain vs I/O) and ports only where you'd fake I/O in tests (Three Dots Labs); Cloudflare game → stateless Worker + **one Durable Object per room/match**, never a global singleton (Cloudflare rules); Rust daemon → one binary, workspace crates per context with enforced dependency direction; agent system → see "Agent systems" below.
5. **Draw C4 context + container** (people, system, external systems; then deployable units and stores with protocols). Components only where they help. As code next to the source (Brown; KB `templates\c4-example.md`).
6. **For every arrow that crosses a process/network:** timeout, deadline, retry owner, idempotency, what happens when it is down (Deutsch; Brooker; SRE). Cross-boundary writes → outbox + idempotent consumer; multi-step → saga with compensations (Richardson; `databases`).
7. **Threat-model the container diagram:** 4 questions + STRIDE per arrow/store (Shostack; KB `templates\threat-model.md`).
8. **Operate:** 1-3 SLOs on the user journeys that matter + error budget policy; one wide structured event per request (SRE; Majors); monthly cost estimate per option (Vogels).
9. **Write it down:** mini design doc (1-3 pages, KB `templates\design-doc.md`) if the work spans weeks or has real alternatives; ADRs for the one-way doors. Skip the doc if the solution is unambiguous (Ubl).
10. **Guard it:** add fitness functions to the check command (dependency rules, no cycles, latency/bundle budget) (Ford/Parsons/Kua; KB `templates\fitness-functions.md`).

### `review`: "architecture review", "is this design OK", "will this scale"
Report findings ranked by cost-if-wrong, each with location, the rule, its source and the smallest fix:
1. **Unmet or unstated quality attributes:** no scenarios, invented scale, 100% targets (Bass; SRE).
2. **Needless distribution:** services/queues/functions without a named disintegrator; services that deploy together or share a DB (distributed monolith: Newman; Taibi smells; Segment).
3. **Failure handling:** missing timeouts/deadlines, retries at several layers, no jitter/budget, retried non-idempotent writes, dual writes (Brooker; SRE; Richardson).
4. **Boundaries:** cycles, cross-context imports, shared "User" god-model, strong connascence (meaning, timing) across a network (Parnas; Evans; Page-Jones).
5. **Over-engineering:** layers or ports with one implementation, struct copying, framework-hiding indirection (Three Dots; Bogard; Spolsky).
6. **Security:** STRIDE gaps on trust boundaries; agent with private data + untrusted input + exfiltration path (Shostack; Willison).
7. **API evolution:** breaking changes without a version, no deprecation window, accidental contracts (Stripe; AIP-180; Hyrum).
8. **Operability and cost:** no SLO, metrics only, unknown cost per request (Majors; Vogels).
9. **Docs/guards:** one-way doors without ADRs, diagrams stale, no dependency check in CI (Nygard; Li et al. 2022 erosion).
Use `engineering:code-review` / `code-design` `review` for code-level issues.

### `evolve`: tech debt, erosion, split or merge, migrate
1. **Name the pain with evidence** (deploy friction, change touching many modules, incidents, cost). Classify debt: prudent/reckless × deliberate/inadvertent; pay the debt whose interest you are paying now (Fowler quadrant).
2. **Revisit at each order of magnitude** of load or team, not before (Vogels).
3. **Never big-bang.** Strangler fig: route one slice to the new module/service, compare, then cut over; branch by abstraction inside the code (Newman).
4. **Split** only along a disintegrator; first make it a clean module in-process, then extract (Fowler: only well-modularised monoliths split well). **Merge** services that always change, deploy or answer together (Segment; Vogels; Prime Video).
5. **Add a fitness function before the refactor** so the new boundary can't erode (Ford/Parsons; Li 2022).
6. **Supersede the old ADR**, don't edit it (Nygard).

### `document`: ADR, C4, design doc, ARCHITECTURE.md
- **ADR:** for every hard-to-reverse decision; skip for bug fixes, minor upgrades, config, implementation details (wshobson ADR skill). 1-2 pages; `docs/adr/NNNN-title.md`; statuses proposed/accepted/rejected/deprecated/superseded; never edit an accepted one (Nygard; MADR). Use plugin `engineering:architecture` if the user wants its table layout.
- **Design doc / RFC:** context and scope, goals/non-goals, design, alternatives considered, drawbacks, risks, cross-cutting (security, privacy, observability, cost), unresolved questions (Ubl; Rust RFC; Monzo via Orosz).
- **C4:** context + container always, component on demand, code never by hand (Brown).
- **ARCHITECTURE.md:** bird's eye, codemap ("where's the thing that does X"), invariants stated as absences, boundaries, cross-cutting; short; names not links (matklad). Paste the rules part into AGENTS.md (KB `templates\agents-md-architecture.md`).
- arc42 only if a client asks for formal docs (Starke & Hruschka).

## Agent systems (any mode, when the system contains LLMs)
- **Workflow before agent:** single call → prompt chain → routing → parallel → orchestrator-workers → evaluator-optimizer → open agent loop only when steps can't be predicted; loop has max iterations, sandbox, human checkpoint (Anthropic "Building effective agents").
- **Own the loop:** your prompts, your context window, your control flow; no framework that hides them (Anthropic; Horthy factors 2, 3, 8).
- **State as an event log; agent step as a reducer** over it, persisted in your store, so runs pause, resume and replay (Horthy factors 5, 6, 12).
- **Small focused agents** with few, well-described tools; tool output parsed and validated like any untrusted input (Horthy 4, 10; Anthropic ACI; `code-design` parse-don't-validate).
- **MCP server = adapter** around a core you also call from CLI/HTTP; keep logic out of it; the 2026-07-28 protocol is stateless, so long work uses the Tasks extension or your own job store (MCP architecture).
- **Lethal trifecta is an architecture boundary:** split private-data, untrusted-input and outbound-network capabilities into separate roles/processes (Willison via `agentic-engineering`).

## Agent-friendly codebase (system level)
- One clear pattern per concern; agents copy what they see ("the architecture is part of the prompt": Dodds).
- Modules sized to one context window; feature slices keep a change in one folder (Bogard; Team Topologies cognitive load).
- Codemap + invariants in ARCHITECTURE.md; enforced dependency rules in the check command so a boundary violation fails the agent's loop (matklad; dependency-cruiser/import-linter/cargo-deny).

## What agents get wrong (check your own output)
- Propose microservices, Kafka, Kubernetes, or a clean-architecture folder tree for a solo app (Fowler; DHH; Three Dots).
- Invent scale and quality targets instead of asking (Bass).
- List many options and pros, few cons (Zhou et al. 2025: precision ~0.27).
- Add a network hop without timeout, retry owner, idempotency (Deutsch; Brooker).
- Dual-write DB + queue; trust exactly-once delivery (Richardson).
- Global singleton Durable Object; state only in memory (Cloudflare).
- Write ADRs after the fact as "accepted" with no alternatives (ICSA 2026 listing).
- Break module boundaries in small diffs because nothing checks them (Li et al. 2022).

## Review checklist (pass/fail)
- [ ] 3-6 ranked quality scenarios with measures; real numbers from the user.
- [ ] Simplest style that meets them; each split names its disintegrator.
- [ ] Modules follow domain/change boundaries; no cycles; dependency rules in CI.
- [ ] One-way doors have ADRs with options, cons and a confirmation check.
- [ ] Every network boundary: timeout, deadline, single retry layer, jittered backoff + budget, idempotency.
- [ ] Outbox + idempotent consumers for cross-boundary writes; sagas compensate.
- [ ] APIs additive within a version; breaking changes versioned with a deprecation window.
- [ ] Four questions + STRIDE done on the container diagram; no lethal trifecta.
- [ ] SLO + error budget policy; wide events; cost per month estimated.
- [ ] C4 context + container current, as code.
- [ ] Agent parts: workflow before agent, owned loop/state, stop conditions.
