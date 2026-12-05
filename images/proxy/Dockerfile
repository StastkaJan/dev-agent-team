# Build from repo root: docker build -f images/proxy/Dockerfile -t dat/proxy .
# bookworm, like the runtime: a newer build glibc makes a binary that won't start there.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p dat-proxy

FROM debian:bookworm-slim
COPY --from=build /src/target/release/dat-proxy /usr/local/bin/dat-proxy
USER 65534:65534
EXPOSE 3128 3129
ENTRYPOINT ["dat-proxy"]
