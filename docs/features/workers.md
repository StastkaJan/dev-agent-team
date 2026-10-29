# LAN workers

[← Features](README.md)

## What it does

- Pin a run to another PC over ssh; add, set up, check, drain, remove from the app or `dat worker`.
- Worker daemon speaks JSON lines through `ssh <worker> dat worker rpc`; git travels through a tunnel.

## Flow charts

### LAN worker setup and use

```mermaid
flowchart TD
  A[dat worker add: user@host, dat dir, jobs] --> S[dat worker setup over ssh<br/>copy dat, build images, start daemon<br/>never sudo]
  S --> C[dat worker check: handshake + remote doctor]
  C --> RDY[worker ready]
  RDY --> PIN[start run with --worker or ctx.worker]
  PIN --> RE[RemoteExecutor: JSON lines over ssh dat worker rpc]
  RE --> D[worker daemon runs agent / gate containers]
  D -->|git over tunnel, results| RE
  RDY --> DR[drain: no new runs, current finish]
  DR --> RM[rm: refused while unfinished runs use it]
```
