# UI (desktop and mobile)

Decision: [ADR 0005](../adr/0005-keep-tauri-react.md).

## Responsibility
Show state and collect the member's decisions. The UI never holds credentials and never
orchestrates; it reads the member's state DB through `api` and turns every decision into a
`requests` row that serve applies (single writer). Credentialed reads (ticket and review-request
lists) go through the `dat` CLI.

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
Header (key, title, state or suspension, machine, package@version, cost so far) · actions
(stop, move, retry) · tabs: Overview (issue, plan or spec, answers) · Timeline (jobs, gates,
events; a job opens its transcript and live session) · Code review (diff + comments, during
`local_review`) · Findings (review track).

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

## States every screen handles
Loading (cached data first where it exists), empty (what to do next), error (message + retry,
drafts kept), stale (shown when polling fails), pending action (button busy, no double submit).

## Accessibility
Keyboard reachable actions, visible focus, labels on icon buttons, status not by colour only,
reduced motion respected. Check with axe on each screen during M3.

## Data flow
Poll every 3 s (desktop) / 20 s (phone) plus `inbox-changed` / `runs-changed` events; actions
insert a request, show it as pending until serve sets `applied_at` (or shows its `error`), then
refresh. Shared commands work identically over the relay for the phone.

## Port from `main`
`app/src` screens (Tickets, Reviews, IssueDetail → Run detail, ReviewView, Chat, Terminals,
Usage, Settings, Workers → Machines, Credentials → Subscriptions), `app/src-tauri`, `crates/api`.
