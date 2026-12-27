# The release workflow supplies the verified Linux archive as a named
# "builder" context. Local builds compile the binary in this stage instead.
FROM rust:1.94.0-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY config/default.toml ./config/default.toml
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --locked --release --no-default-features --bin lazydb \
    && cp target/release/lazydb /usr/local/bin/lazydb

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/yelog/lazydb" \
      org.opencontainers.image.description="Read-only LazyDB MCP server over Streamable HTTP" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /usr/local/bin/lazydb /usr/local/bin/lazydb
WORKDIR /work
USER 65532:65532
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD ["curl", "--fail", "--silent", "http://127.0.0.1:8080/healthz"]
ENTRYPOINT ["lazydb", "mcp", "serve", "--transport", "http"]
CMD ["--listen", "0.0.0.0:8080"]
