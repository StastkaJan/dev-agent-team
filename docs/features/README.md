# Features

One page per feature: list first, flow charts after. Deeper design: [ARCHITECTURE](../ARCHITECTURE.md), [HOW_IT_WORKS](../HOW_IT_WORKS.md); daily use: [MANUAL](../MANUAL.md); code level: [reference](../reference/README.md).

## Pages

- [Ticket → PR](ticket-to-pr.md): Pull "my tickets" from the tracker (Jira, or a local tracker) with search and filters.
- [PR review](pr-review.md): Lists open PRs where you are a requested reviewer, across all repos.
- [Chat](chat.md): Chat with Claude through the subscription pool, or OpenAI, Gemini, Mistral, Groq, xAI, DeepSeek, OpenRouter, Ollama.
- [Inbox, runs and usage](inbox-and-runs.md): One list of everything waiting on you: needs info, plan review, escalation, PR ready, PR review, re-login.
- [Subscriptions and quota](quota.md): Pool of model logins: an API key (the default) or your own plans, those with 5-hour and 7-day usage.
- [Isolation and agent calls](isolation.md): One Docker container per agent call, non-root, resource limits, no Docker socket.
- [Gates and stack boxes](stack-boxes.md): Host runs the repo's test, lint, build as gates; failures go back to the implementer (bounded).
- [LAN workers](workers.md): Pin a run to another PC over ssh; add, set up, check, drain, remove from the app or `dat worker`.
- [Org service](../org.md): Run `dat-org` with the hosted relay; org tokens, worker tokens, the data kept.
- [Packages, configuration and CLI](packages-and-config.md): `team` (full role pipeline) and `opus-light` (one lead plus read-only helpers); data only, no code.

## System overview

```mermaid
flowchart LR
  subgraph Ext[External]
    T[Tracker: Jira / local]
    H[PR hosts: GitHub, GitLab, Bitbucket]
    C[Model providers]
  end
  subgraph Host[Your laptop]
    S[dat serve<br/>state machines, poll every 5 min]
    DB[(data/state.db)]
    APP[dat-app: Tauri + React<br/>tray, inbox, tickets, reviews]
    CLI[dat CLI]
    P[dat/proxy<br/>egress allowlist]
    A[agent container<br/>one per call]
    G[gate container or stack box]
  end
  W[LAN worker<br/>dat worker daemon]
  T <--> S
  H <--> S
  S <--> DB
  APP -->|reads| DB
  APP -->|shells out| CLI
  CLI <--> DB
  S -->|docker run| A
  S --> G
  A --> P --> C
  S -.->|ssh rpc| W
```
