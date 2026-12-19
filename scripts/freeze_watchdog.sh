#!/bin/bash
# 书童内核冻结监测。定期检查锁探针的连续告警，默认只采集诊断信息。
#
# 判定（只读 data/logs/kernel.log 主文件尾部，含轮转无需关心 kernel.log.1）：
# tail -1000 kernel.log → 取 "scope":"lock-probe" 且含 RESIDENT_FLAT 的行 →
# 按 #tid（如 tokio-rt-worker#11）分组 → 同一 tid 连续 ≥3 条
# 且首末时间差 >120s（60s 冷却递增序列）且末条告警距今 ≤600s（活动性：
# 冻结期间 lock-probe 持续写入主文件；末条过旧视为历史序列，防止进程重启后
# 旧告警反复误触发）→ 判冻结。
# 时间差只做同日志内相对比较，与机器时区无关。
#
# 动作（默认全留证、不重启）：
# ① sample <pid> 5 → data/backups/freeze-sample-<ts>.txt
# ② tail -200 kernel.log → data/backups/freeze-log-<ts>.log
# ③ macOS 通知（osascript display notification）
# ④ 追加一行冻结事件到 data/logs/freeze-watchdog.log
# 自动重启默认关：仅 ST_FREEZE_AUTORESTART=1 时执行
# launchctl kickstart -k gui/$(id -u)/shutong.kernel，并在事件行标注「已自动重启」。
# 冻结持续期间每 5 分钟会重复留证一次（证据累积是有意行为）。
#
# 逃生口：
# 停用监测：launchctl bootout gui/$(id -u)/com.shutong.freeze-watchdog 并删
# ~/Library/LaunchAgents/com.shutong.freeze-watchdog.plist
# 关自动重启：去掉 plist 里 ST_FREEZE_AUTORESTART（默认就是关）。
# 本脚本无冻结时零输出、退出码 0；不在 data/ 下写任何东西，除非真实判冻结。
#
# 安装法（维护者）：
# 见同目录 com.shutong.freeze-watchdog.plist 模板头部注释。
#
# 自检：./freeze_watchdog.sh --selftest
# 用合成日志验证判定正/负两态，全程只写 /tmp，零生产写。
#
# 平台：macOS（依赖 BSD date、sample、osascript、launchctl）。

set -u

WD_TMPDIR=""   # 临时目录（全局：EXIT trap 触发时函数局部变量已出作用域）
cleanup() { [ -n "$WD_TMPDIR" ] && python3 -c 'import shutil,sys; shutil.rmtree(sys.argv[1])' "$WD_TMPDIR" ; return 0; }
trap cleanup EXIT

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# 迁正兼容：ST_HOME env 优先 → ~/.shutong 存在探针 →
# 旧 repo data/ 回退。watchdog plist 不设 env、本体不动（不动清单），探针序保证：
# 迁移前=旧路径（行为不变）；迁移后自动读新家日志，阶段 C 删源后仍正确。
if [ -n "${ST_HOME:-}" ]; then ST_DATA="$ST_HOME"
elif [ -d "$HOME/.shutong" ]; then ST_DATA="$HOME/.shutong"
else ST_DATA="$ROOT/data"; fi
# 补审低-3：ST_DATA 不存在时告警而非静默空转（监测工具的坏失败模式）
[ -d "$ST_DATA" ] || echo "⚠ freeze-watchdog: ST_DATA 不存在，本次巡检将空转: $ST_DATA" >&2
KERNEL_LOG="$ST_DATA/logs/kernel.log"
BACKUP_DIR="$ST_DATA/backups"
EVENT_LOG="$ST_DATA/logs/freeze-watchdog.log"
SERVICE_LABEL="shutong.kernel"

TAIL_N=1000        # 故障排查：tail -1000 内机判
MIN_LINES=3        # 同一 tid 连续 ≥3 条
MIN_SPAN_S=120     # 首末时间差 >120s（严格大于）
MAX_GAP_S=180      # 相邻两条间隔超过此值视为同一持有序列已断开（60s 节奏的 3 倍余量）
FRESH_S=600        # 末条告警距今 ≤600s 才视为活动冻结

# 基础工具

# ISO ts（2000-01-01T00:00:00.000000+08:00）→ epoch 秒。
# 去掉小数与时区按本地时间解析：同一日志内所有行时区一致，相对差值不受影响。
to_epoch() {
    LC_ALL=C date -j -f "%Y-%m-%dT%H:%M:%S" "${1%%.*}" "+%s" 2>/dev/null
}

# 内核进程 pid：launchd 为准，pgrep 兜底（-x 精确匹配二进制名，避免误中监控脚本自身）
kernel_pid() {
    local p
    p=$(launchctl print "gui/$(id -u)/$SERVICE_LABEL" 2>/dev/null \
        | LC_ALL=C sed -n 's/^[[:space:]]*pid = \([0-9][0-9]*\).*/\1/p' | head -1)
    if [ -z "$p" ]; then
        p=$(pgrep -x st-kernel 2>/dev/null | head -1)
    fi
    printf '%s' "$p"
}

# 判定管道

# extract_rows <logfile> <workdir>
# logfile 尾部 → lock-probe + RESIDENT_FLAT + 已核实格式（G1 文案：
# "msg":"RESIDENT_FLAT 持有 <N>s+ by <线程名>#<tid>"）的行 →
# 写 <workdir>/rows.tsv：tid|hold|epoch（竖线分隔，字段本身不含 |）
extract_rows() {
    local logf="$1" work="$2" raw="$2/rows.raw"

    [ -r "$logf" ] || return 0
    tail -n "$TAIL_N" "$logf" 2>/dev/null \
        | LC_ALL=C grep -F '"scope":"lock-probe"' \
        | LC_ALL=C grep -F 'RESIDENT_FLAT' \
        | LC_ALL=C grep -E '"msg":"RESIDENT_FLAT 持有 [0-9]+s\+ by [A-Za-z0-9_-]+#[0-9]+"' \
        > "$raw" || return 0
    [ -s "$raw" ] || return 0

    # tid 与 hold 一条 sed，ts 单独一条（与字段顺序无关），行数必然一一对应
    LC_ALL=C sed -n -E 's/.*"msg":"RESIDENT_FLAT 持有 ([0-9]+)s\+ by ([A-Za-z0-9_-]+)#([0-9]+)".*/\2#\3|\1/p' "$raw" > "$work/rows.a"
    LC_ALL=C sed -n -E 's/.*"ts":"([^"]*)".*/\1/p' "$raw" > "$work/rows.b"

    paste -d '|' "$work/rows.a" "$work/rows.b" \
        | while IFS='|' read -r tid hold ts; do
            ep=$(to_epoch "$ts")
            [ -n "$ep" ] || continue
            printf '%s|%s|%s\n' "$tid" "$hold" "$ep"
        done > "$work/rows.tsv"
}

# scan_rows < rows.tsv [env: SCAN_NOW] → 冻结时输出 "tid span hold"，否则空
# 同 tid 分组保序；相邻间隔 >MAX_GAP_S 断开序列；序列 ≥MIN_LINES 且
# 首末差 >MIN_SPAN_S 记为命中（取最新命中）；SCAN_NOW>0 时加活动性门槛。
scan_rows() {
    awk -F'|' -v ml="$MIN_LINES" -v ms="$MIN_SPAN_S" -v gm="$MAX_GAP_S" -v now="${SCAN_NOW:-0}" '
    {
        tid=$1; hold=$2+0; ep=$3+0
        if (tid != curt) { curt=tid; n=0 }
        if (n > 0 && ep - lastep > gm) { n=0 }
        if (n == 0) { first=ep; n=1 } else { n++ }
        lastep=ep
        if (n >= ml && lastep - first > ms) {
            if (now <= 0 || now - lastep <= ENVIRON["FRESH_S"] + 0) {
                found=1; ftid=tid; fspan=lastep-first; fhold=hold
            }
        }
    }
    END { if (found) printf "%s %d %d\n", ftid, fspan, fhold }
    '
}

# scan_log <logfile> <workdir>：输出同 scan_rows
scan_log() {
    extract_rows "$1" "$2"
    [ -f "$2/rows.tsv" ] || return 0   # 无匹配行时 rows.tsv 不生成 → 无冻结
    scan_rows < "$2/rows.tsv"
}

# 动作

do_actions() {
    local ftid="$1" fspan="$2" fhold="$3"
    local ts tag pid sample_file tail_file restart_tag sample_tag

    ts=$(date "+%Y%m%d-%H%M%S")
    tag=$(date "+%Y-%m-%dT%H:%M:%S%z")
    mkdir -p "$BACKUP_DIR" "$(dirname "$EVENT_LOG")"

    # ① 现场栈采样（5s）
    sample_tag="none"
    pid=$(kernel_pid)
    if [ -n "$pid" ]; then
        sample_file="$BACKUP_DIR/freeze-sample-$ts.txt"
        sample "$pid" 5 > "$sample_file" 2>&1
        sample_tag="$sample_file"
    fi

    # ② 冻结窗口日志留证
    tail_file="$BACKUP_DIR/freeze-log-$ts.log"
    tail -n 200 "$KERNEL_LOG" > "$tail_file" 2>/dev/null

    # ④ 自动重启（默认关）——sample 耗时 5s，重启前二次检锁防止并发打断刚启动的升级
    restart_tag="0"
    if [ "${ST_FREEZE_AUTORESTART:-}" = "1" ]; then
        if upgrade_lock_active "$ST_DATA/backups/upgrades/.upgrade.lock"; then
            printf '%s skip reason=upgrade_lock_active_before_restart\n' "$(date +%Y-%m-%dT%H:%M:%S)" >> "$EVENT_LOG" 2>/dev/null || true
        else
            launchctl kickstart -k "gui/$(id -u)/$SERVICE_LABEL" >/dev/null 2>&1
            restart_tag="1"
        fi
    fi

    # ⑤ 事件行
    printf '%s freeze tid=%s span=%ss hold=%ss sample=%s tail=%s autorestart=%s%s\n' \
        "$tag" "$ftid" "$fspan" "$fhold" "$sample_tag" "$tail_file" \
        "$restart_tag" "$([ "$restart_tag" = "1" ] && printf ' 已自动重启')" \
        >> "$EVENT_LOG"

    # ③ macOS 通知
    local note="书童冻结已采样留证 $ftid 持有≈${fhold}s"
    # bash 3.2 坑：$note 后紧贴全角字符会被并进变量名（set -u 报 unbound），必须用 ${note}
    [ "$restart_tag" = "1" ] && note="${note}（已自动重启）"
    osascript -e "display notification \"$note\" with title \"shutong 内核冻结\"" >/dev/null 2>&1

    # 手跑时的可见摘要（launchd 下进 StandardOutPath）
    echo "$tag freeze tid=$ftid span=${fspan}s hold=${fhold}s sample=$sample_tag tail=$tail_file autorestart=$restart_tag"
}

# Return 0 when an active, unexpired upgrade lock exists (live PID).
upgrade_lock_active() {
    local lock_file="${1:-$ST_DATA/backups/upgrades/.upgrade.lock}"
    [ -f "$lock_file" ] || return 1
    python3 - "$lock_file" <<'PY' 2>/dev/null
import json, os, sys, time
try:
    with open(sys.argv[1], encoding="utf-8") as f:
        info = json.load(f)
    pid = int(info.get("pid", 0))
    expires_at = float(info.get("expires_at", 0))
    if pid <= 0 or expires_at <= time.time():
        sys.exit(1)
    os.kill(pid, 0)
    sys.exit(0)
except PermissionError:
    sys.exit(0)
except Exception:
    sys.exit(1)
PY
}

# 主流程

main() {
    local work freeze
    if upgrade_lock_active "$ST_DATA/backups/upgrades/.upgrade.lock"; then
        if [ -d "$(dirname "$EVENT_LOG")" ]; then
            printf '%s skip reason=upgrade_lock_active\n' "$(date +%Y-%m-%dT%H:%M:%S)" >> "$EVENT_LOG" 2>/dev/null || true
        fi
        exit 0
    fi
    work=$(mktemp -d "${TMPDIR:-/tmp}/shutong-freeze-wd.XXXXXX") || exit 0
    WD_TMPDIR="$work"

    [ -r "$KERNEL_LOG" ] || exit 0
    SCAN_NOW="$(date +%s)" FRESH_S="$FRESH_S" scan_log "$KERNEL_LOG" "$work" > "$work/freeze"
    freeze=$(cat "$work/freeze")
    [ -n "$freeze" ] || exit 0

    # shellcheck disable=SC2086
    do_actions $freeze
    exit 0
}

# 自检

selftest() {
    local td fails=0
    td=$(mktemp -d /tmp/shutong-freeze-selftest.XXXXXX) || exit 1
    WD_TMPDIR="$td"

    # 夹具：合成的锁探针告警，覆盖两个线程名称格式 ----
    local G1A G1B G1C T66 NAT
    G1A='{"level":"warn","msg":"RESIDENT_FLAT 持有 61s+ by tokio-rt-worker#11","scope":"lock-probe","ts":"2000-01-01T00:00:00.000000+08:00"}'
    G1B='{"level":"warn","msg":"RESIDENT_FLAT 持有 122s+ by tokio-rt-worker#11","scope":"lock-probe","ts":"2000-01-01T00:01:01.000000+08:00"}'
    G1C='{"level":"warn","msg":"RESIDENT_FLAT 持有 182s+ by tokio-rt-worker#11","scope":"lock-probe","ts":"2000-01-01T00:02:01.000000+08:00"}'
    # 单行样例（持有 66s+ by tokio-rt-worker#11）
    T66='{"level":"warn","msg":"RESIDENT_FLAT 持有 66s+ by tokio-rt-worker#11","scope":"lock-probe","ts":"2000-01-01T00:01:00.000000+08:00"}'
    NAT='{"level":"warn","msg":"RESIDENT_FLAT 持有 12s+ by native-job-1#12","scope":"lock-probe","ts":"2000-01-01T00:03:00.000000+08:00"}'

    printf '%s\n%s\n%s\n' "$G1A" "$G1B" "$G1C" > "$td/g1_pos.log"      # 正态：3 条同 tid ≈60s 间隔，span=121s
    printf '%s\n%s\n' "$G1A" "$G1B" > "$td/neg_two.log"                # 负态：只有 2 条
    printf '%s\n%s\n%s\n' \
        '{"level":"warn","msg":"RESIDENT_FLAT 持有 5s+ by tokio-rt-worker#7","scope":"lock-probe","ts":"2000-01-01T03:00:00.000000+08:00"}' \
        '{"level":"warn","msg":"RESIDENT_FLAT 持有 66s+ by tokio-rt-worker#7","scope":"lock-probe","ts":"2000-01-01T03:01:00.000000+08:00"}' \
        '{"level":"warn","msg":"RESIDENT_FLAT 持有 126s+ by tokio-rt-worker#7","scope":"lock-probe","ts":"2000-01-01T03:02:00.000000+08:00"}' \
        > "$td/neg_span.log"                                           # 负态：3 条但首末差恰 120s（不 >120）
    printf '%s\n%s\n%s\n' \
        '{"level":"warn","msg":"RESIDENT_FLAT 持有 5s+ by tokio-rt-worker#11","scope":"lock-probe","ts":"2000-01-01T03:00:00.000000+08:00"}' \
        '{"level":"warn","msg":"RESIDENT_FLAT 持有 66s+ by tokio-rt-worker#8","scope":"lock-probe","ts":"2000-01-01T03:01:00.000000+08:00"}' \
        '{"level":"warn","msg":"RESIDENT_FLAT 持有 126s+ by tokio-rt-worker#9","scope":"lock-probe","ts":"2000-01-01T03:02:00.000000+08:00"}' \
        > "$td/neg_tid.log"                                            # 负态：3 条但分属 3 个 tid

    check() { # <名> <期望> <实际>
        if [ "$2" = "$3" ]; then
            echo "PASS: $1"
        else
            echo "FAIL: $1 期望[$2] 实际[$3]"; fails=$((fails+1))
        fi
    }
    rows_key() { LC_ALL=C awk -F'|' '{print $1"|"$2}' "$1"; }
    scan() { # <file> [now] —— now=0 关闭活动性门槛（自检夹具时间固定）
        local w; w=$(mktemp -d "$td/w.XXXXXX")
        SCAN_NOW="${2:-0}" FRESH_S="$FRESH_S" scan_log "$1" "$w"
    }

    # 1. tid/hold 提取正则 匹配合成告警（含 66s+ 样例、native-job 变体） ----
    printf '%s\n' "$T66" > "$td/one66.log"; mkdir -p "$td/e1"; extract_rows "$td/one66.log" "$td/e1"
    check "tid提取-单行样例(66s+ tokio-rt-worker#11)" "tokio-rt-worker#11|66" "$(rows_key "$td/e1/rows.tsv")"

    printf '%s\n' "$NAT" > "$td/oneNat.log"; mkdir -p "$td/e2"; extract_rows "$td/oneNat.log" "$td/e2"
    check "tid提取-native-job变体" "native-job-1#12|12" "$(rows_key "$td/e2/rows.tsv")"

    # 2. 判定正态：三条合成告警（span 121s > 120s，now 关闭） ----
    check "正态-G1三条同tid触发" "tokio-rt-worker#11 121 182" "$(scan "$td/g1_pos.log" 0)"

    # 3. 判定负态 ----
    check "负态-仅2条不触发" "" "$(scan "$td/neg_two.log" 0)"
    check "负态-3条但span恰120s不触发" "" "$(scan "$td/neg_span.log" 0)"
    check "负态-3条分属不同tid不触发" "" "$(scan "$td/neg_tid.log" 0)"

    # 4. 活动性门槛：末条 600s 内触发、601s 前不触发（防历史序列误报） ----
    local base; base=$(LC_ALL=C date -j -f "%Y-%m-%dT%H:%M:%S" "2000-01-01T00:02:01" "+%s")
    check "活动性-末条距今600s仍触发" "tokio-rt-worker#11 121 182" "$(scan "$td/g1_pos.log" $((base + 600)))"
    check "活动性-末条距今601s判历史不触发" "" "$(scan "$td/g1_pos.log" $((base + 601)))"

    # 5. .upgrade.lock silence check (active vs stale) ----
    local now_ep; now_ep=$(date +%s)
    printf '{"pid":%s,"owner":"test","operation":"apply","restore_point_id":"rp","started_at":%s,"expires_at":%s}\n' \
        "$$" "$now_ep" "$((now_ep + 300))" > "$td/active.lock"
    if upgrade_lock_active "$td/active.lock"; then check "upgrade-lock-active" "yes" "yes"; else check "upgrade-lock-active" "yes" "no"; fi
    printf '{"pid":999999,"owner":"old","operation":"apply","restore_point_id":"rp","started_at":1,"expires_at":2}\n' \
        > "$td/stale.lock"
    if upgrade_lock_active "$td/stale.lock"; then check "upgrade-lock-stale" "no" "yes"; else check "upgrade-lock-stale" "no" "no"; fi

    echo "----------------------------------------"
    if [ "$fails" -eq 0 ]; then
        echo "selftest: 全部通过"
        return 0
    fi
    echo "selftest: $fails 项失败"
    return 1
}

# 入口

if [ "${1:-}" = "--selftest" ]; then
    selftest
    exit $?
fi

main
