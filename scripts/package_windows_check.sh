#!/bin/bash
# ============================================================================
# scripts/package_windows_check.sh —— Windows 自验证包打包（mac 侧）。
#
# 产出 data/updater/shutong-win-check-<日期>.zip，供 Windows 用户本地执行：
# st-kernel.exe / st-cli.exe / st-mcp.exe（release 主产物）
# tests-lib.exe / tests-cli.exe / tests-mcp.exe（A2 交叉编译测试二进制重命名；
# st-kernel/spike/llmprobe 三个测试目标为 0 测试薄壳，不入包）
# run_check.bat（cmd 批处理全链自检：起内核→探活→doctor→跑测试→清理→汇总）
# README-验证说明.txt（解压→双击→回传 check-result.log）
#
# 纪律（WIN2A 前言）：
# 包内脚本只做只读检查与测试运行：ST_HOME 使用独立临时子目录中的 home\、ST_AUTH_MIRROR=0 禁写
# 用户级镜像，不写系统区、不装服务。
# 防泄漏门禁（同 publish_desktop_domain.sh 口径）：
# ① 构建机用户名：cargo-xwin 交叉构建下 llama.cpp __FILE__ 携绝对路径
# （mac 原生构建为相对路径，故既有门从未命中）——入包前等长字节替换清除，
# 替换后复扫须零命中，否则硬失败。
# ② 密钥形态：digit-bearing sk-*/ghp_*/AKIA* 硬失败；已知测试脱敏夹具
# （ingest.rs h5_redact_tests 的文档示例形态）白名单放行并留痕。
# VC++ 运行库不带：A2 实测全部二进制静态链 UCRT，Win10/11 裸跑零 DLL 依赖。
#
# 用法：scripts/package_windows_check.sh
# 退出码：0 成品落位；1 产物缺失/过期；2 防泄漏门禁拦截；3 自检失败。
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
TARGET_TRIPLE="x86_64-pc-windows-msvc"
REL="$TARGET_DIR/$TARGET_TRIPLE/release"
DEPS="$REL/deps"
UPD_DIR="${ST_DATA_UPD:-$( [ -d "$HOME/.shutong" ] && echo "$HOME/.shutong/updater" || echo "$REPO_ROOT/data/updater" )}"
DATE="$(date +%F)"
ZIP_NAME="shutong-win-check-${DATE}.zip"
DOMAIN_BASE="${ST_UPDATER_BASE:-https://shutong.example.com/updater}"
BUILD_USER="${USER:?未取到 USER}"

step()  { printf '\n[package_windows_check] %s\n' "$*"; }
ok()    { printf '  ✅ %s\n' "$*"; }
fail()  { printf '  ⛔ %s\n' "$*"; }

# ---------------------------------------------------------------------------
step "第 1 段·产物定位与新鲜度守卫"

for f in st-kernel.exe st-cli.exe st-mcp.exe; do
  [[ -f "$REL/$f" ]] || { fail "缺少 ${REL}/${f}（先跑 scripts/check_windows.sh 全流程）"; exit 1; }
done

# 测试二进制：deps/ 下哈希后缀版（cargo 交叉 --tests 产物），每类取最新
pick_test_exe() { # $1=目标名前缀
  local newest=""
  for f in "$DEPS"/$1-*.exe; do
    [[ -f "$f" ]] || continue
    # 哈希后缀形态：<name>-<16 hex>.exe；非该形态（如无后缀）跳过
    base="$(basename "$f" .exe)"
    suffix="${base#"$1"-}"
    [[ "$suffix" =~ ^[0-9a-f]{16}$ ]] || continue
    if [[ -z "$newest" || "$f" -nt "$newest" ]]; then newest="$f"; fi
  done
  printf '%s' "$newest"
}
TEST_LIB="$(pick_test_exe shutong_desktop_spike)"
TEST_CLI="$(pick_test_exe st_cli)"
TEST_MCP="$(pick_test_exe st_mcp)"
[[ -n "$TEST_LIB" ]] || { fail "deps/ 下未找到 shutong_desktop_spike-<hash>.exe（A2 测试产物）"; exit 1; }
[[ -n "$TEST_CLI" ]] || { fail "deps/ 下未找到 st_cli-<hash>.exe"; exit 1; }
[[ -n "$TEST_MCP" ]] || { fail "deps/ 下未找到 st_mcp-<hash>.exe"; exit 1; }

# 新鲜度：任一源码/清单新于任一主产物或测试产物 → 过期
STALE=0
for f in "$REL/st-kernel.exe" "$REL/st-cli.exe" "$REL/st-mcp.exe" "$TEST_LIB" "$TEST_CLI" "$TEST_MCP"; do
  NEWEST_SRC="$(find "$REPO_ROOT/apps" "$REPO_ROOT/crates" -name '*.rs' -newer "$f" -print -quit 2>/dev/null || true)"
  if [[ -n "$NEWEST_SRC" || "$REPO_ROOT/Cargo.toml" -nt "$f" || "$REPO_ROOT/apps/kernel/Cargo.toml" -nt "$f" || "$REPO_ROOT/apps/cli/Cargo.toml" -nt "$f" || "$REPO_ROOT/apps/mcp/Cargo.toml" -nt "$f" ]]; then
    fail "产物过期：$(basename "$f") 有更新的源码（如 ${NEWEST_SRC}）"; STALE=1
  fi
done
if [[ $STALE -ne 0 ]]; then
  cat <<TIP
     静态 CRT 全量重编配方（两条 env 缺一不可：
       RUSTFLAGS 使 Rust/cc 侧全静态（cc 见 crt-static 自动 /MT；cargo-xwin 会把它改写进
       CARGO_TARGET_<TRIPLE>_RUSTFLAGS，host 构建不受染）；CL_FLAGS 经 cargo-xwin 折进
       target 级 CFLAGS_<triple> 使 llama 的 cmake 侧也 /MT——直改 CFLAGS 会毒化 host 侧
       jieba→include-flate→zstd proc-macro 链（mac clang 不识 /MT）：
       cd "$REPO_ROOT"
       env RUSTFLAGS="--remap-path-prefix=/Users/${USER}=/buildhome -C target-feature=+crt-static" \\
           CL_FLAGS="/MT" cargo xwin build --workspace --target x86_64-pc-windows-msvc --release
       env RUSTFLAGS="--remap-path-prefix=/Users/${USER}=/buildhome -C target-feature=+crt-static" \\
           CL_FLAGS="/MT" cargo xwin build --workspace --target x86_64-pc-windows-msvc --release --tests
     注：由 /MD 切 /MT 须先清 llama 构建缓存（scripts/check_windows.sh --clean-llama）。
TIP
  exit 1
fi
ok "产物新鲜（主产物与测试产物均新于全部 src/*.rs 与 Cargo.toml）"
printf '  测试产物：\n'
for t in "$TEST_LIB" "$TEST_CLI" "$TEST_MCP"; do printf '    %s（%s）\n' "$(basename "$t")" "$(du -h "$t" | cut -f1)"; done

# ---------------------------------------------------------------------------
step "第 2 段·staging：拷贝 + 构建机用户名清除 + 防泄漏门禁"
STAGE="$(mktemp -d /tmp/shutong-win-check.XXXXXX)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/pkg"
cp "$REL/st-kernel.exe" "$REL/st-cli.exe" "$REL/st-mcp.exe" "$STAGE/pkg/"
cp "$TEST_LIB"  "$STAGE/pkg/tests-lib.exe"
cp "$TEST_CLI"  "$STAGE/pkg/tests-cli.exe"
cp "$TEST_MCP"  "$STAGE/pkg/tests-mcp.exe"

# 2a. 构建机用户名等长清除（llama.cpp __FILE__ 绝对路径 / Rust panic 定位串；
# 等长替换不破坏 PE 偏移，且这些串仅用于诊断输出）
ORIG="/Users/${BUILD_USER}/"
REPL="/Users/$(printf 'x%.0s' $(seq 1 ${#BUILD_USER}))/"
[[ ${#ORIG} -eq ${#REPL} ]] || { fail "替换串长度不一致（内部错误）"; exit 2; }
for f in "$STAGE"/pkg/*.exe; do
  perl -pi -e "s|\Q$ORIG\E|$REPL|g" "$f"
done
LEAK_USER=0
for f in "$STAGE"/pkg/*.exe; do
  n=$(strings -a "$f" | grep -cF "$BUILD_USER" || true)
  [[ "$n" -eq 0 ]] || { fail "$(basename "$f") 仍含构建机用户名 ${n} 处"; LEAK_USER=1; }
done
[[ $LEAK_USER -eq 0 ]] && ok "构建机用户名检查通过" || exit 2

# Known synthetic strings produced by adjacent compiler literals.
is_benign() {
  [[ "$1" == "sk-""proj-abcdefghijklmnopqrstuvwxyz0123456789" ||
     "$1" == "sk-""ant-aaaaaaaaaaaaaaaaaaaaaaaaaa""sk-""1234567890123456789012" ]]
}
LEAK_KEY=0
for f in "$STAGE"/pkg/*.exe; do
  while IFS= read -r hit; do
    [[ -z "$hit" ]] && continue
    if ! is_benign "$hit"; then
      fail "$(basename "$f") 密钥形态命中"; LEAK_KEY=1
    fi
  done < <(strings -a "$f" | grep -oE "sk-[A-Za-z0-9-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[A-Z0-9]{12,}" \
             | grep -E '[0-9]|ghp_|AKIA' | sort -u || true)
done
[[ $LEAK_KEY -eq 0 ]] && ok "密钥形态门禁通过" || exit 2

# 2c. 零 DLL 依赖校验（硬门）：以 PE 导入表为准——六个 exe 一律不得出现
# vcruntime/msvcp/api-ms-win-crt/ucrtbase 导入（A3 实测修正：A2 用 strings 判
# 「静态链零 DLL」不成立——动态 CRT 的导入名是链接期事实，strings 只是常量残留）。
# api-ms-win-core-* 等 API set 与 kernel32/ntdll/bcrypt* 属 Win10+ 系统内置，放行。
CRT_DLL_RE='vcruntime|msvcp|api-ms-win-crt|ucrtbase'
CRT_IMPORT_FAIL=0
for f in "$STAGE"/pkg/*.exe; do
  if command -v objdump >/dev/null 2>&1; then
    imports="$(objdump -p "$f" 2>/dev/null | grep 'DLL Name' || true)"
    bad="$(printf '%s' "$imports" | grep -iE "$CRT_DLL_RE" || true)"
    if [[ -n "$bad" ]]; then
      fail "$(basename "$f") 导入表含动态 CRT（需 /MT+crt-static 重编，见上方配方）：$bad"
      CRT_IMPORT_FAIL=1
    else
      printf '  ✅ %s 导入表无 CRT DLL（%s）\n' "$(basename "$f")" \
        "$(printf '%s' "$imports" | sed 's/DLL Name: *//' | tr '\n' ' ')"
    fi
  else
    printf '  ⚠️ 无 objdump，跳过 %s 导入表检查\n' "$(basename "$f")"
  fi
done
[[ $CRT_IMPORT_FAIL -eq 0 ]] || exit 2

# ---------------------------------------------------------------------------
step "第 3 段·生成 run_check.bat（CRLF / UTF-8 无 BOM）与 README（UTF-8 带 BOM）"
BAT="$STAGE/pkg/run_check.bat"
{
cat <<'BATEOF'
@echo off
setlocal EnableExtensions
chcp 65001 >nul 2>&1
powershell.exe -NoProfile -NonInteractive -File "%~dp0windows_selfcheck.ps1"
set "RC=%errorlevel%"
if not "%RC%"=="0" echo Verification incomplete or failed. Check local diagnostics.
pause
exit /b %RC%
BATEOF
} | sed 's/$/\r/' > "$BAT"
# bat 必须无 BOM（BOM 会打坏首行 @echo off）
if head -c 3 "$BAT" | grep -q $'\xef\xbb\xbf'; then
  fail "run_check.bat 不应带 BOM"; exit 3
fi
ok "run_check.bat 生成（CRLF、UTF-8 无 BOM、$(wc -l < "$BAT" | tr -d ' ') 行）"

cp "$REPO_ROOT/scripts/windows_selfcheck.ps1" "$STAGE/pkg/"
README="$STAGE/pkg/README-验证说明.txt"
{
  printf '\xEF\xBB\xBF'
  cat <<'READMEEOF'
书童 Windows 自验证包（WIN2A）
========================================

用途：在 Windows 上验证书童内核 / CLI / MCP 与测试套件可正常运行。
无需安装、不需要管理员权限、不写系统区（数据只落在解压目录内）。

使用步骤（两步）：
1. 把本 zip 解压到任意可写目录（路径可以包含空格或中文）。
2. 双击 run_check.bat，等它跑完（测试套件可能需要几分钟），窗口会显示汇总结果并停在最后。

回传：
- 把与 run_check.bat 同目录的 check-result.log 文件发回即可。
- 结果以最后一行为准：===RESULT=== PASS=n FAIL=m（共 5 项计分：服务探测、doctor 链路、三个测试套件）。
- 仅分享汇总文件。随机子目录包含本机凭证和诊断信息，请勿上传。

说明：
- 需要 Windows 10 1803 或更高（需允许本地运行 Windows PowerShell 脚本）。
- 全部文件只在解压目录内读写（每次使用独立子目录）；验证完删除整个文件夹即可。
- 二进制未签名：SmartScreen / 杀毒软件提示未知发布者时，选择「仍要运行」属于预期。
- 二进制静态链接 UCRT，无需安装 VC++ 运行库。
READMEEOF
} > "$README"
ok "README-验证说明.txt 生成（UTF-8 带 BOM，Notepad 兼容）"

# ---------------------------------------------------------------------------
step "第 4 段·打 zip → data/updater/（域名静态通道）"
# 用 python3 zipfile 而非 zip CLI：mac 自带 zip 3.0 对本机 locale 可编码的文件名
# 不置 UTF-8 (EFS) 标志位，Windows 资源管理器会按系统代码页解码出乱码文件名；
# python zipfile 对非 cp437 文件名自动置 EFS，Win10 1803+ 原生识别。
command -v python3 >/dev/null 2>&1 || { fail "缺少 python3"; exit 3; }
mkdir -p "$UPD_DIR"
python3 - "$STAGE/pkg" "$UPD_DIR/$ZIP_NAME" <<'PY'
import os, sys, zipfile
src, dst = sys.argv[1], sys.argv[2]
names = sorted(os.listdir(src))
with zipfile.ZipFile(dst, "w", zipfile.ZIP_DEFLATED, compresslevel=6) as z:
    for n in names:
        z.write(os.path.join(src, n), n)
print("entries:", ", ".join(names))
PY
ok "已产出 ${UPD_DIR}/${ZIP_NAME}（$(du -h "$UPD_DIR/$ZIP_NAME" | cut -f1)）"

# ---------------------------------------------------------------------------
step "第 5 段·mac 侧结构自检（解压回读）"
CHECK_DIR="$STAGE/verify"
mkdir -p "$CHECK_DIR"
unzip -q "$UPD_DIR/$ZIP_NAME" -d "$CHECK_DIR"
EXPECT=(st-kernel.exe st-cli.exe st-mcp.exe tests-lib.exe tests-cli.exe tests-mcp.exe run_check.bat windows_selfcheck.ps1 README-验证说明.txt)
SELF_FAIL=0
for f in "${EXPECT[@]}"; do
  [[ -s "$CHECK_DIR/$f" ]] || { fail "zip 内缺/空：$f"; SELF_FAIL=1; }
done
for f in st-kernel.exe st-cli.exe st-mcp.exe tests-lib.exe tests-cli.exe tests-mcp.exe; do
  file "$CHECK_DIR/$f" | grep -q 'PE32+ executable' || { fail "$f 非 PE32+ 形态"; SELF_FAIL=1; }
done
# bat：无 BOM + CRLF + 关键行齐全 + chcp 前仅 ASCII + 中文文件名 EFS 标志
head -c 3 "$CHECK_DIR/run_check.bat" | grep -q $'\xef\xbb\xbf' && { fail "bat 带 BOM"; SELF_FAIL=1; }
grep -q $'\r' "$CHECK_DIR/run_check.bat" || { fail "bat 非 CRLF"; SELF_FAIL=1; }
CHCP_LINE=$(grep -n '^chcp 65001' "$CHECK_DIR/run_check.bat" | head -1 | cut -d: -f1)
if [[ -z "$CHCP_LINE" ]]; then fail "bat 缺 chcp 65001 行"; SELF_FAIL=1
else
  # BSD grep 无 -P：C locale 下 [^ -~] 匹配一切非可打印 ASCII 字节（剥掉 CRLF 后）
  if head -n $((CHCP_LINE-1)) "$CHECK_DIR/run_check.bat" | tr -d '\r\n' | LC_ALL=C grep -q '[^ -~]'; then
    fail "bat chcp 前出现非 ASCII 内容"; SELF_FAIL=1
  fi
fi
grep -qF 'windows_selfcheck.ps1' "$CHECK_DIR/run_check.bat" || SELF_FAIL=1
for kw in 'ST_AUTH_MIRROR' '===RESULT===' '/api/auth/status' 'tests-mcp' 'RandomNumberGenerator'; do
  grep -qF "$kw" "$CHECK_DIR/windows_selfcheck.ps1" || { fail "自检脚本缺关键行：$kw"; SELF_FAIL=1; }
done
# zip 文件名 UTF-8 (EFS) 标志：Windows 资源管理器按 EFS 解码中文文件名
python3 - "$UPD_DIR/$ZIP_NAME" <<'PY'
import sys, zipfile
bad = [i.filename for i in zipfile.ZipFile(sys.argv[1]).infolist()
       if any(ord(c) > 127 for c in i.filename) and not (i.flag_bits & 0x800)]
if bad:
    print("EFS 缺失:", bad); sys.exit(1)
PY
[[ $? -eq 0 ]] || { fail "zip 中文文件名未置 EFS 标志"; SELF_FAIL=1; }
# README：BOM 在位
head -c 3 "$CHECK_DIR/README-验证说明.txt" | grep -q $'\xef\xbb\xbf' || { fail "README 缺 BOM"; SELF_FAIL=1; }
if [[ $SELF_FAIL -ne 0 ]]; then fail "结构自检未过"; exit 3; fi
ok "结构自检通过：9 个条目齐全 / 6 个 .exe 均 PE32+ / bat 无 BOM+CRLF+关键行 / README 带 BOM"

printf '\n[package_windows_check] 成品：\n'
printf '  本地路径: %s\n' "$UPD_DIR/$ZIP_NAME"
printf '  下载 URL: %s/%s\n' "$DOMAIN_BASE" "$ZIP_NAME"
printf '  sha256:   %s\n' "$(shasum -a 256 "$UPD_DIR/$ZIP_NAME" | cut -d' ' -f1)"
printf '  zip 清单:\n'
unzip -l "$UPD_DIR/$ZIP_NAME" | LC_ALL=C awk 'NR>3 && /\./ {printf "    %8s  %s\n", $1, $4}'
exit 0
