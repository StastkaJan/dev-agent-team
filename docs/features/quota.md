# Subscriptions and quota

[← Features](README.md)

## What it does

- Pool of model logins: an API key (the default) or your own plans, those with 5-hour and 7-day usage.
- Sticky credential per run, auto-switch on exhaustion, wait and resume when quota returns.
- Add, replace, remove tokens and refresh quota in the app (**Subscriptions**) or `dat creds`.

## Flow charts

### Quota failover

```mermaid
flowchart TD
  J[job fails] --> K{error kind}
  K -- quota --> RS[reset worktree to checkpoint_sha, job re-queued<br/>attempt count unchanged]
  RS --> AV{another credential available?}
  AV -- yes --> SW[switch sticky credential, re-run]
  AV -- no --> WQ[WAITING_QUOTA until reset time]
  WQ -->|quota returns| SW
  K -- auth invalid --> INV[credential invalid + re-login inbox item]
  K -- other --> RT{retries left?}
  RT -- yes --> J
  RT -- no --> ESC[ESCALATED]
```
