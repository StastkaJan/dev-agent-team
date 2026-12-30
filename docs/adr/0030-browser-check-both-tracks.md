# 0030. A browser check for both tracks, run by the repo's own skill

- Status: accepted (2026-12-04)
- Date: 2026-12-02
- Deciders: Jan Šťástka (agent-drafted from a chat on 2026-12-02, revised after two fresh reviews)
- Amends: [workflows.md](../parts/workflows.md) (review track, `Uat`, browser check),
  [runtimes.md](../parts/runtimes.md) (crawl kinds, mounts), [knowledge.md](../parts/knowledge.md)
  (what `uat` gets), the [threat model](../architecture/06-threat-model.md), the
  [roadmap](../roadmap.md) `Uat` row, [parity.md](../parity.md).

## Context
**The review track runs nothing.** Its states are `Context → Loop → MyReview → Watch`. Reviewers
get a read-only worktree in the `repo` runtime; no gates, no box, no evidence pack. The only test
signal is the PR's CI status, which `main` already reads in `Context` (`review.rs`, `vcs.ci`), puts
in the reviewer input and shows in the summary line.

**Some repos can only be checked in a browser.** One team's `integrations` (per-publisher scripts)
and `video-player` change what happens on publisher pages. `integrations` has no unit tests
(`package.json` has `build` and `licence-test`), and `video-player`'s don't show whether the
player renders and the ad slot fills. A member checks this by hand with the `player-debug` agent
(`player/.claude/agents/player-debug.md`, in a folder above both repos, not in either repo): open
the page with debug params, read the console and the network.

**Both repos already have a staging build per PR.** Their PR pipelines deploy a per-branch
staging container and comment the test links (`playerCustomParams` URLs) on the PR, and the team's
profile already sets `uat.testing_url.pr_comment` for both. The comment comes only when the PR
body has a `## Sample URLs` section, is posted once per PR, and its URLs stay the same across
pushes: the container behind them is redeployed by each push's pipeline.

**The browser check is specced only for the issue track.** `Uat` runs after `CiWait`, with a
`uat` role in `own-site-crawl`; the roadmap keeps it under "Later" with the condition "a repo with
`uat:` needs the check", now met. ADR 0029 C passes repo `.claude/skills` to eight code roles;
`uat` is not one of them.

**During development there is no staging build.** Before a PR exists, the change exists only in
the worktree. For `integrations`, the debug params can point integration loads at any base URL
(`debugIntegrationUriBase`, `integrations/README.md`), so a browser can be served the worktree's
built files. For `video-player` it is harder: the preload code is inlined into the config response
(`ads.player.example.com/videoPlayer/player.min.js`), which has to be fetched and rewritten, not replaced
by a file (`player-debug.md`, "Testing a local build on a live page").

**Browsing real publisher pages has side effects.** Without debug mode, the player library sends
real tracking events (`data.player.example.com`) and ad requests. An automated browser would inflate the
publisher's stats and can look like invalid traffic to ad partners. Those requests leave on page
load, before a model could check anything.

## Decision
1. **CI state is shown, not re-run.** `Context` keeps reading CI. `MyReview`'s header shows it;
   CI that is red, missing or still running is a flag at the top with the failing job's link. The
   review track does not run gates.
2. **One browser check, used by both tracks.** The `uat` role follows the repo's browser skill
   against a list of pages. It returns structured findings: URL, check name, expected and observed
   value, screenshot and console excerpt refs. No free text copied from a page; page content is
   untrusted. The findings go to the `verifier` like any other finding (on `standard`, one
   verifier pass for them).
   - **Review track:** a `Uat` state for repos whose `uat.tracks` contains `review`. It runs
     beside `Loop`'s round 0, never holding it; its findings join the next round. Pages come from
     `uat.testing_url`, read only once CI is green on the PR head (the pipeline that deploys
     staging is that CI), so the check never sees an older build. If the PR body lacks
     `uat.testing_url.pr_comment.requires_section`, it skips at once; if no URL comes within
     `uat.wait` (default 30 min), it gives up. Either way `MyReview` shows "browser check not
     run" with the reason. It never asks the member for a URL (the PR is not theirs).
   - **Issue track after CI:** `Uat` as specced, but in `web-crawl` (see 4), entered only when
     `uat.testing_url` is set.
   - **Issue track before a PR (`local` mode):** a `UatLocal` state after gates are green and
     before `CodeReview`, for repos with `uat.local`. The build (`uat.local.build`, default the
     repo's `commands.build`) is served to the browser at `uat.local.serve_at`, a fixed
     non-resolving URL, routed by code to the build output. Pages come from the run's spec (the
     list that fills a required `## Sample URLs`), kept only when their host is on
     `uat.local.page_hosts`.
3. **The repo owns the procedure; code owns the safety.**
   - `uat.skill` names a skill in the repo's `.claude/skills` on the base branch (a PR can't
     change the check that judges it). Code reads it and puts its text in the job input; `uat`
     gets no `CLAUDE.md`, `AGENTS.md` or mount.
   - Code, not the model: appends `uat.debug_param` to every page URL before the first request;
     aborts `uat.block_hosts`; enforces the host allowlist; after load evaluates
     `uat.debug_check` (a JS expression) and turns `false` into "not run", never a pass; serves
     `serve_at` only from inside the build output (path canonicalised, `..` and encoded slashes
     refused).
   - The `uat` role drives the browser through a Playwright MCP from the gateway, inside a browser
     context code has already set up as above. The skill is written for that tool contract and
     names no paths outside its repo.
4. **Runtimes and egress.** Both modes use an allowlist: the page hosts plus `uat.allow_hosts`.
   - Staging mode runs in `web-crawl` (allowlist per job): no worktree, no private mounts.
   - `local` mode runs in `own-site-crawl` with a new mount mode `built`: only the build output
     directory, read-only. Hosts come only from the profile (`uat.local.page_hosts`,
     `uat.allow_hosts`), never from the spec; a Sample URL on another host is "not run: host not
     allowed".
5. **The testing URL is trusted only from the CI bot.** `uat.testing_url.pr_comment.author` names
   the account whose comment counts, and the URL's host must be on `uat.hosts`. Anything else is
   ignored before a job starts.
6. **Failure edges.** In `UatLocal`: a build failure is a failed gate (gate fix round); no pages,
   "not run" or every page refused → go on to `CodeReview`, the result shown in `local_review`.
   `UatLocal` runs again after a `CodeReview → Planning` round only when the build output changed
   (hash). A profile `uat:` block with neither `testing_url` nor `local` is refused at parse.

Config, on the profile's repo entry (never from the worktree). Values are examples; the
exact `debug_param` comes with the skill:
```yaml
integrations:
  uat:
    deploy: pr_pipeline
    testing_url:
      pr_comment:
        marker: 'Use the following links for testing:'
        url_regex: https?://\S+playerCustomParams\S*
        author: <ci-bot-account>                      # (confirm) the pipeline's account
        requires_section: '## Sample URLs'
    hosts: [<publisher and showcase hosts>]            # where a testing URL may point
    skill: player-debug
    debug_param: 'playerDebug={"debugCode":"…","debugIntegrationUriBase":"{serve_at}"}'
    debug_check: 'window.playerConsole?.debugMode === true'
    block_hosts: [data.player.example.com]
    allow_hosts: [app.player.example.com, ads.player.example.com]
    tracks: [issue, review]                            # default [issue]
    local:
      build: npm run build
      serve_at: https://uat-local.invalid/
      page_hosts: [<showcase host>]
video-player:
  uat:
    deploy: pr_pipeline
    testing_url: { pr_comment: { … as above … } }
    skill: player-debug
    debug_check: 'window.playerConsole?.debugMode === true'
    block_hosts: [data.player.example.com]
    allow_hosts: [<ad hosts the player calls>]        # listed so ad slot fill can be checked
    tracks: [issue, review]
    local:
      build: npm run build
      serve_at: https://uat-local.invalid/
      page_hosts: [<showcase host>]
      rewrite:                                         # config response with the preload inlined
        - match: <config URL regex>                    # (confirm) from video-player's config call
          body: <build output file>
```
The skill moves into each repo that uses it: `integrations/.claude/skills/player-debug/SKILL.md`
and the same in `video-player` (changes in those repos, not in dat), rewritten for the tool
contract above.
Until a repo has it committed, dat reads the member's own copy from the local profile:
`config/local/<profile>/skills/<repo>/<skill>/SKILL.md`, else `config/local/<profile>/skills/<skill>/SKILL.md`
(user, 2026-12-07). The local profile is outside any PR's reach, so the guarantee holds; teammates
need their own copy until the repo has it.

`allow_hosts: ['*']` lets the page load subresources from any host (publisher pages pull ads,
CDNs and staged builds from many; user, 2026-12-07). `block_hosts` still apply in the browser, and
top-level navigation stays limited to the listed pages. The egress proxy treats a `*` entry as any host.

## Options considered
1. **Run all gates in the review track.** Repeats CI; costs boxes (`boxes.max` 2, issue runs would
   wait); runs the PR author's scripts unseen (threat model #12 assumes the member sees such
   edits first). Rejected.
2. **Let the `verifier` run code in a box to confirm review-track findings.** Dropped from this
   ADR: no repo of the team has `stack.agent_shell`, the `verifier` already runs out of turns most often
   (ADR 0029), there is no evidence reviews miss what a run would settle, and the box rules
   (teardown, admission, `open` mode, writes to a read-only checkout) don't fit the review track.
   A "Later" roadmap row with a condition.
3. **Browser check only after CI in the issue track (as specced).** Misses the review track (the
   only runs from 2026-11-15 to 2026-11-30, ADR 0029) and comes after the PR is pushed.
4. **This ADR.**

## Consequences
- Good: player PRs get the check a member does by hand today, in both tracks; an `integrations`
  change is seen working before its PR.
- Good: the safety rules (debug mode, blocked and allowed hosts, trusted URL) are code, so they
  have tests.
- Bad: two new states (`UatLocal`, review `Uat`), a new mount mode, and per-repo config that must
  track the site's debug params.
- Bad: the browser visits third-party pages with real ad requests where ad hosts are allowed
  (threat model #27).
- Neutral: repos without `uat:` see no change.

## Decisions (Jan Šťástka, 2026-12-04)
1. `video-player` gets `local` mode through a new `uat.local.rewrite` rule kind: code answers a
   request whose URL matches `match` with the named file from the build output instead of the
   network response (the config with the preload inlined). Rules only from the profile's repo
   entry; `body` is resolved inside the build output like `serve_at` (canonicalised, `..` refused);
   only requests to page hosts or `allow_hosts` can match. The exact `match` is fixed when
   `video-player`'s config call is read.
2. Ad hosts are listed per repo in `uat.allow_hosts`, so the check covers ad slot fill, not only
   "player renders, no console errors". Threat model #27 covers the real ad requests this makes.
3. Order: the browser check starts after E4's transition table, so its three states land in the
   table, not in `main`'s current `flow.rs`.
