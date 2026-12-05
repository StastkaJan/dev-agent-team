# Data model

Decision: [ADR 0011](adr/0011-sqlite-event-log-per-member.md).

## Stores
| Store | Where | Holds |
|---|---|---|
| `data/state.db` (SQLite, WAL) | Member's machine | Runs, events, jobs, inbox, usage, subscriptions state, chat, requests |
| `data/jobs/<job>/` | Member's machine | Job input, output, transcript, gate logs |
| `data/cache/` | Member's machine | Last tracker/VC lists, team profile, connection test results |
| Secret store | Keyring or `.env` | Tokens (never in the DB) |
| Team server DB | Team server | org (members, tokens, audit), knowledge (assets, facts), relay usage |
| Code index | Team server | Per repo revision; store chosen later |

## Member tables (target)
```sql
CREATE TABLE runs (
  key         TEXT PRIMARY KEY,          -- ABC-12, repo#41, chat-…
  track       TEXT NOT NULL,             -- issue | review
  source      TEXT NOT NULL,             -- tracker | vc | chat
  state       TEXT NOT NULL,
  suspension  TEXT,                      -- JSON {reason, resume, since, detail} or NULL
  package     TEXT NOT NULL,             -- id@version, pinned
  route       TEXT NOT NULL CHECK (route IN ('quick','standard','full')),  -- only ever promoted
  machine     TEXT,                      -- current placement
  ctx         TEXT NOT NULL,             -- JSON, typed groups (below)
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
CREATE TABLE events (
  seq INTEGER PRIMARY KEY, ts INTEGER NOT NULL, run TEXT, job TEXT,
  kind TEXT NOT NULL, json TEXT NOT NULL
);
CREATE INDEX events_run ON events(run, seq);
CREATE TABLE jobs (
  id TEXT PRIMARY KEY, run TEXT NOT NULL, role TEXT NOT NULL, machine TEXT,
  op_id TEXT UNIQUE,
  model TEXT,                                          -- exact model ID as reported by the CLI
  effort TEXT,                                         -- as requested; the CLI doesn't report it
  assets TEXT,                                         -- JSON [name@version]
  started_at INTEGER, finished_at INTEGER, outcome TEXT
);
CREATE TABLE usage (
  job TEXT PRIMARY KEY REFERENCES jobs(id), model TEXT, input_tokens INTEGER,
  output_tokens INTEGER, cache_read INTEGER, cache_write INTEGER, cost_usd REAL, subscription TEXT
);
CREATE TABLE inbox (
  id TEXT PRIMARY KEY, run TEXT NOT NULL, kind TEXT NOT NULL, title TEXT NOT NULL,
  body TEXT NOT NULL, actions TEXT NOT NULL, state TEXT NOT NULL,   -- open | answered | closed
  answer TEXT, answered_by TEXT, created_at INTEGER NOT NULL, answered_at INTEGER
);
CREATE TABLE requests (                       -- the only table `api` writes (for app and phone)
  id INTEGER PRIMARY KEY, run TEXT,            -- NULL for start
  kind TEXT NOT NULL,                          -- answer | start | stop | move | retry
                                               -- | settings | connection | subscription | mcp | machine
  json TEXT,                                   -- answer: {item, action, text, member}
  created_at INTEGER NOT NULL, applied_at INTEGER, error TEXT
);
CREATE TABLE effects (                        -- outbox, written in the state transaction (ADR 0013)
  id INTEGER PRIMARY KEY, run TEXT NOT NULL,
  kind TEXT NOT NULL,                          -- tracker_comment (built) | start_job | cancel_job | open_pr
                                               -- | update_pr | post_review | transition | cleanup | …
  idem_key TEXT NOT NULL UNIQUE,               -- names the write, e.g. run + kind + PR links
  json TEXT NOT NULL,                          -- the serialized `effects::Effect`
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','done','failed')),
  attempts INTEGER NOT NULL DEFAULT 0, next_at INTEGER NOT NULL DEFAULT 0, last_error TEXT,
  machine TEXT,                                -- (not built) where it runs, if not here
  created_at INTEGER NOT NULL, done_at INTEGER
);
CREATE INDEX effects_due ON effects(state, next_at);
CREATE TABLE subscriptions (                  -- model subscriptions state (tokens in secret store)
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, state TEXT NOT NULL,
  five_hour REAL, seven_day REAL, five_hour_reset INTEGER, seven_day_reset INTEGER,
  exhausted_until INTEGER, observed_at INTEGER
);
CREATE TABLE quota_samples (subscription TEXT, ts INTEGER, five_hour REAL, seven_day REAL);
CREATE TABLE findings (run TEXT, id TEXT, json TEXT, PRIMARY KEY (run, id));
CREATE TABLE nit_backlog (                    -- kept nits not fixed in their run (workflows.md)
  repo TEXT NOT NULL, run TEXT NOT NULL, finding TEXT NOT NULL,
  created_at INTEGER NOT NULL, cleared_at INTEGER,
  PRIMARY KEY (run, finding), FOREIGN KEY (run, finding) REFERENCES findings(run, id)
);
CREATE TABLE guardrail_rules (               -- repeated findings per repo (workflows.md, ADR 0024)
  repo TEXT NOT NULL, rule_key TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('counting','proposed','dismissed','landed')),
  PRIMARY KEY (repo, rule_key)
);
CREATE TABLE seen (source TEXT, id TEXT, hash TEXT, PRIMARY KEY (source, id));  -- poller dedupe
CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT, model TEXT, created_at INTEGER, updated_at INTEGER);
CREATE TABLE messages (conversation TEXT, seq INTEGER, role TEXT, json TEXT, PRIMARY KEY (conversation, seq));
CREATE TABLE conversation_runs (conversation TEXT, run TEXT, PRIMARY KEY (conversation, run));
```
Changes from `main`: `issues` → `runs` with explicit `track`, `source`, `suspension`, `route`,
`machine`; `stop_requests` + `move_requests` → `requests`; `credentials` → `subscriptions`;
`cleanup` → `effects` (cleanup is one effect kind); inbox carries its `actions`.

## Write rules
- State change + its events + its effects: one transaction (`BEGIN IMMEDIATE`). The executor
  runs pending effects, checks the far side by `idem_key` before acting, and sets `done_at`.
  Failed attempts back off with jitter (exponential, capped) before the next try; a row past
  its retry bound raises an escalation for its run.
- Events are append-only; never updated.
- One writer of state: `dat serve`. The app and phone call `api` (inside serve), which inserts
  only `requests` rows; neither opens `state.db` itself. Serve applies each request together with its events (e.g. `check_answered`) and effects
  in one transaction, then sets `applied_at` (or `error`, shown in the UI).
- Library crates never write the DB; they return values and `dat` records events (dependency rule 3).
- Migrations: numbered, forward-only, run at serve start; additive within a release.

## Run context (`runs.ctx`)
```rust
struct Ctx {
    issue: IssueCtx,        // issue, acceptance, fields, answers, instructions, brief
    plan: PlanCtx,          // plan or spec, lead_output, planning_rounds, feedback
    chunk: Option<ChunkCtx>,// idx, step, base
    repo: RepoCtx,          // repo, worktree, branch, base_sha, synced_sha, pushed_sha
    pr: Option<PrCtx>,      // pr, body, existing, commented, seen
    ci: Option<CiCtx>,      // since, seen, fix, next_check
    review: Option<ReviewCtx>,  // review track only
    op: Option<OpCtx>,      // remote op, stopped op
    note: Option<String>,
}
```
Groups map to `main`'s 44 flat fields; serialised with `#[serde(flatten)]` only if importing old
rows is ever needed.

## Event kinds (initial)
`state_changed`, `suspended`, `resumed`, `job_started`, `job_finished`, `gate`, `check_opened`,
`check_answered`, `intent_executed` (pr, pr_updated, comment, review_posted, transition),
`ci`, `out_of_turns`, `review_round`, `asset_used`, `fact_proposed`, `connection_failed`,
`egress_denied`, `budget_hit`, `review_pack_built`, `finding_verified`, `finding_dismissed`,
`hunk_opened`, `guardrail_proposed`, `guardrail_dismissed`, `route_promoted`.

## Migration from `main`
Superseded by [ADR 0025](adr/0025-refactor-main-in-place.md): there is no fresh DB. The schema
above is the direction; `main`'s `state.db` reaches it by numbered forward migrations (`PRAGMA user_version`, set up
with the first schema change, see the roadmap's "Later"), each tested on a copy of a real DB, with `state.db` backed up by `VACUUM INTO` before it runs. Both `dat` and
`dat-api` refuse a DB whose version is higher than they know; that check ships one release first.
