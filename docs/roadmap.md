# Roadmap

Rebuild in milestones. Each ends in something runnable with a pass/fail **exit check**. Code is
ported from `main` per part ([ADR 0001](adr/0001-rebuild-and-port-per-part.md)); port its tests
with it. Durations are not estimated until M0 shows the pace.

## M0. Skeleton and harness
- Cargo workspace with empty crates from [02-containers](architecture/02-containers.md).
- `scripts/check`: `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`, dependency-rule
  test (`cargo metadata`), `cargo deny check`.
- `clippy.toml` with `disallowed_methods`/`disallowed_types` and lint messages naming the fix;
  `allow_attributes_without_reason` on; each `AGENTS.md` rule a tool can check is marked
  `(enforced: …)` and has its check (ADR 0024): clippy `unwrap_used` (outside tests) and
  `wildcard_enum_match_arm`; `anyhow` only in `dat` in the dependency-rule test; workspace
  members match the crate table in 02-containers; no `Manager`/`Helper`/`Util` names; no
  `hack|workaround|for now|XXX` comments outside tests. These land before the first port, so
  ported code meets them from the start.
- CI runs `scripts/check`; `AGENTS.md` in place.
- **Exit:** a fresh agent clones, runs `scripts/check`, gets green; breaking a dependency rule or
  any `(enforced: …)` rule turns it red.

## M1. Local end to end (no network)
- `core` types, `workflow` state machine (issue track, routes on team + single-agent engines,
  suspension, checks from package), `store` (schema, migrations, transactional save).
- Local tracker and local VC connectors; `repo` runtime on this machine (Docker), egress proxy,
  gates; agent runner (Claude CLI stream parsing); model subscription pool.
- CLI only: the M1 commands of [cli.md](parts/cli.md) (`serve`, `start`, `inbox`, `answer`, `stop`, `creds`, …).
- Model subscriptions per [subscriptions.md](parts/subscriptions.md); PR pipeline (rebase, squash,
  CI failure card, templates) per [workflows.md](parts/workflows.md#pr-pipeline), against the local VC.
- Port from `main`: `crates/core`, `flow.rs` handlers (decide/execute split), `runner.rs`,
  `gates.rs`, `git.rs`, `pool.rs`, `crates/proxy`, `tracker.rs`/`vcs.rs` local parts,
  `prompts/`, `schemas/`, `config/agents.yaml` (roles move to `claude-opus-5-5` with an explicit
  `effort` per [workflows.md](parts/workflows.md#packages), `pr_writer` stays `claude-haiku-5-5`).
- Role definitions for every M1 role (`mode`, `tools`, `skills`; `mcp` stays empty until M2) and
  one distilled skill per role in `packages/team/skills/`
  ([knowledge.md](parts/knowledge.md#skills-for-roles)); `plan_reviewer` on the `full` route
  ([workflows.md](parts/workflows.md#plan-review-team-engine)).
- **Eval set (Q0):** 25 tickets taken from `main`'s run history (6 small, 15 multi-chunk,
  4 review-track; multi-chunk weighted so `full`-route roles like `plan_reviewer` can be judged), frozen with their repo SHA and acceptance criteria, replayed
  against the local tracker/VC. `dat eval <package@version>` records pass rate (Q0 definition),
  cost per run and checks answered with "changes"; results kept per package version and compared
  on every prompt, role or package change. The M8 judge experiment uses the same set.
- Spike: Claude/Codex CLIs behind the proxy with an injected credential (result into ADR 0012);
  the same spike confirms the Codex flags for model ID and effort and their level mapping (Claude
  confirmed 2026-11-15; result into [runtimes.md](parts/runtimes.md#agent-cli-invocation)).
- **Exit:** sandbox e2e: a local ticket reaches a local PR through plan approve and local review,
  using Haiku; restart mid-run resumes; transition-table test walks every edge; the eval set runs
  and records a baseline for `team` and `light` with each run forced to its heaviest route, then
  with routes picked by triage, and on `full` with and without `plan_reviewer`; `package check`
  refuses a role with an unknown skill or a write tool on a `mode: ro` role (test); a recorded
  stream whose `init` or `assistant` model differs from the role's, or whose `init` lists an MCP
  server, plugin or skill the job wasn't given, fails the job (test, from fixtures).

## M2. Real connectors and the review track
- Connections model, auth resolution, whoami + scope tests, `dat doctor`.
- Jira (API + `acli`), hosted VC (GitHub, GitLab, Bitbucket), CI status, write-back.
- Review track (context, loop, my review, watch), `review.auto`; nit backlog and `cleanup_proposal`;
  `rule_key` on findings (category from a fixed list + free sub-key) counted per repo; no
  proposals yet (ADR 0024).
- MCP gateway ([gateway.md](parts/gateway.md)): servers, grants, OAuth login, prefetch, optional
  `log_checker` role. Port: `crates/mcp-gateway`, `mcp.rs`.
- Role definitions and distilled skills for the review-track roles; M1 roles get their `mcp:`
  lists ([knowledge.md](parts/knowledge.md#skills-for-roles)).
- **Exit:** one real ticket → draft PR on a test repo per VC provider; one real review drafted
  and submitted; expired token shows `expired` before a run starts.

## M3. UI
- `api` crate, Tauri shell, hash routes, Needs you, Runs, Run detail, Start, Usage, Settings
  (Connections with repo picker, Subscriptions, Packages).
- ESLint in `scripts/check` for `app/`, with the restricted hooks/timers rule from `AGENTS.md`
  (warning while porting, error once the replacement hooks exist).
- dat's own feature map (`docs/feature-map.md`): every screen and action, used by agents to name
  screenshots and verify UI changes by driving the app.
- Usage shows the repeat-finding rate per repo (kept findings whose `rule_key` already occurred)
  and the escape rate (CI failures, reverts, remote "changes requested" after local approve).
- Inbox items rendered from data; tray, notifications; profile `features:`; Settings → Packages
  with per-package state diagrams and run counts.
- Spike: the `api` socket crossing into WSL2 stays owner-only (result into threat model #16).
- Review screen ([review.md](parts/review.md)): risk tiers by rule, trace, verified findings,
  evidence pack (gates, red → green, screenshots); approval requires every `must-read` hunk opened.
- **Exit:** a new member connects Jira + VC and starts a run without editing YAML; an approval
  missing a `must-read` hunk is refused, and a deleted assert, a lockfile change, a new lint
  suppression and an untraced hunk each land in `must-read` (tests); axe passes on
  every screen; app RSS measured and recorded in ADR 0005.

## M4. Compute units
- Compute daemon with tmux sessions (local first, then remote over LAN and relay), placement,
  move, drain, update; Terminals shows all sessions; attach to running jobs.
- `box` runtime (compose stacks) on any unit.
- Pairing only, no ssh transport; self-update from minisign-signed releases
  ([04-deployment](architecture/04-deployment.md#updates-and-releases)).
- Port: `worker/`, `crates/remote`, `crates/relay`, `stack.rs`, `boxshell/`, `agent_term.rs`, `update/`, `release/`.
- **Exit:** a job on a remote worker survives a dropped link and returns its result; member
  attaches to it from the phone.

## M5. Chat
- Conversations, model adapters, read-only chat runtime, start/follow runs, answer checks in chat,
  draft a package → `asset_approve` → install; chat tools via the gateway, read-only dat debug tools
  (`run_timeline`, `job_log`, `ticket_status`, …) served by `api`.
- Role definitions and distilled skills for the chat roles
  ([knowledge.md](parts/knowledge.md#skills-for-roles)).
- **Exit:** a chat request becomes a run that reaches local review; a chat-drafted package passes
  `package check` and installs after approval; chat explains a stuck test run from `run_timeline` and
  its proposed `retry` needs a click.

## M6. Team layer
- org (members, tokens, scopes, audit), hosted relay (admission, room quotas), shared machines with
  admission and per-member usage.
- Team profile and workflow catalogue start as **git repos** (ADR 0015); signed tags and
  `allowed_signers`/`revoked` for executable assets (ADR 0016).
- Port: `crates/org`, org-relay deploy.
- **Exit:** two members share one machine; neither can attach to or read the other's sessions;
  a team profile change reaches both.

## M7. Knowledge server
- The server is an MCP server; starts as a small MCP server over the git catalogue + grep, behind the gateway; a server only when numbers call for it.
- Asset manifest (`manifest: 1`), gateway tools (`search_assets`, `get_asset`, `get_facts`, `propose_fact`,
  `search_code`), assets mounted at job start with pinned versions, signed hooks/MCP configs.
- Learned facts with 3-confirmation rule; `tool_stats` for gateway pruning and the judge prompt shared
  through the server.
- Code index: access per ADR 0014 (confirm at M7); storage chosen after repo count/size are known.
- **Exit:** an agent finds a function in another company repo via `search_code`; a hook returned
  by `get_asset` is never executed (test); unsigned or revoked hook refused (test); jobs record
  assets used.

## M8. Crawl runtimes and borrowed ideas
- `own-site-crawl` and `web-crawl` runtimes (Playwright image); the `Uat` state and `uat` role on
  `own-site-crawl` ([workflows.md](parts/workflows.md#pr-pipeline)), walking the repo's feature
  map ([knowledge.md](parts/knowledge.md#feature-map)).
- EGM: skills in chat (can start at M5), design-first package, drift check before local review.
- TokenEconomizer: failure-loop judge behind a measurement, gateway tool pruning.
- Guardrails: `guardrail_proposal` on 3 kept findings with the same `rule_key` from distinct runs,
  turned on only if the M2–M7 counts show real repeats (ADR 0024).
- Review: mutation testing on changed lines; trust per package/repo (sampled `skim` hunks only
  with a good measured record).
- **Exit:** judge kept only if the eval set (Q0) shows lower cost per run at equal or better pass rate.

## Threat-model checks per milestone
| Check (threat model #) | Milestone |
|---|---|
| Runtime holds no credential; proxy injects the model credential (CLI OAuth spike result in ADR 0012) (1, 11) | M1 |
| Egress denied outside allowlist; foreign model key refused; registries only via mirror (2) | M1 |
| Private registry token only in the mirror; other repos' jobs get 403; publish refused; `registries:` in a worktree ignored (25, ADR 0023) | M1 |
| Edits to gate-executed files become a local-review finding (12) | M1 |
| Package below the check floor refused (14) | M1 |
| Fact needs distinct-source confirmations + approval for team-wide (13) | M7 |
| No outbound write outside allowed states (3) | M1 |
| Gates come from profile, not worktree (4) | M1 |
| Pairing and attach scope (6, 7) | M4, M6 |
| Box `open` mode only from profile, no private addresses (24) | M4 |
| Hooks never fetched by agents (5) | M7 |
| Knowledge filtered by repo access, checked server-side (9) | M7 |
| Indexing credential only on the team server (15) | M7 |
| Every check answer evented (10) | M1 |
| Proxy job keys scoped and expiring (17); intent text redacted (18); size limits (8) | M1 |
| `api` socket owner-only + install token (16); phone limited to shared commands (19); `skip` only tool-verified (21) | M3 |
| Team profile commits signed and verified (20) | M6 |
| Chat debug tools read-only, fixes only by member click; gateway token read-only (22); MCP write tools in chat confirmed (23) | M5 |
