# MCP gateway Phase 0 spike

Run on 2026-10-27 with `claude-code/2.1.309` in `dat/agent-base`, model `claude-haiku-5-5`
(`--model haiku`), stub = `tests/fixtures/mcp-stub/stub.py`, runner = `scripts/mcp-spike.sh`.

## Loki MCP server choice

`grafana/loki-mcp` tag `v0.6.0` (commit `c8148563`), built by compose from
`https://github.com/grafana/loki-mcp.git#v0.6.0`. It needs no bridge: it serves streamable HTTP,
but on `/stream`. Its `/mcp` path is the legacy SSE message endpoint. The fixture's Caddy
rewrites `/mcp` to `/stream`, so the fixture URL stays `http://loki-mcp-auth:8080/mcp`.
The server is stateful (it issues `Mcp-Session-Id`) and reports `serverInfo.version` `0.1.0`.

Tools (`tests/fixtures/loki/tools.json`): `loki_query`, `loki_label_names`, `loki_label_values`.

| Item | Value |
|---|---|
| Query tool | `loki_query` |
| `query` | string, required (LogQL) |
| `start` / `end` | strings, optional. `start` defaults to 1h ago, `end` to now. Accepted forms: `now`, a negative Go duration such as `-2h`, RFC3339 and some other layouts. |
| `limit` | number, optional, default 100 |
| Other args | `url`, `org`, `username`, `password`, `token`, `format` (`raw`/`json`/`text`). `url`, `token`, `password` let the caller redirect the server and pass credentials, so the gateway must strip or deny them. |
| `readOnlyHint` | `false` on all three tools (also `destructiveHint: true`). The gateway cannot trust the server's annotations and needs its own allowlist. |

## Probes

| # | Result | Decision | Impact on later tasks |
|---|---|---|---|
| P1 | Pass. The stub logged `tools/call`, so `NO_PROXY=dat-mcp` bypasses the egress proxy. `Authorization: Bearer k-spike-<hex>` arrived, so `${DAT_MCP_KEY}` in `headers` expands from the container env (key not in argv). No `Mcp-Session-Id` anywhere; stateless JSON works end to end (`initialize`, `notifications/initialized`, `tools/list`, `tools/call`). Request sequence: `POST server/discover` (header `mcp-method: server/discover`, `mcp-protocol-version: 2026-07-28`), then `initialize`, `notifications/initialized`, `GET /stub` (`Accept: text/event-stream`), `tools/list`, `tools/call`. The stub answered `server/discover` with an empty result and the CLI fell back to `initialize`. | Keep the plan: `NO_PROXY`, header expansion of `${DAT_MCP_KEY}`, stateless. No fallback needed. | Task 6/10: the gateway must tolerate an unknown method `server/discover` (JSON-RPC error or empty result, not a 5xx) and answer `GET` on the MCP path with 405 so the CLI does not wait on an SSE stream. The CLI uses protocol `2025-11-25` after fallback. |
| P2 | Header var `${ANTHROPIC_API_KEY}` expanded to empty: logged `Authorization: Bearer` with no token. | Never use credential-looking names for the key variable. `DAT_MCP_KEY` is fine. | Task 10: keep `DAT_MCP_KEY` as the variable name. |
| P3 | 401 on every POST: `init` shows the server `status: failed` (not `needs-auth`). The stub logged only `server/discover` and `initialize` POSTs. No `GET /.well-known/*` and no OAuth flow. The run continued with no MCP tools and ended normally. | A 401 is just a failed server. | Task 6: the 401 may be used for bad or unknown keys; no special OAuth handling. |
| P4 | 500 on every POST: `status: failed`; the CLI retried `server/discover` + `initialize` three times; the run continued and ended normally. | Gateway errors degrade to "no MCP tools", not a failed run. | Task 10: no extra handling for gateway failures. |
| P5 | No stub (gateway down): `status: failed`; the run continued and ended `end_turn`. | Same as P4. | Task 10: a gateway outage does not break agent runs. |
| P6 | A 2,000,000 character `tools/call` result is not shown to the model. The tool result becomes `Error: result (2,000,000 characters across 1 line) exceeds maximum allowed tokens. Output has been saved to /tmp/.claude/projects/-work/<id>/tool-results/mcp-stub-echo-<ts>.txt` plus instructions to read the file in chunks. The run continues. | The CLI itself saves oversized output to a file and so does not choke on large results. Keep the gateway's default 64 KiB output cap (spec §5.3). | Task 6: keep the 64 KiB default. Task 10: the file lands in the container's `/tmp`, which is tmpfs and disposable. |
| P7 | `tools/list` returning `[]`: `status: connected`, `tools: []`, run continues with no `mcp__` tools. | Empty list is safe. | Task 6: a role with no allowed tools may return an empty list. |
| P8 | `--disallowedTools mcp__stub__echo` under `bypassPermissions`: the tool is removed from the init `tools` list (`[]`) and the model never calls it (no `tools/call`). | Deny rules are honoured even under `bypassPermissions`. Informational: defence in depth, not a replacement for the gateway allowlist. | Task 10 may add `--disallowedTools` for the tools a role may not use. |
| P9 | A `tools/call` that sleeps 90 s: the CLI gives up after about 60 s (`The operation timed out.`, `is_error: true`); the model retried once and timed out again (total run 127 s). | Gateway upstream timeout must be below 60 s, e.g. 30 s, so the agent gets a gateway error instead of a CLI timeout. | Task 6: set the upstream request timeout to 30 s. |
| P10 | A container created on `dat-mcp-out` with `-p 127.0.0.1:8781:8781`, then `network connect dat-agents`: the host reaches `127.0.0.1:8781` (200). Also reachable from a `dat-agents` container as `mcp-p10:8781` (200), because the process listens on all interfaces. | Publish works. A two-network container exposes whatever it listens on to both networks. | Task 7/10: the OAuth start/finish listener must not share a listening socket with the agent-facing one. Bind the host-only listener to a separate port or interface (and not on `dat-agents`). |
| P11 | Bind-mounted directory read-only into a container; renaming a new file into the dir (`mv tmp f`) is visible immediately, both for a replaced file and a new file. | Atomic write-then-rename of per-key files works. | Task 8/10: the proxy-allow file and key-file writers can use temp file + rename. |
| P12 | `rmcp@3.8.0` exists (features `server`, `server-side-http`, `auth`, and more). Per the planning notes: stateless JSON responses, `http::request::Parts` in `RequestContext.extensions`, and the `auth` feature with `CredentialStore`. Fields `legacy_session_mode`/`json_response` were not re-checked in this run. | As planned. | None. |
| P13 (Task 9): real CLI ↔ real gateway | Pass (`scripts/mcp-gateway-probe.sh`, image `dat/mcp`, Loki fixture). Init: `mcp_servers: [{"name":"loki","status":"connected"}]`, `tools: ["mcp__loki__loki_query"]`. The CLI did not mark the server failed, so it still falls back to `initialize` after rmcp's 404/-32601 (or 400) for `server/discover`. The model called `mcp__loki__loki_query` with `limit: 5000`; the gateway clamped it (audit note `limit 5000→500`) and the call returned data (`status: ok`, 32 bytes) and the run ended `end_turn`. Audit line: `{"args":{"limit":500,"query":"{app=\"checkout\"} |= \"error\""},"bytes":32,"job":"probe","ms":70,"notes":["limit 5000→500"],"role":"probe","server":"loki","status":"ok","tool":"loki_query","via":"agent"}`. The gateway log only has the startup line. | No gateway change needed for `server/discover`. | First run exposed an image bug: `rust:1` builds against glibc 2.38+ (trixie) and the `bookworm-slim` runtime has 2.36 (`GLIBC_2.38 not found`, server `failed`); the Dockerfile now builds from `rust:1-bookworm`. |

## Notes

- The CLI request on the MCP URL path: `POST` for JSON-RPC and `GET` (SSE) for server push. The stub
  answered the SSE `GET` with 404 and the CLI continued, so a 405 from the gateway is expected to be fine too.
- Metric queries fail: `loki_query` with `sum by (app) (count_over_time(...))` returns `query execution failed: json: cannot unmarshal number into Go struct field LokiEntry.data.result.values of type string`. loki-mcp v0.6.0 only parses log streams, so prefetch snapshots are capped raw-line samples, not rates.
- Seeded fixture: the 7-day baseline starts at `now - 7d + 1h` because Loki rejects samples older than 7 days.
- Fixture images: `grafana/loki:3.5.0`, `caddy:2.10-alpine`, `curlimages/curl:8.11.1`, `python:3.13-slim`.
