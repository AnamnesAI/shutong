# Shutong Desktop & Core (`st-kernel` / `st-cli` / `st-mcp`)

本目录保留 React Web UI（`desktop/ui`）以及 Tauri 桌面/移动端壳（`desktop/src-tauri`）。Rust 核心服务、CLI、MCP 与共享库已迁至仓库根目录的 Cargo Workspace（`Cargo.toml`、`apps/*`、`crates/*`）。

## 目录结构

```text
desktop/
├── ui/              # React + TypeScript + Vite Web UI（构建产物由 apps/kernel/build.rs 嵌入 st-kernel，服务于 /ui/）
└── src-tauri/       # Tauri 2 桌面（macOS / Windows）与 Android 客户端工程（独立 Cargo.lock 与 [workspace]）
```

## 本地构建与开发

1. **先构建前端资源**（`apps/kernel/build.rs` 会将 `desktop/ui/dist/` 嵌入 `st-kernel`；`st-cli` / `st-mcp` 无需前端产物即可独立构建）：

```bash
cd desktop/ui
npm ci
npm run build
```

2. **构建与测试核心二进制**（在仓库根目录执行）：

```bash
cargo build --locked --release -p shutong-kernel --bin st-kernel -p shutong-cli --bin st-cli -p shutong-mcp --bin st-mcp
cargo test --locked --workspace --no-fail-fast
```

3. **桌面壳与测试**：

```bash
cd desktop/src-tauri
TAURI_CONFIG='{"bundle":{"externalBin":[]}}' cargo test --lib
```

## 运行入口

- **内核服务**：`st-kernel serve` 默认监听 `127.0.0.1:8431`（可通过 `ST_KERNEL_PORT` / `ST_KERNEL_BIND` 覆盖），同时提供 Web UI（`/ui/`）、HTTP API 与 Streamable HTTP MCP（`/mcp`）。
- **单实例保护**：桌面端与常驻进程共享同一监听端口；启动前会探测端口存活状态，避免重复加载本地 GGUF 模型占用双倍内存。

## 全新安装与数据目录

- DMG 约 14MB，不内嵌 GGUF 模型。
- 首次启动自动创建 `~/Library/Application Support/com.shutong.desktop/` 及空的 `kernel.db`、`memory.db`、`queue.db`、`usage.db`。
- 没有模型时首页显示“下载模型”；用户点击后显示进度，失败可重试并回退镜像，下载完成通过 SHA-256 校验后原子落盘到 `models/`。
- 若检测到旧仓库布局，首次启动仅迁移目标目录中缺失的数据库、配置、Wiki、简报和已有模型，绝不覆盖已有桌面数据。
- 覆盖安装或删除 `.app` 不清理 Application Support；整机迁移仍需导出或系统备份。

## 自动更新（自建更新源，可选）

桌面端默认不内置预设更新域名，避免开源分发时请求第三方私人服务器。如需启用自建更新源：

- 运行时设置 `ST_UPDATE_ENDPOINT=https://your-domain.example.com/updater/latest.json`（`ST_NO_UPDATE=1` 显式关闭）。
- 自建发布签名流程：
  1. 同步版本号：根 `Cargo.toml`（`[workspace.package]`）与 `desktop/src-tauri/tauri.conf.json`（`server_version` 与 `serverInfo.version` 自动继承 `version.workspace`）
  2. 带签名构建：设置 `TAURI_SIGNING_PRIVATE_KEY` 后执行 `cargo-tauri build`
  3. 上传 `latest.json` 与安装包至自建 HTTPS 静态通道（配置 `ST_UPDATER_BASE` 后运行 `scripts/publish_updater.sh`）
- 客户端内置 minisign 验签，更新清单本身无需隐私鉴权 token。
