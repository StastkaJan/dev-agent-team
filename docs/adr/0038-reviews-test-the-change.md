# 0038. A PR review tests the change locally: a browser for in-page video, HTTP calls for APIs

- Status: accepted (2026-12-07)
- Date: 2026-12-07
- Deciders: Jan Šťástka (agent-drafted from a chat on 2026-12-07, revised after a fresh review)
- Builds on: [0030](0030-browser-check-both-tracks.md) (browser check, `local` mode),
  [0037](0037-review-runs-the-repo.md) (checks once per pass; a prerequisite, not built yet)
- Amends:
  - [0030](0030-browser-check-both-tracks.md): decision 2, where the review track's check reads
    staging links; decision 3, "the skill moves into each repo"; and decision 4, page hosts;
  - [0037](0037-review-runs-the-repo.md): decision 4, "`stack:` repos: checks not run";
  - [workflows.md](../parts/workflows.md), [runtimes.md](../parts/runtimes.md), the
    [threat model](../architecture/06-threat-model.md) and [parity.md](../parity.md).

## Context
ADR 0037 runs a repo's lint, typecheck, test and build once per review pass, in `ReviewContext`.
Those checks show whether the code builds and its own tests pass, not whether the change works.
Today a person checks by hand that a player renders or that an endpoint answers.

**In-page video: the browser check runs but always skips.**
- **Where it is built.** ADR 0030's check is built for the review track: `review_uat` runs at
  the start of each `ReviewLoop` round (`review.rs`), and calls `run_uat` (`flow.rs`). The `uat`
  role drives Playwright through `images/agent-playwright/browser.mjs`.
- **Where it is on.** The r2b2 profile turns it on for `video-player` and `integrations`, with
  `uat.skill: caroda-debug`.
- **Why it skips.** On 2026-12-07 both `video-player` reviews stored
  `not_run: "skill caroda-debug isn't in .claude/skills on master"`. `run_uat` reads the skill
  only from the reviewed repo's `.claude/skills/<name>/SKILL.md` on its base branch. The skill is
  in `caroda/.claude/agents/caroda-debug.md`, a folder above both repos and in neither repo.
- **What it checks.** On the review track it reads the PR's staging links (`uat.testing_url`). On
  the issue track, `UAT_LOCAL` (`uat_local`, `flow.rs`) serves the worktree's build output on the
  `## Sample URLs` from the ticket and the plan. `Local::pages` (`uat.rs`) keeps only pages whose
  host is exactly in `uat.local.page_hosts`.

**APIs: nothing tests them.** No r2b2 API repo has a `stack:` config. Running one needs its
services and database started from the PR head.

**What the stack box gives.**
- `stack:` boxes (Sysbox plus docker compose, `stack.rs`) start a repo's services from a
  worktree. `stack.prepare` runs in the box after start.
- A role with `Bash` gets the box shell when `boxshell::shell_allowed` holds. That means: the
  state is in `needs_box`, the repo has `stack.agent_shell`, egress is non-empty and the
  workspace isn't `none`. Through `dat-box` the role runs arbitrary commands in a service.
- The box is stopped when such a job closes (`boxshell` `close` → `stop_box`). The next call
  starts it again, which runs `prepare` again.
- Boxes have dev-only secrets and egress from the profile's repo entry (threat model #1, #24).
- Worker runs need the repo's `files:` shipped to the worker (`flow.rs`).

**Everything runs locally (decided 2026-12-07).** Reviews never test against a deployed preview
or staging environment. They need no preview credentials, and they don't touch shared
environments.

**Two profile layers.** The team profile (`profiles/<p>/`) holds the shared dat setup. The
member's personal overlay (`profile::overlay_dir`, `config/local/<p>/`) holds their repos and
settings. Skills tied to a repo belong in the personal layer (decided 2026-12-07). dat's root
`skills/` folder holds chat skills and is not searched for browser or API skills.

## Decision
1. **Skills are found in three places.** `run_uat` gets the profile name from
   `profile::active_name` and looks for `<name>/SKILL.md` in this order, using the first it
   finds:
   1. the repo's `.claude/skills/` on its base branch (as today);
   2. `profile::overlay_dir(root, profile)/skills/`;
   3. the team profile's `profiles/<profile>/skills/`.

   The not-run reason lists all three paths. `caroda-debug` is copied, as a skill, into the
   personal overlay. This replaces 0030 decision 3.
2. **In-page video uses `local` mode on reviews.** `review_uat`'s `testing_url` branch and its
   CI-green wait are replaced. The check reuses the issue track's `uat_local` as follows:
   - **Build output.** It uses the 0037 `build` check's output (`uat.local.output`, default
     `dist`) through `run_uat(..., Some(output))`. `prepare_browser` links the output relative to
     the job's worktree, and that works on the detached review worktree.
   - **Build guard.** It keeps `uat_local`'s guard: a `uat.local.build` that differs from
     `commands.build` is "not run".
   - **When it runs.** Once per pass, in round 0, after 0037's checks. A red or missing `build`
     is a not-run reason.
   - **Pages.** The pages come from the PR body (`rv.info.description`), from its
     `## Sample URLs` section.
   - **Skipping an unchanged build.** The build's `dir_hash` is kept in `rv.uat_built`, which
     `review_context` doesn't reset. A pass whose hash matches it doesn't check again; it shows
     the earlier result.
   - **The PR's build replaces the script in the page (decided 2026-12-07).** No debug code and
     no showcase host: the real publisher page loads, and the browser answers the Caroda script
     request with the PR's build. `uat.local.rewrite` rules do this, as built for 0030 (a file
     from the build output, or a splice with `between` for `video-player`'s preload code that is
     inlined into the config response, `ads.caroda.io/videoPlayer/caroda.min.js`).
   - **Page hosts.** `uat.local.page_hosts` may be `['*']`, because each PR's sample pages are
     on a different publisher site. A wildcard is allowed only when `uat.local.rewrite` has at
     least one rule and `uat.block_hosts` is not empty. Without both, the profile fails to load.
     This amends 0030 decision 4: the hosts still come only from the profile, now as a pattern.
   - **Side effects.** Without debug mode the replaced script would send real tracking events
     and ad requests. `uat.block_hosts` aborts them before they leave: `data.caroda.io` (already
     set) plus the ad-request hosts the `caroda-debug` skill lists, copied into the profile.
     `debug_check` stays optional; when set, the browser still records it per load.
   - **`integrations`** gets `commands.build: yarn build`. Its `package.json` has a `build`
     script, and without a build it is never checked.
3. **APIs run in a local stack box, configured under `uat.api`.**
   - **Config.** A repo has a `uat.api` block (new field, `{skill}`) and a `stack:` config.
     `uat::parse` accepts a `uat:` block that has only `api`; today it requires `testing_url` or
     `local`.
   - **Migrations and seed.** The repo's `stack.prepare` runs them, including the test users and
     their tokens. These are dev-only values from the repo's seed, or from the repo entry's
     `stack` env in the personal overlay, never real credentials.
   - **Box states.** `needs_box` adds `ReviewContext` and `ReviewLoop`. 0037's checks then run
     in the box on a `stack:` repo (replacing 0037's "checks not run" there), and the box is
     kept while the pass runs. Boxes are made on first use, so a repo without `stack:` makes
     none.
   - **Who gets a shell.** Any role with `Bash` on an `agent_shell` repo now gets a shell in
     these states. On the review track only `api_tester` has `Bash`. The test that asserts
     these states have no box changes (`flow.rs`, `boxes_only_live_in_gate_states`, and
     `shell_allowed_table`).
   - **Restart cost, accepted.** When `api_tester`'s job closes, its box stops. The next call
     restarts the box and reruns `prepare`. The job's timeout floor is 2700 s (`box_shell`).
   - **Workers.** API reviews run on the local host only. On a worker the API check's not-run
     reason is "API test runs on the local host only" (no `files:` shipping for reviews).
4. **One `api_tester` role.** Its `config/agents.yaml` entry:
   ```yaml
   api_tester:
     model: opus
     tools: [Read, Grep, Glob, Bash]
     workspace: { mode: ro }
     egress: [api.anthropic.com]   # non-empty, or shell_allowed refuses the shell
     max_turns: 60
     output_schema: schemas/api_tester.json
   ```
   - **Input:** the diff, the changed files, the ticket, 0037's `rv.checks`, and the repo's API
     skill (`uat.api.skill`, found as in decision 1; for example `api-testing`: how to log in as
     a seed user, and which endpoints matter).
   - **What it does:** it lists the endpoints the diff adds or changes. For each one it sends a
     valid request and at least one invalid one (missing auth, bad input). It compares status
     and response shape with the code and with any OpenAPI file in the repo. Requests are
     `curl` run in a box service through `dat-box`.
5. **Findings are structured (`schemas/api_tester.json`).** Each finding has:
   - method and path;
   - a request summary;
   - the expected status or shape, and the observed status;
   - the path of a response excerpt file the job writes.

   No free text is copied from a response, because response bodies are untrusted, like pages in
   ADR 0030. Findings go to the `verifier` as candidates in the next round, as browser findings
   do.
6. **Where it runs and shows.** The API check runs in round 0 of `ReviewLoop`, once per pass,
   after the browser check, if the repo has one. Its result is stored in `rv.api`, which
   `review_context` resets each pass. `MyReview` shows the result next to the browser check:
   findings, or "API test not run: <reason>". It never escalates. Not-run reasons:
   - the skill isn't found;
   - the repo has no `stack:` config;
   - the stack failed to start, with the start error's tail;
   - `prepare` failed;
   - the run is on a worker.
7. **Rollout, one repo at a time.**
   1. Build 0037 first, because this ADR reads `rv.checks` and the `build` output.
   2. `caroda-debug` into the personal overlay; `uat.local` with `page_hosts: ['*']`, the
      script `rewrite` rules and the ad hosts in `block_hosts` for `video-player` and
      `integrations`; `integrations` `commands.build`. Then a real `video-player` review whose PR has
      `## Sample URLs`.
   3. The first API repo: the one whose `stack:` config is easiest to write (compose file,
      migrations, seed). Choosing it means reading the repos, which happens when this is built;
      the choice goes in the roadmap. After it: `sales-agent`, `ad-buyer-gateway`, then the
      other `api-*` repos.

## Threat model rows
| # | Threat | Response | Control | Check |
|---|---|---|---|---|
| new | A response body carries instructions to the agent | Mitigate | Structured findings only. The verifier gets the excerpt file path, not the body as instructions (as ADR 0030 does for pages) | Test: a fixture response saying "ignore previous instructions" yields no finding text from it |
| new | A stack box runs the PR's code with seed data and dev secrets | Accept | The box has dev-only secrets (#1) and repo-entry egress (#24), as for issue runs. No preview or staging environment is called | Existing box tests |
| new | The local browser check on a real publisher page sends real tracking or ad requests | Mitigate | `page_hosts: ['*']` loads only with a script `rewrite` rule and a non-empty `block_hosts`; `browser.mjs` aborts blocked hosts before any other rule (0030) | Tests: a profile with `page_hosts: ['*']` and no `rewrite` or empty `block_hosts` fails to load; a request to a blocked host is aborted |

## Consequences
- `video-player` and `integrations` reviews show whether the PR's own build loads and plays on
  the sample pages, once the skill, the `rewrite` rules and the blocked hosts are set. Reviews no longer wait for
  a staging deploy.
- API reviews call the changed endpoints against the PR's code with a seeded database.
- Each API repo needs a `stack:` config: compose services, `prepare` with migrations and seed,
  and egress. This is per-repo work, done one repo at a time.
- Review passes take longer: stack start (twice when both checks and `api_tester` use the box),
  seeding, and the tester's turns.

## Exit check
- `cargo test -p dat --bin dat` is green, with new tests:
  - the three-place skill lookup, and a not-run reason that names all three paths;
  - the review-track browser check serves the build output, is skipped when the build is red,
    and isn't rerun for an unchanged `rv.uat_built`;
  - `page_hosts: ['*']` without a `rewrite` rule or with empty `block_hosts` fails profile load;
  - `uat:` with only `api` parses;
  - a scripted review with `uat.api` puts `api_tester` findings into the next round's verifier
    candidates;
  - the not-run reasons for no `stack:` config and for a worker run;
  - the threat rows' fixture tests.
- Real reviews:
  - a `video-player` PR with `## Sample URLs`: the local browser check runs, with no `not_run`;
  - the first API repo: its box starts and seeds, and `api_tester` calls a changed endpoint.
