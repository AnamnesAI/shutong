#!/bin/bash
# 内核标准输出日志瘦身：当 /tmp/shutong.kernel.log 超过 LIMIT 时就地只保留最近 KEEP 字节。
#
# 适用场景：由 launchd 重定向的 stdout/stderr 日志不会自动轮转；内核自身的结构化日志
# ~/.shutong/logs/kernel.log 已有内置轮转，不受本脚本影响。
#
# 实现说明：先把尾部写入临时文件，再清空原文件并写回，使原有 inode 保持不变，
# 正在以追加模式写入的内核句柄无需重启即可继续生效。
#
# 调度方式：可配合 cron 或 macOS launchd 定时代理定期执行。
# 手动执行：bash scripts/rotate_kernel_log.sh
# 退出码：0 = 不用瘦身或已瘦身；1 = 出错（出错时文件没动，或写回中断——见提示）。
# 依赖：bash 3.2+、stat、tail、cat、mktemp。
# 测试时可用环境变量覆盖：ST_KERNEL_LOG（默认 /tmp/shutong.kernel.log）、
# ST_LOG_LIMIT_MB（默认 64）、ST_LOG_KEEP_MB（默认 16）。
set -u
LOG="${ST_KERNEL_LOG:-/tmp/shutong.kernel.log}"
LIMIT_MB="${ST_LOG_LIMIT_MB:-64}"
KEEP_MB="${ST_LOG_KEEP_MB:-16}"
LIMIT=$((LIMIT_MB * 1024 * 1024))
KEEP=$((KEEP_MB * 1024 * 1024))

[ -f "$LOG" ] || exit 0                                   # 没有这个文件：无事可做
if [ -L "$LOG" ]; then
  echo "⛔ ${LOG} 是符号链接，不动" >&2
  exit 1
fi
size=$(stat -f%z "$LOG" 2>/dev/null) || { echo "⛔ 读不到 ${LOG} 的大小" >&2; exit 1; }
[ "$size" -gt "$LIMIT" ] || exit 0                        # 没超限：不动

tmp=$(mktemp "${LOG}.trim.XXXXXX") || { echo "⛔ 建不了临时文件" >&2; exit 1; }
if ! tail -c "$KEEP" "$LOG" > "$tmp"; then
  rm -f "$tmp"
  echo "⛔ ${LOG}：读尾部失败，文件没动" >&2
  exit 1
fi
if ! cat "$tmp" > "$LOG"; then
  rm -f "$tmp"
  echo "⛔ ${LOG}：写回失败（磁盘满？），文件可能不完整" >&2
  exit 1
fi
rm -f "$tmp"
echo "$(date '+%F %T') ${LOG}：${size} → $(stat -f%z "$LOG") 字节（上限 ${LIMIT_MB}M，只留最近 ${KEEP_MB}M）"
exit 0
