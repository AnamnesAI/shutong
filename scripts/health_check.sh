#!/bin/bash
# 书童一键巡检
# 背景：health_monitor.sh 只探内核存活——月度评测断档两个月、图谱停摆六周、
# 模型 Key 失效三夜，均无信号。本脚本一键巡检 6 组共 9 项：
# 1 内核存活 GET /api/v2/health/metrics（带令牌），非 200 再探鉴权豁免面
# 2 launchd 代理 5 个 label 的加载态 / state / last exit code
# 3 月度评测趋势 docs/eval-trend.jsonl 末条月度 date 行距今 ≤ 35 天
# 4a 模型失败快信号 /api/v2/llm/health 的 last_failure 近 24h 且晚于 API last_success
# （接口非 200 → WARN；旧内核响应无 last_failure 键 → OK 并注明「不登记模型失败」）
# 4a'模型失败日志兜底 kernel.log(.1) 末条 scope=llm warn 行 vs 末条「云 LLM 调用恢复」行
# 4b 模型零成功 近 72h llm_usage 为 0 而夜间链 refresh_kernel 照常完成 ≥ 2
# 5 图谱新鲜度 收件箱顶层 *.md 多于 kg_ledger 完成行，且完成行停更 > 3 天
# 5b 图谱批量失败 kg_ledger 近 24h failed 行 ≥ 50 → WARN（整轮全败被按文件记账）
# 6 磁盘余量 $HOME 所在卷 < 8GB → WARN；< 3GB → FAIL
# 退出码：无 FAIL → 0（允许 WARN）；任一 FAIL → 1。末行汇总「巡检结果：通过 N ｜ 警告 M ｜ 失败 K」。
#
# 纪律：
# /bin/bash 3.2 兼容：set -u；变量后紧跟非 ASCII 一律 ${var}；不用关联数组/mapfile/date -d。
# 路径由脚本位置与 $HOME 推导，不硬编码 /Users/...；收件箱缺省 = 数据目录的上级/corpus/inbox
# （与内核 corpus_inbox_dir 同款推导，覆盖 ST_HEALTH_HOME 时随之移动）。
# 令牌只经标准输入进 curl 配置（-K - 的 header 行），不进命令行参数（ps 不可见）、绝不回显；
# 令牌缺失时跳过需鉴权的检查并记 WARN，不算 FAIL（health_monitor.sh 同款降级口径）。
# 读库先走 sqlite3 "file:<路径>?mode=ro"（SQL 层只读的常规连接：WAL 一致性读，看得到尚未
# checkpoint 的已提交行；读者不阻塞内核写入）；打不开再降级 "file:<路径>?immutable=1" 快照读
# （库目录不可写 / 需恢复时仍可读，但看不到 WAL 内未落盘的行）；malformed 重试 3 次仍失败
# → WARN「库读取失败，跳过」。
# 时间比较一律 epoch；RFC3339 末尾 +00:00 / Z 按 UTC 解析，否则按本地时间解析。
# 任一检查内部出错不中断脚本（子命令 || true / if 收口；grep -c 零命中 rc=1 已兜）。
#
# 自测注入覆盖项：ST_HEALTH_HOME / ST_KERNEL_URL / ST_HEALTH_INBOX / ST_HEALTH_TREND
# 用法：bash scripts/health_check.sh

set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

ST_HEALTH_HOME="${ST_HEALTH_HOME:-${HOME}/.shutong}"
ST_KERNEL_URL="${ST_KERNEL_URL:-http://127.0.0.1:8431}"
ST_HEALTH_INBOX="${ST_HEALTH_INBOX:-$(dirname "${ST_HEALTH_HOME}")/corpus/inbox}"
ST_HEALTH_TREND="${ST_HEALTH_TREND:-${ROOT}/docs/eval-trend.jsonl}"

TOKEN_FILE="${ST_HEALTH_HOME}/cli_token"
KERNEL_DB="${ST_HEALTH_HOME}/kernel.db"
KERNEL_LOG="${ST_HEALTH_HOME}/logs/kernel.log"

N_OK=0
N_WARN=0
N_FAIL=0

# ── 输出（每项一行：[级别] 名称 — 详情）──────────────────────────────────
ok()   { N_OK=$((N_OK+1));     echo "[OK]   ${1} — ${2}"; }
warn() { N_WARN=$((N_WARN+1)); echo "[WARN] ${1} — ${2}"; }
fail() { N_FAIL=$((N_FAIL+1)); echo "[FAIL] ${1} — ${2}"; }

# ── 时间：RFC3339 / YYYY-MM-DD → epoch ───────────────────────────────────
# 末尾 Z 或 +00:00 → 按 UTC 解析（TZ=UTC date -j -f）；其余（含 +08:00 本地日志、
# 无偏移、纯日期）→ 按本地时间解析。小数秒先剥除。失败返回 1 且不输出。
to_epoch() {
    local ts="${1:-}"
    local utc=0
    local n
    [ -n "${ts}" ] || return 1
    ts="$(printf '%s' "${ts}" | sed -e 's/\.[0-9][0-9]*//' -e 's/[[:space:]]*$//')" || return 1
    [ -n "${ts}" ] || return 1
    case "${ts}" in
        *Z)      ts="${ts%Z}"; utc=1 ;;
        *+00:00) ts="${ts%+00:00}"; utc=1 ;;
        *[+-][0-9][0-9]:[0-9][0-9])
            n=${#ts}
            if [ "${n}" -gt 6 ]; then ts="${ts:0:$((n-6))}"; fi
            ;;
    esac
    case "${ts}" in
        *T*)
            if [ "${utc}" -eq 1 ]; then
                TZ=UTC date -j -f "%Y-%m-%dT%H:%M:%S" "${ts}" +%s 2>/dev/null || return 1
            else
                date -j -f "%Y-%m-%dT%H:%M:%S" "${ts}" +%s 2>/dev/null || return 1
            fi
            ;;
        *)
            if [ "${utc}" -eq 1 ]; then
                TZ=UTC date -j -f "%Y-%m-%d" "${ts}" +%s 2>/dev/null || return 1
            else
                date -j -f "%Y-%m-%d" "${ts}" +%s 2>/dev/null || return 1
            fi
            ;;
    esac
}

# ── 只读查库：先 mode=ro（看得到 WAL 内已提交未 checkpoint 的行）；打不开再降级 ──
# immutable=1 快照读（盲区：看不到 WAL 内未落盘的行——改 Key 后重启内核这条恢复路径没有
# 「恢复」日志行、只能回落读库，旧口径会把已恢复误报 FAIL）；malformed（checkpoint 瞬时态）
# 重试 3 次。成功打印结果（可为空串）返回 0；库缺失 / 其他错误 / 重试仍败 → 返回 1。
db_query() {
    local db="${1:-}" sql="${2:-}"
    local attempt=0 out rc
    [ -f "${db}" ] || return 1
    out="$(sqlite3 "file:${db}?mode=ro" "${sql}" 2>/dev/null)"
    rc=$?
    if [ "${rc}" -eq 0 ]; then
        printf '%s\n' "${out}"
        return 0
    fi
    while :; do
        out="$(sqlite3 "file:${db}?immutable=1" "${sql}" 2>&1)"
        rc=$?
        if [ "${rc}" -eq 0 ]; then
            printf '%s\n' "${out}"
            return 0
        fi
        case "${out}" in
            *"database disk image is malformed"*)
                attempt=$((attempt+1))
                if [ "${attempt}" -gt 3 ]; then
                    printf '%s\n' "${out}" >&2
                    return 1
                fi
                sleep 1
                continue
                ;;
        esac
        printf '%s\n' "${out}" >&2
        return 1
    done
}

# ── curl 鉴权配置（标准输入 → curl -K -）：header 一行；令牌值绝不回显、不进命令行参数 ──
# 令牌内的反斜杠与双引号按 curl 配置文件语法转义。
curl_config_header() {
    local tok
    tok="$(cat "${TOKEN_FILE}" 2>/dev/null)"
    tok="${tok//\\/\\\\}"
    tok="${tok//\"/\\\"}"
    printf 'header = "x-shutong-key: %s"\n' "${tok}"
}

# ── HTTP：带令牌探测（令牌经标准输入配置传入）；失败打印 000 ───────────────────
http_code() {
    local url="${1:-}"
    local code=""
    if [ -f "${TOKEN_FILE}" ]; then
        code="$(curl_config_header | curl -s -o /dev/null -w "%{http_code}" --max-time 10 \
            -K - "${url}" 2>/dev/null || true)"
    else
        code="$(curl -s -o /dev/null -w "%{http_code}" --max-time 10 "${url}" 2>/dev/null || true)"
    fi
    [ -n "${code}" ] || code="000"
    printf '%s' "${code}"
}

# ── 带令牌取响应体与状态码：打印「响应体⏎状态码」（末行为三位状态码，失败 000）────
http_get_authed() {
    local url="${1:-}"
    curl_config_header | curl -s -w '\n%{http_code}' --max-time 10 -K - "${url}" 2>/dev/null || true
}

# ── 检查 1：内核存活 ─────────────────────────────────────────────────────
check_kernel_alive() {
    local name="内核存活"
    local code fb
    code="$(http_code "${ST_KERNEL_URL}/api/v2/health/metrics")"
    if [ "${code}" = "200" ]; then
        if [ -f "${TOKEN_FILE}" ]; then
            ok "${name}" "GET /api/v2/health/metrics → 200"
        else
            ok "${name}" "GET /api/v2/health/metrics → 200（无令牌裸探）"
        fi
        return
    fi
    # 主探测未过（令牌缺失/轮换窗口/真故障）→ 再探鉴权豁免面（health_monitor.sh 同款）
    fb="$(curl -s -o /dev/null -w "%{http_code}" --max-time 10 "${ST_KERNEL_URL}/api/auth/status" 2>/dev/null || true)"
    if [ "${fb}" = "200" ]; then
        ok "${name}" "主探测 ${code}，鉴权豁免面 /api/auth/status → 200（内核存活；令牌缺失或轮换窗口）"
        return
    fi
    fail "${name}" "/api/v2/health/metrics=${code} 与 /api/auth/status=${fb:-000} 均非 200；恢复: launchctl kickstart -k gui/$(id -u 2>/dev/null || echo '?')/shutong.kernel"
}

# ── 检查 2：launchd 代理（5 个 label 聚合为一行；级别取组内最差）──────────
# 口径：state = 值整词匹配（not running ≠ running）；内核须 running（running 时
# last exit code 非零属重启残留，不报）；其余代理 last exit code 非 0 → FAIL；未加载 → WARN。
check_launchd_agents() {
    local name="launchd 代理"
    local uid_num label out rc state last_exit
    local problems="" unloaded="" loaded=0 total=0
    if ! uid_num="$(id -u 2>/dev/null)"; then
        warn "${name}" "无法获取当前 uid（id -u 失败），跳过"
        return
    fi
    for label in shutong.kernel shutong.backup shutong.monthly-eval com.shutong.freeze-watchdog com.shutong.log-rotate; do
        total=$((total+1))
        out="$(launchctl print "gui/${uid_num}/${label}" 2>&1)"
        rc=$?
        if [ "${rc}" -ne 0 ]; then
            unloaded="${unloaded}${label} "
            continue
        fi
        loaded=$((loaded+1))
        state="$(printf '%s\n' "${out}" | sed -n 's/^[[:space:]]*state = \(.*\)$/\1/p' | head -1 | sed 's/[[:space:]]*$//')"
        last_exit="$(printf '%s\n' "${out}" | sed -n 's/^[[:space:]]*last exit code = \(-\{0,1\}[0-9][0-9]*\).*/\1/p' | head -1)"
        if [ "${label}" = "shutong.kernel" ]; then
            if [ "${state}" != "running" ]; then
                problems="${problems}${label}(state=${state:-未知}，须 running) "
            fi
            continue
        fi
        if [ -n "${last_exit}" ] && [ "${last_exit}" != "0" ]; then
            problems="${problems}${label}(last exit code=${last_exit}) "
        fi
    done
    if [ -n "${problems}" ]; then
        local detail="异常: ${problems% }"
        if [ -n "${unloaded}" ]; then detail="${detail}；未加载: ${unloaded% }"; fi
        fail "${name}" "${detail}（已加载 ${loaded}/${total}）"
        return
    fi
    if [ -n "${unloaded}" ]; then
        warn "${name}" "未加载: ${unloaded% }（已加载 ${loaded}/${total}，其余退出码正常）"
        return
    fi
    ok "${name}" "${loaded}/${total} 已加载；shutong.kernel state=running；其余代理退出码正常"
}

# ── 检查 3：月度评测趋势新鲜度 ───────────────────────────────────────────
# 趋势文件混有两类行：monthly_eval.sh 的 {"date":"YYYY-MM-DD",…} 与 release_check
# 追加的 {"ts":…}（无 date）。取最后一条带 date 的行为「末次月度评测」——与内核
# sync.rs:eval_trend_scores 同口径；文件缺失 / 无 date 行可解析 → FAIL。
check_eval_trend() {
    local name="月度评测趋势"
    local last_date epoch now age_days
    if [ ! -f "${ST_HEALTH_TREND}" ]; then
        fail "${name}" "趋势文件缺失: ${ST_HEALTH_TREND}"
        return
    fi
    last_date="$(sed -n 's/.*"date"[[:space:]]*:[[:space:]]*"\([0-9][0-9-]*\)".*/\1/p' "${ST_HEALTH_TREND}" 2>/dev/null | tail -1)"
    if [ -z "${last_date}" ]; then
        fail "${name}" "趋势文件末行不可解析（无任何带 date 字段的月度评测行）: ${ST_HEALTH_TREND}"
        return
    fi
    epoch="$(to_epoch "${last_date}")"
    if [ -z "${epoch}" ]; then
        fail "${name}" "趋势末条 date 不可解析: ${last_date}"
        return
    fi
    now="$(date +%s)"
    age_days=$(( (now - epoch) / 86400 ))
    if [ "${age_days}" -gt 35 ]; then
        fail "${name}" "末次月度评测 ${last_date}，距今 ${age_days} 天（>35 天，monthly_eval 链断档）"
        return
    fi
    ok "${name}" "末次月度评测 ${last_date}（距今 ${age_days} 天 ≤35 天）"
}

# ── 检查 4a：模型失败快信号（/api/v2/llm/health 的 last_failure，T1 落地后）──
# FAIL 条件：last_failure 为对象、ts 在近 24h 内、且晚于 API 的 last_success
#（或内核启动后尚无成功，last_success=null）。
# 不读库判定「末次成功」：kernel.db 为 WAL，file:…?immutable=1 快照读看不到未
# checkpoint 落盘的最新行（恢复后仍误报 FAIL
# 「llm_usage 末次成功=从未」），故末次成功一律取 API 的 last_success。
# 令牌缺失 → WARN 跳过（需鉴权）；接口非 200（令牌轮换后失效等）→ WARN——不得把
# 「{"error":"需要访问密钥"}」这种无 last_failure 键的响应当成旧内核报 OK。
check_llm_last_failure() {
    local name="模型失败快信号"
    local raw code body lf ts why status msg now epoch_fail last_success epoch_succ
    if [ ! -f "${TOKEN_FILE}" ]; then
        warn "${name}" "令牌缺失（${TOKEN_FILE}），跳过需鉴权检查"
        return
    fi
    raw="$(http_get_authed "${ST_KERNEL_URL}/api/v2/llm/health")"
    code="${raw##*$'\n'}"
    body="${raw%$'\n'*}"
    if [ -z "${raw}" ]; then
        warn "${name}" "/api/v2/llm/health 无响应（内核不可达？），跳过"
        return
    fi
    if [ "${code}" != "200" ]; then
        warn "${name}" "/api/v2/llm/health 返回 HTTP ${code}（访问密钥不匹配或内核版本过旧），读不到模型失败登记"
        return
    fi
    # last_success 是响应顶层键（T1 扩展，RFC3339 或 null）；先剥掉 last_failure
    # 对象再提取，防其 message 文案里出现 "last_success" 字样干扰
    last_success="$(printf '%s' "${body}" \
        | sed 's/"last_failure"[[:space:]]*:[[:space:]]*{[^}]*}//' \
        | sed -n 's/.*"last_success"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
    if ! printf '%s' "${body}" | grep -q '"last_failure"'; then
        # 响应体完全没有该键（旧内核）——不是「无失败」
        # 而是「不登记失败」，仅剩 4b 的 72h 零成功兜底
        ok "${name}" "当前内核版本不登记模型失败（无 last_failure 键），仅由 72h 零成功兜底"
        return
    fi
    if ! printf '%s' "${body}" | grep -q '"last_failure"[[:space:]]*:[[:space:]]*{'; then
        ok "${name}" "last_failure 为 null（内核启动以来无模型失败登记）"
        return
    fi
    # last_failure 为平面对象（无嵌套花括号），sed 逐字段提取
    lf="$(printf '%s' "${body}" | sed 's/.*"last_failure"[[:space:]]*:[[:space:]]*{\([^}]*\)}.*/\1/')"
    ts="$(printf '%s' "${lf}" | sed -n 's/.*"ts"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
    why="$(printf '%s' "${lf}" | sed -n 's/.*"why"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
    status="$(printf '%s' "${lf}" | sed -n 's/.*"status"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')"
    msg="$(printf '%s' "${lf}" | sed -n 's/.*"message"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
    if [ -z "${ts}" ]; then
        warn "${name}" "last_failure 缺 ts 字段，无法判定"
        return
    fi
    epoch_fail="$(to_epoch "${ts}")"
    if [ -z "${epoch_fail}" ]; then
        warn "${name}" "last_failure.ts 不可解析（${ts}），无法判定"
        return
    fi
    now="$(date +%s)"
    if [ $((now - epoch_fail)) -gt 86400 ]; then
        ok "${name}" "末次失败 ${ts} 已超 24h（why=${why:-?}），不告警"
        return
    fi
    if [ -n "${last_success}" ]; then
        epoch_succ="$(to_epoch "${last_success}")"
        if [ -n "${epoch_succ}" ] && [ "${epoch_succ}" -ge "${epoch_fail}" ]; then
            ok "${name}" "失败 ${ts} 之后已有成功 ${last_success}，模型已恢复"
            return
        fi
    fi
    fail "${name}" "近 24h 失败且晚于末次成功: why=${why:-?} status=${status:-无} message=${msg:-无}（ts=${ts}；末次成功=${last_success:-启动后尚无}）"
}

# ── 检查 4a'：模型失败日志兜底（不依赖 T1 API，与 4a 同一时序口径）────────
# 末次失败 = kernel.log(.1) 中最后一条 "level":"warn" 且 "scope":"llm" 的行；
# 末次恢复 = 最后一条 "level":"info" 且 "scope":"llm" 且 msg 以「云 LLM 调用恢复」
# 开头的行（T1 恢复留痕，每故障期一条）。判定：
# 无失败行 → OK；末次失败超 24h → OK；
# 末次恢复存在且 ≥ 末次失败 → OK「模型已恢复」（恢复早于失败=恢复后又失败，继续判 FAIL）；
# 无恢复行才回落读库（mode=ro 一致性读，看得到 WAL 内已提交的行）：末次成功 ≥ 末次失败
# → OK；库读失败 → WARN；否则 FAIL。
# 无日志文件 / 日志不可读 → 降级不算 FAIL。
check_llm_log_fallback() {
    local name="模型失败日志兜底"
    local f matches line ts msg epoch
    local fail_found=0 rec_found=0
    local last_fail_epoch="" last_fail_ts="" last_fail_msg=""
    local last_rec_epoch="" last_rec_ts=""
    local now max_ts="" epoch_max short_msg succ_info
    # 先扫轮转的 .1（更旧）再扫 kernel.log——文件内追加序即时间序，末条即最后事件
    for f in "${KERNEL_LOG}.1" "${KERNEL_LOG}"; do
        [ -f "${f}" ] || continue
        # 末次失败：scope=llm 的 warn 行（grep 已带 level=warn，info 恢复行不会混入）
        matches="$(grep '"scope":"llm"' "${f}" 2>/dev/null | grep '"level":"warn"' || true)"
        if [ -n "${matches}" ]; then
            while IFS= read -r line; do
                [ -n "${line}" ] || continue
                ts="$(printf '%s' "${line}" | sed -n 's/.*"ts"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
                [ -n "${ts}" ] || continue
                epoch="$(to_epoch "${ts}")"
                [ -n "${epoch}" ] || continue
                last_fail_epoch="${epoch}"
                last_fail_ts="${ts}"
                last_fail_msg="$(printf '%s' "${line}" | sed -n 's/.*"msg"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
                fail_found=1
            done <<< "${matches}"
        fi
        # 末次恢复：scope=llm 的 info 行且 msg 以「云 LLM 调用恢复」开头
        matches="$(grep '"scope":"llm"' "${f}" 2>/dev/null | grep '"level":"info"' || true)"
        if [ -n "${matches}" ]; then
            while IFS= read -r line; do
                [ -n "${line}" ] || continue
                msg="$(printf '%s' "${line}" | sed -n 's/.*"msg"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
                case "${msg}" in
                    "云 LLM 调用恢复"*) ;;
                    *) continue ;;
                esac
                ts="$(printf '%s' "${line}" | sed -n 's/.*"ts"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
                [ -n "${ts}" ] || continue
                epoch="$(to_epoch "${ts}")"
                [ -n "${epoch}" ] || continue
                last_rec_epoch="${epoch}"
                last_rec_ts="${ts}"
                rec_found=1
            done <<< "${matches}"
        fi
    done
    if [ "${fail_found}" != "1" ]; then
        ok "${name}" "kernel.log(.1) 无 scope=llm 的 warn 行"
        return
    fi
    now="$(date +%s)"
    if [ $((now - last_fail_epoch)) -gt 86400 ]; then
        ok "${name}" "末条模型失败日志 ${last_fail_ts} 已超 24h，不告警"
        return
    fi
    if [ "${rec_found}" = "1" ] && [ "${last_rec_epoch}" -ge "${last_fail_epoch}" ]; then
        ok "${name}" "失败日志 ${last_fail_ts} 之后已有恢复记录 ${last_rec_ts}，模型已恢复"
        return
    fi
    if [ "${rec_found}" != "1" ]; then
        # 无恢复留痕才回落读库（兜底；malformed 由 db_query 内部重试，仍败 → WARN）
        if max_ts="$(db_query "${KERNEL_DB}" "SELECT COALESCE(MAX(ts),'') FROM llm_usage")"; then :; else
            warn "${name}" "近 24h 有失败日志（${last_fail_ts}），但库读取失败，跳过时序对比"
            return
        fi
        if [ -n "${max_ts}" ]; then
            epoch_max="$(to_epoch "${max_ts}")"
            if [ -n "${epoch_max}" ] && [ "${epoch_max}" -ge "${last_fail_epoch}" ]; then
                ok "${name}" "失败日志 ${last_fail_ts} 早于末次成功 ${max_ts}，模型已恢复"
                return
            fi
        fi
        succ_info="；llm_usage 末次成功=${max_ts:-从未}"
    else
        succ_info="；末次恢复 ${last_rec_ts} 早于末次失败"
    fi
    short_msg="${last_fail_msg}"
    if [ ${#short_msg} -gt 120 ]; then short_msg="${short_msg:0:120}…"; fi
    fail "${name}" "近 24h 失败日志且晚于末次成功（${last_fail_ts}${succ_info}）: ${short_msg:-无 msg}"
}

# ── 检查 4b：模型零成功（不依赖 ）──────────────────────────────────────
# 近 72h llm_usage 行数为 0，而同窗口 jobs 表 refresh_kernel done ≥ 2 → WARN。
# ts 口径：内核 now_utc 统一为 %Y-%m-%dT%H:%M:%S+00:00（定宽无小数秒），
# 与 UTC 窗口串直接做字典序比较即等价时间比较。
check_llm_zero_success() {
    local name="模型零成功(72h)"
    local cutoff n_usage n_done
    cutoff="$(date -u -v-72H +%Y-%m-%dT%H:%M:%S+00:00 2>/dev/null || true)"
    if [ -z "${cutoff}" ]; then
        warn "${name}" "无法计算 72h 窗口起点，跳过"
        return
    fi
    if n_usage="$(db_query "${KERNEL_DB}" "SELECT COUNT(*) FROM llm_usage WHERE ts >= '${cutoff}'")"; then :; else
        warn "${name}" "库读取失败，跳过"
        return
    fi
    case "${n_usage}" in
        ''|*[!0-9]*) warn "${name}" "llm_usage 计数结果异常（${n_usage}），跳过"; return ;;
    esac
    if n_done="$(db_query "${KERNEL_DB}" "SELECT COUNT(*) FROM jobs WHERE kind='refresh_kernel' AND status='done' AND finished_at >= '${cutoff}'")"; then :; else
        warn "${name}" "库读取失败，跳过（jobs）"
        return
    fi
    case "${n_done}" in
        ''|*[!0-9]*) warn "${name}" "jobs 计数结果异常（${n_done}），跳过"; return ;;
    esac
    if [ "${n_usage}" -eq 0 ] && [ "${n_done}" -ge 2 ]; then
        warn "${name}" "模型 72 小时零成功调用（llm_usage 0 行），而夜间链 refresh_kernel 完成 ${n_done} 次——疑似模型侧故障"
        return
    fi
    ok "${name}" "近 72h llm_usage ${n_usage} 行；refresh_kernel 完成 ${n_done} 次"
}

# ── 检查 5：图谱新鲜度 ───────────────────────────────────────────────────
# 收件箱顶层 *.md 数 > kg_ledger 完成行（有积压）且完成行 MAX(updated_at) 距今 > 3 天
# → WARN。「末次更新」只看完成行（done/imported_lightrag）：旧版
# 内核整轮把 积压文件全记 failed，全表 MAX(updated_at) 被刷成「刚刚」，
# 误报「链路在推进」——failed 行的刷写不代表推进。
check_graph_freshness() {
    local name="图谱新鲜度"
    local md_count done_count max_upd epoch_upd now age_days
    md_count="$(find "${ST_HEALTH_INBOX}" -maxdepth 1 -type f -name '*.md' 2>/dev/null | wc -l | tr -d ' ')"
    case "${md_count}" in
        ''|*[!0-9]*) md_count=0 ;;
    esac
    if done_count="$(db_query "${KERNEL_DB}" "SELECT COUNT(*) FROM kg_ledger WHERE status IN ('done','imported_lightrag')")"; then :; else
        warn "${name}" "库读取失败，跳过"
        return
    fi
    case "${done_count}" in
        ''|*[!0-9]*) warn "${name}" "kg_ledger 计数结果异常（${done_count}），跳过"; return ;;
    esac
    if [ "${md_count}" -le "${done_count}" ]; then
        ok "${name}" "收件箱顶层 ${md_count} 个 .md ≤ 账本完成 ${done_count} 行，无积压"
        return
    fi
    if max_upd="$(db_query "${KERNEL_DB}" "SELECT COALESCE(MAX(updated_at),'') FROM kg_ledger WHERE status IN ('done','imported_lightrag')")"; then :; else
        warn "${name}" "库读取失败，跳过"
        return
    fi
    if [ -z "${max_upd}" ]; then
        warn "${name}" "图谱抽取停滞: 收件箱 ${md_count} 个 .md > 账本完成 ${done_count} 行，且 kg_ledger 无任何完成记录"
        return
    fi
    epoch_upd="$(to_epoch "${max_upd}")"
    if [ -z "${epoch_upd}" ]; then
        warn "${name}" "有积压（${md_count}>${done_count}），但完成行 updated_at 不可解析（${max_upd}）"
        return
    fi
    now="$(date +%s)"
    age_days=$(( (now - epoch_upd) / 86400 ))
    if [ "${age_days}" -gt 3 ]; then
        warn "${name}" "图谱抽取停滞: 收件箱 ${md_count} 个 .md > 账本完成 ${done_count} 行，完成行末次更新 ${max_upd}（${age_days} 天前 >3 天）"
        return
    fi
    ok "${name}" "有积压（收件箱 ${md_count} > 账本完成 ${done_count}），但完成行 ${age_days} 天前仍在更新（≤3 天），链路在推进"
}

# ── 检查 5b：图谱批量失败 ────────────────────────────────────────────────
# kg_ledger 近 24h failed 行 ≥ 50 → WARN：整轮全败被按文件记账（供应商级故障
# 不该逐文件落死信）。updated_at 与 4b 同口径：
# now_utc 定宽 UTC 串，字典序比较即时间比较。库读失败 → WARN 跳过。
check_graph_batch_failures() {
    local name="图谱批量失败"
    local cutoff n_failed
    cutoff="$(date -u -v-24H +%Y-%m-%dT%H:%M:%S+00:00 2>/dev/null || true)"
    if [ -z "${cutoff}" ]; then
        warn "${name}" "无法计算 24h 窗口起点，跳过"
        return
    fi
    if n_failed="$(db_query "${KERNEL_DB}" "SELECT COUNT(*) FROM kg_ledger WHERE status='failed' AND updated_at >= '${cutoff}'")"; then :; else
        warn "${name}" "库读取失败，跳过"
        return
    fi
    case "${n_failed}" in
        ''|*[!0-9]*) warn "${name}" "kg_ledger 计数结果异常（${n_failed}），跳过"; return ;;
    esac
    if [ "${n_failed}" -ge 50 ]; then
        warn "${name}" "图谱抽取近 24h 批量失败 ${n_failed} 个文件（疑似供应商级故障被按文件记账）"
        return
    fi
    ok "${name}" "近 24h 失败 ${n_failed} 个（<50）"
}

# ── 检查 6：磁盘余量（$HOME 所在卷）─────────────────────────────────────
check_disk() {
    local name="磁盘余量"
    local avail_kb avail_gb
    avail_kb="$(df -k "${HOME}" 2>/dev/null | awk 'NR==2 {print $4}')"
    case "${avail_kb}" in
        ''|*[!0-9]*) warn "${name}" "无法读取磁盘余量（df 输出异常），跳过"; return ;;
    esac
    avail_gb=$((avail_kb / 1024 / 1024))
    if [ "${avail_kb}" -lt 3145728 ]; then
        fail "${name}" "${HOME} 所在卷剩余约 ${avail_gb}GB（<3GB）"
        return
    fi
    if [ "${avail_kb}" -lt 8388608 ]; then
        warn "${name}" "${HOME} 所在卷剩余约 ${avail_gb}GB（<8GB）"
        return
    fi
    ok "${name}" "${HOME} 所在卷剩余约 ${avail_gb}GB"
}

# ── 主流程 ───────────────────────────────────────────────────────────────
NOW_STR="$(date '+%Y-%m-%d %H:%M:%S')"
echo "书童巡检 ${NOW_STR}｜home=${ST_HEALTH_HOME}｜kernel=${ST_KERNEL_URL}"

check_kernel_alive
check_launchd_agents
check_eval_trend
check_llm_last_failure
check_llm_log_fallback
check_llm_zero_success
check_graph_freshness
check_graph_batch_failures
check_disk

echo "巡检结果：通过 ${N_OK} ｜ 警告 ${N_WARN} ｜ 失败 ${N_FAIL}"
if [ "${N_FAIL}" -gt 0 ]; then
    exit 1
fi
exit 0
