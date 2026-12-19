# Stage 1: Build Web UI static bundle
FROM node:22-slim AS ui-builder
WORKDIR /src/desktop/ui
COPY desktop/ui/package.json desktop/ui/package-lock.json ./
RUN npm ci
COPY desktop/ui/ ./
RUN npm run build

# Stage 2: Build Rust kernel, CLI, and MCP binaries
FROM rust:1.86-bookworm AS rust-builder
RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake g++ clang libclang-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src/desktop
COPY desktop/ ./
COPY docs/evals/sample-evalset.jsonl /src/docs/evals/sample-evalset.jsonl
COPY --from=ui-builder /src/desktop/ui/dist ./ui/dist
RUN cargo build --release --bin st-kernel --bin st-cli --bin st-mcp

# Stage 3: Minimal runtime image
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates libstdc++6 curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=rust-builder /src/desktop/target/release/st-kernel /usr/local/bin/st-kernel
COPY --from=rust-builder /src/desktop/target/release/st-cli /usr/local/bin/st-cli
COPY --from=rust-builder /src/desktop/target/release/st-mcp /usr/local/bin/st-mcp

WORKDIR /app
COPY corpus/README.md ./corpus/README.md
RUN mkdir -p /app/data /app/corpus/inbox

ENV ST_HOME=/app/data \
    ST_KERNEL_BIND=0.0.0.0 \
    ST_KERNEL_PORT=8431
EXPOSE 8431

CMD ["st-kernel", "serve"]
