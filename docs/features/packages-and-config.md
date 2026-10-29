# Packages, configuration and CLI

[← Features](README.md)

## What it does

**Workflow packages**

- `team` (full role pipeline) and `opus-light` (one lead plus read-only helpers); data only, no code.
- Install from Git, scaffold (`dat package-new`), validate (`dat package-check`), share as draft PR.
- A run keeps the package id and version it started with.

**Configuration**

- Profiles (`profiles/<name>`) with per-user local overlay in `config/local/<profile>`.
- App packages toggle Coding, Reviews, Chat; ticket list is always on.
- Settings tab: profile, setup check, tracker, app and workflow packages, connections (secrets), repositories, workers.
- `dat doctor` checks Docker, images, logins and prints fixes.

**CLI (`dat`)**

`serve`, `status`, `tickets`, `ticket`, `start`, `start-chat`, `review`, `review-requests`, `stop`,
`inbox`, `answer`, `creds`, `run`, `chat`, `packages`, `package-new`, `package-check`,
`app-packages`, `settings`, `doctor`, `stack …`, `worker …`.

## Flow charts

### App packages and features

```mermaid
flowchart LR
  CFG[profile app_packages] --> F{features}
  F --> TK[Tickets: always]
  F -->|coding| CD[Send to dev team, Inbox, Workflows]
  F -->|reviews| RV[Reviews tab]
  F -->|chat| CH[Chat tab]
  TK --> ALW[Usage, Subscriptions, Settings: always]
```
