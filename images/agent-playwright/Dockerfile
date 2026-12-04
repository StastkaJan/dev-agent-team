# agent-base plus Playwright with Chromium, for the uat agent. Standalone (not FROM
# dat/agent-base) so a worker builds it in any order and its digest covers everything.
FROM node:24-bookworm-slim
ENV PLAYWRIGHT_BROWSERS_PATH=/ms-playwright NODE_PATH=/usr/local/lib/node_modules
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates ripgrep procps \
    && npm install -g @anthropic-ai/claude-code @openai/codex playwright \
    && playwright install --with-deps chromium \
    && npm cache clean --force && rm -rf /var/lib/apt/lists/*
USER node
WORKDIR /work
ENTRYPOINT ["claude"]
