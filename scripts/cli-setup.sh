#!/bin/bash
# 书童薄客户端安装脚本（macOS arm64）——随 CLI 包分发，也供手工使用
# 用法：bash setup.sh <主机域名>，密钥从终端无回显读取或由标准输入传入
set +x
set -eu
umask 077
D="${1:?用法: bash setup.sh <主机域名>}"
K="${2:-}" # 兼容已分发脚本的旧调用方式
if [ -z "$K" ]; then
  if [ -t 0 ]; then
    IFS= read -r -s -p "请输入机器令牌: " K
    printf '\n' >&2
  else
    IFS= read -r K || [ -n "$K" ] || exit 1
  fi
fi
case "$K" in ''|*$'\r'*|*$'\n'*) echo "无效令牌" >&2; exit 1;; esac
DIR="$(cd "$(dirname "$0")" && pwd)"
mkdir -p ~/.shutong ~/.local/bin
cp "$DIR/st-cli" "$DIR/st-mcp" ~/.local/bin/ && chmod +x ~/.local/bin/st-cli ~/.local/bin/st-mcp
# 密钥落镜像 + setup --tool none 持久化 client.json（base+key）
# 此后裸钩子命令在宿主干净环境经 client.json 回落链自动找对主机，无需 shell env
mirror=$(mktemp "$HOME/.shutong/.cli_token.XXXXXX")
printf '%s\n' "$K" > "$mirror"
mv -f "$mirror" "$HOME/.shutong/cli_token"
ST_SHUTONG_TOKEN="$K" ~/.local/bin/st-cli setup --tool none --server "https://$D"
unset K
echo "✅ 已安装。验证：~/.local/bin/st-cli doctor"
echo "接入本机 AI 工具（MCP+钩子+指令一键，钩子即装即远端可达）："
echo "  ~/.local/bin/st-cli setup --tool zcode   # codex/claude_code/cursor/gemini_cli/openclaw 同理"
