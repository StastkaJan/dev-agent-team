# 05. Cross-cutting concerns

## Secrets and credentials
| Secret | Lives in | Who uses it | Never in |
|---|---|---|---|
| Tracker, VC tokens | Member's secret store (OS keyring or `.env` fallback), or the vendor CLI's own login | Orchestrator connectors | Runtimes, logs, events, UI |
| Model subscription tokens | Member's secret store | Injected by the egress proxy into the job's model API calls ((confirm) for CLI OAuth tokens; else passed to the runtime, ADR 0012) | Runtimes (target), other jobs, logs, events |
| External MCP credentials | Gateway config | Gateway | Runtimes |
| Knowledge member token | Secret store | Gateway | Runtimes |
| Machine token | Compute unit | Compute daemon (relay `relay` scope only) | Orchestrator DB, runtimes |
| Box-only secrets | Per repo secret files, marked `dev_only` | Mounted into that repo's box only; **dev/test credentials only, never production** (the agent has a shell in the box) | Agent job env, logs, other repos' boxes |
| Repo `secret_env` | Member's secret store, referenced from the repo entry with `dev_only: true` | That repo's gate commands and box env; **dev/test only** (gates run agent-edited files) ([ADR 0028](../adr/0028-per-repo-env-variables.md)) | Agent job env, team profile, logs, other repos |

Rules: secrets are passed by stdin or file, never argv; every captured log passes the redactor
(longest secret first); tokens for people and tokens for machines are separate (a relay operator
seeing a machine token can't act in the org).

## State
- One SQLite DB per member is the source of truth. State change, its events and its effects
  (outbox rows) are written in **one transaction** (no dual writes); an executor runs effects
  afterwards with idempotency keys (ADR 0013).
- The run context is typed and grouped (issue, plan, chunk, repo, pr, ci, review, op; see data-model.md), stored as JSON;
  additive changes only, old rows must still load (serde defaults/aliases).
- Job artefacts (input, output, transcript) on disk under `data/jobs/<job>/`, referenced by id.
- See [data-model.md](../data-model.md).

## Errors, bounds and suspension
- Error classes: `quota` → suspend `quota`; `host` → suspend `host`; out of turns → continue
  next round with committed work; anything else → suspend `escalation` with the reason.
- Lost connection (DNS, refused, reset, timeout) to a tracker or VC host is not the run's fault:
  the step is retried as `retry` would, for up to 30 min, then escalates. A machine's outage is
  `host`, not this.
- A failure while already suspended `escalation` with its check open doesn't re-suspend: the run
  waits on that check and `retry` resumes the state it suspended from (a `main` bug: re-escalating
  lost the card and stuck the run).
- Bounds per role and per run (rounds, turns, wall clock, tokens, cost if the profile sets a budget). A bound
  hit is an escalation, never a silent retry.
- One retry layer per boundary (see [04](04-deployment.md)); backoff with jitter.

## Observability
- Every job emits one wide event at the end: run, role, model, machine, package version, assets
  used, tokens, cost, duration, outcome.
- Usage views read the `usage` table (one row per job, written with its `job_finished` event);
  nothing is counted twice.
- Live view = the job's tmux session (attachable).
- Logs carry run key and job id; secrets redacted.

## Configuration
Layers, later wins: built-in defaults → team profile (from the team server, read-only locally) →
member profile → per-repo overrides. Connections are configuration plus a secret reference.
Per-repo variables (`env`, `secret_env`) follow the same layers; `secret_env` values never come
from the team profile ([ADR 0028](../adr/0028-per-repo-env-variables.md)).
Saving settings is applied after current steps finish (no mid-step config change).

## Versioning
- Workflow packages and AI assets: semver; a run pins exact versions at start.
- State and context schema: additive; a removed state keeps parsing to its successor.
- Orchestrator ↔ daemon ↔ relay protocol: version negotiated at connect; incompatible → refused
  with an "update needed" status, never half-working.
- `api` commands shared by desktop and phone: additive; removing one needs a new app version.

## Cost control
- Cheap model for cheap roles (triage, PR text); expensive only where judgment matters.
- Effort per run follows its route: small tickets get one `lead` job and one review pass, and are
  promoted only on evidence (ADR 0022).
- Per-run budget and per-role turn caps.
- Failure-loop judge before hard bounds (experiment, ADR 0009).
- Tool pruning in the gateway: each role keeps a fixed base tool set; only MCP extras it never
  used in past runs are hidden.
- Learned repo facts injected at job start to skip rediscovery (knowledge server).
