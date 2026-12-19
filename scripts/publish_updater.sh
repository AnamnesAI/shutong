#!/bin/bash
# 桌面端更新与薄客户端打包发布：发布到本地 /updater/ 静态目录（配合自托管反向代理分发）。
# 前置：desktop/src-tauri/ 下已带签名构建 ——
# TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/shutong-updater.key)" \
# TAURI_SIGNING_PRIVATE_KEY_PASSWORD="" ~/.cargo/bin/cargo-tauri build
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ART="$ROOT/desktop/src-tauri/target/release/bundle/macos"
TGZ="$ART/Shutong.app.tar.gz"
SIG_FILE="$ART/Shutong.app.tar.gz.sig"
DOMAIN_BASE="${ST_UPDATER_BASE:?请设置 ST_UPDATER_BASE，例如 https://shutong.example.com/updater}"

[ -f "$TGZ" ] || { echo "缺 ${TGZ}（先 cargo-tauri build）"; exit 1; }
[ -f "$SIG_FILE" ] || { echo "缺 ${SIG_FILE}"; exit 1; }

# 防泄漏门禁：bundle 与薄客户端二进制里不得出现密钥形态或构建机用户名。
leak_count() {
  strings -a "$@" 2>/dev/null \
    | grep -oE "sk-[A-Za-z0-9-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[A-Z0-9]{12,}|${USER:-unknown_user_never_matches}" \
    | grep -cE '[0-9]|ghp_|AKIA|'"${USER:-unknown_user_never_matches}" || true
}
LEAK=$(leak_count "$ART/Shutong.app/Contents/MacOS/app" \
                  "$ART/Shutong.app/Contents/MacOS/st-kernel" \
                  "$ART/Shutong.app/Contents/MacOS/st-cli" \
                  "$ART/Shutong.app/Contents/MacOS/st-mcp")
[ "${LEAK:-0}" -eq 0 ] || { echo "⛔ 泄漏扫描命中 ${LEAK} 处（密钥形态或用户名 ${USER:-}），禁止发布"; exit 1; }

VERSION="$(python3 -c "import json;print(json.load(open('$ROOT/desktop/src-tauri/tauri.conf.json'))['version'])")"
DEST_TGZ="Shutong_${VERSION}_aarch64.app.tar.gz"
PUB_DATE="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
UPD_DIR="${ST_DATA_UPD:-$( [ -d "$HOME/.shutong" ] && echo "$HOME/.shutong/updater" || echo "$ROOT/data/updater" )}"
mkdir -p "$UPD_DIR"

# 只留当前版本工件
find "$UPD_DIR" \( -name '*.tar.gz' -o -name '*.sig' \) | grep -v "_$VERSION" | grep -v '^shutong-cli-' | xargs -r rm -f 2>/dev/null || true

# 构建并打包薄客户端 CLI/MCP
CALL_PWD="$(pwd)"
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  case "$CARGO_TARGET_DIR" in
    /*) TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  TARGET_DIR="$ROOT/target"
fi
export CARGO_TARGET_DIR="$TARGET_DIR"
if (cd "$ROOT" && cargo build --locked --release -p shutong-cli --bin st-cli -p shutong-mcp --bin st-mcp >/dev/null 2>&1); then
  if [ ! -f "$TARGET_DIR/release/st-cli" ] || [ ! -f "$TARGET_DIR/release/st-mcp" ]; then
    echo "⛔ 薄客户端二进制不全（st-cli / st-mcp 缺失）——中止"; exit 1
  fi
  LEAK_CLI=$(leak_count "$TARGET_DIR/release/st-cli" "$TARGET_DIR/release/st-mcp")
  if [ "${LEAK_CLI:-0}" -ne 0 ]; then
    echo "⛔ 薄客户端泄漏扫描命中 ${LEAK_CLI} 处（密钥形态或用户名 ${USER:-}）——中止"; exit 1
  fi
  CLI_TMP=$(mktemp -d)
  cp "$TARGET_DIR/release/st-cli" "$TARGET_DIR/release/st-mcp" "$CLI_TMP/" \
    && cp "$ROOT/scripts/cli-setup.sh" "$CLI_TMP/setup.sh" \
    && tar czf "$UPD_DIR/shutong-cli-macos-arm64.tar.gz" -C "$CLI_TMP" st-cli st-mcp setup.sh \
    && echo "已发布薄客户端包 → $UPD_DIR/shutong-cli-macos-arm64.tar.gz（/updater/ 通道）"
  rm -rf "$CLI_TMP"
else
  echo "⚠️ 薄客户端包构建失败（cargo build st-cli/st-mcp）——/updater/ 通道该文件可能缺位"
fi

cp "$TGZ" "$UPD_DIR/$DEST_TGZ"
cp "$SIG_FILE" "$UPD_DIR/$DEST_TGZ.sig"
python3 - "$VERSION" "$DOMAIN_BASE/$DEST_TGZ" "$PUB_DATE" "$SIG_FILE" > "$UPD_DIR/latest.json" <<'PY'
import json, sys
ver, url, pub, sig_file = sys.argv[1:5]
print(json.dumps({
    "version": ver,
    "notes": f"Shutong Desktop {ver}",
    "pub_date": pub,
    "platforms": {"darwin-aarch64": {"signature": open(sig_file).read(), "url": url}},
}, ensure_ascii=False, indent=1))
PY
echo "已发布 v$VERSION → $DOMAIN_BASE/latest.json"
