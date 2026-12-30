# MCP gateway manual acceptance (spec §11)

Run from the checkout whose `dat serve` / dat-proxy is live.

## Setup and local e2e

1. Build the image: `docker build -f images/mcp/Dockerfile -t dat/mcp .`
2. `dat doctor`: rows `Image dat/mcp` and `MCP config` are OK.
3. `scripts/mcp-e2e.sh` (full mode): brings up the Loki fixture, runs
   `dat run log_checker --input '{}'` against it and asserts the result and audit file.
   (Re-seed with `scripts/loki-fixture.sh seed` if the fixture data is old.)

## OAuth server (aym, `https://aym.example.com/api/mcp`)

4. Add `aym` to `config/local/<profile>/mcp.yaml` with `auth: {oauth: {scopes: [...]}}` and one read tool.
5. `dat mcp login aym`: origins listed and confirmed, browser login, prints `aym: logged in`.
6. `dat mcp status`: `aym ok`.
7. `dat run <role-with-mcp:[aym:<tool>]> --input '{}' --model haiku`: one granted call in `data/mcp/audit/<job>.jsonl`.
8. Wait for access-token expiry, run again: call succeeds; `data/mcp/oauth/aym.json` has a new token.
9. Revoke the grant on the aym side; run again: job fails before start; `dat mcp status` shows
   `needs_login`; one inbox item "Re-authorize aym".
10. `dat mcp login aym` again: the inbox item closes on the next job or serve tick.
