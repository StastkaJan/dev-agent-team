# Parity with `main`

Every user-facing feature of `main` (its `docs/features/`, `docs/reference/` and code) and where
the rebuild covers it. **Kept** = same behaviour, ported; **changed** = new design, linked;
**dropped** = not carried over, with the reason. Update the row in the same change as the spec.

Compared up to `main` at `5d5ecfb` (2026-11-11).

## Decisions (Jan Šťástka, 2026-11-10)
| Question | Decision |
|---|---|
| UAT | Optional `Uat` state after CI: a `uat` role in the `own-site-crawl` runtime against the resolved testing URL. Lands at M8; until then `CiWait → RemoteReview`. |
| Workers over ssh | Dropped ([ADR 0019](adr/0019-pairing-only-no-ssh-workers.md)). Every machine pairs (Noise over LAN or relay); ssh is only how a member may reach a machine to install dat. |
| Production log check | `log_checker` stays an optional package role; the gateway runs its declared prefetch at job start ([gateway.md](parts/gateway.md)). |
| App packages | Profile `features: [coding, reviews, chat]`; UI hides disabled screens, serve refuses their requests ([ui.md](parts/ui.md#features)). |
| Nit backlog | Kept: per-repo backlog, `cleanup_proposal` inbox item at the threshold ([workflows.md](parts/workflows.md#findings-and-nits)). |
| `review.auto` | Kept, default `false`. |
| Workflows tab | Folded into Settings → Packages: each package's generated state diagram with run counts. |
| CLI | Mirrors `api`: every read and request has a command ([cli.md](parts/cli.md)). |
| Boxes off Linux | `box` runtime needs Sysbox: Linux, or WSL2 when `dat doctor`'s Sysbox probe starts a test box; other units take `repo` and `chat` jobs. |
| Box `open` network | Kept, set only in the profile's repo entry; shown in the review evidence ([ADR 0020](adr/0020-box-open-network-mode.md), threat model #24). |
| Release signing | Releases stay minisign-signed (pinned key; manifest built from `policy.json`); ADR 0016 covers catalogue assets only. |
| Old `state.db` | No import; finish or stop runs on `main`, start fresh ([data-model.md](data-model.md#migration-from-main)). |
| Per-run budget | None by default; the team profile may set one; hitting it escalates. |
| Worktree retention | 7 days after Done, then a `cleanup` effect. |
| Refresh intervals | Connection test cached 10 min; team profile fetched on start and every 10 min. |
| Issue-track CodeReview | Runs the review track's loop as a sub-flow. |
| Secret store | OS keyring when available, else a 0600 `.env` (reported by `doctor`). |
| Second tracker | GitHub Issues. |
| Chat | Conversations private to the member; chat may start review-track runs. |
| Shared machines | Per-member slots; team view shows run key, member, machine, state, since only. |
| Review evidence | Mutation testing bounded at 10 min; sampling `skim` hunks opt-in per member at M8. |
| `tests_approve` check | Not now; revisit with eval data. |
| Eval set (Q0) | 25 tickets from `main`'s history: 6 small, 15 multi-chunk, 4 review-track. |
| Targets | Q6 setup within 15 min; Q7 attach within 2 s. |
| Timeouts | Tracker/VC API 30 s; push 5 min + 1 min per 100 MiB; gateway tool call 60 s; relay keepalive 30 s. |
| Crawl runtimes | Playwright image; `own-site-crawl` hits a preview only after CI is green on that SHA. |
| Rebuild checkpoint | 8 weeks to a working M1 (ADR 0001's revisit bound; that ADR is accepted, so it isn't edited). |
| Thresholds | Q2 recovery ≤ 1 poll interval; catalogue becomes a server at 200 assets or search > 2 s (ADR 0015); protocol scheme revisited past two supported versions (ADR 0017). |
| Spikes | CLI token injection behind the proxy (ADR 0012) in M1; `api` socket into WSL2 owner-only (#16) in M3. |

## Ticket → PR
| Feature on `main` | Status | Where |
|---|---|---|
| "My tickets" from Jira / local tracker, search and filters | kept | [connectors.md](parts/connectors.md#ticket-connector), [ui.md](parts/ui.md) Start |
| Start from app, `dat start`, trigger comment (`@claude`) | kept | [connectors.md](parts/connectors.md#ticket-connector), [cli.md](parts/cli.md) |
| Triage with questions (`needs_info`) | kept | [workflows.md](parts/workflows.md#tracks-and-states) |
| Planning; plan approval for big tickets (>3 chunks, >1 repo, schema/API change, label) | changed: `plan_approve` declared by the package | [workflows.md](parts/workflows.md#user-checks) |
| Tests-first chunk loop, red check, dispute + manager tiebreak, gate fix rounds | kept | [workflows.md](parts/workflows.md#chunk-loop-team-engine) |
| Findings routed to the role that owns the fix (`fix_by`); tiebreak instruction re-reviewed; an escalation answer buys a replan; setup blocks only before the baseline (`main`, 2026-11-13) | kept | [workflows.md](parts/workflows.md#chunk-loop-team-engine) |
| `chunk_lead` at the loop's escalation points (`retry`, `route`, `reclassify`, `request_replan`, `escalate`) | new, proposed (ADR 0021) | [workflows.md](parts/workflows.md#chunk-loop-team-engine) |
| Replans get `done_chunks`; finished chunks are never planned again (`main`, 2026-11-12) | kept | [workflows.md](parts/workflows.md#chunk-loop-team-engine) |
| Implementer can't edit tests, test author can't edit src | kept | [runtimes.md](parts/runtimes.md#mounts-per-role) |
| Self code review per lens + verifier | kept | [workflows.md](parts/workflows.md#routes), [review.md](parts/review.md) |
| `VERIFY` (QA, pentest roles) | dropped: configured on `main` but never called; folded into `CodeReview` | [workflows.md](parts/workflows.md#tracks-and-states) |
| Local review before push (`review_before_pr`) | changed: `local_review` check, risk tiers | [review.md](parts/review.md) |
| Rebase on newest base, gates after rebase, squash, push, draft PR | kept | [workflows.md](parts/workflows.md#pr-pipeline) |
| Push lease from the run's own known tip (not the tracking ref); continue someone's existing PR branch; crash-safe push adoption | kept | [workflows.md](parts/workflows.md#pr-pipeline) |
| Lost connection to tracker/VC retried up to 30 min before escalating; escalated run stays resumable | kept | [05-crosscutting](architecture/05-crosscutting.md#errors-bounds-and-suspension) |
| Coverage-only chunks count as `refactor`; a behaviour chunk whose tests can't fail escalates | kept | [workflows.md](parts/workflows.md#chunk-loop-team-engine) |
| CI wait, fix from failing log, `ci_failure` card when the log is unreadable | kept | [workflows.md](parts/workflows.md#pr-pipeline) |
| "Known flaky: rerun once" | dropped: in `main`'s feature doc only, not in its code | — |
| UAT on a testing URL, `ready_check`, `draft_until_uat` | changed: M8, `own-site-crawl` | [workflows.md](parts/workflows.md#pr-pipeline) |
| PR ready, tracker comment once (`comment_on_pr`), inbox ping | kept | [workflows.md](parts/workflows.md#pr-pipeline) |
| PR monitor: new review comments re-plan, merge → done | changed: `remote_review` check | [workflows.md](parts/workflows.md#user-checks) |
| Templates: PR body, commit message, tracker comment; required PR sections/fields | kept | [workflows.md](parts/workflows.md#pr-pipeline) |
| Nit backlog → cleanup issue proposal | kept; new code (`main` has the profile key, its code never read it) | [workflows.md](parts/workflows.md#findings-and-nits) |
| Ticket-less runs from chat (`start-chat`) | changed: `start_run` intent | [chat.md](parts/chat.md) |

## PR review (review track)
| Feature on `main` | Status | Where |
|---|---|---|
| Open PRs where I'm a requested reviewer, all repos | kept | [connectors.md](parts/connectors.md#vc-connector) |
| Lenses, verifier, gap hunter, min/max rounds, "needs rework" flag | kept | [workflows.md](parts/workflows.md#review-track) |
| Drafted inline comments, edit, Approve / Request changes / Comment / Skip | kept | [workflows.md](parts/workflows.md#review-track) |
| Nothing posted before submit; per-comment idempotent posting; stale submission refused | kept (effects outbox) | [workflows.md](parts/workflows.md#review-track), ADR 0013 |
| Incremental pass on new commits | kept | [workflows.md](parts/workflows.md#review-track) |
| `review.auto` | kept, off by default | [workflows.md](parts/workflows.md#review-track) |
| `light` engine review: one reviewer (+ Codex reviewer), no verifier | kept as the `standard` route | [workflows.md](parts/workflows.md#routes) |

## Chat
| Feature on `main` | Status | Where |
|---|---|---|
| Claude/Codex via subscriptions; OpenAI, Gemini, Mistral, Groq, xAI, DeepSeek, OpenRouter, Ollama | kept (OpenAI-compatible adapter) | [chat.md](parts/chat.md#models) |
| Streaming, thinking level, stop button | kept | [chat.md](parts/chat.md#models) |
| Skills menu (repo `.claude/skills`, `skills/`) | changed: AI assets | [chat.md](parts/chat.md), [knowledge.md](parts/knowledge.md) |
| Hand a thread to the team as a run | kept | [chat.md](parts/chat.md) |
| Chat proposes settings changes | changed: only as confirm cards; chat never edits settings | [chat.md](parts/chat.md#rules) |

## Inbox, runs, usage
| Feature on `main` | Status | Where |
|---|---|---|
| One inbox: needs info, plan review, escalation, PR ready, PR review, re-login, MCP login/down | changed: rendered from data | [workflows.md](parts/workflows.md#user-checks), [ui.md](parts/ui.md#inbox-items) |
| Desktop notification per item, tray count, stays in tray on close | kept | [ui.md](parts/ui.md#tray-and-notifications) |
| `dat answer` with approve / retry / stop / free text | kept | [cli.md](parts/cli.md) |
| Run detail: timeline, jobs with live transcript, findings, cost, tokens, quota | kept | [ui.md](parts/ui.md#run-detail-runskey) |
| Stop | kept | [workflows.md](parts/workflows.md#suspension) |
| Move a run to another worker | kept | [compute-units.md](parts/compute-units.md#placement) |
| Workflows tab | changed: Settings → Packages | [ui.md](parts/ui.md#settings--packages) |
| Usage: cost/tokens per model, quota over time, spend per run and role | kept | [ui.md](parts/ui.md), [subscriptions.md](parts/subscriptions.md) |

## Subscriptions and quota
| Feature on `main` | Status | Where |
|---|---|---|
| Pool of Claude/Codex subscriptions + optional API key, 5 h / 7 d usage | kept | [subscriptions.md](parts/subscriptions.md) |
| Sticky credential, auto-switch, quota wait, reset to checkpoint | changed: `quota` suspension | [subscriptions.md](parts/subscriptions.md) |
| Re-login item for an invalid credential | kept | [subscriptions.md](parts/subscriptions.md) |
| Add / replace / remove / refresh in app or `dat creds` | kept | [subscriptions.md](parts/subscriptions.md), [cli.md](parts/cli.md) |

## Isolation, gates, boxes
| Feature on `main` | Status | Where |
|---|---|---|
| One container per agent call, non-root, limits, no Docker socket | kept | [runtimes.md](parts/runtimes.md) |
| Only the model token enters; tracker/VC credentials stay on the host | changed: proxy injects the model credential | ADR 0012 |
| Per-job egress allowlist via proxy | kept | [runtimes.md](parts/runtimes.md#kinds) |
| Read-only refs of all profile repos (`/refs/<repo>`) | kept | [runtimes.md](parts/runtimes.md#mounts-per-role) |
| Gates on the host: setup (with stamp), test, lint, typecheck, build | kept | [runtimes.md](parts/runtimes.md#gates) |
| Sysbox boxes, compose stack, `proxy`/`open` network, admission, reaper, sweeps, fixer | kept | [runtimes.md](parts/runtimes.md#box) |
| Box secret files (`files:`) | kept, dev/test only | [runtimes.md](parts/runtimes.md#box) |
| Agent box shell (`agent_shell`, guard restores read-only paths) | kept | [runtimes.md](parts/runtimes.md#box) |
| Glob test layouts (tests beside the code), guard put-back with `put_back` feedback | kept | [runtimes.md](parts/runtimes.md#mounts-per-role) |
| Agent terminal (interactive Claude/Codex in a hardened container) | kept | [runtimes.md](parts/runtimes.md#kinds) |
| `dat stack gate / ls / down / images` | kept | [cli.md](parts/cli.md) |

## Workers, remote, relay, org
| Feature on `main` | Status | Where |
|---|---|---|
| ssh workers (`dat worker rpc` over ssh, setup over ssh) | dropped: one pairing path | [compute-units.md](parts/compute-units.md#transport-and-pairing) |
| Paired workers via relay or direct, fingerprint check, `--replace`, `--update-endpoints` | kept | [compute-units.md](parts/compute-units.md#transport-and-pairing) |
| Drain, remove (refused while runs/cleanups use it), controllers list, pending cancel | kept | [compute-units.md](parts/compute-units.md#machine-lifecycle) |
| Worker self-update: signed release, drain, swap, health check, rollback, downgrade guard | kept | [compute-units.md](parts/compute-units.md#self-update), [04-deployment](architecture/04-deployment.md#updates-and-releases) |
| Laptop status messages per worker condition | kept | [compute-units.md](parts/compute-units.md#status-shown-to-the-member) |
| Supported link envelope (1 Mbit/s, 300 ms, blob and tunnel limits, `history_depth`) | kept | [compute-units.md](parts/compute-units.md#supported-envelope) |
| Phone app: Noise pairing (QR), inbox, answers, reviews, terminals; direct or relay | kept | [ui.md](parts/ui.md), [compute-units.md](parts/compute-units.md) |
| Phone pairs with several hosts and switches between them | kept | [ui.md](parts/ui.md#phone-hosts) |
| Pairing code uses the Tailscale IP on a wildcard listener | kept | [compute-units.md](parts/compute-units.md#transport-and-pairing), [ui.md](parts/ui.md#phone-hosts) |
| Host terminals (tmux) from desktop and phone | kept | [compute-units.md](parts/compute-units.md#model) |
| `dat-relay` self-hosted (room allowlist) and hosted (token admission, room quotas) | kept | [team.md](parts/team.md#relay) |
| `dat-org`: orgs, handles, member/machine tokens, scopes, expiry, revocation, audit, retention | kept | [team.md](parts/team.md) |
| Org + relay deploy script (systemd, Caddy, journald 14 days) | kept | [team.md](parts/team.md#relay), [04-deployment](architecture/04-deployment.md) |

## MCP
| Feature on `main` | Status | Where |
|---|---|---|
| `dat mcp add / tools / allow / login` (bearer or OAuth) | kept | [gateway.md](parts/gateway.md) |
| Grants per job, tool allowlist, `deny_args`, arg and time-range limits, result cap, redaction, audit | kept | [gateway.md](parts/gateway.md) |
| Prefetch sets (e.g. Loki snapshots) into `/job/input.json` | kept | [gateway.md](parts/gateway.md#prefetch) |
| `log_checker` role | kept as an optional role | [gateway.md](parts/gateway.md#prefetch) |
| Worker jobs reach the gateway through the forwarder | kept | [gateway.md](parts/gateway.md#jobs-on-other-machines) |
| Repo-level `mcp:` tools for every job of the repo | kept | [gateway.md](parts/gateway.md#grants) |

## Packages, config, CLI, release
| Feature on `main` | Status | Where |
|---|---|---|
| `team` and `opus-light` packages | changed: `light` | [workflows.md](parts/workflows.md#packages) |
| Every run of a package takes its whole path | changed: per-run route (`quick`/`standard`/`full`) picked at triage, promoted on evidence (ADR 0022) | [workflows.md](parts/workflows.md#routes) |
| Install from Git, scaffold (`package-new`), validate, share as draft PR | kept | [workflows.md](parts/workflows.md#packages), [cli.md](parts/cli.md) |
| Run keeps its package version | kept | [workflows.md](parts/workflows.md#packages) |
| Profiles with per-user local overlay | kept | [team.md](parts/team.md#team-profile-flow) |
| App packages (Coding / Reviews / Chat toggles) | changed: `features:` | [ui.md](parts/ui.md#features) |
| Settings: profile, setup check, tracker, packages, secrets, repos, workers | changed: Connections, Machines | [ui.md](parts/ui.md) |
| `dat doctor` | kept | [cli.md](parts/cli.md), [connectors.md](parts/connectors.md) |
| `dat run ROLE --input FILE` (one role, for testing) | kept | [cli.md](parts/cli.md) |
| Releases: tarball, minisign manifest, `policy.json`, desktop install, Android build | kept | [04-deployment](architecture/04-deployment.md#updates-and-releases) |
| Services run from a `bin/` copy so a rebuild can't crash them | kept | [04-deployment](architecture/04-deployment.md#updates-and-releases) |
| Dev scripts (Jira snapshot import, event watcher, quota summary, e2e and acceptance scripts) | port per part with their tests | [roadmap.md](roadmap.md) |
