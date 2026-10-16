# Phase 0 spike — results (2026-10-15)

## 1. Quota / error detection — done

- CLI (2.1.286 host, 2.1.300 in image) emits `rate_limit_event` in stream-json with
  `status`, `resetsAt`, `rateLimitType`, and `unifiedWindows.five_hour|seven_day`
  utilization + reset. Captured live (`crates/core/tests/fixtures/allowed.jsonl`).
- Schema read from the CLI bundle: status `allowed | allowed_warning | rejected`;
  types include `seven_day`, `seven_day_opus`, `seven_day_sonnet`, `overage`.
- Weekly (7-day) limit exists next to the 5-hour one; scheduler handles both.
- Auth failure captured live: assistant `is_api_error_message: true`,
  `error: "authentication_failed"`; result says `subtype: "success"` with
  `is_error: true`.
- Quota rejection **not captured live** (would need to burn a window). Fixture
  `rejected.jsonl` is built from the bundle schema and the `error === "rate_limit"`
  check in the CLI code. Replace with a real capture the first time it happens.
- Parser + tests: `crates/core/src/stream.rs`, `crates/core/tests/stream.rs`,
  4/4 passing (`cargo test` in `rust:1` image).

## 2. Agent container + credentials — mechanism ready, needs a human

- `images/agent-base` (node 24 + Claude Code CLI) builds and runs; unauthenticated
  run fails cleanly with the auth error above.
- `scripts/credentials-add.sh <id>`: runs `setup-token` in the image; you log in
  with that account; the token is extracted from the recorded output and saved
  to `secrets/<id>.env` (0600), no copy-paste.
- `scripts/credentials-test.sh <id>`: one haiku call in a container with that
  credential; prints both windows' utilization.
- `sub-a` verified 2026-10-15: container authenticates, 5h + 7d windows read.
  Same weekly reset as the host's interactive login, so it's most likely the
  same account: agents and interactive sessions share its quota.
- Gotcha: the setup-token TUI hard-wraps the token at terminal width (docker
  resets any `stty cols`), so copy-paste and naive scraping both truncate it.
  `extract_token.py` rejoins wrapped lines; valid tokens are 108 chars.
- **Open:** `sub-b` (second account) to confirm independent windows + switching.

## 3. UAT testing URL — done

Only 5 repos deploy on PRs; see `profiles/r2b2/repos.yaml`.

- sales-agent, ad-buyer-gateway: 10-slot preview pools, URL in PR comment
  "Preview environment is live"; full pool → "No free preview slot" comment and
  a failed step.
- platform-fabric: deterministic `client-test.caroda.io/<slug>-<sha8>/`,
  reproduced with the pipeline's own shell (checked: `shelly-PL-123` →
  `shelly-pl-123-485baa63`).
- video-player, integrations: blob staging; links only appear in a PR comment
  "Use the following links for testing:" **if the PR body has `## Sample URLs`**.
  pr_writer must fill that section.
- Everything else: build-only or master-only deploy → `uat: none`.
- Draft PRs: nothing in configs filters drafts; Bitbucket `pull-requests:`
  should run for them. Confirm on the first real draft PR.

## Toolchain notes

- Rust is not installed on the host; builds run in `rust:1` via Docker. Tauri
  (phase 1 app) needs a host toolchain + webkit2gtk dev packages.
