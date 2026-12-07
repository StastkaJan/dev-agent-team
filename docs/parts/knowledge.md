# Knowledge server

VISION part 8. Decision: [ADR 0008](../adr/0008-knowledge-via-gateway.md).

## Protocol
The knowledge server **is an MCP server** (streamable HTTP, member token). The gateway connects to
it like to any other MCP server, holds the token, filters and audits calls, and exposes its tools
to runtimes. No custom API: anything that speaks MCP can be the backend.

## Start small
At M7 the "server" is a **git repo** (one directory per asset, tags `name@version` as versions,
signed tags as signatures) and a small MCP server over a local clone serves the tools with grep. A real server with a
DB and RAG comes only when search on grep is too slow or the numbers call for it (ADR 0015).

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
| `feature_map` | User-visible features of a repo's app: name, route/where, how to reach it | semver | No |
| `tool_stats` | MCP tools used per role and repo, from job records | per day | No |
| code index | Chunks/symbols/embeddings per repo revision | per repo SHA | No |

Asset manifest ([ADR 0015](../adr/0015-asset-manifest-git-catalogue.md); a public contract,
additive within a `manifest` version):
```yaml
manifest: 1
name: repo-conventions
kind: skill
version: 1.2.0
applies_to: { repos: ["api-*"], roles: [implementer, code_reviewer] }
files: [SKILL.md, examples.md]
# hook, mcp and workflow assets: published as a signed git tag name@version (ADR 0016)
```

## Agent-facing tools (MCP, via gateway)
| Tool | Returns |
|---|---|
| `search_code(query, repos?, k?)` | Snippets with repo, path, line, SHA |
| `search_assets(query, kind?)` | Asset names, versions, descriptions |
| `get_asset(name, version?)` | Text files of a skill/prompt/agent (never hooks or MCP) |
| `get_facts(repo, topic?)` | Confirmed facts for the repo |
| `propose_fact(repo, text, evidence)` | Records a candidate fact (needs confirmations) |

MCP tool names; placeholders until the server is built.

## Trust split
- Text assets (skills, prompts, facts) may be fetched on demand by the agent.
- Executable assets (hooks, MCP configs) are applied by the orchestrator **at job start only**,
  from approved, signed versions pinned for the run. An agent can never fetch and run them.
- Workflow packages need the member's `asset_approve` before install.

## Token optimisation (from TokenEconomizer), shared through the server
TokenEconomizer keeps its learning on one machine; dat keeps it on the knowledge server so every
member's runs learn from and use the same data:
- learned facts (its micro-skills), below;
- tool-use stats per role and repo, which the gateway reads to hide MCP extras a role never uses;
- the failure-loop judge prompt, as a versioned `prompt` asset.

## Skills for roles
- **Role-sized, not general.** A role's skill holds the rules that role applies (for example
  red-first and property tests for `test_author`, the finding categories for `plan_reviewer`).
  It's distilled from the maintainer's broad skills, never a copy of them: a long general skill
  costs tokens on every job and dilutes the prompt.
- **Checkable rules aren't skills.** A rule a tool can check becomes a gate or lint (ADR 0024);
  skills keep only what needs judgment.
- **Delivery:** at job start `/job/input.json` lists each pinned skill's name, version and
  description; the bodies are mounted read-only at `/job/skills/<name>/` and the agent reads
  them when it needs them. From M7, catalogue skills can also be fetched with `get_asset`.
- **Before M7** skills live in the package (`packages/<id>/skills/<name>/`) with the same
  manifest, so moving them to the catalogue is a copy, not a migration.
- A skill change is a version bump and gets an eval-set run before a package pins it.

## Learned facts
- Candidate facts come from job outcomes (e.g. the test command that actually worked).
- A fact is served after **3 confirming runs from distinct sources** (different tickets or PRs;
  runs on the same ticket count once); contradicted facts are retired.
- A fact stays local to the repo's runs until a member approves it for the whole team (threat
  model #13: one injected ticket can't confirm its own fact).
- Facts for a repo are injected at job start for roles that `applies_to` them, so agents skip
  rediscovery. Measure cost per run before and after.

## Learned facts vs checks
A candidate fact that states a mechanically checkable rule ("never import X from Y", "don't use
`setTimeout` in components") is not served as prose: it becomes a `guardrail_proposal`
([workflows.md](workflows.md#findings-and-nits), ADR 0024). Facts stay for what no tool can check
(which test command works, which service is slow to start).

## Feature map
Per repo with a UI: a list of user-visible features (name, route or place on screen, how to
reach it, which test or screenshot covers it). It gives members and agents one vocabulary
("the thing in the left sidebar" has a name), names screenshots in the evidence pack
([review.md](review.md#evidence-pack)) and drives the `uat` role's walk through the site.
Drafted by a crawl role on first UAT, approved by the member like a team fact; a run that adds or
removes a user-visible feature updates it in the same change.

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
`skills/` and the repos' `.claude/skills`, both loaded by chat only; `prompts/` (a role prompt plus
`_common.md` per job); `/refs/<repo>` git dirs of the profile's repos, read-only. No server, no
`kb/`. Pipeline jobs run with `--setting-sources user`, so a repo's `CLAUDE.md` and skills don't
reach them (checked 2026-11-30).

## Built (first slice, `refactor`)
- `crates/knowledge`: the MCP server (`/mcp`, member bearer token) with `search_assets`,
  `get_asset` (text kinds only; `version` reads tag `name@version`) and `search_code`
  (`git grep` at each repo's default branch commit; only repos the token's member may read,
  a requested other repo reads as "not indexed for you"). Results that serve an asset carry
  `_meta["dat/assets"]`, which the gateway copies into the audit line as `assets`.
- Profile `knowledge:` (`catalogue` path or clone URL, `allowed_signers` and `revoked` in the
  team profile directory, `apply: [name@version]`, `listen`). `dat knowledge sync` clones or
  fast-forwards the catalogue into `data/knowledge/catalogue`; `status` prints assets by kind
  and each `apply` verdict; `serve` runs a member-run server over the profile's `/refs` git
  dirs. Expose it with `dat mcp add knowledge <url> --auth bearer` (the token goes to
  `MCP_KNOWLEDGE_TOKEN`, which `serve` also reads) and `dat mcp allow`.
- Job start: every `apply` asset must be an annotated tag signed by a key in `allowed_signers`
  (git `verify-tag`, `gpg.format=ssh`), key and tag not in `revoked` (key lines and tag names,
  one per line). Its files come from the tag into `/job/input.json` as `executable_assets`;
  a refused one records `knowledge_asset_refused` and stops the job. Job end records
  `knowledge_assets_used` from the gateway audit.
- Not yet: member access from the VC host (needs the team-hosted server and org's VC handles),
  `get_facts`/`propose_fact`, installing hooks and MCP configs into the agent CLI's settings,
  the 10-minute team profile refresh.

## Before the server (ADR 0029)
Three file-based steps, each kept only if `eval_summary.py` shows fewer turns or escalations:
1. **Repo instructions**, for the eight code roles. (`uat` gets only its `uat.skill` text, in the job input, ADR 0030.) `CLAUDE.md` / `AGENTS.md` and `.claude/skills` of the repo, read from the
   base branch through `/refs` (never the worktree or a PR head), mounted read-only and named in
   the job input. The repo's `.claude/settings.json` is never loaded.
2. **Skills for roles** as in the section above, from `packages/<id>/skills/` and `skills/`.
3. **Facts file.** `facts.md` beside the repo entry in the profile, mounted like a skill; new
   lines are proposed as a confirm card with evidence. Confirmation counting waits for the server.
   Built (ADR 0009): the team file is `profiles/<profile>/facts/<repo>.md` (changed by PR); a
   `config`/`docs` `rule_key` kept in 3 distinct runs raises a `fact_proposal` card, and `keep`
   appends its line to the member's `config/local/<profile>/facts/<repo>.md`. Both reach every job
   on the repo as `repo_facts` (8 KB bound).
