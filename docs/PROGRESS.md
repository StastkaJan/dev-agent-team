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
- Egress: `dat-agents` internal network + `dat-proxy` (CONNECT only, per-job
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
2. Tauri app (tray, inbox, notifications): needs
   `sudo apt install -y libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libssl-dev`.
Until the app exists: `dat inbox` / `dat answer <id> <text>` + notify-send.
