#!/bin/bash
# 发布 Android 侧载更新到现有 /updater/ HTTPS 通道；不提交、不推送源码。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$(python3 -c "import json; print(json.load(open('$ROOT/desktop/src-tauri/tauri.conf.json'))['version'])")"
SOURCE="$ROOT/dist/android/shutong-android-v${VERSION}-arm64-debug.apk"
UPD_DIR="${ST_DATA_UPD:-$( [ -d "$HOME/.shutong" ] && echo "$HOME/.shutong/updater" || echo "$ROOT/data/updater" )}"
NAME="shutong-android_${VERSION}_arm64.apk"
URL="${ST_UPDATER_BASE:?请设置 ST_UPDATER_BASE，例如 https://shutong.example.com/updater}/$NAME"

# 防泄漏门禁（与 release_check.sh 第二步/publish_updater.sh
# 第三层同款口径）：APK 工件里不得出现密钥形态（含分段式 sk-ant-api03-…）或构建机用户名；
# 工件不存在时跳过并提示（随后存在性守卫将拦截发布）。
if [ -f "$SOURCE" ]; then
    LEAK=$(strings -a "$SOURCE" 2>/dev/null \
      | grep -oE "sk-[A-Za-z0-9-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[A-Z0-9]{12,}|${USER:-unknown_user_never_matches}" \
  | grep -cE '[0-9]|ghp_|AKIA|'"${USER:-unknown_user_never_matches}" || true)
    [ "${LEAK:-0}" -eq 0 ] || { echo "⛔ 泄漏扫描命中 ${LEAK} 处（密钥形态或用户名 ${USER:-}），禁止发布" >&2; exit 1; }
else
    echo "⚠ 泄漏门跳过：工件不存在（${SOURCE}）"
fi
[ -f "$SOURCE" ] || { echo "缺 ${SOURCE}（先运行 scripts/build_android.sh）" >&2; exit 1; }
mkdir -p "$UPD_DIR"
cp "$SOURCE" "$UPD_DIR/$NAME"
SHA256="$(shasum -a 256 "$SOURCE" | awk '{print $1}')"
python3 - "$VERSION" "$URL" "$SHA256" "$UPD_DIR/android-latest.json" <<'PY'
import json, sys
version, url, sha256, output = sys.argv[1:]
with open(output, "w") as f:
    json.dump({
        "version": version,
        "url": url,
        "sha256": sha256,
        "notes": f"书童 Android {version}：支持在 App 页面检查并点击下载更新。",
    }, f, ensure_ascii=False, indent=2)
    f.write("\n")
PY
echo "已发布 Android v$VERSION → $URL"
echo "SHA-256: $SHA256"
