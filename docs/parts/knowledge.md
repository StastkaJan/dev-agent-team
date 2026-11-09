# Knowledge server

VISION part 8. Decision: [ADR 0008](../adr/0008-knowledge-via-gateway.md).

## Responsibility
A remote team service holding everything knowledge-related, which agents query while they work:
AI assets, code knowledge across company repos, learned facts. Agents reach it only through the
MCP gateway.

## Content
| Kind | Examples | Versioned | Executable? |
|---|---|---|---|
| `skill` | SKILL.md + files | semver | No (text) |
| `agent` | Role definition (prompt, schema, model, tools) | semver | No |
| `prompt` | Prompt fragments | semver | No |
| `workflow` | Package (see [workflows.md](workflows.md)) | semver | Defines what runs → approval needed |
| `hook` | Agent CLI hooks | semver, signed | **Yes** |
| `mcp` | MCP server config | semver, signed | **Yes** |
| `fact` | "api-data tests need `npm run pacing-test`" | append + confirmations | No |
| code index | Chunks/symbols/embeddings per repo revision | per repo SHA | No |

Asset manifest:
```yaml
name: repo-conventions
kind: skill
version: 1.2.0
applies_to: { repos: ["api-*"], roles: [implementer, code_reviewer] }
files: [SKILL.md, examples.md]
signature: …          # required for hook and mcp
```

## Agent-facing tools (MCP, via gateway)
| Tool | Returns |
|---|---|
| `search_code(query, repos?, k?)` | Snippets with repo, path, line, SHA |
| `search_assets(query, kind?)` | Asset names, versions, descriptions |
| `get_asset(name, version?)` | Text files of a skill/prompt/agent (never hooks or MCP) |
| `get_facts(repo, topic?)` | Confirmed facts for the repo |
| `propose_fact(repo, text, evidence)` | Records a candidate fact (needs confirmations) |

Names are placeholders until the server API is designed.

## Trust split
- Text assets (skills, prompts, facts) may be fetched on demand by the agent.
- Executable assets (hooks, MCP configs) are applied by the orchestrator **at job start only**,
  from approved, signed versions pinned for the run. An agent can never fetch and run them.
- Workflow packages need the member's `asset_approve` before install.

## Learned facts (from TokenEconomizer)
- Candidate facts come from job outcomes (e.g. the test command that actually worked).
- A fact is served after **3 confirming runs from distinct sources** (different tickets or PRs;
  runs on the same ticket count once); contradicted facts are retired.
- A fact stays local to the repo's runs until a member approves it for the whole team (threat
  model #13: one injected ticket can't confirm its own fact).
- Facts for a repo are injected at job start for roles that `applies_to` them, so agents skip
  rediscovery. Measure cost per run before and after.

## Code index
Who reads the repos and who filters results: [ADR 0014](../adr/0014-code-index-access.md)
(option a, confirmed at M7: a read-only indexing account held only by the team server, which also
checks each member's VC access itself through the VC API, using the member's handle from org).
- The indexer runs on the team server, or on a compute unit with a short-lived read-only token
  the server issues for that one job, per repo, on new commits to default branches.
- Queries are filtered by the member's repo access as the **server** knows it, never by a list the
  orchestrator sends (threat model #9).
- Storage and embedding choice deferred until repo count and size are known (see
  [01-context](../architecture/01-context.md) open questions).

## Records
Every job records assets and facts used (`name@version`) so a run can be replayed and a bad
asset traced.

## Today on `main`
`skills/` (loaded by chat), repos' `.claude/skills`, `kb/` mounted at `/kb`, `prompts/`. No server.
