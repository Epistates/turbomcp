FROM rust:1.100.1-trixie AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
COPY demo/ demo/
COPY README.md LICENSE ./
RUN cargo build --locked --release -p turbomcp-demo

# The workspace's runnable reference server speaks MCP over stdio.
FROM debian:trixie-slim
COPY --from=builder /app/target/release/turbomcp-demo /usr/local/bin/turbomcp-server
USER 65532:65532
ENV RUST_LOG=info
ENTRYPOINT ["/usr/local/bin/turbomcp-server"]
