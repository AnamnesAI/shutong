#!/usr/bin/env bash
# ============================================================================
# 仅在回环地址启动隔离内核，保留固定的沙箱路径契约。
# ST_SB_DB 可指定只读快照，模型从数据目录复用。
umask 077
set -u

REPO="$(cd "$(dirname "$0")/.." && pwd)"
CALL_PWD="$(pwd)"
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  case "$CARGO_TARGET_DIR" in
    /*) _ST_TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) _ST_TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  _ST_TARGET_DIR="$REPO/target"
fi
KREL="$_ST_TARGET_DIR/release"

die() { echo "✗ $*" >&2; exit 1; }

usage() {
  cat >&2 <<'EOF'
用法：
  scripts/sandbox.sh start <port> [tag]   # port: 1024-65535，tag 缺省=port
  scripts/sandbox.sh stop [tag]           # 无 tag 则列出全部活动沙箱

红线：生产端口 8431 禁入；沙箱令牌为自铸（与生产凭据零关系）；
      ST_AUTH_MIRROR=0/ST_VAULT=0 = 隔离域（禁镜像禁钥匙串）。
EOF
  exit 1
}

valid_tag() {  # 限制沙箱目录名
  [[ "$1" =~ ^[A-Za-z0-9._-]+$ ]]
}

cmd_start() {
  local port="${1:-}" tag="${2:-}"
  [ $# -ge 1 ] && [ $# -le 2 ] || usage

  # ── 守卫：端口区间 + 生产端口禁入 ─────────────────────────────────────────
  [[ "$port" =~ ^[0-9]+$ ]] || die "port 须为整数（1024-65535），收到: $port"
  [ "$port" -ge 1024 ] && [ "$port" -le 65535 ] || die "port 越界（1024-65535），收到: $port"
  [ "$port" != "8431" ] || die "8431 是生产端口，禁止用于沙箱（红线）"
  [ -z "$tag" ] && tag="$port"
  valid_tag "$tag" || die "tag 仅允许 [A-Za-z0-9._-]，收到: $tag"

  local SB="/tmp/st-sb-$tag"
  [ ! -e "$SB" ] || die "沙箱已存在: $SB —— 先执行 scripts/sandbox.sh stop $tag"

  [ -x "$KREL/st-kernel" ] || die "内核二进制不存在: $KREL/st-kernel —— 先 cargo build --release -p shutong-kernel --bin st-kernel"

  ST_DATA_HOME="${ST_HOME:-$HOME/.shutong}"
  if [ -z "${ST_HOME:-}" ] && [ ! -d "$ST_DATA_HOME" ]; then ST_DATA_HOME="$REPO/data"; fi
  mkdir -m 700 "$SB" || die "无法创建独立沙箱"
  mkdir "$SB/data" || die "无法创建数据目录"
  # 只复制评测所需的数据。绝不复用账号、会话、密钥或第三方连接配置。
  for name in memory.db ontology.json; do
    if [ -f "$ST_DATA_HOME/$name" ]; then
      cp "$ST_DATA_HOME/$name" "$SB/data/$name" || die "复制评测数据失败"
    fi
  done
  if [ -d "$ST_DATA_HOME/models" ]; then
    ln -s "$ST_DATA_HOME/models" "$SB/data/models" || die "模型目录不可用"
  fi

  mkdir -p "$SB/corpus/inbox" || die "无法创建语料目录"
  # 仅在使用旧版布局时读取旧库，显式指定的数据目录保持隔离。
  local DB_SRC="${ST_SB_DB:-$ST_DATA_HOME/kernel.db}"
  if [ -z "${ST_SB_DB:-}" ] && [ -z "${ST_HOME:-}" ] && [ "$ST_DATA_HOME" = "$REPO/data" ] && [ ! -f "$DB_SRC" ]; then
    DB_SRC="$REPO/desktop/kernel.db"
  fi
  if [ -n "${ST_SB_DB:-}" ] && [ ! -f "$DB_SRC" ]; then
    die "ST_SB_DB 指定的源库不存在: $DB_SRC"
  fi
  if [ -f "$DB_SRC" ]; then
    cp "$DB_SRC" "$SB/kernel.db" || die "无法复制内核快照"
  else
    echo "… 未找到 ${DB_SRC}（新家/旧路径均无），沙箱将空库启动"
  fi

  local TOKEN AUTH="$SB/data/auth.json"
  TOKEN="st_$(openssl rand -hex 16)" || die "生成沙箱令牌失败"
  ST_SB_AUTH="$AUTH" ST_SB_TOKEN="$TOKEN" python3 - <<'PY' || die "生成沙箱认证配置失败"
import hashlib, json, os
t, p = os.environ["ST_SB_TOKEN"], os.environ["ST_SB_AUTH"]
h = hashlib.sha256(t.encode()).hexdigest()   # hash 非空即 auth_initialized 通过
d = {"root_user": "root", "salt": "sb", "hash": h, "cli_token": t, "sessions": []}
with open(p, "w") as f:
    json.dump(d, f, ensure_ascii=False, indent=2)
PY
  printf '%s\n' "$TOKEN" > "$SB/token"
  chmod 600 "$SB/token"

  # ── 4. 启动（消融四件套 + 隔离域声明；log/pid/port 留痕供 stop 用）────────
  echo "$port" > "$SB/port"
  (
    cd "$REPO"
    unset ST_SHUTONG_TOKEN ST_MCP_BASE ST_CLI_BASE ST_TRUST_REMOTE_AUTH
    ST_KERNEL_BIND=127.0.0.1 ST_KERNEL_PORT="$port" ST_HOME="$SB/data" ST_KERNEL_DB="$SB/kernel.db" \
    ST_NO_AGENT_SCHEDULER=1 ST_NO_AUTOMATION_DISPATCHER=1 ST_NO_QUEUE_RUNNER=1 \
    ST_NO_REFRESH_TIMER=1 ST_AUTH_MIRROR=0 ST_VAULT=0 \
    "$KREL/st-kernel" serve > "$SB/kernel.log" 2>&1 &
    echo $! > "$SB/pid"
  )

  # ── 5. 等就绪（/api/auth/status 是豁免端点，最多 30s；进程夭折提前退出）─────
  local pid; pid="$(cat "$SB/pid")"
  local i=0 ready=0 code
  while [ "$i" -lt 30 ]; do
    kill -0 "$pid" 2>/dev/null || break
    code="$(curl -s -m 2 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/api/auth/status" 2>/dev/null)"
    [ "$code" = "200" ] && { ready=1; break; }
    sleep 1; i=$((i + 1))
  done

  if [ "$ready" != "1" ]; then
    echo "✗ 沙箱未就绪，请在本机查看沙箱日志" >&2
    die "排查后清理: scripts/sandbox.sh stop $tag"
  fi

  echo "✓ 沙箱就绪  BASE=http://127.0.0.1:$port"
  echo "  令牌文件: $SB/token（仅本机使用）"
  echo "  st-cli:   ST_CLI_BASE=http://127.0.0.1:$port $KREL/st-cli ..."
  echo "  清理:     scripts/sandbox.sh stop $tag"
}

cmd_stop() {
  local tag="${1:-}"
  [ $# -le 1 ] || usage

  # 无 tag：列出全部活动沙箱
  if [ -z "$tag" ]; then
    local d found=0
    for d in /tmp/st-sb-*; do
      [ -e "$d" ] || continue
      found=1
      echo "$d  (port $(cat "$d/port" 2>/dev/null || echo '?'))"
    done
    [ "$found" = "1" ] || echo "无活动沙箱（/tmp/st-sb-*）"
    echo "逐个清理: scripts/sandbox.sh stop <tag>"
    return 0
  fi
  valid_tag "$tag" || die "tag 仅允许 [A-Za-z0-9._-]，收到: $tag"

  local SB="/tmp/st-sb-$tag"
  [ -e "$SB" ] || die "沙箱不存在: $SB"

  [ -d "$SB" ] && [ ! -L "$SB" ] && [ -O "$SB" ] || die "沙箱目录无效"
  local pid
  pid="$(cat "$SB/pid" 2>/dev/null)"
  if [[ "$pid" =~ ^[1-9][0-9]+$ ]] && kill -0 "$pid" 2>/dev/null; then
    [ "$(ps -p "$pid" -o command=)" = "$KREL/st-kernel serve" ] || die "进程身份不匹配"
    kill "$pid" || die "未能停止沙箱"
    sleep 1
    if kill -0 "$pid" 2>/dev/null; then die "沙箱仍在退出，请稍后重试"; fi
  fi
  python3 -c 'import shutil,sys; shutil.rmtree(sys.argv[1])' "$SB" || die "清理失败"
  echo "✓ 沙箱已清理: $SB"
}

case "${1:-}" in
  start) shift; cmd_start "$@" ;;
  stop)  shift; cmd_stop "$@" ;;
  *)     usage ;;
esac
