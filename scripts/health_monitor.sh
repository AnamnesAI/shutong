#!/bin/bash
# 书童健康探活 → 异常写入本地告警日志（可配合 cron / launchd 定时调用）
#
# 主探测：127.0.0.1:8431/api/v2/health/metrics（带机器 CLI 令牌）。
# 令牌缺失或轮换窗口内降级探测鉴权豁免面 /api/auth/status（liveness 语义）。
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
KERNEL_URL="${ST_KERNEL_URL:-http://127.0.0.1:${ST_KERNEL_PORT:-8431}}"
URL="${KERNEL_URL}/api/v2/health/metrics"
FALLBACK_URL="${KERNEL_URL}/api/auth/status"
TOKEN_FILE="$HOME/.shutong/cli_token"
STATE_FILE="$ROOT/data/.health-state"
ALERT_DIR="${ST_ALERT_DIR:-$HOME/.shutong/alerts}"
mkdir -p "$ALERT_DIR" "$(dirname "$STATE_FILE")"

probe() {  # $1=URL；有令牌则附 x-shutong-key（令牌只进 curl 头，绝不回显）
    if [ -f "$TOKEN_FILE" ]; then
        curl -s -o /dev/null -w "%{http_code}" --max-time 10 \
            -H "x-shutong-key: $(cat "$TOKEN_FILE")" "$1" 2>/dev/null
    else
        curl -s -o /dev/null -w "%{http_code}" --max-time 10 "$1" 2>/dev/null
    fi
}

HTTP_CODE=$(probe "$URL")
if [ "$HTTP_CODE" != "200" ]; then
    # 主探测未过（令牌缺失/轮换窗口/真故障）→ 再探鉴权豁免面；豁免面 200 说明内核
    # 活着（liveness 语义），不因凭据问题误报宕机。
    FB_CODE=$(curl -s -o /dev/null -w "%{http_code}" --max-time 10 "$FALLBACK_URL" 2>/dev/null)
    [ "$FB_CODE" = "200" ] && HTTP_CODE=200
fi
PREV_STATE=$(cat "$STATE_FILE" 2>/dev/null || echo "ok")

if [ "$HTTP_CODE" = "200" ]; then
    if [ "$PREV_STATE" = "down" ]; then
        echo "✅ 书童服务已恢复 ($(date '+%H:%M'))" >> "$ALERT_DIR/health-alerts.log"
    fi
    echo "ok" > "$STATE_FILE"
else
    if [ "$PREV_STATE" != "down" ]; then
        echo "🔴 书童服务异常 health_metrics=$HTTP_CODE ($(date '+%H:%M')) 请: launchctl kickstart -k gui/$(id -u)/shutong.kernel" >> "$ALERT_DIR/health-alerts.log"
    fi
    echo "down" > "$STATE_FILE"
fi

# 日志超过 50 行截断
tail -50 "$ALERT_DIR/health-alerts.log" > "$ALERT_DIR/health-alerts.tmp" 2>/dev/null && \
    mv "$ALERT_DIR/health-alerts.tmp" "$ALERT_DIR/health-alerts.log"
