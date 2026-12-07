# agent-base plus the uat role's browser: Playwright MCP (browser.mjs) with Chromium. Standalone
# (not FROM dat/agent-base) so a worker builds it in any order and its digest covers everything.
# The agent drives the browser only through the MCP; browser.mjs holds the safety rules (ADR 0030).
FROM node:24-bookworm-slim
ENV PLAYWRIGHT_BROWSERS_PATH=/ms-playwright
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates ripgrep procps \
    && npm install -g @anthropic-ai/claude-code @openai/codex \
    && mkdir -p /opt/dat-uat && cd /opt/dat-uat && npm init -y >/dev/null \
    && npm install @playwright/mcp@0.0.86 @modelcontextprotocol/sdk@1.32.2 \
    && npx playwright install --with-deps chromium-headless-shell \
    && npm cache clean --force && rm -rf /var/lib/apt/lists/*
COPY browser.mjs browser.test.mjs /opt/dat-uat/
USER node
WORKDIR /work
ENTRYPOINT ["claude"]
