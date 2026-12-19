#!/bin/bash
# ═══ 隔离环境验证标准环境 ═══
# 背景：多轮隔离环境验证（真 st-kernel + 临时 ST_HOME）曾污染生产凭据——未设
# ST_VAULT=0 时内核 kc_put 写真实登录钥匙串（shutong.cli_token/master ←
# k_bb…/k_mast…/FAKE_T…）、未设 ST_AUTH_MIRROR=0 时覆写 ~/.shutong/cli_token 镜像。
# 黑盒纪律靠 agent 自觉两次失守，本脚本把隔离环境固化为可 source 的标准动作。
#
# 用法（所有黑盒复测/黑盒验收必须 source 本脚本，禁止裸起测试内核）：
# source scripts/blackbox_env.sh
# blackbox_env_init # 建临时 ST_HOME + 导出隔离变量 + 选随机端口
# blackbox_kernel_start [内核二进制] # 起测试内核（默认 release/debug st-kernel），记 PID
# … 测试请求 …（$BLACKBOX_BASE 指向测试内核）
# blackbox_env_cleanup # 按 PID kill 内核（绝不 pkill -f）+ 删临时目录
#
# 自检（不起内核，可在任何机器跑）：
# bash scripts/blackbox_env.sh selftest
#
# 环境契约（init 后导出）：
# ST_HOME 临时目录（mktemp -d 于 TMPDIR 下）——数据/日志/隔离镜像全落此
# ST_KERNEL_DB $ST_HOME/kernel.db
# ST_VAULT=0 禁钥匙串（belt and suspenders：内核 G1 已按「ST_HOME 落临时目录」
# 隐式禁用，此处显式声明覆盖 st-cli 等旁路进程）
# ST_AUTH_MIRROR=0 禁写 ~/.shutong/cli_token 真镜像（同上双保险）
# ST_KERNEL_PORT 随机空闲端口（20000-39999 探活选取）
# ST_KERNEL_BIND 127.0.0.1（只回环，绝不对外）
# BLACKBOX_DIR 本次黑盒工作目录（ST_HOME/PID 文件/内核日志都在内）
# BLACKBOX_PID_FILE 内核 PID 文件；BLACKBOX_BASE=http://127.0.0.1:$PORT

set -u

# 黑盒环境初始化：建目录/导出变量/选端口。重复调用=重建新环境（旧环境须先 cleanup）。
blackbox_env_init() {
  local tmp_root="${TMPDIR:-/tmp}"
  # 去尾斜杠归一（mktemp 前缀拼接）
  tmp_root="${tmp_root%/}"
  BLACKBOX_DIR="$(mktemp -d "$tmp_root/st-blackbox.XXXXXX")" || {
    echo "blackbox_env: mktemp 失败（$tmp_root 不可写？）" >&2; return 1; }
  export ST_HOME="$BLACKBOX_DIR/home"
  export ST_KERNEL_DB="$ST_HOME/kernel.db"
  export ST_VAULT=0
  export ST_AUTH_MIRROR=0
  export ST_KERNEL_BIND=127.0.0.1
  mkdir -p "$ST_HOME"
  # 随机空闲端口：从随机基址起最多探 100 个（nc -z 探活，占用即跳过）
  local port=$(( (RANDOM % 20000) + 20000 )) i=0
  while [ $i -lt 100 ]; do
    if ! nc -z 127.0.0.1 "$port" 2>/dev/null; then break; fi
    port=$(( port + 1 )); i=$(( i + 1 ))
  done
  export ST_KERNEL_PORT=$port
  export BLACKBOX_PID_FILE="$BLACKBOX_DIR/kernel.pid"
  export BLACKBOX_BASE="http://127.0.0.1:$port"
  echo "blackbox_env: ST_HOME=$ST_HOME"
  echo "blackbox_env: 端口=${port} 基址=${BLACKBOX_BASE}（ST_VAULT=0 ST_AUTH_MIRROR=0 已导出）"
}

# 起测试内核：默认找 ${CARGO_TARGET_DIR:-<repo>/target}/{release,debug}/st-kernel；记 PID 到
# BLACKBOX_PID_FILE；等 /api/auth/status 就绪（最多 20s）。
# 停止只按 PID kill（blackbox_env_cleanup / blackbox_kernel_stop）——红线：
# 禁止 pkill -f（避免影响其他实例）。
blackbox_kernel_start() {
  [ -n "${BLACKBOX_DIR:-}" ] || { echo "blackbox_env: 先 blackbox_env_init" >&2; return 1; }
  local bin="${1:-}"
  if [ -z "$bin" ]; then
    local target_dir="${CARGO_TARGET_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")/.." && pwd)/target}"
    case "$target_dir" in
      /*) ;;
      *) target_dir="$(pwd)/$target_dir" ;;
    esac
    for cand in \
      "$target_dir/release/st-kernel" \
      "$target_dir/debug/st-kernel"; do
      if [ -x "$cand" ]; then bin="$cand"; break; fi
    done
  fi
  [ -n "$bin" ] && [ -x "$bin" ] || { echo "blackbox_env: 未找到 st-kernel 二进制（可显式传参）" >&2; return 1; }
  # 须带 serve 子命令——裸启走用法分支 exit 2，
  # 标准环境黑盒 100% 起不来，并会诱导使用者绕过脚本裸起内核。
  "$bin" serve > "$BLACKBOX_DIR/kernel.log" 2>&1 &
  local pid=$!
  echo "$pid" > "$BLACKBOX_PID_FILE"
  # 就绪探测：/api/auth/status 可达即认为服务已起（最多 20s）
  local i=0
  while [ $i -lt 40 ]; do
    if curl -sf -o /dev/null "$BLACKBOX_BASE/api/auth/status" 2>/dev/null; then
      echo "blackbox_env: 测试内核已就绪（PID ${pid}，${BLACKBOX_BASE}）"
      return 0
    fi
    kill -0 "$pid" 2>/dev/null || { echo "blackbox_env: 内核启动即退出，见 $BLACKBOX_DIR/kernel.log" >&2; return 1; }
    sleep 0.5; i=$(( i + 1 ))
  done
  echo "blackbox_env: 内核 20s 未就绪（PID $pid 存活），日志：$BLACKBOX_DIR/kernel.log" >&2
  return 1
}

# 停测试内核（按 PID 文件，绝不过模式匹配杀进程）。
blackbox_kernel_stop() {
  [ -n "${BLACKBOX_PID_FILE:-}" ] && [ -f "$BLACKBOX_PID_FILE" ] || return 0
  local pid; pid="$(cat "$BLACKBOX_PID_FILE" 2>/dev/null)" || return 0
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null
    local i=0
    while [ $i -lt 20 ]; do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; i=$(( i + 1 )); done
    kill -0 "$pid" 2>/dev/null && kill -9 "$pid" 2>/dev/null
    echo "blackbox_env: 测试内核已停（PID ${pid}）"
  fi
  rm -f "$BLACKBOX_PID_FILE"
}

# 收尾：停内核 + 删黑盒工作目录。删目录前校验路径确在系统临时树下（防
# BLACKBOX_DIR 被意外改指真实目录时 rm -rf 酿祸）。
blackbox_env_cleanup() {
  blackbox_kernel_stop
  if [ -n "${BLACKBOX_DIR:-}" ]; then
    local tmp_root="${TMPDIR:-/tmp}"; tmp_root="${tmp_root%/}"
    case "$BLACKBOX_DIR" in
      "$tmp_root"/st-blackbox.*|/tmp/st-blackbox.*)
        rm -rf "$BLACKBOX_DIR" && echo "blackbox_env: 已清理 $BLACKBOX_DIR" ;;
      *)
        echo "blackbox_env: BLACKBOX_DIR 不在临时树下，跳过删除（人工确认：${BLACKBOX_DIR}）" >&2 ;;
    esac
  fi
}

# selftest：不起内核，验证环境契约（隔离变量/临时树归属/端口探活机制/PID 文件可写）。
blackbox_selftest() {
  blackbox_env_init || return 1
  local fail=0
  [ "${ST_VAULT:-}" = "0" ] || { echo "FAIL: ST_VAULT=0 未导出"; fail=1; }
  [ "${ST_AUTH_MIRROR:-}" = "0" ] || { echo "FAIL: ST_AUTH_MIRROR=0 未导出"; fail=1; }
  local st="${TMPDIR:-/tmp}"; st="${st%/}"   # macOS TMPDIR 带尾斜杠，归一后再匹配
  case "$ST_HOME" in
    "$st"/*|/tmp/*) : ;;
    *) echo "FAIL: ST_HOME 不在临时树下：$ST_HOME"; fail=1 ;;
  esac
  [ "${ST_KERNEL_BIND:-}" = "127.0.0.1" ] || { echo "FAIL: ST_KERNEL_BIND 须为 127.0.0.1"; fail=1; }
  [ "${ST_KERNEL_PORT:-0}" -ge 1024 ] 2>/dev/null || { echo "FAIL: ST_KERNEL_PORT 非法"; fail=1; }
  [ -d "$BLACKBOX_DIR" ] || { echo "FAIL: BLACKBOX_DIR 不存在"; fail=1; }
  echo $$ > "$BLACKBOX_PID_FILE" 2>/dev/null || { echo "FAIL: PID 文件不可写"; fail=1; }
  rm -f "$BLACKBOX_PID_FILE"
  if [ "$fail" = "0" ]; then
    echo "selftest PASS：隔离变量/临时树归属/回环绑定/端口/PID 文件全部就绪"
    blackbox_env_cleanup
    return 0
  fi
  blackbox_env_cleanup
  return 1
}

# 直跑形态：bash scripts/blackbox_env.sh selftest（source 形态不触发）
if [ "${BASH_SOURCE[0]:-}" = "$0" ]; then
  case "${1:-}" in
    selftest) blackbox_selftest ;;
    *) sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//' ;;
  esac
fi
