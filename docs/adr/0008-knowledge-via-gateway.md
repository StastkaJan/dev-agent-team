# 0008. Knowledge only through the MCP gateway; executable assets only at job start

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
A remote team server will hold AI assets and code RAG, and agents should query it while they
work. Runtimes must not hold credentials (Q1), and some assets (hooks, MCP configs) execute code.

## Considered options
1. Agents query via gateway MCP tools; the gateway holds the member token; hooks and MCP configs
   are applied by the orchestrator at job start from approved, signed, pinned versions.
2. Runtimes call the knowledge server directly with a scoped token.
3. Copy everything into runtimes at start; no live queries.

## Decision
Option 1. The knowledge server speaks MCP (streamable HTTP); the gateway is its only client.

## Consequences
- Good: no credential in runtimes; every query audited; backend (grep → RAG) swappable behind the
  same tools; an injected agent can't pull in a poisoned hook.
- Bad: the gateway becomes a dependency of every job that uses knowledge; an extra hop of
  latency; an agent can't adopt a new hook mid-job even when it would help.
- Revisit when: query latency through the gateway measurably slows jobs.

## Confirmation
Tests: a hook returned by `get_asset` is never executed; runtime env contains no knowledge token.
