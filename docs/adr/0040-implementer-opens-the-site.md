# 0040. The implementer can open the ticket's site in a browser

- Status: accepted (2026-12-08)
- Date: 2026-12-08
- Deciders: Jan Šťástka (agent-drafted from APP-6651's escalation, 2026-12-08)
- Amends: [runtimes.md](../parts/runtimes.md) (`own-site-crawl` mounts),
  [ADR 0030](0030-browser-check-both-tracks.md) (only `uat` gets the browser), the
  [threat model](../architecture/06-threat-model.md) #2.

## Context
APP-6651 asked for a bottom offset so the sticky player on a news site sits above the site's own
bottom bar. The plan needed the bar's CSS selector. The implementer runs in the `repo` runtime
with no internet (`getaddrinfo EAI_AGAIN www.news.example`). It stopped as blocked, and the chunk
lead escalated to ask a human to open the site and read the selector off the page.

Publisher-page tickets (`integrations`, `video-player`) often depend on facts that only the live
page has: selectors, heights, which scripts load, what the console says. The browser MCP from
ADR 0030 (`images/agent-playwright/browser.mjs`) already reads those, but only the `uat` role gets
it. The runtimes spec keeps it out of any job that can write code: if a hostile page can steer
an agent that edits the worktree, the page controls the code it writes, and with broad egress it
could also make the agent send private code to the page.

## Decision
The roles that write a run's code (`implementer` and the single-agent `lead`) get the same
browser MCP when the run's repo has a `uat:` block and the ticket names the site:

- **Pages**: `fields.testing_url`, plus every URL in the ticket's summary and description whose
  host passes `uat.hosts`, with `uat.debug_param` appended. They come from the tracker, never
  from the worktree.
- **Hosts**: `uat.egress(pages)`, the same set the browser check uses: the pages' hosts plus
  `allow_hosts`, minus `block_hosts`. They are added to the job's egress.
- **Navigation**: unlike `uat`, the job may open any page on those hosts (`any_page: true`), not
  only the listed ones. Inside a page it has every Playwright MCP tool: click, type, evaluate
  JS, resize to a mobile viewport, screenshot.
- **Image**: the job runs in `dat/agent-playwright`. That image has no `dat-box`, so repos with a
  box shell (`stack:` or `box:`) don't get the browser yet.
- The job's `/work` stays read-write. `uat`'s rules are unchanged, and `_checks` judging stays
  `uat`-only. The implementer's browser use is not evidence.

## Consequences
- Tickets like APP-6651 no longer escalate for facts that are on the page.
- **Accepted risk (threat model #2, #3):** page content reaches an agent with a writable
  worktree. A hostile page can try to steer the code it writes, and if `allow_hosts` is `*` the
  job can reach any host, so it could send private code out. What still holds: the proxy
  injects the model key and refuses foreign keys; no tracker, VC, MCP or knowledge credential is
  in the job; the change still goes through the chunk reviewer, gates and the member's review.
  A profile that wants this closed narrows `allow_hosts`.
- Repos without a `uat:` block, and tickets that name no site, behave as before.
