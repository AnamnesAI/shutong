#!/usr/bin/env bash
# Shutong team one-command installer (pure Rust, zero Python)
# Usage: git clone <repo> && cd shutong && bash install.sh [--skip-build]
set -euo pipefail
CALL_PWD="$(pwd)"
cd "$(dirname "$0")"
ROOT="$(pwd)"

_st_lang="${SHUTONG_LANG:-${LC_ALL:-${LC_MESSAGES:-${LANG:-}}}}"
case "$_st_lang" in
    zh*|ZH*) ST_ZH=1 ;;
    *) ST_ZH=0 ;;
esac
msg() {
    if [ "$ST_ZH" = 1 ]; then
        printf '%s\n' "$2"
    else
        printf '%s\n' "$1"
    fi
}

msg "📚 Starting Shutong installation (Rust / macOS Apple Silicon / ~3-6 min)" \
    "📚 书童安装开始（Rust / macOS Apple Silicon / 约3-6分钟）"

# 1. Toolchain
if ! command -v cargo >/dev/null; then
    msg "❌ cargo not found — install Rust first: https://rustup.rs" \
        "❌ 未找到 cargo——先安装 Rust：https://rustup.rs"
    exit 1
fi
echo "✅ $(cargo --version)"

# 2. Build binaries (kernel / CLI / MCP)
if [ "${1:-}" != "--skip-build" ]; then
    msg "🔨 cargo build --locked --release (st-kernel / st-cli / st-mcp)..." \
        "🔨 cargo build --locked --release（st-kernel / st-cli / st-mcp）..."
    (cd "$ROOT" && cargo build --locked --release -p shutong-kernel --bin st-kernel -p shutong-cli --bin st-cli -p shutong-mcp --bin st-mcp)
else
    msg "⏭️  Skipping build (--skip-build)" \
        "⏭️  跳过构建（--skip-build）"
fi
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    case "$CARGO_TARGET_DIR" in
        /*) TARGET_DIR="$CARGO_TARGET_DIR" ;;
        *) TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
    esac
else
    TARGET_DIR="$ROOT/target"
fi
for b in st-kernel st-cli st-mcp; do
    if [ ! -f "$TARGET_DIR/release/$b" ]; then
        msg "❌ Missing binary: $b" "❌ 缺 $b 二进制"
        exit 1
    fi
done
msg "✅ Binaries ready" "✅ 三件套就绪"

# 3. Deploy to App bin dir (staged .new + codesign + atomic mv + rollback on failure)
BIN="$HOME/Library/Application Support/com.shutong.desktop/bin"
mkdir -p "$BIN"
VER="$(sed -nE 's/^version = "([^"]+)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
for b in st-kernel st-cli st-mcp; do
    cp "$TARGET_DIR/release/$b" "$BIN/$b.new"
    chmod +x "$BIN/$b.new"
    xattr -c "$BIN/$b.new" 2>/dev/null || true
    codesign --force --sign - "$BIN/$b.new" >/dev/null 2>&1 || true
done
BACKED_UP=""
SWAPPED=""
rollback_install() {
    for s in $SWAPPED; do rm -f "$BIN/$s" 2>/dev/null || true; done
    for s in $BACKED_UP; do mv -f "$BIN/$s.bak" "$BIN/$s" 2>/dev/null || true; done
    for b in st-kernel st-cli st-mcp; do rm -f "$BIN/$b.new" 2>/dev/null || true; done
}
for b in st-kernel st-cli st-mcp; do
    if [ -f "$BIN/$b" ]; then
        mv -f "$BIN/$b" "$BIN/$b.bak" || { rollback_install; exit 1; }
        BACKED_UP="$BACKED_UP $b"
    fi
    mv -f "$BIN/$b.new" "$BIN/$b" || { rollback_install; exit 1; }
    SWAPPED="$SWAPPED $b"
done
for b in $BACKED_UP; do rm -f "$BIN/$b.bak" 2>/dev/null || true; done
if command -v python3 >/dev/null 2>&1 && [ -n "$VER" ]; then
    python3 - "$BIN" "$VER" <<'PY' || true
import hashlib, json, os, sys
d, ver = sys.argv[1], sys.argv[2]
bins = {}
for name in ("st-kernel", "st-cli", "st-mcp"):
    p = os.path.join(d, name)
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    bins[name] = {"size": os.path.getsize(p), "sha256": h.hexdigest()}
tmp = os.path.join(d, ".bundle-manifest.json.new")
dst = os.path.join(d, ".bundle-manifest.json")
with open(tmp, "w", encoding="utf-8") as f:
    json.dump({"version": ver, "bins": bins}, f, ensure_ascii=False, indent=2)
    f.write("\n")
os.replace(tmp, dst)
PY
fi
msg "✅ Deployed → $BIN" "✅ 已部署 → $BIN"

# 4. launchd kernel service (127.0.0.1:8431: UI / search / MCP / queue)
PLIST="$HOME/Library/LaunchAgents/shutong.kernel.plist"
if [ -f "$PLIST" ]; then
    launchctl bootstrap "gui/$(id -u)" "$PLIST" 2>/dev/null || true
    msg "✅ launchd kernel registered (127.0.0.1:8431) — restart: launchctl kickstart -k gui/$(id -u)/shutong.kernel" \
        "✅ launchd 内核已注册（127.0.0.1:8431）——重启内核: launchctl kickstart -k gui/$(id -u)/shutong.kernel"
else
    msg "ℹ️  No launchd plist found at ${PLIST} (not bundled in repo; create per host if desired)" \
        "ℹ️  未发现 launchd 配置：${PLIST}（plist 不随仓库分发，每机自建）"
    msg "    To register as daemon: create the plist and run launchctl bootstrap gui/$(id -u) $PLIST" \
        "    常驻注册：自建该 plist 后运行 launchctl bootstrap gui/$(id -u) $PLIST"
    msg "    (ProgramArguments -> $BIN/st-kernel serve; desktop App also auto-starts kernel as fallback)" \
        "    （ProgramArguments 指 $BIN/st-kernel serve；App 安装亦自带拉起托底）"
fi
sleep 2
curl -s -o /dev/null -w '' http://127.0.0.1:8431/api/auth/status || \
    msg "⚠️ Kernel did not respond — try: launchctl kickstart -k gui/$(id -u)/shutong.kernel (or run \"$BIN/st-kernel\" serve)" \
        "⚠️ 内核未响应——手动: launchctl kickstart -k gui/$(id -u)/shutong.kernel（或前台验证: \"$BIN/st-kernel\" serve）"

# 5. Initial corpus ingest (if inbox files exist)
shopt -s nullglob
inbox=(corpus/inbox/*.md)
N=${#inbox[@]}
if [ "$N" -gt 0 ]; then
    msg "📦 Detected $N corpus file(s), enqueueing initial ingest..." \
        "📦 检测到 $N 个语料文件，入队首次入库..."
    "$BIN/st-cli" ingest >/dev/null 2>&1 || \
        msg "⚠️ Enqueue failed — you can ingest from the App UI later" \
            "⚠️ 入队失败——App 界面投喂亦可"
else
    msg "📭 Inbox empty, skipping ingest" "📭 语料为空，跳过"
fi

echo ""
msg "🎉 Installation complete! Quick start:" "🎉 安装完成！快速开始："
msg "   $BIN/st-cli search \"your query\"              # search knowledge base" \
    "   $BIN/st-cli search \"你的问题\"           # 检索团队知识库"
msg "   $BIN/st-cli remember \"note\" --type decision  # store a memory" \
    "   $BIN/st-cli remember \"内容\" --type decision   # 存记忆"
msg "   $BIN/st-cli setup --tool zcode|codex|all     # connect AI tools (MCP + hooks + rules)" \
    "   $BIN/st-cli setup --tool zcode|codex|all # AI 工具连接器（MCP+钩子+指令）"
msg "   Agent self-setup contract: http://127.0.0.1:8431/skill.md" \
    "   自助安装契约：http://127.0.0.1:8431/skill.md"
