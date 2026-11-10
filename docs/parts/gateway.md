# MCP gateway

Containers: [02-containers](../architecture/02-containers.md). Knowledge access through it:
[ADR 0008](../adr/0008-knowledge-via-gateway.md).

## Responsibility
The only way a runtime reaches MCP tools. It holds the MCP servers' credentials (bearer or
OAuth), exposes to each job only the tools its grant names, limits arguments, caps and redacts
results, and audits every call. Agents never see an MCP credential.

## Servers
Configured per profile (team layer + member's local layer), as on `main`'s `mcp.yaml`:

| Key | Default | Meaning |
|---|---|---|
| `url` | required | Streamable HTTP URL |
| `auth` | none | `bearer: <secret name>` or `oauth: {scopes, client_id?}` |
| `headers`, `ca_file` | — | Extra headers; extra CA (file next to the profile) |
| `timeout_secs` | 50 | Per call; `doctor` fails at 60 or more |
| `max_result_bytes` | 65536 | Cap after redaction |
| `tools.<t>.read_only` / `write` | false | Member marks a tool exposable |
| `tools.<t>.deny_args` | `[]` | Stripped from the schema, rejected in calls |
| `tools.<t>.limits` | — | Integer `{max, default}` per arg; `time_range {start, end, unit, max, default}` |
| `prefetch.<set>[]` | — | `{as, server, tool, args}`; args may use `now` and `-<duration>` |

Adding a server: `dat mcp add` → `dat mcp tools` (upstream offer with read-only hints) →
`dat mcp allow` (pick tools) → `dat mcp login` for OAuth (loopback callback, the member confirms
the origins, tokens stored by the gateway, 0600). Health per server: `ok` · `needs_login` ·
`down: <reason>`; `needs_login` and `down` open `mcp_login` / `mcp_down` inbox items.

## Grants
- A job's tools = its role's `mcp:` list + the repo's `mcp:` list, resolved against the allowed
  tools. Before the job starts, serve checks health of every needed server; one not `ok` fails
  the start with the inbox item instead of running a job without its tools.
- One random key per job, valid until the job ends or its deadline; no grant = empty tool list.
- Chat runtimes get grants too, under chat's confirm rule ([chat.md](chat.md), threat model #23).

## Call path
Key valid → grant exists and unexpired → tool in grant and exposable (fail closed if the
upstream list can't be read) → call budget → `deny_args` rejected, limits applied (notes added)
→ upstream call within `timeout_secs` → redact, then cap at a line boundary → audit line
(`ok`, `denied`, `budget`, `rejected`, `upstream_error`, `no_grant`, `tool_changed`). Audit lines
are ingested by serve as events.

## Prefetch
A role may declare a prefetch set. At job start serve asks the gateway to run it (exposure, cap,
redaction and audit apply; argument limits and budget don't) and writes the results into
`/job/input.json` as `mcp_prefetch`. First user: the optional `log_checker` role (production
error lines of the last hour vs a 7-day baseline from Loki), which returns `ok`, `findings` or
`monitoring_gap`.

## Jobs on other machines
Agents on a compute unit call a forwarder on that machine; it carries the call over the
orchestrator link to this machine's gateway with the job's key. The forwarder stores nothing,
never retries, and answers `not sent` or `outcome unknown` on link failures.

## Port from `main`
`crates/mcp-gateway`, `crates/dat/src/mcp.rs`, `crates/core/src/mcp.rs`,
`worker/mcp_fwd.rs`, `worker/mcp_relay.rs`, `prompts/log_checker.md`, `schemas/log_checker.json`,
`scripts/mcp-e2e.sh`, `tests/fixtures/loki`.
