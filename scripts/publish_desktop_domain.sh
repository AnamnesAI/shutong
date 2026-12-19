#!/bin/bash
# 仅发布桌面更新到自托管 HTTPS /updater/ 通道。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ART="$ROOT/desktop/src-tauri/target/release/bundle/macos"
TGZ="$ART/Shutong.app.tar.gz"
SIG_FILE="$TGZ.sig"
VERSION="$(python3 -c "import json; print(json.load(open('$ROOT/desktop/src-tauri/tauri.conf.json'))['version'])")"
DEST="Shutong_${VERSION}_aarch64.app.tar.gz"
UPD_DIR="${ST_DATA_UPD:-$( [ -d "$HOME/.shutong" ] && echo "$HOME/.shutong/updater" || echo "$ROOT/data/updater" )}"
DOMAIN_BASE="${ST_UPDATER_BASE:?请设置 ST_UPDATER_BASE，例如 https://shutong.example.com/updater}"

[ -f "$TGZ" ] || { echo "缺 $TGZ" >&2; exit 1; }
[ -f "$SIG_FILE" ] || { echo "缺 $SIG_FILE" >&2; exit 1; }

# 防泄漏门禁（与 release_check.sh 第二步/publish_updater.sh
# 第三层同款口径）：bundle 双二进制里不得出现密钥形态（含分段式 sk-ant-api03-…）或构建机
# 用户名。二进制不全时跳过扫描并提示（TGZ/SIG 缺失由上方守卫拦，此处防目录形态异常）。
BIN_APP="$ART/Shutong.app/Contents/MacOS/app"
BIN_KR="$ART/Shutong.app/Contents/MacOS/st-kernel"
BIN_CLI="$ART/Shutong.app/Contents/MacOS/st-cli"
BIN_MCP="$ART/Shutong.app/Contents/MacOS/st-mcp"
if [ -f "$BIN_APP" ] && [ -f "$BIN_KR" ] && [ -f "$BIN_CLI" ] && [ -f "$BIN_MCP" ]; then
    LEAK=$(strings -a "$BIN_APP" "$BIN_KR" "$BIN_CLI" "$BIN_MCP" 2>/dev/null \
      | grep -oE "sk-[A-Za-z0-9-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[A-Z0-9]{12,}|${USER:-unknown_user_never_matches}" \
  | grep -cE '[0-9]|ghp_|AKIA|'"${USER:-unknown_user_never_matches}" || true)
    [ "${LEAK:-0}" -eq 0 ] || { echo "⛔ 泄漏扫描命中 ${LEAK} 处（密钥形态或用户名 ${USER:-}），禁止发布" >&2; exit 1; }
else
    echo "⚠ 泄漏门跳过：bundle 四二进制不全（$BIN_APP / ${BIN_KR} / ${BIN_CLI} / ${BIN_MCP}）"
fi
mkdir -p "$UPD_DIR"
cp "$TGZ" "$UPD_DIR/$DEST"
cp "$SIG_FILE" "$UPD_DIR/$DEST.sig"
python3 - "$VERSION" "$DOMAIN_BASE/$DEST" "$SIG_FILE" "$UPD_DIR/latest.json" <<'PY'
import datetime, json, sys
version, url, sig_file, output = sys.argv[1:]
with open(output, "w") as f:
    json.dump({
        "version": version,
        "notes": f"Shutong Desktop {version}",
        "pub_date": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "platforms": {"darwin-aarch64": {"signature": open(sig_file).read(), "url": url}},
    }, f, ensure_ascii=False, indent=2)
    f.write("\n")
PY
echo "已发布桌面 v$VERSION → $DOMAIN_BASE/latest.json（未操作 Git）"
