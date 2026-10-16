# Build from repo root: docker build -f images/proxy/Dockerfile -t dat/proxy .
FROM rust:1 AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p dat-proxy

FROM debian:bookworm-slim
COPY --from=build /src/target/release/dat-proxy /usr/local/bin/dat-proxy
USER 65534:65534
EXPOSE 3128
ENTRYPOINT ["dat-proxy"]
