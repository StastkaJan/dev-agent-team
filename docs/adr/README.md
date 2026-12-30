# Architecture decision records

One file per hard-to-reverse decision. Statuses: proposed, accepted, rejected, deprecated,
superseded. Never edit an accepted ADR; write a new one that supersedes it.
All were agent-drafted from the design conversation and docs review of 2026-11-09. Accepted ones
say who accepted them. On 2026-12-05 Jan Šťástka accepted every ADR still proposed (in chat).

| # | Decision | Status |
|---|---|---|
| [0001](0001-rebuild-and-port-per-part.md) | Rebuild on a branch, port code from `main` per part | superseded by 0025 |
| [0002](0002-orchestrator-per-member.md) | One orchestrator per member, shared team layer | accepted |
| [0003](0003-deterministic-workflows-stateless-agents.md) | Pure state machine, stateless agents, intents | accepted |
| [0004](0004-checks-in-packages-one-suspension.md) | User checks declared by packages; one suspension mechanism | accepted |
| [0005](0005-keep-tauri-react.md) | Keep Tauri + React for the UI | accepted |
| [0006](0006-connections-cli-logins-no-oauth.md) | Connections via secret store or vendor CLI login; no own OAuth | accepted |
| [0007](0007-compute-units-tmux-sessions.md) | One compute daemon per machine; tasks are tmux sessions | accepted |
| [0008](0008-knowledge-via-gateway.md) | Knowledge only through the MCP gateway; executable assets only at job start | accepted |
| [0009](0009-borrow-ideas-natively.md) | Build TokenEconomizer and EGM ideas natively, not as plugins | accepted |
| [0010](0010-model-subscriptions-per-member.md) | Model subscriptions stay per member, unchanged | accepted; default amended by 0043 |
| [0011](0011-sqlite-event-log-per-member.md) | SQLite with an event log per member as source of truth | accepted |
| [0012](0012-accepted-risk-model-channel.md) | Accepted risk: the model API channel in repo runtimes | accepted |
| [0013](0013-effects-outbox.md) | Effects outbox in the state transaction | accepted |
| [0014](0014-code-index-access.md) | Code index: who reads the repos, who filters results | accepted (option a; confirm at M7) |
| [0015](0015-asset-manifest-git-catalogue.md) | Asset manifest format and a git-repo catalogue | accepted |
| [0016](0016-signing-and-revocation.md) | Signing keys and revocation for executable assets | accepted |
| [0017](0017-compute-protocol-versioning.md) | Compute protocol and version negotiation | accepted |
| [0018](0018-human-reviews-intent-tests-must-read.md) | The member reviews intent, tests and must-read hunks; machines review the rest | accepted; amended by 0035 |
| [0019](0019-pairing-only-no-ssh-workers.md) | Compute units pair; no ssh transport | accepted |
| [0020](0020-box-open-network-mode.md) | Box `open` network mode, from the profile only | accepted |
| [0021](0021-chunk-lead-at-escalation-points.md) | Fixed chunk loop with general rules; a chunk lead only where it would escalate | accepted |
| [0022](0022-per-run-routes-promoted-on-evidence.md) | Per-run routes, picked at triage and promoted on evidence | accepted |
| [0023](0023-private-registries-via-mirror.md) | Private registries through the credentialed mirror | accepted |
| [0024](0024-corrections-become-checks.md) | Agent corrections become deterministic checks before prose | accepted; amended by 0036 |
| [0025](0025-refactor-main-in-place.md) | Refactor `main` in place; no rebuild | accepted; branch amended by 0033 |
| [0026](0026-step-order-connections-first.md) | Step order: connections first, outbox only if needed | accepted; order amended by 0027 |
| [0027](0027-measured-fixes-first-extraction-on-fakes.md) | Measured fixes first; extraction gated on fakes, decisions carry their writes | accepted; E4 scope amended by 0034 |
| [0028](0028-per-repo-env-variables.md) | Per-repo environment variables: plain `env` and dev-only `secret_env` | accepted |
| [0029](0029-self-dev-loop-and-job-knowledge-from-files.md) | Self-development from chat as a target; job knowledge from files before a server | accepted |
| [0030](0030-browser-check-both-tracks.md) | A browser check for both tracks, run by the repo's own skill | accepted |
| [0031](0031-review-comments-posted-once.md) | A review comment is posted once; open ones stay on their thread | accepted |
| [0032](0032-factory-research-preflight-handoff-escapes.md) | From the software-factory research: run preflight, one turn handoff for every role, escape metrics | accepted |
| [0033](0033-build-on-refactor-branch.md) | Build on the `refactor` branch, carrying `main`'s code | accepted |
| [0034](0034-e4-outer-step-and-table-only.md) | E4 is the outer step and the transition table; handler loops stay | accepted |
| [0035](0035-structure-review-and-signals.md) | Structure gets its own reviewer and rule-based signals (amends 0018) | accepted |
| [0036](0036-guardrails-baseline-then-ratchet.md) | Large guardrails land as a baseline, then ratchet down (amends 0024) | accepted |
| [0037](0037-review-runs-the-repo.md) | A PR review runs the repo's checks once per pass; reviewers read the result (amends 0030) | accepted; `setup_host` amended by 0042 |
| [0038](0038-reviews-test-the-change.md) | A PR review tests the change locally: a browser for in-page video, HTTP calls for APIs | accepted |
| [0039](0039-guided-review-steps-function-snippets.md) | Guided review: safe changes filtered out, function snippets, step by step (amends 0018) | accepted |
| [0040](0040-implementer-opens-the-site.md) | The implementer can open the ticket's site in a browser (amends 0030) | accepted |
| [0041](0041-file-size-budget.md) | Source files have a line budget, held by a ratchet | accepted |
| [0042](0042-reviews-dont-run-host-setup.md) | A PR review doesn't run `setup_host` unless the repo allows it (amends 0037) | accepted |
| [0043](0043-api-key-is-the-default-model-access.md) | An API key is the default model access; plan logins stay possible (amends 0010) | accepted |
| [0044](0044-apache-2-license.md) | dat is licensed under Apache-2.0 | proposed |
