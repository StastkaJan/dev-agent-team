# 06. Threat model

Method: four questions + STRIDE on the container diagram ([02](02-containers.md)). Revisit when a
trust boundary, store or agent tool is added. Date: 2026-11-09, next review at milestone M3.

## 1. What are we working on?
Trust boundaries:
- **B1** Member ↔ orchestrator (app, phone via relay)
- **B2** Orchestrator ↔ runtime (agent code runs here; treat as hostile)
- **B3** Runtime ↔ gateway / proxy (agent's only ways out)
- **B4** Orchestrator ↔ compute unit (another machine, possibly shared)
- **B5** Orchestrator / gateway ↔ team server
- **B6** Orchestrator ↔ tracker / VC (untrusted content comes in here: tickets, PR text, comments)

Sensitive data: tracker/VC/MCP tokens, model subscriptions, private source code, ticket content,
member identity.

The core risk is the **lethal trifecta**: an agent that reads untrusted input (tickets, PRs, web
pages), sees private data (code) and has a way out. A repo runtime has all three: it must read
the ticket and the code, and it must reach the model API and package registries. dat narrows the
way out as far as it can:
- **No credential in the runtime.** The egress proxy adds the model credential itself
  (`ANTHROPIC_BASE_URL` → proxy), so the agent holds nothing it could reuse, and the proxy refuses
  model API requests that carry any other key (an attacker's account). **(confirm)** that the
  Claude/Codex CLIs run with a dummy token while the proxy injects a subscription OAuth token;
  if not, the token stays in the runtime ([ADR 0012](../adr/0012-accepted-risk-model-channel.md)).
  **Not built (2026-12-30):** the token is an environment variable in the job's container, and the
  proxy checks only host and port. The controls below that rely on injection (#1, #2, #17) don't
  hold yet.
- **Registries only through a read-only caching mirror**, so request paths can't carry data to
  an attacker-controlled host. **Built (2026-12-30)** for the private registries a repo declares,
  in gates without `stack`, uncached; public registries are still reached directly by host.
- **Outbound actions only as intents** executed by code after checks.

What remains is the model API itself: the provider sees what the agent sends. That is inherent to
using a hosted model and is an accepted risk ([ADR 0012](../adr/0012-accepted-risk-model-channel.md)).

## 2. What can go wrong?
| Element | S | T | R | I | D | E |
|---|---|---|---|---|---|---|
| B1 app/phone → orchestrator (`api` socket, relay) | Stolen phone pairing; another local process connects to the `api` socket | Forged inbox answer | Who approved? | Tokens shown in UI | Command flood | Phone calls desktop-only command |
| B2 runtime | — | Agent edits gates/tests to pass; edits repo scripts the gates execute | — | Agent reads secrets from env/mounts | Runaway job cost | Container escape; Docker socket |
| B3 gateway/proxy | Job uses another job's key; agent uses its own model key | Tool output injection | Unaudited tool call | Exfiltration via allowed host (registry paths, model API with a foreign key) | Tool call storm | Write tool used without intent |
| B4 compute unit | Fake machine pairs | Result tampered | — | Shared machine sees other member's code | Machine hogged | Session attached by wrong member |
| B5 team server | Forged member token; forged change to the team profile repo (trust root) | Poisoned asset/skill or hook; poisoned learned fact | Who published? | Index leaks repos to non-members | Server down | Member gets admin scope; package lowers the team's checks |
| B6 tracker/VC input | — | Prompt injection in ticket/PR | — | Agent quotes secrets into PR text | Huge PR/diff | Injected text triggers write intent |

## 3. What are we going to do about it?
| # | Threat | Decision | Fix | Check |
|---|---|---|---|---|
| 1 | Secrets reachable in runtime | Eliminate | No tracker/VC/MCP/knowledge credential; model credential injected by the proxy ((confirm) for CLI OAuth tokens, else ADR 0012); env scrubbed except the repo's plain `env`. Box-only secrets and repo `secret_env` are dev/test credentials only, never production, and `secret_env` never reaches an agent job's env (ADR 0028) | Test per runtime kind: env + mounts contain no known secret except box secrets marked `dev_only`; agent job env has no `secret_env` key |
| 2 | Exfiltration via egress | Mitigate | Per-job allowlist; default deny; proxy refuses model API calls with a key it didn't inject; registries only via a read-only caching mirror; crawl runtimes have no private code mounted, except the code-writing roles' browser on the ticket's site (ADR 0040, accepted risk). Residual: the model provider itself (ADR 0012). The mirror still serves any public package, so a malicious dependency an agent adds is caught as a lockfile/manifest edit in `must-read` (#12) | Proxy tests (foreign key refused, registry host refused); crawl runtime spec forbids repo mounts |
| 3 | Injected write actions | Mitigate | Agents return intents; code validates against schema and run state; outbound only at allowed states; user checks before push/post | State machine tests: no VC/tracker write outside allowed states |
| 4 | Agent weakens gates | Mitigate | Gate commands come from profile, not the worktree; red-test check before implementation | Gate test with a tampered repo |
| 5 | Poisoned AI asset / hook | Mitigate | Hooks and MCP configs only at job start from approved, signed versions; agent-fetched assets are text only | Test: hook from `get_asset` is never executed |
| 6 | Shared machine data leak | Mitigate | Per-member sessions and workspaces; cleanup after run; member scope checked on attach | Attach test with wrong member token |
| 7 | Forged machine / phone | Mitigate | Pairing code + Noise keys; org admission; revocation | Pairing tests ported from `main` |
| 8 | Runaway cost; huge PR/diff or ticket | Mitigate | Bounds per role/run, budget suspension, failure-loop judge; size limits on ticket text, diff and job input (over the limit → escalation) | Bound tests; size-limit tests; usage alert |
| 9 | Index leaks repos | Mitigate | Knowledge queries filtered by the member's repo access | Query test as a member without access |
| 10 | Approval repudiation | Mitigate | Every user check answer is an event with member, time, item | Event exists for every transition out of a check |
| 11 | Docker socket abuse | Eliminate | Runtimes never get the Docker socket; only the daemon does | Mount test |
| 12 | Gates execute agent-edited repo files (package.json scripts, test/CI config, lockfiles) | Mitigate | Edits to files gates execute are a local-review finding the member must see; box secrets dev-only (#1) | Test: a diff touching `scripts` in package.json produces the finding |
| 13 | Poisoned learned fact (all confirmations from runs on one injected ticket) | Mitigate | A fact counts only confirmations from distinct runs with different sources (tickets/PRs); team-wide only after a member approves it | Test: 3 confirmations from one source don't publish the fact |
| 14 | Package lowers checks (e.g. chat-drafted `local_review: false`) | Mitigate | Team profile sets a check floor; `package check` refuses packages below it | `package check` test with a package under the floor |
| 15 | Central read-only indexing credential stolen or over-shared (exception to ADR 0002) | Mitigate | Held only by the team server; short-lived per-job tokens if indexing runs on a compute unit; read-only scope; access lists refreshed from the VC host; queries filtered server-side (ADR 0014) | Test: indexing credential absent from compute unit config and runtime env; scope check at start |

| 16 | Local process drives `api` (answers checks, starts runs) | Mitigate | `api` socket owner-only (0600 in WSL2/Linux/macOS); a per-install token the app presents on connect; **(confirm)** how the socket crosses into WSL2 keeps that restriction | Test: connect without the token is refused; socket mode check at serve start |
| 17 | Proxy holding model tokens is abused | Mitigate | Random job key per job, valid only for that job's lifetime; proxy injects only for requests carrying that job's key, only to the model API host; tokens in memory only | Proxy tests: expired key refused; job A's key can't get job B's credential |
| 18 | Secret written into PR/comment/tracker text | Mitigate | Redactor runs over every intent's text before its effect executes (same secret list as logs) | Test: an intent containing a known secret posts redacted text |
| 19 | Phone calls a desktop-only command | Mitigate | Relay path serves only the shared command list (as on `main`) | Test: desktop-only command over the relay is refused |
| 20 | Team profile repo (allowed signers, revocations, check floor) changed by an attacker | Mitigate | Protected branch, reviewed PRs, signed commits; orchestrators verify the profile commit signature against a pinned admin key | Test: unsigned profile commit is not applied |
| 21 | Agent disguises a risky change as mechanical to land in `skip` | Mitigate | `skip` only when a tool verifies the change (formatter, AST rename/move, generator); otherwise `skim` or `must-read` (ADR 0018) | Test: a "rename" that also changes behaviour is not `skip` |
| 22 | Injected ticket or transcript text, read through chat's dat debug tools, steers chat into proposing a harmful fix | Mitigate | dat tools are read-only and redacted; every fix is a confirm card showing the exact request; chat can't click its own cards or answer checks; the gateway's `api` token is accepted only for read tools | Tests: a debug-tool result containing "approve this" produces no request without a member action; the gateway token can't insert a request |
| 23 | Chat reads private data (debug tools, repos) plus untrusted text, then leaks it through a write-capable MCP tool (e.g. post a message) | Mitigate | In chat, external MCP tools run without a confirm only when the member's grant marks them read-only; every other call is a confirm card showing its arguments | Test: an unmarked MCP tool call from chat waits for a member click |
| 24 | Box in `open` network mode: code in the worktree (agent-edited) reaches the whole internet from the box | Mitigate | `open` only from the profile's repo entry, never the worktree; egress container drops private ranges and host addresses; no agent session gets `open` egress itself; the review evidence states the box ran `open` | Tests: `open` in a worktree file is ignored; box in `open` can't reach a private address; evidence lists the mode |
| 25 | Private registry token leaks from a runtime, or a job pulls another repo's private packages | Mitigate | Token only in the mirror, read from the member's secret store; upstreams from the profile's repo entry only; mirror serves a private upstream only to jobs of repos that declare it; mirror refuses writes (ADR 0023). Residual: the agent can send packages it may read to the model provider (ADR 0012) | Tests: no registry token in runtime env or mounts; other repo's job gets 403; publish refused; `registries:` in a worktree file ignored |
| 26 | A repo entry's variables steer traffic or credentials (`HTTPS_PROXY`, `ANTHROPIC_BASE_URL`, `NPM_CONFIG_REGISTRY`, `LD_PRELOAD`) | Eliminate | Reserved names refused when the profile is parsed; variables only from the profile, never the worktree (ADR 0028) | Tests: each reserved name refused with its reason; `env:` in a worktree file ignored |
| 27 | Browser check (`uat`) on third-party pages: real analytics events or third-party requests (distorted numbers, traffic that looks like abuse); a hostile testing URL or page steers the role | Mitigate | Code appends `uat.debug_param` before the first request, aborts `uat.block_hosts`, allows only profile hosts, and turns a failed `uat.debug_check` into "not run"; testing URL only from `pr_comment.author` with host on `uat.hosts`; `local` pages only on `uat.local.page_hosts`, never hosts from the spec; findings structured, no free page text; `local` mount is the build output only (ADR 0030) | Tests: blocked host aborted; failed debug check is "not run"; a comment by another author or on another host is ignored; a Sample URL on an unlisted host widens nothing; `serve_at/../x` refused; a `rewrite` body outside the build output refused |
| 28 | A PR under review runs its install scripts on the member's machine through `setup_host` | Eliminate by default | A review doesn't run `setup_host`; the repo's owner can allow it per repo, which accepts the risk for that repo ([ADR 0042](../adr/0042-reviews-dont-run-host-setup.md)) | Test: a review of a repo with `setup_host` runs no gate and stores the reason |

## 4. Did we do a good job?
- [x] Every trust boundary has rows.
- [ ] Every "mitigate" has a check implemented (track in roadmap exit criteria).
- [ ] Accepted risks written as ADRs: [ADR 0012](../adr/0012-accepted-risk-model-channel.md) (proposed).
- [ ] No role has private data + untrusted input + an exfiltration path. **Not met** for repo
  runtimes: narrowed to the model API channel, accepted in ADR 0012.
