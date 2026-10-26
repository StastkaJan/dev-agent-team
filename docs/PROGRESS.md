# Progress

## Phase 0 — done (see spike-phase0.md)
Open: `sub-b` second account (postponed by user).

## Phase 1 — in progress

Done (2026-10-15):
- Rust workspace: `crates/core` (stream parser, shared model), `crates/dat`
  (orchestrator CLI), `crates/proxy` (egress proxy). `cargo test`: 11 passing.
- `dat creds` — pool with 5h/7d utilization and state.
- `dat run <role> --input <json|file> [--worktree] [--model]` — end to end:
  credential selection (sticky, caps, reserve, exhausted/saturating/invalid),
  hardened container (read-only root, cap-drop ALL, no-new-privileges, limits,
  non-root), per-role mounts (rw + ro overlay / ro + writable subdirs),
  `--json-schema` structured output, quota signals folded into SQLite, events
  logged, auto-switch to the next credential on quota/auth failure.
- Egress: `dat-agents` internal network + `dat-proxy` (CONNECT to 443, plain-HTTP GET/HEAD to 80; per-job
  key → `data/proxy/allow/<key>`, removed after job). Verified: direct egress
  blocked, unknown key / unlisted host denied, allowed host works.
- Roles configured in `config/agents.yaml`; `scout` prompt + schema done and
  verified on real runs.

CLI facts learned:
- `--bare` refuses OAuth → not usable with subscriptions.
- `--json-schema` → `result.structured_output`; costs one extra turn.
- `--tools` restricts the built-in tool set; `bypassPermissions` works non-root.
- `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` stops telemetry calls.

Done (2026-10-15, window 2):
- Profiles: `profiles/default` + `r2b2` + `e2e`, deep-merged, templates
  (pr_body, jira_comment, commit), `{src}`/`{tests}` layout placeholders.
- Tracker adapters: Jira Cloud (search/jql, myself, comment as ADF) + `local`
  (YAML issues). Trigger only from my comments; FNV content hash.
- VCS adapters: Bitbucket Cloud (PR create/update/state/comments, commit
  statuses as CI) + `local`. Git worktree helper (prepare, commit-per-job,
  checkpoint reset, squash, push). Gates in containers behind the proxy.
- Prompts + schemas for refiner, scout, manager, manager_tiebreak, test_author,
  test_reviewer, implementer, chunk_reviewer, pr_writer (+ `_common.md`).
- `flow.rs` state machine + `dat serve` loop; `dat status|inbox|answer`.
  Tests-first chunk loop with red check, debate caps → tiebreak, gate fix
  rounds, nit deferral, WAITING_QUOTA on no credential, escalation inbox.
- `cargo test`: 17 passing.

E2E verified 2026-10-15 on the sandbox (`profiles/e2e`, local tracker + VCS,
Haiku for all roles), 2 issues, 18 jobs, ~$0.03 total:
- CALC-1: DETECTED → TRIAGE → PLANNING → CHUNKS (tests first, red check, test
  review, implement, green gate, chunk review) → PR_DRAFT (squashed commit, PR
  body from template) → CI_WAIT → PR_READY (tracker comment, inbox) →
  PR_MONITOR → DONE on merge.
- CALC-2: vague ticket → NEEDS_INFO → `dat answer` → TRIAGE → PLANNING →
  PLAN_REVIEW (label) → correction → re-plan → approve → CHUNKS → PR.
Fixes from the runs: crash recovery on `serve` start (orphan containers,
dirty worktrees), `status: blocked` escalates, stale inbox items auto-close,
refiner told there's no checkout at triage.
Follow events live: `python3 scripts/watch_events.py data/state.db`.

Not verified live yet: Jira + Bitbucket adapters (need `secrets/jira.env`
JIRA_EMAIL/JIRA_TOKEN and `secrets/bitbucket.env` BITBUCKET_EMAIL/
BITBUCKET_TOKEN from the user).

Phase 1 remaining — blocked on the user:
1. Live Jira/Bitbucket check: needs `secrets/jira.env` + `secrets/bitbucket.env`.
2. Tauri app (`app/`, 2026-10-16): tray (tooltip = waiting count, click opens,
   close hides), Inbox / Issues / Credentials tabs, per-kind actions, native
   notifications (replaced notify-send), autostart. Reads/writes state.db
   directly. Daily use: release build `cd app && pnpm tauri build --no-bundle`
   → target/release/dat-app (pages embedded; registers autostart). After a
   rebuild, Quit from the tray and start again: closing the window only hides it. `pnpm tauri dev`
   only while developing (needs vite; never registers autostart). UI errors →
   data/app-ui-errors.log. Default profile: config/active_profile (r2b2-preview).
   Issue detail view (state, links, description, criteria, plan progress,
   timeline, cost); credentials show resets + read age, "Refresh now" runs
   `dat creds --refresh` (tiny Haiku call; direct API + usage endpoint are
   closed to setup-token tokens).
   Tokens per job (from result.modelUsage) in events, Issues list and detail
   timeline. Sandbox PRs get an HTML review page (`data/local/prs/<repo>/<id>.html`);
   app opens links via its `open_url` command. Credentials auto-refresh when
   the reading is >10 min old.
   "My tickets" tab: `dat tickets --json` (profile `backlog_jql`) with team
   state; "Send to dev team" → `dat start <KEY>` (`flow::enqueue`, same as
   the trigger comment; DONE tickets can run again).
   In-app review (2026-10-16): issue detail has Overview / Code review /
   Findings. Code review = worktree diff with line comments + Approve /
   Request changes (inbox row kind `review`, consumed by `serve` before the
   next step → manager feedback → re-plan → PR updated). Jobs: every stream
   line saved to data/jobs/<id>/stream.jsonl; job panel shows live transcript,
   input, output. Findings tab (per issue + all repos). Ticket detail with
   description + all comments (`dat ticket <KEY>`).
   Refactor chunks: manager sets `refactor: true` → tests must pass before and
   after (no red check). Manager schema requires ≥1 chunk.
   Gotchas fixed 2026-10-16: proxy kept stale DNS after network change →
   `ensure_network` restarts it when lookup fails; `opener:allow-open-url`
   alone has no URL scope → use `opener:default`; `local://` PRs are text.

## Review track (§3.5) — 2026-10-19
Someone else's PR where I'm a reviewer: REVIEW_CONTEXT → REVIEW_LOOP → MY_REVIEW
→ REVIEW_WATCH → DONE, on the same state table/inbox/jobs (`crates/dat/src/review.rs`).
- Start: app Reviews tab "Review with team", `dat review <repo> <id>`, or
  profile `review.auto: true` (poller). `dat review-requests` lists open PRs where
  I'm a reviewer (Bitbucket `reviewers.uuid`, local: `"reviewers": ["me"]`).
- Loop: round 1 = `code_reviewer` per lens (correctness, blast_radius, ticket_fit,
  simplicity, +security on risky added lines); verifier per candidate
  (`duplicate_of` vs kept findings); rounds 2+ = `gap_hunter`. Coverage = files
  opened with Read in job transcripts (`output._job` → data/jobs/<id>/stream.jsonl).
  Stop: ≥min_rounds and a round with 0 new blocker/major and no unread changed
  file; max_rounds → `saturated` flag in the inbox summary.
- My review: Code review tab prefilled with drafts (edit/remove/add), Approve /
  Request changes / Comment only / Skip; inbox card `post` / `skip`. Posting =
  inline only, team drafts prefixed (`review.comment_prefix`), recorded per
  comment (no double-post on resume), out-of-diff comments skipped + logged.
- Watch: new head → incremental pass (since last reviewed head, previous comments
  re-checked); merged/declined → DONE.
- App: Reviews tab, Workflows tab (both lifecycles, live counts per step).
- Sandbox E2E 2026-10-19 (Haiku, calc PR 5 with planted bugs): 4 rounds
  (new per round 4/2/2/1, saturated), 11 kept / 9 rejected (6 duplicates caught by
  verifier), 28 jobs, $0.05; posting + verdict + skip of out-of-diff comment OK;
  new commit → incremental pass. Late rounds padded "major" severity on Haiku →
  verifier/gap_hunter prompts tightened (realistic inputs only).
- Not yet: replies to author responses on our threads, UAT on PR testing URL,
  GitLab, live Bitbucket check (needs secrets/bitbucket.env).

## Real data — 2026-10-19
- Active profile `r2b2`. Bitbucket without `secrets/bitbucket.env` goes through
  `bkt api` (the CLI's own login); token file still wins when present.
- `vcs_defaults.workspace` / `source_dir` fill each repo's workspace and checkout
  (r2b2: carodaio, ~/PhpstormProjects/caroda/<repo>); sales-agent and
  ad-buyer-gateway base `main`.
- `dat serve` starts without `secrets/jira.env`: issue track paused (logged),
  reviews run without the Jira ticket. Live check: `dat review-requests` → 6 PRs.
- Sandbox leftovers CALC-2/3 set to DONE (repo `calc` isn't in r2b2).
- Secrets moved to one gitignored `.env` (`CLAUDE_TOKEN_<ID>`, JIRA_*, BITBUCKET_*;
  template `.env.example`); `secrets/` is gone (older notes above still say it).
  Containers get only `-e CLAUDE_CODE_OAUTH_TOKEN` by name, value via the docker
  process env.
- Jira via `acli` (OAuth browser login) when .env has no JIRA_TOKEN: search lists
  keys (acli search can't return comments/dates), then `view` per key, 8 at a
  time (~5 s for 13 tickets). Comment authorship checked: by_me correct.
- Speed (2026-10-19): review requests across 25 repos in parallel, Bitbucket user
  looked up once (30 s → 1.7 s); Jira accountId cached in data/cache/jira-me
  (tickets 5.4 s → 2.3 s); Tickets/Reviews tabs show the last result from
  data/cache/*.json instantly and refresh behind it. App no longer auto-runs the
  Haiku credential probe; only "Refresh now" does (agent runs update usage anyway).
- Usage tab (2026-10-19): tokens + cost per model (24 h / 7 d / 30 d / all) from
  `job_finished.models` (per-model `modelUsage` of the CLI result; older events
  backfilled from transcripts). Cost = API list-price equivalent.
- Quota chart (2026-10-19): every credential reading (agent runs, "Refresh now")
  goes to `quota_samples`; Usage tab charts 5 h / weekly utilization per
  credential as step lines (no interpolation), drops to 0 at resets, 90% pool
  line. Backfilled from today's job transcripts.
- Quota per action (2026-10-19): `dat_core::quota` splits each measured window
  rise between two readings among the credential's jobs running then (cost ×
  overlap); rises with no team job stay unallocated (my own sessions). Shown as
  "≈ 5 h x% · weekly y%" on timeline jobs, job panel, issue summary and inbox
  cards. App now depends on dat-core. Real data check: 26 / 2 pp measured = allocated.
