#!/bin/bash
# 统一构建流水线——新前端壳构建 + 部署 + （可选）Tauri 重打包
# 用法: scripts/build_ui.sh [--tauri] # --tauri 连带重打包桌面 App（需签名环境变量）
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/desktop/ui"

echo "── ① UI 构建（TS 严格检查 + Vite）──"
npm run build

echo "── ② 编译内核（嵌入 UI，旧数据快照不覆盖程序资源）──"
# 同步构建三件套，确保应用自检可以从包内恢复缺失的工具。
cargo build --manifest-path "$ROOT/desktop/Cargo.toml" --release --bin st-kernel --bin st-cli --bin st-mcp
cp "$ROOT/desktop/target/release/st-kernel" "$ROOT/desktop/src-tauri/binaries/st-kernel-aarch64-apple-darwin"
cp "$ROOT/desktop/target/release/st-cli" "$ROOT/desktop/src-tauri/binaries/st-cli-aarch64-apple-darwin"
cp "$ROOT/desktop/target/release/st-mcp" "$ROOT/desktop/src-tauri/binaries/st-mcp-aarch64-apple-darwin"

if [[ "${1:-}" == "--tauri" ]]; then
  echo "── ③ Tauri 重打包（含签名 + updater 工件）──"
  cd "$ROOT/desktop/src-tauri"
  TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/shutong-updater.key)" \
    TAURI_SIGNING_PRIVATE_KEY_PASSWORD="" \
    PATH="$HOME/.cargo/bin:$PATH" ~/.cargo/bin/cargo-tauri build
  echo "⚠ 发布桌面更新请再跑 scripts/publish_updater.sh（先过防泄漏门禁）"
fi

echo "✓ 完成。安装新版 App；开发常驻服务需重启后加载新内核。"
