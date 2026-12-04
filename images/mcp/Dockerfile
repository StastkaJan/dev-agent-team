# Build from repo root: docker build -f images/mcp/Dockerfile -t dat/mcp .
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p dat-mcp

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/dat-mcp /usr/local/bin/dat-mcp
EXPOSE 8080 8781
ENTRYPOINT ["dat-mcp"]
