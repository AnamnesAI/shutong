# Stage 1: Build Web UI static bundle
FROM node:22-slim AS ui-builder
WORKDIR /src/desktop/ui
COPY desktop/ui/package.json desktop/ui/package-lock.json ./
RUN npm ci
COPY desktop/ui/ ./
COPY desktop/src-tauri/tauri.conf.json /src/desktop/src-tauri/tauri.conf.json
RUN npm run build

# Stage 2: Build Rust kernel, CLI, and MCP binaries
FROM rust:1.93-bookworm AS rust-builder
RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake g++ clang libclang-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY .cargo/ ./.cargo/
COPY apps/ ./apps/
COPY crates/ ./crates/
COPY desktop/src-tauri/frontend/ ./desktop/src-tauri/frontend/
COPY docs/evals/sample-evalset.jsonl /src/docs/evals/sample-evalset.jsonl
COPY --from=ui-builder /src/desktop/ui/dist /src/desktop/ui/dist
RUN cargo build --locked --release \
    -p shutong-kernel --bin st-kernel \
    -p shutong-cli --bin st-cli \
    -p shutong-mcp --bin st-mcp

# Stage 3: Minimal runtime image
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates libstdc++6 libgomp1 curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=rust-builder /src/target/release/st-kernel /usr/local/bin/st-kernel
COPY --from=rust-builder /src/target/release/st-cli /usr/local/bin/st-cli
COPY --from=rust-builder /src/target/release/st-mcp /usr/local/bin/st-mcp

WORKDIR /app
COPY corpus/README.md ./corpus/README.md
RUN mkdir -p /app/data /app/corpus/inbox

ENV ST_HOME=/app/data \
    ST_KERNEL_BIND=0.0.0.0 \
    ST_KERNEL_PORT=8431
EXPOSE 8431

CMD ["st-kernel", "serve"]
