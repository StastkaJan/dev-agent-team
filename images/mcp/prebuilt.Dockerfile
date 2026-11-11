# Gateway image from a prebuilt dat-mcp, for deb/rpm installs (no Rust sources):
#   docker build -f images/mcp/prebuilt.Dockerfile -t dat/mcp images/mcp
# The copied dat-mcp must be static or built against glibc <= 2.36 (the runtime is bookworm-slim):
# releases ship static ones, `scripts/build-static.sh` builds them in a checkout. `dat worker setup`
# refuses a newer glibc (setup.rs PREBUILT_GLIBC; change it with this FROM).
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --chmod=755 dat-mcp /usr/local/bin/dat-mcp
EXPOSE 8080 8781
ENTRYPOINT ["dat-mcp"]
