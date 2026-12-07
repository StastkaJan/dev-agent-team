# Patterns reference (software-architecture skill)

Sources in `C:\Users\martin\Desktop\projects\research_notes\Software architecture\`. Each line credits its source.

## Styles: when to use (small team defaults)
| Style | Use when | Avoid when | Source |
|---|---|---|---|
| Modular monolith (one deployable, strong modules) | Default for new apps, 1-10 devs, unclear domain | Separate teams need independent deploys | Fowler MonolithFirst; Newman; DHH |
| Feature/vertical slices inside it | CRUD-heavy apps, features change independently | Rich shared domain rules (then add a domain module) | Bogard |
| Hexagonal / clean core | Real domain logic, several entry points (HTTP, CLI, MCP, queue), I/O to fake in tests | CRUD, short-lived, CLIs, libraries | Cockburn; Martin; Three Dots |
| Two layers (domain vs details) | Starting point for everything else | — | Three Dots |
| Service-based (few coarse services, shared DB ok) | 2-4 clearly different parts, one team | Need full data isolation | Ford & Richards |
| Microservices | Many teams, independent deploys, platform prerequisites in place | Solo/small team, unclear boundaries | Fowler 2014; Newman; Tilkov conditions |
| Event-driven (broker) | Fan-out, decoupled consumers, async workloads | Request/response that needs an answer now | Hohpe EIP; Richardson |
| Serverless functions per step | Spiky, request-shaped, low data hand-off | Steps pass large data / run continuously | Prime Video; Vogels |
| Cloudflare Worker + Durable Object per entity | Rooms, matches, documents, per-user state, real-time | One global coordinator | Cloudflare rules; Helland via `databases` |
| Pipes and filters | Data/agent pipelines, CLIs | Interactive shared state | Shaw & Garlan |
| CQRS (system level) | Read model needs very different shape/scale than writes | Ordinary CRUD | Young via `databases`; Bogard |
| Event sourcing | Audit/temporal needs in one bounded part; agent run logs | Whole system by default | Young via `databases`; Horthy |

## Disintegrators vs integrators (Ford, Richards, Sadalage, Dehghani, *Hard Parts*)
Split for: service scope/function, code volatility, scalability/throughput, fault tolerance, security, extensibility. Keep together for: shared DB transactions, tight workflow/choreography, shared code, data relationships.

## Distributed-call rules
- Timeout = latency percentile matching acceptable false-timeout rate (e.g. p99.9 for 0.1%) (Brooker).
- Deadline set at the top, propagated down; stop work for expired requests (Google SRE).
- Retry at one layer; exponential backoff + jitter; retry budget/token bucket; never unlimited (Brooker; SRE).
- Retried side effects need idempotency keys (Brooker; Leach via `databases`).
- Shed load early (503), short queues, degrade gracefully and test the degraded path (SRE).
- Backpressure: bounded queues/channels; reject or slow producers instead of buffering forever (SRE queue management; Nygard *Release It!*).
- Circuit breakers optional; token-bucket retry limits avoid their testing problems (Brooker).

## Messaging and consistency
- Outbox: message row in same transaction, relay publishes, at-least-once, idempotent consumers (Richardson; Morling via `databases`).
- Saga: local transactions + compensations; choreography for few steps, orchestration for many; add isolation countermeasures (Richardson).
- "Race" requirements: ask the business; often a delay + compensation is the real rule (Dahan).
- Dead-letter channel for poison messages (Hohpe EIP).

## Context map patterns (Evans; DDD Crew, CC BY 4.0)
Partnership · Shared Kernel · Customer/Supplier · Conformist · Anticorruption Layer (wrap third-party APIs) · Open Host Service · Published Language · Separate Ways · Big Ball of Mud (contain it).

## API design and versioning
- REST/HTTP JSON default for public and browser APIs; RPC (typed, e.g. Worker RPC, tRPC, gRPC) between your own components; GraphQL only for many clients with very different read shapes (general practice; no single primary source, *synthesis*).
- Additive changes only within a version; no new required fields; never rename/retype/change defaults (AIP-180; Stripe).
- Breaking change → new version (Stripe date versions pinned per account) with transform layer; ≤ 2 live versions, ≤ 6 months migration, `410 Gone` after (DORA).
- Assume every observable behaviour is depended on (Hyrum).

## Reliability, observability, security, cost
- SLI = good/total; 1-3 SLOs; error budget = 1 − SLO; written policy (SRE).
- One wide structured event per request with high-cardinality fields (Majors).
- Four questions; STRIDE per element/flow on the container diagram (Shostack).
- Cost as an NFR; observe cost; incremental optimisation (Vogels Frugal Architect).

## Agent system patterns (Anthropic 2024; Horthy 2025; MCP 2026-07-28)
Augmented LLM → prompt chain (with gates) → routing → parallel (sectioning/voting) → orchestrator-workers → evaluator-optimizer → agent loop (max steps, sandbox, human approval). Own prompts/context/control flow; event-log state + reducer step; small agents; tools validated as untrusted input; MCP server as thin adapter; long work via Tasks extension or job store.

## Coupling vocabulary
Connascence: static (name, type, meaning, position, algorithm), dynamic (execution, timing, value, identity); judge strength, degree, locality; across network only name/type (Page-Jones; Ford & Richards). Architecture quantum = independently deployable unit with high cohesion and synchronous coupling (Hard Parts).
