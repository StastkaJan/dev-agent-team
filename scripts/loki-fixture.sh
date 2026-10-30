#!/usr/bin/env bash
# Local Loki + Loki MCP fixture (spec §11). Usage: scripts/loki-fixture.sh up|seed|down
set -euo pipefail
cd "$(dirname "$0")/../tests/fixtures/loki"
case "${1:-}" in
  up)
    docker network inspect dat-mcp-out >/dev/null 2>&1 || docker network create dat-mcp-out >/dev/null
    docker compose up -d --build --wait ;;
  seed)
    docker run --rm --network dat-loki-fixture_fixture -v "$PWD/seed.py:/seed.py:ro" python:3.13-slim python /seed.py ;;
  down) docker compose down -v ;;
  *) echo "usage: $0 up|seed|down" >&2; exit 2 ;;
esac
