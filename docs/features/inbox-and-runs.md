# Inbox, runs and usage

[← Features](README.md)

## What it does

**Inbox and notifications**

- One list of everything waiting on you: needs info, plan review, escalation, PR ready, PR review, re-login.
- Desktop notification per new item; tray icon with open count; app stays in tray on close.
- Answer in the app or with `dat answer` (`approve`, `retry`, `stop`, free text).

**Runs and observability**

- Run detail: state, timeline, every agent job with live transcript, findings, cost, tokens, quota used.
- **Stop action** cancels the current step.
- **Workflows** tab: each lifecycle drawn step by step with runs per step.
- **Usage** tab: cost and tokens per model, quota over time, spend per run and per role.

## Flow charts

### Escalation and inbox

```mermaid
flowchart LR
  E[needs info / plan review / cap hit / PR ready / PR review / re-login] --> I[(inbox in state.db)]
  I --> N[desktop notification + tray count]
  I --> U[you: app or dat answer]
  U -->|approve, retry, stop, free text| I2[answer written to DB]
  I2 --> T[dat serve next tick resumes run]
```
