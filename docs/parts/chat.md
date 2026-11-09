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
| Start a run | Chat returns an intent `start_run {repo, package, brief, source: chat}`; the UI shows a confirm card; code creates the run linked to the conversation. |
| Follow a run | The conversation subscribes to the run's events: state changes and user checks appear inline. |
| Answer checks | The inline check card calls the same `answer(item_id, …)` as the inbox. |
| Draft a workflow / asset | Chat writes into a scratch package dir; code runs `package check`; an `asset_approve` item shows the diff; install, optionally publish to the team catalogue. |
| Skills | AI assets from the knowledge server and the repo's `.claude/skills`; the composer can switch single ones off. EGM's brainstorm/draft skills are the first to add. |

## Models
Claude and Codex through their CLIs inside the chat runtime (member's subscriptions); other
providers through OpenAI-compatible APIs (API keys in the secret store). Chooser per conversation.

## Data
`conversations(id, title, model, created_at, updated_at)`, `messages(conversation, seq, role, json)`,
`conversation_runs(conversation, run_key)`. Transcripts on disk like jobs.

## Rules
- Chat never pushes, posts or writes to the tracker; it can only ask for a run or an install.
- Chat runtime is read-only on repos; writes go to its scratch dir.
- A chat that started a run doesn't control it: the run follows its workflow and checks.

## Port from `main`
`chat.rs` (CLI adapters, OpenAI-compatible adapter, skills menu), `Chat.tsx`.

## Open questions
- Can chat start runs on review requests too ("review PR 41")? Assumed yes, same intent.
- Is a chat conversation shared with the team? Assumed private to the member.
