#!/bin/bash
# 内核换装·BIN 三件套（st-kernel / st-cli / st-mcp）：
# ① 旧件备份与新部署件留档均落于 ~/.shutong/backups/bin/（与 App 数据目录分离），各保留最近 4 份。
# ② 支持 --keep-running：仅原地替换二进制、不重启 launchd（适用于由外部进程管理器自动拉起的场景）。
#
# 用法：bash scripts/deploy_kernel.sh <旧版本> <st-kernel 标记串> <st-cli 标记串> <st-mcp 标记串> [--apply] [--keep-running]
# 不带 --apply = dry-run：只做不改动生产的前置校验。
# 三个标记串须是新版独有（旧件上 0 处），用于验证构建产物与落位件确为新版；传 `-` 表示跳过校验。
# <旧版本> 只用于给备份包命名。
#
# 依赖：bash 3.2+、rg（标记串计数）、codesign、zip / unzip、launchctl、plutil、curl。
#
# 注意事项：
# codesign -f -s - <文件>：-f 必须在 -s 前；重签后不比字节，只验签 + 标记串
# launchctl 用 gui/<uid> 域；bootout 之后 bootstrap，再 kickstart
# 输出不接 cut -c（会截断中文）；路径一律 "${变量}" 写法（含空格）
# 健康检查不过自动回滚到备份包
#
# 沙箱演练用覆盖项（生产不要设）：ST_DEPLOY_SRC / ST_DEPLOY_BIN / ST_DEPLOY_BK / ST_DEPLOY_PLIST
# 指向临时目录里的同名物；ST_DEPLOY_LAUNCHCTL 指向一个记录调用的桩；ST_DEPLOY_HEALTH 给定
# 健康检查的固定应答（设了就只比对一次，不重试）；ST_DEPLOY_LABEL 换成一次性探针服务的标签
# （配合指向探针 plist 的 ST_DEPLOY_PLIST，可用真实 launchctl 演练 bootout / bootstrap / kickstart）。
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
OLD="${1:?用法: deploy_kernel.sh <旧版本> <st-kernel 标记串> <st-cli 标记串> <st-mcp 标记串> [--apply] [--keep-running]}"
MK_KR="${2:?缺 st-kernel 标记串}"; MK_CLI="${3:?缺 st-cli 标记串}"; MK_MCP="${4:?缺 st-mcp 标记串}"
shift 4
APPLY=0; KEEP_RUNNING=0
for a in "$@"; do
  case "$a" in
    --apply) APPLY=1 ;;
    --keep-running) KEEP_RUNNING=1 ;;
    *) echo "未知参数: $a"; exit 2 ;;
  esac
done

SRC="${ST_DEPLOY_SRC:-$REPO/desktop/target/release}"
BIN="${ST_DEPLOY_BIN:-$HOME/Library/Application Support/com.shutong.desktop/bin}"
BK="${ST_DEPLOY_BK:-${ST_HOME:-$HOME/.shutong}/backups/bin}"
PLIST="${ST_DEPLOY_PLIST:-$HOME/Library/LaunchAgents/shutong.kernel.plist}"
LAUNCHCTL="${ST_DEPLOY_LAUNCHCTL:-launchctl}"
U=$(id -u)
LABEL="${ST_DEPLOY_LABEL:-gui/$U/shutong.kernel}"
KEEP=4
declare -a NAMES=(st-kernel st-cli st-mcp)
declare -a MARKS=("$MK_KR" "$MK_CLI" "$MK_MCP")
NEW=$(sed -nE 's/^version = "([^"]+)"/\1/p' "$REPO/desktop/Cargo.toml" | head -1)
TS=""
[ -n "$NEW" ] || { echo "⛔ 读不到 desktop/Cargo.toml 的版本号"; exit 1; }

say() { printf '%s\n' "$*"; }
# marks <件序号 0/1/2> <文件>：标记串出现次数；文件不存在或不含均为 0
marks() { local n; n=$(rg -a -c -F "${MARKS[$1]}" "$2" 2>/dev/null || true); echo "${n:-0}"; }
backup_zip() { echo "$BK/backup-bin-$OLD-$TS.zip"; }
snapshot_dir() { echo "$BK/deployed-$NEW-$TS"; }
# 本次换装失败时有没有自动回滚可用（--keep-running 或没备份到旧件时没有）
no_rollback() { [ "$KEEP_RUNNING" -eq 1 ] || [ ! -f "$(backup_zip)" ]; }
service_state() { "$LAUNCHCTL" print "$LABEL" 2>/dev/null | grep -E 'state =|pid =' | tr -s '\t' ' ' | tr '\n' ' ' || true; }

health() {
  local i out
  for i in $(seq 1 45); do
    if [ -n "${ST_DEPLOY_HEALTH:-}" ]; then out="$ST_DEPLOY_HEALTH"; else out=$(curl -s -m 2 http://127.0.0.1:8431/api/auth/status || true); fi
    if [ "$out" = '{"initialized":true}' ]; then say "  ✓ ${out}（${i}s）"; return 0; fi
    [ -n "${ST_DEPLOY_HEALTH:-}" ] && return 1
    sleep 1
  done
  return 1
}

# 轮换：只动 $BK 下这两种命名的旧件，各留最近 KEEP 份（bash 3.2 无 mapfile，用 while-read）
rotate() {
  local old
  (ls -1dt "$BK"/backup-bin-*.zip 2>/dev/null || true) | tail -n +$((KEEP + 1)) | while IFS= read -r old; do rm -f "$old"; done
  (ls -1dt "$BK"/deployed-*/ 2>/dev/null || true) | tail -n +$((KEEP + 1)) | while IFS= read -r old; do rm -rf "${old%/}"; done
}

# swap_bin <源目录>：逐件 复制为 .new → xattr -c → adhoc 重签 → 原子 mv → 验签。
# 本函数在 `if ! swap_bin` 条件里被调用，那时 set -e 不生效——所以每一步都显式 || return 1。
swap_bin() {
  local from="$1" i x
  for i in 0 1 2; do
    x="${NAMES[$i]}"
    cp "$from/$x" "$BIN/$x.new" || return 1
    xattr -c "$BIN/$x.new" || { rm -f "$BIN/$x.new"; return 1; }
    codesign -f -s - "$BIN/$x.new" >/dev/null 2>&1 || { rm -f "$BIN/$x.new"; return 1; }
    mv "$BIN/$x.new" "$BIN/$x" || { rm -f "$BIN/$x.new"; return 1; }
    codesign -v --strict "$BIN/$x" || return 1
    if [ "${MARKS[$i]}" = "-" ]; then say "  ✓ $x 验签通过 $(stat -f %z "$BIN/$x") 字节 ｜ 标记串不校验（本版未变）"
    else say "  ✓ $x 验签通过 $(stat -f %z "$BIN/$x") 字节 ｜ 标记串 $(marks "$i" "$BIN/$x") 处"; fi
  done
}

rollback() {
  local tmp
  say "↩ 回滚（${1}）：恢复 $OLD 三件套"
  "$LAUNCHCTL" bootout "$LABEL" 2>/dev/null || true; sleep 1
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/shutong-rollback.XXXXXX")
  unzip -q -o "$(backup_zip)" -d "$tmp"
  swap_bin "$tmp"
  rm -rf "$tmp"
  "$LAUNCHCTL" bootstrap "gui/$U" "$PLIST" && "$LAUNCHCTL" kickstart -k "$LABEL" || true
  health || say "  ⛔回滚后内核仍未就绪——人工介入"
}

# ── 前置校验 ──
command -v rg >/dev/null 2>&1 || { say "⛔ 缺 rg（标记串计数要用）——brew install ripgrep"; exit 1; }
[ -n "$BK" ] && [ "$BK" != "/" ] && [ "$BK" != "$HOME" ] || { say "⛔ 备份目录不对：$BK"; exit 1; }
mkdir -p "$BIN"
for x in "${NAMES[@]}"; do [ -x "$SRC/$x" ] || { say "⛔ 缺构建产物 $SRC/$x"; exit 1; }; done
for i in 0 1 2; do
  if [ "${MARKS[$i]}" = "-" ]; then say "前置：${NAMES[$i]} 不校验标记串（传 - ：本版未变）"; continue; fi
  n_src=$(marks "$i" "$SRC/${NAMES[$i]}"); n_bin=$(marks "$i" "$BIN/${NAMES[$i]}")
  [ "$n_src" -ge 1 ] || { say "⛔ 构建产物 ${NAMES[$i]} 不含标记串（不是 ${NEW} 的构建？）"; exit 1; }
  [ "$n_bin" -eq 0 ] || { say "⛔ 现役 ${NAMES[$i]} 已含标记串 ${n_bin} 处——已经换过？"; exit 1; }
  say "前置：${NAMES[$i]} 构建产物标记串 ${n_src} 处 ｜ 现役 0 处"
done
REH=$(mktemp -d "${TMPDIR:-/tmp}/shutong-deploy-rehearsal.XXXXXX")
cp "$SRC/st-kernel" "$REH/rehearsal.new"; xattr -c "$REH/rehearsal.new"
codesign -f -s - "$REH/rehearsal.new" 2>&1 | sed "s#$REH/##" || true
codesign -v --strict "$REH/rehearsal.new"
[ "$(marks 0 "$REH/rehearsal.new")" = "$(marks 0 "$SRC/st-kernel")" ] || { say "⛔ 重签后标记串丢失"; exit 1; }
rm -rf "$REH"
say "前置：重签演练通过（验签 OK，标记串不丢）"
plutil -lint "$PLIST" >/dev/null
say "前置：plist 语法 OK ｜ 新版本 ${NEW}（desktop/Cargo.toml）｜ 备份目录 $BK"
if [ "$KEEP_RUNNING" -eq 1 ]; then
  say "前置：--keep-running——只补文件，不经手 launchd"
else
  say "前置：现役服务 → $(service_state)"
fi
[ "$APPLY" -eq 1 ] || { say "DRY-RUN：前置校验全部通过，未改动任何生产文件（加 --apply 执行）"; exit 0; }

TS=$(date +%Y%m%d-%H%M%S)
mkdir -p "$BK"
say "① 备份旧三件套 → $(backup_zip)"
if [ -f "$BIN/${NAMES[0]}" ] && [ -f "$BIN/${NAMES[1]}" ] && [ -f "$BIN/${NAMES[2]}" ]; then
  (cd "$BIN" && zip -q - "${NAMES[@]}") > "$(backup_zip)"
  unzip -l "$(backup_zip)" | tail -2 | sed 's/^ *//'
else
  say "  ⚠ 现役三件套不齐（BIN 被删过？）——无旧版可备份，本次失败时没有自动回滚；"
  say "    可从 $BK/deployed-*/ 或 desktop/target/release-unstripped/<版本>/ 取上一版手工恢复"
fi
if [ "$KEEP_RUNNING" -eq 0 ]; then
  say "② bootout"
  # 服务本就没加载时 bootout 会非零退出——不算错，下面的「已卸载」检查才是判据。
  # 卸载要等旧进程真正退出：内核里有没收住的任务线程时（取消只改状态、杀不掉线程）退出要好几秒，
  # 固定 sleep 2 会误判「仍在」而中止——服务随后照样卸载，内核却没人拉起。改为轮询，最多等 45 秒。
  "$LAUNCHCTL" bootout "$LABEL" 2>/dev/null || true
  i=0
  while "$LAUNCHCTL" print "$LABEL" >/dev/null 2>&1 && [ "$i" -lt 45 ]; do sleep 1; i=$((i+1)); done
  if "$LAUNCHCTL" print "$LABEL" >/dev/null 2>&1; then say "bootout 后 ${i}s 服务仍未卸载（旧内核进程没退出？稍后重跑 --apply）"; exit 1; fi
  say "  服务已卸载（等待 ${i}s）"
fi
say "③ 换三件套"
if ! swap_bin "$SRC"; then
  if no_rollback; then say "  ⛔ 换装失败且无自动回滚——按上面提示手工恢复"; exit 1; fi
  rollback "换装失败"; exit 1
fi
for i in 0 1 2; do
  [ "${MARKS[$i]}" = "-" ] && continue
  if [ "$(marks "$i" "$BIN/${NAMES[$i]}")" -lt 1 ]; then
    if no_rollback; then say "  ⛔ 落位件不含标记串——按上面提示手工恢复"; exit 1; fi
    rollback "落位件不含标记串"; exit 1
  fi
done
if [ "$KEEP_RUNNING" -eq 0 ]; then
  say "④ bootstrap + kickstart"
  if ! "$LAUNCHCTL" bootstrap "gui/$U" "$PLIST"; then
    if no_rollback; then say "  ⛔ bootstrap 失败且无自动回滚——人工介入"; exit 1; fi
    rollback "bootstrap 失败"; exit 1
  fi
  # bootstrap 已成功，KeepAlive 本就会拉起；kickstart 瞬时失败不否决，由健康检查裁决
  "$LAUNCHCTL" kickstart -k "$LABEL" 2>/dev/null || true
fi
say "⑤ 健康检查"
if ! health; then
  if no_rollback; then
    say "  ⛔ 内核未就绪且无自动回滚——文件已落位；内核若已停，launchd 约每 10 秒自行重试一次"
    exit 1
  fi
  "$LAUNCHCTL" print "$LABEL" | grep -E "state =|pid =|last exit|runs =" | tr -s '\t' ' ' || true
  rollback "健康检查未过"; exit 1
fi
say "⑥ 新部署件留档 → $(snapshot_dir)"
mkdir -p "$(snapshot_dir)"
for x in "${NAMES[@]}"; do cp "$BIN/$x" "$(snapshot_dir)/$x"; codesign -v --strict "$(snapshot_dir)/$x"; done
rotate
if [ "$KEEP_RUNNING" -eq 0 ]; then say "   现役服务 → $(service_state)"; fi
say "KERNEL_DEPLOY_OK version=$NEW old=$OLD ts=$TS ｜ 回滚材料：$(backup_zip)"
