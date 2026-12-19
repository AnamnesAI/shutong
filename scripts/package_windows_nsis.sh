#!/bin/bash
# ============================================================================
# scripts/package_windows_nsis.sh —— ：NSIS 安装包 mac 交叉打包（固化）。
#
# 产出 desktop/src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis/
# Shutong_<ver>_x64-setup.exe（+ .sig 更新器签名），并发布到 data/updater/。
#
# 构建环境注意事项：
# 1. cargo xwin env 会 export RUSTFLAGS=""（空串）——cargo 对「已设置（即使为空）」
# 的 RUSTFLAGS 赋予高优先级，静默丢弃 CARGO_TARGET_<triple>_RUSTFLAGS（含
# remap-path-prefix 与 -Lnative），导致 app.exe 全量回编且 rodata 携带
# ~/.cargo/registry 绝对路径（可能泄漏构建机用户名）。修法：eval 后
# unset RUSTFLAGS，目标级 RUSTFLAGS 即生效，panic 路径重映射为 /buildhome。
# 2. NSIS：mac 宿主 tauri-bundler 只调 PATH 上的 makensis（不下载 nsis zip），
# 但仍要从 github 下载 nsis_tauri_utils.dll——若直连受阻可通过 ST_GH_PROXY
# 环境变量指定代理前缀，经 SHA1 硬校验后放进缓存目录即免下载。
# makensis 用 brew（ghcr.io 可达；github.com 不可达时 brew 仍可用）。
# 3. sidecar（externalBin st-kernel）：desktop 侧产物由 /MT+crt-static 静态链，
# 但 llama.cpp __FILE__ 携构建机用户名——入 binaries/ 前等长字节替换清除
# （同 package_windows_check.sh 口径）。
# 另：app.exe 动态链 api-ms-win-crt-*（OS 内置 UCRT，Win10+ 免 VC 运行库），
# 与内核六 exe 的全静态口径不同，属 tauri 壳层既有形态，导入门按
# vcruntime|msvcp|ucrtbase 拦（这三个才是「需装 VC++ 运行库」的信号）。
#
# 纪律：不写系统区、不装服务、不动 mac dmg/app 配置（targets 仅增列 nsis，
# mac 宿主打包时自动只取 mac 格式）；禁 git push。
#
# 用法：scripts/package_windows_nsis.sh
# 退出码：0 成品发布；1 前置缺失；2 防泄漏/校验门禁拦截；3 构建或自检失败。
# ============================================================================
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CALL_PWD="$(pwd)"
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  case "$CARGO_TARGET_DIR" in
    /*) TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  TARGET_DIR="$REPO_ROOT/target"
fi
export CARGO_TARGET_DIR="$TARGET_DIR"
TAURI_DIR="$REPO_ROOT/desktop/src-tauri"
TARGET_TRIPLE="x86_64-pc-windows-msvc"
REL="$TARGET_DIR/$TARGET_TRIPLE/release"
UPD_DIR="${ST_DATA_UPD:-$( [ -d "$HOME/.shutong" ] && echo "$HOME/.shutong/updater" || echo "$REPO_ROOT/data/updater" )}"
DOMAIN_BASE="${ST_UPDATER_BASE:-https://shutong.example.com/updater}"
BUILD_USER="${USER:?未取到 USER}"

# tauri-bundler 2.9.4 内置常量（改版本时须同步）
NSIS_UTILS_SHA1="75197FEE3C6A814FE035788D1C34EAD39349B860"
NSIS_UTILS_GH="https://github.com/tauri-apps/nsis-tauri-utils/releases/download/nsis_tauri_utils-v0.5.3/nsis_tauri_utils.dll"
# github 直连不可达时可通过 ST_GH_PROXY 按需指定代理前缀（SHA1 硬校验兜底供应链风险）
NSIS_UTILS_PROXY="${ST_GH_PROXY:-}"
# mac 宿主缓存路径（tauri-bundler：dirs:cache_dir/tauri/NSIS）
NSIS_UTILS_CACHE="$HOME/Library/Caches/tauri/NSIS/Plugins/x86-unicode/additional/nsis_tauri_utils.dll"

step()  { printf '\n[package_windows_nsis] %s\n' "$*"; }
ok()    { printf '  ✅ %s\n' "$*"; }
fail()  { printf '  ⛔ %s\n' "$*"; }

VER="$(python3 -c "import json;print(json.load(open('$TAURI_DIR/tauri.conf.json'))['version'])")"
PROD="$(python3 -c "import json;print(json.load(open('$TAURI_DIR/tauri.conf.json'))['productName'])")"
SETUP_NAME="${PROD}_${VER}_x64-setup.exe"
BUNDLE_DIR="$TAURI_DIR/target/$TARGET_TRIPLE/release/bundle/nsis"

# ---------------------------------------------------------------------------
step "第 1 段·前置自检"
ENV_FAIL=0
command -v python3 >/dev/null 2>&1 || { fail "缺少 python3"; ENV_FAIL=1; }
[[ -x "$HOME/.cargo/bin/cargo-tauri" ]] || { fail "缺少 cargo-tauri（cargo install tauri-cli）"; ENV_FAIL=1; }
command -v makensis >/dev/null 2>&1 || { fail "缺少 makensis（brew install makensis）"; ENV_FAIL=1; }
command -v 7z >/dev/null 2>&1 || { fail "缺少 7z（brew install p7zip，安装包解包自检用）"; ENV_FAIL=1; }
cargo xwin --version >/dev/null 2>&1 || { fail "缺少 cargo-xwin"; ENV_FAIL=1; }
[[ -f "$HOME/.tauri/shutong-updater.key" ]] || { fail "缺少更新器签名私钥 ~/.tauri/shutong-updater.key"; ENV_FAIL=1; }
[[ -f "$REL/st-kernel.exe" ]] || { fail "缺少 $REL/st-kernel.exe（先跑 scripts/check_windows.sh 全流程）"; ENV_FAIL=1; }
if [[ $ENV_FAIL -ne 0 ]]; then fail "前置自检未过"; exit 1; fi
ok "前置齐全（cargo-tauri / makensis / 7z / cargo-xwin / 签名私钥 / 内核产物）"

# nsis_tauri_utils.dll：存在且 SHA1 对 → 免下载；缺失 → 直连/镜像拉取 + SHA1 硬校验
if [[ -f "$NSIS_UTILS_CACHE" ]] && [[ "$(shasum "$NSIS_UTILS_CACHE" | awk '{print toupper($1)}')" == "$NSIS_UTILS_SHA1" ]]; then
  ok "nsis_tauri_utils.dll 已缓存且 SHA1 校验通过"
else
  step "  拉取 nsis_tauri_utils.dll（tauri 运行期也要下，这里预置 + 硬校验）"
  TMPDLL="$(mktemp -t nsis_utils)"
  GOT=0
  DOWNLOAD_PREFIXES=("")
  if [[ -n "$NSIS_UTILS_PROXY" ]]; then
    DOWNLOAD_PREFIXES+=("${NSIS_UTILS_PROXY%/}/")
  fi
  for base in "${DOWNLOAD_PREFIXES[@]}"; do
    if curl -sSL --max-time 30 -o "$TMPDLL" "${base}${NSIS_UTILS_GH}" 2>/dev/null; then
      if [[ "$(shasum "$TMPDLL" | awk '{print toupper($1)}')" == "$NSIS_UTILS_SHA1" ]]; then
        mkdir -p "$(dirname "$NSIS_UTILS_CACHE")"
        cp "$TMPDLL" "$NSIS_UTILS_CACHE"; GOT=1
        ok "经 ${base:-github 直连} 拉取且 SHA1 校验通过"; break
      fi
    fi
  done
  rm -f "$TMPDLL"
  [[ $GOT -eq 1 ]] || { fail "nsis_tauri_utils.dll 拉取失败或 SHA1 不符（网络不通时手动放置到 ${NSIS_UTILS_CACHE}）"; exit 1; }
fi

# ---------------------------------------------------------------------------
step "第 2 段·sidecar 就位 + 构建机用户名等长清除"
SIDECAR="$TAURI_DIR/binaries/st-kernel-${TARGET_TRIPLE}.exe"
mkdir -p "$TAURI_DIR/binaries"
cp "$REL/st-kernel.exe" "$SIDECAR"
ORIG="/Users/${BUILD_USER}/"
REPL="/Users/$(printf 'x%.0s' $(seq 1 ${#BUILD_USER}))/"
[[ ${#ORIG} -eq ${#REPL} ]] || { fail "替换串长度不一致（内部错误）"; exit 2; }
perl -pi -e "s|\Q$ORIG\E|$REPL|g" "$SIDECAR"
n=$(strings -a "$SIDECAR" | grep -cF "$BUILD_USER" || true)
[[ "$n" -eq 0 ]] && ok "sidecar 就位且用户名清零（${ORIG} → ${REPL}）" || { fail "sidecar 仍含用户名 ${n} 处"; exit 2; }

# ---------------------------------------------------------------------------
step "第 3 段·cargo tauri build（xwin 环境；RUSTFLAGS 空串覆盖坑见文件头 ①）"
cd "$TAURI_DIR"
# shellcheck disable=SC2046
eval "$(cargo xwin env --target $TARGET_TRIPLE)"
unset RUSTFLAGS   # 关键：空串 RUSTFLAGS 会令 cargo 丢弃目标级 RUSTFLAGS（remap 失效→用户名泄漏）
export TAURI_SIGNING_PRIVATE_KEY="$(cat "$HOME/.tauri/shutong-updater.key")"
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=""
BUILD_LOG="$(mktemp -t shutong-nsis-build)"
if "$HOME/.cargo/bin/cargo-tauri" build --target "$TARGET_TRIPLE" --bundles nsis >"$BUILD_LOG" 2>&1; then
  ok "tauri build 完成"
else
  RC=$?
  tail -30 "$BUILD_LOG"
  fail "tauri build 失败（exit ${RC}，日志 ${BUILD_LOG}）"; exit 3
fi
grep -vE 'Compiling |LNK4099|failed to load reference|^warning: spurious' "$BUILD_LOG" | tail -8 || true
[[ -s "$BUNDLE_DIR/$SETUP_NAME" ]] || { fail "未产出 $BUNDLE_DIR/$SETUP_NAME"; exit 3; }
[[ -s "$BUNDLE_DIR/$SETUP_NAME.sig" ]] || { fail "未产出更新器签名 $SETUP_NAME.sig"; exit 3; }

# ---------------------------------------------------------------------------
step "第 4 段·安装包解包自检 + 防泄漏门禁（以最终产物内嵌二进制为准）"
CHECK_DIR="$(mktemp -d /tmp/shutong-nsis-check.XXXXXX)"
trap 'rm -rf "$CHECK_DIR"' EXIT
7z x -y "$BUNDLE_DIR/$SETUP_NAME" -o"$CHECK_DIR" >/dev/null 2>&1 || { fail "7z 解包失败（安装包损坏？）"; exit 3; }
GATE_FAIL=0
for f in app.exe st-kernel.exe; do
  [[ -s "$CHECK_DIR/$f" ]] || { fail "安装包内缺 $f"; GATE_FAIL=1; continue; }
  u=$(strings -a "$CHECK_DIR/$f" | grep -cF "$BUILD_USER" || true)
  [[ "$u" -eq 0 ]] || { fail "$f 含构建机用户名 ${u} 处（remap 未生效？检查本脚本 unset RUSTFLAGS）"; GATE_FAIL=1; }
  k=$(strings -a "$CHECK_DIR/$f" | grep -oE "sk-[A-Za-z0-9-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[A-Z0-9]{12,}" | grep -cE '[0-9]|ghp_|AKIA' || true)
  [[ "$k" -eq 0 ]] || { fail "$f 密钥形态命中 ${k} 处"; GATE_FAIL=1; }
  # 导入门：vcruntime/msvcp/ucrtbase=需装 VC++ 运行库的信号，硬拦；
  # app.exe 的 api-ms-win-crt-* 属 OS 内置 UCRT（Win10+），放行（见文件头「另」）
  bad=$(objdump -p "$CHECK_DIR/$f" 2>/dev/null | grep 'DLL Name' | grep -icE 'vcruntime|msvcp|ucrtbase' || true)
  [[ "$bad" -eq 0 ]] || { fail "$f 导入 vcruntime/msvcp/ucrtbase（需 /MT+crt-static 重编）"; GATE_FAIL=1; }
done
[[ $GATE_FAIL -eq 0 ]] && ok "解包自检通过：双二进制在包、用户名/密钥形态零命中、无 VC 运行库依赖导入" || exit 2

# ---------------------------------------------------------------------------
step "第 5 段·发布到域名通道（data/updater/）"
mkdir -p "$UPD_DIR"
cp "$BUNDLE_DIR/$SETUP_NAME" "$UPD_DIR/"
cp "$BUNDLE_DIR/$SETUP_NAME.sig" "$UPD_DIR/"
printf '\n[package_windows_nsis] 成品：\n'
printf '  本地路径: %s\n' "$UPD_DIR/$SETUP_NAME"
printf '  下载 URL: %s/%s\n' "$DOMAIN_BASE" "$SETUP_NAME"
printf '  签名文件: %s/%s.sig\n' "$DOMAIN_BASE" "$SETUP_NAME"
printf '  sha256:   %s\n' "$(shasum -a 256 "$UPD_DIR/$SETUP_NAME" | cut -d' ' -f1)"
printf '  体积:     %s\n' "$(du -h "$UPD_DIR/$SETUP_NAME" | cut -f1)"
exit 0
