# Changes against `main`

`main` is refactored in place ([ADR 0025](adr/0025-refactor-main-in-place.md)), so **every
feature of `main` is kept unless this file lists it**. This file lists only what the design
deliberately changes, drops or adds, and when ([roadmap.md](roadmap.md): E0 to E4, or "later"; numbering of [ADR 0027](adr/0027-measured-fixes-first-extraction-on-fakes.md)).
A change not listed here is a regression. Add the row in the same change as the spec.

Checked against `main` at `0659c35` (2026-11-13) by the audit of 2026-11-16; `main` has since
added the refactor triage gate, `/grill-me` and a third-dispute rule (`13971ad`..`a8956d5`), every
sonnet role on opus (`f03726e`, changes cost against the baseline), and peer repos (`7ae67a4`..`5c0429b`,
`flow.rs` +4,000 lines), all kept.

## Decisions (Jan Šťástka, 2026-11-10)
Decisions for the rebuild's target design. Since ADR 0025 they are proposals for `main`, not
accepted changes: a row applies only when a step or a "Later" change takes it up.

| Question | Decision |
|---|---|
| UAT | Browser check ([ADR 0030](adr/0030-browser-check-both-tracks.md)): the `uat` role runs the repo's skill. Issue track: `UatLocal` before `CodeReview` (the run's build served into real pages) and `Uat` after CI (staging URL); review track: `Uat` beside `Loop`. Until it lands, `CiWait → RemoteReview`. |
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
| Targets | Q6 setup within 15 min; Q7 attach within 2 s. |
| Timeouts | Tracker/VC API 30 s; push 5 min + 1 min per 100 MiB; gateway tool call 60 s; relay keepalive 30 s. |
| Crawl runtimes | Playwright image; `own-site-crawl` hits a preview only after CI is green on that SHA. |
| Thresholds | Q2 recovery ≤ 1 poll interval; catalogue becomes a server at 200 assets or search > 2 s (ADR 0015); protocol scheme revisited past two supported versions (ADR 0017). |
| Spikes | CLI token injection behind the proxy (ADR 0012) in M1; `api` socket into WSL2 owner-only (#16) in M3. |

Void since ADR 0025: "no import of the old `state.db`" (E3 migrates it), the 8-week rebuild
checkpoint, and the 25-ticket eval set (a replayed set is in the roadmap's "Later"). Milestone names in the
rows above ("M8") read as "later" ([roadmap](roadmap.md#superseded-milestones)).

## Changes in the scheduled steps
| On `main` | Change | Step |
|---|---|---|
| The refiner must name a repo from the list even when none fits; the run starts in a wrong one | it may return none; triage asks "Which repo?" and says to add a missing repo to the profile | E0 |
| An error while waiting stores a waiting state as `prev`; `retry` then resumes `ESCALATED` with no card | a stored `prev` is never a waiting state | E0 |
| `WAITING_QUOTA` with no `prev` resumes `TRIAGE` on both tracks | review track resumes `REVIEW_CONTEXT` | E0 |
| Only `reqwest` connect/timeout errors count as offline; Bitbucket client has no timeout | 5xx, 429, body-read and `bkt`/`acli` network failures retry; 401/403 escalate with "log in again"; 45 s timeout | E2 |
| Recurring escalation causes (package parse mid-run, …) | one behaviour commit per cause seen in 3+ runs | E3 |
| Decisions of `App::step`, `handle`'s guards, `waiting_for_me`, `waiting_host` | `workflow::step` returning a `Decision` applied by the single writer; transition table checked there; behaviour unchanged | E4 |
| Decisions inside the other handlers | same, per handler | later |
| States `WAITING_QUOTA`, `WAITING_HOST`, `ESCALATED` | one suspension with the state to resume (ADR 0004) | later |
| Outbound writes made inline, each with its own crash guard | effects outbox with idempotency keys (ADR 0013) | later |
| Auth resolved in eight files; Bitbucket outside the hosted VC path | one resolution, whoami + scope test, status chip (ADR 0006) | later |
| An invalid or missing subscription only parked the run in `WAITING_QUOTA` | one `relogin` inbox item per model provider without a usable login | done |

## Proposed changes, not scheduled
Each needs its entry condition from the [roadmap](roadmap.md#later-each-needing-evidence-first).

| On `main` | Proposed change | Spec |
|---|---|---|
| Plan approval hard-coded for big tickets | `plan_approve` declared by the package; check floor | [workflows.md](parts/workflows.md#user-checks) |
| Local review before push (`review_before_pr`) | `local_review` check with risk tiers | [review.md](parts/review.md) |
| `PR_READY` / `PR_MONITOR` | `remote_review` check | [workflows.md](parts/workflows.md#user-checks) |
| Every run of a package takes its whole path | per-run route picked at triage, promoted on evidence (ADR 0022) | [workflows.md](parts/workflows.md#routes) |
| `team` and `opus-light` packages | `opus-light` renamed `light`; needs a rule for runs pinned to the old id | [workflows.md](parts/workflows.md#packages) |
| Single-agent ticket runs skip `CODE_REVIEW` | `quick` / `standard` go through `CodeReview` | [workflows.md](parts/workflows.md#routes) |
| Team `CODE_REVIEW` is one self-review pass | runs the review track's loop as a sub-flow | [workflows.md](parts/workflows.md#engines) |
| Codex reviewer only when chosen at start (`--codex`) | added whenever a Codex credential exists | [workflows.md](parts/workflows.md#routes) |
| — | `chunk_lead` (ADR 0021), `plan_reviewer` | [workflows.md](parts/workflows.md#chunk-loop-team-engine) |
| Model aliases (`opus`, `haiku`), no effort setting | exact model IDs and `effort` per role | [workflows.md](parts/workflows.md#packages) |
| PR opened as draft only with `uat` + `draft_until_uat` | always draft until CI is green | [workflows.md](parts/workflows.md#pr-pipeline) |
| `UAT` state is a pass-through (`draft_until_uat` and UAT-provided fields are live) | `uat` role runs the repo's skill, in both tracks and before the PR | [workflows.md](parts/workflows.md#browser-check) |
| CI fix always returns to `PLANNING` | `full` route returns to `Chunks` | [workflows.md](parts/workflows.md#tracks-and-states) |
| `nit_batch_threshold` in the profile, never read | nit backlog → `cleanup_proposal` (new code) | [workflows.md](parts/workflows.md#findings-and-nits) |
| `start-chat` | `start_run` intent from chat; follow and answer in chat | [chat.md](parts/chat.md) |
| Chat skills from `skills/` and repo `.claude/skills`; "save skill" writes `skills/<name>` | AI assets from the catalogue; `asset_approve` | [chat.md](parts/chat.md), [knowledge.md](parts/knowledge.md) |
| Chat MCP: per-thread server ticks, allowed tools run freely | non-read-only calls need a confirm card | [chat.md](parts/chat.md#rules) |
| Chat threads in localStorage (100) | in `state.db`, with export | [chat.md](parts/chat.md) |
| Inbox cards hard-coded per kind | rendered from the item's actions | [ui.md](parts/ui.md#inbox-items) |
| Workflows tab | Settings → Packages | [ui.md](parts/ui.md#settings--packages) |
| App packages (Coding / Reviews / Chat) | profile `features:` | [ui.md](parts/ui.md#features) |
| Settings sections; explicit "Save changes" | Connections wizard, Machines; instant apply | [ui.md](parts/ui.md) |
| Phone tabs Inbox / Reviews / Workflows / Terminals | Needs you / Runs / Chat / Terminals; **Reviews must stay** (spec to fix) | [ui.md](parts/ui.md) |
| Model token inside the runtime | proxy injects it (ADR 0012, spike first) | [runtimes.md](parts/runtimes.md) |
| Gates, boxes and writing roles reach public registries directly; private deps via `setup_host` with the app's VC login | read-only mirror (ADR 0023) | [runtimes.md](parts/runtimes.md) |
| Worker daemon and `dat remote serve` are two systems; terminals `dat-<n>` | one compute daemon, jobs in tmux sessions (ADR 0007) | [compute-units.md](parts/compute-units.md) |
| A run moves only before it has a worktree | move with worktree sync | [compute-units.md](parts/compute-units.md#placement) |
| Exact protocol number per hello | version range (ADR 0017) | [compute-units.md](parts/compute-units.md) |
| Job cap per worker set on the laptop | per-member slots set on the machine | [team.md](parts/team.md) |
| `dat creds --refresh` only; add/replace/remove in the app | `creds ls|add|replace|rm` | [cli.md](parts/cli.md) |
| CLI and app read `state.db` directly | everything through `api` | [cli.md](parts/cli.md) |

## Dropped
| On `main` | Why | When |
|---|---|---|
| `VERIFY` state, `qa` and `pentester` roles | configured, never reached (0 entries in the run history) | own commit after E4 |
| "Known flaky: rerun once" | in `main`'s feature doc only, not in its code | doc fix on `main` |
| ssh workers | one pairing path ([ADR 0019](adr/0019-pairing-only-no-ssh-workers.md)) | later, own change |

## Spec errors found by the audit (fix before the change they belong to starts)
- **Trigger** ([connectors.md](parts/connectors.md#ticket-connector)): says query match *or*
  trigger comment. `main` needs both, and only the member's own comments count. Keep `main`'s rule.
- **ADR 0023** says private dependencies today need a token in the box or `open`. `main` installs
  them on the host through `setup_host` with the app's login or the member's SSH key; the ADR
  rejects that path and git dependencies while [runtimes.md](parts/runtimes.md#gates) keeps
  `setup_host`. The mirror list also lacks Composer.
- **ADR 0020 / threat #24**: "agent sessions never get `open` egress" is not true when the agent
  box shell runs in an `open` box.
- **Phone transport** ([04-deployment](architecture/04-deployment.md)): "through the relay only"
  and "same commands as desktop". `main` dials direct first and serves a fixed shared command set.
- **Chat settings proposals**: `main` already applies them only on a click. Fixed 2026-11-30:
  chat.md now has the `settings` intent and "save skill".
- **Bounds** ([workflows.md](parts/workflows.md#packages)): `planning_rounds: 3` (`main`: 4),
  `chunk_review_rounds: 2` (`main`: 3 passes); disputes escalate on the third, not the second (`13971ad`);
  `required_fields` are asked at triage, not checked before the PR.
- **Model errors** ([04-deployment](architecture/04-deployment.md)): retries are not only the
  CLI's; `main` retries transient errors 3 times (30/60/90 s) from the checkpoint.
- **Data model**: `runs.key` as primary key collides on a re-run; `inbox.run NOT NULL` can't hold
  `relogin`, `mcp_login`, `cleanup_proposal`.
- **Eval numbers** differ between ADR 0021 (5 multi-chunk), ADR 0022 (15 tickets) and the roadmap.

## Behaviour of `main` the specs never mention
Kept by default. Listed so a later spec change doesn't remove it by omission.
- Flow: no-CI fallback (30 min without any CI status → continue); ticket edits re-enter the run
  (content hash; `NEEDS_INFO → TRIAGE`); triage picks the repo and adopts an existing PR;
  "request changes" from the app after the push, also on a finished run; finalize follow-up job;
  `review.self_review: false`; draft PRs left out of review requests; lockfiles and generated
  files excluded from "every file opened".
- Start options: package, `--instructions`, `--subagents`, `--codex` / `--no-claude`,
  `serve --max-jobs`, `--model` override for cheap e2e.
- Reviews: personal review without agents (`review-preview`, `review-submit`).
- Runtime: `dat-box -- test|lint|typecheck|build` in repos without a stack; repo `egress:` and
  `hosts:`; role keys `timeout_secs`, `image`, `mcp_max_calls`, `prefetch`, `egress`; box freeze
  while an agent container starts; Docker ≥ 28 and the isolated `dat-agents` network; static
  `dat-mcp` / `dat-proxy` and the glibc guard; `stack.max_boxes`; rules for box `files:`.
- Config and app: several profiles and switching, "Reset to team profile", "Update dat" from a
  source checkout, "Open config file", ticket list sorting and filters, package removal guards,
  chat thread options (system prompt, history, subscription choice, any model ID).
- Machines: `dat remote serve|pair|devices|relay`, paired-phone list and revoke, terminal folder
  allowlist (`remote.agent_terminal_dirs`, `max_terminals`), `worker check|status`, `hosts`,
  `drain --undo`, `connector rekey`, pre-auth flood limits, `setup_host` repos refused on workers,
  box files shipped to workers, release key rotation.
- Org and relay: `dat-org admin …`, `token self|recover`, `revoke --compromised`, the org↔relay
  service key, default quotas and retention.
- Agents: pipeline jobs start Claude with `--setting-sources user`, so no repo `CLAUDE.md`,
  `.claude/skills` or `.claude/settings.json` is loaded; ADR 0029 changes that for the code roles.
- Not on `main` yet: `feat/peer-repos` (peer repositories in a run); no spec covers it.
