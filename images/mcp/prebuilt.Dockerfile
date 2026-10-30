# Gateway image from a prebuilt dat-mcp, for deb/rpm installs (no Rust sources):
#   docker build -f images/mcp/prebuilt.Dockerfile -t dat/mcp images/mcp
# The copied dat-mcp must be built against glibc <= 2.36 (e.g. in a rust:1-bookworm container):
# the runtime is bookworm-slim, and a binary built on a newer host glibc will not start.
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --chmod=755 dat-mcp /usr/local/bin/dat-mcp
EXPOSE 8080 8781
ENTRYPOINT ["dat-mcp"]
