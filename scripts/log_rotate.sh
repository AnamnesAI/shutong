#!/bin/bash
# 书童日志轮转：保留7天，超10MB截断
# 扫描目录改 data/logs/（内核日志真位置，log.rs:14
# data_file("logs/kernel.log")——原扫仓根 logs/ 空目录致日志永不轮转）；路径改脚本
# 自身位置推导。
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LOG_DIR="$ROOT/data/logs"
MAX_AGE_DAYS=7
MAX_SIZE=$((10*1024*1024))

find "$LOG_DIR" -name "*.log" -type f 2>/dev/null | while read f; do
    # 按天数清理
    find "$f" -mtime +${MAX_AGE_DAYS} -delete 2>/dev/null
    # 超大文件截断（保留最后1000行）
    size=$(stat -f%z "$f" 2>/dev/null || echo 0)
    if [ "$size" -gt "$MAX_SIZE" ]; then
        tail -1000 "$f" > "$f.tmp" && mv "$f.tmp" "$f"
    fi
done

# 旧备份清理（保留7份）
cd "$ROOT/backups" 2>/dev/null && \
    ls -t *.zip 2>/dev/null | tail -n +8 | xargs rm -f 2>/dev/null
echo "rotate done $(date)"
