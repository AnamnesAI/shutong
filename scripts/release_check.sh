#!/usr/bin/env bash
# ============================================================================
# scripts/release_check.sh —— P1 发版门：八步序列可执行工件。
# Check local builds, evaluation results, release history and documentation.
# ST_EVAL_TREND_SOFT=1 keeps trend regressions advisory.
# ST_FROZEN_CHECK may specify a local, external evaluation script.
umask 077
set -u
set -o pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CALL_PWD="$(pwd)"
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  case "$CARGO_TARGET_DIR" in
    /*) TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  TARGET_DIR="$ROOT/target"
fi
export CARGO_TARGET_DIR="$TARGET_DIR"
STCLI="$TARGET_DIR/release/st-cli"
APP="$ROOT/desktop/src-tauri/target/release/bundle/macos/Shutong.app"
BIN_APP="$APP/Contents/MacOS/app"
BIN_KR="$APP/Contents/MacOS/st-kernel"
BIN_CLI="$TARGET_DIR/release/st-cli"   # 薄客户端包实际发布件（publish_updater 第三层同口径）
BIN_MCP="$TARGET_DIR/release/st-mcp"
BASE="${ST_CLI_BASE:-http://127.0.0.1:8431}"   # eval 先注 base（缺省生产只读）

TMP="$(mktemp -d /tmp/st-release.XXXXXXXX)" || exit 1
FROZEN_SKIPPED=0
EVAL_SKIPPED=0
LOG_TEST1="$TMP/cargo-test-parallel.log"
LOG_TEST2="$TMP/cargo-test-serial.log"
LOG_EVAL_S="$TMP/eval-strict.stdout"
LOG_EVAL_L="$TMP/eval-lenient.stdout"
LOG_REBUILD="$TMP/st-cli-rebuild.log"   # C1：第 2 步前置强制重建的 cargo 输出（不淹没门日志）
LOG_FROZEN="$TMP/eval-frozen-run.log"
RMD_STRICT="$TMP/eval-strict.md";  RJSON_STRICT="$TMP/eval-strict.json"
RMD_LEN="$TMP/eval-lenient.md";    RJSON_LEN="$TMP/eval-lenient.json"

STEP_NAMES=("测试门" "泄漏门" "eval严格跑" "lenient留痕" "冻结门" "未推计数" "引导同步门" "eval趋势门")

mkdir -p "$TMP"

# ── 进度渲染：$1=失败步序号（传 步数+1 表示全绿；<失败=✅，=失败=⛔，>失败=·）──
render_progress() {
  local fail_at="$1" i=0 mark="" out=""
  for name in "${STEP_NAMES[@]}"; do
    i=$((i + 1))
    if [ "$i" -eq 5 ] && [ "$FROZEN_SKIPPED" = 1 ]; then mark="SKIP "
    elif { [ "$i" -eq 3 ] || [ "$i" -eq 4 ] || [ "$i" -eq 8 ]; } && [ "$EVAL_SKIPPED" = 1 ]; then mark="SKIP "
    elif [ "$i" -lt "$fail_at" ]; then mark="✅"
    elif [ "$i" -eq "$fail_at" ]; then mark="⛔"
    else mark="·"; fi
    out="${out}${mark}${i}${name} "
  done
  echo "进度：$out"
}

step_header() {
  echo ""
  echo "═══ 第 $1/${#STEP_NAMES[@]} 步【${STEP_NAMES[$(( $1 - 1 ))]}】═══"
}

fail() {  # $1=步序号 $2=失败原因
  echo "" >&2
  echo "⛔ 第 $1 步【${STEP_NAMES[$(( $1 - 1 ))]}】失败：$2" >&2
  render_progress "$1" >&2
  exit 1
}

# ── cargo test 结果行汇总：$1=日志 $2=字段（passed/failed）→ 总数 ──────────────
sum_test_field() {
  awk -v f="$2" '
    /^test result:/ {
      for (i = 1; i < NF; i++)
        if ($i ~ /^[0-9]+$/ && $(i + 1) == f ";") { s += $i; break }
    }
    END { print s + 0 }' "$1"
}

# ── eval report.json → 每模式一行（stdout）：
# M <mode> <锚区correct> <锚区total> <锚区trap> <temporal correct> <total> <trap>
parse_eval_json() {
  python3 - "$1" <<'PY'
import json, sys
try:
    d = json.load(open(sys.argv[1]))
    pm = d["summary"]["per_mode"]; bk = d["summary"]["by_kind"]
except Exception as e:
    sys.exit(f"report.json 结构异常: {e}")
for m in ("vector", "bm25", "hybrid"):
    a = pm.get(m, {}); t = bk.get(m, {}).get("temporal", {})
    print(f"M {m} {a.get('correct', -1)} {a.get('total', -1)} {a.get('trap_count', -1)} "
          f"{t.get('correct', -1)} {t.get('total', -1)} {t.get('trap_count', -1)}")
PY
}

# ── 三模式分数+temporal trap 打表：$1=标题 $2=parse_eval_json 输出 ─────────────
print_eval_scores() {
  local tag m ac an at tc tn tt
  echo "$1"
  while read -r tag m ac an at tc tn tt; do
    [ "$tag" = "M" ] || continue
    echo "  $m ：锚区 ${ac}/${an} ｜ trap ${at} ‖ temporal ${tc}/${tn} ｜ trap ${tt}"
  done <<< "$2"
}

# ── ：eval strict 分数落仓趋势文件（尽力而为：任何失败仅 ⚠ 告警，绝不 fail 发版门）──
# $1=strict report json 路径；$2=source 标签（缺省 release_check；C1-⑤ temporal 短腿行传
# release_check_temporal_leg——eval_trend_gate 只认 source==release_check，短腿行天然不进门
# 比较，杜绝「一行 k5+一行 k15」跨口径误比）；$3=note 注记（缺省空=不带 note 字段；主行
# 支持 ST_EVAL_TREND_NOTE 环境变量注入一次性口径切换注记）。落仓行字段：ts/git_sha/version/
# source/strict/set/score/trap_anchor/trap_temporal/by_kind/rank_metrics/note（by_kind 取
# summary 直下；rank_metrics 从 summary.per_mode.<mode>.rank_metrics 按车道收集，有就带没有
# 就省）。score=hybrid 锚区 correct_rate（趋势文件既有口径以 hybrid 为头条）；
# trap_anchor=per_mode 各模式 trap_count 合计、trap_temporal=by_kind 各模式 temporal.trap_count
# 合计（同第 3 步观测行口径）。目标文件缺省 docs/eval-trend.jsonl（仓根相对），可用
# ST_EVAL_TREND_FILE 覆盖（相对路径按仓根解析）；`>>` 追加不覆盖；lenient 不落仓（只 strict）。
append_eval_trend() {
  local json_file="$1" trend ts
  local src="${2:-release_check}" note="${3:-}"
  trend="${ST_EVAL_TREND_FILE:-docs/eval-trend.jsonl}"
  case "$trend" in /*) ;; *) trend="$ROOT/$trend" ;; esac
  ts=$(date -u +%FT%TZ)
  mkdir -p "$(dirname "$trend")" 2>/dev/null
  if /usr/bin/python3 - "$json_file" "$ROOT" "$ts" "$src" "$note" <<'PY' >> "$trend"
import json, os, subprocess, sys
try:
    jf, root, ts = sys.argv[1], sys.argv[2], sys.argv[3]
    src = sys.argv[4] or "release_check"                        # C1-⑤：source 可参数化（短腿行独立标签）
    note = sys.argv[5] if len(sys.argv) > 5 else ""
    d = json.load(open(jf))
    pm = d["summary"]["per_mode"]                               # 锚区三模式统计
    bk = d["summary"].get("by_kind") or {}                      # 分 kind 桶（temporal 在此）
    row = {
        "ts": ts,
        "source": src, "strict": True,
        "set": (d.get("mode") or {}).get("set"),                # --set 参数值（json mode.set）
        "score": (pm.get("hybrid") or {}).get("correct_rate"),  # headline：hybrid 锚区 correct_rate
        "trap_anchor": sum(int((pm.get(m) or {}).get("trap_count") or 0) for m in pm),
        "trap_temporal": sum(int(((bk.get(m) or {}).get("temporal") or {}).get("trap_count") or 0) for m in bk),
    }
    for k in ("by_kind",):                                       # by_kind：顶层或 summary 直下（既有落点）
        v = d.get(k) if d.get(k) is not None else (d.get("summary") or {}).get(k)
        if v is not None:
            row[k] = v
    # 排序指标的实际落点是 summary.per_mode.<mode>.rank_metrics（每车道一个），
    # 顶层与 summary 直下均不存在——按车道收集成 {mode: rank_metrics}，空则省略。
    rm = {m: mv["rank_metrics"] for m, mv in pm.items()
          if isinstance(mv, dict) and mv.get("rank_metrics") is not None}
    if rm:
        row["rank_metrics"] = rm
    if note:
        row["note"] = note                                       # C1-⑤：一次性口径注记（K 切换/短腿说明）
    row["version"] = json.load(open(os.path.join(root, "desktop/src-tauri/tauri.conf.json")))["version"]
    try:
        sha = subprocess.run(["git", "-C", root, "rev-parse", "--short", "HEAD"],
                             capture_output=True, text=True, timeout=10).stdout.strip()
    except Exception:
        sha = ""
    row["git_sha"] = sha or "nogit"                             # 非 git 环境 → nogit
    order = ["ts", "git_sha", "version", "source", "strict", "set", "score",
             "trap_anchor", "trap_temporal", "by_kind", "rank_metrics", "note"]
    print(json.dumps({k: row[k] for k in order if k in row}))
except Exception as e:
    sys.exit(f"eval 趋势行组装失败: {e}")                        # stderr 一行、无 traceback、退出码 1
PY
then
    echo "◎ eval strict 分数已追加趋势 ${trend}（source=${src}）"
  else
    echo "⚠ eval 趋势落仓失败（尽力而为，不影响发版门）：${json_file} → ${trend}（原因见上）" >&2
  fi
}

# ── B9+A1：第 8 道门——eval 趋势门（跨发版对比 hybrid MRR，A1 硬化为默认阻断）──────
# 读趋势文件（$ST_EVAL_TREND_FILE 缺省 docs/eval-trend.jsonl，仓根相对解析，与
# append_eval_trend 同口径），取最近两行合格行（source==release_check 且 strict==true
# 且带 rank_metrics.hybrid.mrr）：latest=本轮（第 3 步刚 append 过）、prev=上一轮。
# mrr_drop=(prev-latest)/prev：>5% → 默认阻断（rc=2，调用方 fail 第 8 步）——A1 硬化
# ST_EVAL_TREND_SOFT=1 降为告警
# （rc=1 不否决，软模式：紧急发版用，需在留痕说明原因——防预期内语料大清洗合理下探
# 卡死发版）；≤5%/持平/上涨 → ◎ 通过；合格行 <2 → SKIP 留痕（首次发版前必然 SKIP，
# 合法态）；prev.mrr 为 0 或解析异常 → 无法判定按尽力而为 ⚠ 告警不 fail（数据问题≠
# 质量回归，同 B8 语义）。本门只读趋势文件绝不写。
# 返回码：0=pass/skip、1=报警不否决（软模式/prev=0/解析异常）、2=默认阻断（调用方 fail 8）。
eval_trend_gate() {
  local trend rc=0
  trend="${ST_EVAL_TREND_FILE:-docs/eval-trend.jsonl}"
  case "$trend" in /*) ;; *) trend="$ROOT/$trend" ;; esac
  if [ ! -f "$trend" ]; then
    echo "SKIP 趋势数据不足（需 ≥2 轮 release_check 落仓），第 8 道门观察期跳过（趋势文件不存在：${trend}）"
    return 0
  fi
  /usr/bin/python3 - "$trend" <<'PY' || rc=$?
import json, os, sys

THRESH = 0.05  # 跌幅阈值（跌幅超 5% 默认阻断发布）
SOFT = os.environ.get("ST_EVAL_TREND_SOFT") == "1"  # 紧急逃生口：软模式降回 B9 报警制（不否决）

try:
    qualified = []  # 合格行 (行号, mrr, 行对象)：source==release_check 且 strict==true 且带 rank_metrics.hybrid.mrr
    with open(sys.argv[1], encoding="utf-8") as f:
        for no, line in enumerate(f, 1):
            line = line.strip()
            if not line:
                continue
            try:
                r = json.loads(line)
            except Exception:
                print(f"⚠ 趋势文件第 {no} 行非合法 JSON，尽力而为忽略该行")   # 坏行不拦门，按 B8 尽力而为语义
                continue
            if not isinstance(r, dict):
                continue
            if r.get("source") != "release_check" or r.get("strict") is not True:
                continue                                                     # monthly 手工行等非 release_check 落仓行不参与
            rm = r.get("rank_metrics")
            hy = rm.get("hybrid") if isinstance(rm, dict) else None
            mrr = hy.get("mrr") if isinstance(hy, dict) else None
            if not isinstance(mrr, (int, float)) or isinstance(mrr, bool):
                continue                                                     # 无 rank_metrics.hybrid.mrr（B7 修正前旧落仓行）不参与
            qualified.append((no, float(mrr), r))
    if len(qualified) < 2:
        print(f"SKIP 趋势数据不足（需 ≥2 轮 release_check 落仓），第 8 道门观察期跳过（合格行 {len(qualified)} 轮）")
        sys.exit(0)
    no_p, prev, r_p = qualified[-2]
    no_l, latest, r_l = qualified[-1]
    if not prev:  # prev.mrr 为 0（缺失已在过滤段排除）→ 无法判定
        print(f"⚠ prev hybrid MRR=0（第 {no_p} 行 ts={r_p.get('ts')}）无法判定跌幅——人工归因检索质量（观察期报警，不否决）")
        sys.exit(1)
    drop = round((prev - latest) / prev, 6)  # 1e-6 取整消浮点噪声：恰 5% 边界（如 0.90→0.855）须判 ≤ 阈值内通过，不得被 0.0500000…004 误报警
    if drop > THRESH:
        if SOFT:
            print(f"⚠ hybrid MRR 跌幅超 5%（软模式：紧急发版用，需在留痕说明原因）：prev {prev:.4f}（第 {no_p} 行 ts={r_p.get('ts')}）→ latest {latest:.4f}（第 {no_l} 行 ts={r_l.get('ts')}），跌幅 {drop:.1%}——请人工归因检索质量回归（软模式报警，不否决发版）")
            sys.exit(1)
        print(f"⛔ hybrid MRR 跌幅超 5%：prev {prev:.4f}（第 {no_p} 行 ts={r_p.get('ts')}）→ latest {latest:.4f}（第 {no_l} 行 ts={r_l.get('ts')}），跌幅 {drop:.1%}——检索质量回归=不可发版（默认阻断发布；预期内下探可用 ST_EVAL_TREND_SOFT=1 软模式并在留痕说明原因）")
        sys.exit(2)
    if drop > 0:
        print(f"◎ eval 趋势门通过：latest hybrid MRR {latest:.4f}（较 prev {prev:.4f} 跌 {drop:.1%}，≤5% 阈值内）")
    else:
        print(f"◎ eval 趋势门通过：latest hybrid MRR {latest:.4f}（较 prev {prev:.4f} 持平或上涨）")
except Exception as e:
    print(f"⚠ eval 趋势门解析异常（尽力而为告警，不否决）：{e}")
    sys.exit(1)
PY
  return "$rc"
}

# ── 模型指纹硬门：核对 strict eval stdout 与 MODEL.lock 一致性 ──
# 修完 st-cli eval 探测空转后，此处收口为硬门——缺失/未锁/不符均拦截
# （先于 append_eval_trend 执行，防异模型结果污染 docs/eval-trend.jsonl）。
# 紧急逃生口：ST_EVAL_MODEL_SOFT=1 降回报警放行（rc=1，须在留痕说明原因）。
# 返回码：0=通过、1=软模式告警放行、2=硬拦截（调用方 fail 3）。
eval_model_lock_gate() {
  local log_file="$1" bad_line="" ok_line="" detail=""
  [ -f "$log_file" ] || {
    echo "⛔ 模型指纹门拦截：缺少 eval 日志文件（${log_file}）" >&2
    return 2
  }
  bad_line=$(grep -E 'unlocked-model' "$log_file" | head -1 || true)
  ok_line=$(grep -E '^模型指纹一致 [0-9a-fA-F]{16}$' "$log_file" | head -1 || true)
  if [ -z "$bad_line" ] && [ -n "$ok_line" ]; then
    echo "◎ 模型指纹门通过：${ok_line}"
    return 0
  fi
  detail="${bad_line:-未检出「模型指纹一致 <16位hex>」输出行}"
  if [ "${ST_EVAL_MODEL_SOFT:-0}" = "1" ]; then
    echo "⚠ 模型指纹门未过（ST_EVAL_MODEL_SOFT=1 软模式放行，须在留痕说明原因）：${detail}"
    return 1
  fi
  echo "⛔ 模型指纹门拦截：${detail}——请核对模型文件与 docs/evals/MODEL.lock（预期内换模型请先 st-cli eval --lock-model；紧急放行可用 ST_EVAL_MODEL_SOFT=1 并在留痕说明原因）" >&2
  return 2
}

# ── trap 归因模板：人工裁决 A/B 后继续（不自动 fail）；$1=步序号 ────────────────
ask_attribution() {
  local step="$1" ans=""
  cat <<TPL
── ⚠ trap 归因模板（人工裁决，不自动 fail）──
strict eval 触发 trap（exit 3=合法结果态）：滚动库 trap 有两类已证无辜成因，须人工归因：
  A —— 跨二进制冻结对照已证代码无罪（同代码对冻结快照 trap 恒定；第 5 步冻结门将当场复核此判断）
  B —— 当日语料入库证据（temporal 题 gold/decoy 涉及当日新入库语料，跨期窗口误配）
请输入 A 或 B（选择将记入本次发版留痕）：
TPL
  while :; do
    if ! read -r ans; then fail "$step" "未获得人工裁决输入（EOF）——归因模板需要 A/B 选择"; fi
    case "$ans" in
      A|a) echo "◎ 归因记录：选择 A（跨二进制冻结对照已证代码无罪）——trap 源于滚动语料/环境，非代码回归"; return ;;
      B|b) echo "◎ 归因记录：选择 B（当日语料入库证据）——当日新语料入库致 temporal 跨期窗口误配"; return ;;
      *)   echo "无效输入「${ans}」，请输入 A 或 B：" ;;
    esac
  done
}

append_flag_if_missing() {
  local current="$1" flag="$2"
  case " $current " in
    *" $flag "*) printf '%s' "$current" ;;
    *)
      if [ -n "$current" ]; then
        printf '%s %s' "$current" "$flag"
      else
        printf '%s' "$flag"
      fi
      ;;
  esac
}

ensure_path_remap_flags() {
  local home_dir="${HOME:-}"
  [ -n "$home_dir" ] || return 0
  RUSTFLAGS="$(append_flag_if_missing "${RUSTFLAGS:-}" "--remap-path-prefix=${home_dir}=/buildhome")"
  CFLAGS="$(append_flag_if_missing "${CFLAGS:-}" "-ffile-prefix-map=${home_dir}=/buildhome")"
  CXXFLAGS="$(append_flag_if_missing "${CXXFLAGS:-}" "-ffile-prefix-map=${home_dir}=/buildhome")"
  export RUSTFLAGS CFLAGS CXXFLAGS
}

scan_binaries_for_leaks() {
  local leak_user="$1"
  shift
  local pattern='sk-[A-Za-z0-9-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[A-Z0-9]{12,}'
  local filter='[0-9]|ghp_|AKIA'
  if [ -n "$leak_user" ]; then
    pattern="${pattern}|${leak_user}"
    filter="${filter}|${leak_user}"
  fi
  strings -a "$@" 2>/dev/null | grep -oE "$pattern" | grep -cE "$filter" || true
}

should_run_eval_gates() {
  local repo_root="$1"
  if [ "${ST_REQUIRE_EVAL:-0}" = "1" ]; then
    return 0
  fi
  [ -s "$repo_root/docs/evals/MODEL.lock" ]
}

resolve_release_remote_ref() {
  local repo_root="$1"
  if [ -n "${ST_RELEASE_REMOTE:-}" ]; then
    printf '%s/main\n' "$ST_RELEASE_REMOTE"
    return 0
  fi
  if git -C "$repo_root" remote | grep -qx 'github'; then
    printf 'github/main\n'
    return 0
  fi
  printf 'origin/main\n'
}

if [ "${ST_RELEASE_CHECK_SOURCE_ONLY:-0}" = "1" ]; then
  return 0 2>/dev/null || exit 0
fi

echo "── release_check：发版八步门 ── $(date '+%Y-%m-%d %H:%M:%S')"
echo "仓库：$ROOT ｜ eval base：$BASE"

# ══════════════════════ 第 1 步：测试门 ══════════════════════
step_header 1
TEST_HOME="$TMP/test-home"
TEST_ST_HOME="$TMP/test-st-home"
TEST_RUSTUP_HOME="${RUSTUP_HOME:-${HOME:+$HOME/.rustup}}"
TEST_CARGO_HOME="${CARGO_HOME:-${HOME:+$HOME/.cargo}}"
mkdir -p "$TEST_HOME" "$TEST_ST_HOME"
echo "… cargo test --locked --workspace（并行，隔离环境）"
( cd "$ROOT" && RUSTUP_HOME="$TEST_RUSTUP_HOME" CARGO_HOME="$TEST_CARGO_HOME" HOME="$TEST_HOME" ST_HOME="$TEST_ST_HOME" ST_PBKDF2_ITERS=1000 ST_AUTH_MIRROR=0 ST_VAULT=0 cargo test --locked --workspace ) 2>&1 | tee "$LOG_TEST1"
rc=$?
[ "$rc" -eq 0 ] || fail 1 "cargo test（并行）退出码 ${rc}（日志 ${LOG_TEST1}）"
P1=$(sum_test_field "$LOG_TEST1" passed); F1=$(sum_test_field "$LOG_TEST1" failed)
[ "$F1" -eq 0 ] && [ "$P1" -gt 0 ] || fail 1 "并行跑 failed=${F1} passed=${P1}（须 0 failed，日志 ${LOG_TEST1}）"

echo "… cargo test --locked --workspace -- --test-threads=1（单线程，隔离环境）"
( cd "$ROOT" && RUSTUP_HOME="$TEST_RUSTUP_HOME" CARGO_HOME="$TEST_CARGO_HOME" HOME="$TEST_HOME" ST_HOME="$TEST_ST_HOME" ST_PBKDF2_ITERS=1000 ST_AUTH_MIRROR=0 ST_VAULT=0 cargo test --locked --workspace -- --test-threads=1 ) 2>&1 | tee "$LOG_TEST2"
rc=$?
[ "$rc" -eq 0 ] || fail 1 "cargo test（单线程）退出码 ${rc}（日志 ${LOG_TEST2}）"
P2=$(sum_test_field "$LOG_TEST2" passed); F2=$(sum_test_field "$LOG_TEST2" failed)
[ "$F2" -eq 0 ] && [ "$P2" -gt 0 ] || fail 1 "单线程跑 failed=${F2} passed=${P2}（须 0 failed，日志 ${LOG_TEST2}）"
echo "✅ 第 1 步过：测试门——并行 passed=${P1} failed=0 ｜ 单线程 passed=${P2} failed=0 ｜ passed 总数 $((P1 + P2))"

# ══════════════════════ 第 2 步：泄漏门 ══════════════════════
step_header 2
ensure_path_remap_flags
# ── C1 二进制新鲜度门（前置准备动作，设计说明见头注释）──
# 扫描前强制重建薄客户端两件：防前一日旧二进制（cargo test 不刷新普通 bin）跑 eval 产出
# 残缺趋势行；同时用于泄漏检查——清单纳入 st-cli / st-mcp 后，重建必须先于扫描。
# 重建产物覆盖全部后续 $STCLI 使用点（第 3 strict / 第 4 lenient / 第 5 冻结门）。
echo "… cargo build --locked --release --bin st-cli --bin st-mcp（带路径映射，新鲜度保障）"
if ! ( cd "$ROOT" && cargo build --locked --release -p shutong-cli --bin st-cli -p shutong-mcp --bin st-mcp ) >"$LOG_REBUILD" 2>&1; then
  echo "── cargo build 失败日志尾部（${LOG_REBUILD}）──" >&2
  tail -30 "$LOG_REBUILD" >&2
  fail 2 "薄客户端二进制重建失败（编译错误=代码不可发版）——完整日志 ${LOG_REBUILD}"
fi
echo "◎ st-cli / st-mcp 已重建（新鲜度保障，增量约秒级；构建日志 ${LOG_REBUILD}）"
[ -f "$BIN_CLI" ] && [ -f "$BIN_MCP" ] || fail 2 "薄客户端二进制缺失（${BIN_CLI} / ${BIN_MCP}）"
if [ -z "${USER:-}" ]; then
  echo "⚠ USER 未设，用户名形态扫描跳过（仅密钥形态）"
fi
if [ -d "$APP" ]; then
  [ -f "$BIN_APP" ] && [ -f "$BIN_KR" ] \
    || fail 2 "桌面 bundle 缺失关键二进制（${BIN_APP} / ${BIN_KR}）"
  LEAK=$(scan_binaries_for_leaks "${USER:-}" \
    "$BIN_APP" "$BIN_KR" "$BIN_CLI" "$BIN_MCP" \
    "$APP/Contents/MacOS/st-cli" "$APP/Contents/MacOS/st-mcp")
  [ "${LEAK:-0}" -eq 0 ] || fail 2 "泄漏扫描命中 ${LEAK} 处（密钥形态或用户名 ${USER:-}）——禁止发布（同 publish_updater.sh 第三层口径）"
  echo "✅ 第 2 步过：泄漏门——app+st-kernel+st-cli+st-mcp 全二进制 strings 扫描 0 命中"
elif [ "${ST_RELEASE_ALLOW_NO_BUNDLE:-0}" = "1" ] || [ "$(uname -s)" != "Darwin" ]; then
  SCAN_TARGETS=("$BIN_CLI" "$BIN_MCP")
  if [ -f "$TARGET_DIR/release/st-kernel" ]; then
    SCAN_TARGETS+=("$TARGET_DIR/release/st-kernel")
  fi
  LEAK=$(scan_binaries_for_leaks "${USER:-}" "${SCAN_TARGETS[@]}")
  [ "${LEAK:-0}" -eq 0 ] || fail 2 "泄漏扫描命中 ${LEAK} 处（密钥形态或用户名 ${USER:-}）——禁止发布"
  echo "✅ 第 2 步过：泄漏门——st-cli+st-mcp${TARGET_DIR:+（含可用 release 二进制）} strings 扫描 0 命中（无桌面 bundle，已跳过 .app 扫描）"
else
  fail 2 "bundle 不存在：${APP}——先运行 scripts/build_macos_release_local.sh（仅校验 CLI/工作区可设 ST_RELEASE_ALLOW_NO_BUNDLE=1）"
fi

# ══════════════════════ 第 3 步：eval 严格跑 ══════════════════════
step_header 3
if ! should_run_eval_gates "$ROOT"; then
  EVAL_SKIPPED=1
  echo "SKIP 未配置 docs/evals/MODEL.lock（且 ST_REQUIRE_EVAL!=1），跳过第 3/4/8 步 eval 门禁；参见 docs/evals/README.md"
  step_header 4
  echo "SKIP 已跳过 lenient 留痕（未配置 docs/evals/MODEL.lock）"
else
# C1 二进制新鲜度门的强制重建已前移到第 2 步开头；
# 这里只留存在性兜底——第 3 strict / 第 4 lenient / 第 5 冻结门用的都是那一次重建的产物
[ -x "$STCLI" ] || fail 3 "st-cli 不存在：${STCLI}（第 2 步刚重建过的产物路径异常）"
echo "… strict eval（--out 指 ${RMD_STRICT}，防 tracked 覆写；--top-n 15=C1-⑤ 主窗口径显式化，防缺省漂移）"
( cd "$ROOT" && ST_CLI_BASE="$BASE" "$STCLI" eval --top-n 15 --out "$RMD_STRICT" --output "$RJSON_STRICT" ) 2>&1 | tee "$LOG_EVAL_S"
rc=$?
# 退出码约定：0=通过；3=trap 否决门（合法结果态，交归因）；其余=异常
[ "$rc" -eq 0 ] || [ "$rc" -eq 3 ] || fail 3 "eval 异常退出 rc=${rc}（合法态仅 0/3）"
[ -f "$RJSON_STRICT" ] || fail 3 "eval 未产出 ${RJSON_STRICT}"
ml_rc=0
eval_model_lock_gate "$LOG_EVAL_S" || ml_rc=$?
if [ "$ml_rc" -eq 2 ]; then
  fail 3 "模型指纹未通过硬门（见上行；预期内换模型请先 st-cli eval --lock-model，紧急放行 ST_EVAL_MODEL_SOFT=1）"
fi
STRICT_LINES=$(parse_eval_json "$RJSON_STRICT") || fail 3 "strict report.json 解析失败"
print_eval_scores "strict（严格档）三模式：" "$STRICT_LINES"
append_eval_trend "$RJSON_STRICT" "release_check" "${ST_EVAL_TREND_NOTE:-}"   # B8：strict 分数落仓趋势文件（尽力而为；lenient 不落仓）；C1-⑤：note 经 ST_EVAL_TREND_NOTE 注入一次性口径切换注记
ATRAP=$(printf '%s\n' "$STRICT_LINES" | awk '$1=="M"{s+=$5}END{print s+0}')
VTT=$(printf '%s\n' "$STRICT_LINES" | awk '$1=="M"&&$2=="vector"{print $8}')
BTT=$(printf '%s\n' "$STRICT_LINES" | awk '$1=="M"&&$2=="bm25"{print $8}')
HTT=$(printf '%s\n' "$STRICT_LINES" | awk '$1=="M"&&$2=="hybrid"{print $8}')
echo "观测：锚区 trap 合计 ${ATRAP} ｜ temporal trap：vector ${VTT} ｜ bm25 ${BTT} ｜ hybrid ${HTT}"
if [ "$rc" -eq 3 ] || [ "$ATRAP" -gt 0 ] || [ "$VTT" -gt 0 ] || [ "$BTT" -gt 0 ] || [ "$HTT" -gt 0 ]; then
  [ "$rc" -eq 3 ] && echo "◎ strict eval rc=3（trap 一票否决门触发）——合法结果态，进入归因"
  ask_attribution 3
else
  echo "◎ strict eval rc=0 且全模式 trap=0——无需归因"
fi
# temporal 短窗口固定为 k=5，保持与相同窗口的历史基线可比。
# 独立行 source=release_check_temporal_leg：eval_trend_gate 只认 source==release_check，
# 短腿行（k=5、5 题）天然不进门比较——杜绝「一行 k5 + 一行 k15」跨口径误比。
# rc=3 表示触发诱饵门，主跑已记录归因，此处只记录趋势。
LOG_EVAL_T="$TMP/eval-temporal-k5.stdout"; RMD_TEMPORAL="$TMP/eval-temporal-k5.md"; RJSON_TEMPORAL="$TMP/eval-temporal-k5.json"
echo "… temporal 短腿 eval（--kind temporal --top-n 5，C1-⑤ 短腿行，rc 0/3 均合法）"
( cd "$ROOT" && ST_CLI_BASE="$BASE" "$STCLI" eval --kind temporal --top-n 5 --out "$RMD_TEMPORAL" --output "$RJSON_TEMPORAL" ) 2>&1 | tee "$LOG_EVAL_T"
rc=$?
[ "$rc" -eq 0 ] || [ "$rc" -eq 3 ] || fail 3 "temporal 短腿 eval 异常退出 rc=${rc}（合法态仅 0/3）"
[ -f "$RJSON_TEMPORAL" ] || fail 3 "temporal 短腿 eval 未产出 ${RJSON_TEMPORAL}"
TEMP_LINES=$(parse_eval_json "$RJSON_TEMPORAL") || fail 3 "temporal 短腿 report.json 解析失败"
print_eval_scores "temporal 短腿（k=5 固定，C1-⑤；锚区列恒 0/0=kind 过滤无锚题）：" "$TEMP_LINES"
append_eval_trend "$RJSON_TEMPORAL" "release_check_temporal_leg" \
  "temporal 短腿固定 k=5（C1-⑤：decoy 出窗判定绑定 5 窗基线，主窗 K=15 的 temporal trap 仅报告字段无门绑定；本行 5 题专用，score/rank_metrics 为 kind 过滤残值无意义，勿与主行比较）"
echo "✅ 第 3 步过：eval 严格跑（报告 ${RMD_STRICT} ｜ json ${RJSON_STRICT} ｜ 短腿行 ${RJSON_TEMPORAL}）"

# ══════════════════════ 第 4 步：lenient 留痕 ══════════════════════
step_header 4
echo "… lenient eval（--trap-lenient=true，趋势留痕；--top-n 15 与 strict 同窗——同口径才可比）"
( cd "$ROOT" && ST_CLI_BASE="$BASE" "$STCLI" eval --trap-lenient=true --top-n 15 --out "$RMD_LEN" --output "$RJSON_LEN" ) 2>&1 | tee "$LOG_EVAL_L"
rc=$?
[ "$rc" -eq 0 ] || [ "$rc" -eq 3 ] || fail 4 "lenient eval 异常退出 rc=${rc}（留痕步接受 0/3）"
LEN_LINES=$(parse_eval_json "$RJSON_LEN") || fail 4 "lenient report.json 解析失败"
print_eval_scores "lenient（宽松档）三模式：" "$LEN_LINES"
HS_A=$(printf '%s\n' "$STRICT_LINES" | awk '$1=="M"&&$2=="hybrid"{print $3"/"$4}')
HL_A=$(printf '%s\n' "$LEN_LINES"   | awk '$1=="M"&&$2=="hybrid"{print $3"/"$4}')
HTT_L=$(printf '%s\n' "$LEN_LINES"  | awk '$1=="M"&&$2=="hybrid"{print $8}')
echo "趋势对照：锚区 hybrid ${HS_A} → ${HL_A} ｜ temporal·hybrid trap ${HTT} → ${HTT_L}"
echo "✅ 第 4 步过：lenient 留痕（报告 ${RMD_LEN} ｜ json ${RJSON_LEN}）"
fi

# ══════════════════════ 第 5 步：可选冻结基线门 ══════════════════════
step_header 5
if [ -n "${ST_FROZEN_CHECK:-}" ]; then
  bash "$ST_FROZEN_CHECK" run 2>&1 | tee "$LOG_FROZEN" || fail 5 "冻结评测失败"
  echo "冻结门 PASS"
elif [ -f "$ROOT/docs/evals/frozen-manifest.json" ]; then
  "$STCLI" eval --frozen 2>&1 | tee "$LOG_FROZEN" || fail 5 "冻结评测失败"
  echo "冻结门 PASS"
else
  FROZEN_SKIPPED=1
  echo "SKIP 未配置可选快照，参见 docs/evals/README.md"
fi

# ══════════════════════ 第 6 步：未推计数 ══════════════════════
step_header 6
bash "$ROOT/scripts/oss_audit.sh" || fail 6 "OSS 静态合规检查未通过"
bash "$ROOT/scripts/oss_audit.sh" --history || fail 6 "Git 发布身份检查未通过"
REMOTE_REF="$(resolve_release_remote_ref "$ROOT")"
N=$(git -C "$ROOT" rev-list "${REMOTE_REF}..main" --count 2>/dev/null) || fail 6 "${REMOTE_REF} 不存在或 git 失败——先 git fetch"
[[ "$N" =~ ^[0-9]+$ ]] || fail 6 "未推计数解析异常：${N:-空}"
if [ "$N" -gt 0 ]; then
  echo "未推提交（前 5）：" >&2
  git -C "$ROOT" log --oneline "${REMOTE_REF}..main" 2>/dev/null | head -5 >&2
  fail 6 "${REMOTE_REF}..main 有 ${N} 个未推提交——发版纪律：先推再发"
fi
echo "✅ 第 6 步过：未推计数 0（基线 ${REMOTE_REF}）"

# ══════════════════════ 第 7 步：引导同步门 ══════════════════════
step_header 7
# 变更集口径：发版流程=改完跑门再 commit——优先未提交 diff（git diff --name-only HEAD，
# 含已暂存+未暂存）；无未提交变更则回落上一笔提交（HEAD~1..HEAD）。
CHANGED=$(git -C "$ROOT" diff --name-only HEAD 2>/dev/null)
if [ -z "$CHANGED" ]; then
  CHANGED=$(git -C "$ROOT" diff --name-only HEAD~1 HEAD 2>/dev/null)
fi
if [ "${SKIP_GUIDE_GATE:-0}" = "1" ]; then
  echo "⚠️ SKIP_GUIDE_GATE=1——引导同步门显式跳过（紧急发版留痕，引导材料须事后补同步）"
  echo "✅ 第 7 步过：引导同步门（⚠️ 逃生门跳过）"
elif [ -z "$CHANGED" ]; then
  echo "变更集为空（未提交 diff 与上一笔提交均无文件）——引导门无对象，空过"
  echo "✅ 第 7 步过：引导同步门（变更集为空）"
elif ! printf '%s\n' "$CHANGED" | grep -xE 'crates/shutong-client/src/mcp_tools\.rs|apps/cli/src/setup\.rs' >/dev/null; then
  echo "变更集 $(printf '%s\n' "$CHANGED" | wc -l | tr -d ' ') 个文件，不含 mcp_tools.rs / setup.rs——引导门不触发"
  echo "✅ 第 7 步过：引导同步门（未触发，空过）"
else
  # 触发：改了 MCP 工具面/接线逻辑，引导材料必须跟上（根因三： 前全滞后）
  # a) 引导材料至少一处同步更新
  if ! printf '%s\n' "$CHANGED" | grep -xE 'desktop/src-tauri/frontend/skill\.md|docs/CLI-GUIDE\.md' >/dev/null; then
    fail 7 "改了 mcp_tools.rs/setup.rs 但变更集未含引导材料（skill.md / docs/CLI-GUIDE.md 至少一处须同更）——引导滞后根因三，本门拦截"
  fi
  # b) 强一致性：skill.md 工具名覆盖 ≥ TOOLS 数 × 0.9（×10 整数比较防浮点；
  # 允许文档措辞差异但基本全覆盖，缺失清单打印辅助修）
  MCP_TOOLS_RS="$ROOT/crates/shutong-client/src/mcp_tools.rs"
  SKILL_MD="$ROOT/desktop/src-tauri/frontend/skill.md"
  [ -f "$MCP_TOOLS_RS" ] || fail 7 "缺 ${MCP_TOOLS_RS}——无法提取 TOOLS 表"
  [ -f "$SKILL_MD" ]     || fail 7 "缺 ${SKILL_MD}——无法比对工具覆盖"
  TOOL_NAMES=$(grep -E '^    \("[a-z_]+",' "$MCP_TOOLS_RS" | sed -E 's/^    \("([a-z_]+)",.*/\1/')
  TOOLS_N=$(printf '%s\n' "$TOOL_NAMES" | grep -c .)
  [ "$TOOLS_N" -gt 0 ] || fail 7 "TOOLS 表提取 0 条（mcp_tools.rs 表格式变化？）——校准 grep 模式后再发版"
  GUIDE_HIT_N=0; GUIDE_MISSING=""
  while read -r t; do
    [ -n "$t" ] || continue
    if grep -q -- "$t" "$SKILL_MD"; then
      GUIDE_HIT_N=$((GUIDE_HIT_N + 1))
    else
      GUIDE_MISSING="${GUIDE_MISSING}${t} "
    fi
  done <<< "$TOOL_NAMES"
  if [ "$((GUIDE_HIT_N * 10))" -lt "$((TOOLS_N * 9))" ]; then
    echo "skill.md 缺失工具名清单（$((TOOLS_N - GUIDE_HIT_N))/${TOOLS_N}）：${GUIDE_MISSING}" >&2
    fail 7 "skill.md 工具名覆盖 ${GUIDE_HIT_N}/${TOOLS_N}（须 ≥ 90% 即 $(((TOOLS_N * 9 + 9) / 10)) 条）——引导总览与 MCP 工具面漂移"
  fi
  echo "✅ 第 7 步过：引导同步门——skill.md 已同步，工具名覆盖 ${GUIDE_HIT_N}/${TOOLS_N}（≥90%）"
fi

# ══════════════════════ 第 8 步：eval 趋势门 ══════════════════════
step_header 8
if [ "$EVAL_SKIPPED" = 1 ]; then
  echo "SKIP 未配置 docs/evals/MODEL.lock（且 ST_REQUIRE_EVAL!=1），跳过第 8 步趋势门"
else
  # A1 硬化：rc=2 跌幅>5% 默认阻断 fail 第 8 步；rc=1 报警留痕不否决（软模式/
  # prev=0/解析异常——数据问题≠质量回归）；rc=0 通过/SKIP（合法态）。
  eval_trend_gate
  rc=$?
  if [ "$rc" -eq 2 ]; then
    fail 8 "hybrid MRR 跌幅超 5%——检索质量回归=不可发版（默认阻断发布，prev/latest 与跌幅见上行；如属预期内语料大清洗等合理下探，ST_EVAL_TREND_SOFT=1 软模式放行并在留痕说明原因）"
  elif [ "$rc" -eq 1 ]; then
    echo "✅ 第 8 步过：eval 趋势门（⚠ 报警已留痕不否决——人工归因检索质量回归后继续）"
  else
    echo "✅ 第 8 步过：eval 趋势门（未触发否决）"
  fi
fi

# ══════════════════════ 全绿收口 ══════════════════════
echo ""
render_progress $((${#STEP_NAMES[@]} + 1))
echo "RELEASE-READY $(date +%Y-%m-%d) $(git -C "$ROOT" rev-parse --short HEAD)"
