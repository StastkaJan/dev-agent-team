# UI mockups

Static mockups of the target UI (2026-11-28), drawn from [parts/ui.md](../parts/ui.md),
[review.md](../parts/review.md), [chat.md](../parts/chat.md) and
[ADR 0028](../adr/0028-per-repo-env-variables.md), in `main`'s colours. **The spec wins** where
they disagree; mockup data is invented and the mockup's hash names (`#s-vars`, …) are not the
real routes (those are in ui.md).

Open [index.html](index.html) in a browser: sidebar, settings tabs, run detail tabs and Start tabs
are links. Add `?dark` to the URL for the dark theme. No build step, no dependencies.

| Screen | Spec | Shot |
|---|---|---|
| Needs you | [ui.md › Inbox items](../parts/ui.md#inbox-items) | [inbox](shots/inbox.png) |
| Runs | [ui.md › Navigation](../parts/ui.md#navigation-by-intent) | [runs](shots/runs.png) |
| Run detail › Overview (incl. effective variables) | [ui.md › Run detail](../parts/ui.md#run-detail-runskey) | [run-overview](shots/run-overview.png) |
| Run detail › Timeline | same | [run-timeline](shots/run-timeline.png) |
| Run detail › Code review | [review.md](../parts/review.md) | [review](shots/review.png), [dark](shots/review-dark.png) |
| Start › Tickets / Reviews | [ui.md › Navigation](../parts/ui.md#navigation-by-intent) | [start](shots/start.png), [start-reviews](shots/start-reviews.png) |
| Chat (debug + confirm card) | [chat.md](../parts/chat.md) | [chat](shots/chat.png) |
| Terminals | [ui.md › Navigation](../parts/ui.md#navigation-by-intent) | [terminals](shots/terminals.png) |
| Usage | [ui.md › Navigation](../parts/ui.md#navigation-by-intent) | [usage](shots/usage.png) |
| Settings › Workspace | [ui.md › Settings → Workspace](../parts/ui.md#settings--workspace) | [settings-workspace](shots/settings-workspace.png) |
| Settings › Workspace › Repo variables | [ui.md › Variables](../parts/ui.md#settings--workspace--repos--variables) | [settings-variables](shots/settings-variables.png) |
| Settings › Connections | [ui.md › Settings → Connections](../parts/ui.md#settings--connections) | [settings-connections](shots/settings-connections.png) |
| Settings › Subscriptions | [ui.md › Settings → Subscriptions](../parts/ui.md#settings--subscriptions) | [settings-subscriptions](shots/settings-subscriptions.png) |
| Settings › Packages & workflows | [ui.md › Settings → Packages](../parts/ui.md#settings--packages) | [settings-packages](shots/settings-packages.png) |
| Settings › Machines | [ui.md › Settings → Machines](../parts/ui.md#settings--machines) | [settings-machines](shots/settings-machines.png) |
| Settings › Remote (desktop) | [ui.md › Settings → Remote](../parts/ui.md#settings--remote-desktop) | [settings-remote](shots/settings-remote.png) |
| Phone › Needs you, Remote hosts | [ui.md › Phone hosts](../parts/ui.md#phone-hosts) | [mobile](shots/mobile.png), [mobile-remote](shots/mobile-remote.png) |

## Not verified
- No axe run and no keyboard walk-through; dark theme drawn only for Code review.
- The package state names in the Packages diagram are placeholders until the M1 transition table.
- Machine status wording is placeholder; the real text is ported from `main` (compute-units.md).

The app is on `main` ([ADR 0025](../adr/0025-refactor-main-in-place.md)); a screen here changes
the app only through its "Later" entry in [roadmap.md](../roadmap.md). Once `main`'s app shows a
screen as drawn, its mockup is deleted from this folder.
