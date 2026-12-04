# Ticket → PR

[← Features](README.md)

## What it does

- Pull "my tickets" from the tracker (Jira, or a local tracker) with search and filters.
- Start a run from the app (**Send to dev team**), `dat start`, or a trigger comment (`@claude`) on the ticket.
- Triage: asks questions when acceptance criteria, IDs or testing URL are missing.
- Planning: splits work into chunks; big tickets pause for your plan approval.
- Tests-first chunk loop: test author, test reviewer, implementer, gates, chunk reviewer.
- Code review and per-finding verification before anything is fixed.
- Stops before pushing so you review the branch in the app's Code review tab
  (approve, or request changes; off with `vcs_defaults.review_before_pr: false`).
- Pushes the branch, opens a draft PR, waits for CI, resolves the testing URL, runs UAT, marks the PR ready.
- Monitors the PR for review comments and merge.
- Ticket-less runs from a chat thread (`dat start-chat`).

## Flow charts

### Ticket lifecycle

```mermaid
stateDiagram-v2
  [*] --> DETECTED: Send to dev team / dat start / trigger comment
  DETECTED --> TRIAGE
  TRIAGE --> NEEDS_INFO: missing criteria, IDs, testing URL
  NEEDS_INFO --> TRIAGE: you answer
  TRIAGE --> PLANNING
  PLANNING --> PLAN_REVIEW: big ticket
  PLAN_REVIEW --> PLANNING: you correct
  PLAN_REVIEW --> CHUNKS: you approve
  PLANNING --> CHUNKS: small ticket
  CHUNKS --> CODE_REVIEW: all chunks done
  CODE_REVIEW --> PLANNING: confirmed findings
  CODE_REVIEW --> VERIFY
  VERIFY --> PLANNING: confirmed QA / pentest findings
  VERIFY --> LOCAL_REVIEW
  LOCAL_REVIEW --> PLANNING: you request changes
  LOCAL_REVIEW --> PR_DRAFT: you approve
  PR_DRAFT --> PLANNING: base moved, gates fail after rebase
  PR_DRAFT --> CI_WAIT: rebase on newest base, gates green, push + draft PR
  CI_WAIT --> PLANNING: real pipeline failure
  CI_WAIT --> UAT: green + testing URL
  UAT --> PLANNING: confirmed UAT findings
  UAT --> PR_READY
  PR_READY --> PR_MONITOR: tracker comment + inbox ping
  PR_MONITOR --> PLANNING: actionable review comments
  PR_MONITOR --> DONE: merged
  DONE --> [*]
```

Any state can go to `ESCALATED` (cap hit, unresolved dispute, watchdog) or
`WAITING_QUOTA`. Both resume to the state they left.

"Big ticket": more than 3 chunks, more than 1 repo, DB schema or public API
change, or label `needs-plan-review`.

### Chunk loop (tests first)

```mermaid
flowchart TD
  A[test_author writes failing tests<br/>cannot write src/] --> B{gate red:<br/>new tests fail?}
  B -- no, max 2 rounds --> A
  B -- yes --> C[test_reviewer]
  C -- findings, max 2 rounds --> A
  C -- unresolved --> M1[manager decides]
  M1 --> A
  C -- approved --> F[tests committed and frozen]
  F --> D[implementer makes tests pass<br/>tests/ read-only]
  D -- dispute: test is wrong --> M2{manager rules}
  M2 -- accepted --> A
  M2 -- rejected --> D
  D --> E{gate green:<br/>tests, lint, build}
  E -- fail, max 3 rounds --> D
  E -- pass --> R[chunk_reviewer]
  R -- findings, debate max 2 rounds --> D
  R -- unresolved --> M3[manager decides]
  M3 --> D
  R -- approved --> K[commit chunk on team branch]
  K --> N{more chunks?}
  N -- yes --> A
  N -- no --> Z[CODE_REVIEW]
  E -- cap hit --> ESC[ESCALATED to inbox]
```

### Finding verification

```mermaid
flowchart LR
  F[finding from reviewer / QA / pentester / UAT] --> V[verifier<br/>fresh context, no reviewer reasoning]
  V --> R{real?}
  R -- no --> X[rejected]
  R -- yes --> L{relevant to ticket?}
  L -- no --> X
  L -- yes --> I{severity}
  I -- blocker / major --> FIX[fixed now: back to PLANNING]
  I -- nit --> D[deferred]
  D --> BU{same round has<br/>blocker or major?}
  BU -- yes --> RIDE[rides along in that fix round]
  BU -- no --> BL[per-repo nit backlog]
  BL -->|reaches threshold, default 8| PROP[inbox proposes cleanup issue]
```

### PR pipeline: draft PR to done

```mermaid
flowchart TD
  P[PR_DRAFT: rebase on newest base, re-run gates if it moved, squash, push, open draft PR] --> W[CI_WAIT: poll pipeline]
  W --> Q{pipeline}
  Q -- failed, known flaky --> RR[rerun once] --> W
  Q -- failed, real --> PL[PLANNING with failing log]
  Q -- green --> U{uat config}
  U -- none --> RD
  U -- pr_comment / command --> URL[resolve testing URL]
  URL -- unresolvable --> NI[NEEDS_INFO]
  URL -- preview pool full --> RR2[re-run pipeline later] --> W
  URL --> RC[optional ready_check probe]
  RC --> UT[UAT agent runs]
  UT -- confirmed findings --> PL
  UT -- pass --> RD[PR_READY: flip to ready, fill URL, comment, inbox ping]
  RD --> MON[PR_MONITOR]
  MON -- actionable comments --> PL
  MON -- merged --> DONE
```
