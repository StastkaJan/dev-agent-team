# Proxy image from a prebuilt dat-proxy, for deb/rpm installs (no Rust sources):
#   docker build -f images/proxy/prebuilt.Dockerfile -t dat/proxy images/proxy
FROM debian:bookworm-slim
COPY --chmod=755 dat-proxy /usr/local/bin/dat-proxy
USER 65534:65534
EXPOSE 3128
ENTRYPOINT ["dat-proxy"]
