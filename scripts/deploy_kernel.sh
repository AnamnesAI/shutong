#!/bin/bash
# 内核换装·BIN 三件套（st-kernel / st-cli / st-mcp）：
# ① 旧件备份与新部署件留档均落于 ~/.shutong/backups/bin/（与 App 数据目录分离），各保留最近 4 份。
# ② 支持 --keep-running：仅原地替换二进制、不重启 launchd（适用于由外部进程管理器自动拉起的场景）。
#
# 用法：bash scripts/deploy_kernel.sh <旧版本> <st-kernel 标记串> <st-cli 标记串> <st-mcp 标记串> [--apply] [--keep-running] [--allow-downgrade]
# 不带 --apply = dry-run：只做不改动生产的前置校验。
# 三个标记串须是新版独有（旧件上 0 处），用于验证构建产物与落位件确为新版；传 `-` 表示跳过校验。
# <旧版本> 只用于给备份包命名。
#
# 依赖：bash 3.2+、rg（可选，缺省回退 grep -a -c -F）、codesign、zip / unzip、launchctl、plutil、curl、python3。
#
# 注意事项：
# codesign -f -s - <文件>：-f 必须在 -s 前；重签后不比字节，只验签 + 标记串
# launchctl 用 gui/<uid> 域；bootout 之后 bootstrap，再 kickstart
# 输出不接 cut -c（会截断中文）；路径一律 "${变量}" 写法（含空格）
# 健康检查不过自动回滚到备份包
#
# 沙箱演练用覆盖项（生产不要设）：ST_DEPLOY_SRC / ST_DEPLOY_BIN / ST_DEPLOY_BK / ST_DEPLOY_PLIST
# 指向临时目录里的同名物；ST_DEPLOY_LAUNCHCTL 指向一个记录调用的桩；ST_DEPLOY_CUR_RUNTIME
# 给定升级前 /api/runtime 的固定应答；ST_DEPLOY_HEALTH 给定健康检查的固定应答（设了就只比对一次，
# 不重试）；ST_DEPLOY_RUNTIME 给定升级后 /api/runtime 的固定应答；ST_DEPLOY_ROLLBACK_HEALTH /
# ST_DEPLOY_ROLLBACK_RUNTIME 可单独覆盖回滚期健康检查应答；ST_DEPLOY_ROLLBACK_BOOTOUT_TIMEOUT
# 可覆盖回滚期 launchd 卸载超时秒数（默认 30）；ST_DEPLOY_LABEL 换成一次性探针服务的标签
# （配合指向探针 plist 的 ST_DEPLOY_PLIST，可用真实 launchctl 演练 bootout / bootstrap / kickstart）。
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
CALL_PWD="$(pwd)"
KERNEL_PORT="${ST_KERNEL_PORT:-8431}"
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  case "$CARGO_TARGET_DIR" in
    /*) _TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) _TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  _TARGET_DIR="$REPO/target"
fi
OLD="${1:?用法: deploy_kernel.sh <旧版本> <st-kernel 标记串> <st-cli 标记串> <st-mcp 标记串> [--apply] [--keep-running] [--allow-downgrade]}"
MK_KR="${2:?缺 st-kernel 标记串}"; MK_CLI="${3:?缺 st-cli 标记串}"; MK_MCP="${4:?缺 st-mcp 标记串}"
shift 4
APPLY=0; KEEP_RUNNING=0; ALLOW_DOWNGRADE=0
for a in "$@"; do
  case "$a" in
    --apply) APPLY=1 ;;
    --keep-running) KEEP_RUNNING=1 ;;
    --allow-downgrade) ALLOW_DOWNGRADE=1 ;;
    *) echo "未知参数: $a"; exit 2 ;;
  esac
done

SRC="${ST_DEPLOY_SRC:-$_TARGET_DIR/release}"
BIN="${ST_DEPLOY_BIN:-$HOME/Library/Application Support/com.shutong.desktop/bin}"
BK="${ST_DEPLOY_BK:-${ST_HOME:-$HOME/.shutong}/backups/bin}"
PLIST="${ST_DEPLOY_PLIST:-$HOME/Library/LaunchAgents/shutong.kernel.plist}"
LAUNCHCTL="${ST_DEPLOY_LAUNCHCTL:-launchctl}"
U=$(id -u)
LABEL="${ST_DEPLOY_LABEL:-gui/$U/shutong.kernel}"
KEEP=4
declare -a NAMES=(st-kernel st-cli st-mcp)
declare -a MARKS=("$MK_KR" "$MK_CLI" "$MK_MCP")
NEW=$(sed -nE 's/^version = "([^"]+)"/\1/p' "$REPO/Cargo.toml" | head -1)
TS=""
[ -n "$NEW" ] || { echo "⛔ 读不到根 Cargo.toml 的版本号"; exit 1; }

say() { printf '%s\n' "$*"; }
# marks <件序号 0/1/2> <文件>：标记串出现次数；文件不存在或不含均为 0
marks() {
  local n=""
  if command -v rg >/dev/null 2>&1; then
    n=$(rg -a -c -F "${MARKS[$1]}" "$2" 2>/dev/null || true)
  else
    n=$(grep -a -c -F "${MARKS[$1]}" "$2" 2>/dev/null || true)
  fi
  echo "${n:-0}"
}
write_manifest() {
  local dir="$1" ver="$2" bid="${3:-}"
  python3 - "$dir" "$ver" "$bid" <<'PY'
import hashlib, json, os, sys
d, ver, bid = sys.argv[1], sys.argv[2], sys.argv[3]
bins = {}
for name in ("st-kernel", "st-cli", "st-mcp"):
    p = os.path.join(d, name)
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    bins[name] = {"size": os.path.getsize(p), "sha256": h.hexdigest()}
payload = {"version": ver, "bins": bins}
if bid:
    payload["build_id"] = bid
tmp = os.path.join(d, ".bundle-manifest.json.new")
dst = os.path.join(d, ".bundle-manifest.json")
with open(tmp, "w", encoding="utf-8") as f:
    json.dump(payload, f, ensure_ascii=False, indent=2)
    f.write("\n")
os.replace(tmp, dst)
PY
}
is_valid_semver() {
  check_upgrade_version "$1" "$1" 0
}
is_valid_build_id() {
  python3 - "$1" <<'PY'
import re, sys
sys.exit(0 if re.match(r"^[0-9a-f]{64}$", sys.argv[1].strip()) else 1)
PY
}
# 只读探测现役版本与 build_id——严禁执行历史 $BIN/st-kernel（旧版在解析参数前会初始化数据库）。
# version 与 build_id 完全解耦、独立解析：
# - build_id 优先级：① 有效运行时 /api/runtime → ② $BIN/.bundle-manifest.json（错误/缺失 manifest 绝不覆盖有效运行时指纹）。
# - version 优先级：① 有效运行时 /api/runtime → ② $BIN/.bundle-manifest.json → ③ 显式合法 semver 参数 $OLD。
# 即使历史 /api/runtime 不含 version 字段，也必须完整保留其合法 64 位 build_id。
# 三处均无合法 semver 时 fail-closed 中止升级。
PREV_BUILD_ID=""
PREV_BUILD_SOURCE=""
CUR_SOURCE=""
CUR_VER=""
detect_current_version() {
  local mf="$BIN/.bundle-manifest.json" cur_rt="" parsed=""
  local rt_ver="" rt_bid="" mf_ver="" mf_bid=""
  PREV_BUILD_ID=""
  PREV_BUILD_SOURCE=""
  CUR_SOURCE=""
  CUR_VER=""

  if [ -n "${ST_DEPLOY_CUR_RUNTIME:-}" ]; then
    cur_rt="$ST_DEPLOY_CUR_RUNTIME"
  elif [ -z "${ST_DEPLOY_HEALTH:-}" ]; then
    cur_rt=$(curl -s -m 2 "http://127.0.0.1:${KERNEL_PORT}/api/runtime" || true)
  fi
  if [ -n "$cur_rt" ]; then
    parsed=$(python3 - "$cur_rt" <<'PY' 2>/dev/null || true
import json, re, sys
d = json.loads(sys.argv[1])
if not isinstance(d, dict):
    raise SystemExit(1)
ver_raw = d.get("version")
ver = ""
if isinstance(ver_raw, str):
    v = ver_raw.strip()
    if re.fullmatch(r"[0-9A-Za-z.+-]+", v):
        ver = v
bid_raw = d.get("build_id")
bid = ""
if isinstance(bid_raw, str):
    b = bid_raw.strip()
    if re.match(r"^[0-9a-f]{64}$", b):
        bid = b
print(f"{ver}|{bid}")
PY
)
    if [ -n "$parsed" ]; then
      rt_ver="${parsed%%|*}"
      rt_bid="${parsed#*|}"
    fi
  fi

  if [ -f "$mf" ]; then
    parsed=$(python3 - "$mf" <<'PY' 2>/dev/null || true
import json, re, sys
with open(sys.argv[1], encoding="utf-8") as f:
    d = json.load(f)
if not isinstance(d, dict):
    raise SystemExit(1)
ver_raw = d.get("version")
ver = ""
if isinstance(ver_raw, str):
    v = ver_raw.strip()
    if re.fullmatch(r"[0-9A-Za-z.+-]+", v):
        ver = v
bid_raw = d.get("build_id")
bid = ""
if isinstance(bid_raw, str):
    b = bid_raw.strip()
    if re.match(r"^[0-9a-f]{64}$", b):
        bid = b
print(f"{ver}|{bid}")
PY
)
    if [ -n "$parsed" ]; then
      mf_ver="${parsed%%|*}"
      mf_bid="${parsed#*|}"
    fi
  fi

  # 指纹独立保留：运行时合法 build_id 严格优先，缺失或错误的 manifest 绝不覆盖。
  if [ -n "$rt_bid" ]; then
    PREV_BUILD_ID="$rt_bid"
    PREV_BUILD_SOURCE="/api/runtime"
  elif [ -n "$mf_bid" ]; then
    PREV_BUILD_ID="$mf_bid"
    PREV_BUILD_SOURCE=".bundle-manifest.json"
  fi

  # 版本号独立解析：运行时 > manifest > 合法 OLD 参数。
  if [ -n "$rt_ver" ] && is_valid_semver "$rt_ver"; then
    CUR_VER="$rt_ver"
    CUR_SOURCE="/api/runtime"
    return 0
  fi
  if [ -n "$mf_ver" ] && is_valid_semver "$mf_ver"; then
    CUR_VER="$mf_ver"
    CUR_SOURCE=".bundle-manifest.json"
    return 0
  fi
  if is_valid_semver "$OLD"; then
    CUR_VER="$OLD"
    CUR_SOURCE="arg:<old>"
    return 0
  fi

  return 1
}
# 降级保护（fail-closed）：返回 0 允许；1 拒绝降级；2 版本解析失败（拒绝继续）。
check_upgrade_version() {
  python3 - "$1" "$2" "$3" <<'PY'
import re, sys
# SemVer 2.0 precedence. Validate metadata but exclude it from the key.
number = r"(?:0|[1-9][0-9]*)"
identifier = r"[0-9A-Za-z-]+"
version = re.compile(
    rf"v?({number})\.({number})\.({number})"
    rf"(?:-({identifier}(?:\.{identifier})*))?"
    rf"(?:\+{identifier}(?:\.{identifier})*)?"
)

def parse(s):
    match = version.fullmatch(s.strip())
    if not match:
        return None
    major, minor, patch, pre = match.groups()
    parts = []
    for item in pre.split(".") if pre else ():
        if item.isdigit():
            if len(item) > 1 and item.startswith("0"):
                return None
            # Numeric identifiers sort before text and compare by magnitude.
            parts.append((0, len(item), item))
        else:
            parts.append((1, item))
    if max(map(len, (major, minor, patch))) > 20:
        return None
    core = tuple(map(int, (major, minor, patch)))
    if max(core) > 2**64 - 1:
        return None
    return (core, pre is None, parts)

cur, new, allow = parse(sys.argv[1]), parse(sys.argv[2]), sys.argv[3] == "1"
if cur is None or new is None:
    sys.exit(2)
if new < cur and not allow:
    sys.exit(1)
sys.exit(0)
PY
}
# 在全新隔离临时目录探测新构建产物 $SRC/st-kernel 的完整 64 位 build_id：
# 即使误指历史旧件，也绝不触碰任何真实数据目录、数据库或钥匙串。
EXPECT_BUILD_ID=""
probe_expected_build_id() {
  local probe_dir out bid=""
  if [ -n "${ST_DEPLOY_EXPECT_BUILD_ID:-}" ]; then
    if ! is_valid_build_id "$ST_DEPLOY_EXPECT_BUILD_ID"; then
      say "⛔ ST_DEPLOY_EXPECT_BUILD_ID 不是合法的 64 位小写 hex build_id"
      exit 1
    fi
    EXPECT_BUILD_ID="$ST_DEPLOY_EXPECT_BUILD_ID"
    return 0
  fi
  probe_dir=$(mktemp -d "${TMPDIR:-/tmp}/shutong-src-probe.XXXXXX")
  out=$(
    cd "$probe_dir" && \
    ST_HOME="$probe_dir/home" \
    ST_KERNEL_DB="$probe_dir/kernel.db" \
    ST_VAULT=0 \
    ST_AUTH_MIRROR=0 \
    "$SRC/st-kernel" --version 2>/dev/null || true
  )
  rm -rf "$probe_dir"
  bid=$(python3 - "$out" "$NEW" <<'PY' 2>/dev/null || true
import re, sys
line = sys.argv[1].strip().splitlines()[0] if sys.argv[1].strip() else ""
expect = sys.argv[2].strip()
m = re.match(r"^st-kernel\s+(\S+)\s+\(build\s+([0-9a-f]{64})\)$", line)
if not m or m.group(1) != expect:
    raise SystemExit(1)
print(m.group(2))
PY
)
  if [ -z "$bid" ]; then
    say "⛔ 无法从构建产物 ${SRC}/st-kernel --version 提取匹配的 version=${NEW} 与 64 位 build_id（实际输出：${out:-空}）"
    exit 1
  fi
  EXPECT_BUILD_ID="$bid"
}
verify_running_binary() {
  [ "$KEEP_RUNNING" -eq 1 ] && return 0
  [ -n "${ST_DEPLOY_SKIP_PROC_CHECK:-}" ] && return 0
  local pid="" comm="" ok_path=""
  pid=$("$LAUNCHCTL" print "$LABEL" 2>/dev/null | sed -nE 's/.*pid = ([0-9]+).*/\1/p' | head -1 || true)
  if [ -z "$pid" ]; then
    say "  ⚠ launchctl 未返回运行中 PID（${LABEL}）"
    return 1
  fi
  if ! kill -0 "$pid" 2>/dev/null; then
    say "  ⚠ 进程 PID=${pid} 不存活"
    return 1
  fi
  comm=$(ps -p "$pid" -o comm= 2>/dev/null | sed 's/^[[:space:]]*//;s/[[:space:]]*$//' || true)
  ok_path=$(python3 - "$comm" "$BIN/st-kernel" <<'PY' 2>/dev/null || echo "bad"
import os, sys
a, b = sys.argv[1], sys.argv[2]
if not a:
    print("empty")
elif os.path.realpath(a) == os.path.realpath(b):
    print("ok")
else:
    print(f"mismatch:{a}")
PY
)
  if [ "$ok_path" != "ok" ]; then
    say "  ⚠ 运行进程可执行文件路径不匹配（${ok_path}，期望=${BIN}/st-kernel）"
    return 1
  fi
  return 0
}
verify_host_arch() {
  local f="$1" host_arch info
  [ -n "${ST_DEPLOY_SKIP_ARCH_CHECK:-}" ] && return 0
  command -v file >/dev/null 2>&1 || return 0
  host_arch="$(uname -m)"
  info="$(file -b "$f")"
  case "$host_arch" in
    arm64|aarch64)
      case "$info" in
        *arm64*) return 0 ;;
        *) say "⛔ 架构不匹配：$f 实际为 [$info]，当前宿主为 $host_arch"; exit 1 ;;
      esac
      ;;
    x86_64)
      case "$info" in
        *x86_64*) return 0 ;;
        *) say "⛔ 架构不匹配：$f 实际为 [$info]，当前宿主为 $host_arch"; exit 1 ;;
      esac
      ;;
  esac
}
backup_zip() { echo "$BK/backup-bin-$OLD-$TS.zip"; }
snapshot_dir() { echo "$BK/deployed-$NEW-$TS"; }
# 本次换装失败时有没有自动回滚可用（--keep-running 或没备份到旧件时没有）
no_rollback() { [ "$KEEP_RUNNING" -eq 1 ] || [ ! -f "$(backup_zip)" ]; }
service_state() { "$LAUNCHCTL" print "$LABEL" 2>/dev/null | grep -E 'state =|pid =' | tr -s '\t' ' ' | tr '\n' ' ' || true; }

health() {
  local mode="${1:-upgrade}" expect_ver="${2:-}" expect_bid="${3:-}" forbid_bid="${4:-}"
  local i out rt ok_rt fixed_health="" fixed_rt="" single_shot=0
  if [ "$mode" = "rollback" ] && [ -n "${ST_DEPLOY_ROLLBACK_HEALTH:-}" ]; then
    fixed_health="$ST_DEPLOY_ROLLBACK_HEALTH"
    single_shot=1
  elif [ -n "${ST_DEPLOY_HEALTH:-}" ]; then
    fixed_health="$ST_DEPLOY_HEALTH"
    single_shot=1
  fi
  if [ "$mode" = "rollback" ] && [ -n "${ST_DEPLOY_ROLLBACK_RUNTIME:-}" ]; then
    fixed_rt="$ST_DEPLOY_ROLLBACK_RUNTIME"
    single_shot=1
  elif [ -n "${ST_DEPLOY_RUNTIME:-}" ]; then
    fixed_rt="$ST_DEPLOY_RUNTIME"
  fi

  for i in $(seq 1 45); do
    if [ -n "$fixed_health" ]; then out="$fixed_health"; else out=$(curl -s -m 2 "http://127.0.0.1:${KERNEL_PORT}/api/auth/status" || true); fi
    if [ "$out" = '{"initialized":true}' ]; then
      if [ -n "$fixed_rt" ]; then
        rt="$fixed_rt"
      elif [ "$single_shot" -eq 1 ]; then
        rt=""
      else
        rt=$(curl -s -m 2 "http://127.0.0.1:${KERNEL_PORT}/api/runtime" || true)
      fi
      ok_rt=$(python3 - "$rt" "$mode" "$expect_ver" "$expect_bid" "$forbid_bid" <<'PY' 2>/dev/null || echo "bad_json"
import json, re, sys
raw, mode, expect_ver, expect_bid, forbid_bid = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5]
if not raw.strip():
    print("missing_runtime")
    raise SystemExit(0)
d = json.loads(raw)
if not isinstance(d, dict):
    print("bad_runtime_type")
    raise SystemExit(0)
api_v = d.get("api_version")
if type(api_v) is not int or api_v != 1:
    print("bad_api")
    raise SystemExit(0)

has_ver = "version" in d and d.get("version") is not None
ver_raw = d.get("version")
has_bid = "build_id" in d and d.get("build_id") is not None
bid_raw = d.get("build_id")

if mode == "upgrade":
    if not has_ver or not isinstance(ver_raw, str) or not ver_raw.strip():
        print("missing_version")
        raise SystemExit(0)
    if ver_raw.strip() != expect_ver:
        print(f"version_mismatch:{ver_raw.strip()}")
        raise SystemExit(0)
    if not has_bid or not isinstance(bid_raw, str) or not re.match(r"^[0-9a-f]{64}$", bid_raw.strip()):
        print("missing_or_bad_build_id")
        raise SystemExit(0)
    if bid_raw.strip() != expect_bid:
        print(f"build_id_mismatch:{bid_raw.strip()[:12]}")
        raise SystemExit(0)
    print("ok")
    raise SystemExit(0)

# rollback mode (strict)
if has_ver:
    if not isinstance(ver_raw, str) or not ver_raw.strip():
        print("rollback_bad_version_type")
        raise SystemExit(0)
    if ver_raw.strip() != expect_ver:
        print(f"rollback_version_mismatch:{ver_raw.strip()}")
        raise SystemExit(0)

if expect_bid:
    if "build_id" not in d or d.get("build_id") is None:
        print("rollback_missing_build_id")
        raise SystemExit(0)
    if not isinstance(bid_raw, str):
        print("rollback_bad_build_id_type")
        raise SystemExit(0)
    b = bid_raw.strip()
    if not re.match(r"^[0-9a-f]{64}$", b):
        print("rollback_bad_build_id_format")
        raise SystemExit(0)
    if b != expect_bid:
        print(f"rollback_build_id_mismatch:{b[:12]}")
        raise SystemExit(0)
    print("ok")
    raise SystemExit(0)

# expect_bid 未知时：无法验证旧构建指纹身份——绝不输出 ROLLBACK_OK
if isinstance(bid_raw, str) and forbid_bid and bid_raw.strip() == forbid_bid:
    print("rollback_still_running_new_build")
    raise SystemExit(0)
print("rollback_unverified_identity")
PY
)
      if [ "$ok_rt" = "ok" ]; then
        if verify_running_binary; then
          say "  ✓ ${out} ｜ /api/runtime 与进程强校验通过（mode=${mode}，${i}s）"
          return 0
        fi
        say "  ⚠ 回滚/升级后运行进程校验未过（mode=${mode}）"
        [ "$single_shot" -eq 1 ] && return 1
      else
        say "  ⚠ /api/runtime 校验未过（${ok_rt}，mode=${mode}，期望版本=${expect_ver:-any}）"
        [ "$single_shot" -eq 1 ] && return 1
      fi
    fi
    [ "$single_shot" -eq 1 ] && return 1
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

# swap_bin <源目录> <manifest版本>：两阶段原子换装——
# 阶段一：全部 3 件复制到 .new → xattr -c → adhoc 重签 → 验签（任一失败清理全部 .new，不动现役）；
# 阶段二：依次 mv .new → 目标 → 复验签 → 写 .bundle-manifest.json。
swap_bin() {
  local from="$1" mver="${2:-$NEW}" mbid="${3:-}" i x
  for i in 0 1 2; do
    x="${NAMES[$i]}"
    cp "$from/$x" "$BIN/$x.new" || { rm -f "$BIN/st-kernel.new" "$BIN/st-cli.new" "$BIN/st-mcp.new"; return 1; }
    chmod +x "$BIN/$x.new" || { rm -f "$BIN/st-kernel.new" "$BIN/st-cli.new" "$BIN/st-mcp.new"; return 1; }
    xattr -c "$BIN/$x.new" 2>/dev/null || true
    codesign -f -s - "$BIN/$x.new" >/dev/null 2>&1 || { rm -f "$BIN/st-kernel.new" "$BIN/st-cli.new" "$BIN/st-mcp.new"; return 1; }
    codesign -v --strict "$BIN/$x.new" || { rm -f "$BIN/st-kernel.new" "$BIN/st-cli.new" "$BIN/st-mcp.new"; return 1; }
  done
  for i in 0 1 2; do
    x="${NAMES[$i]}"
    mv "$BIN/$x.new" "$BIN/$x" || { rm -f "$BIN/st-kernel.new" "$BIN/st-cli.new" "$BIN/st-mcp.new"; return 1; }
    codesign -v --strict "$BIN/$x" || return 1
    if [ "${MARKS[$i]}" = "-" ]; then say "  ✓ $x 验签通过 $(stat -f %z "$BIN/$x") 字节 ｜ 标记串不校验（本版未变）"
    else say "  ✓ $x 验签通过 $(stat -f %z "$BIN/$x") 字节 ｜ 标记串 $(marks "$i" "$BIN/$x") 处"; fi
  done
  if [ -n "$mver" ]; then
    write_manifest "$BIN" "$mver" "$mbid" || return 1
  fi
}

rollback() {
  local tmp i=0 timeout="${ST_DEPLOY_ROLLBACK_BOOTOUT_TIMEOUT:-30}" target_ver="${CUR_VER:-$OLD}"
  say "↩ 回滚（${1}）：恢复 ${target_ver} 三件套"
  say "  说明：程序回滚仅恢复二进制三件套，不会删除或重置用户数据库；若本次升级已推进过 DB schema 版本，请核对升级前数据库快照。"
  "$LAUNCHCTL" bootout "$LABEL" 2>/dev/null || true
  while "$LAUNCHCTL" print "$LABEL" >/dev/null 2>&1 && [ "$i" -lt "$timeout" ]; do sleep 1; i=$((i+1)); done
  if "$LAUNCHCTL" print "$LABEL" >/dev/null 2>&1; then
    say "  ⛔ 回滚卸载超时：bootout 后 ${i}s 服务仍未卸载，禁止继续替换程序文件；备份已保留：$(backup_zip)"
    return 1
  fi
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/shutong-rollback.XXXXXX")
  if ! unzip -q -o "$(backup_zip)" -d "$tmp"; then
    rm -rf "$tmp"
    say "  ⛔ 回滚解压失败（$(backup_zip)）——人工介入"
    return 1
  fi
  if ! swap_bin "$tmp" "$target_ver" "$PREV_BUILD_ID"; then
    rm -rf "$tmp"
    say "  ⛔ 回滚换装失败——人工介入"
    return 1
  fi
  rm -rf "$tmp"
  if ! "$LAUNCHCTL" bootstrap "gui/$U" "$PLIST"; then
    say "  ⛔ 回滚后 bootstrap 失败——人工介入"
    return 1
  fi
  "$LAUNCHCTL" kickstart -k "$LABEL" 2>/dev/null || true
  if health "rollback" "$target_ver" "$PREV_BUILD_ID" "$EXPECT_BUILD_ID"; then
    say "  ROLLBACK_OK version=${target_ver} build_id=${PREV_BUILD_ID:0:12}"
    return 0
  else
    if [ -z "$PREV_BUILD_ID" ]; then
      say "  ⛔ 回滚未验证：无法验证旧版本与构建身份（PREV_BUILD_ID 未知）——禁止标记成功，请人工介入"
    else
      say "  ⛔ 回滚健康检查失败（未通过构建身份/版本/进程校验）——请人工介入"
    fi
    return 1
  fi
}

# ── 前置校验 ──
[ -n "$BK" ] && [ "$BK" != "/" ] && [ "$BK" != "$HOME" ] || { say "⛔ 备份目录不对：${BK}"; exit 1; }
mkdir -p "$BIN"
for x in "${NAMES[@]}"; do
  [ -x "$SRC/$x" ] || { say "⛔ 缺构建产物 ${SRC}/${x}"; exit 1; }
  verify_host_arch "$SRC/$x"
done
if ! detect_current_version; then
  say "⛔ 无法可靠识别现役版本（/api/runtime 与 .bundle-manifest.json 均不可用，且旧版本参数 '${OLD}' 不是合法 semver）——拒绝执行历史二进制，已中止升级"
  exit 1
fi
if [ "$CUR_SOURCE" != "arg:<old>" ] && [ "$OLD" != "$CUR_VER" ]; then
  say "  ⚠ 参数 OLD='${OLD}' 与实际探测版本 '${CUR_VER}'（来源：${CUR_SOURCE}）不一致——后续校验、回滚清单与健康检查统一采用 '${CUR_VER}'"
fi
ver_rc=0
check_upgrade_version "$CUR_VER" "$NEW" "$ALLOW_DOWNGRADE" || ver_rc=$?
if [ "$ver_rc" -eq 2 ]; then
  say "⛔ 版本格式无法解析（现役 '${CUR_VER}' / 目标 '${NEW}'）——中止升级（fail-closed）"
  exit 1
elif [ "$ver_rc" -eq 1 ]; then
  say "⛔ 拒绝降级部署：现役版本 ${CUR_VER} > 新版本 ${NEW}（确需降级请显式加 --allow-downgrade）"
  exit 1
fi
probe_expected_build_id
say "前置：版本校验 OK（现役 ${CUR_VER} [来源：${CUR_SOURCE}]，旧指纹=${PREV_BUILD_ID:0:12}[${PREV_BUILD_SOURCE:-none}] → 目标 ${NEW}，build_id=${EXPECT_BUILD_ID:0:12}…）"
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
say "前置：plist 语法 OK ｜ 新版本 ${NEW}（根 Cargo.toml）｜ 备份目录 $BK"
if [ "$KEEP_RUNNING" -eq 1 ]; then
  say "前置：--keep-running——只补文件，不经手 launchd"
else
  say "前置：现役服务 → $(service_state)"
fi
[ "$APPLY" -eq 1 ] || { say "DRY-RUN：前置校验全部通过，未改动任何生产文件（加 --apply 执行）"; exit 0; }

LOCK_DIR="${ST_DEPLOY_LOCK_DIR:-${ST_HOME:-$HOME/.shutong}/backups/upgrades}"
LOCK_FILE="$LOCK_DIR/.upgrade.lock"
LOCK_CTL="$LOCK_DIR/.upgrade.lock.ctl"
LOCK_ACQUIRED=0
release_upgrade_lock() {
  if [ "$LOCK_ACQUIRED" -eq 1 ] && [ -f "$LOCK_FILE" ]; then
    python3 - "$LOCK_FILE" "$$" <<'PY' >/dev/null 2>&1 || true
import json, os, sys
path, my_pid = sys.argv[1], int(sys.argv[2])
try:
    with open(path, encoding="utf-8") as f:
        info = json.load(f)
    if isinstance(info, dict) and int(info.get("pid", 0)) == my_pid:
        os.remove(path)
except Exception:
    pass
PY
  fi
}
acquire_upgrade_lock() {
  mkdir -p "$LOCK_DIR"
  chmod 700 "$LOCK_DIR" 2>/dev/null || true
  python3 - "$LOCK_FILE" "$LOCK_CTL" "$$" <<'PY' || exit 1
import fcntl, json, os, sys, time
path, ctl_path, my_pid = sys.argv[1], sys.argv[2], int(sys.argv[3])
now = int(time.time())
ctl_fd = os.open(ctl_path, os.O_CREAT | os.O_RDWR, 0o600)
try:
    fcntl.flock(ctl_fd, fcntl.LOCK_EX)
    if os.path.exists(path):
        stale = False
        try:
            with open(path, encoding="utf-8") as f:
                info = json.load(f)
            if not isinstance(info, dict):
                stale = True
            else:
                pid = int(info.get("pid", 0))
                exp = int(info.get("expires_at", 0))
                alive = False
                if pid > 0 and exp > now:
                    try:
                        os.kill(pid, 0)
                        alive = True
                    except PermissionError:
                        alive = True
                    except OSError:
                        alive = False
                if alive:
                    print(f"⛔ .upgrade.lock is held by active pid={pid} ({info.get('operation', 'unknown')})")
                    sys.exit(1)
                stale = True
        except SystemExit:
            raise
        except Exception:
            try:
                stale = (time.time() - os.path.getmtime(path)) >= 2.0
            except OSError:
                stale = True
            if not stale:
                print("⛔ .upgrade.lock is freshly created and unreadable; retry shortly")
                sys.exit(1)
        if stale:
            try:
                os.remove(path)
            except OSError:
                pass
    payload = {
        "pid": my_pid,
        "owner": "deploy_kernel.sh",
        "operation": "apply",
        "restore_point_id": "",
        "started_at": now,
        "expires_at": now + 600,
    }
    tmp = f"{path}.tmp.{my_pid}.{time.time_ns()}"
    fd = os.open(tmp, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(payload, f, indent=2)
            f.write("\n")
            f.flush()
            os.fsync(f.fileno())
        os.link(tmp, path)
    finally:
        try:
            os.unlink(tmp)
        except OSError:
            pass
finally:
    os.close(ctl_fd)
PY
  LOCK_ACQUIRED=1
  trap release_upgrade_lock EXIT
  trap 'release_upgrade_lock; exit 130' INT
  trap 'release_upgrade_lock; exit 143' TERM
}
acquire_upgrade_lock

TS=$(date +%Y%m%d-%H%M%S)
mkdir -p "$BK"
say "① 备份旧三件套 → $(backup_zip)"
if [ -f "$BIN/${NAMES[0]}" ] && [ -f "$BIN/${NAMES[1]}" ] && [ -f "$BIN/${NAMES[2]}" ]; then
  (cd "$BIN" && zip -q - "${NAMES[@]}") > "$(backup_zip)"
  unzip -l "$(backup_zip)" | tail -2 | sed 's/^ *//'
else
  say "  ⚠ 现役三件套不齐（BIN 被删过？）——无旧版可备份，本次失败时没有自动回滚；"
  say "    可从 $BK/deployed-*/ 或 target/release-unstripped/<版本>/ 取上一版手工恢复"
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
if ! swap_bin "$SRC" "$NEW" "$EXPECT_BUILD_ID"; then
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
if ! health "upgrade" "$NEW" "$EXPECT_BUILD_ID"; then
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
say "KERNEL_DEPLOY_OK version=${NEW} build_id=${EXPECT_BUILD_ID:0:12} old=${OLD} ts=${TS} ｜ 回滚材料：$(backup_zip)"
