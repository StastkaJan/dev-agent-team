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
pages), sees private data (code) and has a way out. dat removes the third leg: no credentials in
runtimes, egress allowlisted, outbound actions only as intents executed by code after checks.

## 2. What can go wrong?
| Element | S | T | R | I | D | E |
|---|---|---|---|---|---|---|
| B1 app/phone → orchestrator | Stolen phone pairing | Forged inbox answer | Who approved? | Tokens shown in UI | Command flood | Phone calls desktop-only command |
| B2 runtime | — | Agent edits gates/tests to pass | — | Agent reads secrets from env/mounts | Runaway job cost | Container escape; Docker socket |
| B3 gateway/proxy | Job uses another job's key | Tool output injection | Unaudited tool call | Exfiltration via allowed host | Tool call storm | Write tool used without intent |
| B4 compute unit | Fake machine pairs | Result tampered | — | Shared machine sees other member's code | Machine hogged | Session attached by wrong member |
| B5 team server | Forged member token | Poisoned asset/skill or hook | Who published? | Index leaks repos to non-members | Server down | Member gets admin scope |
| B6 tracker/VC input | — | Prompt injection in ticket/PR | — | Agent quotes secrets into PR text | Huge PR/diff | Injected text triggers write intent |

## 3. What are we going to do about it?
| # | Threat | Decision | Fix | Check |
|---|---|---|---|---|
| 1 | Secrets reachable in runtime | Eliminate | Only the job's model token enters; others never mounted; env scrubbed | Test per runtime kind: env + mounts contain no known secret |
| 2 | Exfiltration via egress | Mitigate | Per-job allowlist; default deny; crawl runtimes have no private code mounted | Proxy test; crawl runtime spec forbids repo mounts |
| 3 | Injected write actions | Mitigate | Agents return intents; code validates against schema and run state; outbound only at allowed states; user checks before push/post | State machine tests: no VC/tracker write outside allowed states |
| 4 | Agent weakens gates | Mitigate | Gate commands come from profile, not the worktree; red-test check before implementation | Gate test with a tampered repo |
| 5 | Poisoned AI asset / hook | Mitigate | Hooks and MCP configs only at job start from approved, signed versions; agent-fetched assets are text only | Test: hook from `get_asset` is never executed |
| 6 | Shared machine data leak | Mitigate | Per-member sessions and workspaces; cleanup after run; member scope checked on attach | Attach test with wrong member token |
| 7 | Forged machine / phone | Mitigate | Pairing code + Noise keys; org admission; revocation | Pairing tests ported from `main` |
| 8 | Runaway cost | Mitigate | Bounds per role/run, budget suspension, failure-loop judge | Bound tests; usage alert |
| 9 | Index leaks repos | Mitigate | Knowledge queries filtered by the member's repo access | Query test as a member without access |
| 10 | Approval repudiation | Mitigate | Every user check answer is an event with member, time, item | Event exists for every transition out of a check |
| 11 | Docker socket abuse | Eliminate | Runtimes never get the Docker socket; only the daemon does | Mount test |

## 4. Did we do a good job?
- [x] Every trust boundary has rows.
- [ ] Every "mitigate" has a check implemented (track in roadmap exit criteria).
- [ ] Accepted risks written as ADRs (none accepted yet).
- [x] No role has private data + untrusted input + an exfiltration path.
