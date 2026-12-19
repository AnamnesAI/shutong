#!/usr/bin/env bash
# ============================================================================
# scripts/rescan.sh —— P4 季度重扫管线：语料结构大变后复扫参数网格
# 把「freeze 后手工注记跑网格」变成管线：对 manifest 最新冻结快照自动跑
# 时间加权与文件上限网格对照，产出「非零缺省何时变得可行」趋势报告（⚡ 判定）。
#
# 用法：
# scripts/rescan.sh [--frozen] # 缺省=对 manifest 最新冻结快照；--frozen 同义冗余
#
# 网格组（全部 --set 50；temporal 类走 --kind temporal 快速路径，全量类跑全 55）：
# 时间加权组三格：base(0,0) + a(0.10,0.20,30) + e(0.10,0,30) ——「梯度是否仍无净收益」
# 豁免轴对照组一格：(0.10,0.20,30,ex2) ——豁免轴（对照时间加权 a 格）
# 文件上限组两格：file_cap∈{0,2} ——定版 cap=2 是否仍零回退
# 参数模板：
# temporal_boost=0.1 固定轴 + 对应参数；其余字段走内核缺省（k1=1.2/b=0.75/
# session_dump_penalty=0.85/bm25_field_weight=0.6 与历史格有效配置一致）。
#
# 判定（python3 解析 JSON）：
# temporal：各格 hybrid·t trap 对照 manifest 基线——存在格「PG 类诱饵清 + 总数<基线」
# → ⚡ 非零缺省候选（触发人工定版评估）
# 文件上限：cap2 vs cap0 锚区三模式逐题 diff——非零回退 → ⚡ 预警「定版 cap=2 建议重评」
#
# 红线（谁改谁负责）：
# 1. 生产 8431 只读不触（沙箱走 8488）；冻结快照只读（ST_SB_DB → 沙箱打拷贝）。
# 2. 令牌不打印（sandbox.sh 自铸，落 $SB/token 0600）。
# 3. eval 调用同命令行先注 ST_CLI_BASE。
# 4. --out/--output 全指 /tmp/rescan/；
# 趋势追加 docs/evals/rescan-report.log（已 .gitignore，同 frozen-report.log 先例）。
# 5. 锚区对照（文件上限组）须 50 题锚区分数——--set 50 全量（不用 --kind 过滤）；
# 只有纯 temporal trap 对照（时间加权组）用 --kind temporal 快速路径。
#
# 兼容性：bash 3.2（无 mapfile/关联数组）。
# ============================================================================

set -u

REPO="$(cd "$(dirname "$0")/.." && pwd)"
CALL_PWD="$(pwd)"
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  case "$CARGO_TARGET_DIR" in
    /*) TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  TARGET_DIR="$REPO/target"
fi
STCLI="$TARGET_DIR/release/st-cli"
MANIFEST="$REPO/docs/evals/frozen-manifest.json"
REPORT_LOG="$REPO/docs/evals/rescan-report.log"
OUT_DIR=/tmp/rescan

PORT=8488
TAG=rescan
SB_DIR="/tmp/st-sb-$TAG"
SB_DATA="$SB_DIR/data"

die() { echo "✗ $*" >&2; exit 1; }

usage() {
  cat >&2 <<'EOF'
用法：
  scripts/rescan.sh [--frozen]   # 对 manifest 最新冻结快照跑 时间加权与文件上限网格对照

红线：生产 8431 不触（沙箱 8488）；快照只读（打沙箱拷贝）；
      ST_CLI_BASE 同命令行先注；产物全落 /tmp/rescan/ + docs/evals/rescan-report.log。
EOF
  exit 1
}

# ── 参数：仅接受 --frozen 同义冗余 ───────────────────────────────────────────
for a in "$@"; do
  [ "$a" = "--frozen" ] || usage
done

[ -x "$STCLI" ] || die "st-cli 不存在: ${STCLI}——先 cargo build --release -p shutong-cli --bin st-cli"

# ── manifest 最后一条 + 快照 sha 校验（防污染后静默评测）────
manifest_last() {
  [ -f "$MANIFEST" ] || die "manifest 不存在: ${MANIFEST}（请先准备评测快照 manifest，参见 docs/evals/README.md）"
  python3 - "$MANIFEST" <<'PY' || die "manifest 读取失败"
import json, sys
try:
    d = json.load(open(sys.argv[1]))
except Exception as e:
    sys.exit(f"manifest JSON 解析失败: {e}")
if not isinstance(d, list) or not d:
    sys.exit("manifest 必须是非空 JSON 数组")
print(json.dumps(d[-1], ensure_ascii=False))
PY
}

ent_field() {  # $1=条目 JSON，$2=字段名（顶层标量）
  printf '%s' "$1" | python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$2"
}

entry="$(manifest_last)"
snap="$(ent_field "$entry" path)"
sha_base="$(ent_field "$entry" sha256)"
name="$(ent_field "$entry" name)"
base_trap="$(printf '%s' "$entry" | python3 -c 'import json,sys; b=json.load(sys.stdin).get("baseline") or {}; print(b.get("hybrid_t",{}).get("trap",""))')"
[ -n "$base_trap" ] || die "manifest 该条目无 baseline.hybrid_t.trap（请先记录评测基线）"
[ -f "$snap" ] || die "快照文件不存在: ${snap}"
echo "… 校验快照 sha256（${name}）"
sha_now="$(shasum -a 256 "$snap" | awk '{print $1}')"
[ "$sha_now" = "$sha_base" ] \
  || die "快照 sha256 不符：manifest=$sha_base 实测=${sha_now}——快照被污染，拒绝重扫"
sha8="$(printf '%.8s' "$sha_base")"
echo "✓ sha256 一致（前 8：${sha8}）｜ temporal 基线（manifest）hybrid·t trap=$base_trap"

# ── 端口守卫（固定 8488）+ 沙箱 EXIT 兜底 ────────────────────────────────────
if [ -n "$(lsof -tnP -iTCP:"$PORT" -sTCP:LISTEN 2>/dev/null)" ]; then
  die "端口 $PORT 已被占用——重扫固定端口，先释放（lsof -iTCP:$PORT 查占用方）"
fi
cleanup() {
  if [ -e "$SB_DIR" ]; then
    "$REPO/scripts/sandbox.sh" stop "$TAG" >/dev/null 2>&1
    echo "… 兜底清理沙箱 $TAG 完成"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

SECONDS=0

# ── 起沙箱：ST_SB_DB=快照 → sandbox.sh 把快照拷进沙箱，评测打的是拷贝 ──────────
ST_SB_DB="$snap" "$REPO/scripts/sandbox.sh" start "$PORT" "$TAG" || die "沙箱启动失败"

# ── 网格跑批（单沙箱单会话 6 跑：同代码同语料纯参数变体，历史网格同款口径）──────
mkdir -p "$OUT_DIR"
rm -f "$OUT_DIR"/*.json "$OUT_DIR"/*.md   # 清上一轮残件，防陈旧 JSON 混入判定

# run_cell <name> <lane kind|full> <params-json>
# 退出码 0/3 均合法（3=temporal trap 否决门，report.json 已先落盘，交判定层对照）。
run_cell() {
  local cname="$1" lane="$2" cparams="$3" rc=0
  echo "… 格 ${cname}（${lane}）：${cparams}"
  # 用固定窗口对照基线，避免客户端默认窗口变化影响比较。
  if [ "$lane" = "kind" ]; then
    (
      cd "$REPO" || exit 9
      ST_CLI_BASE="http://127.0.0.1:$PORT" ST_HOME="$SB_DATA" \
        "$STCLI" eval --set 50 --kind temporal --top-n 5 --params "$cparams" \
        --out "$OUT_DIR/$cname.md" --output "$OUT_DIR/$cname.json"
    ) || rc=$?
  else
    (
      cd "$REPO" || exit 9
      ST_CLI_BASE="http://127.0.0.1:$PORT" ST_HOME="$SB_DATA" \
        "$STCLI" eval --set 50 --top-n 5 --params "$cparams" \
        --out "$OUT_DIR/$cname.md" --output "$OUT_DIR/$cname.json"
    ) || rc=$?
  fi
  [ "$rc" -eq 0 ] || [ "$rc" -eq 3 ] || die "格 $cname eval 异常退出 rc=${rc}（沙箱已兜底清理）"
  [ -f "$OUT_DIR/$cname.json" ] || die "格 $cname 未产出 ${OUT_DIR}/${cname}.json（沙箱已兜底清理）"
}

# temporal_boost=0.1 固定轴；惩罚三参/豁免/cap 显式写全（网格口径冻结在时间上，
# 不随内核缺省漂移）。file_cap 不显式的格走缺省 2（默认上限 2）。
run_cell "h7a-base" "kind" '{"temporal_boost":0.1,"temporal_penalty_base":0.0,"temporal_penalty_grad":0.0,"temporal_penalty_span":30,"temporal_penalty_exempt_k":0}'
run_cell "h7a-a"    "kind" '{"temporal_boost":0.1,"temporal_penalty_base":0.1,"temporal_penalty_grad":0.2,"temporal_penalty_span":30,"temporal_penalty_exempt_k":0}'
run_cell "h7a-e"    "kind" '{"temporal_boost":0.1,"temporal_penalty_base":0.1,"temporal_penalty_grad":0.0,"temporal_penalty_span":30,"temporal_penalty_exempt_k":0}'
run_cell "h7b-ex2"  "kind" '{"temporal_boost":0.1,"temporal_penalty_base":0.1,"temporal_penalty_grad":0.2,"temporal_penalty_span":30,"temporal_penalty_exempt_k":2}'
run_cell "r2b-cap0" "full" '{"temporal_boost":0.1,"file_cap":0}'
run_cell "r2b-cap2" "full" '{"temporal_boost":0.1,"file_cap":2}'

# ── 停沙箱（已到结果态，显式清理；EXIT 兜底此后为 no-op）───────────────────────
"$REPO/scripts/sandbox.sh" stop "$TAG"

elapsed="$SECONDS"

# ── 判定 + 趋势报告（python3 内嵌；stdout 人读摘要 + rescan-report.log 一行 JSON）──
RS_OUT_DIR="$OUT_DIR" RS_MANIFEST="$MANIFEST" RS_LOG="$REPORT_LOG" \
RS_TS="$(date -u +%Y-%m-%dT%H:%M:%SZ)" RS_SNAP="$name" RS_SHA8="$sha8" \
RS_ELAPSED="$elapsed" RS_BASE_TRAP="$base_trap" \
python3 - <<'PY' || die "判定/报告失败（原始数据留存 ${OUT_DIR}）"
import json, os

out = os.environ["RS_OUT_DIR"]
MODES = ("vector", "bm25", "hybrid")
T_CELLS = ("h7a-base", "h7a-a", "h7a-e", "h7b-ex2")

def load(name):
    with open(os.path.join(out, name + ".json")) as f:
        return json.load(f)

def die(msg):
    raise SystemExit(msg)

def temporal_cell(name):
    d = load(name)
    t = d.get("summary", {}).get("by_kind", {}).get("hybrid", {}).get("temporal")
    if not t:
        die(f"{name}: 缺 by_kind.hybrid.temporal（temporal 题未跑或快照语料脱钩）")
    trapped = [r.get("id", "?") for r in d.get("results", [])
               if r.get("kind") == "temporal" and r.get("modes", {}).get("hybrid", {}).get("trap")]
    return {"score": t["correct"], "trap": t["trap_count"], "trapped": trapped,
            "params": d.get("mode", {}).get("params")}

def r2b_cell(name):
    d = load(name)
    bk = d.get("summary", {}).get("by_kind", {})
    anchor = {}
    for m in MODES:
        a = bk.get(m, {}).get("anchor")
        if not a:
            die(f"{name}: 缺 by_kind.{m}.anchor（文件上限组须 --set 50 全量跑，不得 --kind 过滤）")
        anchor[m] = a["correct"]
    return {"anchor": anchor,
            "t_trap": bk.get("hybrid", {}).get("temporal", {}).get("trap_count"),
            "params": d.get("mode", {}).get("params")}

def anchor_modes(name):
    d = load(name)
    mm = {}
    for r in d.get("results", []):
        if r.get("kind") != "temporal":
            mm[r.get("id", "?")] = r.get("modes", {})
    if not mm:
        die(f"{name}: results 无锚区题")
    return mm

cells = {n: temporal_cell(n) for n in T_CELLS}
cap0, cap2 = r2b_cell("r2b-cap0"), r2b_cell("r2b-cap2")
base_trap = int(os.environ["RS_BASE_TRAP"])

# 文件上限：cap2 vs cap0 锚区三模式逐题 diff（cap0 命中而 cap2 未命中=回退）
m0, m2 = anchor_modes("r2b-cap0"), anchor_modes("r2b-cap2")
regressions = []
for qid in sorted(set(m0) | set(m2)):
    a, b = m0.get(qid, {}), m2.get(qid, {})
    for mode in MODES:
        if a.get(mode, {}).get("hit") and not b.get(mode, {}).get("hit"):
            regressions.append(f"{qid}:{mode}")

# ⚡ 判定
flash = []
for cell in ("h7a-a", "h7a-e", "h7b-ex2"):   # 非零缺省候选只看非零格（base=零缺省自身，无候选义）
    c = cells[cell]
    if "PG" not in c["trapped"] and c["trap"] < base_trap:
        flash.append("⚡ 非零缺省候选：%s——PG 类诱饵清 + hybrid·t trap %d<基线 %d（trapped=%s，params=%s）"
                     % (cell, c["trap"], base_trap, ",".join(c["trapped"]) or "无",
                        json.dumps(c["params"], ensure_ascii=False)))
if regressions:
    flash.append("⚡ 预警：定版 cap=2 在新语料锚区回退 %d 处（%s）——建议重评"
                 % (len(regressions), ",".join(regressions)))
base_match = cells["h7a-base"]["trap"] == base_trap

# stdout 人读摘要
print()
print("── 检索参数网格重扫报告 ──")
print("快照: %s  sha8=%s  耗时 %ss" % (os.environ["RS_SNAP"], os.environ["RS_SHA8"], os.environ["RS_ELAPSED"]))
print("temporal 基线（manifest）：hybrid·t trap=%d" % base_trap)
for n in T_CELLS:
    c = cells[n]
    print("  %-8s hybrid·t %s/5 ｜ trap %d ｜ 组成 %s" % (n, c["score"], c["trap"], ",".join(c["trapped"]) or "无"))
if base_match:
    print("  ✓ base 格 trap 与 manifest 基线一致（零缺省复现成立）")
else:
    print("  ⚠ base 格 trap=%d 与 manifest 基线=%d 不一致——代码/机制变化，人工裁决（同冻结门 FAIL 语义）"
          % (cells["h7a-base"]["trap"], base_trap))
print("锚区 50 题（cap0 → cap2）：")
print("  cap0: v%d bm%d hyb%d ｜ t·h trap %s" % (cap0["anchor"]["vector"], cap0["anchor"]["bm25"],
                                                 cap0["anchor"]["hybrid"], cap0["t_trap"]))
print("  cap2: v%d bm%d hyb%d ｜ t·h trap %s" % (cap2["anchor"]["vector"], cap2["anchor"]["bm25"],
                                                 cap2["anchor"]["hybrid"], cap2["t_trap"]))
if regressions:
    print("  ⛔回退 %d 处：%s" % (len(regressions), ",".join(regressions)))
else:
    print("  ✓ 三模式逐题零回退")
print()
if flash:
    for line in flash:
        print(line)
else:
    print("无 ⚡——时间加权梯度仍无净收益、file_cap=2 仍零回退（缺省维持现状）")

# 追加 rescan-report.log（一行 JSON：日期+快照 sha8+各格要点+⚡ 与否）
rec = {
    "ts": os.environ["RS_TS"],
    "snapshot": os.environ["RS_SNAP"],
    "sha8": os.environ["RS_SHA8"],
    "elapsed_sec": int(os.environ["RS_ELAPSED"]),
    "baseline_t_trap": base_trap,
    "h7a": {"base": cells["h7a-base"], "a": cells["h7a-a"], "e": cells["h7a-e"]},
    "h7b": {"ex2": cells["h7b-ex2"]},
    "r2b": {"cap0": cap0, "cap2": cap2, "regressions": regressions},
    "base_match": base_match,
    "flash": flash,
}
with open(os.environ["RS_LOG"], "a") as f:
    f.write(json.dumps(rec, ensure_ascii=False) + "\n")
print("✓ 已追加 %s" % os.environ["RS_LOG"])
PY

echo ""
echo "✓ 重扫完成：耗时 ${elapsed}s（网格 6 跑：时间加权 3 格 + 豁免轴 1 格 + 文件上限 2 格；原始数据 $OUT_DIR/）"
