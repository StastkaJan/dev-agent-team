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
    Planning --> PlanApprove: check enabled
    PlanApprove --> Planning: corrections
    PlanApprove --> Chunks
    Planning --> Chunks
    Chunks --> CodeReview
    CodeReview --> LocalReview: check enabled
    CodeReview --> PrDraft
    LocalReview --> Planning: changes
    LocalReview --> PrDraft: approve
    PrDraft --> CiWait
    CiWait --> RemoteReview
    CiWait --> Chunks: CI fix (team)
    CiWait --> Planning: CI fix (single-agent)
    RemoteReview --> Planning: changes requested
    RemoteReview --> Done: merged / dismissed
  }
```

```mermaid
stateDiagram-v2
  direction LR
  state "Review track" as R {
    [*] --> Context
    Context --> Loop
    Loop --> MyReview
    MyReview --> Watch: posted
    Watch --> Loop: new commits
    Watch --> Done: closed
  }
```

Every non-terminal state may suspend (see below) or end with `stop`. Single-agent runs have no
`Chunks`: their edges into it go to `Planning` instead.

Transition table: `fn allowed(track, from) -> &[State]`, checked on every save (debug assert +
test that walks all decisions). The diagrams above are generated from it.

States removed compared to `main`: `UAT` (was a pass-through), `VERIFY` (folded into
`CodeReview`), `WAITING_QUOTA`, `WAITING_HOST`, `ESCALATED` (now suspension reasons). Old names
parse to their successor.

## Suspension
```rust
struct Suspension { reason: Reason, resume: State, since: i64, detail: String }
enum Reason { Quota, Host { machine: String, next_probe: i64 }, Escalation { kind: EscKind } }
```
- `quota`: resumes when a subscription is available.
- `host`: resumes when the machine answers; the member may move the run.
- `escalation`: resumes on `retry`, or on direction (text added to feedback, resumes `Planning`).
- `stop` from any state → `Done` with the reason; cancels live jobs.

## Engines
Chosen once at run start from the package and stored on the run:
- `team`: Triage → Planning (scout, manager) → Chunks (test_author, test_reviewer, implementer,
  gates, chunk_reviewer) → CodeReview (code_reviewer, gap_hunter, verifier).
- `single-agent`: Planning runs one `lead` role that implements; gates; then CodeReview is a
  single review role. No Chunks state.

`design-first` (later, from EGM) is a **package on the `team` engine**, not an engine: it sets
`planning: design-first`, so Planning becomes brainstorm → draft spec → fresh-context review loop
→ resolve; PlanApprove approves the spec; a drift check runs before LocalReview.

## Packages
```yaml
# packages/team/package.yaml
id: team
version: 1.4.0
engine: team
capabilities: [ticket, review]
checks: { plan_approve: big_only, local_review: true, remote_review: true }
roles:
  refiner:  { model: sonnet, prompt: prompts/refiner.md, schema: schemas/refiner.json, max_turns: 30 }
  manager:  { model: opus, … }
bounds: { planning_rounds: 3, chunk_review_rounds: 2, gate_fix_rounds: 3, budget_usd: null }
assets: [skills/repo-conventions@^1]
```
- `package check` validates: schema, every referenced role/prompt/schema exists, bounds present,
  tools within the allowed set, checks valid for the engine, and checks **not below the team's
  check floor**.
- **Check floor:** the team profile sets the minimum checks (e.g. `local_review: true` for every
  issue-track package). Packages may add checks but never lower them; installs of a package below
  the floor are refused, including chat-drafted ones (threat model #14).
- A run pins `id@version`; upgrades apply to new runs only.
- Built-in: `team`, `light` (single-agent; `opus-light` on `main`, renamed now while the rebuild
  starts with a fresh DB and no run pins the old id). Installed: from Git or the team catalogue.

## User checks
| Check | Track | When | Answers | Nothing happens before it |
|---|---|---|---|---|
| `plan_approve` | issue | after planning, if enabled (`always`, `big_only`, `never`) | approve · corrections | no code written |
| `local_review` | issue | branch done, gates green, review pack built ([review.md](review.md)) | approve (only after every `must-read` hunk is opened) · request changes (comments on diff) | nothing pushed |
| `remote_review` | issue | PR open, CI green | merged/approved → Done · changes → Planning | — (PR is the member's) |
| `my_review` | review | drafted review ready | edit · submit · skip | nothing posted |
| `asset_approve` | chat | chat drafted a package/asset | install · discard | nothing installed |

Interruptions (unplanned): `needs_info`, `escalation`, `ci_failure`, `host_wait`.

Inbox item = `{id, run, kind, title, body, actions[]}`. The UI renders actions from the item; it
doesn't know kinds (see [ui.md](ui.md)). Answering inserts one request
`answer {item, action, text?, member}`; serve applies it with a `check_answered` event in the same
transaction (single writer, see [data-model.md](../data-model.md#write-rules)).

## Bounds
Per package: planning rounds, review rounds, gate fix rounds; per role: turns, wall clock,
tokens; per run: **(confirm)** budget. Hitting one → `escalation` with which bound and the
numbers. Out of turns in a single-agent run continues next round from committed work, counted
against planning rounds.

## Port from `main`
`flow.rs` (handlers per state), `review.rs`, `gates.rs`, `packages.rs`, `prompts/`, `schemas/`,
`config/agents.yaml` roles. Order: [roadmap M1](../roadmap.md#m1-local-end-to-end-no-network).

## Open questions
- Should `CodeReview` reuse the review track's loop as a sub-flow (VISION said "same as the review
  track")? Assumed yes.
- Per-run budget default.
