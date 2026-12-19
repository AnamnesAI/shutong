#!/bin/bash
# 统一构建流水线——新前端壳构建 + 部署 + （可选）Tauri 重打包
# 用法: scripts/build_ui.sh [--tauri] # --tauri 连带重打包桌面 App（需签名环境变量）
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CALL_PWD="$(pwd)"

# Normalize CARGO_TARGET_DIR relative to caller cwd before changing directories.
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  case "$CARGO_TARGET_DIR" in
    /*) ;;
    *) CARGO_TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
  esac
  export CARGO_TARGET_DIR
fi

HOST_DEFAULT_TRIPLE="$(rustc -vV | awk '/^host:/{print $2}')"
TARGET_TRIPLE="${ST_TARGET_TRIPLE:-$HOST_DEFAULT_TRIPLE}"
if [[ -z "$TARGET_TRIPLE" ]]; then
  echo "⛔ 无法确定目标三元组（rustc -vV host 为空，可通过 ST_TARGET_TRIPLE 显式指定）" >&2
  exit 1
fi

echo "── ① UI 构建（TS 严格检查 + Vite）──"
(cd "$ROOT/desktop/ui" && npm run build)

echo "── ② 编译内核与三件套（目标：${TARGET_TRIPLE}，--locked）──"
cd "$ROOT"
META_TARGET_DIR="$(cargo metadata --manifest-path "$ROOT/Cargo.toml" --locked --no-deps --format-version 1 \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
if [[ -z "$META_TARGET_DIR" ]]; then
  echo "⛔ cargo metadata 未返回 target_directory" >&2
  exit 1
fi

BUILD_ARGS=(--manifest-path "$ROOT/Cargo.toml" --locked --release
  -p shutong-kernel --bin st-kernel
  -p shutong-cli --bin st-cli
  -p shutong-mcp --bin st-mcp)
if [[ "$TARGET_TRIPLE" != "$HOST_DEFAULT_TRIPLE" ]]; then
  BUILD_ARGS+=(--target "$TARGET_TRIPLE")
  BIN_SRC="$META_TARGET_DIR/$TARGET_TRIPLE/release"
else
  BIN_SRC="$META_TARGET_DIR/release"
fi
cargo build "${BUILD_ARGS[@]}"

BIN_DST="$ROOT/desktop/src-tauri/binaries"
mkdir -p "$BIN_DST"

verify_arch() {
  local bin_path="$1" triple="$2" info=""
  if [[ "$(uname -s)" != "Darwin" ]] || ! command -v file >/dev/null 2>&1; then
    return 0
  fi
  info="$(file -b "$bin_path")"
  case "$triple" in
    aarch64-*|arm64-*)
      [[ "$info" == *"arm64"* ]] || {
        echo "⛔ 架构不匹配：$bin_path 实际为 [$info]，期望 arm64 ($triple)" >&2
        exit 1
      }
      ;;
    x86_64-*)
      [[ "$info" == *"x86_64"* ]] || {
        echo "⛔ 架构不匹配：$bin_path 实际为 [$info]，期望 x86_64 ($triple)" >&2
        exit 1
      }
      ;;
  esac
}

for b in st-kernel st-cli st-mcp; do
  src="$BIN_SRC/$b"
  dst="$BIN_DST/$b-$TARGET_TRIPLE"
  tmp="$dst.new"
  if [[ ! -s "$src" || ! -x "$src" ]]; then
    echo "⛔ 构建产物缺失、为空或不可执行：$src" >&2
    exit 1
  fi
  verify_arch "$src" "$TARGET_TRIPLE"
  cp "$src" "$tmp"
  chmod +x "$tmp"
  mv -f "$tmp" "$dst"
  if [[ ! -s "$dst" || ! -x "$dst" ]]; then
    echo "⛔ sidecar 落位校验失败：$dst" >&2
    exit 1
  fi
  echo "  ✓ sidecar: $dst"
done

if [[ "${1:-}" == "--tauri" ]]; then
  echo "── ③ Tauri 重打包（含签名 + updater 工件）──"
  cd "$ROOT/desktop/src-tauri"
  TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/shutong-updater.key)" \
    TAURI_SIGNING_PRIVATE_KEY_PASSWORD="" \
    PATH="$HOME/.cargo/bin:$PATH" ~/.cargo/bin/cargo-tauri build
  echo "⚠ 发布桌面更新请再跑 scripts/publish_updater.sh（先过防泄漏门禁）"
fi

echo "✓ 完成。安装新版 App；开发常驻服务需重启后加载新内核。"
