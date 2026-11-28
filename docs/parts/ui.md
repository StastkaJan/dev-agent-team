# UI (desktop and mobile)

Decision: [ADR 0005](../adr/0005-keep-tauri-react.md).

## Responsibility
Show state and collect the member's decisions. The UI never holds credentials and never
orchestrates. Everything goes through `api`, served by `dat serve` over a local socket (desktop,
across into WSL2 on Windows) or the relay (phone): reads, credentialed reads (ticket and
review-request lists), and decisions, which `api` turns into `requests` rows that serve applies
(single writer). The app never opens `state.db`.

## Navigation (by intent)
| Group | Screen | Route | Content |
|---|---|---|---|
| Work | **Needs you** | `#/inbox` | Open user checks and interruptions; badge with count |
| | **Runs** | `#/runs`, `#/runs/<key>` | All runs grouped: waiting on you · running · suspended (quota/host/escalation) · recently done; connection and machine status strip |
| | **Start** | `#/start/tickets`, `#/start/reviews` | Tickets and review requests to start runs from |
| | **Chat** | `#/chat`, `#/chat/<id>` | Conversations; inline run cards and checks |
| Tools | **Terminals** | `#/terminals`, `#/terminals/<session>` | All sessions on all machines, including running jobs |
| Admin | **Usage** | `#/usage` | Cost/tokens per model, role, run, member machine, over time |
| | **Settings** | `#/settings/<section>` | Workspace · Connections · Subscriptions · Packages & workflows · Machines · Remote |

Routes are hash-based (no router library); back button and deep links work; tray notifications
open `#/runs/<key>` or the inbox item. Desktop and mobile share the route table; mobile shows
Needs you, Runs, Chat, Terminals.

## Run detail (`#/runs/<key>`)
Header (key, title, state or suspension, route, machine, package@version, cost so far) · actions
(stop, move, retry) · tabs: Overview (issue, plan or spec, answers) · Timeline (jobs, gates,
events; a job opens its transcript and live session) · Code review (during `local_review`: intent → trace → tests → must-read
hunks → findings → evidence, per [review.md](review.md)) · Findings (review track).

## Features
The profile's `features: [coding, reviews, chat]` (default all; `main`'s `app_packages`) says what
the member uses. Tickets, Usage and Settings are always on. Without `coding` there is no Start →
send to team, Needs you only shows non-run items, and Runs is hidden; without `reviews` no Start →
Reviews; without `chat` no Chat. Serve refuses requests for a disabled feature, so the CLI and
phone follow the same rule. Example: a tickets-only profile (`features: []`).

## Tray and notifications
Desktop: tray icon with the open-item count; closing the window keeps the app in the tray; one
OS notification per new inbox item, opening it. Phone: a notification per new item while paired.

## Phone hosts
The phone pairs with several hosts (e.g. home and work orchestrators) and connects to one at a
time, the active one; Settings → Remote lists them with the active one's live status, Connect to
switch, Forget per host, and "Pair another host". Saved in `hosts.json` (0600) keyed by host
public key; pairing a known key replaces its entry. Status carries a sequence number so the UI
keeps the newest of an event and a command's answer; events from a previous host's connection
are dropped, and the new-item notification restarts its count on a switch. The pairing code's
address follows the same rule as machines: `--addr`, the first non-wildcard `remote.listen`, else
the Tailscale IP on a wildcard listener's port.

## Settings → Packages
Installed packages with version, routes, checks and `package check` result. Each package shows
its state diagram generated from the transition table, with the number of runs in each state
(`main`'s Workflows tab). Install, upgrade (new runs only), remove.

## Inbox items
Rendered from data, not kind-specific code:
```ts
interface InboxItem { id: string; run: string; kind: string; title: string; body: Body;
  input?: { placeholder: string }; actions: { id: string; label: string; primary?: boolean; needsText?: boolean }[] }
```
A new kind needs a server change only.

## Settings → Connections
List of connections with status chip; "Add connection": pick kind → URL → "Use my existing
`gh`/`acli`/`bkt` login" if detected, or paste token (link to the vendor's token page) → Test
(whoami + scopes) → pick repos from the list the connection sees → saved.

## Settings → Workspace → Repos → Variables
Per repo ([ADR 0028](../adr/0028-per-repo-env-variables.md)): a table of `env` rows (name, value,
the layer it comes from: team / member / repo, team-locked rows read-only) and `secret_env` rows
(name, `dev_only`, status `set` / `missing`, never the value). Add, edit, remove; a secret value is
entered once into the store and can only be replaced. A reserved name is refused inline with its
reason. Run detail → Overview shows the effective set the run's next job gets.

## States every screen handles
Loading (cached data first where it exists), empty (what to do next), error (message + retry,
drafts kept), stale (shown when polling fails), pending action (button busy, no double submit).

## Accessibility
Keyboard reachable actions, visible focus, labels on icon buttons, status not by colour only,
reduced motion respected. Check with axe on each screen during M3.

## Data flow
Poll every 3 s (desktop) / 20 s (phone) plus `inbox-changed` / `runs-changed` events; actions
call `api`, which inserts a request; the UI shows it as pending until serve sets `applied_at` (or shows its `error`), then
refresh. Shared commands work identically over the relay for the phone.

## Port from `main`
`app/src` screens (Tickets, Reviews, IssueDetail → Run detail, ReviewView, Chat, Terminals,
Usage, Settings, Workers → Machines, Credentials → Subscriptions, Packages, Workflows → Settings →
Packages, Code → Run detail Code review, Mobile, Connect, RemoteSettings), `app/src-tauri`
(tray, notifications, phone pairing), `crates/api`, the Android build scripts.
