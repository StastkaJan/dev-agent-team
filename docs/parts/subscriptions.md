# Model subscriptions

Decision: [ADR 0010](../adr/0010-model-subscriptions-per-member.md) (kept as on `main`).
Credential path into jobs: [ADR 0012](../adr/0012-accepted-risk-model-channel.md).

## Responsibility
Pick which of the member's model credentials a job runs on, track their quota from what the
agent CLIs report, and suspend runs (`quota`) when none is usable. Tokens live in the secret
store; state lives in `subscriptions` and `quota_samples` ([data-model.md](../data-model.md)).

## Credentials
| Kind | Source | Notes |
|---|---|---|
| Claude subscription | `claude` CLI OAuth token | 5-hour and 7-day windows |
| Codex subscription | `codex` CLI login | Codex models can't use MCP (as on `main`) |
| API key | Anthropic API key | Optional; `reserve` by default (used only when no subscription is free) |

Each credential has `max_concurrent` jobs and an optional `reserve_for_human` (then only one
job at a time, so the member keeps headroom for their own use).

## Selection (pure, from `main`'s `pool::select`)
1. Filter: kind matches the role's model, usable now, busy below its cap.
2. The run's sticky credential if it is in the free set.
3. Else the non-reserve credential with most free slots, then least recently used.
4. Else the first free reserve credential.
5. Else none: the run suspends `quota` and resumes when a credential of the model's provider
   becomes usable. With no credential of that provider, or only `invalid` ones, one inbox
   `relogin` item per provider asks for a login; it closes when one is there.

## State from stream signals
| Signal | Effect |
|---|---|
| `rate_limit_event` | Store both window utilizations and reset times; `available`, `saturating` (any window ≥ 0.9) or `exhausted` until the reset |
| Quota error without a prior `exhausted` | `exhausted` until now + 5 h |
| Auth error | `invalid`; never comes back by itself; a new token clears it |

A job that fails on quota or auth is not a failed attempt: its worktree resets to the checkpoint
taken before the job, the job is queued again on another credential (or the run suspends), and
the attempt count stays the same.

## Member actions
Add, replace, remove a credential; refresh quota; re-login. In Settings → Subscriptions and
`dat creds` ([cli.md](cli.md)). Secrets enter by stdin or file, never argv.

## Usage
Every job writes `usage` (tokens, cache, cost, credential). `quota_samples` keep both windows over
time for the Usage chart. Per-job quota estimates come from the same samples.

## Port from `main`
`crates/dat/src/pool.rs`, `crates/core/src/quota.rs`, stream parsing in `crates/core/src/stream.rs`,
`app/src/Credentials.tsx`, `QuotaChart.tsx`, `UsageChart.tsx`.
