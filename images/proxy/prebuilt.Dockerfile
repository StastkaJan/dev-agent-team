# Proxy image from a prebuilt dat-proxy, for deb/rpm installs (no Rust sources):
#   docker build -f images/proxy/prebuilt.Dockerfile -t dat/proxy images/proxy
# The copied dat-proxy must be static or built against glibc <= 2.36 (the runtime is bookworm-slim):
# releases ship static ones, `scripts/build-static.sh` builds them in a checkout. `dat worker setup`
# refuses a newer glibc (setup.rs PREBUILT_GLIBC; change it with this FROM).
FROM debian:bookworm-slim
COPY --chmod=755 dat-proxy /usr/local/bin/dat-proxy
USER 65534:65534
EXPOSE 3128 3129
ENTRYPOINT ["dat-proxy"]
