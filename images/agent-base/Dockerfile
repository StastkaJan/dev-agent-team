FROM node:24-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates ripgrep procps \
    && rm -rf /var/lib/apt/lists/* \
    && npm install -g @anthropic-ai/claude-code @openai/codex \
    && npm cache clean --force
COPY --chmod=755 dat-box /usr/local/bin/dat-box
USER node
WORKDIR /work
ENTRYPOINT ["claude"]
