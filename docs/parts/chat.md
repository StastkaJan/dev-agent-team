# Chat

VISION part 4.

## Responsibility
The conversational entry point. Chat answers, explores and plans; it does **not** change code
itself. Development or testing requests become normal workflow runs. Chat can also draft new
workflows and AI assets, installed only after the member approves.

## Capabilities
| Capability | How |
|---|---|
| Ask / explore | One chat session = one read-only runtime with the repo(s) mounted and gateway tools (knowledge, MCP). |
| Start a run | Chat returns an intent `start_run {repo, package, brief, route?, source: chat}` (route per [workflows.md](workflows.md#routes)); the UI shows a confirm card; code creates the run linked to the conversation. |
| Follow a run | The conversation subscribes to the run's events: state changes and user checks appear inline. |
| Answer checks | The inline check card inserts the same `answer` request as the inbox. |
| Propose settings | As on `main`: chat reads the profile and the member's personal overlay read-only and proposes a whole personal file (`profile.yaml`, `repos.yaml`, `mcp.yaml`); the `settings` intent shows the diff on a confirm card; code validates, writes and rolls back if the profile stops loading. Never `.env` or secrets. Tracked and shared files (role models, prompts, packages, the team profile) change through a PR run, not here ([ADR 0029](../adr/0029-self-dev-loop-and-job-knowledge-from-files.md)). |
| Save a skill | As on `main`: chat proposes a skill; a confirm card saves it to `skills/<name>/` (later through `asset_approve`). Pipeline roles can use it once a package names it (ADR 0029). |
| Change dat itself | A `start_run` on the dat repo: PR, merge by the member, "Update dat". No direct edits. A Done target (ADR 0029). |
| Draft a workflow / asset | Chat writes into a scratch package dir; code runs `package check`; an `asset_approve` item shows the diff; install, optionally publish to the team catalogue. |
| Use tools | The chat agent gets tools as MCP through the gateway: knowledge (`search_code`, `get_asset`, …), the member's approved MCP servers, and the dat tools below. dat and knowledge tools are reads. External MCP tools run freely only if the member's grant marks them read-only; any other tool call is an intent with a confirm card (threat model #23). |
| Debug dat itself | Read-only `dat` tools (below) let chat explain why a run is stuck, why a ticket wasn't picked up, why a gate or job failed, and propose the fix as an intent. |
| Skills | AI assets from the knowledge server and the repo's `.claude/skills`; the composer can switch single ones off. EGM's brainstorm/draft skills are the first to add. |

## dat tools (for debugging)
Served by `api` inside serve as an MCP server the gateway exposes to the chat runtime; reads only.
The gateway reaches it with its own token that `api` accepts **only** for these read tools, so
nothing coming through the gateway can insert a `requests` row.
| Tool | Returns |
|---|---|
| `list_runs(state?, repo?)` | Runs with state, suspension, package, machine |
| `run_timeline(run)` | Events of the run, effects with attempts and `last_error`, open checks |
| `job_log(job, part)` | Redacted transcript, gate log or output of a job |
| `ticket_status(source, id)` | The normalized issue, whether the poller saw it (`seen`), and which filter skipped it |
| `connection_test(name)` | Runs the whoami + scope test of a connection in serve (rate-limited), returns the result |
| `package_show(id@version)` | Package YAML, `package check` result, check floor comparison |
| `machine_status(name)` | Compute unit health, sessions, last probe |

Fixes chat may propose (each a confirm card → `requests` row, same as the UI): `retry`, `move`,
`stop`, `start_run` (e.g. re-run a ticket), `settings` (a personal settings file), and a new
package version through `asset_approve`. Chat never edits state, settings or connections
directly; a settings change is written by code after the member's click.

## Models
Claude and Codex through their CLIs inside the chat runtime (member's subscriptions); other
providers through OpenAI-compatible APIs (API keys in the secret store): OpenAI, Gemini, Mistral,
Groq, xAI, DeepSeek, OpenRouter, Ollama, as on `main`. Chooser per conversation. Replies stream;
the composer sets the thinking level; stop ends the reply (and the chat runtime's job).

## Data
`conversations(id, title, model, created_at, updated_at)`, `messages(conversation, seq, role, json)`,
`conversation_runs(conversation, run)`. Transcripts on disk like jobs.

## Rules
- Chat never pushes, posts or writes to the tracker; it can only ask for a run or an install.
- Chat runtime is read-only on repos; writes go to its scratch dir.
- A chat that started a run doesn't control it: the run follows its workflow and checks.
- Debug tools return redacted text only (same redactor as job output) and never secrets or tokens;
  ticket and transcript text in their results is untrusted input, so it can't approve anything:
  every change still needs the member's click (threat model #22).

## Port from `main`
`chat.rs` (CLI adapters, OpenAI-compatible adapter, skills menu), `Chat.tsx`.

## Decisions (decided 2026-11-10)
- Chat starts review-track runs too ("review PR 41"), with the same `start_run` intent.
- Conversations are private to the member (in their `state.db`); export as a file only.
