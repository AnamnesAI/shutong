#!/bin/bash
# health_check.sh 自测
# 口径：真 sqlite3 + 临时夹具库；只桩 curl / launchctl / df（桩放临时目录并置 PATH 前列）。
# 隔离：HOME 指向临时目录，并显式传 ST_HEALTH_HOME / ST_HEALTH_INBOX / ST_HEALTH_TREND /
# ST_KERNEL_URL（无效域名，且 curl 已被桩截获，绝无网络请求）——全程不触达真实
# ~/.shutong 与生产内核（8431）。
# 断言面：
# 各场景退出码与 [OK]/[WARN]/[FAIL] 行；4a 以 API last_success 判定（不读库）、
# 4a' 以「末次失败 vs 末次恢复留痕」判定、无恢复行才回落读库（kernel.db WAL 下 immutable 快照读滞后，不能以库判定末次成功）；
# 桩确被调用（桩写标记文件；鉴权头只记「传过」不记值）；
# 输出与标记文件均不出现假令牌内容；令牌头不出现在 curl 命令行参数（经标准输入配置传）；
# 每个场景的巡检头都显示夹具 home / 内核地址（覆盖项生效的结构性证据）；
# 真实 ~/.shutong 运行前后「文件名集合」不变（只读 find，不打印任何文件内容；不比 mtime——
# 本地默认实例，内核在线时 kernel.log / 库文件的 mtime 必然随写入抖动，比 mtime 必偶发失败）。
# 临时目录留在 /tmp 供查证，不自动清理。
# 用法：/bin/bash scripts/health_check_selftest.sh

set -u

SELFTEST_DIR="$(cd "$(dirname "$0")" && pwd)"
HEALTH_CHECK="${SELFTEST_DIR}/health_check.sh"
SELFTEST_PATH="${SELFTEST_DIR}/$(basename "$0")"
REAL_HOME="${HOME}"
REAL_SHUTONG="${REAL_HOME}/.shutong"
FAKE_TOKEN="selftest-fake-token-9f3a2b7c"

TMP_BASE="$(mktemp -d /tmp/st-health-selftest.XXXXXX)" || { echo "mktemp 失败"; exit 1; }
BIN_DIR="${TMP_BASE}/bin"
mkdir -p "${BIN_DIR}"

N_ASSERT=0
N_FAILED=0

pass_a() { N_ASSERT=$((N_ASSERT+1)); echo "  [断言通过] ${1}"; }
fail_a() { N_ASSERT=$((N_ASSERT+1)); N_FAILED=$((N_FAILED+1)); echo "  [断言失败] ${1}"; }

assert_eq() { # $1=描述 $2=期望 $3=实际
    if [ "$2" = "$3" ]; then pass_a "$1"; else fail_a "${1}（期望 [${2}] 实际 [${3}]）"; fi
}
assert_grep() { # $1=描述 $2=ERE 正则 $3=文件
    if grep -qE -- "$2" "$3" 2>/dev/null; then pass_a "$1"; else fail_a "${1}（未命中: ${2}）"; fi
}
assert_not_grep() { # $1=描述 $2=ERE 正则 $3=文件
    if grep -qE -- "$2" "$3" 2>/dev/null; then fail_a "${1}（不应命中: ${2}）"; else pass_a "$1"; fi
}

# ── 桩 ───────────────────────────────────────────────────────────────────
write_stubs() {
    cat > "${BIN_DIR}/curl" <<'EOF'
#!/bin/bash
# curl 桩：按 URL 尾部应答；标记文件记 URL、完整参数（查令牌头是否进了命令行）与
# 「鉴权头传过」。鉴权头经标准输入的 curl 配置传入（-K -）：桩读 stdin 判定有无、不记录
# 其内容——被测脚本若把令牌放进参数，会原样落在 curl-argv 标记里（令牌泄漏断言即失败）。
url=""
use_stdin=0
prev_k=0
for a in "$@"; do
    url="$a"
    if [ "${prev_k}" = "1" ] && [ "$a" = "-" ]; then use_stdin=1; fi
    prev_k=0
    [ "$a" = "-K" ] && prev_k=1
done
auth_hdr=0
case "$*" in *x-shutong-key:*) auth_hdr=1 ;; esac
if [ "${use_stdin}" = "1" ]; then
    cfg="$(cat 2>/dev/null || true)"
    case "${cfg}" in *x-shutong-key:*) auth_hdr=1 ;; esac
fi
if [ -n "${STUB_MARKER_DIR:-}" ]; then
    printf '%s\n' "$url" >> "${STUB_MARKER_DIR}/curl"
    printf '%s\n' "$*" >> "${STUB_MARKER_DIR}/curl-argv"
    if [ "$auth_hdr" = "1" ]; then printf 'called\n' >> "${STUB_MARKER_DIR}/curl-auth"; fi
fi
case "$url" in
    */api/v2/llm/health)     cat "${STUB_LLM_HEALTH_FILE:-/dev/null}" 2>/dev/null; printf '\n%s' "${STUB_LLM_HEALTH_CODE:-200}"; exit 0 ;;
    */api/v2/health/metrics) printf '%s' "${STUB_METRICS_CODE:-200}"; exit 0 ;;
    */api/auth/status)       printf '%s' "${STUB_AUTH_CODE:-200}"; exit 0 ;;
esac
printf '000'
exit 0
EOF
    cat > "${BIN_DIR}/launchctl" <<'EOF'
#!/bin/bash
# launchctl 桩：print gui/<uid>/<label> → 回放夹具文件；无夹具 → 退出 3（未加载）
if [ -n "${STUB_MARKER_DIR:-}" ]; then printf '%s\n' "$*" >> "${STUB_MARKER_DIR}/launchctl"; fi
if [ "${1:-}" = "print" ]; then
    target="${2:-}"
    label="${target##*/}"
    f="${STUB_LAUNCHCTL_DIR:-/nonexistent}/${label}"
    if [ -f "$f" ]; then cat "$f"; exit 0; fi
    echo "launchctl: Could not find service ${label} in domain for gui/501" >&2
    exit 3
fi
exit 0
EOF
    cat > "${BIN_DIR}/df" <<'EOF'
#!/bin/bash
# df 桩：可用块数由 STUB_DF_AVAIL_KB 控制（缺省 100GB）
if [ -n "${STUB_MARKER_DIR:-}" ]; then printf '%s\n' "$*" >> "${STUB_MARKER_DIR}/df"; fi
avail="${STUB_DF_AVAIL_KB:-104857600}"
total=$((avail + 500000000))
used=$((total - avail))
echo "Filesystem 1024-blocks Used Available Capacity iused ifree %iused Mounted on"
echo "/dev/disk3s5 ${total} ${used} ${avail} 20% 1000000 40000000 2% /System/Volumes/Data"
EOF
    chmod +x "${BIN_DIR}/curl" "${BIN_DIR}/launchctl" "${BIN_DIR}/df"
}

# ── 夹具辅助 ─────────────────────────────────────────────────────────────
utc_rfc3339() { # $1=date -v 偏移（-1H/-48H/-100H/-5d…）；now_utc() 同款格式
    date -u -v"${1}" +%Y-%m-%dT%H:%M:%S+00:00
}
local_rfc3339() { # $1=date -v 偏移；kernel.log 同款：本地时区 RFC3339 带小数秒
    local off
    off="$(date +%z)"
    off="${off:0:3}:${off:3:2}"
    printf '%s.000000%s' "$(date -v"${1}" +%Y-%m-%dT%H:%M:%S)" "${off}"
}
agent_fixture() { # $1=场景目录 $2=label $3=state $4=last exit code 行内容（空=不输出该行）
    local f="${1}/launchctl/${2}"
    {
        echo "${2} = {"
        echo "	path = /tmp/selftest/${2}"
        echo "	state = ${3}"
        if [ -n "${4:-}" ]; then echo "	last exit code = ${4}"; fi
        echo "}"
    } > "${f}"
}
make_db() { # $1=场景目录；建全绿 kernel.db（表形状=生产 schema，时间相对当下）
    local db="${1}/st_home/kernel.db"
    local t1h
    t1h="$(utc_rfc3339 -1H)"
    rm -f "${db}"
    sqlite3 "${db}" <<SQL
CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER, source TEXT, purpose TEXT, run_id TEXT, channel TEXT);
CREATE TABLE jobs(id INTEGER PRIMARY KEY, kind TEXT, label TEXT, argv TEXT, status TEXT, exit_code INTEGER, progress TEXT, log TEXT, created_at TEXT, finished_at TEXT, retry_of INTEGER, attempt INTEGER, max_attempts INTEGER, next_attempt_at TEXT);
CREATE TABLE kg_ledger(file TEXT PRIMARY KEY, sig TEXT, status TEXT, n_ent INTEGER, n_rel INTEGER, updated_at TEXT);
INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES
 ('${t1h}',100,50,'zhipu','crystal','r1','sync'),
 ('${t1h}',120,60,'zhipu','distill','r2','sync');
INSERT INTO jobs(id,kind,label,argv,status,exit_code,progress,log,created_at,finished_at,retry_of,attempt,max_attempts,next_attempt_at) VALUES
 (1,'refresh_kernel','内核夜间链','[]','done',0,'1','','${t1h}','${t1h}',NULL,1,1,NULL),
 (2,'refresh_kernel','内核夜间链','[]','done',0,'1','','${t1h}','${t1h}',NULL,1,1,NULL),
 (3,'ingest','摄取','[]','done',0,'1','','${t1h}','${t1h}',NULL,1,1,NULL);
INSERT INTO kg_ledger(file,sig,status,n_ent,n_rel,updated_at) VALUES
 ('a.md','1:1:10','done',3,4,'${t1h}'),
 ('b.md','1:1:10','imported_lightrag',1,2,'${t1h}'),
 ('c.md','1:1:10','done',2,2,'${t1h}');
SQL
}
setup_scenario() { # $1=场景名；建全绿夹具（场景函数在其上做变异）；stdout=场景目录
    local dir="${TMP_BASE}/${1}"
    rm -rf "${dir}"
    mkdir -p "${dir}/home" "${dir}/st_home/logs" "${dir}/inbox" "${dir}/markers" "${dir}/launchctl"
    printf '%s' "${FAKE_TOKEN}" > "${dir}/st_home/cli_token"
    # launchd 全绿：内核 running（带非零退出码=重启残留，验证「不报」口径）；
    # log-rotate 无 last exit code 行（从未跑完一轮的形态）
    agent_fixture "${dir}" shutong.kernel running 17
    agent_fixture "${dir}" shutong.backup "not running" 0
    agent_fixture "${dir}" shutong.monthly-eval "not running" 0
    agent_fixture "${dir}" com.shutong.freeze-watchdog running 0
    agent_fixture "${dir}" com.shutong.log-rotate "not running" ""
    make_db "${dir}"
    # 趋势全绿：末条月度 date 行=今天，再追加一条 release_check 形态 ts 行（无 date，
    # 验证检查 3 取「最后一条 date 行」而非物理末行）
    printf '{"date":"%s","evalset50_hybrid":0.96,"engine":"kernel-rust"}\n' "$(date +%F)" > "${dir}/trend.jsonl"
    printf '{"ts": "%sZ", "source": "release_check", "score": 0.98}\n' "$(date -u +%Y-%m-%dT%H:%M:%S)" >> "${dir}/trend.jsonl"
    # kernel.log 全绿：boot info + 非 llm scope warn + 已出 24h 窗的 scope=llm warn（48h 前）
    {
        printf '{"level":"info","msg":"kernel started","scope":"boot","ts":"%s"}\n' "$(local_rfc3339 -1H)"
        printf '{"level":"warn","msg":"提炼预算接近上限","scope":"distill","ts":"%s"}\n' "$(local_rfc3339 -30M)"
        printf '{"level":"warn","msg":"云 LLM 调用失败: provider=zhipu model=glm 形态=auth 401令牌已过期（历史）","scope":"llm","ts":"%s"}\n' "$(local_rfc3339 -48H)"
    } > "${dir}/st_home/logs/kernel.log"
    printf '{"level":"warn","msg":"更早的 llm 失败","scope":"llm","ts":"%s"}\n' "$(local_rfc3339 -96H)" > "${dir}/st_home/logs/kernel.log.1"
    # 收件箱：2 个 .md（与账本完成数持平 → 无积压）+ 1 个非 md（不应计数）
    echo x > "${dir}/inbox/2026-12-01-session-a.md"
    echo x > "${dir}/inbox/lib-b.md"
    echo x > "${dir}/inbox/notes.json"
    # llm/health 全绿
    printf '{"ok":true,"last_failure":null}' > "${dir}/llm_health.json"
    printf '%s' "${dir}"
}
run_scenario() { # $1=场景名；隔离环境跑 health_check → out.txt / rc（场景差异经 SC_* 局部变量注入）
    local dir="${TMP_BASE}/${1}"
    (
        export HOME="${dir}/home"
        export PATH="${BIN_DIR}:${PATH}"
        export ST_HEALTH_HOME="${dir}/st_home"
        export ST_KERNEL_URL="http://selftest.invalid"
        export ST_HEALTH_INBOX="${dir}/inbox"
        export ST_HEALTH_TREND="${dir}/trend.jsonl"
        export STUB_MARKER_DIR="${dir}/markers"
        export STUB_LAUNCHCTL_DIR="${dir}/launchctl"
        export STUB_LLM_HEALTH_FILE="${dir}/llm_health.json"
        export STUB_LLM_HEALTH_CODE="${SC_STUB_LLM_HEALTH_CODE:-200}"
        export STUB_METRICS_CODE="${SC_METRICS_CODE:-200}"
        export STUB_AUTH_CODE="${SC_AUTH_CODE:-200}"
        export STUB_DF_AVAIL_KB="${SC_DF_AVAIL_KB:-104857600}"
        /bin/bash "${HEALTH_CHECK}" > "${dir}/out.txt" 2>&1
        echo "$?" > "${dir}/rc"
    )
}
snapshot_real_home() { # $1=输出文件；只列真实 ~/.shutong 的路径集合（只读 find，不读内容、不比 mtime）
    local out="${1}"
    if [ ! -d "${REAL_SHUTONG}" ]; then
        echo "(real ~/.shutong absent)" > "${out}"
        return
    fi
    # WAL 边车文件随连接开合瞬时出现/消失（生产内核常态），不计入集合；
    # 其余文件只比「有无」——本脚本若在真实目录建了文件/删了文件即在此暴露
    find "${REAL_SHUTONG}" \( -name '*-wal' -o -name '*-shm' -o -name '*-journal' \) -prune -o -print 2>/dev/null \
        | LC_ALL=C sort > "${out}" || true
}

# ── WAL 夹具：让库留有「已提交未 checkpoint」的行 ─────────────────────────
# 两个 fifo 常驻连接：writer（fd 8）开 WAL 并提交 1 行种子后保持连接；reader（fd 9）开一个
# 读事务压住——此后别的连接提交的新帧无法被 checkpoint 截入主库文件（关库时的自动 checkpoint
# 也被读锁挡住），于是只有 mode=ro 看得到、immutable 快照读看不到。开场 SQL 的 HELD 输出
# 即就绪信号；场景末 release_held_conns 收尾。
HOLD_WR_PID=""
HOLD_RD_PID=""
hold_conn() { # $1=writer|reader $2=db；返回 0=连接就绪（开场 SQL 已执行）
    local role="$1" db="$2" in out i=0
    in="${TMP_BASE}/hold-${role}.in"; out="${TMP_BASE}/hold-${role}.out"
    rm -f "${in}" "${out}"
    mkfifo "${in}"
    sqlite3 "${db}" < "${in}" > "${out}" 2>&1 &
    if [ "${role}" = "writer" ]; then
        HOLD_WR_PID=$!
        exec 8>"${in}"
        printf "PRAGMA journal_mode=WAL;\nINSERT INTO kg_ledger(file,sig,status,n_ent,n_rel,updated_at) VALUES('seed','1','done',1,0,'2026-01-01T00:00:00+00:00');\nSELECT 'HELD';\n" >&8
    else
        HOLD_RD_PID=$!
        exec 9>"${in}"
        printf "BEGIN;\nSELECT 'HELD';\n" >&9
    fi
    while [ "$i" -lt 60 ]; do
        if grep -q HELD "${out}" 2>/dev/null; then return 0; fi
        sleep 0.1
        i=$((i+1))
    done
    return 1
}
release_held_conns() {
    printf 'COMMIT;\n.quit\n' >&9 2>/dev/null
    exec 9>&- 2>/dev/null
    printf '.quit\n' >&8 2>/dev/null
    exec 8>&- 2>/dev/null
    wait "${HOLD_WR_PID}" 2>/dev/null
    wait "${HOLD_RD_PID}" 2>/dev/null
    HOLD_WR_PID=""
    HOLD_RD_PID=""
}

# ── 场景 ─────────────────────────────────────────────────────────────────
scenario_all_green() {
    echo "== 场景 1：全绿 =="
    local dir; dir="$(setup_scenario all_green)"
    run_scenario all_green
    assert_eq "all_green: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_eq "all_green: OK 行=9" "9" "$(grep -c '^\[OK\]' "${dir}/out.txt")"
    assert_eq "all_green: 无 WARN" "0" "$(grep -c '^\[WARN\]' "${dir}/out.txt")"
    assert_eq "all_green: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
    assert_grep "all_green: 汇总行" '^巡检结果：通过 9 ｜ 警告 0 ｜ 失败 0$' "${dir}/out.txt"
    assert_grep "all_green: 图谱批量失败为 OK" '^\[OK\]   图谱批量失败 — 近 24h 失败 0 个' "${dir}/out.txt"
    # 桩确被调用
    assert_grep "all_green: curl 桩被调（metrics）" '/api/v2/health/metrics$' "${dir}/markers/curl"
    assert_grep "all_green: curl 桩被调（llm/health）" '/api/v2/llm/health$' "${dir}/markers/curl"
    assert_eq "all_green: launchctl 桩被调 5 次" "5" "$(grep -c . "${dir}/markers/launchctl")"
    assert_grep "all_green: df 桩被调（-k）" '-k' "${dir}/markers/df"
    assert_eq "all_green: 鉴权头随 curl 送出 2 次" "2" "$(grep -c . "${dir}/markers/curl-auth")"
    assert_not_grep "all_green: 输出不含假令牌" "${FAKE_TOKEN}" "${dir}/out.txt"
    assert_grep "all_green: 巡检头显示夹具 home 与桩内核地址" "home=${dir}/st_home｜kernel=http://selftest.invalid" "${dir}/out.txt"
    assert_eq "all_green: 鉴权头走标准输入配置（-K -）而非命令行" "2" "$(grep -c -- '-K -' "${dir}/markers/curl-argv")"
    assert_eq "all_green: 命令行参数不含鉴权头" "0" "$(grep -c 'x-shutong-key' "${dir}/markers/curl-argv")"
}

scenario_llm_health_http_error() {
    echo "== 场景 3d：健康接口 HTTP 401（令牌轮换后失效）→ WARN，不冒充旧内核的 OK =="
    local dir; dir="$(setup_scenario llm_health_http_error)"
    printf '{"error":"需要访问密钥"}' > "${dir}/llm_health.json"
    local SC_STUB_LLM_HEALTH_CODE=401
    run_scenario llm_health_http_error
    assert_eq "llm_health_http_error: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "llm_health_http_error: 4a WARN 含状态码" '^\[WARN\] 模型失败快信号.*HTTP 401' "${dir}/out.txt"
    assert_not_grep "llm_health_http_error: 不出现「不登记模型失败」" '不登记模型失败' "${dir}/out.txt"
    assert_eq "llm_health_http_error: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_trend_stale() {
    echo "== 场景 2：月度趋势过期 → FAIL =="
    local dir; dir="$(setup_scenario trend_stale)"
    local stale; stale="$(date -v-40d +%F)"
    printf '{"date":"%s","evalset50_hybrid":0.94}\n' "${stale}" > "${dir}/trend.jsonl"
    printf '{"ts": "%sZ", "source": "release_check"}\n' "$(date -u +%Y-%m-%dT%H:%M:%S)" >> "${dir}/trend.jsonl"
    run_scenario trend_stale
    assert_eq "trend_stale: 退出码 1" "1" "$(cat "${dir}/rc")"
    assert_grep "trend_stale: 趋势 FAIL 行" '^\[FAIL\] 月度评测趋势' "${dir}/out.txt"
    assert_grep "trend_stale: 详情含末次日期" "${stale}" "${dir}/out.txt"
    assert_grep "trend_stale: 详情含阈值判定" '>35 天' "${dir}/out.txt"
    assert_eq "trend_stale: FAIL 仅此 1 条" "1" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_last_failure() {
    echo "== 场景 3：4a last_failure 近 24h 且 API last_success=null → FAIL 含 message =="
    local dir; dir="$(setup_scenario last_failure)"
    local t_fail
    t_fail="$(utc_rfc3339 -1H)"
    # 库保持全绿（llm_usage 1h 前有成功行）——若 4a 仍读库会误判 OK，此处恰好验证
    # 「末次成功」只取 API 的 last_success（WAL 快照读滞后教训），库里有也不看。
    printf '{"ok":true,"last_failure":{"count":3,"message":"令牌已过期或验证不正确","model":"glm-4.6","provider":"zhipu","status":401,"ts":"%s","why":"auth"},"last_success":null}' "${t_fail}" > "${dir}/llm_health.json"
    run_scenario last_failure
    assert_eq "last_failure: 退出码 1" "1" "$(cat "${dir}/rc")"
    assert_grep "last_failure: 4a FAIL 行" '^\[FAIL\] 模型失败快信号' "${dir}/out.txt"
    assert_grep "last_failure: 详情含 message" '令牌已过期或验证不正确' "${dir}/out.txt"
    assert_grep "last_failure: 详情含 why" 'why=auth' "${dir}/out.txt"
    assert_grep "last_failure: 详情含 status" 'status=401' "${dir}/out.txt"
    assert_grep "last_failure: 详情含末次成功口径" '末次成功=启动后尚无' "${dir}/out.txt"
    assert_eq "last_failure: FAIL 仅此 1 条" "1" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
    assert_not_grep "last_failure: 输出不含假令牌" "${FAKE_TOKEN}" "${dir}/out.txt"
}

scenario_api_last_success_recovered() {
    echo "== 场景 3b（新增）：API last_failure 近 24h 且 last_success 更晚 → OK =="
    local dir; dir="$(setup_scenario api_last_success_recovered)"
    local t_fail t_succ
    t_fail="$(utc_rfc3339 -1H)"
    t_succ="$(utc_rfc3339 -30M)"
    printf '{"ok":true,"last_failure":{"count":3,"message":"令牌已过期或验证不正确","model":"glm-4.6","provider":"zhipu","status":401,"ts":"%s","why":"auth","recovered":true},"last_success":"%s"}' "${t_fail}" "${t_succ}" > "${dir}/llm_health.json"
    run_scenario api_last_success_recovered
    assert_eq "api_last_success_recovered: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "api_last_success_recovered: 4a OK（已有成功）" '^\[OK\]   模型失败快信号.*之后已有成功' "${dir}/out.txt"
    assert_eq "api_last_success_recovered: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_legacy_kernel_no_key() {
    echo "== 场景 3c（新增）：旧内核响应无 last_failure 键 → OK 且文案含「不登记模型失败」=="
    local dir; dir="$(setup_scenario legacy_kernel_no_key)"
    # T1 落地前的旧内核形态：响应里根本没有 last_failure / last_success 键
    printf '{"ok":true,"usage":{"calls":10,"tokens_in":1234}}' > "${dir}/llm_health.json"
    run_scenario legacy_kernel_no_key
    assert_eq "legacy_kernel_no_key: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "legacy_kernel_no_key: 4a OK 文案区分「不登记」" '^\[OK\]   模型失败快信号.*不登记模型失败（无 last_failure 键）' "${dir}/out.txt"
    assert_eq "legacy_kernel_no_key: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_log_fallback_fail() {
    echo "== 场景 4：4a' 近 24h 失败日志、无恢复行且库末次成功更早 → FAIL 含末条 msg =="
    local dir; dir="$(setup_scenario log_fallback_fail)"
    local t_fail t_max
    t_fail="$(local_rfc3339 -2H)"
    t_max="$(utc_rfc3339 -48H)"
    printf '{"level":"warn","msg":"云 LLM 调用失败: provider=zhipu model=glm-4.6 形态=auth 401令牌已过期或验证不正确","scope":"llm","ts":"%s"}\n' "${t_fail}" >> "${dir}/st_home/logs/kernel.log"
    sqlite3 "${dir}/st_home/kernel.db" "DELETE FROM llm_usage; INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES('${t_max}',10,5,'zhipu','crystal','r9','sync');"
    run_scenario log_fallback_fail
    assert_eq "log_fallback_fail: 退出码 1" "1" "$(cat "${dir}/rc")"
    assert_grep "log_fallback_fail: 4a' FAIL 行" '^\[FAIL\] 模型失败日志兜底' "${dir}/out.txt"
    assert_grep "log_fallback_fail: 详情含末条 msg" '云 LLM 调用失败.*令牌已过期' "${dir}/out.txt"
    assert_grep "log_fallback_fail: 详情含库末次成功口径" 'llm_usage 末次成功=' "${dir}/out.txt"
    assert_eq "log_fallback_fail: FAIL 仅此 1 条" "1" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
    assert_not_grep "log_fallback_fail: 输出不含假令牌" "${FAKE_TOKEN}" "${dir}/out.txt"
}

scenario_log_fallback_recovered() {
    echo "== 场景 5：4a' 近 24h 失败日志、其后有「云 LLM 调用恢复」info 行 → OK（恢复行口径）=="
    local dir; dir="$(setup_scenario log_fallback_recovered)"
    local t_fail t_rec t_old
    t_fail="$(local_rfc3339 -3H)"
    t_rec="$(local_rfc3339 -1H)"
    t_old="$(utc_rfc3339 -48H)"
    printf '{"level":"warn","msg":"云 LLM 调用失败: 形态=auth 401令牌已过期或验证不正确","scope":"llm","ts":"%s"}\n' "${t_fail}" >> "${dir}/st_home/logs/kernel.log"
    printf '{"level":"info","msg":"云 LLM 调用恢复: model=glm-4.6（此前失败: 形态=auth 401令牌已过期或验证不正确）","scope":"llm","ts":"%s"}\n' "${t_rec}" >> "${dir}/st_home/logs/kernel.log"
    # 库末次成功改为 48h 前（早于失败）——若 4a' 回落读库会误判 FAIL；有恢复行即 OK，
    # 恰好验证「优先恢复留痕、无恢复行才回落读库」。
    sqlite3 "${dir}/st_home/kernel.db" "DELETE FROM llm_usage; INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES('${t_old}',10,5,'zhipu','crystal','r9','sync');"
    run_scenario log_fallback_recovered
    assert_eq "log_fallback_recovered: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "log_fallback_recovered: 4a' OK（已有恢复记录）" '^\[OK\]   模型失败日志兜底.*已有恢复记录' "${dir}/out.txt"
    assert_eq "log_fallback_recovered: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_log_fallback_db_recovered() {
    echo "== 场景 5b（新增）：4a' 无恢复行、库末次成功更晚 → OK（回落读库路径）=="
    local dir; dir="$(setup_scenario log_fallback_db_recovered)"
    local t_fail
    t_fail="$(local_rfc3339 -3H)"
    printf '{"level":"warn","msg":"云 LLM 调用失败: 形态=send 连接被拒","scope":"llm","ts":"%s"}\n' "${t_fail}" >> "${dir}/st_home/logs/kernel.log"
    # 库保持全绿（llm_usage 1h 前有成功行，晚于失败 3h）→ 回落读库判 OK
    run_scenario log_fallback_db_recovered
    assert_eq "log_fallback_db_recovered: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "log_fallback_db_recovered: 4a' OK（早于末次成功）" '^\[OK\]   模型失败日志兜底.*早于末次成功' "${dir}/out.txt"
    assert_eq "log_fallback_db_recovered: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_agent_exit_nonzero() {
    echo "== 场景 6：代理 last exit code 非 0 → FAIL =="
    local dir; dir="$(setup_scenario agent_exit_nonzero)"
    agent_fixture "${dir}" shutong.backup "not running" 78
    run_scenario agent_exit_nonzero
    assert_eq "agent_exit_nonzero: 退出码 1" "1" "$(cat "${dir}/rc")"
    assert_grep "agent_exit_nonzero: launchd FAIL 行" '^\[FAIL\] launchd 代理' "${dir}/out.txt"
    assert_grep "agent_exit_nonzero: 点名 shutong.backup 退出码 78" 'shutong\.backup\(last exit code=78\)' "${dir}/out.txt"
    assert_eq "agent_exit_nonzero: FAIL 仅此 1 条" "1" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
    # 桩确被调用
    assert_eq "agent_exit_nonzero: launchctl 桩被调 5 次" "5" "$(grep -c . "${dir}/markers/launchctl")"
}

scenario_kernel_agent_not_running() {
    echo "== 场景 7（附加）：内核代理 state=not running → FAIL（整词匹配，not running 不算 running）=="
    local dir; dir="$(setup_scenario kernel_agent_not_running)"
    agent_fixture "${dir}" shutong.kernel "not running" 1
    run_scenario kernel_agent_not_running
    assert_eq "kernel_agent_not_running: 退出码 1" "1" "$(cat "${dir}/rc")"
    assert_grep "kernel_agent_not_running: FAIL 行含 state=not running" '^\[FAIL\] launchd 代理.*state=not running' "${dir}/out.txt"
}

scenario_agent_unloaded() {
    echo "== 场景 8（附加）：代理未加载 → WARN 不算 FAIL =="
    local dir; dir="$(setup_scenario agent_unloaded)"
    rm -f "${dir}/launchctl/com.shutong.log-rotate"
    run_scenario agent_unloaded
    assert_eq "agent_unloaded: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "agent_unloaded: launchd WARN 行点名未加载" '^\[WARN\] launchd 代理.*未加载.*com\.shutong\.log-rotate' "${dir}/out.txt"
    assert_eq "agent_unloaded: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_no_token() {
    echo "== 场景 9：无令牌 → 跳过需鉴权检查记 WARN，退出码 0 =="
    local dir; dir="$(setup_scenario no_token)"
    rm -f "${dir}/st_home/cli_token"
    local SC_METRICS_CODE=401 SC_AUTH_CODE=200   # 无令牌时主探测 401 → 走鉴权豁免面（真实形态）
    run_scenario no_token
    assert_eq "no_token: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "no_token: 4a 记 WARN 跳过" '^\[WARN\] 模型失败快信号.*令牌缺失' "${dir}/out.txt"
    assert_grep "no_token: 内核存活经鉴权豁免面 OK" '^\[OK\]   内核存活.*鉴权豁免面' "${dir}/out.txt"
    assert_eq "no_token: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
    assert_not_grep "no_token: 未请求需鉴权的 llm/health" '/api/v2/llm/health' "${dir}/markers/curl"
    assert_grep "no_token: 鉴权豁免面被调" '/api/auth/status' "${dir}/markers/curl"
    if [ -f "${dir}/markers/curl-auth" ]; then
        fail_a "no_token: 无令牌时不应送出鉴权头"
    else
        pass_a "no_token: 无令牌时未送鉴权头"
    fi
}

scenario_graph_backlog_stale() {
    echo "== 场景 10：图谱有积压且完成行停更 >3 天 → WARN，退出码 0 =="
    local dir; dir="$(setup_scenario graph_backlog_stale)"
    local i t5d
    for i in 1 2 3; do echo x > "${dir}/inbox/extra-${i}.md"; done   # 2+3=5 个 .md
    echo x > "${dir}/inbox/extra.txt"                                # 非 md 不计数
    t5d="$(utc_rfc3339 -5d)"
    sqlite3 "${dir}/st_home/kernel.db" "UPDATE kg_ledger SET updated_at='${t5d}';"   # 完成行也停更
    run_scenario graph_backlog_stale
    assert_eq "graph_backlog_stale: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "graph_backlog_stale: 图谱 WARN 行" '^\[WARN\] 图谱新鲜度.*图谱抽取停滞' "${dir}/out.txt"
    assert_grep "graph_backlog_stale: 详情含积压 5>3" '收件箱 5 个 \.md > 账本完成 3 行' "${dir}/out.txt"
    assert_grep "graph_backlog_stale: 批量失败仍 OK（0 个）" '^\[OK\]   图谱批量失败 — 近 24h 失败 0 个' "${dir}/out.txt"
    assert_eq "graph_backlog_stale: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_graph_batch_failures() {
    echo "== 场景 10b（新增）：失败行刚刷新、完成行停更 → 新鲜度仍 WARN 停滞 + 批量失败 WARN =="
    local dir; dir="$(setup_scenario graph_batch_failures)"
    local i t5d t1h
    for i in 1 2 3; do echo x > "${dir}/inbox/extra-${i}.md"; done   # 5 个 .md，账本完成 3 行 → 积压
    t5d="$(utc_rfc3339 -5d)"
    t1h="$(utc_rfc3339 -1H)"
    # 完成行停更 5 天；failed 行 1h 前批量刷入 51 个（模拟整批失败：
    # 旧版内核整轮全败按文件记账——若「末次更新」看全表会被刷成「刚刚」误报推进）
    sqlite3 "${dir}/st_home/kernel.db" "UPDATE kg_ledger SET updated_at='${t5d}'; INSERT INTO kg_ledger(file,sig,status,n_ent,n_rel,updated_at) SELECT 'f'||value,'1:1:10','failed',0,0,'${t1h}' FROM (WITH RECURSIVE c(value) AS (SELECT 1 UNION ALL SELECT value+1 FROM c WHERE value<51) SELECT value FROM c);"
    run_scenario graph_batch_failures
    assert_eq "graph_batch_failures: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "graph_batch_failures: 新鲜度仍 WARN 停滞（完成行口径）" '^\[WARN\] 图谱新鲜度.*图谱抽取停滞.*完成行末次更新' "${dir}/out.txt"
    assert_grep "graph_batch_failures: 批量失败 WARN 含数量" '^\[WARN\] 图谱批量失败.*批量失败 51 个文件' "${dir}/out.txt"
    assert_eq "graph_batch_failures: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_wal_uncheckpointed() {
    echo "== 场景 10c：失败行只在未 checkpoint 的 WAL 里 → 批量失败仍须读到（WARN）=="
    local dir db t1h imm
    dir="$(setup_scenario wal_uncheckpointed)"; db="${dir}/st_home/kernel.db"
    if ! hold_conn writer "${db}" || ! hold_conn reader "${db}"; then
        fail_a "wal_uncheckpointed: 常驻连接未就绪，场景无法成立"
        release_held_conns
        return
    fi
    t1h="$(utc_rfc3339 -1H)"
    sqlite3 "${db}" "INSERT INTO kg_ledger(file,sig,status,n_ent,n_rel,updated_at) SELECT 'w'||value,'1:1:10','failed',0,0,'${t1h}' FROM (WITH RECURSIVE c(value) AS (SELECT 1 UNION ALL SELECT value+1 FROM c WHERE value<51) SELECT value FROM c);"
    # 前提：WAL 确实留有未 checkpoint 的帧（reader 读事务压住，写库连接关库也截不断）
    if [ -s "${db}-wal" ]; then pass_a "wal_uncheckpointed: 夹具 WAL 非空（51 行已提交未落盘）"; else fail_a "wal_uncheckpointed: 夹具 WAL 为空——场景失去意义"; fi
    # 对照：immutable 快照读看不到这些行（旧口径的盲区）
    imm="$(sqlite3 "file:${db}?immutable=1" "SELECT COUNT(*) FROM kg_ledger WHERE status='failed';" 2>&1)"
    assert_eq "wal_uncheckpointed: 快照读看不到 WAL 行（盲区前提）" "0" "${imm}"
    run_scenario wal_uncheckpointed
    release_held_conns
    assert_grep "wal_uncheckpointed: 批量失败 WARN 读到 WAL 行" '^\[WARN\] 图谱批量失败.*批量失败 51 个文件' "${dir}/out.txt"
    assert_grep "wal_uncheckpointed: 图谱新鲜度不受影响（完成行仍 3）" '^\[OK\]   图谱新鲜度' "${dir}/out.txt"
    assert_eq "wal_uncheckpointed: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_zero_success_72h() {
    echo "== 场景 11：近 72h 模型零成功而夜间链已跑 → WARN，退出码 0 =="
    local dir; dir="$(setup_scenario zero_success_72h)"
    local t100 t24 t30 t48
    t100="$(utc_rfc3339 -100H)"; t24="$(utc_rfc3339 -24H)"; t30="$(utc_rfc3339 -30H)"; t48="$(utc_rfc3339 -48H)"
    sqlite3 "${dir}/st_home/kernel.db" "DELETE FROM llm_usage; INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES('${t100}',10,5,'zhipu','crystal','r0','sync'); DELETE FROM jobs; INSERT INTO jobs(id,kind,label,argv,status,exit_code,progress,log,created_at,finished_at,retry_of,attempt,max_attempts,next_attempt_at) VALUES (1,'refresh_kernel','内核夜间链','[]','done',0,'1','','${t24}','${t24}',NULL,1,1,NULL),(2,'refresh_kernel','内核夜间链','[]','done',0,'1','','${t30}','${t30}',NULL,1,1,NULL),(3,'refresh_kernel','内核夜间链','[]','done',0,'1','','${t48}','${t48}',NULL,1,1,NULL);"
    run_scenario zero_success_72h
    assert_eq "zero_success_72h: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "zero_success_72h: 4b WARN 行" '^\[WARN\] 模型零成功\(72h\).*模型 72 小时零成功调用' "${dir}/out.txt"
    assert_grep "zero_success_72h: 详情含夜间链完成 3 次" 'refresh_kernel 完成 3 次' "${dir}/out.txt"
    assert_eq "zero_success_72h: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_disk_warn() {
    echo "== 场景 12：磁盘剩余 5GB（<8GB）→ WARN，退出码 0 =="
    local dir; dir="$(setup_scenario disk_warn)"
    local SC_DF_AVAIL_KB=5242880
    run_scenario disk_warn
    assert_eq "disk_warn: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "disk_warn: 磁盘 WARN 行" '^\[WARN\] 磁盘余量.*<8GB' "${dir}/out.txt"
    assert_grep "disk_warn: df 桩被调" '-k' "${dir}/markers/df"
}

scenario_disk_fail() {
    echo "== 场景 13：磁盘剩余 2GB（<3GB）→ FAIL，退出码 1 =="
    local dir; dir="$(setup_scenario disk_fail)"
    local SC_DF_AVAIL_KB=2097152
    run_scenario disk_fail
    assert_eq "disk_fail: 退出码 1" "1" "$(cat "${dir}/rc")"
    assert_grep "disk_fail: 磁盘 FAIL 行" '^\[FAIL\] 磁盘余量.*<3GB' "${dir}/out.txt"
}

scenario_db_malformed() {
    echo "== 场景 14（附加）：kernel.db malformed → 涉库项 WARN「库读取失败，跳过」，不算 FAIL =="
    local dir; dir="$(setup_scenario db_malformed)"
    dd if=/dev/urandom of="${dir}/st_home/kernel.db" bs=4096 seek=1 count=8 conv=notrunc status=none
    run_scenario db_malformed
    assert_eq "db_malformed: 退出码 0" "0" "$(cat "${dir}/rc")"
    assert_grep "db_malformed: 4b 记 WARN 库读取失败" '^\[WARN\] 模型零成功\(72h\) — 库读取失败，跳过' "${dir}/out.txt"
    assert_grep "db_malformed: 图谱记 WARN 库读取失败" '^\[WARN\] 图谱新鲜度 — 库读取失败，跳过' "${dir}/out.txt"
    assert_eq "db_malformed: 无 FAIL" "0" "$(grep -c '^\[FAIL\]' "${dir}/out.txt")"
}

scenario_kernel_down() {
    echo "== 场景 15（附加）：内核两探皆非 200 → FAIL，退出码 1 =="
    local dir; dir="$(setup_scenario kernel_down)"
    local SC_METRICS_CODE=000 SC_AUTH_CODE=000
    run_scenario kernel_down
    assert_eq "kernel_down: 退出码 1" "1" "$(cat "${dir}/rc")"
    assert_grep "kernel_down: 内核存活 FAIL 行" '^\[FAIL\] 内核存活' "${dir}/out.txt"
    assert_grep "kernel_down: 详情含 kickstart 指引" 'launchctl kickstart -k' "${dir}/out.txt"
}

# ── 主流程 ───────────────────────────────────────────────────────────────
BASH_VER="$(/bin/bash --version | head -1 | sed 's/.*version //;s/(.*//')"
echo "health_check.sh 自测（/bin/bash ${BASH_VER}）"
echo "临时目录: ${TMP_BASE}（留档查证，不自动清理）"

# 0) 语法门
if /bin/bash -n "${HEALTH_CHECK}" 2> "${TMP_BASE}/syntax-health_check.err"; then
    pass_a "bash -n health_check.sh"
else
    fail_a "bash -n health_check.sh"; cat "${TMP_BASE}/syntax-health_check.err"
fi
if /bin/bash -n "${SELFTEST_PATH}" 2> "${TMP_BASE}/syntax-selftest.err"; then
    pass_a "bash -n health_check_selftest.sh"
else
    fail_a "bash -n health_check_selftest.sh"; cat "${TMP_BASE}/syntax-selftest.err"
fi

write_stubs

# 真实主目录快照（前）——只读 find/stat
snapshot_real_home "${TMP_BASE}/real-home.before"

scenario_all_green
scenario_trend_stale
scenario_last_failure
scenario_api_last_success_recovered
scenario_legacy_kernel_no_key
scenario_llm_health_http_error
scenario_log_fallback_fail
scenario_log_fallback_recovered
scenario_log_fallback_db_recovered
scenario_agent_exit_nonzero
scenario_kernel_agent_not_running
scenario_agent_unloaded
scenario_no_token
scenario_graph_backlog_stale
scenario_graph_batch_failures
scenario_wal_uncheckpointed
scenario_zero_success_72h
scenario_disk_warn
scenario_disk_fail
scenario_db_malformed
scenario_kernel_down

# 全局：所有场景输出与标记文件均不得出现假令牌
leak_out="$(grep -rlE -- "${FAKE_TOKEN}" "${TMP_BASE}"/*/out.txt 2>/dev/null || true)"
if [ -z "${leak_out}" ]; then pass_a "全部场景: 输出不含假令牌"; else fail_a "输出泄漏假令牌: ${leak_out}"; fi
leak_marker="$(grep -rlE -- "${FAKE_TOKEN}" "${TMP_BASE}"/*/markers 2>/dev/null || true)"
if [ -z "${leak_marker}" ]; then pass_a "全部场景: 桩标记文件不含假令牌"; else fail_a "标记泄漏假令牌: ${leak_marker}"; fi

# 全局：鉴权头只走标准输入配置（curl -K -），不得出现在任何 curl 命令行参数里
argv_hdr="$(grep -l 'x-shutong-key' "${TMP_BASE}"/*/markers/curl-argv 2>/dev/null || true)"
if [ -z "${argv_hdr}" ]; then pass_a "全部场景: 鉴权头不出现在 curl 命令行参数"; else fail_a "鉴权头进了 curl 命令行参数: ${argv_hdr}"; fi

# 全局：每个场景的巡检头都显示夹具 home 与桩内核地址——覆盖项在真实运行里生效的结构性证据
# （health_check 只由 $HOME / ST_HEALTH_* 推导路径，脚本内无硬编码主目录——真实 ~/.shutong 不可达）
iso_bad=""
for d in "${TMP_BASE}"/*/; do
    [ -f "${d}out.txt" ] || continue
    if ! grep -q "home=${d}st_home｜kernel=http://selftest.invalid" "${d}out.txt"; then iso_bad="${iso_bad}${d} "; fi
done
if [ -z "${iso_bad}" ]; then pass_a "全部场景: 巡检头均指向夹具 home 与桩内核地址"; else fail_a "巡检头未指向夹具（覆盖项未生效）: ${iso_bad}"; fi
if grep -qE '/Users/[^/]+/\.shutong' "${SELFTEST_DIR}/health_check.sh" 2>/dev/null; then
    fail_a "health_check.sh 不得硬编码真实主目录路径"
else
    pass_a "health_check.sh 未硬编码真实主目录路径"
fi

# 真实主目录快照（后）+ 比对：文件名集合须不变（只比有无，不比 mtime——本地默认实例，
# 内核在线时 kernel.log / 库文件 mtime 必然随写入抖动；集合变化=本脚本在真实目录建/删了文件，
# 或生产内核恰好并发建文件——夜间任务运行期间可复跑确认）
snapshot_real_home "${TMP_BASE}/real-home.after"
if diff -q "${TMP_BASE}/real-home.before" "${TMP_BASE}/real-home.after" > /dev/null 2>&1; then
    pass_a "真实 ~/.shutong 文件名集合运行前后不变（全程未建/删文件）"
else
    fail_a "真实 ~/.shutong 文件名集合运行前后变化（下列仅路径，不含内容；若非本脚本所为=生产内核并发建文件，可复跑确认）"
    diff "${TMP_BASE}/real-home.before" "${TMP_BASE}/real-home.after" 2>/dev/null | grep '^[<>]' | head -20
fi

echo
if [ "${N_FAILED}" -eq 0 ]; then
    echo "自测结果：${N_ASSERT} 条断言全部通过"
    exit 0
fi
echo "自测结果：${N_ASSERT} 条断言中 ${N_FAILED} 条失败"
exit 1
